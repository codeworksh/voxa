#!/usr/bin/env python3
"""Verify staged cross-platform Voxa release artifacts and publish checksums.

Cross-platform (Python 3.9+, standard library only). Enforces fail-closed
release gates before publishing a staged GitHub Release:

  1. Version parity across Cargo.toml, crates/voxa-speech/Cargo.toml,
     crates/voxa-speech-client/Cargo.toml, Info.plist, and the release tag.
  2. Target completeness across all required desktop + worker targets.
  3. Byte-size and SHA-256 integrity against sidecar .sha256 files, per-target
     attestations, and any pre-existing SHA256SUMS.
  4. Signing and notarization attestation enforcement (rejecting unsigned or
     ad-hoc-signed macOS bundles and unsigned Windows installers).
  5. Privacy and hygiene checks (no symlinks, path traversal, untracked files,
     model weights, recordings, databases, or signing credentials).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import pathlib
import plistlib
import re
import sys
from typing import Any

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]

CARGO_VERSION_MANIFESTS = (
    "Cargo.toml",
    "crates/voxa-speech/Cargo.toml",
    "crates/voxa-speech-client/Cargo.toml",
)
INFO_PLIST_PATH = "Info.plist"

MANIFEST_SCHEMA_VERSION = 1
ATTESTATION_SCHEMA_VERSION = 1

SEMVER_RE = re.compile(r"^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")

# Target release matrix. Each target defines its expected versioned artifact
# filename template, platform metadata, and signing policy.
TARGET_SPECS: dict[str, dict[str, Any]] = {
    "macos-arm64": {
        "os": "macos",
        "arch": "arm64",
        "rust_target": "aarch64-apple-darwin",
        "artifact_template": "Voxa-{version}-macos-arm64.zip",
        "requires_signing": True,
        "signing_policy": "macos-developer-id",
    },
    "macos-x86_64": {
        "os": "macos",
        "arch": "x86_64",
        "rust_target": "x86_64-apple-darwin",
        "artifact_template": "Voxa-{version}-macos-x86_64.zip",
        "requires_signing": True,
        "signing_policy": "macos-developer-id",
    },
    "windows-x64": {
        "os": "windows",
        "arch": "x64",
        "rust_target": "x86_64-pc-windows-msvc",
        "artifact_template": "Voxa-{version}-x64.msi",
        "requires_signing": True,
        "signing_policy": "windows-authenticode",
    },
    "linux-x86_64": {
        "os": "linux",
        "arch": "x86_64",
        "rust_target": "x86_64-unknown-linux-gnu",
        "artifact_template": "voxa-{version}-linux-x86_64.tar.gz",
        "requires_signing": False,
        "signing_policy": "linux-checksum",
    },
    "linux-aarch64": {
        "os": "linux",
        "arch": "aarch64",
        "rust_target": "aarch64-unknown-linux-gnu",
        "artifact_template": "voxa-{version}-linux-aarch64.tar.gz",
        "requires_signing": False,
        "signing_policy": "linux-checksum",
    },
}

DEFAULT_TARGETS = tuple(TARGET_SPECS.keys())

# Extensions and filenames that must never appear in a staged release directory.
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
        ".db",
        ".sqlite",
        ".sqlite3",
        ".pem",
        ".pfx",
        ".p12",
        ".p8",
        ".key",
        ".env",
    }
)

DISALLOWED_FILENAMES = frozenset(
    {
        ".voxa-signing-identity",
        ".DS_Store",
        "Thumbs.db",
    }
)


class ReleaseError(RuntimeError):
    """Raised when a release verification gate fails."""


def normalize_version(raw: str) -> str:
    """Normalize a release version or tag (stripping a single leading 'v')."""
    cleaned = raw.strip()
    if cleaned.startswith("v") and len(cleaned) > 1 and cleaned[1].isdigit():
        cleaned = cleaned[1:]
    if not SEMVER_RE.match(cleaned):
        raise ReleaseError(f"invalid semantic version or release tag: {raw!r}")
    return cleaned


def read_cargo_version(repo_root: pathlib.Path, rel_path: str) -> str:
    manifest = repo_root / rel_path
    if not manifest.is_file():
        raise ReleaseError(f"missing manifest: {rel_path}")
    text = manifest.read_text(encoding="utf-8")
    match = re.search(r'^version\s*=\s*"([^"]+)"', text, re.MULTILINE)
    if not match:
        raise ReleaseError(f"missing package version in {rel_path}")
    return normalize_version(match.group(1))


def read_info_plist_version(repo_root: pathlib.Path) -> str:
    plist_path = repo_root / INFO_PLIST_PATH
    if not plist_path.is_file():
        raise ReleaseError(f"missing macOS Info.plist: {INFO_PLIST_PATH}")
    with plist_path.open("rb") as handle:
        data = plistlib.load(handle)
    short_version = data.get("CFBundleShortVersionString")
    if not isinstance(short_version, str) or not short_version.strip():
        raise ReleaseError("missing CFBundleShortVersionString in Info.plist")
    return normalize_version(short_version)


def verify_version_parity(
    repo_root: pathlib.Path = REPO_ROOT,
    expected_version: str | None = None,
) -> str:
    """Verify Cargo manifests and Info.plist share one version (and optional tag)."""
    versions: dict[str, str] = {}
    for rel_path in CARGO_VERSION_MANIFESTS:
        versions[rel_path] = read_cargo_version(repo_root, rel_path)
    versions[INFO_PLIST_PATH] = read_info_plist_version(repo_root)

    unique = set(versions.values())
    if len(unique) != 1:
        summary = ", ".join(f"{name}={ver}" for name, ver in versions.items())
        raise ReleaseError(f"version mismatch across repository manifests ({summary})")

    synced = next(iter(unique))
    if expected_version is not None:
        wanted = normalize_version(expected_version)
        if synced != wanted:
            raise ReleaseError(
                f"release version {wanted!r} does not match repository version {synced!r}"
            )
    return synced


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
        not isinstance(name, str)
        or not name
        or name in (".", "..")
        or "/" in name
        or "\\" in name
        or "\x00" in name
        or ":" in name
    ):
        raise ReleaseError(f"unsafe {label} filename: {name!r}")
    return name


def check_not_disallowed(path: pathlib.Path) -> None:
    if path.name in DISALLOWED_FILENAMES:
        raise ReleaseError(f"disallowed file in release stage: {path.name}")
    suffix = path.suffix.lower()
    if suffix in DISALLOWED_EXTENSIONS:
        raise ReleaseError(
            f"disallowed private, model, or credential file in release stage ({suffix}): {path.name}"
        )


def parse_sha256_sidecar(path: pathlib.Path) -> tuple[str, str]:
    if not path.is_file() or path.is_symlink():
        raise ReleaseError(f"missing or symlinked checksum sidecar: {path.name}")
    lines = [
        line.strip()
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    if len(lines) != 1:
        raise ReleaseError(
            f"checksum sidecar {path.name} must contain exactly one entry, found {len(lines)}"
        )
    parts = re.split(r"\s+", lines[0], maxsplit=1)
    if len(parts) != 2:
        raise ReleaseError(f"malformed checksum line in {path.name}: {lines[0]!r}")
    digest, filename = parts[0].lower(), parts[1].lstrip("*")
    if not SHA256_RE.match(digest):
        raise ReleaseError(f"invalid SHA-256 digest in {path.name}: {digest!r}")
    validate_single_filename(filename, "checksum")
    return digest, filename


def parse_sha256sums(path: pathlib.Path) -> dict[str, str]:
    if not path.is_file() or path.is_symlink():
        raise ReleaseError(f"missing or symlinked SHA256SUMS: {path}")
    entries: dict[str, str] = {}
    for raw_line in path.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line:
            continue
        parts = re.split(r"\s+", line, maxsplit=1)
        if len(parts) != 2:
            raise ReleaseError(f"malformed line in {path.name}: {line!r}")
        digest, filename = parts[0].lower(), parts[1].lstrip("*")
        if not SHA256_RE.match(digest):
            raise ReleaseError(f"invalid SHA-256 digest in {path.name}: {digest!r}")
        validate_single_filename(filename, "SHA256SUMS entry")
        if filename in entries:
            raise ReleaseError(f"duplicate entry in {path.name}: {filename}")
        entries[filename] = digest
    return entries


def validate_signing_attestation(
    target: str,
    signing: Any,
    *,
    allow_unsigned: bool,
) -> None:
    if not isinstance(signing, dict):
        raise ReleaseError(f"{target}: attestation missing 'signing' object")

    spec = TARGET_SPECS[target]
    policy = spec["signing_policy"]
    status = signing.get("status")
    method = signing.get("method")

    if status == "failed":
        raise ReleaseError(f"{target}: signing status is 'failed'")

    if allow_unsigned:
        return

    if policy == "macos-developer-id":
        if status != "signed":
            raise ReleaseError(
                f"{target}: macOS release artifact is unsigned (signing.status={status!r})"
            )
        if method == "adhoc" or signing.get("adhoc") is True:
            raise ReleaseError(
                f"{target}: ad-hoc signed macOS artifacts are forbidden for release publication"
            )
        if method != "developer-id":
            raise ReleaseError(
                f"{target}: macOS artifact must use Developer ID signing (found method={method!r})"
            )
        authority = signing.get("authority", "")
        if not isinstance(authority, str) or not authority.startswith(
            "Developer ID Application:"
        ):
            raise ReleaseError(
                f"{target}: invalid macOS signing authority {authority!r} "
                "(expected 'Developer ID Application: ...')"
            )
        for flag in (
            "hardened_runtime",
            "timestamped",
            "notarized",
            "stapled",
            "gatekeeper_accepted",
            "worker_signed",
        ):
            if signing.get(flag) is not True:
                raise ReleaseError(
                    f"{target}: macOS signing attestation failed required check '{flag}'"
                )
        if signing.get("app_identifier") != "sh.codework.voxa":
            raise ReleaseError(
                f"{target}: unexpected macOS app_identifier {signing.get('app_identifier')!r}"
            )
        if signing.get("worker_identifier") != "sh.codework.voxa.speech":
            raise ReleaseError(
                f"{target}: unexpected macOS worker_identifier {signing.get('worker_identifier')!r}"
            )
    elif policy == "windows-authenticode":
        if status != "signed":
            raise ReleaseError(
                f"{target}: Windows release artifact is unsigned (signing.status={status!r})"
            )
        if method != "authenticode":
            raise ReleaseError(
                f"{target}: Windows artifact must use Authenticode signing (found method={method!r})"
            )
        for flag in ("timestamped", "worker_signed"):
            if signing.get(flag) is not True:
                raise ReleaseError(
                    f"{target}: Windows signing attestation failed required check '{flag}'"
                )
    elif policy == "linux-checksum":
        if status not in ("unsigned", "signed"):
            raise ReleaseError(
                f"{target}: invalid Linux signing status {status!r} (expected 'unsigned' or 'signed')"
            )
        if status == "signed" and method not in ("gpg", "cosign"):
            raise ReleaseError(
                f"{target}: unsupported Linux signing method {method!r}"
            )
    else:
        raise ReleaseError(f"{target}: unknown signing policy {policy!r}")


def create_attestation(
    *,
    target: str,
    artifact_path: pathlib.Path,
    version: str,
    app_version: str | None = None,
    worker_version: str | None = None,
    signing: dict[str, Any],
    write_sha256: bool = True,
) -> tuple[pathlib.Path, pathlib.Path | None]:
    """Generate a sidecar .attestation.json (and optional .sha256) for an artifact."""
    if target not in TARGET_SPECS:
        raise ReleaseError(f"unsupported target {target!r}")
    if not artifact_path.is_file() or artifact_path.is_symlink():
        raise ReleaseError(f"artifact must be an existing regular file: {artifact_path}")
    check_not_disallowed(artifact_path)

    norm_ver = normalize_version(version)
    norm_app = normalize_version(app_version or norm_ver)
    norm_worker = normalize_version(worker_version or norm_ver)

    expected_name = TARGET_SPECS[target]["artifact_template"].format(version=norm_ver)
    if artifact_path.name != expected_name:
        raise ReleaseError(
            f"{target}: artifact filename {artifact_path.name!r} does not match expected {expected_name!r}"
        )

    digest, size = sha256_file(artifact_path)
    if size == 0:
        raise ReleaseError(f"{target}: artifact must not be empty: {artifact_path}")

    spec = TARGET_SPECS[target]
    attestation = {
        "schema_version": ATTESTATION_SCHEMA_VERSION,
        "product": "Voxa",
        "target": target,
        "os": spec["os"],
        "arch": spec["arch"],
        "rust_target": spec["rust_target"],
        "version": norm_ver,
        "app_version": norm_app,
        "worker_version": norm_worker,
        "artifact_name": artifact_path.name,
        "bytes": size,
        "sha256": digest,
        "signing": signing,
    }

    att_path = artifact_path.with_name(f"{artifact_path.name}.attestation.json")
    att_path.write_text(
        json.dumps(attestation, indent=2, sort_keys=False) + "\n",
        encoding="utf-8",
    )

    sha_path: pathlib.Path | None = None
    if write_sha256:
        sha_path = artifact_path.with_name(f"{artifact_path.name}.sha256")
        sha_path.write_text(f"{digest}  {artifact_path.name}\n", encoding="utf-8")

    return att_path, sha_path


def verify_staged_release(
    *,
    stage_dir: pathlib.Path,
    repo_root: pathlib.Path = REPO_ROOT,
    expected_version: str | None = None,
    required_targets: tuple[str, ...] = DEFAULT_TARGETS,
    allow_unsigned_targets: frozenset[str] = frozenset(),
    dry_run: bool = False,
    output_dir: pathlib.Path | None = None,
    write_manifests: bool = False,
) -> dict[str, Any]:
    """Validate a staged release directory and optionally emit SHA256SUMS + manifest."""
    if allow_unsigned_targets and not dry_run:
        raise ReleaseError(
            "--allow-unsigned-targets may only be used together with --dry-run"
        )

    unknown_targets = set(required_targets) - set(TARGET_SPECS)
    if unknown_targets:
        raise ReleaseError(f"unsupported targets requested: {sorted(unknown_targets)}")
    unknown_unsigned = allow_unsigned_targets - set(TARGET_SPECS)
    if unknown_unsigned:
        raise ReleaseError(
            f"unsupported targets in --allow-unsigned-targets: {sorted(unknown_unsigned)}"
        )

    version = verify_version_parity(repo_root=repo_root, expected_version=expected_version)

    if not stage_dir.is_dir():
        raise ReleaseError(f"staged release directory not found: {stage_dir}")
    canonical_stage = stage_dir.resolve(strict=True)

    # First pass: walk staged directory to reject symlinks, subdirectories, or
    # disallowed private/model/audio/credential files before doing anything else.
    observed_files: set[str] = set()
    for dirpath, dirnames, filenames in os.walk(stage_dir, followlinks=False):
        current = pathlib.Path(dirpath)
        for dirname in dirnames:
            sub = current / dirname
            if sub.is_symlink():
                raise ReleaseError(f"symlinked directory in release stage: {sub.name}")
            raise ReleaseError(
                f"unexpected subdirectory in flat release stage: {sub.relative_to(stage_dir).as_posix()}"
            )
        for filename in filenames:
            full = current / filename
            if full.is_symlink():
                raise ReleaseError(f"symlinked file in release stage: {filename}")
            resolved = full.resolve(strict=True)
            try:
                resolved.relative_to(canonical_stage)
            except ValueError as error:
                raise ReleaseError(
                    f"staged file escapes stage root: {filename}"
                ) from error
            check_not_disallowed(full)
            observed_files.add(filename)

    expected_stage_files: set[str] = set()
    artifact_records: list[dict[str, Any]] = []
    checksum_by_name: dict[str, str] = {}

    for target in required_targets:
        spec = TARGET_SPECS[target]
        artifact_name = spec["artifact_template"].format(version=version)
        sha_name = f"{artifact_name}.sha256"
        att_name = f"{artifact_name}.attestation.json"

        expected_stage_files.update((artifact_name, sha_name, att_name))

        artifact_path = stage_dir / artifact_name
        sha_path = stage_dir / sha_name
        att_path = stage_dir / att_name

        if not artifact_path.is_file():
            raise ReleaseError(
                f"missing required release artifact for {target}: {artifact_name}"
            )
        if not sha_path.is_file():
            raise ReleaseError(
                f"missing required SHA-256 sidecar for {target}: {sha_name}"
            )
        if not att_path.is_file():
            raise ReleaseError(
                f"missing required build/signing attestation for {target}: {att_name}"
            )

        actual_sha256, actual_bytes = sha256_file(artifact_path)
        if actual_bytes == 0:
            raise ReleaseError(f"{target}: artifact is empty (0 bytes): {artifact_name}")

        sidecar_sha256, sidecar_name = parse_sha256_sidecar(sha_path)
        if sidecar_name != artifact_name:
            raise ReleaseError(
                f"{target}: {sha_name} references {sidecar_name!r}, expected {artifact_name!r}"
            )
        if sidecar_sha256 != actual_sha256:
            raise ReleaseError(
                f"{target}: SHA-256 mismatch for {artifact_name} "
                f"(sidecar={sidecar_sha256}, actual={actual_sha256})"
            )

        try:
            att = json.loads(att_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError as error:
            raise ReleaseError(f"{target}: invalid JSON in {att_name}: {error}") from error

        if not isinstance(att, dict):
            raise ReleaseError(f"{target}: attestation must be a JSON object")
        if att.get("schema_version") != ATTESTATION_SCHEMA_VERSION:
            raise ReleaseError(
                f"{target}: unsupported attestation schema_version {att.get('schema_version')!r}"
            )
        if att.get("product") != "Voxa":
            raise ReleaseError(f"{target}: unexpected product {att.get('product')!r}")
        if att.get("target") != target:
            raise ReleaseError(
                f"{target}: attestation target {att.get('target')!r} does not match {target!r}"
            )
        if att.get("rust_target") != spec["rust_target"]:
            raise ReleaseError(
                f"{target}: attestation rust_target {att.get('rust_target')!r} does not match {spec['rust_target']!r}"
            )
        if att.get("artifact_name") != artifact_name:
            raise ReleaseError(
                f"{target}: attestation artifact_name {att.get('artifact_name')!r} "
                f"does not match {artifact_name!r}"
            )
        validate_single_filename(str(att.get("artifact_name", "")), "attestation artifact")

        for ver_field in ("version", "app_version", "worker_version"):
            raw_ver = att.get(ver_field)
            if not isinstance(raw_ver, str) or normalize_version(raw_ver) != version:
                raise ReleaseError(
                    f"{target}: attestation {ver_field}={raw_ver!r} does not match release version {version!r}"
                )

        if att.get("bytes") != actual_bytes:
            raise ReleaseError(
                f"{target}: byte size mismatch for {artifact_name} "
                f"(attestation={att.get('bytes')}, actual={actual_bytes})"
            )
        if att.get("sha256") != actual_sha256:
            raise ReleaseError(
                f"{target}: attestation SHA-256 mismatch for {artifact_name} "
                f"(attestation={att.get('sha256')}, actual={actual_sha256})"
            )

        validate_signing_attestation(
            target,
            att.get("signing"),
            allow_unsigned=(target in allow_unsigned_targets),
        )

        checksum_by_name[artifact_name] = actual_sha256
        artifact_records.append(
            {
                "target": target,
                "os": spec["os"],
                "arch": spec["arch"],
                "rust_target": spec["rust_target"],
                "artifact_name": artifact_name,
                "bytes": actual_bytes,
                "sha256": actual_sha256,
                "app_version": version,
                "worker_version": version,
                "signing": att["signing"],
                "unsigned_override": target in allow_unsigned_targets,
            }
        )

    # Allow pre-existing SHA256SUMS and release-manifest.json in stage_dir,
    # but verify SHA256SUMS matches every artifact if present.
    allowed_meta = {"SHA256SUMS", "release-manifest.json"}
    untracked = observed_files - expected_stage_files - allowed_meta
    if untracked:
        raise ReleaseError(
            f"unexpected untracked files in release stage: {sorted(untracked)}"
        )

    existing_sums_path = stage_dir / "SHA256SUMS"
    if existing_sums_path.exists():
        existing_sums = parse_sha256sums(existing_sums_path)
        if existing_sums != checksum_by_name:
            raise ReleaseError(
                "existing SHA256SUMS does not match verified release artifacts"
            )

    manifest = {
        "schema_version": MANIFEST_SCHEMA_VERSION,
        "product": "Voxa",
        "version": version,
        "tag": f"v{version}",
        "dry_run": dry_run,
        "targets": list(required_targets),
        "unsigned_overrides": sorted(allow_unsigned_targets),
        "artifacts": artifact_records,
    }

    sums_lines = [
        f"{checksum_by_name[name]}  {name}\n" for name in sorted(checksum_by_name)
    ]
    sums_text = "".join(sums_lines)
    manifest_text = json.dumps(manifest, indent=2, sort_keys=False) + "\n"

    dest_dir: pathlib.Path | None = output_dir
    if dest_dir is None and write_manifests:
        dest_dir = stage_dir

    if dest_dir is not None:
        dest_dir.mkdir(parents=True, exist_ok=True)
        (dest_dir / "SHA256SUMS").write_text(sums_text, encoding="utf-8")
        (dest_dir / "release-manifest.json").write_text(manifest_text, encoding="utf-8")

    return manifest


def parse_csv_targets(raw: str | None) -> list[str]:
    if not raw:
        return []
    return [item.strip() for item in raw.split(",") if item.strip()]


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    ver_cmd = subparsers.add_parser(
        "check-version",
        help="verify version parity across Cargo manifests and Info.plist",
    )
    ver_cmd.add_argument(
        "--repo-root",
        type=pathlib.Path,
        default=REPO_ROOT,
        help="path to repository root",
    )
    ver_cmd.add_argument(
        "--expected-version",
        default=None,
        help="optional version or tag (e.g. 0.1.0 or v0.1.0) that manifests must match",
    )

    att_cmd = subparsers.add_parser(
        "attest",
        help="generate a sidecar .attestation.json and .sha256 for a built artifact",
    )
    att_cmd.add_argument("--target", required=True, choices=DEFAULT_TARGETS)
    att_cmd.add_argument("--artifact", required=True, type=pathlib.Path)
    att_cmd.add_argument("--version", required=True)
    att_cmd.add_argument("--app-version", default=None)
    att_cmd.add_argument("--worker-version", default=None)
    att_cmd.add_argument(
        "--signing-status",
        required=True,
        choices=("signed", "unsigned", "failed"),
    )
    att_cmd.add_argument(
        "--signing-method",
        default="none",
        choices=("developer-id", "adhoc", "authenticode", "gpg", "cosign", "none"),
    )
    att_cmd.add_argument("--authority", default="")
    att_cmd.add_argument("--hardened-runtime", action="store_true")
    att_cmd.add_argument("--timestamped", action="store_true")
    att_cmd.add_argument("--notarized", action="store_true")
    att_cmd.add_argument("--stapled", action="store_true")
    att_cmd.add_argument("--gatekeeper-accepted", action="store_true")
    att_cmd.add_argument("--worker-signed", action="store_true")
    att_cmd.add_argument("--app-identifier", default="sh.codework.voxa")
    att_cmd.add_argument("--worker-identifier", default="sh.codework.voxa.speech")
    att_cmd.add_argument(
        "--no-sha256",
        action="store_true",
        help="do not write the sidecar .sha256 file",
    )

    verify_cmd = subparsers.add_parser(
        "verify",
        help="verify a staged release directory and generate SHA256SUMS + release-manifest.json",
    )
    verify_cmd.add_argument("--stage-dir", required=True, type=pathlib.Path)
    verify_cmd.add_argument(
        "--repo-root",
        type=pathlib.Path,
        default=REPO_ROOT,
        help="path to repository root",
    )
    verify_cmd.add_argument(
        "--expected-version",
        default=None,
        help="optional version or tag (e.g. 0.1.0 or v0.1.0)",
    )
    verify_cmd.add_argument(
        "--targets",
        default=None,
        help=f"comma-separated targets to require (default: {','.join(DEFAULT_TARGETS)})",
    )
    verify_cmd.add_argument(
        "--allow-unsigned-targets",
        default=None,
        help="comma-separated targets permitted to be unsigned (only valid with --dry-run)",
    )
    verify_cmd.add_argument(
        "--dry-run",
        action="store_true",
        help="run the full publication verification gate without publishing",
    )
    verify_cmd.add_argument(
        "--output-dir",
        type=pathlib.Path,
        default=None,
        help="directory where consolidated SHA256SUMS and release-manifest.json are written",
    )
    verify_cmd.add_argument(
        "--write-manifests",
        action="store_true",
        help="write SHA256SUMS and release-manifest.json directly into --stage-dir",
    )

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    try:
        if args.command == "check-version":
            version = verify_version_parity(
                repo_root=args.repo_root,
                expected_version=args.expected_version,
            )
            print(version)
            return 0

        if args.command == "attest":
            signing: dict[str, Any] = {
                "status": args.signing_status,
                "method": args.signing_method,
            }
            if args.authority:
                signing["authority"] = args.authority
            if args.target.startswith("macos-"):
                signing.update(
                    {
                        "hardened_runtime": args.hardened_runtime,
                        "timestamped": args.timestamped,
                        "notarized": args.notarized,
                        "stapled": args.stapled,
                        "gatekeeper_accepted": args.gatekeeper_accepted,
                        "worker_signed": args.worker_signed,
                        "app_identifier": args.app_identifier,
                        "worker_identifier": args.worker_identifier,
                    }
                )
            elif args.target.startswith("windows-"):
                signing.update(
                    {
                        "timestamped": args.timestamped,
                        "worker_signed": args.worker_signed,
                    }
                )

            att_path, sha_path = create_attestation(
                target=args.target,
                artifact_path=args.artifact,
                version=args.version,
                app_version=args.app_version,
                worker_version=args.worker_version,
                signing=signing,
                write_sha256=not args.no_sha256,
            )
            print(att_path)
            if sha_path is not None:
                print(sha_path)
            return 0

        if args.command == "verify":
            req_targets = (
                tuple(parse_csv_targets(args.targets))
                if args.targets
                else DEFAULT_TARGETS
            )
            unsigned_targets = frozenset(parse_csv_targets(args.allow_unsigned_targets))
            if unsigned_targets:
                print(
                    f"warning: dry-run signing override enabled for targets: {sorted(unsigned_targets)}",
                    file=sys.stderr,
                )
            manifest = verify_staged_release(
                stage_dir=args.stage_dir,
                repo_root=args.repo_root,
                expected_version=args.expected_version,
                required_targets=req_targets,
                allow_unsigned_targets=unsigned_targets,
                dry_run=args.dry_run,
                output_dir=args.output_dir,
                write_manifests=args.write_manifests,
            )
            mode = "dry-run" if args.dry_run else "release"
            print(
                f"verified {mode} Voxa {manifest['version']} "
                f"({len(manifest['artifacts'])} targets)"
            )
            return 0
    except ReleaseError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1

    return 1


if __name__ == "__main__":
    sys.exit(main())
