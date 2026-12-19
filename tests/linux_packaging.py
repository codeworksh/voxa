#!/usr/bin/env python3
"""Deterministic verification suite for Voxa Linux desktop packaging.

Runs on both macOS and Linux using only the Python standard library.
Validates checked-in XDG desktop entry, AppStream metainfo, SVG icon,
reproducible archive packaging, SHA-256 checksums, worker discovery layout
(`<prefix>/bin/voxa` -> `<prefix>/libexec/voxa/voxa-speech`), framed worker
handshake, AppDir layout, and prefix install/uninstall round-trips.
"""

from __future__ import annotations

import hashlib
import json
import os
import pathlib
import re
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
import xml.etree.ElementTree as ET

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
PACKAGING_DIR = REPO_ROOT / "packaging/linux"
DESKTOP_ID = "sh.codework.voxa"
FORBIDDEN_SUFFIXES = (".gguf", ".bin", ".mlmodelc", ".plist", ".sqlite", ".db")


def cargo_version(manifest: str) -> str:
    text = (REPO_ROOT / manifest).read_text(encoding="utf-8")
    match = re.search(r'^version\s*=\s*"([^"]+)"', text, re.MULTILINE)
    assert match, f"missing version in {manifest}"
    return match.group(1)


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def parse_desktop_entry(path: pathlib.Path) -> dict[str, str]:
    raw = path.read_text(encoding="utf-8")
    for ch in raw:
        if ch != "\n" and (ord(ch) < 0x20 or ord(ch) == 0x7F):
            raise AssertionError(f"control character {ord(ch):#x} found in {path}")

    lines = [line for line in raw.splitlines() if line.strip() and not line.startswith("#")]
    assert lines and lines[0] == "[Desktop Entry]", f"missing [Desktop Entry] header in {path}"

    entries: dict[str, str] = {}
    for line in lines[1:]:
        if line.startswith("["):
            break
        assert "=" in line, f"invalid desktop entry line in {path}: {line!r}"
        key, value = line.split("=", 1)
        assert key and key == key.strip(), f"invalid desktop key in {path}: {key!r}"
        assert key not in entries, f"duplicate desktop key {key!r} in {path}"
        entries[key] = value
    return entries


def validate_desktop_file(path: pathlib.Path, *, expected_exec: str | None = None) -> None:
    entries = parse_desktop_entry(path)
    assert entries.get("Type") == "Application", entries
    assert entries.get("Name") == "Voxa", entries
    assert entries.get("Icon") == DESKTOP_ID, entries
    assert entries.get("Terminal") == "false", entries
    assert entries.get("Exec"), entries
    if expected_exec is not None:
        assert entries["Exec"] == expected_exec, (entries["Exec"], expected_exec)
    categories = entries.get("Categories", "")
    assert categories.endswith(";") and "Utility;" in categories, categories
    assert "Audio;" in categories or "AudioVideo;" in categories, categories


def validate_metainfo(path: pathlib.Path, expected_version: str) -> None:
    root = ET.fromstring(path.read_text(encoding="utf-8"))
    assert root.tag == "component", root.tag
    assert root.attrib.get("type") == "desktop-application", root.attrib
    assert root.findtext("id") == DESKTOP_ID
    assert root.findtext("name") == "Voxa"
    assert root.findtext("project_license") == "MIT"
    assert root.findtext("metadata_license") == "CC0-1.0"
    launchable = root.find("launchable")
    assert launchable is not None
    assert launchable.attrib.get("type") == "desktop-id"
    assert launchable.text == f"{DESKTOP_ID}.desktop"
    binaries = [node.text for node in root.findall("./provides/binary")]
    assert "voxa" in binaries, binaries
    releases = root.findall("./releases/release")
    assert releases, "metainfo must declare at least one <release>"
    assert releases[0].attrib.get("version") == expected_version, releases[0].attrib


def validate_svg(path: pathlib.Path) -> None:
    root = ET.fromstring(path.read_text(encoding="utf-8"))
    assert root.tag.endswith("svg"), root.tag


def make_synthetic_binaries(directory: pathlib.Path, version: str) -> tuple[pathlib.Path, pathlib.Path]:
    app_bin = directory / "voxa"
    app_bin.write_text(
        f"""#!/usr/bin/env python3
import sys
if sys.argv[1:] == ["--version"]:
    print("voxa {version}")
    sys.exit(0)
sys.exit(2)
""",
        encoding="utf-8",
    )
    os.chmod(app_bin, 0o755)

    worker_bin = directory / "voxa-speech"
    worker_bin.write_text(
        f"""#!/usr/bin/env python3
import json
import struct
import sys

if sys.argv[1:] == ["--version"]:
    print("voxa-speech {version}")
    sys.exit(0)
if sys.argv[1:]:
    sys.stderr.write("voxa-speech: unsupported invocation\\n")
    sys.exit(2)

header = sys.stdin.buffer.read(5)
if len(header) != 5 or header[0] != 1:
    sys.exit(1)
length = struct.unpack("<I", header[1:])[0]
payload = json.loads(sys.stdin.buffer.read(length))
if payload.get("type") != "client_hello":
    sys.exit(1)
reply = json.dumps(
    {{
        "type": "worker_hello",
        "protocol_version": 1,
        "min_supported": 1,
        "max_supported": 1,
        "worker_version": "{version}",
    }},
    separators=(",", ":"),
).encode("utf-8")
sys.stdout.buffer.write(b"\\x01" + struct.pack("<I", len(reply)) + reply)
sys.stdout.buffer.flush()
sys.exit(0)
""",
        encoding="utf-8",
    )
    os.chmod(worker_bin, 0o755)
    return app_bin, worker_bin


def verify_worker_handshake(worker: pathlib.Path, expected_version: str) -> None:
    ver = subprocess.run(
        [str(worker), "--version"],
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert (ver.returncode, ver.stdout, ver.stderr) == (
        0,
        f"voxa-speech {expected_version}\n",
        "",
    ), ver

    proc = subprocess.Popen(
        [str(worker)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        hello = json.dumps(
            {
                "type": "client_hello",
                "protocol_version": 1,
                "max_supported": 1,
                "client_version": expected_version,
            },
            separators=(",", ":"),
        ).encode("utf-8")
        proc.stdin.write(b"\x01" + struct.pack("<I", len(hello)) + hello)
        proc.stdin.flush()
        proc.stdin.close()

        header = proc.stdout.read(5)
        assert len(header) == 5 and header[0] == 1, header
        length = struct.unpack("<I", header[1:])[0]
        reply = json.loads(proc.stdout.read(length))
        assert reply["type"] == "worker_hello", reply
        assert reply["protocol_version"] == 1, reply
        assert reply["worker_version"] == expected_version, reply
        assert proc.wait(timeout=10) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)


def verify_linux_worker_discovery(prefix: pathlib.Path, expected_version: str) -> None:
    """Mirror voxa_speech_client::InstallLayout::Linux discovery rules."""
    host_exe = (prefix / "bin/voxa").resolve()
    assert host_exe.is_file() and (host_exe.stat().st_mode & 0o111)
    assert host_exe.parent.name == "bin"

    trusted_root = host_exe.parent.parent
    candidates = [
        trusted_root / "libexec/voxa/voxa-speech",
        trusted_root / "lib/voxa/voxa-speech",
        trusted_root / "bin/voxa-speech",
    ]
    # Canonical packaged location must be the very first candidate.
    primary = candidates[0]
    assert primary.is_file() and not primary.is_symlink(), primary
    resolved = primary.resolve()
    assert str(resolved).startswith(str(trusted_root)), (resolved, trusted_root)
    assert resolved.stat().st_mode & 0o111, resolved
    verify_worker_handshake(resolved, expected_version)


def verify_checked_in_assets(version: str) -> None:
    validate_desktop_file(PACKAGING_DIR / "voxa.desktop", expected_exec="voxa")
    validate_metainfo(PACKAGING_DIR / f"{DESKTOP_ID}.metainfo.xml", version)
    validate_svg(PACKAGING_DIR / "voxa.svg")
    for script in ("install.sh", "uninstall.sh", "package.py", "package.sh"):
        path = PACKAGING_DIR / script
        assert path.is_file() and (path.stat().st_mode & 0o111), f"{path} must be executable"


def verify_packaging_and_install_roundtrip(version: str) -> None:
    with tempfile.TemporaryDirectory(prefix="voxa-linux-pkg-test-") as tmp:
        root = pathlib.Path(tmp)
        bins_dir = root / "bins"
        bins_dir.mkdir()
        app_bin, worker_bin = make_synthetic_binaries(bins_dir, version)

        out1 = root / "out1"
        out2 = root / "out2"
        env = os.environ.copy()
        env["SOURCE_DATE_EPOCH"] = "1700000000"

        for out_dir, extra_args in ((out1, ["--appdir"]), (out2, [])):
            res = subprocess.run(
                [
                    str(PACKAGING_DIR / "package.sh"),
                    "--app-bin",
                    str(app_bin),
                    "--worker-bin",
                    str(worker_bin),
                    "--arch",
                    "x86_64",
                    "--output-dir",
                    str(out_dir),
                    *extra_args,
                ],
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            assert res.returncode == 0, (res.stdout, res.stderr)

        archive_name = f"voxa-{version}-linux-x86_64.tar.gz"
        tar1 = out1 / archive_name
        tar2 = out2 / archive_name
        sha1 = out1 / f"{archive_name}.sha256"
        sha2 = out2 / f"{archive_name}.sha256"

        assert tar1.is_file() and tar2.is_file()
        assert tar1.read_bytes() == tar2.read_bytes(), "tarball output is not byte-for-byte reproducible"
        assert sha1.read_text(encoding="utf-8") == sha2.read_text(encoding="utf-8")
        expected_hash = sha256_file(tar1)
        assert sha1.read_text(encoding="utf-8").strip() == f"{expected_hash}  {archive_name}"

        # Inspect tarball entries and permissions.
        prefix_dir = f"voxa-{version}-linux-x86_64"
        expected_execs = {
            f"{prefix_dir}/bin/voxa",
            f"{prefix_dir}/libexec/voxa/voxa-speech",
            f"{prefix_dir}/install.sh",
            f"{prefix_dir}/uninstall.sh",
        }
        expected_files = expected_execs | {
            f"{prefix_dir}/share/applications/{DESKTOP_ID}.desktop",
            f"{prefix_dir}/share/metainfo/{DESKTOP_ID}.metainfo.xml",
            f"{prefix_dir}/share/icons/hicolor/scalable/apps/{DESKTOP_ID}.svg",
            f"{prefix_dir}/share/doc/voxa/LICENSE",
            f"{prefix_dir}/share/doc/voxa/linux-packaging.md",
            f"{prefix_dir}/SHA256SUMS",
        }
        seen_files: set[str] = set()
        with tarfile.open(tar1, "r:gz") as tar:
            for member in tar.getmembers():
                assert member.uid == 0 and member.gid == 0, (member.name, member.uid, member.gid)
                assert member.mtime == 1700000000, (member.name, member.mtime)
                if member.isfile():
                    seen_files.add(member.name)
                    lower = member.name.lower()
                    assert not any(lower.endswith(s) for s in FORBIDDEN_SUFFIXES), member.name
                    if member.name in expected_execs:
                        assert member.mode == 0o755, (member.name, oct(member.mode))
                    else:
                        assert member.mode == 0o644, (member.name, oct(member.mode))
        assert seen_files == expected_files, (seen_files ^ expected_files)

        # Extract archive and verify internal SHA256SUMS.
        extract_dir = root / "extracted"
        extract_dir.mkdir()
        with tarfile.open(tar1, "r:gz") as tar:
            tar.extractall(extract_dir)
        staged = extract_dir / prefix_dir
        checksums = (staged / "SHA256SUMS").read_text(encoding="utf-8").splitlines()
        assert checksums, "SHA256SUMS must not be empty"
        for line in checksums:
            digest, rel = line.split("  ", 1)
            assert sha256_file(staged / rel) == digest, rel

        # Verify AppDir layout and AppRun execution.
        appdir = out1 / f"Voxa-{version}-x86_64.AppDir"
        assert (appdir / "AppRun").is_file() and (appdir / "AppRun").stat().st_mode & 0o111
        assert (appdir / f"{DESKTOP_ID}.desktop").is_file()
        assert (appdir / f"{DESKTOP_ID}.svg").is_file()
        assert (appdir / "usr/bin/voxa").is_file()
        assert (appdir / "usr/libexec/voxa/voxa-speech").is_file()
        apprun_ver = subprocess.run(
            [str(appdir / "AppRun"), "--version"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        assert apprun_ver.returncode == 0 and apprun_ver.stdout == f"voxa {version}\n", apprun_ver
        verify_linux_worker_discovery(appdir / "usr", version)

        # Reject relative and control-character prefixes.
        for bad_prefix in ("relative/prefix", "/tmp/bad\nExec=/evil"):
            bad = subprocess.run(
                [str(staged / "install.sh"), "--prefix", bad_prefix],
                capture_output=True,
                text=True,
                timeout=10,
                check=False,
            )
            assert bad.returncode != 0, f"install.sh must reject prefix {bad_prefix!r}"

        # Install into a clean prefix with spaces in its path.
        install_prefix = root / "install prefix"
        inst = subprocess.run(
            [str(staged / "install.sh"), "--prefix", str(install_prefix)],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        assert inst.returncode == 0, (inst.stdout, inst.stderr)

        # Verify installed binaries, metadata, and worker discovery.
        installed_app = install_prefix / "bin/voxa"
        assert stat.S_IMODE(installed_app.stat().st_mode) == 0o755
        app_ver = subprocess.run(
            [str(installed_app), "--version"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        assert app_ver.returncode == 0 and app_ver.stdout == f"voxa {version}\n", app_ver

        validate_desktop_file(
            install_prefix / f"share/applications/{DESKTOP_ID}.desktop",
            expected_exec=f'"{install_prefix}/bin/voxa"',
        )
        validate_metainfo(
            install_prefix / f"share/metainfo/{DESKTOP_ID}.metainfo.xml",
            version,
        )
        validate_svg(install_prefix / f"share/icons/hicolor/scalable/apps/{DESKTOP_ID}.svg")
        verify_linux_worker_discovery(install_prefix, version)

        # Uninstall from a clean prefix must leave zero leftover files or dirs.
        uninst = subprocess.run(
            [str(staged / "uninstall.sh"), "--prefix", str(install_prefix)],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        assert uninst.returncode == 0, (uninst.stdout, uninst.stderr)
        leftovers = list(install_prefix.rglob("*"))
        assert leftovers == [], f"leftover files after uninstall: {leftovers}"

        # Re-install, add a user model file under share/voxa/models, and confirm
        # uninstall removes only Voxa-installed files and preserves user models.
        inst2 = subprocess.run(
            [str(staged / "install.sh"), "--prefix", str(install_prefix)],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        assert inst2.returncode == 0, (inst2.stdout, inst2.stderr)
        user_model = install_prefix / "share/voxa/models/keep.gguf"
        user_model.parent.mkdir(parents=True, exist_ok=True)
        user_model.write_bytes(b"user-model-data")

        uninst2 = subprocess.run(
            [str(staged / "uninstall.sh"), "--prefix", str(install_prefix)],
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        assert uninst2.returncode == 0, (uninst2.stdout, uninst2.stderr)
        assert user_model.is_file() and user_model.read_bytes() == b"user-model-data"
        assert not (install_prefix / "bin/voxa").exists()
        assert not (install_prefix / "libexec/voxa/voxa-speech").exists()
        assert not (install_prefix / f"share/applications/{DESKTOP_ID}.desktop").exists()


def main() -> int:
    app_version = cargo_version("Cargo.toml")
    worker_version = cargo_version("crates/voxa-speech/Cargo.toml")
    client_version = cargo_version("crates/voxa-speech-client/Cargo.toml")
    assert app_version == worker_version == client_version, (
        app_version,
        worker_version,
        client_version,
    )

    verify_checked_in_assets(app_version)
    verify_packaging_and_install_roundtrip(app_version)
    print(f"linux_packaging: ok ({app_version})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
