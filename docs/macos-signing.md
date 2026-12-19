# macOS Signing, Entitlements and Notarization

Voxa distributes thin macOS application bundles (`Voxa.app`) for Apple Silicon (`arm64`) and Intel (`x86_64`) outside the Mac App Store using Developer ID signing, Hardened Runtime, and Apple notarization.

## Bundle layout and inside-out signing

`build.sh` signs every executable inside-out (never using `codesign --deep` for signing):

1. Nested libraries and frameworks under `Contents/Frameworks/` (when present), libraries before framework bundles, with Hardened Runtime and no entitlements.
2. Nested speech worker at `Contents/Helpers/voxa-speech` with identifier `sh.codework.voxa.speech`, Hardened Runtime (`--options runtime`), and [`packaging/macos/voxa-speech.entitlements`](../packaging/macos/voxa-speech.entitlements).
3. Outer bundle `Voxa.app` (`Contents/MacOS/voxa`) with bundle identifier `sh.codework.voxa`, Hardened Runtime (`--options runtime`), and [`packaging/macos/Voxa.entitlements`](../packaging/macos/Voxa.entitlements).
4. Verification with `codesign --verify --strict --verbose=2` on `Contents/Helpers/voxa-speech` and `codesign --verify --deep --strict --verbose=2` on `Voxa.app`.

When signing with a `Developer ID Application` certificate, `build.sh` automatically enables `--timestamp` (overrideable with `VOXA_SIGN_TIMESTAMP=1` or `VOXA_SIGN_TIMESTAMP=0`). Ad hoc local builds (`VOXA_SIGNING_IDENTITY=-`) apply Hardened Runtime and the same minimal entitlements with `--timestamp=none` so offline development builds keep working without contacting Apple's timestamp server.

## Minimal entitlements

### `Voxa.app` ([`packaging/macos/Voxa.entitlements`](../packaging/macos/Voxa.entitlements))

| Entitlement | Value | Why it is required |
| --- | --- | --- |
| `com.apple.security.device.audio-input` | `true` | Required under Hardened Runtime for microphone capture (`AudioQueue` / `AVCaptureDevice`) during push-to-talk, hands-free dictation, microphone tests, and meetings. |
| `com.apple.security.automation.apple-events` | `true` | Required under Hardened Runtime to send optional Apple Events to `com.apple.Music` and `com.apple.TV` (`src/media.h`) to pause and resume playback during dictation. |

### `Contents/Helpers/voxa-speech` ([`packaging/macos/voxa-speech.entitlements`](../packaging/macos/voxa-speech.entitlements))

The speech worker has an empty `<dict/>` entitlements plist. Microphone capture stays in the main process, and the worker only reads local model files and communicates over binary-framed pipes with CPU or Metal inference.

### Explicitly forbidden entitlements

Release and local bundles must never include:

- `com.apple.security.get-task-allow` (rejected by Apple notarization)
- `com.apple.security.cs.allow-jit`
- `com.apple.security.cs.allow-unsigned-executable-memory`
- `com.apple.security.cs.disable-library-validation`
- `com.apple.security.cs.allow-dyld-environment-variables`
- `com.apple.security.cs.debugger`
- Unneeded device or personal-data entitlements (camera, contacts, calendars, location, photos)

App Sandbox (`com.apple.security.app-sandbox`) is intentionally not enabled because Voxa requires macOS Accessibility for global paste delivery and user-selected local model/audio paths.

## Required `Info.plist` usage descriptions

[`Info.plist`](../Info.plist) declares:

| Key | Purpose |
| --- | --- |
| `NSMicrophoneUsageDescription` | Prompts for microphone permission for dictation and meetings. |
| `NSAppleEventsUsageDescription` | Prompts for Automation access when pausing Music or TV during dictation. |
| `NSAudioCaptureUsageDescription` | Prompts for Screen & System Audio Recording access when capturing Mac audio in a live meeting. |

## Local development builds

Ad hoc signing (offline, no certificate required):

```sh
VOXA_SIGNING_IDENTITY=- ./build.sh --locked
python3 tests/packaging.py target/debug/Voxa.app
python3 tests/macos_signing.py target/debug/Voxa.app --require-bundle
```

For persistent local TCC grants across rebuilds, select a local code signing certificate with `security find-identity -v -p codesigning` and save its 40-character SHA-1 hash in `.voxa-signing-identity` (git-ignored).

## Developer ID signing, notarization and Gatekeeper validation

Never commit signing certificates, `.p8` API keys, or keychain credentials to the repository.

### 1. Store notarization credentials in the macOS Keychain (once per machine)

```sh
xcrun notarytool store-credentials "voxa-notary" \
  --apple-id "<apple-id-email>" \
  --team-id "<10-char-team-id>" \
  --password "<app-specific-password>"
```

For headless CI, set `VOXA_NOTARY_KEY_PATH`, `VOXA_NOTARY_KEY_ID`, and `VOXA_NOTARY_ISSUER_ID` instead of a keychain profile.

### 2. Build and sign with Developer ID

```sh
# 40-character SHA-1 hash of "Developer ID Application: ..." from `security find-identity -v -p codesigning`
VOXA_SIGNING_IDENTITY="<40-char-developer-id-hash>" ./build.sh --locked --release
python3 tests/packaging.py target/release/Voxa.app
python3 tests/macos_signing.py target/release/Voxa.app --require-bundle
```

### 3. Notarize, staple and assess with Gatekeeper

```sh
packaging/macos/notarize.sh target/release/Voxa.app --keychain-profile "voxa-notary"
```

`packaging/macos/notarize.sh` performs the following steps and fails closed on any error:

1. Verifies `Contents/Helpers/voxa-speech` and `Voxa.app` signatures (`codesign --verify --deep --strict --verbose=2`).
2. Checks `Identifier`, Hardened Runtime (`runtime`), `Developer ID Application:` authority, secure `Timestamp`, and absence of forbidden entitlements on both binaries.
3. Archives the bundle with `ditto -c -k --keepParent` and submits it via `xcrun notarytool submit ... --wait`.
4. Staples and validates the notarization ticket with `xcrun stapler staple` and `xcrun stapler validate`.
5. Verifies Gatekeeper acceptance with `spctl --assess --type exec --verbose=4`.

To re-verify an already notarized and stapled bundle without resubmitting:

```sh
packaging/macos/notarize.sh /Applications/Voxa.app --verify-only
```

## Upgrade microphone-access verification procedure

macOS TCC binds Microphone (and Accessibility) grants to the bundle's `CFBundleIdentifier` (`sh.codework.voxa`) and its code-signing designated requirement (`codesign -d -r-`), which anchors to the Developer ID Team ID. Preserving both across releases keeps microphone access working after an in-place upgrade without re-prompting or silent capture failure.

Perform this manual verification for every signed release candidate:

1. **Install version N**: Copy the notarized `Voxa.app` (version N) to `/Applications/Voxa.app`, confirm `packaging/macos/notarize.sh /Applications/Voxa.app --verify-only` passes, and launch it.
2. **Grant microphone access**: Complete **Recording → Test input** (or a short dictation) and click **Allow** on the macOS Microphone prompt. Confirm audio levels register and dictation succeeds.
3. **Quit Voxa** completely (`Command + Q`).
4. **Upgrade to version N+1**: Replace `/Applications/Voxa.app` with the notarized version N+1 bundle (signed with the same Developer ID Team ID and `CFBundleIdentifier=sh.codework.voxa`, with a higher `CFBundleVersion`).
5. **Confirm continuity**:
   - Run `packaging/macos/notarize.sh /Applications/Voxa.app --verify-only` and confirm Gatekeeper reports `accepted` (`source=Notarized Developer ID`).
   - Launch `/Applications/Voxa.app` from Finder (simulating a quarantined download if testing a downloaded ZIP/DMG).
   - Confirm macOS does **not** re-prompt for Microphone access and that **Settings → Microphone access** immediately shows **Enabled**.
   - Run **Recording → Test input** and a hold-to-talk dictation into TextEdit; verify live audio capture and transcription succeed on the first attempt.

## Automated vs. live verification

- **Automated (`tests/packaging.py` and `tests/macos_signing.py`)**: validates entitlement plists, forbidden-entitlement guardrails, `Info.plist` usage descriptions, inside-out `codesign --verify --deep --strict --verbose=2`, embedded entitlements, Hardened Runtime flags, designated requirement identifier binding, fail-closed credential checks, and mock-toolchain notarization/Gatekeeper orchestration.
- **Requires live Apple Developer credentials and macOS desktop hardware**: real `Developer ID Application` signing with Apple TSA timestamping, live `xcrun notarytool submit` / `xcrun stapler`, live Gatekeeper `spctl --assess` acceptance on a quarantined download, Intel (`x86_64`) hardware execution, and live TCC microphone upgrade testing between two notarized releases.
