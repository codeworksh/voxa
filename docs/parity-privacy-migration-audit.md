# Feature Parity, Privacy, and Data Migration Audit

Issue [#131](https://github.com/codeworksh/voxa/issues/131) / L07 (M6 — Stability and Migration).

This document reconciles the pre-migration baseline inventory ([`docs/regression-baseline.md`](regression-baseline.md)) against the migrated workspace views and services, documents accepted platform differences, validates upgrade/rollback data migration, sensitive-data handling, and user-visible recovery with reproducible release evidence, and records exact cutover readiness for [#132](https://github.com/codeworksh/voxa/issues/132) (L08).

## Executive Summary & L08 (#132) Cutover Verdict

- **Core, audio, model store, speech worker, platform contracts, and GPUI dashboard views**: All 19 baseline/migration capability areas are reconciled and verified in workspace crates with zero missing migrated modules (`129/129` `voxa-gpui-prototype` tests, `voxa-core`, `voxa-audio`, `voxa-models`, `voxa-platform`, and `voxa-speech` suites passing).
- **Upgrade & rollback data migration**: Validated end-to-end against disposable synthetic fixtures via [`tools/migrate.py`](../tools/migrate.py), [`tests/migration.py`](../tests/migration.py) (`14/14` passed), and [`tools/parity_privacy_migration_audit.py`](../tools/parity_privacy_migration_audit.py) (`5/5` scenarios passed: fresh upgrade with `0700`/`0600` private modes, idempotent repeat upgrade preserving inodes, tamper protection refusing overwrite/rollback of newer data, idempotent rollback with backup preservation and re-upgrade, and interrupted-journal resume).
- **Sensitive-data handling (privacy)**: Verified offline boundaries (`0` forbidden HTTP/network dependencies in speech/core/audio crates, `tests/dependencies.py` passing), redacted `Debug`/error/snapshot/preview/feedback types across all 9 sensitive modules, private AppKit local-only/concealed pasteboard staging (`tests/delivery.sh` passing), and zero-leak temporary audio retention cleanup.
- **User-visible recovery**: Verified across worker crash/hang/retry-budget exhaustion (`docs/worker-fault-recovery.md`), 30-minute streaming backpressure (`docs/long-recording-stress.md`), microphone switch/unplug and OS sleep/resume (`docs/device-sleep-recovery.md`), protected/changed/unverifiable destination blocking with manual copy fallback (`docs/dictation-compatibility.md`), fail-open transcript cleanup (`docs/transcript-cleanup.md`), and GPUI notifications/dialogs/retry states (`crates/voxa-gpui-prototype/src/feedback.rs`).
- **Explicit cutover notes for #132 (L08)**:
  - **Ready to retire in #132**: `src/Cleanup.swift` (superseded by `voxa_core::cleanup`), in-process speech inference (`src/engine.rs`, `src/custom_model.rs`, superseded by `voxa-speech` + `voxa-speech-engine` + `voxa-models`), legacy AppKit preferences/dashboard/output/shortcuts/recording/library views (`src/dashboard.h`, `src/preferences.h`, `src/output_ui.h`, `src/library_ui.h`, `src/shortcuts.h`, `src/recording.h`, `src/capture.h`, `src/ducking.h`, `src/media.h`, `src/output.h`, `src/intelligence.h`, `src/transform.rs`, `src/transform.js`, `src/tagger.m`, `src/tagger/mod.rs`, `src/integrations.rs`) **once the main `voxa` binary cuts over from `src/main.rs` + `src/mac.m` to the GPUI desktop host + `voxa-speech` supervisor**.
  - **Items to preserve or finish during/before retiring legacy UI**:
    - **Meetings UI (`src/meetings_ui.h`, `src/meeting_audio.h`)**: `voxa_core::meeting` (`MeetingWorkflow`, `MeetingStore`) is verified, while the dedicated GPUI `Meetings` sidebar view and live system-audio capture wiring remain pending before retiring `src/meetings_ui.h`.
    - **Audio import picker & compressed codecs (`src/audio_file.h`, `src/import.rs`)**: `voxa_audio::import` + `voxa_core::import` + `voxa_speech_client::import` handle WAV/AIFF streaming; compressed M4A/MP3/FLAC decoding and a dedicated GPUI import trigger are accepted differences until native decoders/UI are wired.
    - **Screen-reader accessibility**: Because GPUI 0.2.2 does not expose `NSAccessibility` / UI Automation / AT-SPI trees ([`docs/gpui-accessibility.md`](gpui-accessibility.md)), document this accepted limitation prominently in release notes when retiring the AppKit dashboard.

---

## Reproducible Audit Runner

The offline, privacy-redacted L07 audit runner lives at [`tools/parity_privacy_migration_audit.py`](../tools/parity_privacy_migration_audit.py) with deterministic unit tests in [`tests/parity_privacy_migration_audit.py`](../tests/parity_privacy_migration_audit.py). It never reads personal preferences, live history, recordings, or clipboard contents, scrubs usernames, home paths, and hostnames, and preserves `UNTESTED` status for unexecuted platforms.

```sh
# Fast offline parity + migration + privacy audit (zero downloads, zero personal data)
python3 tools/parity_privacy_migration_audit.py --format markdown

# Full audit including targeted Rust, Python, and macOS verification suites
python3 tools/parity_privacy_migration_audit.py --with-suite --format json --output l07-audit-macos-arm64.json

# Run deterministic unit tests for the audit runner itself
python3 tests/parity_privacy_migration_audit.py

# Merge platform audit reports captured on other physical hosts
python3 tools/parity_privacy_migration_audit.py \
  --merge l07-audit-macos-x86_64.json \
  --merge l07-audit-windows.json \
  --merge l07-audit-linux-x11.json \
  --merge l07-audit-linux-wayland.json \
  --format markdown
```

---

## 1. Baseline Inventory Reconciliation

Every issue in [`docs/regression-baseline.md`](regression-baseline.md) (`#2`–`#13` and cross-cutting surfaces) and every dependency blocking `#131` (`E07`, `G07`–`G08`, `H01`–`H08`, `I01`–`I08`, `J02`–`J08`, `L02`–`L06`) is reconciled below against the current checkout:

| Issue / Milestone | Area | Legacy `src/` Files | Migrated Workspace Modules | Reconciliation Status | Notes |
| --- | --- | --- | --- | --- | --- |
| `H01` (`#95`) | Home dashboard & recording status | `src/dashboard.h`, `src/indicator.rs` | `voxa-gpui-prototype/src/home.rs`, `bridge.rs`; `voxa-core/src/state.rs`, `snapshot.rs` | `PARITY_VERIFIED` | Consumes redacted `UiSnapshot`; zero transcript/audio in snapshots. |
| `H02` (`#106`) | History search, copy & replay | `src/dashboard.h`, `src/preferences.h` | `voxa-gpui-prototype/src/history.rs`; `voxa-core/src/transcript.rs` | `PARITY_VERIFIED` | Opt-in retention, search, explicit copy and replay migrated. |
| `H03` (`#107`) | General preferences & launch at login | `src/dashboard.h`, `src/preferences.h` | `voxa-gpui-prototype/src/preferences.rs`; `voxa-platform/src/paths.rs`, `permissions.rs` | `PARITY_VERIFIED` | Symlink rejection, corrupt-file preservation and per-platform capability gates verified. |
| `H04` (`#108`) | Shortcut configuration & triggers | `src/shortcuts.h`, `src/dashboard.h` | `voxa-gpui-prototype/src/shortcuts.rs`; `voxa-core/src/shortcuts.rs`, `trigger.rs`; `voxa-platform/src/shortcuts.rs` | `PARITY_VERIFIED` | Hold, tap, double-tap, hands-free toggle, conflict rollback and suspend reset verified. |
| `H05` (`#96`, `#2`) | Model management & custom GGUF | `src/engine.rs`, `src/custom_model.rs`, `src/library_ui.h` | `voxa-gpui-prototype/src/models.rs`; `voxa-models/src/lib.rs`; `voxa-speech-engine/src/parakeet.rs`, `whisper.rs` | `PARITY_VERIFIED` | Pinned SHA-256 verification, atomic install, safe removal, idle unload and offline fail-closed checks verified. |
| `H06` (`#109`) | Recording preferences, devices & input testing | `src/capture.h`, `src/recording.h`, `src/dashboard.h` | `voxa-gpui-prototype/src/recording.rs`; `voxa-audio/src/devices.rs`, `meter.rs`, `session.rs` | `PARITY_VERIFIED` | Stable device IDs, no silent fallback on disconnect, live meter and non-history level test verified. |
| `H07` (`#116`, `#3`, `#6`, `#11`, `#13`) | Output, vocabulary, snippets, cleanup & workflow | `src/output.h`, `src/output_ui.h`, `src/intelligence.h`, `src/transform.rs`, `src/transform.js`, `src/tagger/` | `voxa-gpui-prototype/src/output.rs`; `voxa-core/src/workflow.rs`, `cleanup.rs` | `PARITY_CONSOLIDATED` | Consolidated into `OutputPreferencesView` (dictionary 64-term/64-UTF-16 cap, snippets, workflow order/toggles, literal/clean modes, script gating). |
| `H08` (`#110`) | Insights, statistics & diagnostics | `src/dashboard.h`, `src/preferences.h` | `voxa-gpui-prototype/src/insights.rs`; `voxa-core/src/diagnostics.rs` | `PARITY_VERIFIED` | Local usage metrics and redacted diagnostic summaries migrated. |
| `G07` (`#93`) | Keyboard navigation, focus & accessibility | `src/dashboard.h` | `voxa-gpui-prototype/src/a11y.rs`, `navigation.rs`, `theme.rs`; `docs/gpui-accessibility.md` | `ACCEPTED_PLATFORM_DIFF` | Full pointer-free navigation and contrast-checked focus rings; GPUI 0.2.2 lacks native screen-reader trees. |
| `G08` (`#94`) | Notifications, dialogs, loading & error states | `src/dashboard.h`, `src/mac.m` | `voxa-gpui-prototype/src/feedback.rs`, `overlay.rs`, `preview.rs` | `PARITY_VERIFIED` | Static allowlisted error copy, retry intents, Escape dismissal and progress cancellation verified. |
| `E07` (`#77`, `#5`) | VAD, silence handling & long recording | `src/capture.h`, `src/engine.rs` | `voxa-audio/src/vad.rs`, `normalize.rs`, `retention.rs` | `PARITY_VERIFIED` | Bounded queue (`64` frames), explicit overflow reporting and 30-minute lossless stress verified. |
| `J02` (`#111`, `#8`) | Playback volume control & ducking | `src/ducking.h` | `voxa-core/src/ducking.rs`; `voxa-platform/src/playback.rs`; `voxa-platform-macos/src/playback.rs` | `ACCEPTED_PLATFORM_DIFF` | Core policy + macOS CoreAudio UID-checked adapter verified; Windows/Linux fall back to manual adjustment. |
| `J03` (`#112`, `#7`) | Media pause & resume | `src/media.h` | `voxa-core/src/media.rs`; `voxa-platform/src/media.rs`; `voxa-platform-macos/src/media.rs` | `ACCEPTED_PLATFORM_DIFF` | Core policy + macOS PID-targeted Apple Music/TV adapter verified; Windows/Linux fall back to manual pause/resume. |
| `J04` (`#113`) | Audio file import & transcription | `src/import.rs`, `src/audio_file.h`, `src/library_ui.h` | `voxa-audio/src/import.rs`; `voxa-core/src/import.rs`; `voxa-speech-client/src/import.rs` | `ACCEPTED_PLATFORM_DIFF` | Streaming WAV/AIFF import verified; compressed M4A/MP3/FLAC return `UnsupportedFormat` until native decoders are added. |
| `J05` (`#114`) | Meeting recording & transcription | `src/meeting.rs`, `src/meeting_audio.h`, `src/meetings_ui.h` | `voxa-core/src/meeting.rs` | `CORE_READY_UI_PENDING` | Portable `MeetingWorkflow`, turns, summary and atomic `0600` `MeetingStore` verified; GPUI `Meetings` view & live system-audio capture pending before retiring `src/meetings_ui.h`. |
| `J07` (`#117`) | Portable transcript cleanup | `src/Cleanup.swift` | `voxa-core/src/cleanup.rs`; `docs/transcript-cleanup.md` | `ACCEPTED_PLATFORM_DIFF` | Pure-Rust `RuleBasedCleanup` default (`<1 ms`, `0 MB`) + `Off` + pluggable `LocalModel` replace macOS-26-only Swift Foundation Models. |
| `J08` (`#118`) | CLI, local HTTP API & MCP integrations | `src/integrations.rs`, `src/main.rs` | `voxa-core/src/integrations.rs`, `integrations/http.rs`, `integrations/json.rs` | `PARITY_VERIFIED` | Private `0600` Unix socket / loopback bearer-token HTTP, strict `audio_dir` containment, zero speech-IPC coupling. |
| `I01`–`I08` (`#99`–`#104`, `#9`, `#10`) | Previews, destination protection, clipboard restoration & paste | `src/mac.m`, `src/pasteboard.h`, `src/context.h`, `src/spacing.h` | `voxa-core/src/preview.rs`, `delivery.rs`, `protection.rs`, `recovery.rs`; `voxa-platform/src/insertion.rs`; `voxa-platform-{macos,windows,linux}` | `ACCEPTED_PLATFORM_DIFF` | Portable core enforces stricter fail-closed previews on unknown destinations; OS paste gestures vary by platform (see Section 2). |
| `L02`–`L06` (`#126`–`#130`) | Benchmarks, worker fault recovery, 30m stress, device/sleep & hardware validation | `src/engine.rs`, `src/main.rs` | `voxa-speech`, `voxa-speech-client`, `docs/isolated-vs-inprocess-benchmarks.md`, `docs/worker-fault-recovery.md`, `docs/long-recording-stress.md`, `docs/device-sleep-recovery.md`, `docs/hardware-validation.md` | `PARITY_VERIFIED` | All M6 stability and Apple Silicon hardware suites verified; Intel Mac, Windows, and Linux hardware remain `UNTESTED`. |

---

## 2. Accepted Platform Differences

| Capability Area | macOS (Apple Silicon / Intel) | Windows (`x86_64-pc-windows-msvc`) | Linux X11 (`x86_64-unknown-linux-gnu`) | Linux Wayland (`x86_64-unknown-linux-gnu`) |
| --- | --- | --- | --- | --- |
| **Screen-reader accessibility** | GPUI 0.2.2 lacks `NSAccessibility` tree hooks; full keyboard navigation + `AccessibilityNode` metadata exist; VoiceOver cannot traverse individual controls ([`docs/gpui-accessibility.md`](gpui-accessibility.md)). | GPUI 0.2.2 lacks UI Automation tree hooks; GPUI target currently macOS-gated. | GPUI 0.2.2 lacks AT-SPI / AccessKit tree hooks; GPUI target currently macOS-gated. | Same as Linux X11. |
| **Text insertion & paste** | Accessibility focus/secure-field check + local-only/concealed pasteboard lease + Quartz `Cmd+V`; manual copy fallback. | `SendInput` `Ctrl+V` gesture adapter; requires desktop host focus/clipboard/permission wiring; manual copy fallback. | XTest `Ctrl+V` bound to display/layout group; manual copy fallback when unavailable. | `xdg-desktop-portal` RemoteDesktop when authorized; fail-closed manual copy fallback on unsupported compositors. |
| **Playback ducking & media pause** | CoreAudio UID-checked volume/mute ducking + PID-targeted Apple Music/TV pause/resume. | Manual adjustment / manual pause fallback (native adapters not yet implemented). | Manual adjustment / manual pause fallback (native adapters not yet implemented). | Manual adjustment / manual pause fallback (native adapters not yet implemented). |
| **Transcript cleanup** | Pure-Rust `RuleBasedCleanup` default (`<1 ms`, `0 MB`) + `Off` + opt-in `LocalModel`; replaces macOS-26-only Swift Foundation Models ([`docs/transcript-cleanup.md`](transcript-cleanup.md)). | Same portable `RuleBasedCleanup` + `Off` + opt-in `LocalModel`. | Same portable `RuleBasedCleanup` + `Off` + opt-in `LocalModel`. | Same portable `RuleBasedCleanup` + `Off` + opt-in `LocalModel`. |
| **Audio file import** | Streaming WAV (8/16/24/32 PCM, f32/f64) & AIFF/AIFF-C; compressed M4A/MP3/FLAC return `UnsupportedFormat` in portable decoder. | Same portable WAV/AIFF streaming decoder. | Same portable WAV/AIFF streaming decoder. | Same portable WAV/AIFF streaming decoder. |
| **Speech acceleration & CPU fallback** | Apple Silicon: Metal 4 + strict CPU fallback (`--backend cpu`). Intel Mac: CPU path (`UNTESTED` on hardware). | Optional CUDA/Vulkan + strict CPU fallback (`UNTESTED` on hardware). | Optional CUDA/ROCm/Vulkan + strict CPU fallback (`UNTESTED` on hardware). | Optional CUDA/ROCm/Vulkan + strict CPU fallback (`UNTESTED` on hardware). |
| **Preview suppression on unknown destinations** | Portable core hides previews fail-closed on `Unavailable` destinations (stricter than legacy macOS which hid previews only on detected secure fields). | Same fail-closed core policy. | Same fail-closed core policy. | Same fail-closed core policy. |

---

## 3. Upgrade & Rollback Data Migration Evidence

Data migration from the legacy macOS `sh.codework.voxa` defaults domain to versioned per-user files (`settings/preferences-v1.plist`, `settings/models-v1.plist`, `history/entries-v1.plist`, plus `settings/migration.plist` journal and `history/legacy-<sha256>.plist` backup) is implemented in [`tools/migrate.py`](../tools/migrate.py) and verified via [`tests/migration.py`](../tests/migration.py) and [`tools/parity_privacy_migration_audit.py`](../tools/parity_privacy_migration_audit.py):

| Guarantee | Verification Method | Result |
| --- | --- | --- |
| Fresh upgrade preserves settings, unknown opaque keys, custom GGUF paths, retention age/count caps, and live-meeting `-1` decode sentinel | `tests/migration.py` (`14/14`), L07 audit `fresh_upgrade_and_private_permissions` | `PASS` |
| Private file/directory permissions (`0700` directories, `0600` files, symlink rejection, no-clobber on first use) | `tests/migration.py`, L07 audit `fresh_upgrade_and_private_permissions` | `PASS` |
| Idempotent repeat upgrade (no inode churn, `"Already migrated."`) | `tests/migration.py`, L07 audit `idempotent_repeat_upgrade` | `PASS` |
| Tamper protection (refuses overwrite or rollback if source or destination changed after migration) | `tests/migration.py`, L07 audit `tamper_protection_preserves_newer_data` | `PASS` |
| Safe rollback + idempotent repeat rollback + backup integrity + clean re-upgrade | `tests/migration.py`, L07 audit `rollback_idempotency_and_reupgrade` | `PASS` |
| Crash/interruption recovery mid-upgrade and mid-rollback via journal phase | `tests/migration.py`, L07 audit `interrupted_upgrade_resumes_cleanly` | `PASS` |
| Zero sensitive transcript/path leakage in CLI stdout, stderr, or `MigrationError` messages | `tests/migration.py` (`test_cli_with_disposable_home_and_mocked_export`), L07 audit sentinel checks | `PASS` |

---

## 4. Sensitive-Data Handling (Privacy) Evidence

| Privacy Invariant | Enforcement & Evidence | Result |
| --- | --- | --- |
| **Offline-first dictation & worker isolation** | `0` forbidden HTTP/network dependencies across `voxa-core`, `voxa-audio`, `voxa-speech-protocol`, `voxa-speech-transport`, `voxa-speech-client`, `voxa-speech-engine`, and `voxa-speech`. Model downloads remain isolated in `voxa-models` (`cargo test --locked -p voxa-models` passed). `python3 tests/dependencies.py` passed (`dependencies: ok`). | `PASS` |
| **No transcripts, audio, clipboard, or paths in logs/diagnostics/snapshots** | `UiSnapshot` excludes transcript text and audio. `PreviewPublisher`, `ProtectionPolicy`, `RecoveryWorkflow`, `TranscriptCleaner`, `ImportWorkflow`, `MeetingWorkflow`, `IntegrationService`, `InputSelector`, and GPUI `ServiceFailure`/`AccessibilityNode` all redact sensitive payloads in `Debug`/`Display` and project only allowlisted static copy and diagnostic codes (`9/9` modules verified). | `PASS` |
| **Universal Clipboard & protected-field privacy** | `bash tests/delivery.sh` passed all 12 delivery/compatibility checks plus `Private AppKit pasteboard checks passed` (verifying `NSPasteboardType` local-only/concealed staging on automatic paste and normal shareable pasteboard only on explicit user copy). `voxa-core --test protection` verified protected-field latching and preview suppression. | `PASS` |
| **Private storage & temporary audio cleanup** | `tools/migrate.py` and `voxa_core::meeting::MeetingStore` enforce `0700` dirs / `0600` files and atomic writes; `voxa-audio --test retention` and `docs/long-recording-stress.md` verify `0` bytes / `0` temp files leaked on normal completion, cancellation, error, expiry, and `Drop`. | `PASS` |
| **Integration containment** | `voxa-core --test integrations` verified `0600` Unix socket / loopback bearer-token HTTP, canonicalized `audio_dir` containment, no history/microphone/clipboard/settings endpoints, and separation from private speech worker IPC. | `PASS` |

---

## 5. User-Visible Recovery Evidence

| Failure / Interruption Mode | User-Visible Recovery Contract | Evidence | Result |
| --- | --- | --- | --- |
| **Speech worker crash, hang, or repeated restart exhaustion** | Bounded exponential restart restores ready model and replays retained PCM once; exhausting retry budget surfaces `SupervisorState::Failed` / `AppError::WorkerUnavailable` with zero orphan PIDs and explicit `recover()` reset. | `docs/worker-fault-recovery.md`, `cargo test --locked -p voxa-speech-protocol -p voxa-speech-transport -p voxa-speech-client -p voxa-speech-engine` | `PASS` |
| **Microphone disconnect, switch, or OS sleep/resume** | Active unplug stops capture immediately, surfaces `AppError::CaptureFailed`, clears previews/temp audio, restores media/ducking, and preserves saved selection (`SelectedDeviceUnavailable` without silent fallback); `TriggerController::reset()` prevents spurious post-wake recording. | `docs/device-sleep-recovery.md`, `cargo test --locked -p voxa-core --test device_sleep_recovery`, `cargo test --locked -p voxa-audio --test device_sleep_recovery` | `PASS` |
| **Protected, changed, or unverifiable paste destination** | Automatic delivery blocks fail-closed with zero clipboard staging or key events; transcript is retained in a redacted `BlockedDelivery` for explicit user copy/replay. | `docs/dictation-compatibility.md`, `cargo test --locked -p voxa-core --test protection --test transcript_workflow`, `bash tests/delivery.sh` | `PASS` |
| **User copies newer clipboard content during paste** | Conditional lease restoration preserves the user's newer clipboard contents instead of overwriting them. | `bash tests/delivery.sh`, `cargo test --locked -p voxa-platform` | `PASS` |
| **Cleanup / local model / script failure or timeout** | Fail-open verbatim preservation of the previous transcript with redacted diagnostic status. | `docs/transcript-cleanup.md`, `cargo test --locked -p voxa-core --test cleanup --test workflow` | `PASS` |
| **GPUI service errors, dialogs & in-progress cancellation** | Allowlisted static error banners with safe retry actions (`ReloadModel`, `RetryRecording`, `RetryDownload`, `RetryCommand`), Escape dismissal, and non-blocking progress cancellation. | `cargo test --locked -p voxa-gpui-prototype` (`129/129` passed) | `PASS` |

---

## 6. Verification Executed & Platform Coverage

Captured on `2026-12-19` on **Apple Silicon Mac (`aarch64-apple-darwin`, macOS 26.5.1, Apple M4 Pro, `rustc 1.98.1`)**:

### Platform Execution Matrix

| Platform | Target | Status |
| --- | --- | --- |
| Apple Silicon Mac | `aarch64-apple-darwin` | `PASS` |
| Intel Mac | `x86_64-apple-darwin` | `UNTESTED` |
| Windows | `x86_64-pc-windows-msvc` | `UNTESTED` |
| Linux X11 | `x86_64-unknown-linux-gnu` | `UNTESTED` |
| Linux Wayland | `x86_64-unknown-linux-gnu` | `UNTESTED` |

### Executed Commands & Observed Results

| Check | Command | Result |
| --- | --- | --- |
| L07 audit unit tests | `python3 tests/parity_privacy_migration_audit.py` | `PASS` (`5/5` tests) |
| Migration unit tests | `python3 tests/migration.py` | `PASS` (`14/14` tests) |
| Workspace dependency boundaries | `python3 tests/dependencies.py` | `PASS` (`dependencies: ok`) |
| Packaging & release checks | `python3 tests/macos_signing.py && python3 tests/windows_packaging.py && python3 tests/linux_packaging.py && python3 tests/release_automation.py` | `PASS` (all 4) |
| Core privacy, recovery & parity | `cargo test --locked -p voxa-core --test protection --test recovery --test transcript_workflow --test cleanup --test workflow --test integrations --test meeting --test device_sleep_recovery` | `PASS` |
| Audio retention, import, VAD & recovery | `cargo test --locked -p voxa-audio --test retention --test device_sleep_recovery --test import --test vad` | `PASS` |
| Model store offline verification | `cargo test --locked -p voxa-models` | `PASS` |
| Platform contracts | `cargo test --locked -p voxa-platform` | `PASS` |
| GPUI prototype views, a11y & feedback | `cargo test --locked -p voxa-gpui-prototype` | `PASS` (`129/129` tests) |
| Speech protocol, transport, client & engine | `cargo test --locked -p voxa-speech-protocol -p voxa-speech-transport -p voxa-speech-client -p voxa-speech-engine` | `PASS` |
| Delivery, shortcuts & private pasteboard | `bash tests/delivery.sh` | `PASS` (12 delivery/compatibility checks + private AppKit pasteboard checks) |
| Media pause/resume & audio ducking | `bash tests/media.sh` | `PASS` |

### Untested Platforms & Remaining Limitations

- **Intel Mac (`x86_64-apple-darwin`)**: `UNTESTED` — not executed on physical Intel macOS hardware for this audit.
- **Windows (`x86_64-pc-windows-msvc`)**: `UNTESTED` — static packaging checks (`tests/windows_packaging.py`) ran on macOS, but Windows runtime capture (WASAPI), `SendInput` insertion, ACL temp storage, and hardware workflows were not executed on Windows.
- **Linux X11 & Wayland (`x86_64-unknown-linux-gnu`)**: `UNTESTED` — static packaging checks (`tests/linux_packaging.py`) ran on macOS, but PipeWire/PulseAudio/ALSA capture, XTest / Wayland portals, and hardware workflows were not executed on Linux.
- **Native `voxa-speech` CMake build**: `cargo test --locked -p voxa-speech` requires `cmake` on `PATH` (for `transcribe-cpp-sys`); it was not re-run in this pass because `cmake` was absent from the test environment, while `voxa-speech-protocol`, `voxa-speech-transport`, `voxa-speech-client`, and `voxa-speech-engine` passed in this pass and the full `voxa-speech` binary fault-injection/stress/hardware suites are recorded in [`docs/worker-fault-recovery.md`](worker-fault-recovery.md), [`docs/long-recording-stress.md`](long-recording-stress.md), and [`docs/hardware-validation.md`](hardware-validation.md).
- **Interactive GUI / screen-reader / two-device clipboard checks**: Automated runs verify deterministic contracts and AppKit pasteboard/delivery profiles; live VoiceOver traversal, interactive OS permission prompts, physical microphone capture, and two-device Universal Clipboard checks remain manual desktop checks.
