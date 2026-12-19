# Device Switching, Disconnection and Sleep Recovery

This document records the verification matrix, invariants, code fixes, and results for GitHub issue #129 (`[L05] Test device switching, disconnection and sleep recovery`).

## Scenario Matrix (2 × 3)

All automated tests run deterministically with `TestSignalBackend`, `TestInputDevices`, private temporary retention directories, and fake media/playback adapters—no live microphone hardware, real model weights, personal recordings, or network access are used.

| Event | While Idle | While Recording |
| --- | --- | --- |
| **Microphone switch** | `voxa-audio`: `mic_switch_while_idle_uses_newly_selected_mic_on_next_recording`<br>`voxa-core`: `mic_switch_notifications_while_idle_and_recording_never_stick_indicator`<br>Switching between explicit inputs or `SystemDefault` updates `InputSelector` cleanly; the next recording opens the newly selected input starting at sequence `0`. | `voxa-audio`: `mic_switch_while_recording_does_not_corrupt_active_session_and_applies_to_next`<br>`voxa-core`: `mic_switch_notifications_while_idle_and_recording_never_stick_indicator`<br>A second start while active is explicitly rejected (`SessionError::AlreadyRecording`); unplugging an unrelated input does not disturb the active stream; stopping/completing returns the indicator to `Idle`, and the next recording opens the newly selected input. |
| **Microphone unplug & reconnect** | `voxa-audio`: `mic_unplug_while_idle_preserves_selection_fails_explicitly_and_recovers_on_reconnect_or_switch`<br>Unplugging the selected input preserves the saved selection with `InputSelectionStatus::Disconnected` (no silent fallback); starting fails with `CaptureError::SelectedDeviceUnavailable` without leaving an active session or consuming an ID; reconnecting the device or switching to another available input yields a usable next recording. | `voxa-audio`: `mic_unplug_while_recording_interrupts_explicitly_never_pastes_partial_and_recovers`<br>`voxa-core`: `mic_unplug_while_recording_restores_media_and_handles_co_unplugged_headset`<br>Hot-unplugging the active input immediately terminates capture (`SessionError::Ended`), reaps the recorder to `Idle`, surfaces `AppError::CaptureFailed` in `AppState` and `UiSnapshot` (no stuck indicator), hides provisional previews, removes retained temporary audio (0 files leaked), cancels the backend attempt, rejects late partial/final results (never silently pasting interrupted audio), restores media/ducking (including graceful `RestoreOutcome::Unavailable` when a USB headset's output unplugs alongside its mic), and succeeds on the next recording after reconnect or switch. |
| **System suspend & resume** | `voxa-audio`: `system_suspend_and_resume_while_idle_prevents_spurious_recording_and_recovers`<br>`voxa-core`: `suspend_and_resume_while_idle_resets_all_trigger_modes_and_touches_no_media`<br>Trigger state (`TriggerController::reset`) clears held keys, armed hold timers, and pending double-tap timestamps so lost key-up edges and elapsed sleep time cannot fire a spurious recording on resume; media and playback controls remain untouched; indicator stays `Idle`; the next post-resume recording succeeds. | `voxa-audio`: `system_suspend_and_resume_while_recording_releases_resources_discards_late_frames_and_recovers`<br>`voxa-core`: `suspend_and_resume_while_recording_restores_media_respects_manual_edits_and_recovers`<br>Active capture is interrupted and shut down (cancelling the handle so buffered/late frames immediately return `SessionError::Ended`), trigger state is reset, `AppState` and `UiSnapshot` return to `Idle` with `AppError::CaptureFailed`, previews and retained temp audio are cleared, playback ducking and media pausing restore while respecting manual user edits made during recording, late worker results and stray releases are discarded, and the next recording after resume succeeds end-to-end. |

## Gaps Found and Fixed

1. **`TestSignalBackend` live interruption and selection tracking** ([crates/voxa-audio/src/lib.rs](../crates/voxa-audio/src/lib.rs)):
   - `disconnect_device` previously removed the device from the device list without interrupting a live capture thread pinned to that device; it now immediately signals and unparks the active thread when the disconnected ID matches the active explicit selection (while leaving sessions on other devices undisturbed).
   - `set_available(false)` now immediately interrupts an active capture thread to model hardware unavailability / system suspend mid-recording.
   - Added `last_selection()` so integration tests can assert which `InputSelection` each recording actually opened.
2. **`TriggerController::reset()` across OS suspend** ([crates/voxa-core/src/trigger.rs](../crates/voxa-core/src/trigger.rs)):
   - Added `TriggerController::reset()` to clear transient gesture state (`pressed`, `pending_start`, `last_tap`, `owned`) when the OS suspends and may drop key-up events. Without resetting, a held key before sleep would block the next push-to-talk press after resume, or an armed hold timer would fire a spurious recording on the first post-resume `tick()`.

## Verification Commands

Run from the repository root:

```sh
cargo fmt --all -- --check
cargo clippy --locked -p voxa-audio -p voxa-core --all-targets -- -D warnings
cargo test --locked -p voxa-audio --test device_sleep_recovery
cargo test --locked -p voxa-audio
cargo test --locked -p voxa-core --test device_sleep_recovery
cargo test --locked -p voxa-core
python3 tests/dependencies.py
```

## Untested Platforms and Hardware Paths

- **Physical OS sleep/resume**: Real `NSWorkspaceWillSleepNotification` / `NSWorkspaceDidWakeNotification` (macOS), `WM_POWERBROADCAST` (Windows), and `systemd-logind` `PrepareForSleep` (Linux) power transitions were not executed on physical hardware in this automated run.
- **Physical USB/Bluetooth microphone hot-unplug & switching**: Real Core Audio (macOS Apple Silicon & Intel), WASAPI (Windows), and PipeWire / PulseAudio / ALSA (Linux X11/Wayland) physical device hot-plug/unplug callbacks were not exercised on live hardware in this run; these tests validate the portable `voxa-audio` and `voxa-core` contracts and recovery workflows deterministically.
