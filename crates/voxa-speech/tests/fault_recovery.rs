#![cfg(unix)]
//! Fault-injection and recovery integration suite for the standalone speech
//! worker process (GitHub issue #127).
//!
//! Each test drives a real `WorkerSupervisor` against the real `voxa-speech`
//! binary (deterministic mock engine, no microphone, model files or network)
//! wrapped by a lightweight framed-IPC fault injector that triggers exact
//! crashes and hangs during:
//! - model load (`load_model`),
//! - active PCM streaming (`audio` chunks),
//! - finalization (`end_audio`), and
//! - repeated crashes that exhaust the bounded restart policy.
//!
//! Every scenario runs a concurrent UI responsiveness probe (nonblocking
//! `voxa_core::dispatch::command_channel` + `SnapshotPublisher` backed by an
//! off-UI core owner thread) and verifies:
//! - bounded restarts and visible failure/recovery states,
//! - preserved retry audio replayed in order after restart,
//! - zero orphan worker processes (all proxy and worker PIDs reaped),
//! - exactly-once final delivery (never duplicated, never partial-pasted,
//!   and cancelled sessions discard late responses), and
//! - uninterrupted UI command/snapshot responsiveness during worker faults.

use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use voxa_core::{
    AppCommand, AppError, AppEvent, AppState, AttemptEvent, AttemptFailure, AttemptId,
    AttemptRequest, BackendError, CommandOutcome, ModelSelection, RecordingState, RecoveryOutcome,
    RecoveryWorkflow, RetainError, RetainedAudio, RetryPolicy, SessionId, TranscriptionBackend,
    dispatch::command_channel,
    lifecycle::Service,
    snapshot::{SnapshotPublisher, Subscription},
};
use voxa_speech_client::{
    ClientError, RequestDeadlines, SupervisorState, WorkerFailureKind, WorkerSupervisor,
};
use voxa_speech_protocol::{Event, ModelSpec, RecognitionOptions};

const LIMIT: Duration = Duration::from_secs(8);
const MAX_UI_DISPATCH_LATENCY: Duration = Duration::from_millis(50);

/// Framed-IPC fault injector wrapping the real `voxa-speech` binary.
///
/// Protocol framing matches `crates/voxa-speech-transport/src/lib.rs`:
/// `[kind: u8][len: u32 LE][payload: len bytes]`, where `kind == 1` is JSON
/// control and `kind == 2` is binary PCM (`[request_id: u64 LE][seq: u32 LE]`).
///
/// `VOXA_FAULT_PLAN` is a comma-separated list of per-spawn directives:
/// - `ok`: exec the real `voxa-speech` directly (no proxy overhead).
/// - `load:crash`: exit abruptly when `load_model` arrives.
/// - `load:hang`: hang indefinitely when `load_model` arrives.
/// - `stream:<seq>:crash`: forward earlier chunks, then exit abruptly on PCM
///   sequence `<seq>`.
/// - `stream:<seq>:hang`: forward earlier chunks, then hang on PCM `<seq>`.
/// - `finalize:crash`: forward all chunks, then exit abruptly on `end_audio`.
/// - `finalize:hang`: forward all chunks, then hang indefinitely on `end_audio`.
///
/// Every spawned PID (both proxy and inner `voxa-speech`, when used) is
/// appended to `$VOXA_FAULT_STATE_DIR/pids.txt` so the test can verify that
/// zero orphan processes remain alive.
const FAULT_PROXY_SCRIPT: &str = r#"
import json
import os
import struct
import subprocess
import sys
import threading
import time

state_dir = os.environ["VOXA_FAULT_STATE_DIR"]
real_worker = os.environ["VOXA_REAL_WORKER"]
plan = [p.strip() for p in os.environ.get("VOXA_FAULT_PLAN", "ok").split(",") if p.strip()]
count_path = os.path.join(state_dir, "count.txt")
pids_path = os.path.join(state_dir, "pids.txt")

def record_pid(pid):
    with open(pids_path, "a", encoding="utf-8") as fh:
        fh.write(f"{pid}\n")
        fh.flush()

count = 0
if os.path.exists(count_path):
    with open(count_path, "r", encoding="utf-8") as fh:
        raw = fh.read().strip()
        if raw:
            count = int(raw)
count += 1
with open(count_path, "w", encoding="utf-8") as fh:
    fh.write(f"{count}\n")
    fh.flush()

record_pid(os.getpid())
directive = plan[count - 1] if count - 1 < len(plan) else "ok"

if directive == "ok":
    os.execv(real_worker, [real_worker])

child = subprocess.Popen(
    [real_worker],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
)
record_pid(child.pid)

def read_exact(stream, n):
    buf = bytearray()
    while len(buf) < n:
        chunk = stream.read(n - len(buf))
        if not chunk:
            return None
        buf.extend(chunk)
    return bytes(buf)

def read_frame(stream):
    header = read_exact(stream, 5)
    if header is None:
        return None
    kind = header[0]
    length = struct.unpack("<I", header[1:5])[0]
    payload = read_exact(stream, length)
    if payload is None:
        return None
    return kind, header, payload

def relay_stdout():
    out = sys.stdout.buffer
    while True:
        frame = read_frame(child.stdout)
        if frame is None:
            break
        _, header, payload = frame
        try:
            out.write(header)
            out.write(payload)
            out.flush()
        except BrokenPipeError:
            break

relay = threading.Thread(target=relay_stdout, daemon=True)
relay.start()

def crash_now():
    try:
        child.kill()
        child.wait(timeout=1)
    except Exception:
        pass
    os._exit(137)

def hang_forever():
    # Stop forwarding frames and stop answering pings until the supervisor
    # reaps this process.
    while True:
        time.sleep(60)

stdin_buf = sys.stdin.buffer
while True:
    frame = read_frame(stdin_buf)
    if frame is None:
        break
    kind, header, payload = frame
    if kind == 1:
        msg = json.loads(payload.decode("utf-8"))
        msg_type = msg.get("type")
        if directive == "load:crash" and msg_type == "load_model":
            crash_now()
        if directive == "load:hang" and msg_type == "load_model":
            hang_forever()
        if directive == "finalize:crash" and msg_type == "end_audio":
            crash_now()
        if directive == "finalize:hang" and msg_type == "end_audio":
            hang_forever()
    elif kind == 2 and directive.startswith("stream:"):
        parts = directive.split(":")
        target_seq = int(parts[1])
        action = parts[2]
        seq = struct.unpack("<I", payload[8:12])[0]
        if seq == target_seq:
            if action == "crash":
                crash_now()
            if action == "hang":
                hang_forever()
    try:
        child.stdin.write(header)
        child.stdin.write(payload)
        child.stdin.flush()
    except BrokenPipeError:
        break

try:
    child.stdin.close()
except Exception:
    pass
child.wait()
"#;

fn timeout() -> ! {
    eprintln!("fault_recovery integration test timed out");
    std::process::exit(2);
}

fn arm_test_timeout() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(25));
        timeout();
    });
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
    assert!(!alive(pid), "orphan process {pid} remained alive");
}

fn wait_for<F: Fn() -> bool>(condition: F) -> bool {
    let deadline = Instant::now() + LIMIT;
    while !condition() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    condition()
}

struct FaultFixture {
    dir: PathBuf,
}

impl FaultFixture {
    fn new(tag: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "voxa-fault-recovery-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn command(&self, plan: &str) -> Command {
        let mut command = Command::new("python3");
        command
            .args(["-u", "-c", FAULT_PROXY_SCRIPT])
            .env("VOXA_REAL_WORKER", env!("CARGO_BIN_EXE_voxa-speech"))
            .env("VOXA_FAULT_STATE_DIR", &self.dir)
            .env("VOXA_FAULT_PLAN", plan);
        command
    }

    fn recorded_pids(&self) -> Vec<u32> {
        let path = self.dir.join("pids.txt");
        let Ok(content) = std::fs::read_to_string(path) else {
            return Vec::new();
        };
        content
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect()
    }

    fn assert_all_pids_reaped(&self) {
        let pids = self.recorded_pids();
        assert!(!pids.is_empty(), "expected at least one spawned worker PID");
        for pid in pids {
            wait_dead(pid);
        }
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for FaultFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.path());
    }
}

fn noop_waker() -> Waker {
    fn clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
    // Safe: the raw waker carries a null data pointer and no-op functions.
    #[allow(unsafe_code)]
    unsafe {
        Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE))
    }
}

fn try_poll_snapshot(subscription: &mut Subscription) -> bool {
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(subscription.changed());
    matches!(Pin::as_mut(&mut fut).poll(&mut cx), Poll::Ready(Some(_)))
}

/// Concurrent UI responsiveness probe mirroring `voxa-gpui-prototype/src/bridge.rs`.
///
/// Runs an off-UI core owner draining `CommandReceiver` into `AppState` and
/// publishing `UiSnapshot` updates, while a simulated UI thread dispatches
/// nonblocking commands and polls snapshots every 5 ms throughout worker
/// hangs, crashes and restarts.
struct UiResponsivenessProbe {
    running: Arc<AtomicBool>,
    ticks: Arc<AtomicU64>,
    snapshots: Arc<AtomicU64>,
    max_dispatch_us: Arc<AtomicU64>,
    ui_thread: Option<JoinHandle<()>>,
    owner_thread: Option<JoinHandle<()>>,
}

impl UiResponsivenessProbe {
    fn start() -> Self {
        let (sender, mut receiver) = command_channel();
        let mut state = AppState::default();
        let publisher = Arc::new(SnapshotPublisher::new(&state));
        let owner_publisher = publisher.clone();
        let owner_thread = thread::Builder::new()
            .name("voxa-fault-test-core-owner".into())
            .spawn(move || {
                while let Some(result) = receiver.dispatch_next(&mut state, |_outcome, state| {
                    owner_publisher.publish(state);
                }) {
                    let _ = result;
                }
            })
            .unwrap();

        let running = Arc::new(AtomicBool::new(true));
        let ticks = Arc::new(AtomicU64::new(0));
        let snapshots = Arc::new(AtomicU64::new(0));
        let max_dispatch_us = Arc::new(AtomicU64::new(0));

        let ui_running = running.clone();
        let ui_ticks = ticks.clone();
        let ui_snapshots = snapshots.clone();
        let ui_max_us = max_dispatch_us.clone();
        let ui_thread = thread::Builder::new()
            .name("voxa-fault-test-ui-probe".into())
            .spawn(move || {
                let mut subscription = publisher.subscribe();
                let mut toggle = false;
                while ui_running.load(Ordering::Acquire) {
                    toggle = !toggle;
                    let started = Instant::now();
                    let _ = sender.try_send(AppCommand::SetLiveTranscription(toggle));
                    if try_poll_snapshot(&mut subscription) {
                        ui_snapshots.fetch_add(1, Ordering::Relaxed);
                    }
                    let elapsed_us = started.elapsed().as_micros() as u64;
                    ui_max_us.fetch_max(elapsed_us, Ordering::Relaxed);
                    ui_ticks.fetch_add(1, Ordering::Relaxed);
                    thread::sleep(Duration::from_millis(5));
                }
            })
            .unwrap();

        Self {
            running,
            ticks,
            snapshots,
            max_dispatch_us,
            ui_thread: Some(ui_thread),
            owner_thread: Some(owner_thread),
        }
    }

    fn ticks(&self) -> u64 {
        self.ticks.load(Ordering::Relaxed)
    }

    fn finish_and_assert(mut self, min_ticks_during_fault: u64) {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.ui_thread.take() {
            handle.join().unwrap();
        }
        if let Some(handle) = self.owner_thread.take() {
            handle.join().unwrap();
        }
        let total_ticks = self.ticks.load(Ordering::Relaxed);
        let observed_snapshots = self.snapshots.load(Ordering::Relaxed);
        let max_dispatch = Duration::from_micros(self.max_dispatch_us.load(Ordering::Relaxed));
        assert!(
            total_ticks >= min_ticks_during_fault,
            "UI probe stalled: only {total_ticks} ticks completed (expected >= {min_ticks_during_fault})"
        );
        assert!(
            observed_snapshots > 0,
            "UI probe observed no snapshot updates"
        );
        assert!(
            max_dispatch < MAX_UI_DISPATCH_LATENCY,
            "UI command dispatch exceeded bound: {max_dispatch:?} >= {MAX_UI_DISPATCH_LATENCY:?}"
        );
    }
}

impl Drop for UiResponsivenessProbe {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(handle) = self.ui_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.owner_thread.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Default)]
struct RetentionState {
    sessions: HashMap<SessionId, Vec<i16>>,
    cleared: Vec<SessionId>,
}

#[derive(Clone, Default)]
struct TestRetention {
    inner: Arc<Mutex<RetentionState>>,
}

impl TestRetention {
    fn samples(&self, session: SessionId) -> Vec<i16> {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .get(&session)
            .cloned()
            .unwrap_or_default()
    }

    fn was_cleared(&self, session: SessionId) -> bool {
        self.inner.lock().unwrap().cleared.contains(&session)
    }
}

impl RetainedAudio for TestRetention {
    fn append(&mut self, session: SessionId, samples: &[i16]) -> Result<(), RetainError> {
        self.inner
            .lock()
            .unwrap()
            .sessions
            .entry(session)
            .or_default()
            .extend_from_slice(samples);
        Ok(())
    }

    fn replay(
        &mut self,
        session: SessionId,
        consumer: &mut dyn FnMut(&[i16]),
    ) -> Result<(), RetainError> {
        let samples = self
            .inner
            .lock()
            .unwrap()
            .sessions
            .get(&session)
            .cloned()
            .ok_or(RetainError::Missing)?;
        for chunk in samples.chunks(320) {
            consumer(chunk);
        }
        Ok(())
    }

    fn clear(&mut self, session: SessionId) {
        let mut state = self.inner.lock().unwrap();
        state.sessions.remove(&session);
        state.cleared.push(session);
    }
}

struct SupervisedBackend<'a> {
    supervisor: &'a WorkerSupervisor,
    sessions: HashMap<AttemptId, voxa_speech_client::AudioSession>,
    sent: HashMap<AttemptId, Vec<i16>>,
    request_ids: HashMap<AttemptId, u64>,
    cancelled: Vec<SessionId>,
}

impl<'a> SupervisedBackend<'a> {
    fn new(supervisor: &'a WorkerSupervisor) -> Self {
        Self {
            supervisor,
            sessions: HashMap::new(),
            sent: HashMap::new(),
            request_ids: HashMap::new(),
            cancelled: Vec::new(),
        }
    }

    fn request_id(&self, attempt: AttemptId) -> Option<u64> {
        self.request_ids.get(&attempt).copied()
    }

    fn sent_samples(&self, attempt: AttemptId) -> usize {
        self.sent.get(&attempt).map_or(0, Vec::len)
    }

    fn attempt_count(&self) -> usize {
        self.request_ids.len()
    }

    fn recv_event(&mut self, attempt: AttemptId, timeout: Duration) -> Result<Event, ClientError> {
        let Some(audio) = self.sessions.get_mut(&attempt) else {
            return Err(ClientError::RequestFinished);
        };
        audio.recv_timeout(timeout)
    }

    fn wait_terminal(
        &mut self,
        attempt: AttemptId,
        timeout: Duration,
    ) -> Result<Event, ClientError> {
        let Some(audio) = self.sessions.remove(&attempt) else {
            return Err(ClientError::RequestFinished);
        };
        audio.wait_terminal_timeout(timeout)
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

impl TranscriptionBackend for SupervisedBackend<'_> {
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
        self.request_ids
            .insert(request.attempt, audio.request_id().get());
        self.sent.entry(request.attempt).or_default();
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
                self.sent
                    .entry(attempt)
                    .or_default()
                    .extend_from_slice(samples);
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
        self.cancelled.push(session);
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

fn fault_supervisor(command: Command, max_restarts: u32) -> WorkerSupervisor {
    WorkerSupervisor::new(command)
        .with_max_restarts(max_restarts)
        .with_restart_backoff(Duration::from_millis(15), Duration::from_millis(30))
        .with_health_interval(Duration::from_millis(20))
        .with_health_timeout(Duration::from_millis(120))
        .with_ready_timeout(Duration::from_secs(3))
        .with_request_deadlines(
            RequestDeadlines::default()
                .with_request_timeout(Duration::from_millis(250))
                .with_model_load_timeout(Duration::from_millis(250))
                .with_transcription_timeout(Duration::from_millis(250)),
        )
}

fn start_session(
    workflow: &mut RecoveryWorkflow<TestRetention>,
    state: &mut AppState,
    backend: &mut SupervisedBackend<'_>,
) -> SessionId {
    let CommandOutcome::RecordingStarted(session) = workflow
        .apply_command(state, AppCommand::StartRecording, backend)
        .unwrap()
    else {
        panic!("expected a recording session");
    };
    assert_eq!(
        workflow.accept_event(state, AppEvent::RecordingStarted(session), backend),
        RecoveryOutcome::Accepted
    );
    session
}

fn start_attempt(
    workflow: &mut RecoveryWorkflow<TestRetention>,
    state: &mut AppState,
    backend: &mut SupervisedBackend<'_>,
    session: SessionId,
) -> AttemptId {
    match workflow.start_attempt(state, session, backend) {
        RecoveryOutcome::AttemptStarted {
            session: started,
            attempt,
            retry: false,
            ..
        } if started == session => attempt,
        other => panic!("expected initial attempt, got {other:?}"),
    }
}

#[test]
fn fault_during_load_crash_restarts_restores_model_and_keeps_ui_responsive() {
    arm_test_timeout();
    let fixture = FaultFixture::new("load-crash");
    let probe = UiResponsivenessProbe::start();
    let mut supervisor = fault_supervisor(fixture.command("load:crash,ok"), 2);
    supervisor.start().unwrap();
    let first_pid = supervisor.child_id().unwrap();

    let ticks_before = probe.ticks();
    let client = supervisor.client().unwrap();
    let err = client
        .load_model(ModelSpec::ParakeetUnifiedEnglish, Some(5))
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap_err();
    assert_eq!(err, ClientError::Disconnected);

    assert!(wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|pid| pid != first_pid)
            && supervisor.loaded_model() == Some(ModelSpec::ParakeetUnifiedEnglish)
    }));
    let ticks_after = probe.ticks();
    assert!(
        ticks_after > ticks_before,
        "UI loop did not tick during load crash recovery"
    );

    let status = supervisor.status();
    assert_eq!(status.state, SupervisorState::Ready);
    assert_eq!(status.restarts, 1);
    assert_eq!(status.retry_limit, 2);
    assert_eq!(status.last_failure, Some(WorkerFailureKind::Disconnected));
    wait_dead(first_pid);

    // Replacement worker has the model restored and transcribes cleanly.
    let replacement = supervisor.client().unwrap();
    let final_event = replacement
        .transcribe_recording(
            ModelSpec::ParakeetUnifiedEnglish,
            101,
            RecognitionOptions::default(),
            &[0; 320],
        )
        .unwrap();
    assert!(matches!(
        final_event,
        Event::Final { ref text, .. } if text == "mock transcript: 320 samples"
    ));

    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    fixture.assert_all_pids_reaped();
    probe.finish_and_assert(5);
}

#[test]
fn fault_during_load_hang_times_out_restarts_and_keeps_ui_responsive() {
    arm_test_timeout();
    let fixture = FaultFixture::new("load-hang");
    let probe = UiResponsivenessProbe::start();
    // Spawn 1 hangs during direct `load_model`; spawn 2 recovers cleanly.
    let mut supervisor = fault_supervisor(fixture.command("load:hang,ok"), 2);
    supervisor.start().unwrap();
    let first_pid = supervisor.child_id().unwrap();

    let ticks_before = probe.ticks();
    let client = supervisor.client().unwrap();
    // Configured model_load deadline is 250 ms; the hung worker never replies.
    let err = client
        .load_model(ModelSpec::ParakeetUnifiedEnglish, Some(5))
        .unwrap()
        .wait()
        .unwrap_err();
    assert_eq!(err, ClientError::Timeout);

    // Once the timed-out load request is abandoned, the watchdog's health ping
    // times out, kills and reaps the hung worker, and restarts a clean worker.
    assert!(wait_for(|| {
        supervisor.is_ready() && supervisor.child_id().is_some_and(|pid| pid != first_pid)
    }));
    let ticks_after = probe.ticks();
    assert!(
        ticks_after >= ticks_before + 10,
        "UI loop stalled during load hang/recovery: before={ticks_before}, after={ticks_after}"
    );

    let status = supervisor.status();
    assert_eq!(status.state, SupervisorState::Ready);
    assert_eq!(status.restarts, 1);
    assert_eq!(status.retry_limit, 2);
    assert_eq!(status.last_failure, Some(WorkerFailureKind::TimedOut));
    wait_dead(first_pid);

    // The replacement worker loads the model and transcribes cleanly.
    let replacement = supervisor.client().unwrap();
    let ready = replacement
        .load_model(ModelSpec::ParakeetUnifiedEnglish, Some(5))
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(ready, Event::ModelReady { .. }));
    let final_event = replacement
        .transcribe_recording(
            ModelSpec::ParakeetUnifiedEnglish,
            102,
            RecognitionOptions::default(),
            &[0; 160],
        )
        .unwrap();
    assert!(matches!(
        final_event,
        Event::Final { ref text, .. } if text == "mock transcript: 160 samples"
    ));

    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    fixture.assert_all_pids_reaped();

    // Part B: hang during automatic model restore after a load crash.
    // Spawn 1 crashes on load -> restart #1 (spawn 2) hangs during restore_model
    // -> supervisor kills/reaps spawn 2 and restart #2 (spawn 3) restores model.
    let restore_fixture = FaultFixture::new("load-restore-hang");
    let mut restore_supervisor =
        fault_supervisor(restore_fixture.command("load:crash,load:hang,ok"), 2);
    restore_supervisor.start().unwrap();
    let crashed_pid = restore_supervisor.child_id().unwrap();
    let ticks_restore_before = probe.ticks();
    let err = restore_supervisor
        .client()
        .unwrap()
        .load_model(ModelSpec::ParakeetUnifiedEnglish, Some(5))
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap_err();
    assert_eq!(err, ClientError::Disconnected);

    assert!(wait_for(|| {
        restore_supervisor.is_ready()
            && restore_supervisor
                .child_id()
                .is_some_and(|pid| pid != crashed_pid)
            && restore_supervisor.loaded_model() == Some(ModelSpec::ParakeetUnifiedEnglish)
    }));
    assert!(probe.ticks() >= ticks_restore_before + 10);
    let restore_status = restore_supervisor.status();
    assert_eq!(restore_status.state, SupervisorState::Ready);
    assert_eq!(restore_status.restarts, 2);
    assert_eq!(
        restore_status.last_failure,
        Some(WorkerFailureKind::Readiness)
    );
    let done = restore_supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    restore_fixture.assert_all_pids_reaped();

    probe.finish_and_assert(20);
}

#[test]
fn fault_during_streaming_crash_preserves_audio_replays_and_delivers_once() {
    arm_test_timeout();
    let fixture = FaultFixture::new("stream-crash");
    let probe = UiResponsivenessProbe::start();
    let mut supervisor = fault_supervisor(fixture.command("stream:2:crash,ok"), 2);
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

    let retention = TestRetention::default();
    let mut workflow = RecoveryWorkflow::new(retention.clone(), RetryPolicy::new(2));
    let mut state = AppState::default();
    let mut backend = SupervisedBackend::new(&supervisor);
    workflow
        .apply_command(
            &mut state,
            AppCommand::SetLiveTranscription(true),
            &mut backend,
        )
        .unwrap();

    let session = start_session(&mut workflow, &mut state, &mut backend);
    let first = start_attempt(&mut workflow, &mut state, &mut backend, session);
    let first_request = backend.request_id(first).unwrap();

    // Chunk 1 succeeds and emits an ACK + provisional preview (never a paste).
    assert_eq!(
        workflow.append_audio(&mut state, session, &[1; 160], &mut backend),
        RecoveryOutcome::Accepted
    );
    assert!(matches!(
        backend.recv_event(first, LIMIT).unwrap(),
        Event::AudioAck {
            sequence: 1,
            samples: 160,
            ..
        }
    ));
    if let Ok(Event::Partial { sequence, text, .. }) =
        backend.recv_event(first, Duration::from_millis(200))
    {
        assert_eq!(
            workflow.accept_attempt_event(
                &mut state,
                AttemptEvent::Partial {
                    attempt: first,
                    session,
                    sequence: u64::from(sequence),
                    text,
                },
                &mut backend,
            ),
            RecoveryOutcome::Preview
        );
        assert!(workflow.pending_delivery().is_none());
    }

    // Chunk 2 triggers a worker crash mid-stream.
    let ticks_before = probe.ticks();
    let _ = workflow.append_audio(&mut state, session, &[2; 160], &mut backend);
    assert_eq!(retention.samples(session).len(), 320);
    assert_eq!(
        backend.wait_terminal(first, LIMIT).unwrap_err(),
        ClientError::Disconnected
    );
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Failed {
                attempt: first,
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

    // Additional audio captured while the worker is down is retained.
    assert_eq!(
        workflow.append_audio(&mut state, session, &[3; 160], &mut backend),
        RecoveryOutcome::Accepted
    );
    assert_eq!(retention.samples(session).len(), 480);

    assert!(wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|pid| pid != first_pid)
            && supervisor.loaded_model() == Some(ModelSpec::ParakeetUnifiedEnglish)
    }));
    assert!(probe.ticks() > ticks_before);
    wait_dead(first_pid);

    let second = match workflow.worker_ready(&mut state, &mut backend) {
        RecoveryOutcome::AttemptStarted {
            session: started,
            attempt,
            retry: true,
            retries_used: 1,
            retries_remaining: 1,
        } => {
            assert_eq!(started, session);
            attempt
        }
        other => panic!("expected retry attempt, got {other:?}"),
    };
    assert!(second > first);
    assert!(backend.request_id(second).unwrap() > first_request);
    assert_eq!(backend.sent_samples(second), 480);

    // Finish recording and verify exactly-once final delivery.
    assert_eq!(
        workflow.append_audio(&mut state, session, &[4; 160], &mut backend),
        RecoveryOutcome::Accepted
    );
    workflow
        .apply_command(&mut state, AppCommand::StopRecording(session), &mut backend)
        .unwrap();
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::CaptureFinalized(session),
            &mut backend
        ),
        RecoveryOutcome::Accepted
    );
    let Event::Final { text, .. } = backend.wait_terminal(second, LIMIT).unwrap() else {
        panic!("expected final transcript from replacement worker");
    };
    assert_eq!(text, "mock transcript: 640 samples");

    let RecoveryOutcome::Deliver(pending) = workflow.accept_attempt_event(
        &mut state,
        AttemptEvent::Final {
            attempt: second,
            session,
            text: text.clone(),
        },
        &mut backend,
    ) else {
        panic!("expected exactly one delivery");
    };
    assert_eq!(pending.text(), text);
    assert!(retention.samples(session).is_empty());
    assert!(retention.was_cleared(session));

    // Duplicate or stale finals must be rejected.
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Final {
                attempt: second,
                session,
                text: "duplicate".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Rejected
    );
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Final {
                attempt: first,
                session,
                text: "stale".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Rejected
    );
    assert!(workflow.confirm_delivery(&mut state, session));
    assert!(!workflow.confirm_delivery(&mut state, session));
    assert_eq!(state.recording(), RecordingState::Idle);
    assert_eq!(backend.attempt_count(), 2);

    drop(backend);
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    fixture.assert_all_pids_reaped();
    probe.finish_and_assert(5);
}

#[test]
fn fault_during_streaming_hang_preserves_audio_replays_and_delivers_once() {
    arm_test_timeout();
    let fixture = FaultFixture::new("stream-hang");
    let probe = UiResponsivenessProbe::start();
    let mut supervisor = fault_supervisor(fixture.command("stream:2:hang,ok"), 2);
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

    let retention = TestRetention::default();
    let mut workflow = RecoveryWorkflow::new(retention.clone(), RetryPolicy::new(2));
    let mut state = AppState::default();
    let mut backend = SupervisedBackend::new(&supervisor);

    let session = start_session(&mut workflow, &mut state, &mut backend);
    let first = start_attempt(&mut workflow, &mut state, &mut backend, session);

    // Chunk 1 is ACKed normally.
    assert_eq!(
        workflow.append_audio(&mut state, session, &[1; 160], &mut backend),
        RecoveryOutcome::Accepted
    );
    assert!(matches!(
        backend.recv_event(first, LIMIT).unwrap(),
        Event::AudioAck {
            sequence: 1,
            samples: 160,
            ..
        }
    ));

    // Chunk 2 hangs the worker mid-stream; waiting for its ACK times out.
    let ticks_before = probe.ticks();
    assert_eq!(
        workflow.append_audio(&mut state, session, &[2; 160], &mut backend),
        RecoveryOutcome::Accepted
    );
    assert_eq!(
        backend
            .recv_event(first, Duration::from_millis(180))
            .unwrap_err(),
        ClientError::Timeout
    );
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Failed {
                attempt: first,
                session,
                failure: AttemptFailure::Timeout,
            },
            &mut backend,
        ),
        RecoveryOutcome::RetryPending {
            session,
            failure: AttemptFailure::Timeout,
            retries_remaining: 2,
        }
    );
    assert_eq!(retention.samples(session).len(), 320);

    // Watchdog detects the hung worker, kills/reaps it, and restores readiness.
    assert!(wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|pid| pid != first_pid)
            && supervisor.loaded_model() == Some(ModelSpec::ParakeetUnifiedEnglish)
    }));
    let ticks_after = probe.ticks();
    assert!(
        ticks_after >= ticks_before + 10,
        "UI loop stalled during streaming hang: before={ticks_before}, after={ticks_after}"
    );
    assert_eq!(supervisor.last_failure(), Some(WorkerFailureKind::TimedOut));
    wait_dead(first_pid);

    // Retry replays the preserved 320 samples, accepts one more chunk, and
    // delivers the combined 480-sample transcript exactly once.
    let second = match workflow.worker_ready(&mut state, &mut backend) {
        RecoveryOutcome::AttemptStarted {
            attempt,
            retry: true,
            retries_used: 1,
            ..
        } => attempt,
        other => panic!("expected retry attempt, got {other:?}"),
    };
    assert_eq!(backend.sent_samples(second), 320);
    assert_eq!(
        workflow.append_audio(&mut state, session, &[3; 160], &mut backend),
        RecoveryOutcome::Accepted
    );
    workflow
        .apply_command(&mut state, AppCommand::StopRecording(session), &mut backend)
        .unwrap();
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::CaptureFinalized(session),
            &mut backend
        ),
        RecoveryOutcome::Accepted
    );
    let Event::Final { text, .. } = backend.wait_terminal(second, LIMIT).unwrap() else {
        panic!("expected final transcript from replacement worker");
    };
    assert_eq!(text, "mock transcript: 480 samples");

    let RecoveryOutcome::Deliver(pending) = workflow.accept_attempt_event(
        &mut state,
        AttemptEvent::Final {
            attempt: second,
            session,
            text,
        },
        &mut backend,
    ) else {
        panic!("expected single delivery");
    };
    assert_eq!(pending.text(), "mock transcript: 480 samples");
    assert!(workflow.confirm_delivery(&mut state, session));
    assert!(retention.samples(session).is_empty());

    drop(backend);
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    fixture.assert_all_pids_reaped();
    probe.finish_and_assert(15);
}

#[test]
fn fault_during_finalization_crash_preserves_audio_replays_and_delivers_once() {
    arm_test_timeout();
    let fixture = FaultFixture::new("finalize-crash");
    let probe = UiResponsivenessProbe::start();
    let mut supervisor = fault_supervisor(fixture.command("finalize:crash,ok"), 2);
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

    let retention = TestRetention::default();
    let mut workflow = RecoveryWorkflow::new(retention.clone(), RetryPolicy::new(2));
    let mut state = AppState::default();
    let mut backend = SupervisedBackend::new(&supervisor);

    let session = start_session(&mut workflow, &mut state, &mut backend);
    let first = start_attempt(&mut workflow, &mut state, &mut backend, session);
    assert_eq!(
        workflow.append_audio(&mut state, session, &[1; 320], &mut backend),
        RecoveryOutcome::Accepted
    );
    assert_eq!(
        workflow.append_audio(&mut state, session, &[2; 160], &mut backend),
        RecoveryOutcome::Accepted
    );

    // Stop and finalize capture; `end_audio` triggers the worker crash.
    let ticks_before = probe.ticks();
    workflow
        .apply_command(&mut state, AppCommand::StopRecording(session), &mut backend)
        .unwrap();
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::CaptureFinalized(session),
            &mut backend
        ),
        RecoveryOutcome::Accepted
    );
    assert_eq!(
        backend.wait_terminal(first, LIMIT).unwrap_err(),
        ClientError::Disconnected
    );
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Failed {
                attempt: first,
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
    assert_eq!(retention.samples(session).len(), 480);

    assert!(wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|pid| pid != first_pid)
            && supervisor.loaded_model() == Some(ModelSpec::ParakeetUnifiedEnglish)
    }));
    assert!(probe.ticks() > ticks_before);
    wait_dead(first_pid);

    // Because capture was already finalized, `worker_ready` replays all 480
    // samples AND sends `end_audio` automatically.
    let second = match workflow.worker_ready(&mut state, &mut backend) {
        RecoveryOutcome::AttemptStarted {
            attempt,
            retry: true,
            retries_used: 1,
            ..
        } => attempt,
        other => panic!("expected retry attempt, got {other:?}"),
    };
    assert_eq!(backend.sent_samples(second), 480);
    let Event::Final { text, .. } = backend.wait_terminal(second, LIMIT).unwrap() else {
        panic!("expected final transcript after finalization replay");
    };
    assert_eq!(text, "mock transcript: 480 samples");

    let RecoveryOutcome::Deliver(pending) = workflow.accept_attempt_event(
        &mut state,
        AttemptEvent::Final {
            attempt: second,
            session,
            text,
        },
        &mut backend,
    ) else {
        panic!("expected exactly one delivery");
    };
    assert_eq!(pending.text(), "mock transcript: 480 samples");
    assert!(workflow.confirm_delivery(&mut state, session));
    assert!(retention.samples(session).is_empty());
    assert!(retention.was_cleared(session));

    drop(backend);
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    fixture.assert_all_pids_reaped();
    probe.finish_and_assert(5);
}

#[test]
fn fault_during_finalization_hang_recovers_once_and_cancel_discards_late_result() {
    arm_test_timeout();
    let fixture = FaultFixture::new("finalize-hang");
    let probe = UiResponsivenessProbe::start();
    // Spawn 1 hangs on finalize -> recovers on spawn 2 (which also hangs on
    // finalize so we can test cancellation during recovery) -> spawn 3 is clean.
    let mut supervisor = fault_supervisor(fixture.command("finalize:hang,ok,finalize:hang,ok"), 2);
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

    let retention = TestRetention::default();
    let mut workflow = RecoveryWorkflow::new(retention.clone(), RetryPolicy::new(2));
    let mut state = AppState::default();
    let mut backend = SupervisedBackend::new(&supervisor);

    // Part A: finalization hang -> timeout -> restart -> replay -> deliver once.
    let session = start_session(&mut workflow, &mut state, &mut backend);
    let first = start_attempt(&mut workflow, &mut state, &mut backend, session);
    assert_eq!(
        workflow.append_audio(&mut state, session, &[5; 320], &mut backend),
        RecoveryOutcome::Accepted
    );
    workflow
        .apply_command(&mut state, AppCommand::StopRecording(session), &mut backend)
        .unwrap();
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::CaptureFinalized(session),
            &mut backend
        ),
        RecoveryOutcome::Accepted
    );

    let ticks_before = probe.ticks();
    assert_eq!(
        backend
            .wait_terminal(first, Duration::from_millis(180))
            .unwrap_err(),
        ClientError::Timeout
    );
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Failed {
                attempt: first,
                session,
                failure: AttemptFailure::Timeout,
            },
            &mut backend,
        ),
        RecoveryOutcome::RetryPending {
            session,
            failure: AttemptFailure::Timeout,
            retries_remaining: 2,
        }
    );

    assert!(wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|pid| pid != first_pid)
            && supervisor.loaded_model() == Some(ModelSpec::ParakeetUnifiedEnglish)
    }));
    let ticks_after = probe.ticks();
    assert!(
        ticks_after >= ticks_before + 10,
        "UI loop stalled during finalization hang: before={ticks_before}, after={ticks_after}"
    );
    assert_eq!(supervisor.last_failure(), Some(WorkerFailureKind::TimedOut));
    wait_dead(first_pid);

    let second = match workflow.worker_ready(&mut state, &mut backend) {
        RecoveryOutcome::AttemptStarted {
            attempt,
            retry: true,
            retries_used: 1,
            ..
        } => attempt,
        other => panic!("expected retry attempt, got {other:?}"),
    };
    let Event::Final { text, .. } = backend.wait_terminal(second, LIMIT).unwrap() else {
        panic!("expected final transcript from replacement worker");
    };
    assert_eq!(text, "mock transcript: 320 samples");
    let RecoveryOutcome::Deliver(pending) = workflow.accept_attempt_event(
        &mut state,
        AttemptEvent::Final {
            attempt: second,
            session,
            text,
        },
        &mut backend,
    ) else {
        panic!("expected single delivery");
    };
    assert_eq!(pending.text(), "mock transcript: 320 samples");
    assert!(workflow.confirm_delivery(&mut state, session));
    assert!(retention.samples(session).is_empty());

    // Part B: cancellation during recovery after a finalization hang must clear
    // retained audio and discard any late result.
    drop(backend);
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());

    // Spawn 3 hangs on finalize; spawn 4 is clean.
    supervisor.start().unwrap();
    let third_pid = supervisor.child_id().unwrap();
    let ready = supervisor
        .client()
        .unwrap()
        .load_model(ModelSpec::ParakeetUnifiedEnglish, None)
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap();
    assert!(matches!(ready, Event::ModelReady { .. }));

    let mut backend = SupervisedBackend::new(&supervisor);
    let cancelled_session = start_session(&mut workflow, &mut state, &mut backend);
    let hung_attempt = start_attempt(&mut workflow, &mut state, &mut backend, cancelled_session);
    assert_eq!(
        workflow.append_audio(&mut state, cancelled_session, &[9; 160], &mut backend),
        RecoveryOutcome::Accepted
    );
    workflow
        .apply_command(
            &mut state,
            AppCommand::StopRecording(cancelled_session),
            &mut backend,
        )
        .unwrap();
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::CaptureFinalized(cancelled_session),
            &mut backend,
        ),
        RecoveryOutcome::Accepted
    );
    assert_eq!(
        backend
            .wait_terminal(hung_attempt, Duration::from_millis(180))
            .unwrap_err(),
        ClientError::Timeout
    );
    assert!(matches!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Failed {
                attempt: hung_attempt,
                session: cancelled_session,
                failure: AttemptFailure::Timeout,
            },
            &mut backend,
        ),
        RecoveryOutcome::RetryPending { .. }
    ));

    // Cancel while the worker is recovering from the finalization hang.
    assert_eq!(
        workflow
            .apply_command(
                &mut state,
                AppCommand::CancelRecording(cancelled_session),
                &mut backend,
            )
            .unwrap(),
        CommandOutcome::Cancelled(cancelled_session)
    );
    assert!(retention.samples(cancelled_session).is_empty());
    assert!(retention.was_cleared(cancelled_session));

    assert!(wait_for(|| {
        supervisor.is_ready()
            && supervisor.child_id().is_some_and(|pid| pid != third_pid)
            && supervisor.loaded_model() == Some(ModelSpec::ParakeetUnifiedEnglish)
    }));
    wait_dead(third_pid);

    // Ready replacement worker and late finals cannot revive the cancelled session.
    assert_eq!(
        workflow.worker_ready(&mut state, &mut backend),
        RecoveryOutcome::Idle
    );
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Final {
                attempt: hung_attempt,
                session: cancelled_session,
                text: "late final after cancel".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Rejected
    );
    assert!(workflow.pending_delivery().is_none());
    assert_eq!(state.recording(), RecordingState::Idle);

    drop(backend);
    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    fixture.assert_all_pids_reaped();
    probe.finish_and_assert(20);
}

#[test]
fn repeated_crashes_hit_restart_bound_leave_no_orphans_and_allow_manual_recovery() {
    arm_test_timeout();
    let fixture = FaultFixture::new("repeated-crashes");
    let probe = UiResponsivenessProbe::start();
    // Spawn 1 crashes on load; automatic restarts #1 and #2 also crash during
    // model restore (`load:crash`), exhausting max_restarts=2. Spawn 4 (manual
    // recovery) succeeds cleanly.
    let mut supervisor =
        fault_supervisor(fixture.command("load:crash,load:crash,load:crash,ok"), 2);
    supervisor.start().unwrap();
    let first_pid = supervisor.child_id().unwrap();

    let ticks_before = probe.ticks();
    let err = supervisor
        .client()
        .unwrap()
        .load_model(ModelSpec::ParakeetUnifiedEnglish, None)
        .unwrap()
        .wait_timeout(LIMIT)
        .unwrap_err();
    assert_eq!(err, ClientError::Disconnected);

    // Restarts must stop cleanly at retry_limit=2 instead of looping forever.
    assert!(wait_for(
        || supervisor.status().state == SupervisorState::Failed
    ));
    assert!(probe.ticks() > ticks_before);

    let failed = supervisor.status();
    assert_eq!(failed.state, SupervisorState::Failed);
    assert_eq!(failed.restarts, 2);
    assert_eq!(failed.retry_limit, 2);
    assert_eq!(failed.last_failure, Some(WorkerFailureKind::Disconnected));
    assert!(supervisor.child_id().is_none());
    assert!(supervisor.client().is_none());
    assert!(!supervisor.is_ready());

    // Every crashed proxy + inner worker PID must already be reaped.
    wait_dead(first_pid);
    fixture.assert_all_pids_reaped();

    // Verify the core workflow surfaces a visible recoverable error when
    // attempting dictation against the failed supervisor.
    let retention = TestRetention::default();
    let mut workflow = RecoveryWorkflow::new(retention, RetryPolicy::new(0));
    let mut state = AppState::default();
    let mut backend = SupervisedBackend::new(&supervisor);
    let failed_session = start_session(&mut workflow, &mut state, &mut backend);
    assert_eq!(
        workflow.start_attempt(&mut state, failed_session, &mut backend),
        RecoveryOutcome::Failed {
            session: failed_session,
            error: AppError::WorkerUnavailable,
        }
    );
    assert_eq!(state.error(), Some(AppError::WorkerUnavailable));
    assert_eq!(state.recording(), RecordingState::Idle);
    drop(backend);

    // Explicit manual recovery resets the retry budget and restores model
    // readiness on spawn 4.
    supervisor.recover().unwrap();
    assert!(supervisor.is_ready());
    assert_eq!(supervisor.restart_count(), 0);
    assert_eq!(
        supervisor.loaded_model(),
        Some(ModelSpec::ParakeetUnifiedEnglish)
    );
    assert_eq!(supervisor.status().state, SupervisorState::Ready);

    let replacement = supervisor.client().unwrap();
    let final_event = replacement
        .transcribe_recording(
            ModelSpec::ParakeetUnifiedEnglish,
            201,
            RecognitionOptions::default(),
            &[0; 320],
        )
        .unwrap();
    assert!(matches!(
        final_event,
        Event::Final { ref text, .. } if text == "mock transcript: 320 samples"
    ));

    let done = supervisor.request_stop().unwrap();
    assert!(done.recv_timeout(LIMIT).is_ok());
    fixture.assert_all_pids_reaped();
    probe.finish_and_assert(10);
}
