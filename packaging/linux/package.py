#!/usr/bin/env python3
"""Build a reproducible Linux desktop release archive (and optional AppDir) for Voxa.

Packages the desktop executable (`bin/voxa`), isolated speech worker
(`libexec/voxa/voxa-speech`, matching `voxa_speech_client::InstallLayout::Linux`),
XDG desktop entry, AppStream metainfo, scalable SVG icon, install/uninstall
scripts, and SHA-256 checksums. Never bundles user data or speech model weights.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import os
import pathlib
import re
import shutil
import stat
import sys
import tarfile
import tempfile
import xml.etree.ElementTree as ET

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
PACKAGING_DIR = pathlib.Path(__file__).resolve().parent
SUPPORTED_ARCHES = ("x86_64", "aarch64")
DESKTOP_ID = "sh.codework.voxa"
FORBIDDEN_SUFFIXES = (".gguf", ".bin", ".mlmodelc", ".plist", ".sqlite", ".db", ".wav", ".mp3")
APP_RUN_SCRIPT = """#!/bin/sh
set -eu
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
exec "$HERE/usr/bin/voxa" "$@"
"""


def read_cargo_version(manifest_path: pathlib.Path) -> str:
    text = manifest_path.read_text(encoding="utf-8")
    match = re.search(r'^version\s*=\s*"([^"]+)"', text, re.MULTILINE)
    if not match:
        raise ValueError(f"missing package version in {manifest_path}")
    return match.group(1)


def verify_workspace_versions(repo_root: pathlib.Path) -> str:
    app_version = read_cargo_version(repo_root / "Cargo.toml")
    worker_version = read_cargo_version(repo_root / "crates/voxa-speech/Cargo.toml")
    client_version = read_cargo_version(repo_root / "crates/voxa-speech-client/Cargo.toml")
    if not (app_version == worker_version == client_version):
        raise ValueError(
            "App, worker, and client crate versions must match "
            f"({app_version}, {worker_version}, {client_version})"
        )
    return app_version


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(65536), b""):
            digest.update(chunk)
    return digest.hexdigest()


def render_metainfo(template_path: pathlib.Path, version: str) -> bytes:
    raw = template_path.read_text(encoding="utf-8")
    tree = ET.ElementTree(ET.fromstring(raw))
    root = tree.getroot()
    release = root.find("./releases/release")
    if release is not None:
        release.set("version", version)
    updated = re.sub(
        r'(<release\b[^>]*\bversion=")[^"]+(")',
        rf"\g<1>{version}\2",
        raw,
        count=1,
    )
    # Re-parse to guarantee well-formed XML after substitution.
    ET.fromstring(updated)
    return updated.encode("utf-8")


def validate_binary(path: pathlib.Path, label: str) -> pathlib.Path:
    if not path.exists():
        raise FileNotFoundError(f"{label} binary not found: {path}")
    resolved = path.resolve()
    if not resolved.is_file():
        raise ValueError(f"{label} binary is not a regular file: {path}")
    if resolved.stat().st_size == 0:
        raise ValueError(f"{label} binary is empty: {path}")
    return resolved


def assert_no_forbidden_files(stage_root: pathlib.Path) -> None:
    for path in sorted(stage_root.rglob("*")):
        if path.is_dir():
            continue
        lower_name = path.name.lower()
        if any(lower_name.endswith(suffix) for suffix in FORBIDDEN_SUFFIXES):
            raise ValueError(f"refusing to bundle forbidden asset or model file: {path.name}")


def copy_with_mode(src: pathlib.Path, dst: pathlib.Path, mode: int) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(src, dst)
    os.chmod(dst, mode)


def write_bytes_with_mode(data: bytes, dst: pathlib.Path, mode: int) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    dst.write_bytes(data)
    os.chmod(dst, mode)


def stage_release_tree(
    stage_dir: pathlib.Path,
    *,
    app_bin: pathlib.Path,
    worker_bin: pathlib.Path,
    version: str,
) -> None:
    copy_with_mode(app_bin, stage_dir / "bin/voxa", 0o755)
    copy_with_mode(worker_bin, stage_dir / "libexec/voxa/voxa-speech", 0o755)
    copy_with_mode(
        PACKAGING_DIR / "voxa.desktop",
        stage_dir / f"share/applications/{DESKTOP_ID}.desktop",
        0o644,
    )
    write_bytes_with_mode(
        render_metainfo(PACKAGING_DIR / f"{DESKTOP_ID}.metainfo.xml", version),
        stage_dir / f"share/metainfo/{DESKTOP_ID}.metainfo.xml",
        0o644,
    )
    copy_with_mode(
        PACKAGING_DIR / "voxa.svg",
        stage_dir / f"share/icons/hicolor/scalable/apps/{DESKTOP_ID}.svg",
        0o644,
    )
    copy_with_mode(REPO_ROOT / "LICENSE", stage_dir / "share/doc/voxa/LICENSE", 0o644)
    linux_doc = REPO_ROOT / "docs/linux-packaging.md"
    if linux_doc.is_file():
        copy_with_mode(linux_doc, stage_dir / "share/doc/voxa/linux-packaging.md", 0o644)
    copy_with_mode(PACKAGING_DIR / "install.sh", stage_dir / "install.sh", 0o755)
    copy_with_mode(PACKAGING_DIR / "uninstall.sh", stage_dir / "uninstall.sh", 0o755)

    assert_no_forbidden_files(stage_dir)

    checksum_lines = []
    for path in sorted(stage_dir.rglob("*")):
        if path.is_file():
            rel = path.relative_to(stage_dir).as_posix()
            checksum_lines.append(f"{sha256_file(path)}  {rel}\n")
    write_bytes_with_mode(
        "".join(checksum_lines).encode("utf-8"),
        stage_dir / "SHA256SUMS",
        0o644,
    )


def build_reproducible_tarball(
    stage_dir: pathlib.Path,
    archive_prefix: str,
    tarball_path: pathlib.Path,
    mtime: int,
) -> None:
    tarball_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = tarball_path.with_name(f".{tarball_path.name}.tmp")
    try:
        with tmp_path.open("wb") as raw_out:
            with gzip.GzipFile(
                filename="",
                mode="wb",
                fileobj=raw_out,
                compresslevel=9,
                mtime=0,
            ) as gz_out:
                with tarfile.open(
                    fileobj=gz_out,
                    mode="w",
                    format=tarfile.PAX_FORMAT,
                ) as tar:
                    entries = [stage_dir] + sorted(stage_dir.rglob("*"))
                    for path in entries:
                        rel = path.relative_to(stage_dir)
                        arcname = (
                            archive_prefix
                            if str(rel) == "."
                            else f"{archive_prefix}/{rel.as_posix()}"
                        )
                        info = tarfile.TarInfo(name=arcname)
                        info.uid = 0
                        info.gid = 0
                        info.uname = "root"
                        info.gname = "root"
                        info.mtime = mtime
                        if path.is_dir():
                            info.type = tarfile.DIRTYPE
                            info.mode = 0o755
                            tar.addfile(info)
                        else:
                            mode = stat.S_IMODE(path.stat().st_mode)
                            info.type = tarfile.REGTYPE
                            info.mode = 0o755 if (mode & 0o111) else 0o644
                            data = path.read_bytes()
                            info.size = len(data)
                            tar.addfile(info, io.BytesIO(data))
        os.replace(tmp_path, tarball_path)
    finally:
        if tmp_path.exists():
            tmp_path.unlink()


def build_appdir(
    stage_dir: pathlib.Path,
    appdir_path: pathlib.Path,
) -> None:
    if appdir_path.exists():
        shutil.rmtree(appdir_path)
    usr = appdir_path / "usr"
    for rel, mode in (
        ("bin/voxa", 0o755),
        ("libexec/voxa/voxa-speech", 0o755),
        (f"share/applications/{DESKTOP_ID}.desktop", 0o644),
        (f"share/metainfo/{DESKTOP_ID}.metainfo.xml", 0o644),
        (f"share/icons/hicolor/scalable/apps/{DESKTOP_ID}.svg", 0o644),
        ("share/doc/voxa/LICENSE", 0o644),
    ):
        copy_with_mode(stage_dir / rel, usr / rel, mode)
    if (stage_dir / "share/doc/voxa/linux-packaging.md").is_file():
        copy_with_mode(
            stage_dir / "share/doc/voxa/linux-packaging.md",
            usr / "share/doc/voxa/linux-packaging.md",
            0o644,
        )
    # AppImage top-level metadata files required by appimagetool.
    copy_with_mode(
        stage_dir / f"share/applications/{DESKTOP_ID}.desktop",
        appdir_path / f"{DESKTOP_ID}.desktop",
        0o644,
    )
    copy_with_mode(
        stage_dir / f"share/icons/hicolor/scalable/apps/{DESKTOP_ID}.svg",
        appdir_path / f"{DESKTOP_ID}.svg",
        0o644,
    )
    write_bytes_with_mode(APP_RUN_SCRIPT.encode("utf-8"), appdir_path / "AppRun", 0o755)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--app-bin",
        required=True,
        type=pathlib.Path,
        help="path to the compiled Linux voxa desktop executable",
    )
    parser.add_argument(
        "--worker-bin",
        required=True,
        type=pathlib.Path,
        help="path to the compiled Linux voxa-speech worker executable",
    )
    parser.add_argument(
        "--arch",
        required=True,
        choices=SUPPORTED_ARCHES,
        help="target Linux CPU architecture",
    )
    parser.add_argument(
        "--output-dir",
        required=True,
        type=pathlib.Path,
        help="directory where the release tarball and checksums are written",
    )
    parser.add_argument(
        "--version",
        help="override package version (defaults to Cargo.toml workspace version)",
    )
    parser.add_argument(
        "--source-date-epoch",
        type=int,
        default=None,
        help="deterministic mtime in seconds since epoch (defaults to SOURCE_DATE_EPOCH or 0)",
    )
    parser.add_argument(
        "--appdir",
        action="store_true",
        help="also emit a Voxa.AppDir tree ready for appimagetool",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    workspace_version = verify_workspace_versions(REPO_ROOT)
    version = args.version or workspace_version

    if args.source_date_epoch is not None:
        mtime = args.source_date_epoch
    else:
        env_epoch = os.environ.get("SOURCE_DATE_EPOCH", "").strip()
        mtime = int(env_epoch) if env_epoch else 0

    app_bin = validate_binary(args.app_bin, "app")
    worker_bin = validate_binary(args.worker_bin, "worker")

    archive_prefix = f"voxa-{version}-linux-{args.arch}"
    output_dir = args.output_dir.resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    tarball_path = output_dir / f"{archive_prefix}.tar.gz"
    checksum_path = output_dir / f"{archive_prefix}.tar.gz.sha256"

    with tempfile.TemporaryDirectory(prefix="voxa-linux-pkg-") as temp:
        stage_dir = pathlib.Path(temp) / archive_prefix
        stage_dir.mkdir(parents=True)
        stage_release_tree(
            stage_dir,
            app_bin=app_bin,
            worker_bin=worker_bin,
            version=version,
        )
        build_reproducible_tarball(stage_dir, archive_prefix, tarball_path, mtime)
        tarball_hash = sha256_file(tarball_path)
        checksum_path.write_text(
            f"{tarball_hash}  {tarball_path.name}\n",
            encoding="utf-8",
        )
        if args.appdir:
            build_appdir(stage_dir, output_dir / f"Voxa-{version}-{args.arch}.AppDir")

    print(tarball_path)
    return 0


if __name__ == "__main__":
    sys.exit(main())
