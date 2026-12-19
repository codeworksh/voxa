#!/usr/bin/env python3
"""Automated verification suite for Voxa release automation and staged gates.

Runs on macOS, Linux, and Windows using only the Python 3.9+ standard library:
  1. Verifies version parity across Cargo.toml, crates/voxa-speech/Cargo.toml,
     crates/voxa-speech-client/Cargo.toml, and Info.plist, and confirms
     mismatched manifests or release tags fail closed.
  2. Exercises a full happy-path staged release dry run across all 5 targets
     (macos-arm64, macos-x86_64, windows-x64, linux-x86_64, linux-aarch64),
     verifying consolidated SHA256SUMS and release-manifest.json output.
  3. Exercises negative dry-run gates that must fail closed:
     - missing target artifact / sidecar / attestation
     - corrupted artifact (tampered byte / SHA-256 mismatch) & stale SHA256SUMS
     - unsigned macOS artifact
     - ad-hoc signed macOS artifact
     - unnotarized / non-stapled macOS Developer ID artifact
     - unsigned Windows artifact
     - --allow-unsigned-targets rejected without --dry-run (allowed with --dry-run)
     - version mismatch between app_version, worker_version, and release version
     - disallowed private/model/audio/credential files & symlinks in stage dir
  4. Validates .github/workflows/release.yml structure and docs/release-automation.md.
"""

from __future__ import annotations

import json
import os
import pathlib
import plistlib
import shutil
import subprocess
import sys
import tempfile

REPO_ROOT = pathlib.Path(__file__).resolve().parents[1]
VERIFY_SCRIPT = REPO_ROOT / "packaging" / "release" / "verify_release.py"
WORKFLOW_PATH = REPO_ROOT / ".github" / "workflows" / "release.yml"
DOCS_PATH = REPO_ROOT / "docs" / "release-automation.md"

sys.dont_write_bytecode = True
sys.path.insert(0, str(VERIFY_SCRIPT.parent))
import verify_release as rel  # noqa: E402


def run_cli(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(VERIFY_SCRIPT), *args],
        capture_output=True,
        text=True,
        timeout=30,
        check=False,
    )


def populate_valid_stage(stage_dir: pathlib.Path, version: str) -> dict[str, pathlib.Path]:
    """Create a complete, validly signed & attested 5-target staged directory."""
    stage_dir.mkdir(parents=True, exist_ok=True)
    artifacts: dict[str, pathlib.Path] = {}

    payloads = {
        "macos-arm64": b"PK\x03\x04synthetic-macos-arm64-voxa-app",
        "macos-x86_64": b"PK\x03\x04synthetic-macos-x86_64-voxa-app",
        "windows-x64": b"\xd0\xcf\x11\xe0synthetic-windows-x64-msi",
        "linux-x86_64": b"\x1f\x8b\x08synthetic-linux-x86_64-tar-gz",
        "linux-aarch64": b"\x1f\x8b\x08synthetic-linux-aarch64-tar-gz",
    }

    for target, data in payloads.items():
        name = rel.TARGET_SPECS[target]["artifact_template"].format(version=version)
        artifact = stage_dir / name
        artifact.write_bytes(data)
        artifacts[target] = artifact

        if target.startswith("macos-"):
            res = run_cli(
                "attest",
                "--target",
                target,
                "--artifact",
                str(artifact),
                "--version",
                version,
                "--signing-status",
                "signed",
                "--signing-method",
                "developer-id",
                "--authority",
                "Developer ID Application: Codework (TEAM123456)",
                "--hardened-runtime",
                "--timestamped",
                "--notarized",
                "--stapled",
                "--gatekeeper-accepted",
                "--worker-signed",
            )
        elif target == "windows-x64":
            res = run_cli(
                "attest",
                "--target",
                target,
                "--artifact",
                str(artifact),
                "--version",
                version,
                "--signing-status",
                "signed",
                "--signing-method",
                "authenticode",
                "--timestamped",
                "--worker-signed",
            )
        else:
            res = run_cli(
                "attest",
                "--target",
                target,
                "--artifact",
                str(artifact),
                "--version",
                version,
                "--signing-status",
                "unsigned",
                "--signing-method",
                "none",
            )
        assert res.returncode == 0, (target, res.stdout, res.stderr)

    return artifacts


def test_version_parity_and_mismatch() -> str:
    # Live repository manifests must match.
    version = rel.verify_version_parity(REPO_ROOT)
    res = run_cli("check-version", "--expected-version", f"v{version}")
    assert res.returncode == 0 and res.stdout.strip() == version, res

    # Wrong expected tag must fail closed.
    bad_tag = run_cli("check-version", "--expected-version", "v99.99.99")
    assert bad_tag.returncode != 0, bad_tag
    assert "does not match repository version" in bad_tag.stderr, bad_tag.stderr

    # Synthetic repo with mismatched Info.plist must fail closed.
    with tempfile.TemporaryDirectory(prefix="voxa-rel-ver-") as tmp:
        fake_repo = pathlib.Path(tmp)
        for rel_path in rel.CARGO_VERSION_MANIFESTS:
            dst = fake_repo / rel_path
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(REPO_ROOT / rel_path, dst)
        with (REPO_ROOT / rel.INFO_PLIST_PATH).open("rb") as src:
            plist_data = plistlib.load(src)
        plist_data["CFBundleShortVersionString"] = "9.9.9"
        with (fake_repo / rel.INFO_PLIST_PATH).open("wb") as dst:
            plistlib.dump(plist_data, dst)

        mismatch = run_cli("check-version", "--repo-root", str(fake_repo))
        assert mismatch.returncode != 0, mismatch
        assert "version mismatch" in mismatch.stderr, mismatch.stderr

    return version


def test_happy_path_dry_run_and_manifest_generation(version: str) -> None:
    with tempfile.TemporaryDirectory(prefix="voxa-rel-happy-") as tmp:
        root = pathlib.Path(tmp)
        stage_dir = root / "staged"
        out_dir = root / "out"
        artifacts = populate_valid_stage(stage_dir, version)

        res = run_cli(
            "verify",
            "--stage-dir",
            str(stage_dir),
            "--output-dir",
            str(out_dir),
            "--expected-version",
            f"v{version}",
            "--dry-run",
        )
        assert res.returncode == 0, (res.stdout, res.stderr)
        assert f"verified dry-run Voxa {version} (5 targets)" in res.stdout, res.stdout

        sums_path = out_dir / "SHA256SUMS"
        manifest_path = out_dir / "release-manifest.json"
        assert sums_path.is_file() and manifest_path.is_file()

        sums = rel.parse_sha256sums(sums_path)
        assert len(sums) == 5, sums
        for target, artifact in artifacts.items():
            digest, _ = rel.sha256_file(artifact)
            assert sums[artifact.name] == digest, (target, artifact.name)

        manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
        assert manifest["schema_version"] == rel.MANIFEST_SCHEMA_VERSION
        assert manifest["product"] == "Voxa"
        assert manifest["version"] == version
        assert manifest["tag"] == f"v{version}"
        assert manifest["dry_run"] is True
        assert manifest["unsigned_overrides"] == []
        assert len(manifest["artifacts"]) == 5

        # Copy generated SHA256SUMS into stage_dir and re-verify in release mode.
        shutil.copyfile(sums_path, stage_dir / "SHA256SUMS")
        shutil.copyfile(manifest_path, stage_dir / "release-manifest.json")
        res2 = run_cli(
            "verify",
            "--stage-dir",
            str(stage_dir),
            "--expected-version",
            version,
        )
        assert res2.returncode == 0, (res2.stdout, res2.stderr)
        assert f"verified release Voxa {version} (5 targets)" in res2.stdout, res2.stdout


def test_negative_dry_run_rejections(version: str) -> None:
    with tempfile.TemporaryDirectory(prefix="voxa-rel-neg-") as tmp:
        root = pathlib.Path(tmp)

        # 1. Missing target artifact
        s_missing = root / "missing"
        arts = populate_valid_stage(s_missing, version)
        arts["macos-x86_64"].unlink()
        res = run_cli("verify", "--stage-dir", str(s_missing), "--dry-run")
        assert res.returncode != 0, res
        assert "missing required release artifact for macos-x86_64" in res.stderr, res.stderr

        # 2. Corrupted artifact (tampered byte -> SHA-256 mismatch)
        s_corrupt = root / "corrupt"
        arts = populate_valid_stage(s_corrupt, version)
        arts["macos-arm64"].write_bytes(arts["macos-arm64"].read_bytes() + b"TAMPER")
        res = run_cli("verify", "--stage-dir", str(s_corrupt), "--dry-run")
        assert res.returncode != 0, res
        assert "SHA-256 mismatch" in res.stderr, res.stderr

        # 2b. Corrupted consolidated SHA256SUMS in stage dir
        s_bad_sums = root / "bad-sums"
        populate_valid_stage(s_bad_sums, version)
        (s_bad_sums / "SHA256SUMS").write_text(
            f"{'0' * 64}  Voxa-{version}-macos-arm64.zip\n", encoding="utf-8"
        )
        res = run_cli("verify", "--stage-dir", str(s_bad_sums), "--dry-run")
        assert res.returncode != 0, res
        assert "existing SHA256SUMS does not match" in res.stderr, res.stderr

        # 3a. Unsigned macOS artifact
        s_unsigned_mac = root / "unsigned-mac"
        arts = populate_valid_stage(s_unsigned_mac, version)
        att_path = s_unsigned_mac / f"{arts['macos-arm64'].name}.attestation.json"
        att = json.loads(att_path.read_text(encoding="utf-8"))
        att["signing"]["status"] = "unsigned"
        att["signing"]["method"] = "none"
        att_path.write_text(json.dumps(att), encoding="utf-8")
        res = run_cli("verify", "--stage-dir", str(s_unsigned_mac), "--dry-run")
        assert res.returncode != 0, res
        assert "unsigned" in res.stderr, res.stderr

        # 3b. Ad-hoc signed macOS artifact
        s_adhoc_mac = root / "adhoc-mac"
        arts = populate_valid_stage(s_adhoc_mac, version)
        att_path = s_adhoc_mac / f"{arts['macos-x86_64'].name}.attestation.json"
        att = json.loads(att_path.read_text(encoding="utf-8"))
        att["signing"]["status"] = "signed"
        att["signing"]["method"] = "adhoc"
        att_path.write_text(json.dumps(att), encoding="utf-8")
        res = run_cli("verify", "--stage-dir", str(s_adhoc_mac), "--dry-run")
        assert res.returncode != 0, res
        assert "ad-hoc signed macOS artifacts are forbidden" in res.stderr, res.stderr

        # 3c. Unnotarized macOS Developer ID artifact
        s_unnotarized = root / "unnotarized-mac"
        arts = populate_valid_stage(s_unnotarized, version)
        att_path = s_unnotarized / f"{arts['macos-arm64'].name}.attestation.json"
        att = json.loads(att_path.read_text(encoding="utf-8"))
        att["signing"]["notarized"] = False
        att_path.write_text(json.dumps(att), encoding="utf-8")
        res = run_cli("verify", "--stage-dir", str(s_unnotarized), "--dry-run")
        assert res.returncode != 0, res
        assert "notarized" in res.stderr, res.stderr

        # 3d. Unsigned Windows artifact
        s_unsigned_win = root / "unsigned-win"
        arts = populate_valid_stage(s_unsigned_win, version)
        att_path = s_unsigned_win / f"{arts['windows-x64'].name}.attestation.json"
        att = json.loads(att_path.read_text(encoding="utf-8"))
        att["signing"]["status"] = "unsigned"
        att["signing"]["method"] = "none"
        att_path.write_text(json.dumps(att), encoding="utf-8")
        res = run_cli("verify", "--stage-dir", str(s_unsigned_win), "--dry-run")
        assert res.returncode != 0, res
        assert "Windows release artifact is unsigned" in res.stderr, res.stderr

        # 3e. --allow-unsigned-targets must be rejected without --dry-run
        res = run_cli(
            "verify",
            "--stage-dir",
            str(s_unsigned_win),
            "--allow-unsigned-targets",
            "windows-x64",
        )
        assert res.returncode != 0, res
        assert "may only be used together with --dry-run" in res.stderr, res.stderr

        # 3f. --allow-unsigned-targets succeeds with --dry-run and records override
        out_override = root / "out-override"
        res = run_cli(
            "verify",
            "--stage-dir",
            str(s_unsigned_win),
            "--output-dir",
            str(out_override),
            "--dry-run",
            "--allow-unsigned-targets",
            "windows-x64",
        )
        assert res.returncode == 0, (res.stdout, res.stderr)
        override_manifest = json.loads(
            (out_override / "release-manifest.json").read_text(encoding="utf-8")
        )
        assert override_manifest["unsigned_overrides"] == ["windows-x64"]

        # 4a. Worker version mismatch inside attestation
        s_ver_mismatch = root / "ver-mismatch"
        arts = populate_valid_stage(s_ver_mismatch, version)
        att_path = s_ver_mismatch / f"{arts['linux-x86_64'].name}.attestation.json"
        att = json.loads(att_path.read_text(encoding="utf-8"))
        att["worker_version"] = "0.0.1"
        att_path.write_text(json.dumps(att), encoding="utf-8")
        res = run_cli("verify", "--stage-dir", str(s_ver_mismatch), "--dry-run")
        assert res.returncode != 0, res
        assert "worker_version" in res.stderr, res.stderr

        # 4b. Disallowed private/model/audio/credential files in staged directory
        for bad_name in ("parakeet.gguf", "recording.wav", "developer.p12", "history.sqlite"):
            s_priv = root / f"priv-{bad_name}"
            populate_valid_stage(s_priv, version)
            (s_priv / bad_name).write_bytes(b"sensitive")
            res = run_cli("verify", "--stage-dir", str(s_priv), "--dry-run")
            assert res.returncode != 0, (bad_name, res)
            assert "disallowed" in res.stderr, (bad_name, res.stderr)

        # 4c. Symlink in staged directory must be rejected
        s_sym = root / "symlink"
        populate_valid_stage(s_sym, version)
        outside = root / "outside.txt"
        outside.write_text("outside", encoding="utf-8")
        link = s_sym / "leak.txt"
        try:
            os.symlink(outside, link)
        except OSError:
            pass
        else:
            res = run_cli("verify", "--stage-dir", str(s_sym), "--dry-run")
            assert res.returncode != 0, res
            assert "symlinked file" in res.stderr, res.stderr


def test_workflow_and_docs_structure() -> None:
    assert WORKFLOW_PATH.is_file(), f"missing {WORKFLOW_PATH}"
    text = WORKFLOW_PATH.read_text(encoding="utf-8")
    assert "\t" not in text, "workflow YAML must not contain tab characters"

    # Optional PyYAML parse if available in the environment.
    try:
        import yaml  # type: ignore
    except ImportError:
        yaml = None
    if yaml is not None:
        parsed = yaml.safe_load(text)
        assert isinstance(parsed, dict), "release.yml must parse to a YAML mapping"
        jobs = parsed.get("jobs", {})
        for required_job in (
            "preflight",
            "build-macos",
            "build-windows",
            "build-linux",
            "stage-and-verify",
            "publish-draft",
        ):
            assert required_job in jobs, f"missing job {required_job!r} in release.yml"
        assert "stage-and-verify" in jobs["publish-draft"].get("needs", [])

    # Structural assertions independent of PyYAML.
    for token in (
        "'v*'",
        "workflow_dispatch:",
        "dry_run:",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "packaging/release/verify_release.py",
        "packaging/macos/notarize.sh",
        r"packaging\windows\package.ps1",
        "packaging/linux/package.sh",
        "SHA256SUMS",
        "release-manifest.json",
        "gh release create",
        "--draft",
    ):
        assert token in text, f"missing expected token {token!r} in release.yml"

    # Verification gate must appear before gh release create.
    verify_idx = text.index("verify_release.py verify")
    publish_idx = text.index("gh release create")
    assert verify_idx < publish_idx, "verify_release.py gate must precede gh release create"

    # Documentation checks.
    assert DOCS_PATH.is_file(), f"missing {DOCS_PATH}"
    doc = DOCS_PATH.read_text(encoding="utf-8")
    for heading in (
        "## Target Matrix and Artifact Naming",
        "## Version Parity Contract",
        "## Staged Verification Gates",
        "## Local Dry-Run and Verification Commands",
        "## GitHub Actions Workflow and Required Secrets",
        "## Untested Platforms and Live CI Limitations",
    ):
        assert heading in doc, f"missing heading {heading!r} in docs/release-automation.md"


def main() -> int:
    version = test_version_parity_and_mismatch()
    test_happy_path_dry_run_and_manifest_generation(version)
    test_negative_dry_run_rejections(version)
    test_workflow_and_docs_structure()
    print(f"release_automation: ok ({version})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
