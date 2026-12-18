//! Client side of the speech worker protocol.
//!
//! [`SpeechClient`] owns one framed connection, negotiates protocol version 1
//! and multiplexes asynchronous responses by request ID. Each model, ping or
//! transcription call gets a fresh nonzero ID from a shared [`RequestIdSource`]
//! so a supervisor can keep the allocator across worker restarts.
//!
//! The connection uses one blocking reader thread and one writer guarded by a
//! mutex. A reader EOF, failed write or `worker_shutdown` event fails every
//! pending request with a typed [`ClientError`] instead of hanging. Blocking
//! waits enforce configurable [`RequestDeadlines`]; a timed-out or dropped
//! request abandons its ID and sends cooperative cancellation. Cancellation can
//! target one request ID or every tracked attempt in a recording session. Late
//! responses for abandoned requests are discarded, and unknown IDs are kept in
//! a small bounded queue for diagnostics instead of being misrouted.

#![forbid(unsafe_code)]

use std::{
    collections::{HashMap, VecDeque},
    fmt, io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};
use voxa_speech_protocol::{
    AudioFormat, ClientHello, Command, Event, Handshake, MAX_AUDIO_CHUNKS, MAX_CHUNK_SAMPLES,
    ModelSpec, ProtocolError, RecognitionOptions, RequestId, RequestIdAllocator, ShutdownReason,
    TerminalError, WorkerHello,
};
use voxa_speech_transport as transport;

mod supervisor;
pub use supervisor::{SupervisorState, SupervisorStatus, WorkerFailureKind, WorkerSupervisor};

/// Maximum number of unexpected events retained for callers to inspect.
pub const MAX_UNMATCHED_EVENTS: usize = 64;

/// Default deadline for control requests, acknowledgements and preview waits.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Default deadline for a model load request.
pub const DEFAULT_MODEL_LOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// Default deadline for waiting on a transcription response.
pub const DEFAULT_TRANSCRIPTION_TIMEOUT: Duration = Duration::from_secs(120);

/// Configurable deadlines applied to blocking worker waits. A timed-out request
/// is abandoned locally and cancelled on the worker so a late reply cannot be
/// mistaken for the result of another request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestDeadlines {
    /// Ping, unload, audio acceptance and preview waits.
    pub request: Duration,
    /// Waiting for a model load to complete.
    pub model_load: Duration,
    /// Waiting for a final or cancelled transcription response.
    pub transcription: Duration,
}

impl Default for RequestDeadlines {
    fn default() -> Self {
        Self {
            request: DEFAULT_REQUEST_TIMEOUT,
            model_load: DEFAULT_MODEL_LOAD_TIMEOUT,
            transcription: DEFAULT_TRANSCRIPTION_TIMEOUT,
        }
    }
}

impl RequestDeadlines {
    /// Use one deadline for every kind of request.
    pub const fn uniform(timeout: Duration) -> Self {
        Self {
            request: timeout,
            model_load: timeout,
            transcription: timeout,
        }
    }

    pub const fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request = timeout;
        self
    }

    pub const fn with_model_load_timeout(mut self, timeout: Duration) -> Self {
        self.model_load = timeout;
        self
    }

    pub const fn with_transcription_timeout(mut self, timeout: Duration) -> Self {
        self.transcription = timeout;
        self
    }
}

fn deadline_after(timeout: Duration) -> Instant {
    Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(365 * 24 * 60 * 60))
}

fn remaining_until(deadline: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
}

/// A safe, redacted transport failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    /// The pipe closed between frames.
    Disconnected,
    /// A frame was malformed, truncated or otherwise invalid.
    InvalidData,
    /// Another I/O failure occurred. Details are intentionally not retained.
    Io,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => f.write_str("speech transport disconnected"),
            Self::InvalidData => f.write_str("speech transport received invalid data"),
            Self::Io => f.write_str("speech transport I/O failed"),
        }
    }
}

/// Typed failures surfaced to client callers. No variant contains audio,
/// transcript text, paths or free-form peer text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// Handshake negotiation failed with a readable protocol diagnostic.
    Handshake(ProtocolError),
    /// A protocol value could not be encoded or a peer broke message order.
    Protocol(ProtocolError),
    /// The transport failed for a reason other than a clean disconnect.
    Transport(TransportError),
    /// The worker closed its pipe or the connection was lost.
    Disconnected,
    /// The worker announced that it is exiting.
    WorkerShutdown { reason: ShutdownReason },
    /// The worker returned a terminal error for a request.
    Worker {
        request_id: RequestId,
        error: TerminalError,
    },
    /// The request was cancelled before or during its work.
    Cancelled { request_id: RequestId },
    /// The request already completed or was already cancelled.
    RequestFinished,
    /// A blocking wait exceeded its deadline.
    Timeout,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Handshake(error) | Self::Protocol(error) => fmt::Display::fmt(error, f),
            Self::Transport(error) => fmt::Display::fmt(error, f),
            Self::Disconnected => f.write_str("speech worker disconnected"),
            Self::WorkerShutdown { .. } => f.write_str("speech worker is shutting down"),
            Self::Worker { error, .. } => f.write_str(error.message()),
            Self::Cancelled { .. } => f.write_str("speech request was cancelled"),
            Self::RequestFinished => f.write_str("speech request already finished"),
            Self::Timeout => f.write_str("speech request timed out"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<ProtocolError> for ClientError {
    fn from(error: ProtocolError) -> Self {
        Self::Protocol(error)
    }
}

/// Shared monotonic request ID allocator. Clone this before starting a worker
/// and reuse it after a restart so IDs are never reused across processes.
#[derive(Clone, Default)]
pub struct RequestIdSource {
    inner: Arc<Mutex<RequestIdAllocator>>,
}

impl RequestIdSource {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn allocate(&self) -> Result<RequestId, ClientError> {
        self.inner
            .lock()
            .unwrap()
            .allocate()
            .map_err(ClientError::Protocol)
    }
}

/// Writer half of a framed speech connection. Implementations must flush each
/// frame before returning.
pub trait CommandWriter: Send + 'static {
    fn write_client_hello(&mut self, hello: &ClientHello) -> Result<(), TransportError>;
    fn write_command(&mut self, command: &Command) -> Result<(), TransportError>;
    fn write_audio(
        &mut self,
        request_id: RequestId,
        sequence: u32,
        samples: &[i16],
    ) -> Result<(), TransportError>;
}

/// Blocking reader half of a framed speech connection. `Ok(None)` means a
/// clean EOF between frames. Malformed or truncated frames must return an
/// error, not `Ok(None)`.
pub trait EventReader: Send + 'static {
    fn read_worker_hello(&mut self) -> Result<Option<WorkerHello>, TransportError>;
    fn read_event(&mut self) -> Result<Option<Event>, TransportError>;
}

fn map_io(error: io::Error) -> TransportError {
    match error.kind() {
        io::ErrorKind::BrokenPipe
        | io::ErrorKind::NotConnected
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted => TransportError::Disconnected,
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => TransportError::InvalidData,
        _ => TransportError::Io,
    }
}

/// Adapter for a worker stdin pipe.
pub struct PipeWriter<W> {
    writer: W,
}

impl<W: io::Write + Send + 'static> PipeWriter<W> {
    pub fn new(writer: W) -> Self {
        Self { writer }
    }
}

impl<W: io::Write + Send + 'static> CommandWriter for PipeWriter<W> {
    fn write_client_hello(&mut self, hello: &ClientHello) -> Result<(), TransportError> {
        transport::write_client_hello(&mut self.writer, hello).map_err(map_io)
    }

    fn write_command(&mut self, command: &Command) -> Result<(), TransportError> {
        transport::write_command(&mut self.writer, command).map_err(map_io)
    }

    fn write_audio(
        &mut self,
        request_id: RequestId,
        sequence: u32,
        samples: &[i16],
    ) -> Result<(), TransportError> {
        transport::write_audio(&mut self.writer, request_id, sequence, samples).map_err(map_io)
    }
}

/// Adapter for a worker stdout pipe.
pub struct PipeReader<R> {
    reader: R,
}

impl<R: io::Read + Send + 'static> PipeReader<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }
}

impl<R: io::Read + Send + 'static> EventReader for PipeReader<R> {
    fn read_worker_hello(&mut self) -> Result<Option<WorkerHello>, TransportError> {
        transport::read_worker_hello(&mut self.reader).map_err(map_io)
    }

    fn read_event(&mut self) -> Result<Option<Event>, TransportError> {
        transport::read_event(&mut self.reader).map_err(map_io)
    }
}

enum Delivery {
    Event(Event),
    Error(ClientError),
}

struct ConnectionState {
    pending: HashMap<RequestId, Sender<Delivery>>,
    // Keep an attempt cancellable until the consumer claims its terminal
    // event. The reader may have already queued it and removed the sender.
    audio: HashMap<RequestId, (u64, Arc<AtomicBool>)>,
    closed: Option<ClientError>,
}

type ModelTarget = (ModelSpec, Option<u16>);

#[derive(Default)]
struct ModelTracking {
    // Register under the writer lock. Concurrent callers can allocate IDs
    // in a different order from the commands actually seen by the worker.
    pending: VecDeque<(RequestId, Option<ModelTarget>)>,
    ready: Option<ModelTarget>,
}

impl ModelTracking {
    fn record(&mut self, command: &Command) {
        match command {
            Command::LoadModel {
                request_id,
                model,
                unload_after_minutes,
            } => self
                .pending
                .push_back((*request_id, Some((model.clone(), *unload_after_minutes)))),
            Command::UnloadModel { request_id } => self.pending.push_back((*request_id, None)),
            _ => {}
        }
    }

    fn settle(&mut self, id: RequestId, event: Option<&Event>) {
        let Some(index) = self.pending.iter().position(|(request, _)| *request == id) else {
            return;
        };
        let (_, target) = self.pending.remove(index).unwrap();
        // Busy rejections happen before the worker touches the current model.
        if matches!(
            event,
            Some(Event::Error {
                error: TerminalError::NotReady,
                ..
            })
        ) {
            return;
        }
        // A later completed operation supersedes earlier outstanding ones.
        // Their callers still get replies but cannot roll back readiness.
        self.pending.drain(..index);
        self.ready = match (target, event) {
            (Some((requested, minutes)), Some(Event::ModelReady { model, .. }))
                if requested == *model =>
            {
                Some((requested, minutes))
            }
            _ => None,
        };
    }

    fn restore_target(&self) -> Option<ModelTarget> {
        self.pending
            .back()
            .map_or_else(|| self.ready.clone(), |(_, target)| target.clone())
    }
}

struct Shared {
    state: Mutex<ConnectionState>,
    models: Mutex<ModelTracking>,
    unmatched: Mutex<VecDeque<Event>>,
    unmatched_dropped: AtomicU64,
}

impl Shared {
    fn new() -> Self {
        Self {
            state: Mutex::new(ConnectionState {
                pending: HashMap::new(),
                audio: HashMap::new(),
                closed: None,
            }),
            models: Mutex::new(ModelTracking::default()),
            unmatched: Mutex::new(VecDeque::new()),
            unmatched_dropped: AtomicU64::new(0),
        }
    }

    fn register(
        &self,
        id: RequestId,
        session: Option<(u64, Arc<AtomicBool>)>,
    ) -> Result<Receiver<Delivery>, ClientError> {
        let mut state = self.state.lock().unwrap();
        if let Some(error) = &state.closed {
            return Err(error.clone());
        }
        let (sender, receiver) = mpsc::channel();
        if let Some(session) = session {
            state.audio.insert(id, session);
        }
        state.pending.insert(id, sender);
        Ok(receiver)
    }

    fn abandon(&self, id: RequestId) -> bool {
        let mut state = self.state.lock().unwrap();
        state.audio.remove(&id);
        if state.pending.remove(&id).is_some() {
            self.models.lock().unwrap().settle(id, None);
            return true;
        }
        false
    }

    fn abandon_session(&self, session_id: u64) -> Vec<(RequestId, Option<Sender<Delivery>>)> {
        let mut state = self.state.lock().unwrap();
        let mut ids = Vec::new();
        state.audio.retain(|id, (session, cancelled)| {
            if *session != session_id {
                return true;
            }
            cancelled.store(true, Ordering::Release);
            ids.push(*id);
            false
        });
        ids.into_iter()
            .map(|id| (id, state.pending.remove(&id)))
            .collect()
    }

    fn close(&self, error: ClientError) {
        let pending = {
            let mut state = self.state.lock().unwrap();
            if state.closed.is_some() {
                return;
            }
            state.closed = Some(error.clone());
            std::mem::take(&mut state.pending)
        };
        for (_, pending) in pending {
            let _ = pending.send(Delivery::Error(error.clone()));
        }
    }

    fn closed_error(&self) -> Option<ClientError> {
        self.state.lock().unwrap().closed.clone()
    }

    fn pending_requests(&self) -> usize {
        self.state.lock().unwrap().pending.len()
    }

    fn loaded_model(&self) -> Option<ModelSpec> {
        self.models
            .lock()
            .unwrap()
            .ready
            .as_ref()
            .map(|(model, _)| model.clone())
    }

    fn restore_target(&self) -> Option<(ModelSpec, Option<u16>)> {
        self.models.lock().unwrap().restore_target()
    }

    fn dispatch(&self, event: Event) -> bool {
        if let Event::WorkerShutdown { reason } = &event {
            self.close(ClientError::WorkerShutdown { reason: *reason });
            return false;
        }
        let Some(id) = event.request_id() else {
            return true;
        };
        let terminal = event.is_terminal();
        let sender = {
            let mut state = self.state.lock().unwrap();
            if state.closed.is_some() {
                return false;
            }
            let sender = state.pending.get(&id).cloned();
            if sender.is_some() && terminal {
                self.models.lock().unwrap().settle(id, Some(&event));
                state.pending.remove(&id);
            }
            sender
        };
        match sender {
            Some(sender) => {
                // A dropped request is abandoned; discard its late response.
                let _ = sender.send(Delivery::Event(event));
            }
            None => self.record_unmatched(event),
        }
        true
    }

    fn record_unmatched(&self, event: Event) {
        let mut unmatched = self.unmatched.lock().unwrap();
        if unmatched.len() >= MAX_UNMATCHED_EVENTS {
            unmatched.pop_front();
            self.unmatched_dropped.fetch_add(1, Ordering::Relaxed);
        }
        unmatched.push_back(event);
    }
}

struct ClientHandle {
    writer: Mutex<Option<Box<dyn CommandWriter>>>,
    // Separate from writer so the supervisor can time out a full pipe.
    writing_since: Mutex<Option<Instant>>,
    ids: RequestIdSource,
    deadlines: RequestDeadlines,
    shared: Arc<Shared>,
}

/// Multiplexed speech worker client. Clones share one connection and allocator.
#[derive(Clone)]
pub struct SpeechClient {
    inner: Arc<ClientHandle>,
}

impl SpeechClient {
    /// Connect using a fresh request ID allocator.
    pub fn connect<W, R>(writer: W, reader: R, client_version: &str) -> Result<Self, ClientError>
    where
        W: CommandWriter,
        R: EventReader,
    {
        Self::connect_with_ids(writer, reader, client_version, RequestIdSource::new())
    }

    /// Connect with a caller-owned ID allocator so IDs survive worker restarts.
    pub fn connect_with_ids<W, R>(
        writer: W,
        reader: R,
        client_version: &str,
        ids: RequestIdSource,
    ) -> Result<Self, ClientError>
    where
        W: CommandWriter,
        R: EventReader,
    {
        Self::connect_with_ids_and_deadlines(
            writer,
            reader,
            client_version,
            ids,
            RequestDeadlines::default(),
        )
    }

    /// Connect with custom request deadlines and a fresh request ID allocator.
    pub fn connect_with_deadlines<W, R>(
        writer: W,
        reader: R,
        client_version: &str,
        deadlines: RequestDeadlines,
    ) -> Result<Self, ClientError>
    where
        W: CommandWriter,
        R: EventReader,
    {
        Self::connect_with_ids_and_deadlines(
            writer,
            reader,
            client_version,
            RequestIdSource::new(),
            deadlines,
        )
    }

    /// Connect with a caller-owned ID allocator and custom request deadlines.
    pub fn connect_with_ids_and_deadlines<W, R>(
        mut writer: W,
        mut reader: R,
        client_version: &str,
        ids: RequestIdSource,
        deadlines: RequestDeadlines,
    ) -> Result<Self, ClientError>
    where
        W: CommandWriter,
        R: EventReader,
    {
        let hello = ClientHello::new(client_version).map_err(ClientError::Protocol)?;
        let mut handshake = Handshake::new();
        handshake
            .offer_client_hello(hello.clone())
            .map_err(ClientError::Protocol)?;
        writer
            .write_client_hello(&hello)
            .map_err(map_transport_error)?;
        let reply = match reader.read_worker_hello().map_err(map_transport_error)? {
            Some(reply) => reply,
            None => return Err(ClientError::Disconnected),
        };
        handshake
            .accept_worker_hello(reply)
            .map_err(ClientError::Handshake)?;
        handshake.verify().map_err(ClientError::Handshake)?;

        let shared = Arc::new(Shared::new());
        let reader_shared = shared.clone();
        thread::Builder::new()
            .name("voxa-speech-client".into())
            .spawn(move || reader_loop(reader, reader_shared))
            .map_err(|_| ClientError::Transport(TransportError::Io))?;

        Ok(Self {
            inner: Arc::new(ClientHandle {
                writer: Mutex::new(Some(Box::new(writer))),
                writing_since: Mutex::new(None),
                ids,
                deadlines,
                shared,
            }),
        })
    }

    pub fn request_id_source(&self) -> RequestIdSource {
        self.inner.ids.clone()
    }

    /// The deadlines applied to blocking worker waits on this client.
    pub fn deadlines(&self) -> RequestDeadlines {
        self.inner.deadlines
    }

    /// Close the connection and drop the writer pipe. The worker observes
    /// EOF on its input and exits; every pending request fails with
    /// `ClientError::Disconnected`. Calling close more than once is harmless.
    pub fn close(&self) {
        self.close_connection(ClientError::Disconnected);
    }

    /// Return true after the connection has failed or closed.
    pub fn is_disconnected(&self) -> bool {
        self.inner.shared.closed_error().is_some()
    }

    /// Return the typed reason the connection closed, if any.
    pub fn closed_error(&self) -> Option<ClientError> {
        self.inner.shared.closed_error()
    }

    /// Drain events that referenced an unknown or already completed request ID.
    pub fn take_unmatched_events(&self) -> Vec<Event> {
        self.inner
            .shared
            .unmatched
            .lock()
            .unwrap()
            .drain(..)
            .collect()
    }

    /// Number of unmatched events dropped because the diagnostic queue was full.
    pub fn dropped_unmatched_events(&self) -> u64 {
        self.inner.shared.unmatched_dropped.load(Ordering::Relaxed)
    }

    /// The model the worker last confirmed ready on this connection, if any.
    pub fn loaded_model(&self) -> Option<ModelSpec> {
        self.inner.shared.loaded_model()
    }

    /// Number of requests currently awaiting a worker response.
    pub fn pending_requests(&self) -> usize {
        self.inner.shared.pending_requests()
    }

    /// The model and idle-unload preference the supervisor should restore
    /// after a worker restart. A pending replacement load takes precedence
    /// over the previously ready model.
    pub fn restore_target(&self) -> Option<(ModelSpec, Option<u16>)> {
        self.inner.shared.restore_target()
    }

    fn allocate_id(&self) -> Result<RequestId, ClientError> {
        self.inner.ids.allocate()
    }

    fn write(
        &self,
        audio: Option<&AudioSession>,
        send: impl FnOnce(&mut dyn CommandWriter) -> Result<(), TransportError>,
    ) -> Result<(), ClientError> {
        let result = {
            let mut writer = self.inner.writer.lock().unwrap();
            if let Some(error) = self.closed_error() {
                writer.take();
                return Err(error);
            }
            // Serialize the cancellation check with the actual write. Once
            // Cancel is on the wire no later PCM or EndAudio may follow it.
            if let Some(audio) = audio {
                let state = self.inner.shared.state.lock().unwrap();
                audio.check_cancelled()?;
                // Never send more PCM or legalize a premature final by
                // sending EndAudio after the reader queued a terminal event.
                if !state.pending.contains_key(&audio.request_id) {
                    return Err(ClientError::RequestFinished);
                }
            }
            let writer = writer.as_mut().ok_or(ClientError::Disconnected)?;
            *self.inner.writing_since.lock().unwrap() = Some(Instant::now());
            let result = send(writer.as_mut());
            *self.inner.writing_since.lock().unwrap() = None;
            result
        };
        if let Err(error) = result {
            let error = map_transport_error(error);
            self.close_connection(error.clone());
            return Err(error);
        }
        if let Some(error) = self.closed_error() {
            self.close_connection(error);
        }
        Ok(())
    }

    fn write_command(&self, command: &Command) -> Result<(), ClientError> {
        self.write(None, |writer| {
            self.inner.shared.models.lock().unwrap().record(command);
            writer.write_command(command)
        })
    }

    fn close_connection(&self, error: ClientError) {
        // A frozen child can fill stdin and block the writer. Never wait for
        // that lock before allowing the supervisor to kill and reap it.
        self.inner.shared.close(error);
        if let Ok(mut writer) = self.inner.writer.try_lock() {
            let pipe = writer.take();
            drop(writer);
            drop(pipe);
        }
    }

    fn send_request(
        &self,
        timeout: Duration,
        build: impl FnOnce(RequestId) -> Command,
    ) -> Result<Request, ClientError> {
        let id = self.allocate_id()?;
        let command = build(id);
        command.validate().map_err(ClientError::Protocol)?;
        let receiver = self.inner.shared.register(id, None)?;
        if let Err(error) = self.write_command(&command) {
            self.inner.shared.abandon(id);
            return Err(error);
        }
        Ok(Request {
            request_id: id,
            receiver,
            shared: self.inner.shared.clone(),
            client: self.clone(),
            deadline: deadline_after(timeout),
            finished: AtomicBool::new(false),
        })
    }

    /// Ask the worker to load a model. Wait for `model_ready` with [`Request::wait`].
    pub fn load_model(
        &self,
        model: ModelSpec,
        unload_after_minutes: Option<u16>,
    ) -> Result<Request, ClientError> {
        self.send_request(self.inner.deadlines.model_load, |request_id| {
            Command::LoadModel {
                request_id,
                model,
                unload_after_minutes,
            }
        })
    }

    /// Ask the worker to release its loaded model.
    pub fn unload_model(&self) -> Result<Request, ClientError> {
        self.send_request(self.inner.deadlines.request, |request_id| {
            Command::UnloadModel { request_id }
        })
    }

    /// Send a liveness probe.
    pub fn ping(&self) -> Result<Request, ClientError> {
        self.send_request(self.inner.deadlines.request, |request_id| Command::Ping {
            request_id,
        })
    }

    /// Begin a batch or streaming transcription attempt. The returned
    /// [`AudioSession`] waits for `audio_accepted`, accepts either ordered PCM
    /// chunks or one complete recording and always requires an explicit end
    /// marker before the worker produces its final response.
    pub fn begin_audio(
        &self,
        model: ModelSpec,
        session_id: u64,
        options: RecognitionOptions,
    ) -> Result<AudioSession, ClientError> {
        let id = self.allocate_id()?;
        let command = Command::BeginAudio {
            request_id: id,
            model,
            session_id,
            format: AudioFormat::CANONICAL,
            options,
        };
        command.validate().map_err(ClientError::Protocol)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let receiver = self
            .inner
            .shared
            .register(id, Some((session_id, cancelled.clone())))?;
        let audio = AudioSession {
            request_id: id,
            session_id,
            cancelled,
            receiver,
            shared: self.inner.shared.clone(),
            client: self.clone(),
            deadline: deadline_after(self.inner.deadlines.transcription),
            next_sequence: 1,
            accepted: false,
            ended: false,
            terminal: false,
            last_preview_sequence: 0,
        };
        self.write(Some(&audio), |writer| writer.write_command(&command))?;
        Ok(audio)
    }

    /// Transcribe one complete recording through the normal ordered audio
    /// protocol. The recording is split into bounded PCM chunks and finished
    /// with an explicit end marker. Batch-only models emit no previews; a
    /// successful request completes with exactly one final event.
    ///
    /// This blocks until the worker returns a terminal event. The terminal
    /// event is returned as `Ok(Event::Final { .. })`, `Ok(Event::Cancelled)`
    /// or `Ok(Event::Error { .. })`; transport and cancellation failures are
    /// returned as `Err`.
    pub fn transcribe_recording(
        &self,
        model: ModelSpec,
        session_id: u64,
        options: RecognitionOptions,
        samples: &[i16],
    ) -> Result<Event, ClientError> {
        let mut audio = self.begin_audio(model, session_id, options)?;
        audio.wait_accepted_timeout(self.inner.deadlines.request)?;
        audio.finish_recording(samples)?;
        audio.set_timeout(self.inner.deadlines.transcription);
        audio.wait_terminal()
    }

    /// Complete-recording variant of [`SpeechClient::transcribe_recording`]
    /// with a caller-provided deadline for the terminal response.
    pub fn transcribe_recording_timeout(
        &self,
        model: ModelSpec,
        session_id: u64,
        options: RecognitionOptions,
        samples: &[i16],
        timeout: Duration,
    ) -> Result<Event, ClientError> {
        let deadline = deadline_after(timeout);
        let mut audio = self.begin_audio(model, session_id, options)?;
        audio.wait_accepted_before(deadline)?;
        audio.finish_recording(samples)?;
        audio.wait_terminal_before(deadline)
    }

    /// Send cooperative cancellation for an existing request ID.
    pub fn cancel(&self, request_id: RequestId) -> Result<(), ClientError> {
        let command = Command::Cancel { request_id };
        command.validate().map_err(ClientError::Protocol)?;
        self.write_command(&command)
    }

    /// Cancel every outstanding attempt associated with `session_id`.
    ///
    /// Matching local waiters fail immediately with [`ClientError::Cancelled`].
    /// Each request ID receives a cooperative worker cancellation. Late or
    /// duplicate responses for the cancelled IDs are retained only in the
    /// unmatched diagnostic queue, so a later session cannot receive them.
    /// Returns the number of abandoned attempts. A cancel write failure is
    /// reported after every matching local waiter has already been released.
    pub fn cancel_session(&self, session_id: u64) -> Result<usize, ClientError> {
        let abandoned = self.inner.shared.abandon_session(session_id);
        let count = abandoned.len();
        for (request_id, sender) in &abandoned {
            let Some(sender) = sender else { continue };
            let _ = sender.send(Delivery::Error(ClientError::Cancelled {
                request_id: *request_id,
            }));
        }
        let mut failure = None;
        for (request_id, sender) in abandoned {
            if sender.is_none() {
                continue;
            }
            if let Err(error) = self.cancel(request_id)
                && failure.is_none()
            {
                failure = Some(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(count),
        }
    }
}

fn map_transport_error(error: TransportError) -> ClientError {
    match error {
        TransportError::Disconnected => ClientError::Disconnected,
        other => ClientError::Transport(other),
    }
}

fn reader_loop<R: EventReader>(mut reader: R, shared: Arc<Shared>) {
    loop {
        match reader.read_event() {
            Ok(Some(event)) => {
                if !shared.dispatch(event) {
                    break;
                }
            }
            Ok(None) | Err(TransportError::Disconnected) => {
                shared.close(ClientError::Disconnected);
                break;
            }
            Err(error) => {
                shared.close(ClientError::Transport(error));
                break;
            }
        }
    }
}

/// One pending request scoped to a single request ID.
pub struct Request {
    request_id: RequestId,
    receiver: Receiver<Delivery>,
    shared: Arc<Shared>,
    client: SpeechClient,
    deadline: Instant,
    finished: AtomicBool,
}

impl Request {
    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    /// Receive the next event for this request before the configured deadline.
    pub fn recv(&self) -> Result<Event, ClientError> {
        self.recv_until(self.deadline)
    }

    /// Receive the next event with an explicit timeout. A timeout abandons the
    /// request locally and sends cooperative cancellation to the worker.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Event, ClientError> {
        self.recv_until(deadline_after(timeout))
    }

    fn recv_until(&self, deadline: Instant) -> Result<Event, ClientError> {
        if self.finished.load(Ordering::Acquire) {
            return Err(ClientError::RequestFinished);
        }
        let delivery = match remaining_until(deadline) {
            Some(wait) => self
                .receiver
                .recv_timeout(wait)
                .map_err(|error| match error {
                    RecvTimeoutError::Timeout => {
                        self.expire();
                        ClientError::Timeout
                    }
                    RecvTimeoutError::Disconnected => ClientError::Disconnected,
                })?,
            None => {
                self.expire();
                return Err(ClientError::Timeout);
            }
        };
        match delivery {
            Delivery::Event(event) => {
                if event.is_terminal() {
                    self.finished.store(true, Ordering::Release);
                }
                Ok(event)
            }
            Delivery::Error(error) => {
                self.finished.store(true, Ordering::Release);
                Err(error)
            }
        }
    }

    /// Abandon an unanswered request and ask the worker to stop work for it.
    /// The original timeout is preserved even if the cancel write fails.
    fn expire(&self) {
        self.finished.store(true, Ordering::Release);
        if self.shared.abandon(self.request_id) {
            let _ = self.client.cancel(self.request_id);
        }
    }

    /// Wait for a terminal response. Intermediate events such as
    /// `model_loading` are skipped. A worker `error` event is returned as
    /// `Ok(Event::Error { .. })`; transport failures return `Err`.
    pub fn wait(self) -> Result<Event, ClientError> {
        let deadline = self.deadline;
        self.wait_until(deadline)
    }

    /// Wait for a terminal response with an explicit deadline.
    pub fn wait_timeout(self, timeout: Duration) -> Result<Event, ClientError> {
        self.wait_until(deadline_after(timeout))
    }

    /// Wait for a terminal response, abandoning the request and returning
    /// [`ClientError::Cancelled`] as soon as `stopped` becomes true. Used by
    /// the supervisor so a stop or manual restart can interrupt a worker that
    /// hangs while loading or answering a readiness probe.
    pub(crate) fn wait_timeout_or_stop(
        self,
        timeout: Duration,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Event, ClientError> {
        let deadline = deadline_after(timeout);
        loop {
            if stopped() {
                self.expire();
                return Err(ClientError::Cancelled {
                    request_id: self.request_id,
                });
            }
            if self.finished.load(Ordering::Acquire) {
                return Err(ClientError::RequestFinished);
            }
            let Some(remaining) = remaining_until(deadline) else {
                self.expire();
                return Err(ClientError::Timeout);
            };
            let step = remaining.min(Duration::from_millis(10));
            match self.receiver.recv_timeout(step) {
                Ok(Delivery::Event(event)) => {
                    if event.is_terminal() {
                        self.finished.store(true, Ordering::Release);
                        return Ok(event);
                    }
                }
                Ok(Delivery::Error(error)) => {
                    self.finished.store(true, Ordering::Release);
                    return Err(error);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(ClientError::Disconnected);
                }
            }
        }
    }

    fn wait_until(self, deadline: Instant) -> Result<Event, ClientError> {
        loop {
            let event = self.recv_until(deadline)?;
            if event.is_terminal() {
                return Ok(event);
            }
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if self.shared.abandon(self.request_id) {
            let _ = self.client.cancel(self.request_id);
        }
    }
}

/// An in-progress transcription stream. It owns ordered PCM chunk sequencing
/// and surfaces acknowledgements, previews and the terminal event.
pub struct AudioSession {
    request_id: RequestId,
    session_id: u64,
    cancelled: Arc<AtomicBool>,
    receiver: Receiver<Delivery>,
    shared: Arc<Shared>,
    client: SpeechClient,
    deadline: Instant,
    next_sequence: u32,
    accepted: bool,
    ended: bool,
    terminal: bool,
    last_preview_sequence: u32,
}

impl AudioSession {
    fn check_cancelled(&self) -> Result<(), ClientError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(ClientError::Cancelled {
                request_id: self.request_id,
            });
        }
        Ok(())
    }

    pub fn request_id(&self) -> RequestId {
        self.request_id
    }

    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    /// Wait for the worker to accept the stream before sending PCM.
    pub fn wait_accepted(&mut self) -> Result<AudioFormat, ClientError> {
        self.wait_accepted_before(self.deadline)
    }

    /// Wait for `audio_accepted` with an explicit timeout.
    pub fn wait_accepted_timeout(&mut self, timeout: Duration) -> Result<AudioFormat, ClientError> {
        self.wait_accepted_before(deadline_after(timeout))
    }

    fn wait_accepted_before(&mut self, deadline: Instant) -> Result<AudioFormat, ClientError> {
        if self.accepted {
            return Err(ClientError::RequestFinished);
        }
        match self.recv_until(deadline)? {
            Event::AudioAccepted { format, .. } => {
                self.accepted = true;
                Ok(format)
            }
            Event::Error { request_id, error } => {
                self.terminal = true;
                Err(ClientError::Worker { request_id, error })
            }
            Event::Cancelled { request_id } => {
                self.terminal = true;
                Err(ClientError::Cancelled { request_id })
            }
            other => Err(ClientError::Protocol(ProtocolError::UnexpectedMessage {
                expected: "audio_accepted",
                received: other.kind(),
            })),
        }
    }

    /// Cancel this session's request on the worker and abandon it locally.
    pub fn cancel(&mut self) -> Result<(), ClientError> {
        if self.terminal {
            return Ok(());
        }
        self.terminal = true;
        if self.shared.abandon(self.request_id) {
            return self.client.cancel(self.request_id);
        }
        Ok(())
    }

    /// Send the next ordered PCM chunk. The sequence starts at one.
    pub fn send_audio(&mut self, samples: &[i16]) -> Result<u32, ClientError> {
        self.check_cancelled()?;
        if !self.accepted {
            return Err(ClientError::Protocol(ProtocolError::UnexpectedMessage {
                expected: "audio_accepted",
                received: "audio",
            }));
        }
        if self.ended || self.terminal {
            return Err(ClientError::RequestFinished);
        }
        if samples.is_empty() || samples.len() > MAX_CHUNK_SAMPLES as usize {
            return Err(ClientError::Protocol(ProtocolError::InvalidAudioChunk));
        }
        let sequence = self.next_sequence;
        if sequence > MAX_AUDIO_CHUNKS {
            return Err(ClientError::Protocol(ProtocolError::InvalidAudioSequence));
        }
        self.client.write(Some(self), |writer| {
            writer.write_audio(self.request_id, sequence, samples)
        })?;
        self.next_sequence = sequence
            .checked_add(1)
            .ok_or(ClientError::Protocol(ProtocolError::InvalidAudioSequence))?;
        Ok(sequence)
    }

    /// Send a complete recording as ordered bounded PCM chunks. Empty input
    /// sends no audio frames; callers still need [`AudioSession::end_audio`] to
    /// provide the explicit end marker. Returns the number of chunks sent.
    pub fn send_recording(&mut self, samples: &[i16]) -> Result<u32, ClientError> {
        self.check_cancelled()?;
        if !self.accepted {
            return Err(ClientError::Protocol(ProtocolError::UnexpectedMessage {
                expected: "audio_accepted",
                received: "audio",
            }));
        }
        if self.ended || self.terminal {
            return Err(ClientError::RequestFinished);
        }
        let chunks = samples.len().div_ceil(MAX_CHUNK_SAMPLES as usize);
        let remaining = MAX_AUDIO_CHUNKS as usize - (self.next_sequence as usize - 1);
        if chunks > remaining {
            return Err(ClientError::Protocol(ProtocolError::InvalidAudioSequence));
        }
        let mut sent = 0u32;
        for chunk in samples.chunks(MAX_CHUNK_SAMPLES as usize) {
            self.send_audio(chunk)?;
            sent += 1;
        }
        Ok(sent)
    }

    /// Send a complete recording and then its explicit end marker. Returns the
    /// number of PCM chunks sent before the end marker.
    pub fn finish_recording(&mut self, samples: &[i16]) -> Result<u32, ClientError> {
        let chunks = self.send_recording(samples)?;
        self.end_audio()?;
        Ok(chunks)
    }

    /// End the chunk stream with the last sent sequence, or zero for an empty
    /// recording.
    pub fn end_audio(&mut self) -> Result<(), ClientError> {
        self.check_cancelled()?;
        if !self.accepted {
            return Err(ClientError::Protocol(ProtocolError::UnexpectedMessage {
                expected: "audio_accepted",
                received: "end_audio",
            }));
        }
        if self.ended || self.terminal {
            return Err(ClientError::RequestFinished);
        }
        let last_sequence = self.next_sequence - 1;
        let command = Command::EndAudio {
            request_id: self.request_id,
            last_sequence,
        };
        command.validate().map_err(ClientError::Protocol)?;
        self.client
            .write(Some(self), |writer| writer.write_command(&command))?;
        self.ended = true;
        Ok(())
    }

    /// Receive the next stream event: acknowledgement, preview, final,
    /// cancellation or typed worker error.
    pub fn recv(&mut self) -> Result<Event, ClientError> {
        self.recv_until(self.deadline)
    }

    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<Event, ClientError> {
        self.recv_until(deadline_after(timeout))
    }

    /// Use a fresh deadline for subsequent receives and terminal waits on this
    /// session. This lets callers enforce a separate finalization budget after
    /// the audio stream has been fully sent.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.deadline = deadline_after(timeout);
    }

    fn recv_until(&mut self, deadline: Instant) -> Result<Event, ClientError> {
        if self.terminal {
            return Err(ClientError::RequestFinished);
        }
        self.check_cancelled()?;
        let delivery = match remaining_until(deadline) {
            Some(wait) => self
                .receiver
                .recv_timeout(wait)
                .map_err(|error| match error {
                    RecvTimeoutError::Timeout => {
                        self.expire();
                        ClientError::Timeout
                    }
                    RecvTimeoutError::Disconnected => ClientError::Disconnected,
                })?,
            None => {
                self.expire();
                return Err(ClientError::Timeout);
            }
        };
        if matches!(&delivery, Delivery::Event(event) if event.is_terminal())
            || matches!(&delivery, Delivery::Error(_))
        {
            self.shared
                .state
                .lock()
                .unwrap()
                .audio
                .remove(&self.request_id);
        }
        self.check_cancelled()?;
        match delivery {
            Delivery::Event(event) => self.accept_event(event),
            Delivery::Error(error) => {
                self.terminal = true;
                Err(error)
            }
        }
    }

    fn expire(&mut self) {
        self.terminal = true;
        if self.shared.abandon(self.request_id) {
            let _ = self.client.cancel(self.request_id);
        }
    }

    /// Validate the worker event stream for this request: previews must carry
    /// strictly increasing sequence numbers and a terminal event ends the
    /// session so no later event can be consumed as a second final.
    fn accept_event(&mut self, event: Event) -> Result<Event, ClientError> {
        if matches!(event, Event::Final { .. }) && !self.ended {
            self.terminal = true;
            return Err(ClientError::Protocol(ProtocolError::UnexpectedMessage {
                expected: "end_audio",
                received: "final",
            }));
        }
        if let Event::Partial { sequence, .. } = &event
            && *sequence <= self.last_preview_sequence
        {
            return Err(ClientError::Protocol(ProtocolError::InvalidPreviewSequence));
        }
        if let Event::Partial { sequence, .. } = &event {
            self.last_preview_sequence = *sequence;
        }
        if event.is_terminal() {
            self.terminal = true;
        }
        Ok(event)
    }

    /// Wait for the terminal event. Preview and acknowledgement events are
    /// skipped; `Final`, `Cancelled` and `Error` are returned.
    pub fn wait_terminal(self) -> Result<Event, ClientError> {
        let deadline = self.deadline;
        self.wait_terminal_before(deadline)
    }

    pub fn wait_terminal_timeout(self, timeout: Duration) -> Result<Event, ClientError> {
        self.wait_terminal_before(deadline_after(timeout))
    }

    fn wait_terminal_before(mut self, deadline: Instant) -> Result<Event, ClientError> {
        loop {
            let event = self.recv_until(deadline)?;
            if event.is_terminal() {
                return Ok(event);
            }
        }
    }
}

impl Drop for AudioSession {
    fn drop(&mut self) {
        if !self.terminal && self.shared.abandon(self.request_id) {
            let _ = self.client.cancel(self.request_id);
        }
    }
}
