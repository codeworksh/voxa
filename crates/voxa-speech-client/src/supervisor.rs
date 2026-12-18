//! Supervision of one standalone speech worker process.
//!
//! [`WorkerSupervisor`] implements [`voxa_core::lifecycle::Service`] so the
//! desktop lifecycle can start the child with other services and coordinate
//! termination on shutdown. It spawns one child at a time, completes the
//! protocol handshake within a bounded timeout, confirms the command loop with
//! a ping and reaps the child after the parent closes its input pipe.
//!
//! While a worker is healthy a lightweight watchdog checks for pipe
//! disconnection and unresponsive pings. When the child exits or stops
//! answering, the supervisor reaps it, retries a bounded number of times with
//! exponential backoff and reloads the model that was previously ready before
//! reporting readiness again. Exhausting the retry limit leaves a visible
//! [`SupervisorStatus`] with the last [`WorkerFailureKind`] and no child; a
//! later manual `start` resets the budget and recovery restores model
//! readiness. Failed launch and failed handshake paths always kill and reap
//! the child before returning, and the destructor initiates the same
//! nonblocking cleanup as shutdown.

use crate::{ClientError, PipeReader, PipeWriter, RequestDeadlines, RequestIdSource, SpeechClient};
use std::{
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};
use voxa_core::{AppError, lifecycle::Service};
use voxa_speech_protocol::{Event, ModelSpec};

const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_millis(200);
const DEFAULT_HEALTH_INTERVAL: Duration = Duration::from_millis(200);
const DEFAULT_HEALTH_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_RESTART_BACKOFF: Duration = Duration::from_millis(100);
const DEFAULT_MAX_RESTART_BACKOFF: Duration = Duration::from_secs(2);
const DEFAULT_MAX_RESTARTS: u32 = 3;
const DEFAULT_STABLE_RESET: Duration = Duration::from_secs(60);
const REAPER_POLL: Duration = Duration::from_millis(5);
const MONITOR_POLL: Duration = Duration::from_millis(10);

/// Lifecycle status of the supervised worker process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorState {
    /// The supervisor has not been started or was explicitly stopped.
    Stopped,
    /// A child is running, handshaken and ready for requests.
    Ready,
    /// The previous child failed and automatic recovery is in progress.
    Recovering,
    /// Automatic recovery exhausted its retry limit or startup failed. The
    /// caller must explicitly start the supervisor to recover manually.
    Failed,
}

/// Why the supervised worker stopped being ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerFailureKind {
    /// The process could not be spawned or its pipes were unavailable.
    Launch,
    /// The protocol handshake failed, was malformed or exceeded its timeout.
    Handshake,
    /// The readiness ping failed or returned an unexpected response.
    Readiness,
    /// The worker process exited unexpectedly.
    Exited,
    /// The protocol connection closed while the process was still running.
    Disconnected,
    /// A readiness probe or a pipe write exceeded its deadline.
    TimedOut,
    /// The worker reported that it was shutting down.
    WorkerShutdown,
}

/// A snapshot of the supervisor's lifecycle status and retry accounting.
///
/// This is safe to display: it contains no audio, transcript text, paths or
/// native error strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorStatus {
    pub state: SupervisorState,
    /// Automatic restarts attempted since the retry budget was reset.
    pub restarts: u32,
    /// Maximum automatic restarts allowed before entering `Failed`.
    pub retry_limit: u32,
    /// The most recent failure, retained even after recovery succeeds.
    pub last_failure: Option<WorkerFailureKind>,
}

struct Config {
    ids: RequestIdSource,
    client_version: String,
    deadlines: RequestDeadlines,
    ready_timeout: Duration,
    shutdown_grace: Duration,
    base_backoff: Duration,
    max_backoff: Duration,
    max_restarts: u32,
    health_interval: Duration,
    health_timeout: Duration,
    stable_reset: Duration,
}

/// Values copied out of [`Config`] so lifecycle work never holds the config
/// lock across spawns, waits or retries and can always report status.
#[derive(Clone)]
struct Launch {
    ids: RequestIdSource,
    client_version: String,
    deadlines: RequestDeadlines,
    ready_timeout: Duration,
}

impl Config {
    fn launch(&self) -> Launch {
        Launch {
            ids: self.ids.clone(),
            client_version: self.client_version.clone(),
            deadlines: self.deadlines,
            ready_timeout: self.ready_timeout,
        }
    }
}

struct State {
    status: SupervisorState,
    failure: Option<WorkerFailureKind>,
    restarts: u32,
    child: Option<Child>,
    client: Option<SpeechClient>,
    last_ready: Option<Instant>,
    /// Model the caller last loaded on this worker, kept across failures so a
    /// replacement can restore readiness before returning to the application.
    model_target: Option<(ModelSpec, Option<u16>)>,
    monitor_cancel: Option<Arc<AtomicBool>>,
}

struct Runtime {
    command: Mutex<Command>,
    config: Mutex<Config>,
    state: Mutex<State>,
    /// Serializes child lifecycle operations. Never taken by `request_stop`.
    lifecycle: Mutex<()>,
    generation: AtomicU64,
    stopping: AtomicBool,
    recovery_active: AtomicBool,
    stopping_signal: Mutex<Option<Arc<StopSignal>>>,
}

/// Coordinates one speech worker process and its protocol connection.
///
/// The supervisor never waits on the caller's thread inside `request_stop` or
/// `Drop`. Reaping runs on a dedicated thread and reports completion through
/// the receiver returned by `request_stop`. Automatic recovery runs on a
/// watchdog thread and never blocks the UI thread.
pub struct WorkerSupervisor {
    runtime: Arc<Runtime>,
}

impl WorkerSupervisor {
    /// Build a dormant supervisor for `command`.
    ///
    /// Standard input and output are piped for the protocol; stderr is
    /// inherited so redacted worker diagnostics reach the parent's stderr.
    pub fn new(mut command: Command) -> Self {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let ready_timeout = DEFAULT_READY_TIMEOUT;
        Self {
            runtime: Arc::new(Runtime {
                command: Mutex::new(command),
                config: Mutex::new(Config {
                    ids: RequestIdSource::new(),
                    client_version: env!("CARGO_PKG_VERSION").to_owned(),
                    deadlines: RequestDeadlines::default(),
                    ready_timeout,
                    shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
                    base_backoff: DEFAULT_RESTART_BACKOFF,
                    max_backoff: DEFAULT_MAX_RESTART_BACKOFF,
                    max_restarts: DEFAULT_MAX_RESTARTS,
                    health_interval: DEFAULT_HEALTH_INTERVAL,
                    health_timeout: DEFAULT_HEALTH_TIMEOUT,
                    stable_reset: DEFAULT_STABLE_RESET,
                }),
                state: Mutex::new(State {
                    status: SupervisorState::Stopped,
                    failure: None,
                    restarts: 0,
                    child: None,
                    client: None,
                    last_ready: None,
                    model_target: None,
                    monitor_cancel: None,
                }),
                lifecycle: Mutex::new(()),
                generation: AtomicU64::new(0),
                stopping: AtomicBool::new(false),
                recovery_active: AtomicBool::new(false),
                stopping_signal: Mutex::new(None),
            }),
        }
    }

    /// Share a request ID allocator across restarts. The allocator is kept by
    /// the supervisor and never reset when a child is replaced.
    pub fn with_request_ids(self, ids: RequestIdSource) -> Self {
        self.runtime.config.lock().unwrap().ids = ids;
        self
    }

    /// Maximum time to wait for the worker handshake and readiness ping.
    pub fn with_ready_timeout(self, timeout: Duration) -> Self {
        let mut config = self.runtime.config.lock().unwrap();
        config.ready_timeout = timeout;
        config.health_timeout = timeout.min(DEFAULT_HEALTH_TIMEOUT);
        drop(config);
        self
    }

    /// Grace period for a worker to exit after its input pipe closes before
    /// the supervisor kills it.
    pub fn with_shutdown_grace(self, grace: Duration) -> Self {
        self.runtime.config.lock().unwrap().shutdown_grace = grace;
        self
    }

    /// Version string sent in `client_hello` for diagnostics only.
    pub fn with_client_version(self, version: impl Into<String>) -> Self {
        self.runtime.config.lock().unwrap().client_version = version.into();
        self
    }

    /// Configure the default deadlines applied to every client this
    /// supervisor starts.
    pub fn with_request_deadlines(self, deadlines: RequestDeadlines) -> Self {
        self.runtime.config.lock().unwrap().deadlines = deadlines;
        self
    }

    /// Set the maximum number of automatic restarts before the supervisor
    /// reports failure and waits for manual recovery.
    pub fn with_max_restarts(self, max_restarts: u32) -> Self {
        self.runtime.config.lock().unwrap().max_restarts = max_restarts;
        self
    }

    /// Configure exponential restart backoff. The first retry waits `base`;
    /// each later retry doubles up to `max`.
    pub fn with_restart_backoff(self, base: Duration, max: Duration) -> Self {
        let mut config = self.runtime.config.lock().unwrap();
        config.base_backoff = base;
        config.max_backoff = max.max(base);
        drop(config);
        self
    }

    /// How often the health watchdog pings a ready worker.
    pub fn with_health_interval(self, interval: Duration) -> Self {
        self.runtime.config.lock().unwrap().health_interval = interval;
        self
    }

    /// How long a health probe waits before treating the worker as timed out.
    pub fn with_health_timeout(self, timeout: Duration) -> Self {
        self.runtime.config.lock().unwrap().health_timeout = timeout;
        self
    }

    /// How long a worker must stay healthy before a subsequent crash starts a
    /// fresh retry budget. Manual recovery resets the budget immediately.
    pub fn with_stable_reset(self, stable: Duration) -> Self {
        self.runtime.config.lock().unwrap().stable_reset = stable;
        self
    }

    /// The running child's process ID, if a child is currently owned.
    pub fn child_id(&self) -> Option<u32> {
        self.runtime
            .state
            .lock()
            .unwrap()
            .child
            .as_ref()
            .map(Child::id)
    }

    /// True while a child is running and its protocol connection is open.
    pub fn is_ready(&self) -> bool {
        let state = self.runtime.state.lock().unwrap();
        state.status == SupervisorState::Ready
            && state.child.is_some()
            && state
                .client
                .as_ref()
                .is_some_and(|client| !client.is_disconnected())
    }

    /// Clone the active protocol client for model and audio requests.
    pub fn client(&self) -> Option<SpeechClient> {
        self.runtime.state.lock().unwrap().client.clone()
    }

    /// The request ID allocator used by this supervisor and its clients.
    pub fn request_ids(&self) -> RequestIdSource {
        self.runtime.config.lock().unwrap().ids.clone()
    }

    fn is_healthy(&self) -> bool {
        let mut state = self.runtime.state.lock().unwrap();
        if state.status != SupervisorState::Ready {
            return false;
        }
        let running = match state.child.as_mut().map(Child::try_wait) {
            Some(Ok(None)) => true,
            Some(Ok(Some(_))) => false,
            Some(Err(_)) | None => {
                if let Some(child) = state.child.take() {
                    kill_and_reap(child);
                }
                false
            }
        };
        running
            && state
                .client
                .as_ref()
                .is_some_and(|client| !client.is_disconnected())
    }

    /// True while the supervisor is still reaping a child it stopped.
    pub fn is_stopping(&self) -> bool {
        self.runtime
            .stopping_signal
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|signal| !signal.is_done())
    }

    /// Current lifecycle status and retry accounting.
    pub fn status(&self) -> SupervisorStatus {
        let retry_limit = self.runtime.config.lock().unwrap().max_restarts;
        let state = self.runtime.state.lock().unwrap();
        SupervisorStatus {
            state: state.status,
            restarts: state.restarts,
            retry_limit,
            last_failure: state.failure,
        }
    }

    /// Number of automatic restarts attempted since the budget last reset.
    pub fn restart_count(&self) -> u32 {
        self.runtime.state.lock().unwrap().restarts
    }

    /// Maximum automatic restarts allowed before entering `Failed`.
    pub fn retry_limit(&self) -> u32 {
        self.runtime.config.lock().unwrap().max_restarts
    }

    /// The last failure observed by this supervisor, retained after recovery.
    pub fn last_failure(&self) -> Option<WorkerFailureKind> {
        self.runtime.state.lock().unwrap().failure
    }

    /// The model the active worker has ready, if any.
    pub fn loaded_model(&self) -> Option<ModelSpec> {
        let state = self.runtime.state.lock().unwrap();
        state.client.as_ref().and_then(SpeechClient::loaded_model)
    }

    /// True while automatic recovery is in progress.
    pub fn is_recovering(&self) -> bool {
        self.runtime.state.lock().unwrap().status == SupervisorState::Recovering
    }

    /// Explicit manual recovery. Resets the retry budget and starts a fresh
    /// worker, restoring any model that was ready before the failure.
    pub fn recover(&mut self) -> Result<(), AppError> {
        self.start()
    }

    /// Wait for a previous reaper to finish before spawning a replacement.
    fn wait_for_previous_stop(&self, timeout: Duration) -> Result<(), AppError> {
        let Some(signal) = self.runtime.stopping_signal.lock().unwrap().take() else {
            return Ok(());
        };
        if signal.wait(timeout) {
            Ok(())
        } else {
            *self.runtime.stopping_signal.lock().unwrap() = Some(signal);
            Err(AppError::WorkerUnavailable)
        }
    }

    /// Spawn a fresh child and install it as the ready worker. The caller
    /// must hold the lifecycle lock and have updated the generation.
    fn launch_manual(&self, generation: u64, reset_budget: bool) -> Result<(), AppError> {
        let (launch, deadline) = {
            let config = self.runtime.config.lock().unwrap();
            (config.launch(), config.deadlines.model_load)
        };
        let target = {
            let mut state = self.runtime.state.lock().unwrap();
            if reset_budget {
                state.restarts = 0;
            }
            state.model_target.clone()
        };
        let cancelled = || {
            self.runtime.stopping.load(Ordering::Acquire)
                || self.runtime.generation.load(Ordering::Acquire) != generation
        };
        let (child, client) = match spawn_ready(&self.runtime.command, &launch, &cancelled) {
            Ok(pair) => pair,
            Err(failure) => {
                if cancelled() {
                    return Err(AppError::WorkerUnavailable);
                }
                let mut state = self.runtime.state.lock().unwrap();
                if cancelled() {
                    return Err(AppError::WorkerUnavailable);
                }
                state.status = SupervisorState::Failed;
                state.failure = Some(failure);
                state.child = None;
                state.client = None;
                return Err(AppError::WorkerUnavailable);
            }
        };

        if cancelled() {
            client.close();
            kill_and_reap(child);
            return Err(AppError::WorkerUnavailable);
        }

        if let Some((model, minutes)) = target
            && let Err(failure) = restore_model(&client, model, minutes, deadline, &cancelled)
        {
            client.close();
            kill_and_reap(child);
            if cancelled() {
                return Err(AppError::WorkerUnavailable);
            }
            let mut state = self.runtime.state.lock().unwrap();
            if cancelled() {
                return Err(AppError::WorkerUnavailable);
            }
            state.status = SupervisorState::Failed;
            state.failure = Some(failure);
            return Err(AppError::WorkerUnavailable);
        }

        let mut state = self.runtime.state.lock().unwrap();
        if cancelled() {
            drop(state);
            client.close();
            kill_and_reap(child);
            return Err(AppError::WorkerUnavailable);
        }
        state.child = Some(child);
        state.client = Some(client);
        state.status = SupervisorState::Ready;
        state.last_ready = Some(Instant::now());
        state.model_target = state.client.as_ref().and_then(SpeechClient::restore_target);
        drop(state);
        let cancel = spawn_watchdog(self.runtime.clone(), generation);
        if let Some(cancel) = cancel {
            let mut state = self.runtime.state.lock().unwrap();
            if self.runtime.generation.load(Ordering::Acquire) == generation
                && !self.runtime.stopping.load(Ordering::Acquire)
            {
                state.monitor_cancel = Some(cancel);
            } else {
                cancel.store(true, Ordering::Release);
            }
        }
        Ok(())
    }
}

impl Service for WorkerSupervisor {
    fn start(&mut self) -> Result<(), AppError> {
        // Starting an already healthy supervisor is idempotent. Check first so
        // it does not disturb the running watchdog.
        if self.is_healthy() {
            return Ok(());
        }
        // Cancel any in-flight recovery before waiting for the lifecycle lock so
        // an explicit manual start never blocks for the rest of the retry loop.
        self.runtime.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(cancel) = self.runtime.state.lock().unwrap().monitor_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        let _guard = self.runtime.lifecycle.lock().unwrap();
        let ready_timeout = self.runtime.config.lock().unwrap().ready_timeout;

        // A supervisor owns at most one child. Starting again while it is
        // healthy is idempotent; a dead or disconnected child is cleaned up
        // and replaced.
        {
            let mut state = self.runtime.state.lock().unwrap();
            if state.status == SupervisorState::Ready {
                let running = match state.child.as_mut().map(Child::try_wait) {
                    Some(Ok(None)) => true,
                    Some(Ok(Some(_))) => false,
                    Some(Err(_)) | None => {
                        if let Some(child) = state.child.take() {
                            kill_and_reap(child);
                        }
                        false
                    }
                };
                if running
                    && state
                        .client
                        .as_ref()
                        .is_some_and(|client| !client.is_disconnected())
                {
                    return Ok(());
                }
            }
        }

        // Cancel any monitor or in-flight recovery for the previous instance.
        self.runtime.stopping.store(false, Ordering::Release);
        let generation = self.runtime.generation.load(Ordering::Acquire);
        {
            // Remember the active worker's model before closing it so a
            // manual restart after a crash can restore readiness.
            let mut state = self.runtime.state.lock().unwrap();
            if let Some(client) = &state.client {
                state.model_target = client.restore_target();
            }
        }
        if let Some(client) = self.runtime.state.lock().unwrap().client.take() {
            client.close();
        }
        if let Some(cancel) = self.runtime.state.lock().unwrap().monitor_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        if let Some(child) = self.runtime.state.lock().unwrap().child.take() {
            kill_and_reap(child);
        }
        self.wait_for_previous_stop(ready_timeout)?;
        self.runtime.stopping_signal.lock().unwrap().take();
        self.runtime.stopping.store(false, Ordering::Release);
        {
            let mut state = self.runtime.state.lock().unwrap();
            state.status = SupervisorState::Stopped;
            state.restarts = 0;
        }
        self.launch_manual(generation, true)
    }

    fn request_stop(&mut self) -> Option<Receiver<()>> {
        self.runtime.stopping.store(true, Ordering::Release);
        self.runtime.generation.fetch_add(1, Ordering::AcqRel);
        if let Some(cancel) = self.runtime.state.lock().unwrap().monitor_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        // Closing the client drops the shared writer pipe even if callers
        // still hold client clones. The worker exits cleanly on EOF; the
        // reaper kills it if it does not.
        let (client, child) = {
            let mut state = self.runtime.state.lock().unwrap();
            let client = state.client.take();
            let child = state.child.take();
            state.status = SupervisorState::Stopped;
            state.model_target = None;
            (client, child)
        };
        if let Some(client) = client {
            client.close();
        }
        if let Some(child) = child {
            let (done, finished) = mpsc::channel();
            let sender = done.clone();
            let signal = Arc::new(StopSignal::default());
            *self.runtime.stopping_signal.lock().unwrap() = Some(signal.clone());
            let grace = self.runtime.config.lock().unwrap().shutdown_grace;
            let child_slot = Arc::new(Mutex::new(Some(child)));
            let reaper_child = child_slot.clone();
            let reaper_signal = signal.clone();
            let spawned = thread::Builder::new()
                .name("voxa-speech-reaper".into())
                .spawn(move || {
                    let mut child = reaper_child
                        .lock()
                        .unwrap()
                        .take()
                        .expect("reaper owns the child");
                    reap(&mut child, grace);
                    reaper_signal.mark_done();
                    let _ = sender.send(());
                });
            if spawned.is_err() {
                // Thread creation failed; reclaim the child inline rather than
                // dropping it without a kill and wait.
                if let Some(child) = child_slot.lock().unwrap().take() {
                    kill_and_reap(child);
                }
                signal.mark_done();
                let _ = done.send(());
            }
            return Some(finished);
        }
        // No child is owned. If automatic recovery is winding down after a
        // cancellation, report when it has released the lifecycle lock so
        // shutdown budgets still account for that work.
        if self.runtime.recovery_active.load(Ordering::Acquire) {
            let runtime = self.runtime.clone();
            let (done, finished) = mpsc::channel();
            let spawned = thread::Builder::new()
                .name("voxa-speech-recovery-wait".into())
                .spawn(move || {
                    let _guard = runtime.lifecycle.lock();
                    let _ = done.send(());
                });
            if spawned.is_ok() {
                return Some(finished);
            }
        }
        None
    }
}

impl Drop for WorkerSupervisor {
    fn drop(&mut self) {
        // Nonblocking: the reaper thread owns child cleanup after this returns.
        let _ = self.request_stop();
    }
}

/// Spawn the child and complete the handshake plus readiness ping.
///
/// `cancelled` is checked after spawn and before reporting readiness so a
/// stop or manual restart can retire a launch that raced with it.
fn spawn_ready(
    command: &Mutex<Command>,
    launch: &Launch,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Child, SpeechClient), WorkerFailureKind> {
    let mut child = {
        let mut command = command.lock().unwrap();
        if cancelled() {
            return Err(WorkerFailureKind::Launch);
        }
        command.spawn().map_err(|_| WorkerFailureKind::Launch)?
    };
    let Some(stdin) = child.stdin.take() else {
        kill_and_reap(child);
        return Err(WorkerFailureKind::Launch);
    };
    let Some(stdout) = child.stdout.take() else {
        kill_and_reap(child);
        return Err(WorkerFailureKind::Launch);
    };

    let ids = launch.ids.clone();
    let version = launch.client_version.clone();
    let deadlines = launch.deadlines;
    let ready_timeout = launch.ready_timeout;
    let (sender, receiver) = mpsc::sync_channel(1);
    let handshake = thread::Builder::new()
        .name("voxa-speech-handshake".into())
        .spawn(move || {
            let result = SpeechClient::connect_with_ids_and_deadlines(
                PipeWriter::new(stdin),
                PipeReader::new(stdout),
                &version,
                ids,
                deadlines,
            );
            let _ = sender.send(result);
        });
    let handle = match handshake {
        Ok(handle) => handle,
        Err(_) => {
            kill_and_reap(child);
            return Err(WorkerFailureKind::Launch);
        }
    };

    let deadline = Instant::now() + ready_timeout;
    let client = loop {
        if cancelled() {
            // Kill first so the handshake thread blocked on stdout observes
            // EOF and can be joined without leaking the child or thread.
            kill_and_reap(child);
            let _ = handle.join();
            return Err(WorkerFailureKind::Launch);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || remaining == Duration::ZERO {
            kill_and_reap(child);
            let _ = handle.join();
            return Err(WorkerFailureKind::Handshake);
        }
        match receiver.recv_timeout(remaining.min(MONITOR_POLL)) {
            Ok(Ok(client)) => break client,
            Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => {
                kill_and_reap(child);
                let _ = handle.join();
                return Err(WorkerFailureKind::Handshake);
            }
            Err(RecvTimeoutError::Timeout) => {
                if Instant::now() >= deadline {
                    kill_and_reap(child);
                    let _ = handle.join();
                    return Err(WorkerFailureKind::Handshake);
                }
            }
        }
    };
    let _ = handle.join();

    if cancelled() {
        client.close();
        kill_and_reap(child);
        return Err(WorkerFailureKind::Launch);
    }

    // The handshake only proves the peer spoke protocol version 1. A ping
    // confirms the command loop is live before the supervisor reports
    // readiness to the application.
    let ready = match client.ping() {
        Ok(request) => match request.wait_timeout_or_stop(ready_timeout, cancelled) {
            Ok(Event::Pong { .. }) => true,
            Ok(_) => false,
            Err(ClientError::Cancelled { .. }) => {
                client.close();
                kill_and_reap(child);
                return Err(WorkerFailureKind::Launch);
            }
            Err(ClientError::Timeout) => {
                client.close();
                kill_and_reap(child);
                return Err(WorkerFailureKind::TimedOut);
            }
            Err(error) => {
                client.close();
                kill_and_reap(child);
                return Err(classify_client_error(error));
            }
        },
        Err(error) => {
            client.close();
            kill_and_reap(child);
            return Err(classify_client_error(error));
        }
    };
    if !ready {
        client.close();
        kill_and_reap(child);
        return Err(WorkerFailureKind::Readiness);
    }

    match child.try_wait() {
        Ok(None) => Ok((child, client)),
        _ => {
            client.close();
            kill_and_reap(child);
            Err(WorkerFailureKind::Exited)
        }
    }
}

fn restore_model(
    client: &SpeechClient,
    model: ModelSpec,
    unload_after_minutes: Option<u16>,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), WorkerFailureKind> {
    let expected = model.clone();
    let request = client
        .load_model(model, unload_after_minutes)
        .map_err(classify_client_error)?;
    match request.wait_timeout_or_stop(timeout, cancelled) {
        Ok(Event::ModelReady { model, .. }) if model == expected => Ok(()),
        Ok(_) | Err(ClientError::Timeout) => Err(WorkerFailureKind::Readiness),
        Err(ClientError::Cancelled { .. }) => Err(WorkerFailureKind::Launch),
        Err(error) => Err(classify_client_error(error)),
    }
}

fn classify_client_error(error: ClientError) -> WorkerFailureKind {
    match error {
        ClientError::Disconnected => WorkerFailureKind::Disconnected,
        ClientError::WorkerShutdown { .. } => WorkerFailureKind::WorkerShutdown,
        ClientError::Timeout => WorkerFailureKind::TimedOut,
        _ => WorkerFailureKind::Disconnected,
    }
}

/// Start the health watchdog for an installed child. Returns the cancellation
/// flag stored on the supervisor so stop, start and recovery can retire it.
fn spawn_watchdog(runtime: Arc<Runtime>, generation: u64) -> Option<Arc<AtomicBool>> {
    let cancel = Arc::new(AtomicBool::new(false));
    let thread_cancel = cancel.clone();
    let client = { runtime.state.lock().unwrap().client.clone()? };
    let (interval, timeout) = {
        let config = runtime.config.lock().unwrap();
        (config.health_interval, config.health_timeout)
    };
    let spawned = thread::Builder::new()
        .name("voxa-speech-watchdog".into())
        .spawn(move || {
            watchdog_loop(
                runtime,
                generation,
                thread_cancel,
                client,
                interval,
                timeout,
            )
        });
    if spawned.is_ok() { Some(cancel) } else { None }
}

fn watchdog_loop(
    runtime: Arc<Runtime>,
    generation: u64,
    cancel: Arc<AtomicBool>,
    client: SpeechClient,
    interval: Duration,
    timeout: Duration,
) {
    let mut next_ping = Instant::now() + interval;
    let failure = loop {
        if cancel.load(Ordering::Acquire)
            || runtime.stopping.load(Ordering::Acquire)
            || runtime.generation.load(Ordering::Acquire) != generation
        {
            return;
        }
        if let Some(error) = client.closed_error() {
            break classify_client_error(error);
        }
        let now = Instant::now();
        // A blocked write never reaches the response wait. Pending work
        // suppresses pings, so monitor the pipe independently of inference.
        let writing_since = *client.inner.writing_since.lock().unwrap();
        if writing_since
            .is_some_and(|start| now.saturating_duration_since(start) >= client.deadlines().request)
        {
            break WorkerFailureKind::TimedOut;
        }
        if now >= next_ping {
            // Measure concurrency before registering our own probe so an
            // active model load or transcription is not mistaken for a hung
            // worker just because its request has not completed yet.
            if writing_since.is_some() || client.pending_requests() > 0 {
                // Active work may block the command loop in a backend call.
                // Skip the probe so the watchdog does not queue extra pings
                // behind it; the request deadlines and pipe EOF still apply.
                next_ping = Instant::now() + interval;
                continue;
            }
            match client.ping() {
                Ok(probe) => match probe.wait_timeout(timeout) {
                    Ok(Event::Pong { .. }) => {}
                    Ok(_) => break WorkerFailureKind::Readiness,
                    Err(ClientError::Timeout) => {
                        // A request may have started while the probe waited.
                        // If work is still active, retry next interval instead
                        // of failing the worker for being busy.
                        if client.pending_requests() > 0 {
                            next_ping = Instant::now() + interval;
                            continue;
                        }
                        break WorkerFailureKind::TimedOut;
                    }
                    Err(error) => break classify_client_error(error),
                },
                Err(ClientError::Disconnected) => break WorkerFailureKind::Disconnected,
                Err(error) => break classify_client_error(error),
            }
            next_ping = Instant::now() + interval;
        }
        let wait = next_ping
            .saturating_duration_since(Instant::now())
            .min(MONITOR_POLL);
        if !wait.is_zero() {
            thread::sleep(wait);
        }
    };
    if cancel.load(Ordering::Acquire)
        || runtime.stopping.load(Ordering::Acquire)
        || runtime.generation.load(Ordering::Acquire) != generation
    {
        return;
    }
    runtime.recover(generation, failure);
}

impl Runtime {
    /// Reap a failed worker and attempt a bounded number of restarts with
    /// exponential backoff, restoring the previously ready model before
    /// reporting readiness again.
    fn recover(self: &Arc<Self>, failed_generation: u64, initial_failure: WorkerFailureKind) {
        self.recovery_active.store(true, Ordering::Release);
        let _active = RecoveryActive(&self.recovery_active);
        let _guard = match self.lifecycle.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        if self.stopping.load(Ordering::Acquire)
            || self.generation.load(Ordering::Acquire) != failed_generation
        {
            return;
        }
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        if self.abandoned(generation) {
            return;
        }

        let (max_restarts, base, max, stable_reset, launch, model_timeout) = {
            let config = self.config.lock().unwrap();
            (
                config.max_restarts,
                config.base_backoff,
                config.max_backoff,
                config.stable_reset,
                config.launch(),
                config.deadlines.model_load,
            )
        };

        // Capture the model target from the failed client before closing it,
        // and reap the failed child. The live client is authoritative: an
        // explicit unload clears the restore target instead of reviving it.
        let (old_client, old_child, model_target) = {
            let mut state = self.state.lock().unwrap();
            let target = if let Some(client) = &state.client {
                client.restore_target()
            } else {
                state.model_target.clone()
            };
            // A worker that ran long enough to be considered stable earns a
            // fresh retry budget. This also covers repeated crash loops that
            // each survive a short while.
            if let Some(ready) = state.last_ready
                && ready.elapsed() >= stable_reset
            {
                state.restarts = 0;
            }
            if self.abandoned(generation) {
                return;
            }
            state.model_target = target.clone();
            state.status = SupervisorState::Recovering;
            state.failure = Some(initial_failure);
            state.last_ready = None;
            if let Some(cancel) = state.monitor_cancel.take() {
                cancel.store(true, Ordering::Release);
            }
            (state.client.take(), state.child.take(), target)
        };
        if let Some(client) = old_client {
            client.close();
        }
        if let Some(child) = old_child {
            kill_and_reap(child);
        }

        let mut last_failure = initial_failure;
        let cancelled = || self.abandoned(generation);
        loop {
            if self.abandoned(generation) {
                return;
            }
            let attempt = self.state.lock().unwrap().restarts;
            if attempt >= max_restarts {
                let mut state = self.state.lock().unwrap();
                if self.abandoned(generation) {
                    return;
                }
                state.status = SupervisorState::Failed;
                state.failure = Some(last_failure);
                state.child = None;
                state.client = None;
                return;
            }
            let delay = backoff_delay(attempt, base, max);
            if !self.sleep_unless_abandoned(generation, delay) {
                return;
            }
            {
                let mut state = self.state.lock().unwrap();
                state.restarts = state.restarts.saturating_add(1);
            }
            let (child, client) = match spawn_ready(&self.command, &launch, &cancelled) {
                Ok(pair) => pair,
                Err(failure) => {
                    if self.abandoned(generation) {
                        return;
                    }
                    last_failure = failure;
                    self.state.lock().unwrap().failure = Some(failure);
                    continue;
                }
            };
            if self.abandoned(generation) {
                client.close();
                kill_and_reap(child);
                return;
            }
            if let Some((model, minutes)) = model_target.clone()
                && let Err(failure) =
                    restore_model(&client, model, minutes, model_timeout, &cancelled)
            {
                client.close();
                kill_and_reap(child);
                if self.abandoned(generation) {
                    return;
                }
                last_failure = failure;
                let mut state = self.state.lock().unwrap();
                if self.abandoned(generation) {
                    return;
                }
                state.failure = Some(failure);
                continue;
            }
            let mut state = self.state.lock().unwrap();
            if self.abandoned(generation) {
                drop(state);
                client.close();
                kill_and_reap(child);
                return;
            }
            state.child = Some(child);
            state.client = Some(client);
            state.status = SupervisorState::Ready;
            state.last_ready = Some(Instant::now());
            state.failure = Some(last_failure);
            state.model_target = state.client.as_ref().and_then(SpeechClient::restore_target);
            drop(state);
            if let Some(cancel) = spawn_watchdog(self.clone(), generation) {
                let mut state = self.state.lock().unwrap();
                if self.generation.load(Ordering::Acquire) == generation
                    && !self.stopping.load(Ordering::Acquire)
                {
                    state.monitor_cancel = Some(cancel);
                } else {
                    cancel.store(true, Ordering::Release);
                }
            }
            return;
        }
    }

    fn abandoned(&self, generation: u64) -> bool {
        self.stopping.load(Ordering::Acquire)
            || self.generation.load(Ordering::Acquire) != generation
    }

    /// Sleep for `delay`, waking early if a new start or stop supersedes this
    /// recovery. Returns false when abandoned.
    fn sleep_unless_abandoned(&self, generation: u64, delay: Duration) -> bool {
        let deadline = Instant::now() + delay;
        loop {
            if self.abandoned(generation) {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            thread::sleep((deadline - now).min(MONITOR_POLL));
        }
    }
}

struct RecoveryActive<'a>(&'a AtomicBool);

impl Drop for RecoveryActive<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn backoff_delay(attempt: u32, base: Duration, max: Duration) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let shift = attempt.min(31);
    base.checked_mul(1u32 << shift).unwrap_or(max).min(max)
}

#[derive(Default)]
struct StopSignal {
    done: Mutex<bool>,
    ready: Condvar,
}

impl StopSignal {
    fn mark_done(&self) {
        let mut done = self.done.lock().unwrap();
        *done = true;
        self.ready.notify_all();
    }

    fn is_done(&self) -> bool {
        *self.done.lock().unwrap()
    }

    fn wait(&self, timeout: Duration) -> bool {
        let done = self.done.lock().unwrap();
        let (done, _) = self
            .ready
            .wait_timeout_while(done, timeout, |done| !*done)
            .unwrap();
        *done
    }
}

fn kill_and_reap(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn reap(child: &mut Child, grace: Duration) {
    let deadline = Instant::now() + grace;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            Ok(None) => thread::sleep(REAPER_POLL),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let base = Duration::from_millis(100);
        let max = Duration::from_millis(500);
        assert_eq!(backoff_delay(0, base, max), Duration::from_millis(100));
        assert_eq!(backoff_delay(1, base, max), Duration::from_millis(200));
        assert_eq!(backoff_delay(2, base, max), Duration::from_millis(400));
        assert_eq!(backoff_delay(3, base, max), Duration::from_millis(500));
        assert_eq!(backoff_delay(80, base, max), Duration::from_millis(500));
        assert_eq!(backoff_delay(0, Duration::ZERO, max), Duration::ZERO);
    }
}
