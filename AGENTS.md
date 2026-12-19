# Voxa

Voxa is an offline-first desktop dictation app. Hold a shortcut, speak, release it, and the words should appear exactly once where you were typing. The user should be able to trust that flow even when the microphone disconnects, the model fails, or focus moves to another app.

Read [Daily use](README.md#daily-use) for the user experience and [Implementation](README.md#implementation) for the current execution path. These instructions are defaults. Follow the developer's explicit scope for the task.

## What matters most

### Keep speech private

Local dictation should work offline once the model is installed. Keep model downloads separate from processing speech. Review changes for unexpected network access, especially in fallback paths. Keep audio, transcripts, clipboard contents and surrounding text out of routine logs, test artifacts and issue reports.

### Protect the destination

Recording, previewing, committing text and replaying it are different actions. A partial transcript must never cause a paste. Recheck the destination immediately before delivery. If it changed, is protected or cannot be verified, block automatic delivery. Preserve the user's newer clipboard contents if they copy something while Voxa is pasting.

### Make cancellation reliable

Once a session is cancelled, a late response must never paste text or revive the session. On stop, error, cancellation and shutdown, release owned resources and undo changes Voxa made to playback or volume. Respect manual changes made during recording.

### Keep the app responsive

Keep inference, model loading, downloads and blocking waits off the UI thread. Keep microphone callbacks short and nonblocking. Bound queued audio and surface overflow before delivering an incomplete transcript. Avoid continuous repainting when the overlay is idle. Measure recording latency separately from time spent finalizing a transcript.

## Architecture

Before changing crate boundaries, read the [architecture decisions and dependency review checklist](docs/architecture.md).

**Today** the repository builds one macOS application. Rust owns the session, portable rule-based cleanup (`voxa-core::cleanup`) and a model worker thread. GPUI draws the recording indicator. Objective-C and AppKit still handle the dashboard and much of the OS integration. The retired Swift Foundation Models bridge (`src/Cleanup.swift`) and `swiftc` build requirement have been removed.

**Migration target** is a Rust Cargo workspace with a GPUI desktop app and a separate speech process. Use the [architecture issues](https://github.com/codeworksh/voxa/issues?q=is%3Aissue%20label%3Aarchitecture) to see which parts have landed. Check the actual checkout before assuming a crate, executable or platform exists.

| Boundary | Responsibility |
| --- | --- |
| GPUI | Render state, send typed commands and subscribe to snapshots. Keep workflow decisions in the core. |
| Application core | Own session transitions, cancellation, settings and delivery. Share workflows across the desktop, CLI, local HTTP API and MCP where applicable. |
| Audio service | Keep microphone capture, levels and retryable audio in the main process. Honor cancellation and retention settings. |
| Speech supervisor | Own child startup, readiness, timeouts, bounded recovery and shutdown. Correlate responses with the active request. |
| Speech worker | Load models and run batch or streaming inference. Communicate over versioned, framed pipes with binary PCM. Reserve stdout for the protocol and stderr for diagnostics. |
| Platform adapters | Expose permissions, shortcuts, clipboard, insertion, media and window capabilities through Rust interfaces. |

Use typed Rust channels within the app. Keep external integrations separate from private worker IPC. Prefer Rust bindings for new OS work. Replace Swift and Objective-C paths incrementally as their replacements pass parity checks. Keep the existing app buildable between changes.

Target Apple Silicon and Intel Macs, Windows, and Linux with X11 and Wayland. Check capabilities at runtime where they vary by device or desktop. A working GPUI renderer says nothing about speech acceleration. Keep a CPU path for supported models and document unsupported combinations.

## Where to start in the current tree

| Area | Read first |
| --- | --- |
| Portable session state, commands, tasks and lifecycle | [voxa-core](crates/voxa-core/src/lib.rs) |
| Portable microphone capture contract, input devices and test signal | [voxa-audio](crates/voxa-audio/src/lib.rs), [devices](crates/voxa-audio/src/devices.rs), [capture tests](crates/voxa-audio/tests/capture.rs), [device tests](crates/voxa-audio/tests/devices.rs) |
| PCM normalization, channel downmix and resampling | [normalize.rs](crates/voxa-audio/src/normalize.rs), [normalize tests](crates/voxa-audio/tests/normalize.rs) |
| Main-process recording session ownership and lifecycle | [session](crates/voxa-audio/src/session.rs), [session tests](crates/voxa-audio/tests/sessions.rs) |
| Platform contracts and capability probes | [voxa-platform](crates/voxa-platform/src/lib.rs), [mock tests](crates/voxa-platform/tests/platform.rs) |
| Push-to-talk and hands-free triggers | [trigger.rs](crates/voxa-core/src/trigger.rs), [trigger tests](crates/voxa-core/tests/triggers.rs), [audio trigger tests](crates/voxa-audio/tests/triggers.rs), [hardware test](crates/voxa-audio/src/session/hardware.rs) |
| Session, audio handoff and UI events | [main.rs](src/main.rs), [indicator.rs](src/indicator.rs), [mac.m](src/mac.m) |
| Model verification, inference and imports | [engine.rs](src/engine.rs), [custom_model.rs](src/custom_model.rs), [import.rs](src/import.rs) |
| Portable model downloads, verification, atomic installation and removal | [voxa-models](crates/voxa-models/src/lib.rs), [store tests](crates/voxa-models/tests/store.rs) |
| Opt-in migration of macOS settings, model paths and history | [migrate.py](tools/migrate.py), [fixture tests](tests/migration.py) |
| Opt-in macOS GPUI prototype | [window](crates/voxa-gpui-prototype/src/desktop.rs), [navigation and drafts](crates/voxa-gpui-prototype/src/navigation.rs), [core lifecycle](crates/voxa-core/src/lifecycle.rs) |
| Dashboard, settings and shortcuts | [dashboard.h](src/dashboard.h), [preferences.h](src/preferences.h), [shortcuts.h](src/shortcuts.h) |
| Capture and media restoration | [capture.h](src/capture.h), [media.h](src/media.h), [ducking.h](src/ducking.h) |
| Native text insertion and manual copy fallback | [insertion.rs](crates/voxa-platform/src/insertion.rs), [insertion tests](crates/voxa-platform/tests/insertion.rs), [destination compatibility matrix](docs/dictation-compatibility.md) |
| Native paste gestures | [Quartz](crates/voxa-platform-macos/src/lib.rs), [SendInput](crates/voxa-platform-windows/src/lib.rs), [XTest and Wayland portal](crates/voxa-platform-linux/src/lib.rs) |
| Temporary clipboard staging and restoration | [pasteboard.h](src/pasteboard.h), [private pasteboard checks](tests/pasteboard.m) |
| Output and cleanup | [output.h](src/output.h), [transform.rs](src/transform.rs), [tagger](src/tagger/mod.rs), [cleanup.rs](crates/voxa-core/src/cleanup.rs) |
| Portable workflow, vocabulary and formatting | [workflow.rs](crates/voxa-core/src/workflow.rs), [workflow tests](crates/voxa-core/tests/workflow.rs) |
| Meetings and external clients | [meeting.rs](src/meeting.rs), [meeting_audio.h](src/meeting_audio.h), [integrations.rs](src/integrations.rs) |
| Native build and app bundle | `VOXA_SIGNING_IDENTITY=- ./build.sh --locked` and `python3 tests/packaging.py target/debug/Voxa.app`; cross-build with `--target x86_64-apple-darwin` and check `target/x86_64-apple-darwin/debug/Voxa.app` |
| Native build and app bundle sources | [Cargo.toml](Cargo.toml), [build.rs](build.rs), [build.sh](build.sh), [Info.plist](Info.plist), [packaging.py](tests/packaging.py) |
| macOS signing, entitlements and notarization | [Voxa.entitlements](packaging/macos/Voxa.entitlements), [voxa-speech.entitlements](packaging/macos/voxa-speech.entitlements), [notarize.sh](packaging/macos/notarize.sh), [macos-signing.md](docs/macos-signing.md), [macos_signing.py](tests/macos_signing.py) |
| Speech IPC contract and fixtures | [protocol](crates/voxa-speech-protocol/src/lib.rs), [tests](crates/voxa-speech-protocol/tests/protocol.rs) |
| Speech pipe framing and disconnect tests | [transport](crates/voxa-speech-transport/src/lib.rs), [pipe tests](crates/voxa-speech-transport/tests/pipes.rs) |
| Speech client and mock transport tests | [client](crates/voxa-speech-client/src/lib.rs), [tests](crates/voxa-speech-client/tests/mock_transport.rs) |
| Speech worker supervisor | [supervisor](crates/voxa-speech-client/src/supervisor.rs), [supervisor tests](crates/voxa-speech/tests/supervisor.rs) |
| Speech worker entry point and protocol handler | [main.rs](crates/voxa-speech/src/main.rs), [lib.rs](crates/voxa-speech/src/lib.rs), [worker tests](crates/voxa-speech/tests/worker.rs) |
| Worker engine interface, capabilities, backend selection and mock engine | [voxa-speech-engine](crates/voxa-speech-engine/src/lib.rs), [backend selection](crates/voxa-speech-engine/src/native.rs), [contract tests](crates/voxa-speech-engine/tests/contract.rs) |
| Local Parakeet and Whisper worker inference and model fixtures | [parakeet.rs](crates/voxa-speech-engine/src/parakeet.rs), [whisper pipe loop](crates/voxa-speech/src/whisper.rs), [whisper.rs](crates/voxa-speech-engine/src/whisper.rs), [engine tests](crates/voxa-speech-engine/tests/parakeet.rs), [worker tests](crates/voxa-speech/tests/parakeet.rs), [Whisper worker tests](crates/voxa-speech/tests/whisper.rs) |

When changing a native callback, trace both ends of the Rust FFI boundary. Check ownership, pointer lifetime, thread affinity and what happens if a callback arrives during teardown. Explain safety assumptions next to unsafe code.

## Follow the change through the app

Start with the behavior the issue promises. For a recording bug, trace the shortcut through capture, the worker, the final event and delivery. Check the reverse path as carefully as the happy path.

- Does the change apply to hold-to-talk, hands-free, replay, import or meetings? Exercise the affected paths.
- Does it work for both Whisper and Parakeet? Check batch-only models, missing files and offline reload when relevant.
- If a setting changes, check saved values, defaults, migration and the UI that edits it.
- If a feature depends on an OS capability, define what the user sees when permission is denied or the capability is absent.
- Keep public CLI, HTTP and MCP behavior compatible. Update the [README](README.md) when user-visible behavior changes.

## Development and test data

Follow [Run](README.md#run) for prerequisites. On macOS, use the app bundle for permission and UI checks. A worktree has its own build output but may share real user settings, models, history and OS permissions with other builds.

```sh
VOXA_SIGNING_IDENTITY=- ./build.sh --locked
open target/debug/Voxa.app
```

The example uses ad hoc signing. Prefer the existing stable signing identity for repeated permission tests. Leave signing files and the user's installed copy alone. Coordinate interactive tests across worktrees so two copies do not compete for shortcuts or the microphone. Clean up only processes and fixtures you started.

Use synthetic audio and disposable text documents. Check model prerequisites before starting a test. A missing default model can trigger a large download. Never use personal recordings or the live history database as disposable fixtures.

## Verification

Choose checks that cover the change. See [Verification](README.md#verification) for model fixtures, setup and hardware requirements.

| Change | Checks from the repository root |
| --- | --- |
| Rust logic | `cargo test --locked` and focused regression tests |
| PCM normalization and resampling | `cargo test --locked -p voxa-audio --test normalize` |
| Push-to-talk and hands-free triggers | `cargo test --locked -p voxa-core --test triggers` and `cargo test --locked -p voxa-audio --test triggers`; hardware: `cargo test --locked -p voxa-audio --lib real_microphone -- --ignored --nocapture` |
| Local Parakeet worker inference | `cargo test --locked -p voxa-speech-engine --features parakeet --test parakeet` and `cargo test --locked -p voxa-speech --features parakeet --test parakeet`; verified fixtures: add `-- --ignored --nocapture` (including repeated model switching and idle unload); Metal: use `--features parakeet-metal` and `--features whisper-metal` with the same fixture flags |
| Worker model idle unloading and switching | `cargo test --locked -p voxa-speech --test worker` and `cargo test --locked -p voxa-speech-client --test mock_transport`; fixture switching: run the ignored Parakeet/Whisper worker tests with `-- --ignored --nocapture` |
| Model downloads, checksum verification, installation and removal | `cargo test --locked -p voxa-models` |
| Workspace quality and formatting | `bash tests/quality.sh` |
| Shared contracts on Linux or Windows | `cargo check --locked -p voxa-core -p voxa-platform -p voxa-audio` |
| Cross-platform workspace CI | Workspace GitHub Actions workflow (macOS, Windows, Linux) |
| Workspace dependencies and inference graphs | `python3 tests/dependencies.py` |
| Recording and inference | `bash tests/dictation.sh` and, after a debug build, `VOXA_SMOKE_PREVIEW=1 ./smoke.sh` |
| Shortcuts, secure fields, clipboard and replay | `bash tests/delivery.sh` |
| Destination application compatibility matrix | `bash tests/delivery.sh` and `cargo test --locked -p voxa-core --test protection --test transcript_workflow --test recovery`; record environments and untested platforms in `docs/dictation-compatibility.md` |
| Playback and volume restoration | `bash tests/media.sh` |
| Legacy data migration | `python3 tests/migration.py` with disposable fixtures |
| Dashboard | `bash tests/dashboard.sh` in a macOS desktop session |
| Import and text processing | `bash tests/import.sh` or `bash tests/tagger.sh` as applicable |
| Meetings and integrations | `bash tests/meeting.sh` before `python3 tests/integrations.py` |

For user-facing changes, exercise the affected flow in the real app when available. Include a failure or cancellation case. For documentation changes, verify paths, commands and links against the checkout. Report what ran, what passed and which models, platforms or devices remain untested. Distinguish compiling a target from running it on hardware.

## Issues, worktrees and pull requests

- Read the issue, its acceptance criteria and GitHub **Blocked by** relationships before starting. Check the [milestones](https://github.com/codeworksh/voxa/milestones) for sequencing. Keep the live backlog on GitHub.
- For parallel work, use a separate Git worktree and descriptive branch per independent issue, such as `architecture/37-dependency-rules`. Omit the `codex/` prefix. Start from updated `main` unless the task requires another base.
- Coordinate shared changes to Cargo manifests, lockfiles and build scripts. Preserve unrelated edits. Keep scratch notes, recordings, model files and signing credentials out of commits.
- Follow the requested Git scope. When asked to open a PR, default to a draft targeting `main`. Link the issue, summarize behavior changes, and include verification results and remaining limitations. Use a closing keyword only when the PR fulfills the issue.
- Update this guide when a migration changes where work belongs or how it is verified. Remove obsolete instructions as their replacements land.
