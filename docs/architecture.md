# Voxa architecture and crate dependencies

This is the migration target for [#37](https://github.com/codeworksh/voxa/issues/37). The [current implementation](../README.md#implementation) runs inference on a Rust thread in the macOS app. The crate names below describe intended responsibilities. Introduce them as each implementation moves into the workspace.

The workspace currently includes `voxa-core`, `voxa-platform`, `voxa-audio`, three OS paste adapters, the transport-independent `voxa-speech-protocol` contract, its `voxa-speech-transport` pipe codec, the multiplexed `voxa-speech-client` library with its process supervisor, the worker-side `voxa-speech-engine` boundary and the standalone `voxa-speech` worker. The worker speaks protocol version 1 over stdin and stdout with a deterministic mock engine; real inference backends are not wired yet. The legacy desktop does not use the client until later integration work. `voxa-core` holds the platform-independent `AppState` for recording, worker readiness, model selection and typed errors, with monotonic nonreusable session IDs and stale-result rejection. The state owner applies typed commands with `AppState::apply_command` and filters service notifications with `AppState::accept_event` before publishing them. Only the active finalizing session can complete. Preview events carry increasing sequence numbers and never trigger delivery. The legacy desktop still uses its own event loop.

## Runtime flow

Arrows show messages and data. The desktop app owns a dictation from the first shortcut to delivery.

```text
┌────────────────────────── voxa process ──────────────────────────┐
│ GPUI ── commands ──► Application core ◄── shortcuts ─┐           │
│      ◄─ snapshots ──       │                         │           │
│                            ├── delivery ──► Platform services    │
│                            │                                     │
│                            ├── capture ───► Audio service        │
│                            │                 │ buffered audio    │
│                            │                 ▼                   │
│                            └── requests ──► Speech client        │
│                      ◄── results/errors ─── and supervisor       │
└─────────────────────────────────────────────┬─────▲──────────────┘
                        framed requests + PCM │     │ events
                                              ▼     │
┌────────────────────── voxa-speech process ───────────────────────┐
│ Protocol handler and model runtime · Whisper / Parakeet          │
└──────────────────────────────────────────────────────────────────┘
```

- **Inside the app**, typed Rust commands and events connect services. GPUI renders snapshots. The core decides when to capture, cancel, retry and deliver. The CLI, local HTTP API and MCP can invoke the same workflows.
- **Across processes**, the supervisor starts the child and negotiates a protocol version. Use framed control messages and binary PCM on stdin, framed replies on stdout and redacted diagnostics on stderr. A request ID identifies one attempt within a recording session.

- **At the OS boundary**, Rust adapters report capabilities for macOS, Windows and Linux. Keep permission handling, shortcut registration, clipboard operations and text insertion behind interfaces the core can exercise with fakes.

### Speech IPC protocol

The [protocol crate](../crates/voxa-speech-protocol/src/lib.rs) uses Serde for tagged JSON control records. The supervisor sends `client_hello` first. The worker replies with `worker_hello` and its supported range. Both must agree on version 1 before sending commands. On mismatch, report the offered and supported versions and close the connection.

The [transport](../crates/voxa-speech-transport/src/lib.rs) shares one framing implementation between the supervisor and worker. Use dedicated blocking readers and one writer per pipe. Send commands and audio to worker stdin and read events from stdout. Flush every frame and send diagnostics only to stderr. The codec validates individual records. Callers own handshake order, request lifetimes and sequence continuity.

Each frame starts with a one-byte kind and a little-endian u32 payload byte count excluding the five-byte header. Reject unknown kinds and invalid lengths before allocating.

| Kind | Payload |
| --- | --- |
| 1 | One UTF-8 JSON hello, command or event, 1–131072 bytes |
| 2 | Little-endian nonzero u64 request ID, little-endian u32 sequence from 1 through 1000000, then 1–65536 signed little-endian i16 samples |

EOF between frames means the peer disconnected. Treat a partial header or payload, malformed record or failed write as fatal to the connection. Never scan for another header in arbitrary PCM.

Allocate a fresh nonzero request ID for each model operation, ping or transcription attempt. Keep the allocator across worker restarts. Wait for `model_ready` before `begin_audio`, then for `audio_accepted` before sending binary mono 16 kHz signed little-endian i16 PCM. Number chunks from one and correlate each acknowledgement by request ID and sequence. End the stream with `end_audio` and the last sequence. A cancel command references the same attempt. Discard abandoned IDs immediately, including any late final result.

Model readiness, unload confirmation and pong complete their respective requests. Partial text is display-only. A transcription ends with a final result, cancellation or typed error. The receiving service enforces ordering and ignores further events for completed requests. The transport must bound frames before decoding and keep diagnostics off stdout. See the [wire fixtures](../crates/voxa-speech-protocol/tests/fixtures).

The [speech client](../crates/voxa-speech-client/src/lib.rs) owns one connection with a blocking reader thread and a serialized writer. It negotiates the handshake before returning, allocates fresh request IDs from a `RequestIdSource` that callers can share across worker restarts, and matches asynchronous responses to pending calls by request ID. Terminal events complete a request; dropping or timing out a request abandons its ID and sends cooperative cancellation so late replies are discarded. `RequestDeadlines` configures separate deadlines for control requests, model loads and transcriptions, with per-wait overrides. `cancel(request_id)` requests cooperative worker cancellation. Use `cancel_session(session_id)` to invalidate all matching local attempts, including queued previews and unconsumed finals. It wakes waiters with `ClientError::Cancelled` and sends a cancellation command for each pending attempt. An unexpected or already-finished ID is retained in a bounded diagnostic queue instead of being routed to another request, so late and duplicate replies from a cancelled session never reach the next session. Clean EOF, failed writes, malformed frames and `worker_shutdown` each fail every pending call with a distinct typed `ClientError`. `SpeechClient::close` fails pending requests immediately. It releases an idle writer even when other clones remain. If a write is blocked, the supervisor can reap the worker without first waiting for the writer lock. Audio sessions wait for `audio_accepted`, number chunks from one and require an explicit `end_audio` marker with the last sent sequence, or zero for an empty recording. A session accepts incremental chunks with `send_audio` or a complete recording with `send_recording`/`finish_recording` (split into bounded PCM chunks) and `SpeechClient::transcribe_recording` blocks for one terminal response. Previews must carry strictly increasing sequence numbers; after a final, cancellation or typed error no further event is accepted for that request. The client uses no microphone, models or network and is tested against an in-memory mock transport.

The [worker supervisor](../crates/voxa-speech-client/src/supervisor.rs) implements `voxa_core::lifecycle::Service`. `start` spawns exactly one child with piped stdin and stdout and inherited stderr, completes the protocol handshake and a readiness ping within a bounded timeout, and returns `AppError::WorkerUnavailable` after killing and reaping the child if launch, handshake or readiness fails. Starting an already healthy supervisor is idempotent; starting after a crash or a stop reaps the previous child first and keeps the same request ID allocator. `with_request_deadlines` configures the defaults propagated to every client it starts. The watchdog checks for a pipe write exceeding the control request deadline even during an active transcription. It detects that timeout, child exit or a missed health ping, reaps the failed process and restarts it on a background thread with bounded exponential backoff. Before reporting readiness again it restores the most recent pending model choice or the last confirmed model under a fresh request ID, preserving its idle-unload preference. A pending unload suppresses restoration. Repeated crashes are limited by the configured retry budget; exhaustion leaves a visible `SupervisorStatus` in `SupervisorState::Failed` with the last `WorkerFailureKind` and no child, and an explicit `start` or `recover` resets the budget and restores model readiness. `request_stop` closes the shared writer so the worker sees EOF, cancels any pending recovery and hands child reaping to a bounded-grace background thread, returning a completion receiver without waiting. The destructor issues the same nonblocking stop, so dropping the owner still reaps the child. The supervisor holds the child and client; shutdown coordinates with the rest of the core service stack through `ApplicationLifecycle`.

The [worker](../crates/voxa-speech/src/lib.rs) owns handshake order, request lifetimes, chunk sequence checks and cancellation. It accepts either ordered PCM chunks or one complete recording through the same `begin_audio`, bounded PCM chunks and explicit `end_audio` protocol; `Worker::transcribe_recording` drives one complete recording for tests and embedded callers, and an empty recording still ends explicitly with `last_sequence: 0`. It translates protocol model choices into the dependency-free [engine boundary](../crates/voxa-speech-engine/src/lib.rs), whose `MockEngine` produces deterministic transcripts and live previews from the received sample count without opening a microphone, reading model files or accessing the network. The engine contract separates model metadata, capabilities, lifecycle and inference: `ModelMetadata` describes the native audio format and language support, `ModelCapabilities` distinguishes streaming, live preview and batch models, `EngineLifecycle` tracks unloaded, ready, transcribing and failed states, and `SpeechEngine` exposes metadata, load/unload, streaming begin/push/finish/cancel and a batch convenience path. The worker rejects unsupported previews and language hints before accepting audio and forwards previews as increasing `partial` events; batch-only models emit only a final result. A successful session emits exactly one `final` after its explicit end marker; later frames for a finished request never produce another final. The binary runs this mock engine when started with no arguments, prints `--version` without opening the protocol, rejects unknown invocations with exit code 2 and exits cleanly on parent EOF between frames. A malformed frame or failed write ends the connection with a safe stderr diagnostic. Request IDs are terminal once ready, unloaded, ponged, finalized, cancelled or failed; later frames for them are ignored or rejected as typed errors.

### Core command dispatch

Create one `voxa_core::dispatch::command_channel()` per state owner. UI and shortcut producers clone the sender and call `try_send`. Surface a full queue for ordinary commands and handle disconnection as service shutdown. Stop and cancel use independent slots keyed by monotonically increasing session IDs. Pending cancellation takes precedence over stop and invalidates queued starts.

Run `dispatch_next` on the core thread. It waits for work and passes accepted outcomes and a read-only view of the state to the service router. Hand off slow work to service workers. A rejected command returns a `CommandError` that can be converted to a `Diagnostic`. Dropping the last sender allows the receiver to drain and exit.

### UI snapshots

The state owner publishes a `UiSnapshot` through `snapshot::SnapshotPublisher` after applying commands or accepting service events. A new view awaits `Subscription::changed()` to read the latest projection, then awaits again for changes. Slow views skip intermediate states. Dropping a pending wait unregisters it immediately. Closing the publisher lets views read any final change before the subscription ends.

Snapshots exclude transcript text and audio. They describe current state and cannot serve as a queue for actions such as text delivery.

### Background work

Keep the `Task` returned by `task::background_task` with the core owner. Submit its one-shot job to a bounded service executor. The executor schedules work and signals the owner when the job finishes. If submission fails, drop the job so the owner can observe `WorkerStopped`.

Cancel or drop the old task before replacing it. Workers check the cancellation token between bounded steps. Only the owner calls `try_apply` to consume a result, validate session events and publish state. Cancellation discards queued results immediately. Running native calls may continue until they return.

### Service lifecycle

On the core thread, pass dormant services to `lifecycle::Services::start` with dependencies first. A failed start requests cleanup of the partially initialized service and then its dependencies in reverse order. The startup error retains both the original cause and any cleanup failures.

Call `shutdown` off the UI thread. Each service invalidates callbacks and cancels its tasks before returning an optional completion receiver. All waits share one budget. A timeout or disconnection is reported by service index and does not prevent later stop requests. Service stop hooks and destructors must return promptly. Dropping the owner without explicit shutdown still signals services in reverse order without waiting.

The [macOS GPUI prototype](../crates/voxa-gpui-prototype/src/desktop.rs) owns one `ApplicationLifecycle` outside its windows. Closing a window preserves services. Reopening creates or focuses one window. Quit signals every service in reverse order before handing the completion receivers to a background task. GPUI 0.2.2 gives this task 100 ms. The synthetic child also exits on pipe EOF if the host disappears. The legacy app and speech worker are unchanged.

### Platform services

The independent [voxa-platform crate](../crates/voxa-platform/src/lib.rs) defines permission, shortcut, clipboard and system integration contracts. Adapters implement `Platform::probe` on their owning thread, checking the current device and desktop session without prompting. Map unavailable capabilities to actions the user can take. Recheck on use because permissions and device availability can change.

Explicit copy and temporary local staging are separate capabilities. Staging requires an exclusive lease and conditional restoration. A successful probe never verifies a paste destination. The macOS desktop retains its AppKit destination and clipboard bridges and uses the Rust Quartz gesture adapter.

### Output transformations and vocabulary

Use [`voxa_core::workflow`](../crates/voxa-core/src/workflow.rs) for portable output processing. Workflows keep configured step order, duplicate and unknown identifiers are normalized, and toggles plus the script enable flag decide which steps run. Manual dictionary and snippet rules follow the existing longest-match, single-pass and case-insensitive semantics. Literal mode keeps manual dictionary rules and skips generated formatting, AI and scripts.

The core inherits the workspace's pure Rust `regex` dependency to match Unicode word boundaries in `src/preferences.h` and numeric tokens in `src/Cleanup.swift`. Combining marks stay attached to their words. Rewrites must preserve the sequence of signed amounts, Unicode decimal digits, times and percentages. Sentence punctuation may change.

Saved spellings for recognition come from dictionary entries before learned entries, deduplicated, limited to 64 UTF-16 units per term and 64 terms total. Optional AI rewrites validate numeric tokens and preserve the previous text on unavailable, timed-out or invalid output. Trusted script execution receives bounded input and preserves the previous text on failure or timeout. Desktop adapters implement `TransformBackend` and `StyleFormatter`; the legacy macOS app continues to use its existing Objective-C and Swift bridge until the UI migration lands.

### Native text insertion

Use [`voxa_platform::insertion`](../crates/voxa-platform/src/insertion.rs) to sequence delivery. `InsertionFacility::select` maps the active desktop to macOS Accessibility, Windows `SendInput`, X11 XTest or the Wayland RemoteDesktop portal. Unsupported Wayland sessions return `None` so the caller offers manual copy. Adapters capture the destination when recording starts and recheck permission, focus, modifiers and protection both before staging and immediately before posting.

`insert_text` stages temporary local text through the clipboard lease, then posts exactly one native paste or insertion. Every blocked path restores the snapshot conditionally and returns a user action from `Blocked::fallback`. Never retry a paste internally. The caller keeps the returned lease and calls `finish_insertion` after the destination read grace period. `copy_manually` is an explicit user action and never runs automatically.

Pair a desktop `Destination` with a matching `PasteGesture` using `NativeInsertion::new`. A destination must verify focus and protection without relying on clipboard contents. The platform must verify the native lease generation with `Clipboard::is_current`. Failure to verify either blocks the gesture. Check again before V-down on transports that post Ctrl separately. Once V-down may have reached the editor, keep the lease armed even if a reply is lost. The OS can still change focus or clipboard contents between submission and consumption.

The macOS app calls `voxa-platform-macos` synchronously with a borrowed AppKit guard. Windows uses `voxa-platform-windows` for a SendInput batch. In `voxa-platform-linux`, bind XTest to the current Xlib display and layout group, or bind a GIO proxy to an existing keyboard-authorized RemoteDesktop session on its original connection. Invalidate the binding on layout or session changes. Run portal calls off the UI thread. These adapters send gestures only. Windows and Linux still need a desktop host to supply focus, clipboard and permission services. Without those services or a supported session, offer manual copy.

### Permission management

Keep one `permissions::PermissionManager` per desktop session. Call `check` before capture or insertion and after returning from settings. Only `Access::Granted` permits proceeding to the next safety check. The manager tracks microphone and insertion independently and reports loss of a previous grant. Use `request` only from an explicit user action. A successful request is followed by a fresh authorization query. Further clicks cannot reopen an unresolved prompt. The adapter supplies the active desktop for remediation, including X11 or Wayland on Linux.

### Per-user storage

Use `paths::AppPaths::current()` to resolve directories without filesystem changes. Call `ensure` on a worker for just the directory being used. The resolver trusts per-user environment roots and rejects missing or relative mandatory roots. Callers still handle write failures and must respect history and retention settings.

| Platform | Settings | History | Models | Temporary |
| --- | --- | --- | --- | --- |
| macOS | Application Support/Voxa/settings | Application Support/Voxa/history | Application Support/Voxa/models | Caches/Voxa/tmp |
| Windows | APPDATA/Voxa/settings | LOCALAPPDATA/Voxa/history | LOCALAPPDATA/Voxa/models | LOCALAPPDATA/Voxa/Temp |
| Linux | XDG_CONFIG_HOME/voxa | XDG_STATE_HOME/voxa/history | XDG_DATA_HOME/voxa/models | XDG_RUNTIME_DIR/voxa/tmp |

macOS paths are relative to the user's Library. Linux uses the [XDG defaults](https://specifications.freedesktop.org/basedir/latest/) for missing or relative overrides and falls back to the per-user cache when the runtime directory is unset. Temporary files must be removed by their owner. The legacy app continues using macOS preferences for settings and history. No data is migrated by resolving paths.

### Microphone capture

Use [`voxa_audio`](../crates/voxa-audio/src/lib.rs) for the portable capture boundary. `CaptureBackendKind::select` maps the active desktop to macOS Audio Queue/Core Audio, Windows WASAPI, or Linux PipeWire, PulseAudio and ALSA in that order. Selection is explicit and never silently falls back to the deterministic test signal. Linux audio-server availability is supplied by the adapter after a passive probe.

`CaptureFrame` carries canonical mono 16 kHz signed 16-bit PCM, a monotonically increasing sequence number and a sample-clock timestamp. `CaptureSink::offer` writes to a bounded queue without waiting for the consumer and counts overflow so callers can surface dropped audio instead of delivering an incomplete transcript. `start_capture` validates configuration and rechecks microphone permission without prompting; unavailable hardware, undetermined access, denial, restriction and unsupported desktops map to distinct `CaptureError` values. `TestSignalBackend` exercises the same path with a synthetic 440 Hz signal and needs no hardware, so tests cover start, stop, restart, overflow and permission failures without opening a microphone.

`InputDeviceProvider` is a passive source of connected inputs; `InputSelector` offers `SystemDefault` or one explicit stable `InputDeviceId`, refreshes the device list in provider order and validates metadata, duplicate identifiers and bounded snapshot size. Refresh failure clears stale devices while retaining an explicit saved selection. A selected device that is unplugged or missing on restart stays selected with a `Disconnected` status and causes `start_capture_selected` to fail with `SelectedDeviceUnavailable` instead of silently using another input; reconnecting the same stable identifier and refreshing makes it available again. Device identifiers and names are redacted from `Debug` output. `TestInputDevices` and `TestSignalBackend::with_devices` simulate enumeration, unplugging, saved-selection restore and explicit-device capture without opening hardware.

[`AudioRecorder`](../crates/voxa-audio/src/session.rs) owns one microphone backend in the main process and starts at most one identified `Recording` at a time. Each session receives a unique nonreused `RecordingId` and its own bounded frame stream with a shared overflow counter that stays readable after release. Permission, configuration, selection, queue or hardware failures return with the recorder idle and no input held, and a fresh start consumes no ID. Stop, cancel, shutdown and drop join the capture thread so the input is released, a finished capture thread can be reaped through `reap_finished`, and a stale stop or cancel naming an older session is rejected without touching the current one. Normal stop leaves queued frames available to drain. Cancellation and shutdown invalidate those frames. The speech worker only receives PCM after the main process captures it.

## Why capture stays in the app

A native inference crash can take down every thread in its process. With a separate worker, the app keeps the microphone, input meter and buffered audio while it restarts the model. This costs a process launch and audio transfer. Keep the microphone callback independent of pipe writes and model speed. Use a bounded queue and surface overflow rather than pasting a truncated transcript.

For example, if the worker dies after the user releases the shortcut, the supervisor can restart it and replay retained audio under a fresh request ID, within a retry limit. Discard stale replies. Only the active session's final result may cause delivery, once, after rechecking the destination. Partial results are for display only.

Cancellation invalidates outstanding requests and clears retry audio. Release retry data after success or expiry, independently of any history the user opted to keep. If the audio is unavailable, report the failure. This design does not guarantee recovery after the main app exits.

## Cargo dependency rules

Here `A → B` means A may import B. The table lists allowed direct dependencies between Voxa crates. The binaries wire concrete implementations to interfaces. A runtime reply never requires a reverse Cargo dependency.

| Crate | May depend on |
| --- | --- |
| `voxa` (desktop binary) | `voxa-ui`, `voxa-core`, `voxa-audio`, `voxa-speech-client`, `voxa-platform` and the selected OS adapter |
| `voxa-gpui-prototype` (opt-in lifecycle host) | `voxa-core` and macOS-only GPUI |
| `voxa-ui` | `voxa-core` for commands and snapshots |
| `voxa-core` | `voxa-platform` for platform contracts |
| `voxa-platform-macos`, `voxa-platform-windows`, `voxa-platform-linux` | `voxa-platform` |
| `voxa-audio` | `voxa-core`, `voxa-platform` |
| `voxa-speech-client` | `voxa-core`, `voxa-speech-protocol`, `voxa-speech-transport` |
| `voxa-speech-transport` | `voxa-speech-protocol` |
| `voxa-speech` (worker binary) | `voxa-speech-protocol`, `voxa-speech-transport`, `voxa-speech-engine` |
| `voxa-speech-engine` | None. Keep inference backends on the worker side. |
| `voxa-platform`, `voxa-speech-protocol` | None. Keep platform contracts and wire types independent. |

The core defines the audio and transcription interfaces and the audio chunk type. The desktop binary connects the audio producer to the speech client through a bounded channel. The client translates between core types and wire messages. The worker translates between wire messages and engine types. This keeps GPUI, native SDKs and inference libraries out of the shared contracts.

## Build targets

The root `voxa` package is the legacy macOS desktop. Its `build.rs` compiles the Objective-C and Swift bridges and links the macOS SDK frameworks only when Cargo's target OS is macOS. Other targets skip those steps, including cross-compilation to Linux or Windows, so shared crates remain checkable without Xcode.

Workspace crate dependencies and their shared versions live in `[workspace.dependencies]`. Workspace members stay an explicit list so new crates are added deliberately. Packages inherit entries with `workspace = true`; target-specific native dependencies stay in their target tables.

The legacy package exposes optional inference features:

- `inference-metal` is the default and restores the upstream `transcribe-cpp/metal` feature, preserving the existing macOS Metal build.
- `inference-cpu` enables `transcribe-cpp` without `metal`. Upstream always compiles its CPU path, so there is no upstream CPU feature to forward.
- `inference` only enables the optional dependency.

The `voxa` binary target declares `required-features = ["inference"]` because `src/main.rs` imports `transcribe_cpp` directly. Without an inference feature, Cargo skips the binary instead of failing on unresolved imports, so `cargo check --locked --no-default-features` checks the workspace libraries without building the desktop. The feature is only a build gate on macOS; it does not add a non-macOS desktop.

CPU-only inference is a dependency and build path, not a validated runtime mode. It omits Metal kernels and is expected to be slower with higher preview and finalization latency. The legacy desktop, build script and app bundle remain macOS-only; non-macOS builds are limited to shared crates, and Windows/Linux speech runtime behavior is untested.

From the repository root:

- On Linux or Windows: `cargo check --locked -p voxa-core -p voxa-platform -p voxa-audio`
- On macOS: `VOXA_SIGNING_IDENTITY=- ./build.sh --locked` for the app bundle
- Dependency and feature checks: `python3 tests/dependencies.py`
- Default and CPU-only graphs on macOS: `cargo tree --locked -p voxa --target aarch64-apple-darwin -e features` and `cargo tree --locked -p voxa --target aarch64-apple-darwin --no-default-features --features inference-cpu -e features`
- Forwarded inference features appear on the inverse graph: `cargo tree --locked -p voxa --target aarch64-apple-darwin -e features -i transcribe-cpp`

Cross-compiling the desktop between macOS architectures uses the local macOS SDK. Cross-compiling to another OS does not produce a supported desktop app.

## Dependency review checklist

- [ ] For each new workspace dependency, identify the importing crate and check the row above. Include optional features and target-specific dependencies. Document the reason for any new boundary.
- [ ] Reject `voxa-core → voxa-ui`. To display a worker failure, publish a typed error in a core snapshot and let GPUI choose the message. The core should still build without a window system.
- [ ] Check transitive dependencies too. After the split, run `cargo tree -p voxa -e normal` and `cargo tree -p voxa-speech -e normal` for each affected target. Keep inference libraries out of the desktop tree and GPUI and microphone capture out of the worker tree. The speech client depends only on `voxa-core`, the protocol, transport and their Serde and regex stacks; it does not depend on GPUI or native platform libraries. The worker tree contains only `voxa-speech`, `voxa-speech-engine`, `voxa-speech-transport`, `voxa-speech-protocol` and the protocol crate's Serde dependencies.
- [ ] Trace cancellation and worker failure back to the session owner. Verify that neither a late reply nor a retry can cause a second paste.
- [ ] In the PR, record the checks run, results, and any platforms, devices or models left untested. Distinguish the current single-package baseline from checks that need the new workspace.
