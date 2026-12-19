# Speech Worker Fault Injection and Recovery Matrix

This document records the fault-injection verification suite for GitHub issue #127 (`crates/voxa-speech/tests/fault_recovery.rs`).

## Test Harness

Each integration test runs `WorkerSupervisor` against the real `voxa-speech` binary (using its deterministic mock engine, with no microphone, model files or network access) wrapped by an inline framed-IPC fault injector (`python3`). Every test runs a concurrent UI responsiveness probe built on `voxa_core::dispatch::command_channel` and `voxa_core::snapshot::SnapshotPublisher` (mirroring `crates/voxa-gpui-prototype/src/bridge.rs`) and records every spawned proxy and worker PID to assert zero orphan processes remain alive.

## Fault Matrix

| Phase | Fault Mode | Test | Verified Guarantees |
| --- | --- | --- | --- |
| Model load (`load_model`) | Hard crash (`SIGKILL` / exit 137) | `fault_during_load_crash_restarts_restores_model_and_keeps_ui_responsive` | Bounded restart (`restarts == 1`), automatic model restore, all old PIDs reaped, UI dispatch latency `< 50 ms`. |
| Model load (`load_model`) | Hang on direct load and during automatic `restore_model` | `fault_during_load_hang_times_out_restarts_and_keeps_ui_responsive` | Request deadline expiry (`ClientError::Timeout`), watchdog ping timeout (`TimedOut`) and restore timeout (`Readiness`), bounded restarts, hung PIDs killed/reaped, continuous UI ticks during hang. |
| Streaming (PCM chunks) | Hard crash on chunk 2 | `fault_during_streaming_crash_preserves_audio_replays_and_delivers_once` | Partial preview never pastes, retained audio preserved (including audio appended while worker is down), replayed in order on replacement worker, final delivered exactly once, duplicate/stale finals rejected, zero orphans. |
| Streaming (PCM chunks) | Hang on chunk 2 | `fault_during_streaming_hang_preserves_audio_replays_and_delivers_once` | Client timeout (`AttemptFailure::Timeout`), watchdog kills/reaps hung child, retained audio replayed on replacement worker, final delivered exactly once, continuous UI ticks during hang. |
| Finalization (`end_audio`) | Hard crash on `end_audio` | `fault_during_finalization_crash_preserves_audio_replays_and_delivers_once` | Retained audio preserved after `CaptureFinalized`, `worker_ready` replays PCM and automatically re-sends `end_audio`, final delivered exactly once, zero orphans. |
| Finalization (`end_audio`) | Hang on `end_audio` + cancel during recovery | `fault_during_finalization_hang_recovers_once_and_cancel_discards_late_result` | Timeout + restart replays and delivers once; cancelling during recovery clears retained audio and discards late finals without reviving the session. |
| Repeated crashes | 3 consecutive crashes exceeding `max_restarts = 2` | `repeated_crashes_hit_restart_bound_leave_no_orphans_and_allow_manual_recovery` | Automatic restarts halt at `retry_limit` (`SupervisorState::Failed`), `RecoveryWorkflow` surfaces `AppError::WorkerUnavailable`, zero orphan PIDs remain, explicit `supervisor.recover()` resets retry budget and restores readiness. |

## Running Locally

```sh
cargo test --locked -p voxa-speech --test fault_recovery --test recovery --test supervisor
```

## Untested Platforms

- **macOS (Apple Silicon)**: Executed and verified live process spawning, fault injection, reaping and UI responsiveness checks.
- **Linux (X11/Wayland)**: Not executed on live hardware in this pass; Unix process-reaping tests compile and target Unix (`#[cfg(unix)]`) and should be run on Linux CI runners.
- **Windows**: Not executed on live hardware in this pass; `fault_recovery.rs` and `recovery.rs` are currently gated to `#[cfg(unix)]` because PID liveness checks use `/bin/kill -0`. Portable `voxa-core` recovery unit tests (`cargo test --locked -p voxa-core --test recovery`) remain platform-independent.
