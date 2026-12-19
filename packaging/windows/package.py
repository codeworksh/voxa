#!/usr/bin/env python3
"""Stage and verify a Windows installation directory for Voxa.

This script is cross-platform (Python 3.9+, standard library only) so staging
layout, version synchronization, checksum manifests, and safety invariants can
be validated on macOS, Linux, and Windows before running WiX on Windows.
"""

import argparse
import hashlib
import json
import os
import pathlib
import re
import shutil
import sys
import uuid
import xml.etree.ElementTree as ET

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
README_SOURCE = pathlib.Path(__file__).resolve().parent / "README-Windows.txt"

ARCH_METADATA = {
    "x64": {
        "rust_target": "x86_64-pc-windows-msvc",
        "support_tier": "primary",
        "supported_backends": ("cpu", "vulkan", "cuda", "cuda+vulkan"),
    },
    "arm64": {
        "rust_target": "aarch64-pc-windows-msvc",
        "support_tier": "experimental",
        "supported_backends": ("cpu", "vulkan"),
    },
}

USER_DATA_PATHS = {
    "settings": r"%APPDATA%\Voxa\settings",
    "history": r"%LOCALAPPDATA%\Voxa\history",
    "models": r"%LOCALAPPDATA%\Voxa\models",
    "temporary": r"%LOCALAPPDATA%\Voxa\Temp",
}

LICENSE_FILES = (
    ("LICENSE", "licenses/LICENSE.txt"),
    ("licenses/Apache-2.0.txt", "licenses/Apache-2.0.txt"),
    ("licenses/Hex-MIT.txt", "licenses/Hex-MIT.txt"),
    ("licenses/Cleanup.txt", "licenses/Cleanup.txt"),
)

# Extensions that must never be bundled in the Windows installer.
DISALLOWED_EXTENSIONS = frozenset(
    {
        ".gguf",
        ".bin",
        ".mlmodelc",
        ".wav",
        ".aiff",
        ".m4a",
        ".mp3",
        ".flac",
        ".ogg",
        ".plist",
        ".db",
        ".sqlite",
        ".sqlite3",
        ".pem",
        ".pfx",
        ".p12",
        ".key",
    }
)

MANIFEST_FILENAME = "voxa-package-manifest.json"
MANIFEST_SCHEMA_VERSION = 1
VERSION_MANIFESTS = (
    "Cargo.toml",
    "crates/voxa-speech/Cargo.toml",
    "crates/voxa-speech-client/Cargo.toml",
)
# Fixed namespace UUID for deterministic WiX runtime-DLL component GUIDs.
RUNTIME_DLL_GUID_NAMESPACE = uuid.UUID("6F8A2C4E-1B3D-4E5F-9A7B-2C4D6E8F0A1B")


class PackagingError(RuntimeError):
    """Raised when staging or verification fails an invariant."""


def read_crate_version(repo_root: pathlib.Path, relative_manifest: str) -> str:
    manifest_path = repo_root / relative_manifest
    if not manifest_path.is_file():
        raise PackagingError(f"missing manifest: {relative_manifest}")
    text = manifest_path.read_text(encoding="utf-8")
    match = re.search(r'^version\s*=\s*"([^"]+)"', text, re.MULTILINE)
    if not match:
        raise PackagingError(f"missing package version in {relative_manifest}")
    return match.group(1)


def synced_workspace_version(repo_root: pathlib.Path = REPO_ROOT) -> str:
    versions = {
        manifest: read_crate_version(repo_root, manifest)
        for manifest in VERSION_MANIFESTS
    }
    unique = set(versions.values())
    if len(unique) != 1:
        summary = ", ".join(f"{name}={ver}" for name, ver in versions.items())
        raise PackagingError(
            f"app, worker, and client crate versions must match ({summary})"
        )
    return next(iter(unique))


def to_msi_version(semver: str) -> str:
    """Convert a Cargo semver string to a numeric 3-part MSI ProductVersion."""
    match = re.match(r"^(\d+)\.(\d+)\.(\d+)(?:[-+].*)?$", semver.strip())
    if not match:
        raise PackagingError(f"unsupported version format for MSI: {semver!r}")
    major, minor, patch = (int(part) for part in match.groups())
    if major > 255 or minor > 255 or patch > 65535:
        raise PackagingError(
            f"version {semver!r} exceeds Windows Installer limits (255.255.65535)"
        )
    return f"{major}.{minor}.{patch}"


def sha256_file(path: pathlib.Path) -> tuple[str, int]:
    digest = hashlib.sha256()
    total = 0
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(65536)
            if not chunk:
                break
            digest.update(chunk)
            total += len(chunk)
    return digest.hexdigest(), total


def validate_single_filename(name: str, label: str) -> str:
    if (
        not name
        or name in (".", "..")
        or "/" in name
        or "\\" in name
        or "\x00" in name
        or ":" in name
    ):
        raise PackagingError(f"unsafe {label} filename: {name!r}")
    return name


def validate_relative_manifest_path(rel_path: str) -> pathlib.PurePosixPath:
    if not rel_path or rel_path.startswith("/") or "\\" in rel_path or ":" in rel_path:
        raise PackagingError(f"unsafe manifest path: {rel_path!r}")
    pure = pathlib.PurePosixPath(rel_path)
    if any(part in ("", ".", "..") for part in pure.parts):
        raise PackagingError(f"path traversal in manifest path: {rel_path!r}")
    return pure


def check_not_disallowed(path: pathlib.Path) -> None:
    suffix = path.suffix.lower()
    if suffix in DISALLOWED_EXTENSIONS:
        raise PackagingError(
            f"disallowed file type in package ({suffix}): {path.name}"
        )


def validate_source_binary(
    path: pathlib.Path, expected_suffix: str, label: str
) -> pathlib.Path:
    if not path.exists():
        raise PackagingError(f"missing {label}: {path}")
    if path.is_symlink():
        resolved = path.resolve(strict=True)
        if not resolved.is_file():
            raise PackagingError(f"{label} symlink target is not a regular file: {path}")
    elif not path.is_file():
        raise PackagingError(f"{label} is not a regular file: {path}")
    if path.suffix.lower() != expected_suffix:
        raise PackagingError(
            f"{label} must have {expected_suffix} extension: {path.name}"
        )
    if path.stat().st_size == 0:
        raise PackagingError(f"{label} must not be empty: {path}")
    check_not_disallowed(path)
    return path


def copy_regular_file(src: pathlib.Path, dst: pathlib.Path) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src, dst)


def generate_runtime_dll_wxs(
    dll_names: list[str], output_path: pathlib.Path
) -> None:
    """Emit a WiX v4 fragment for staged app-local runtime DLLs."""
    ns = "http://wixtoolset.org/schemas/v4/wxs"
    ET.register_namespace("", ns)
    wix = ET.Element(f"{{{ns}}}Wix")
    fragment = ET.SubElement(wix, f"{{{ns}}}Fragment")
    group = ET.SubElement(
        fragment, f"{{{ns}}}ComponentGroup", {"Id": "VoxaRuntimeDllComponents"}
    )
    for dll_name in sorted(dll_names, key=str.lower):
        safe_id = re.sub(r"[^A-Za-z0-9_]", "_", dll_name)
        comp_guid = str(
            uuid.uuid5(RUNTIME_DLL_GUID_NAMESPACE, dll_name.lower())
        ).upper()
        comp = ET.SubElement(
            group,
            f"{{{ns}}}Component",
            {
                "Id": f"RuntimeDll_{safe_id}",
                "Directory": "INSTALLFOLDER",
                "Guid": comp_guid,
            },
        )
        ET.SubElement(
            comp,
            f"{{{ns}}}File",
            {
                "Id": f"File_{safe_id}",
                "Name": dll_name,
                "Source": rf"$(var.StageDir)\{dll_name}",
                "KeyPath": "yes",
            },
        )
    output_path.parent.mkdir(parents=True, exist_ok=True)
    tree = ET.ElementTree(wix)
    if hasattr(ET, "indent"):
        ET.indent(tree, space="  ")
    tree.write(output_path, encoding="utf-8", xml_declaration=True)


def stage_package(
    *,
    app_exe: pathlib.Path,
    worker_exe: pathlib.Path,
    stage_dir: pathlib.Path,
    arch: str,
    speech_backend: str = "cpu",
    runtime_dlls: list[pathlib.Path] | None = None,
    version: str | None = None,
    repo_root: pathlib.Path = REPO_ROOT,
    dll_wxs_out: pathlib.Path | None = None,
) -> dict:
    if arch not in ARCH_METADATA:
        raise PackagingError(
            f"unsupported architecture {arch!r}; expected one of {sorted(ARCH_METADATA)}"
        )
    arch_info = ARCH_METADATA[arch]
    if speech_backend not in arch_info["supported_backends"]:
        raise PackagingError(
            f"speech backend {speech_backend!r} is not supported on {arch}; "
            f"supported: {', '.join(arch_info['supported_backends'])}"
        )

    package_ver = version or synced_workspace_version(repo_root)
    msi_ver = to_msi_version(package_ver)

    validate_source_binary(app_exe, ".exe", "app executable")
    validate_source_binary(worker_exe, ".exe", "speech worker executable")

    staged_dlls: list[tuple[str, pathlib.Path]] = []
    seen_lower = {"voxa.exe", "voxa-speech.exe", "readme-windows.txt", MANIFEST_FILENAME}
    for dll_path in runtime_dlls or []:
        validate_source_binary(dll_path, ".dll", "runtime DLL")
        name = validate_single_filename(dll_path.name, "runtime DLL")
        lower = name.lower()
        if lower in seen_lower:
            raise PackagingError(f"duplicate or colliding staged filename: {name}")
        seen_lower.add(lower)
        staged_dlls.append((name, dll_path))

    if stage_dir.exists():
        shutil.rmtree(stage_dir)
    stage_dir.mkdir(parents=True, exist_ok=True)

    entries: list[tuple[str, str, pathlib.Path]] = []

    # Primary Windows layout: voxa-speech.exe co-located alongside voxa.exe.
    copy_regular_file(app_exe, stage_dir / "voxa.exe")
    entries.append(("voxa.exe", "app", stage_dir / "voxa.exe"))

    copy_regular_file(worker_exe, stage_dir / "voxa-speech.exe")
    entries.append(("voxa-speech.exe", "worker", stage_dir / "voxa-speech.exe"))

    for dll_name, dll_src in sorted(staged_dlls, key=lambda item: item[0].lower()):
        dst = stage_dir / dll_name
        copy_regular_file(dll_src, dst)
        entries.append((dll_name, "runtime_dll", dst))

    if not README_SOURCE.is_file():
        raise PackagingError(f"missing Windows README template: {README_SOURCE}")
    copy_regular_file(README_SOURCE, stage_dir / "README-Windows.txt")
    entries.append(
        ("README-Windows.txt", "documentation", stage_dir / "README-Windows.txt")
    )

    for src_rel, dst_rel in LICENSE_FILES:
        src = repo_root / src_rel
        if not src.is_file():
            raise PackagingError(f"missing license file: {src_rel}")
        dst = stage_dir / dst_rel
        copy_regular_file(src, dst)
        entries.append((dst_rel, "license", dst))

    file_records = []
    for rel_path, role, file_path in sorted(entries, key=lambda item: item[0]):
        digest, size = sha256_file(file_path)
        file_records.append(
            {
                "path": rel_path,
                "role": role,
                "bytes": size,
                "sha256": digest,
            }
        )

    manifest = {
        "schema_version": MANIFEST_SCHEMA_VERSION,
        "product": "Voxa",
        "version": package_ver,
        "msi_version": msi_ver,
        "architecture": arch,
        "rust_target": arch_info["rust_target"],
        "support_tier": arch_info["support_tier"],
        "speech_backend": speech_backend,
        "worker_layout": "co-located",
        "user_data_paths": dict(USER_DATA_PATHS),
        "files": file_records,
    }

    manifest_path = stage_dir / MANIFEST_FILENAME
    manifest_path.write_text(
        json.dumps(manifest, indent=2, sort_keys=False) + "\n", encoding="utf-8"
    )

    if dll_wxs_out is not None and staged_dlls:
        generate_runtime_dll_wxs([name for name, _ in staged_dlls], dll_wxs_out)

    return manifest


def verify_stage(stage_dir: pathlib.Path) -> dict:
    if not stage_dir.is_dir():
        raise PackagingError(f"staging directory not found: {stage_dir}")
    canonical_root = stage_dir.resolve(strict=True)

    manifest_path = stage_dir / MANIFEST_FILENAME
    if not manifest_path.is_file() or manifest_path.is_symlink():
        raise PackagingError(f"missing or symlinked manifest: {manifest_path}")

    try:
        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as error:
        raise PackagingError(f"invalid manifest JSON: {error}") from error

    if manifest.get("schema_version") != MANIFEST_SCHEMA_VERSION:
        raise PackagingError(
            f"unsupported manifest schema_version: {manifest.get('schema_version')!r}"
        )
    if manifest.get("product") != "Voxa":
        raise PackagingError(f"unexpected product name: {manifest.get('product')!r}")
    arch = manifest.get("architecture")
    if arch not in ARCH_METADATA:
        raise PackagingError(f"unsupported architecture in manifest: {arch!r}")
    if manifest.get("rust_target") != ARCH_METADATA[arch]["rust_target"]:
        raise PackagingError("manifest rust_target does not match architecture")
    if manifest.get("worker_layout") != "co-located":
        raise PackagingError(
            f"unsupported worker_layout: {manifest.get('worker_layout')!r}"
        )
    to_msi_version(str(manifest.get("version", "")))

    files = manifest.get("files")
    if not isinstance(files, list) or not files:
        raise PackagingError("manifest files list must be non-empty")

    declared_paths: set[str] = set()
    roles_by_path: dict[str, str] = {}
    for entry in files:
        if not isinstance(entry, dict):
            raise PackagingError("manifest file entry must be an object")
        rel_path = entry.get("path")
        if not isinstance(rel_path, str):
            raise PackagingError("manifest file entry missing string path")
        pure = validate_relative_manifest_path(rel_path)
        norm = pure.as_posix()
        if norm in declared_paths:
            raise PackagingError(f"duplicate manifest entry: {norm}")
        declared_paths.add(norm)
        roles_by_path[norm] = str(entry.get("role", ""))

        target = stage_dir.joinpath(*pure.parts)
        if not target.exists():
            raise PackagingError(f"staged file missing: {norm}")
        if target.is_symlink():
            raise PackagingError(f"staged file must not be a symlink: {norm}")
        resolved = target.resolve(strict=True)
        try:
            resolved.relative_to(canonical_root)
        except ValueError as error:
            raise PackagingError(
                f"staged file escapes staging root: {norm}"
            ) from error
        if not target.is_file():
            raise PackagingError(f"staged entry is not a regular file: {norm}")
        check_not_disallowed(target)

        digest, size = sha256_file(target)
        if size != entry.get("bytes"):
            raise PackagingError(
                f"size mismatch for {norm}: expected {entry.get('bytes')}, found {size}"
            )
        if digest != entry.get("sha256"):
            raise PackagingError(f"SHA-256 mismatch for {norm}")

    if roles_by_path.get("voxa.exe") != "app":
        raise PackagingError("missing co-located voxa.exe with role 'app'")
    if roles_by_path.get("voxa-speech.exe") != "worker":
        raise PackagingError("missing co-located voxa-speech.exe with role 'worker'")
    for _, license_rel in LICENSE_FILES:
        if roles_by_path.get(license_rel) != "license":
            raise PackagingError(f"missing required license file: {license_rel}")

    # Walk the entire staging directory to reject untracked files, symlinks, or disallowed assets.
    actual_paths: set[str] = set()
    for dirpath, dirnames, filenames in os.walk(stage_dir, followlinks=False):
        current_dir = pathlib.Path(dirpath)
        for dirname in dirnames:
            sub = current_dir / dirname
            if sub.is_symlink():
                raise PackagingError(f"symlinked directory in stage: {sub}")
        for filename in filenames:
            full = current_dir / filename
            if full.is_symlink():
                raise PackagingError(f"symlinked file in stage: {full}")
            check_not_disallowed(full)
            rel = full.relative_to(stage_dir).as_posix()
            if rel == MANIFEST_FILENAME:
                continue
            actual_paths.add(rel)

    extra = actual_paths - declared_paths
    if extra:
        raise PackagingError(f"untracked files in staging directory: {sorted(extra)}")
    missing = declared_paths - actual_paths
    if missing:
        raise PackagingError(f"missing declared files in staging directory: {sorted(missing)}")

    return manifest


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    stage_cmd = subparsers.add_parser("stage", help="stage Windows installation files")
    stage_cmd.add_argument("--app-exe", required=True, type=pathlib.Path)
    stage_cmd.add_argument("--worker-exe", required=True, type=pathlib.Path)
    stage_cmd.add_argument("--stage-dir", required=True, type=pathlib.Path)
    stage_cmd.add_argument("--arch", choices=sorted(ARCH_METADATA), default="x64")
    stage_cmd.add_argument(
        "--speech-backend",
        choices=("cpu", "vulkan", "cuda", "cuda+vulkan"),
        default="cpu",
    )
    stage_cmd.add_argument(
        "--runtime-dll",
        action="append",
        default=[],
        type=pathlib.Path,
        help="optional app-local runtime DLL to co-locate in the install directory",
    )
    stage_cmd.add_argument(
        "--version",
        default=None,
        help="override package version (defaults to synced Cargo workspace version)",
    )
    stage_cmd.add_argument(
        "--dll-wxs-out",
        default=None,
        type=pathlib.Path,
        help="optional path to write a WiX v4 fragment for staged runtime DLLs",
    )

    verify_cmd = subparsers.add_parser(
        "verify", help="verify an existing Windows staging directory"
    )
    verify_cmd.add_argument("stage_dir", type=pathlib.Path)

    version_cmd = subparsers.add_parser(
        "version", help="print the synced workspace version"
    )
    version_cmd.add_argument(
        "--msi",
        action="store_true",
        help="format as a numeric MSI ProductVersion",
    )

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.command == "stage":
            manifest = stage_package(
                app_exe=args.app_exe,
                worker_exe=args.worker_exe,
                stage_dir=args.stage_dir,
                arch=args.arch,
                speech_backend=args.speech_backend,
                runtime_dlls=args.runtime_dll,
                version=args.version,
                dll_wxs_out=args.dll_wxs_out,
            )
            print(
                f"staged Voxa {manifest['version']} ({manifest['architecture']}, "
                f"{len(manifest['files'])} files) -> {args.stage_dir}"
            )
            return 0
        if args.command == "verify":
            manifest = verify_stage(args.stage_dir)
            print(
                f"verified Voxa {manifest['version']} ({manifest['architecture']}, "
                f"{len(manifest['files'])} files)"
            )
            return 0
        if args.command == "version":
            ver = synced_workspace_version()
            print(to_msi_version(ver) if args.msi else ver)
            return 0
    except PackagingError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 1


if __name__ == "__main__":
    sys.exit(main())
