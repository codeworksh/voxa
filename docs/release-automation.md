# Release Automation and Artifact Verification

Voxa automates cross-platform desktop and speech worker releases through [`.github/workflows/release.yml`](../.github/workflows/release.yml) and [`packaging/release/verify_release.py`](../packaging/release/verify_release.py). Every release is staged as a **draft GitHub Release** and must pass fail-closed completeness, version parity, SHA-256 integrity, signing, and hygiene checks before publication.

## Target Matrix and Artifact Naming

| Target ID | OS / Arch | Rust Target | Artifact Filename | Signing Gate |
| --- | --- | --- | --- | --- |
| `macos-arm64` | macOS Apple Silicon | `aarch64-apple-darwin` | `Voxa-<version>-macos-arm64.zip` | Developer ID + Hardened Runtime + Notarized + Stapled + Gatekeeper |
| `macos-x86_64` | macOS Intel | `x86_64-apple-darwin` | `Voxa-<version>-macos-x86_64.zip` | Developer ID + Hardened Runtime + Notarized + Stapled + Gatekeeper |
| `windows-x64` | Windows x64 | `x86_64-pc-windows-msvc` | `Voxa-<version>-x64.msi` | Authenticode + Timestamp + Signed Worker |
| `linux-x86_64` | Linux x86_64 | `x86_64-unknown-linux-gnu` | `voxa-<version>-linux-x86_64.tar.gz` | Reproducible archive + SHA-256 (optional GPG/cosign) |
| `linux-aarch64` | Linux aarch64 | `aarch64-unknown-linux-gnu` | `voxa-<version>-linux-aarch64.tar.gz` | Reproducible archive + SHA-256 (optional GPG/cosign) |

Each target uploads three files to the flat staging directory:
- The versioned release archive or installer
- Its sidecar `<artifact>.sha256` checksum
- Its build/signing `<artifact>.attestation.json`

After all target artifacts pass verification, `verify_release.py` emits consolidated `SHA256SUMS` and `release-manifest.json` files for publication alongside the artifacts.

## Version Parity Contract

Before building or publishing, `verify_release.py check-version` verifies that all four release manifests declare the exact same semantic version:
- `Cargo.toml` (`voxa` desktop app)
- `crates/voxa-speech/Cargo.toml` (`voxa-speech` worker)
- `crates/voxa-speech-client/Cargo.toml` (`voxa-speech-client`)
- `Info.plist` (`CFBundleShortVersionString`)

When triggered by a Git tag `v<version>` (or `--expected-version`), the tag must match the synchronized repository version.

## Staged Verification Gates

`packaging/release/verify_release.py verify` fails closed if any of the following checks fail:

1. **Completeness**: Every required target in the matrix must provide its artifact, `.sha256` sidecar, and `.attestation.json`.
2. **Integrity**: Recomputed SHA-256 digests and byte lengths must match the sidecar `.sha256`, the `.attestation.json`, and any pre-existing `SHA256SUMS`.
3. **Version Parity**: Each target's `version`, `app_version`, and `worker_version` in `.attestation.json` must equal the repository and release tag version.
4. **Signing & Notarization**:
   - macOS targets reject unsigned, ad-hoc (`-`), non-Developer-ID, unnotarized, non-stapled, or Gatekeeper-rejected builds, as well as missing Hardened Runtime or unsigned `voxa-speech` helpers.
   - Windows targets reject unsigned, untimestamped, or non-Authenticode builds.
   - `--allow-unsigned-targets` is **only** permitted alongside `--dry-run`; non-dry-run publication always enforces signing and rejects the flag.
5. **Privacy & Hygiene**: Rejects symlinks, nested subdirectories, path traversal, untracked files, empty files, and disallowed model/audio/database/credential extensions (`.gguf`, `.bin`, `.mlmodelc`, `.wav`, `.mp3`, `.sqlite`, `.db`, `.p12`, `.pfx`, `.p8`, `.pem`, `.key`, `.env`, `.voxa-signing-identity`).

## Local Dry-Run and Verification Commands

Run the automated release verification test suite (exercises happy-path dry runs and negative rejections for missing, corrupted, unsigned, ad-hoc, version-mismatched, and disallowed files):

```sh
python3 tests/release_automation.py
```

Check repository version parity directly:

```sh
python3 packaging/release/verify_release.py check-version
python3 packaging/release/verify_release.py check-version --expected-version v0.1.0
```

Run a staged directory dry-run verification:

```sh
python3 packaging/release/verify_release.py verify \
  --stage-dir dist/staged \
  --output-dir dist/release \
  --expected-version v0.1.0 \
  --dry-run
```

## GitHub Actions Workflow and Required Secrets

`.github/workflows/release.yml` runs on:
- `push` to tags matching `v*` (builds, verifies, and publishes a **draft** GitHub Release)
- `workflow_dispatch` with `dry_run` defaulting to `true` (builds and verifies without publishing)

### Required Repository Secrets (for signed releases)

| Secret | Platform | Purpose |
| --- | --- | --- |
| `MACOS_CERT_P12_B64` | macOS | Base64-encoded Developer ID Application `.p12` certificate |
| `MACOS_CERT_PASSWORD` | macOS | Password for `MACOS_CERT_P12_B64` |
| `MACOS_SIGNING_IDENTITY` | macOS | 40-character SHA-1 hash of the Developer ID Application identity |
| `VOXA_NOTARY_KEY_B64` | macOS | Base64-encoded App Store Connect `.p8` API key |
| `VOXA_NOTARY_KEY_ID` | macOS | App Store Connect API key ID |
| `VOXA_NOTARY_ISSUER_ID` | macOS | App Store Connect issuer UUID |
| `WINDOWS_CERT_PFX_B64` | Windows | Base64-encoded Authenticode `.pfx` certificate |
| `WINDOWS_CERT_PASSWORD` | Windows | Password for `WINDOWS_CERT_PFX_B64` |

Secrets are never printed to logs. Temporary certificate and `.p8` key files are created under `$RUNNER_TEMP` and removed immediately after import or submission.

### Promoting a Staged Release

1. Trigger a tag push (`git tag vX.Y.Z && git push origin vX.Y.Z`) or run `workflow_dispatch` with `dry_run: false`.
2. Wait for `stage-and-verify` and `publish-draft` to succeed.
3. Inspect the generated draft GitHub Release, download `SHA256SUMS` and `release-manifest.json`, and smoke-test target installers.
4. Publish the draft release from GitHub Releases.

## Untested Platforms and Live CI Limitations

- Live GitHub Actions execution of `.github/workflows/release.yml` across `macos-15`, `macos-15-intel`, `windows-latest`, `ubuntu-latest`, and `ubuntu-24.04-arm` requires repository secrets and has not been executed in a live GitHub Actions run from local verification.
- End-to-end Windows MSI compilation (`wix build`) and Authenticode signing (`signtool.exe`), as well as native Linux desktop binary compilation (`target/<triple>/release/voxa`), remain untested on Windows and Linux runners until the cross-platform GPUI desktop binary lands on those targets.
- Real Apple Developer ID signing and notarization (`xcrun notarytool`) require live Apple Developer credentials and are verified locally via mock/dry-run gates.
