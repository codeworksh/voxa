#!/usr/bin/env python3
"""Cross-platform verification suite for Windows packaging and MSI definition.

Runs on macOS, Linux, and Windows using only the Python 3.9+ standard library:
  1. Stages synthetic voxa.exe and voxa-speech.exe binaries for x64 and arm64
     via packaging/windows/package.py and verifies co-location, manifest
     checksums, optional runtime DLL staging, and runtime-DLL WiX fragment output.
  2. Verifies negative cases: missing/empty binaries, non-.exe extensions,
     non-.dll runtime files, unsupported arm64+cuda combination, tampered
     staged files, untracked files, disallowed model/private files, and
     symlink escapes.
  3. Validates packaging/windows/voxa.wxs XML structure and MSI invariants:
     WiX v4 namespace, stable UpgradeCode GUID, MajorUpgrade configuration,
     embedded CAB, co-located voxa.exe and voxa-speech.exe in INSTALLFOLDER,
     license & manifest components, Start Menu shortcut with clean uninstall
     RemoveFolder + HKCU RegistryValue KeyPath, and absence of model weights.
  4. Validates packaging/windows/package.ps1 and docs/windows-packaging.md
     structural invariants.
"""

import hashlib
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import uuid
import xml.etree.ElementTree as ET

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
PACKAGE_PY = REPO_ROOT / "packaging" / "windows" / "package.py"
PACKAGE_PS1 = REPO_ROOT / "packaging" / "windows" / "package.ps1"
WXS_PATH = REPO_ROOT / "packaging" / "windows" / "voxa.wxs"
README_WIN = REPO_ROOT / "packaging" / "windows" / "README-Windows.txt"
DOCS_PATH = REPO_ROOT / "docs" / "windows-packaging.md"

WIX_NS = "http://wixtoolset.org/schemas/v4/wxs"
NS = {"w": WIX_NS}

sys.dont_write_bytecode = True
sys.path.insert(0, str(PACKAGE_PY.parent))
import package as winpkg  # noqa: E402


def assert_raises(exc_type, fn, *args, **kwargs):
    try:
        fn(*args, **kwargs)
    except exc_type as error:
        return error
    raise AssertionError(f"expected {exc_type.__name__} from {fn.__name__}")


def write_bytes(path: pathlib.Path, data: bytes) -> pathlib.Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return path


def test_version_sync_and_msi_format():
    version = winpkg.synced_workspace_version(REPO_ROOT)
    msi_ver = winpkg.to_msi_version(version)
    assert re.match(r"^\d+\.\d+\.\d+$", msi_ver), msi_ver
    assert winpkg.to_msi_version("1.2.3-rc.1+build.4") == "1.2.3"
    assert_raises(winpkg.PackagingError, winpkg.to_msi_version, "invalid")
    assert_raises(winpkg.PackagingError, winpkg.to_msi_version, "256.0.0")

    # CLI version output check
    res = subprocess.run(
        [sys.executable, str(PACKAGE_PY), "version"],
        capture_output=True,
        text=True,
        check=True,
    )
    assert res.stdout.strip() == version, res.stdout


def test_staging_and_verification():
    with tempfile.TemporaryDirectory(prefix="voxa-win-pkg-") as tmp:
        root = pathlib.Path(tmp)
        app_exe = write_bytes(root / "build" / "voxa.exe", b"MZ\x90\x00synthetic-voxa-app")
        worker_exe = write_bytes(
            root / "build" / "voxa-speech.exe", b"MZ\x90\x00synthetic-voxa-worker"
        )
        dll_a = write_bytes(root / "redist" / "vcruntime140.dll", b"MZ\x90\x00vcruntime140")
        dll_b = write_bytes(root / "redist" / "msvcp140.dll", b"MZ\x90\x00msvcp140")

        # Primary x64 stage with runtime DLLs and generated WiX fragment
        x64_stage = root / "stage-x64"
        dll_wxs = root / "runtime-dlls.wxs"
        manifest = winpkg.stage_package(
            app_exe=app_exe,
            worker_exe=worker_exe,
            stage_dir=x64_stage,
            arch="x64",
            speech_backend="vulkan",
            runtime_dlls=[dll_a, dll_b],
            dll_wxs_out=dll_wxs,
        )
        assert manifest["architecture"] == "x64"
        assert manifest["rust_target"] == "x86_64-pc-windows-msvc"
        assert manifest["support_tier"] == "primary"
        assert manifest["speech_backend"] == "vulkan"
        assert manifest["worker_layout"] == "co-located"

        # Co-located binaries in install root matching InstallLayout::Windows
        assert (x64_stage / "voxa.exe").is_file()
        assert (x64_stage / "voxa-speech.exe").is_file()
        assert (x64_stage / "vcruntime140.dll").is_file()
        assert (x64_stage / "msvcp140.dll").is_file()
        assert (x64_stage / "README-Windows.txt").is_file()
        assert (x64_stage / "licenses" / "LICENSE.txt").is_file()

        roles = {entry["path"]: entry["role"] for entry in manifest["files"]}
        assert roles["voxa.exe"] == "app"
        assert roles["voxa-speech.exe"] == "worker"
        assert roles["vcruntime140.dll"] == "runtime_dll"
        assert roles["msvcp140.dll"] == "runtime_dll"
        assert roles["README-Windows.txt"] == "documentation"
        assert roles["licenses/LICENSE.txt"] == "license"

        # Verify manifest checksums and clean stage
        verified = winpkg.verify_stage(x64_stage)
        assert verified == manifest

        # Verify generated runtime DLL WiX fragment XML
        assert dll_wxs.is_file()
        dll_tree = ET.parse(dll_wxs)
        dll_root = dll_tree.getroot()
        assert dll_root.tag == f"{{{WIX_NS}}}Wix"
        dll_files = dll_root.findall(".//w:File", NS)
        assert sorted(el.attrib["Name"] for el in dll_files) == [
            "msvcp140.dll",
            "vcruntime140.dll",
        ]
        for comp in dll_root.findall(".//w:Component", NS):
            assert comp.attrib["Directory"] == "INSTALLFOLDER"
            uuid.UUID(comp.attrib["Guid"])

        # Secondary arm64 stage (CPU only)
        arm64_stage = root / "stage-arm64"
        arm64_manifest = winpkg.stage_package(
            app_exe=app_exe,
            worker_exe=worker_exe,
            stage_dir=arm64_stage,
            arch="arm64",
            speech_backend="cpu",
        )
        assert arm64_manifest["architecture"] == "arm64"
        assert arm64_manifest["rust_target"] == "aarch64-pc-windows-msvc"
        assert arm64_manifest["support_tier"] == "experimental"
        winpkg.verify_stage(arm64_stage)

        # CLI stage + verify end-to-end
        cli_stage = root / "stage-cli"
        subprocess.run(
            [
                sys.executable,
                str(PACKAGE_PY),
                "stage",
                "--app-exe",
                str(app_exe),
                "--worker-exe",
                str(worker_exe),
                "--stage-dir",
                str(cli_stage),
                "--arch",
                "x64",
            ],
            check=True,
            capture_output=True,
            text=True,
        )
        subprocess.run(
            [sys.executable, str(PACKAGE_PY), "verify", str(cli_stage)],
            check=True,
            capture_output=True,
            text=True,
        )


def test_negative_staging_and_verification_cases():
    with tempfile.TemporaryDirectory(prefix="voxa-win-neg-") as tmp:
        root = pathlib.Path(tmp)
        app_exe = write_bytes(root / "voxa.exe", b"MZ\x90\x00app")
        worker_exe = write_bytes(root / "voxa-speech.exe", b"MZ\x90\x00worker")
        empty_exe = write_bytes(root / "empty.exe", b"")
        wrong_ext = write_bytes(root / "voxa.bin", b"not-exe")
        bad_dll = write_bytes(root / "model.gguf", b"gguf-weights")
        dup_dll_1 = write_bytes(root / "a" / "Runtime.dll", b"MZ\x90\x001")
        dup_dll_2 = write_bytes(root / "b" / "runtime.dll", b"MZ\x90\x002")

        # Missing binary
        assert_raises(
            winpkg.PackagingError,
            winpkg.stage_package,
            app_exe=root / "missing.exe",
            worker_exe=worker_exe,
            stage_dir=root / "s1",
            arch="x64",
        )
        # Empty binary
        assert_raises(
            winpkg.PackagingError,
            winpkg.stage_package,
            app_exe=empty_exe,
            worker_exe=worker_exe,
            stage_dir=root / "s2",
            arch="x64",
        )
        # Non-.exe extension
        assert_raises(
            winpkg.PackagingError,
            winpkg.stage_package,
            app_exe=app_exe,
            worker_exe=wrong_ext,
            stage_dir=root / "s3",
            arch="x64",
        )
        # Disallowed model file passed as runtime DLL
        assert_raises(
            winpkg.PackagingError,
            winpkg.stage_package,
            app_exe=app_exe,
            worker_exe=worker_exe,
            stage_dir=root / "s4",
            arch="x64",
            runtime_dlls=[bad_dll],
        )
        # Case-insensitive duplicate DLL filename collision on Windows
        assert_raises(
            winpkg.PackagingError,
            winpkg.stage_package,
            app_exe=app_exe,
            worker_exe=worker_exe,
            stage_dir=root / "s5",
            arch="x64",
            runtime_dlls=[dup_dll_1, dup_dll_2],
        )
        # Unsupported CUDA on arm64
        assert_raises(
            winpkg.PackagingError,
            winpkg.stage_package,
            app_exe=app_exe,
            worker_exe=worker_exe,
            stage_dir=root / "s6",
            arch="arm64",
            speech_backend="cuda",
        )

        # Tampering / untracked / model-file / symlink-escape verification rejections
        stage = root / "stage-valid"
        winpkg.stage_package(
            app_exe=app_exe,
            worker_exe=worker_exe,
            stage_dir=stage,
            arch="x64",
        )

        # 1. Tampered file contents -> SHA-256 / size mismatch
        (stage / "voxa-speech.exe").write_bytes(b"MZ\x90\x00TAMPERED-WORKER")
        assert_raises(winpkg.PackagingError, winpkg.verify_stage, stage)
        (stage / "voxa-speech.exe").write_bytes(b"MZ\x90\x00worker")
        winpkg.verify_stage(stage)

        # 2. Untracked file in staging dir
        extra = stage / "extra.txt"
        extra.write_text("unexpected", encoding="utf-8")
        assert_raises(winpkg.PackagingError, winpkg.verify_stage, stage)
        extra.unlink()

        # 3. Disallowed model weights dropped into staging dir
        weights = stage / "parakeet.gguf"
        weights.write_bytes(b"weights")
        assert_raises(winpkg.PackagingError, winpkg.verify_stage, stage)
        weights.unlink()

        # 4. Path traversal inside manifest
        manifest_path = stage / winpkg.MANIFEST_FILENAME
        original_manifest = manifest_path.read_text(encoding="utf-8")
        tampered = json.loads(original_manifest)
        tampered["files"].append(
            {
                "path": "../escape.txt",
                "role": "documentation",
                "bytes": 1,
                "sha256": hashlib.sha256(b"x").hexdigest(),
            }
        )
        manifest_path.write_text(json.dumps(tampered), encoding="utf-8")
        assert_raises(winpkg.PackagingError, winpkg.verify_stage, stage)
        manifest_path.write_text(original_manifest, encoding="utf-8")

        # 5. Symlink escaping staging root (where symlinks are supported)
        outside = write_bytes(root / "outside.txt", b"secret")
        escape_link = stage / "escape-link.txt"
        try:
            os.symlink(outside, escape_link)
        except OSError:
            pass
        else:
            assert_raises(winpkg.PackagingError, winpkg.verify_stage, stage)
            escape_link.unlink()

        winpkg.verify_stage(stage)


def test_wxs_schema_and_invariants():
    assert WXS_PATH.is_file(), f"missing {WXS_PATH}"
    raw = WXS_PATH.read_text(encoding="utf-8")
    tree = ET.parse(WXS_PATH)
    wix = tree.getroot()
    assert wix.tag == f"{{{WIX_NS}}}Wix", wix.tag

    package = wix.find("w:Package", NS)
    assert package is not None, "missing <Package>"
    assert package.attrib.get("Name") == "Voxa"
    assert package.attrib.get("Version") == "$(var.ProductVersion)"
    assert package.attrib.get("Compressed") == "yes"
    upgrade_code = package.attrib.get("UpgradeCode", "")
    parsed_upgrade = uuid.UUID(upgrade_code)
    assert str(parsed_upgrade).upper() == upgrade_code.upper()

    # MajorUpgrade for clean upgrades without duplicate Add/Remove Programs entries
    major_upgrade = package.find("w:MajorUpgrade", NS)
    assert major_upgrade is not None, "missing <MajorUpgrade>"
    assert major_upgrade.attrib.get("DowngradeErrorMessage", "").strip()
    assert major_upgrade.attrib.get("AllowSameVersionUpgrades") == "no"

    # Self-contained embedded CAB
    media = package.find("w:MediaTemplate", NS)
    assert media is not None and media.attrib.get("EmbedCab") == "yes"

    # Standard ProgramFiles64Folder -> INSTALLFOLDER (supports both x64 and arm64)
    pf64 = package.find("w:StandardDirectory[@Id='ProgramFiles64Folder']", NS)
    assert pf64 is not None, "missing ProgramFiles64Folder"
    install_dir = pf64.find("w:Directory[@Id='INSTALLFOLDER']", NS)
    assert install_dir is not None and install_dir.attrib.get("Name") == "Voxa"

    # Components and co-location of voxa.exe and voxa-speech.exe
    components = package.findall(".//w:Component", NS)
    seen_guids = set()
    files_by_name = {}
    for comp in components:
        guid = comp.attrib.get("Guid", "")
        uuid.UUID(guid)
        assert guid.upper() not in seen_guids, f"duplicate component GUID: {guid}"
        seen_guids.add(guid.upper())
        for file_el in comp.findall("w:File", NS):
            name = file_el.attrib["Name"]
            files_by_name[name] = (comp.attrib["Directory"], file_el.attrib["Source"])

    assert files_by_name.get("voxa.exe") == (
        "INSTALLFOLDER",
        r"$(var.StageDir)\voxa.exe",
    ), files_by_name.get("voxa.exe")
    assert files_by_name.get("voxa-speech.exe") == (
        "INSTALLFOLDER",
        r"$(var.StageDir)\voxa-speech.exe",
    ), files_by_name.get("voxa-speech.exe")
    assert files_by_name.get("voxa-package-manifest.json") == (
        "INSTALLFOLDER",
        r"$(var.StageDir)\voxa-package-manifest.json",
    )
    assert files_by_name.get("README-Windows.txt") == (
        "INSTALLFOLDER",
        r"$(var.StageDir)\README-Windows.txt",
    )
    for license_name in ("LICENSE.txt", "Apache-2.0.txt", "Hex-MIT.txt", "Cleanup.txt"):
        assert files_by_name.get(license_name) == (
            "LicensesFolder",
            rf"$(var.StageDir)\licenses\{license_name}",
        ), license_name

    # Start Menu shortcut & clean uninstall
    shortcut_comp = package.find(".//w:Component[@Id='VoxaStartMenuShortcut']", NS)
    assert shortcut_comp is not None, "missing VoxaStartMenuShortcut component"
    assert shortcut_comp.attrib.get("Directory") == "ApplicationProgramsFolder"
    shortcut = shortcut_comp.find("w:Shortcut", NS)
    assert shortcut is not None
    assert shortcut.attrib.get("Target") == "[INSTALLFOLDER]voxa.exe"
    assert shortcut.attrib.get("WorkingDirectory") == "INSTALLFOLDER"
    remove_folder = shortcut_comp.find("w:RemoveFolder", NS)
    assert remove_folder is not None and remove_folder.attrib.get("On") == "uninstall"
    reg_keypath = shortcut_comp.find("w:RegistryValue", NS)
    assert (
        reg_keypath is not None
        and reg_keypath.attrib.get("Root") == "HKCU"
        and reg_keypath.attrib.get("KeyPath") == "yes"
    )

    # No model weights or user-data deletion in MSI
    lower_raw = raw.lower()
    for forbidden in (".gguf", "ggml-", "localappdata", "appdatafolder"):
        assert forbidden not in lower_raw, f"unexpected {forbidden!r} in voxa.wxs"


def test_ps1_and_docs_invariants():
    assert PACKAGE_PS1.is_file()
    assert README_WIN.is_file()
    assert DOCS_PATH.is_file()

    ps1_text = PACKAGE_PS1.read_text(encoding="utf-8")
    for token in (
        "package.py",
        "voxa.wxs",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "wix",
        "ProductVersion=",
        "StageDir=",
        "voxa-speech.exe",
    ):
        assert token in ps1_text, f"missing {token!r} in package.ps1"

    docs_text = DOCS_PATH.read_text(encoding="utf-8")
    for heading in (
        "## Architecture Support",
        "## Installation Layout and Worker Discovery",
        "## Runtime Dependencies",
        "## User Data Paths and Uninstall Behavior",
        "### 1. Fresh Install",
        "### 2. Dictation",
        "### 3. Upgrade",
        "### 4. Uninstall",
        "### Untested Platforms and Environments",
    ):
        assert heading in docs_text, f"missing heading {heading!r} in docs/windows-packaging.md"


def main() -> int:
    test_version_sync_and_msi_format()
    test_staging_and_verification()
    test_negative_staging_and_verification_cases()
    test_wxs_schema_and_invariants()
    test_ps1_and_docs_invariants()
    print("windows_packaging: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
