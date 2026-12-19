# Long-Recording Stress, Memory Pressure and Audio Integrity

This document records the declared resource limits, deterministic 30-minute stress scenarios, and verification results for Voxa's main-process audio capture, bounded backpressure queue, private temporary retention store, and separate speech worker recovery path.

## Declared limits

| Layer | Constant / Policy | Declared Limit | Source |
| --- | --- | --- | --- |
| Canonical PCM format | `CANONICAL_SAMPLE_RATE_HZ`, `BYTES_PER_SAMPLE`, `MAX_FRAME_SAMPLES` | 16 kHz mono signed 16-bit LE PCM; 640 samples (40 ms, 1,280 bytes) per frame | `crates/voxa-audio/src/lib.rs`, `crates/voxa-audio/src/retention.rs` |
| 30-minute audio budget | `30 * 60 * 16_000` samples | 45,000 canonical frames = 28,800,000 samples = 57,600,000 bytes (~54.93 MiB) | `crates/voxa-audio/tests/long_recording_stress.rs` |
| Capture queue | `DEFAULT_RECORDING_QUEUE` | 64 frames (~2.56 s; `64 * size_of::<CaptureFrame>()` = 83,968 bytes) | `crates/voxa-audio/src/session.rs` |
| Queue overflow policy | `CaptureSink::OVERFLOW_POLICY` | `OverflowPolicy::DropNewestReportLoss` (nonblocking callback, drops arriving frame, sets `is_intact() == false`) | `crates/voxa-audio/src/lib.rs` |
| Retention I/O buffer | `RETENTION_IO_BUFFER_BYTES` | 4,096 bytes (4 KiB fixed `BufWriter`/`BufReader` + one 1,280-byte frame buffer) | `crates/voxa-audio/src/retention.rs` |
| Default retention cap | `DEFAULT_RETENTION_DURATION` | 10 minutes = 15,000 frames = 9,600,000 samples = 19,200,000 bytes | `crates/voxa-audio/src/retention.rs` |
| Default recovery window | `DEFAULT_RECOVERY_MAX_AGE` | 5 minutes from recording start | `crates/voxa-audio/src/retention.rs` |
| Speech wire framing | `MAX_AUDIO_CHUNKS`, `MAX_CHUNK_SAMPLES`, `MAX_CONTROL_BYTES` | 1,000,000 chunks/request; 65,536 samples/chunk; 128 KiB control frame | `crates/voxa-speech-protocol/src/lib.rs`, `crates/voxa-speech-transport/src/lib.rs` |

## Stress scenarios

All stress tests use deterministic synthetic PCM and private temporary roots—no microphone hardware, real model weights, personal recordings, or network access are used.

### `crates/voxa-audio/tests/long_recording_stress.rs`

1. **`thirty_minute_lossless_capture_retention_replay_and_cleanup`**
   - Streams all 45,000 canonical frames (28,800,000 samples / 57,600,000 bytes / 30 minutes) through `capture_queue_with_meter(DEFAULT_RECORDING_QUEUE, ...)` into `RecordingRetention` configured with a 30-minute `RetentionLimits::from_duration`.
   - Verifies exact sample/frame/byte/duration counts, monotonic timestamps (`sequence * 40 ms`), peak queue depth `<= 64`, nonblocking callback latency (`max_offer_duration < 50 ms`), and live meter updates.
   - Measures real process heap usage via a `TrackingAllocator` wrapping `std::alloc::System`, verifying peak live heap delta stays bounded (`<= 2 MiB` ceiling, observed ~91 KiB) rather than buffering the 57.6 MB payload in RAM.
   - Replays the sealed 57.6 MB file twice (simulating worker crash + retry) and verifies bit-exact FNV-1a 64-bit checksums across all 28,800,000 samples.
   - Verifies `cleanup()` removes the temporary file and directory completely (0 bytes remaining).

2. **`thirty_minute_recording_with_slow_worker_surfaces_overflow_and_bounds_queue`**
   - Feeds 45,000 frames (30 minutes) at full callback speed while a slow consumer stalls every 16 frames.
   - Verifies `offered_frames == 45_000`, `offered_frames == queued_frames + dropped_frames`, `dropped_frames > 0`, `!is_intact()`, `peak_queue_depth <= 64`, `max_offer_duration < 50 ms`, live meter responsiveness, bit-exact integrity of every accepted frame, bounded heap delta, and complete temp-file cleanup.

3. **`simulated_storage_and_retention_limits_fail_explicitly_without_truncation_or_leaks`**
   - Feeds a 30-minute stream into `RetentionPolicy::default()` (10-minute cap): stops at exactly 15,000 frames / 9,600,000 samples / 19,200,000 bytes with `RetentionError::LimitExceeded(RetentionLimit::Bytes)`, preserves bit-exact replay of the retained 10 minutes, and cleans up cleanly.
   - Feeds into `RecoveryAudioStore` with a tight 1 MiB byte cap: stops at 819 frames (`<= 1,048,576` bytes) with `RetainError::Full`, replays bit-exactly, and cleans up on `clear()`.
   - Simulates missing and read-only (Unix `0500`) storage roots: fails explicitly with `RetentionError::Io` / `RetainError::Io` with zero leaked files.
   - Verifies zero leaked files on `cleanup_if_expired_at()` and `Drop`.

4. **`recorder_cancellation_under_backpressure_releases_input_and_preserves_loss_metric`**
   - Exercises `AudioRecorder` with `DEFAULT_RECORDING_QUEUE` under sustained consumer stall, verifying `cancel()` releases the input immediately, returns `SessionError::Ended`, and preserves `overflowed() > 0` / `!is_intact()`.

### `crates/voxa-speech/tests/long_recording_stress.rs` (Unix)

1. **`thirty_minute_worker_crash_recovery_replays_retained_audio_and_cleans_up`**
   - Streams 30 minutes (28,800,000 samples / 57,600,000 bytes) through `RecoveryWorkflow` + `RecoveryAudioStore` + `WorkerSupervisor` + the real `voxa-speech` worker process.
   - Kills the worker with `SIGKILL` at the 15-minute mark (14,400,000 samples), continues capturing the remaining 15 minutes into `RecoveryAudioStore`, waits for automatic worker restart and model reload, and replays all 28,800,000 samples (45,000 canonical 640-sample frames) over Unix pipes into the replacement worker.
   - Verifies exact sample count (`28,800,000`), bit-exact FNV-1a checksum match, single transcript delivery (`mock transcript: 28800000 samples`), duplicate rejection, complete cleanup of the 57.6 MB temporary file, and clean child reaping.

2. **`slow_speech_worker_triggers_bounded_capture_overflow_without_blocking_callback`**
   - Pairs `capture_queue(DEFAULT_RECORDING_QUEUE)` with a slow `SpeechEngine` (`SlowEngine`) served by `Worker<SlowEngine>`, verifying bounded queue depth, nonblocking callbacks, explicit overflow reporting, and valid wire-protocol completion for the accepted frames.

## Verification commands

Run from the repository root (with `cmake` on `PATH` when building `voxa-speech`):

```sh
cargo fmt --all -- --check
cargo clippy --locked -p voxa-audio --all-targets -- -D warnings
cargo clippy --locked -p voxa-speech --all-targets -- -D warnings
cargo test --locked -p voxa-audio --test long_recording_stress -- --nocapture
cargo test --locked -p voxa-audio
cargo test --locked -p voxa-speech --test long_recording_stress -- --nocapture
python3 tests/dependencies.py
```

## Observed results (Apple Silicon macOS)

| Scenario | Fed / Retained Samples | Peak Queue Depth | Peak Heap Delta | Max Callback Offer | Replay Fidelity | Cleanup |
| --- | --- | --- | --- | --- | --- | --- |
| 30m lossless capture + retention + 2x replay | 28,800,000 / 28,800,000 (57.6 MB) | `<= 64/64` (83,968 B budget) | ~91 KiB (vs. 57.6 MB audio) | `< 2 ms` (limit `< 50 ms`) | Bit-exact FNV-1a match on both replays | 0 bytes / 0 files remaining |
| 30m slow worker backpressure | 28,800,000 offered; overflow surfaced (`!is_intact()`) | `64/64` (bounded) | ~96 KiB | `< 1 ms` (limit `< 50 ms`) | Bit-exact for all accepted frames | 0 bytes / 0 files remaining |
| Default 10m & tight 1 MiB storage caps + I/O errors | 9,600,000 (19.2 MB) / 524,160 (1 MiB cap) | N/A | Bounded (4 KiB I/O buffer) | N/A | Bit-exact up to cap; no truncation | 0 bytes / 0 files remaining |
| 30m worker `SIGKILL` at 15m + respawn + full replay | 28,800,000 / 28,800,000 (57.6 MB) | N/A | Streaming replay (640-sample frames) | N/A | Bit-exact FNV-1a match; delivered once | 0 bytes / 0 files remaining; worker reaped |

## Untested platforms and remaining scope

- **Platforms not executed on hardware in this run**: Intel macOS (`x86_64-apple-darwin`), Windows (WASAPI / ACL-inherited temp root), and Linux (X11 / Wayland, PipeWire / PulseAudio / ALSA).
- **Real inference & hardware**: These tests validate the capture queue, retention store, recovery workflow, and framed IPC using synthetic PCM and mock/slow engines; real 30-minute recordings with live microphones and local Parakeet/Whisper model inference remain separate hardware/fixture checks.
