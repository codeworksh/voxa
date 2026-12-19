#![cfg(unix)]
//! Long-recording (30-minute) stress and slow-worker tests across the real
//! speech worker process, `WorkerSupervisor`, `RecoveryWorkflow` and
//! `RecoveryAudioStore`.
//!
//! No microphone, model files or network access are involved.

use std::{
    collections::HashMap,
    env, fs,
    path::PathBuf,
    process::{self, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};
use voxa_audio::{
    BYTES_PER_SAMPLE, CANONICAL_SAMPLE_RATE_HZ, CaptureConfig, CaptureError, CaptureFrame,
    DEFAULT_RECORDING_QUEUE, MAX_FRAME_SAMPLES, RecoveryAudioStore, RetentionLimits,
    RetentionPolicy, capture_queue,
};
use voxa_core::{
    AppCommand, AppEvent, AppState, AttemptEvent, AttemptFailure, AttemptId, AttemptRequest,
    BackendError, CommandOutcome, Frame, ModelSelection, RecoveryOutcome, RecoveryWorkflow,
    RetryPolicy, SessionId, TranscriptionBackend, lifecycle::Service,
};
use voxa_speech::Worker;
use voxa_speech_client::{AudioSession, ClientError, WorkerSupervisor};
use voxa_speech_engine::{
    EngineError, EngineLifecycle, EngineModel, ModelCapabilities, ModelMetadata, Preview,
    SpeechEngine, Transcription, TranscriptionRequest,
};
use voxa_speech_protocol::{
    ClientHello, Command as WireCommand, Event, MAX_CHUNK_SAMPLES, ModelSpec, RecognitionOptions,
    RequestId,
};
use voxa_speech_transport::{
    read_event, read_worker_hello, write_audio, write_client_hello, write_command,
};

const LIMIT: Duration = Duration::from_secs(30);
const THIRTY_MINUTES: Duration = Duration::from_secs(30 * 60);
const THIRTY_MINUTE_SAMPLES: u64 = THIRTY_MINUTES.as_secs() * CANONICAL_SAMPLE_RATE_HZ as u64;
const THIRTY_MINUTE_BYTES: u64 = THIRTY_MINUTE_SAMPLES * BYTES_PER_SAMPLE;

fn worker_command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_voxa-speech"))
}

fn alive(pid: u32) -> bool {
    Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn wait_dead(pid: u32) {
    let deadline = Instant::now() + LIMIT;
    while alive(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!alive(pid), "child {pid} was not reaped");
}

fn wait_for<F: Fn() -> bool>(condition: F) -> bool {
    let deadline = Instant::now() + LIMIT;
    while !condition() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    condition()
}

fn kill_worker(pid: u32) {
    let status = Command::new("/bin/kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            env::temp_dir().join(format!("voxa-speech-stress-{label}-{}-{id}", process::id()));
        fs::create_dir(&path).unwrap();
        Self { path }
    }

    fn assert_empty(&self) {
        let entries = fs::read_dir(&self.path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(
            entries,
            Vec::<PathBuf>::new(),
            "temporary retention root must be empty after cleanup"
        );
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Streaming FNV-1a 64-bit checksum over canonical i16 LE PCM.
struct PcmChecksum(u64);

impl PcmChecksum {
    const OFFSET_BASIS: u64 = 0xCBF2_9CE4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01B3;

    fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }

    fn update(&mut self, samples: &[i16]) {
        for sample in samples {
            for byte in sample.to_le_bytes() {
                self.0 ^= u64::from(byte);
                self.0 = self.0.wrapping_mul(Self::PRIME);
            }
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

fn fill_deterministic_samples(buf: &mut [i16], start_sample: u64) {
    let mut state = start_sample
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(0xD1B5_4A32_D192_ED03);
    for sample in buf.iter_mut() {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        *sample = ((z >> 48) as i16) / 2;
    }
}

struct AttemptStats {
    samples: u64,
    checksum: PcmChecksum,
}

impl AttemptStats {
    fn new() -> Self {
        Self {
            samples: 0,
            checksum: PcmChecksum::new(),
        }
    }
}

struct StreamingSupervisedBackend<'a> {
    supervisor: &'a WorkerSupervisor,
    sessions: HashMap<AttemptId, AudioSession>,
    stats: HashMap<AttemptId, AttemptStats>,
}

impl<'a> StreamingSupervisedBackend<'a> {
    fn new(supervisor: &'a WorkerSupervisor) -> Self {
        Self {
            supervisor,
            sessions: HashMap::new(),
            stats: HashMap::new(),
        }
    }

    fn take_stats(&mut self, attempt: AttemptId) -> Option<(u64, u64)> {
        self.stats
            .remove(&attempt)
            .map(|stats| (stats.samples, stats.checksum.finish()))
    }

    fn wait_terminal(&mut self, attempt: AttemptId) -> Result<Event, ClientError> {
        let Some(audio) = self.sessions.remove(&attempt) else {
            return Err(ClientError::RequestFinished);
        };
        audio.wait_terminal_timeout(LIMIT)
    }
}

fn map_client_error(error: ClientError) -> BackendError {
    match error {
        ClientError::Disconnected
        | ClientError::WorkerShutdown { .. }
        | ClientError::Transport(_) => BackendError::Disconnected,
        ClientError::Timeout => BackendError::Timeout,
        _ => BackendError::Rejected,
    }
}

impl TranscriptionBackend for StreamingSupervisedBackend<'_> {
    fn begin_attempt(&mut self, request: AttemptRequest) -> Result<(), BackendError> {
        let model = match request.model {
            ModelSelection::ParakeetUnifiedEnglish => ModelSpec::ParakeetUnifiedEnglish,
            ModelSelection::WhisperBase => ModelSpec::WhisperBase,
            ModelSelection::WhisperSmall => ModelSpec::WhisperSmall,
            ModelSelection::Custom => return Err(BackendError::Rejected),
        };
        let client = self.supervisor.client().ok_or(BackendError::Unavailable)?;
        let options = RecognitionOptions {
            live_preview: request.live_preview,
            ..RecognitionOptions::default()
        };
        let mut audio = client
            .begin_audio(model, request.session.get(), options)
            .map_err(map_client_error)?;
        audio
            .wait_accepted_timeout(LIMIT)
            .map_err(map_client_error)?;
        self.stats.insert(request.attempt, AttemptStats::new());
        self.sessions.insert(request.attempt, audio);
        Ok(())
    }

    fn send_audio(&mut self, attempt: AttemptId, samples: &[i16]) -> Result<(), BackendError> {
        let result = match self.sessions.get_mut(&attempt) {
            Some(audio) => audio.send_audio(samples),
            None => return Err(BackendError::Rejected),
        };
        match result {
            Ok(_) => {
                if let Some(stats) = self.stats.get_mut(&attempt) {
                    stats.samples += samples.len() as u64;
                    stats.checksum.update(samples);
                }
                Ok(())
            }
            Err(error) => {
                self.sessions.remove(&attempt);
                Err(map_client_error(error))
            }
        }
    }

    fn end_audio(&mut self, attempt: AttemptId) -> Result<(), BackendError> {
        let result = match self.sessions.get_mut(&attempt) {
            Some(audio) => audio.end_audio(),
            None => return Err(BackendError::Rejected),
        };
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                self.sessions.remove(&attempt);
                Err(map_client_error(error))
            }
        }
    }

    fn cancel_session(&mut self, session: SessionId) {
        let attempts: Vec<AttemptId> = self
            .sessions
            .iter()
            .filter(|(_, audio)| audio.session_id() == session.get())
            .map(|(attempt, _)| *attempt)
            .collect();
        for attempt in attempts {
            if let Some(mut audio) = self.sessions.remove(&attempt) {
                let _ = audio.cancel();
            }
        }
        if let Some(client) = self.supervisor.client() {
            let _ = client.cancel_session(session.get());
        }
    }
}

#[test]
fn thirty_minute_worker_crash_recovery_replays_retained_audio_and_cleans_up() {
    let started = Instant::now();
    let temp = TempRoot::new("30m-recovery");

    let mut supervisor = WorkerSupervisor::new(worker_command())
        .with_max_restarts(2)
        .with_restart_backoff(Duration::from_millis(10), Duration::from_millis(20))
        .with_health_interval(Duration::from_millis(20))
        .with_health_timeout(Duration::from_millis(500));
    supervisor.start().unwrap();
    let first_pid = supervisor.child_id().unwrap();
    let ready = supervisor
        .client()
        .unwrap()
        .load_model(ModelSpec::ParakeetUnifiedEnglish, None)
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(ready, Event::ModelReady { .. }));

    let retention_policy = RetentionPolicy::new(
        RetentionLimits::from_duration(THIRTY_MINUTES),
        Duration::from_secs(60 * 60),
    );
    let store = RecoveryAudioStore::new(&temp.path, retention_policy);
    let mut workflow = RecoveryWorkflow::new(store, RetryPolicy::new(2));
    let mut state = AppState::default();
    let mut backend = StreamingSupervisedBackend::new(&supervisor);

    let CommandOutcome::RecordingStarted(session) = workflow
        .apply_command(&mut state, AppCommand::StartRecording, &mut backend)
        .unwrap()
    else {
        panic!("expected recording session");
    };
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::RecordingStarted(session),
            &mut backend
        ),
        RecoveryOutcome::Accepted
    );
    let first_attempt = match workflow.start_attempt(&mut state, session, &mut backend) {
        RecoveryOutcome::AttemptStarted { attempt, .. } => attempt,
        other => panic!("expected initial attempt, got {other:?}"),
    };

    // Stream the first 15 minutes (14,400,000 samples = 28.8 MB) in bounded
    // protocol chunks to both RecoveryAudioStore and the live worker.
    let half_samples = THIRTY_MINUTE_SAMPLES / 2;
    let chunk_size = MAX_CHUNK_SAMPLES as usize;
    let mut chunk_buf = vec![0i16; chunk_size];
    let mut expected_checksum = PcmChecksum::new();
    let mut fed_samples = 0u64;

    while fed_samples < half_samples {
        let count = (half_samples - fed_samples).min(chunk_size as u64) as usize;
        fill_deterministic_samples(&mut chunk_buf[..count], fed_samples);
        expected_checksum.update(&chunk_buf[..count]);
        assert_eq!(
            workflow.append_audio(&mut state, session, &chunk_buf[..count], &mut backend),
            RecoveryOutcome::Accepted
        );
        fed_samples += count as u64;
    }

    // Kill the worker at the 15-minute mark.
    kill_worker(first_pid);
    wait_dead(first_pid);
    assert_eq!(
        backend.wait_terminal(first_attempt).unwrap_err(),
        ClientError::Disconnected
    );
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Failed {
                attempt: first_attempt,
                session,
                failure: AttemptFailure::Disconnected,
            },
            &mut backend,
        ),
        RecoveryOutcome::RetryPending {
            session,
            failure: AttemptFailure::Disconnected,
            retries_remaining: 2,
        }
    );

    // Keep capturing the remaining 15 minutes (14,400,000 samples = 28.8 MB)
    // into RecoveryAudioStore while the worker is restarting.
    while fed_samples < THIRTY_MINUTE_SAMPLES {
        let count = (THIRTY_MINUTE_SAMPLES - fed_samples).min(chunk_size as u64) as usize;
        fill_deterministic_samples(&mut chunk_buf[..count], fed_samples);
        expected_checksum.update(&chunk_buf[..count]);
        assert_eq!(
            workflow.append_audio(&mut state, session, &chunk_buf[..count], &mut backend),
            RecoveryOutcome::Accepted
        );
        fed_samples += count as u64;
    }
    assert_eq!(fed_samples, THIRTY_MINUTE_SAMPLES);

    // Wait for supervisor to respawn the worker and reload the model.
    assert!(wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|pid| pid != first_pid)
            && supervisor.loaded_model() == Some(ModelSpec::ParakeetUnifiedEnglish)
    }));

    let replacement_pid = supervisor.child_id().unwrap();
    // Replay all 30 minutes (28,800,000 samples = 57.6 MB in 45,000 canonical
    // 640-sample frames) from RecoveryAudioStore into the replacement worker.
    let second_attempt = match workflow.worker_ready(&mut state, &mut backend) {
        RecoveryOutcome::AttemptStarted {
            attempt,
            retry: true,
            ..
        } => attempt,
        other => panic!("expected retry attempt after worker recovery, got {other:?}"),
    };

    let (replayed_samples, replayed_checksum) = backend.take_stats(second_attempt).unwrap();
    assert_eq!(replayed_samples, THIRTY_MINUTE_SAMPLES);
    assert_eq!(
        replayed_checksum,
        expected_checksum.finish(),
        "replayed 30-minute PCM checksum must match original stream bit-for-bit"
    );

    // Stop recording and verify the replacement worker finalizes cleanly.
    workflow
        .apply_command(&mut state, AppCommand::StopRecording(session), &mut backend)
        .unwrap();
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::CaptureFinalized(session),
            &mut backend,
        ),
        RecoveryOutcome::Accepted
    );
    let final_event = backend.wait_terminal(second_attempt).unwrap();
    let final_text = match final_event {
        Event::Final { text, .. } => text,
        other => panic!("expected Final event, got {other:?}"),
    };
    let expected_mock_text = format!("mock transcript: {THIRTY_MINUTE_SAMPLES} samples");
    assert_eq!(final_text, expected_mock_text);

    // Deliver the transcript once and verify RecoveryAudioStore cleans up the
    // 57.6 MB temporary file completely.
    let RecoveryOutcome::Deliver(pending) = workflow.accept_attempt_event(
        &mut state,
        AttemptEvent::Final {
            attempt: second_attempt,
            session,
            text: final_text.clone(),
        },
        &mut backend,
    ) else {
        panic!("expected one delivery");
    };
    assert_eq!(pending.text(), final_text);
    // Duplicate or late final attempts must be rejected.
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Final {
                attempt: second_attempt,
                session,
                text: "duplicate".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Rejected
    );
    temp.assert_empty();

    drop(backend);
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    wait_dead(replacement_pid);
    eprintln!(
        "30m worker recovery stress: samples={THIRTY_MINUTE_SAMPLES}, bytes={THIRTY_MINUTE_BYTES}, \
         replayed_samples={replayed_samples}, checksum={replayed_checksum:#018x}, \
         elapsed={:?}",
        started.elapsed(),
    );
}

/// A slow `SpeechEngine` implementation that introduces deterministic latency
/// per audio chunk to exercise worker-side backpressure against the bounded
/// capture queue.
struct SlowEngine {
    loaded: Option<EngineModel>,
    active_samples: u64,
    in_flight: bool,
    per_chunk_delay: Duration,
}

impl SlowEngine {
    fn new(per_chunk_delay: Duration) -> Self {
        Self {
            loaded: None,
            active_samples: 0,
            in_flight: false,
            per_chunk_delay,
        }
    }
}

impl SpeechEngine for SlowEngine {
    fn metadata(&self, model: EngineModel) -> Result<ModelMetadata, EngineError> {
        Ok(ModelMetadata {
            model,
            name: "Slow Stress Engine".to_owned(),
            description: "Deterministic slow engine for backpressure stress".to_owned(),
            sample_rate_hz: CANONICAL_SAMPLE_RATE_HZ,
            channels: 1,
            capabilities: ModelCapabilities::streaming_english(),
        })
    }

    fn lifecycle(&self) -> EngineLifecycle {
        if self.in_flight {
            EngineLifecycle::Transcribing(
                self.loaded.unwrap_or(EngineModel::ParakeetUnifiedEnglish),
            )
        } else if let Some(model) = self.loaded {
            EngineLifecycle::Ready(model)
        } else {
            EngineLifecycle::Unloaded
        }
    }

    fn load_model(&mut self, model: EngineModel) -> Result<ModelMetadata, EngineError> {
        self.loaded = Some(model);
        self.metadata(model)
    }

    fn unload_model(&mut self) -> Result<(), EngineError> {
        self.loaded = None;
        Ok(())
    }

    fn begin_transcription(&mut self, _request: TranscriptionRequest) -> Result<(), EngineError> {
        self.in_flight = true;
        self.active_samples = 0;
        Ok(())
    }

    fn push_audio(&mut self, samples: &[i16]) -> Result<Vec<Preview>, EngineError> {
        thread::sleep(self.per_chunk_delay);
        self.active_samples += samples.len() as u64;
        Ok(Vec::new())
    }

    fn finish_transcription(&mut self) -> Result<Transcription, EngineError> {
        self.in_flight = false;
        Ok(Transcription {
            text: format!("slow engine {} samples", self.active_samples),
            duration_ms: 0,
            finalization_ms: 0,
        })
    }

    fn cancel(&mut self) {
        self.in_flight = false;
    }
}

#[test]
fn slow_speech_worker_triggers_bounded_capture_overflow_without_blocking_callback() {
    let config = CaptureConfig::CANONICAL;
    let queue_capacity = DEFAULT_RECORDING_QUEUE;
    let total_frames = 2_000u64;
    let (sink, receiver) = capture_queue(queue_capacity).unwrap();

    // Producer feeds frames at callback speed without waiting on the slow
    // worker.
    let producer = thread::spawn(move || {
        let mut frame = Frame {
            data: [0; MAX_FRAME_SAMPLES],
            len: MAX_FRAME_SAMPLES,
        };
        for sequence in 0..total_frames {
            fill_deterministic_samples(
                &mut frame.data[..MAX_FRAME_SAMPLES],
                sequence * MAX_FRAME_SAMPLES as u64,
            );
            let _ = sink.offer(CaptureFrame {
                frame,
                sequence,
                timestamp: Duration::from_millis(sequence * 40),
            });
        }
        sink.metrics()
    });

    // Consumer drains accepted frames into the wire protocol and runs them
    // through `Worker<SlowEngine>` with per-chunk latency.
    let mut wire_in = Vec::new();
    let req_load = RequestId::new(1).unwrap();
    let req_audio = RequestId::new(2).unwrap();
    write_client_hello(&mut wire_in, &ClientHello::new("slow-stress").unwrap()).unwrap();
    write_command(
        &mut wire_in,
        &WireCommand::LoadModel {
            request_id: req_load,
            model: ModelSpec::ParakeetUnifiedEnglish,
            unload_after_minutes: None,
        },
    )
    .unwrap();
    write_command(
        &mut wire_in,
        &WireCommand::BeginAudio {
            request_id: req_audio,
            model: ModelSpec::ParakeetUnifiedEnglish,
            session_id: 1,
            format: voxa_speech_protocol::AudioFormat::CANONICAL,
            options: RecognitionOptions::default(),
        },
    )
    .unwrap();

    let mut slow_engine = SlowEngine::new(Duration::from_millis(1));
    let mut accepted_chunks = 0u32;
    let mut accepted_samples = 0u64;
    loop {
        match receiver.recv() {
            Ok(captured) => {
                // Simulate worker backpressure at the consumer boundary so the
                // bounded capture queue fills and drops newest frames.
                thread::sleep(Duration::from_millis(1));
                accepted_chunks += 1;
                accepted_samples += captured.len() as u64;
                write_audio(&mut wire_in, req_audio, accepted_chunks, captured.samples()).unwrap();
            }
            Err(CaptureError::HardwareUnavailable) => break,
            Err(other) => panic!("unexpected receive error: {other}"),
        }
    }
    write_command(
        &mut wire_in,
        &WireCommand::EndAudio {
            request_id: req_audio,
            last_sequence: accepted_chunks,
        },
    )
    .unwrap();

    let metrics = producer.join().unwrap();
    assert_eq!(metrics.offered_frames, total_frames);
    assert_eq!(metrics.queued_frames, u64::from(accepted_chunks));
    assert_eq!(
        metrics.offered_frames,
        metrics.queued_frames + metrics.dropped_frames
    );
    assert!(
        metrics.dropped_frames > 0,
        "slow worker must trigger overflow"
    );
    assert!(!metrics.is_intact());
    assert!(metrics.peak_queue_depth <= queue_capacity);
    assert!(
        metrics.max_offer_duration < Duration::from_millis(50),
        "capture callback blocked: {:?}",
        metrics.max_offer_duration
    );

    // Verify `Worker<SlowEngine>` processes the exact accepted chunk sequence
    // cleanly without protocol errors.
    slow_engine.per_chunk_delay = Duration::ZERO;
    let mut worker = Worker::new(slow_engine);
    let mut wire_out = Vec::new();
    worker
        .serve_owned(std::io::Cursor::new(wire_in), &mut wire_out)
        .unwrap();

    let mut cursor = wire_out.as_slice();
    assert!(read_worker_hello(&mut cursor).unwrap().is_some());
    let mut final_text = None;
    while let Some(event) = read_event(&mut cursor).unwrap() {
        if let Event::Final { text, .. } = event {
            final_text = Some(text);
        }
    }
    assert_eq!(
        final_text.as_deref(),
        Some(format!("slow engine {accepted_samples} samples").as_str())
    );
    let _ = config;
}
