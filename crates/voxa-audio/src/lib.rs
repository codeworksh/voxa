//! Portable microphone capture contract.
//!
//! This crate owns the platform-independent capture boundary: backend
//! selection, bounded timestamped frame delivery and permission/availability
//! errors. The audio callback only offers frames to a bounded queue and never
//! waits for a consumer or a speech worker. The explicit overflow policy
//! ([`OverflowPolicy::DropNewestReportLoss`]) keeps earlier queued frames
//! intact, drops the arriving frame when the queue is full and reports loss
//! through [`CaptureMetrics`], so callers can surface loss instead of silently
//! pasting an incomplete transcript.
//!
//! Native capture belongs behind [`MicrophoneCapture`]. The deterministic
//! [`TestSignalBackend`] uses the same path for tests and for machines without
//! a microphone. Real OS backends select macOS Audio Queue/Core Audio, Windows
//! WASAPI, or Linux PipeWire, PulseAudio or ALSA in that order.
//!
//! [`InputSelector`] maintains a passive [`InputDeviceProvider`] snapshot with
//! system default or an explicit stable device selection. Refresh replaces the
//! list, a disconnected explicit device stays selected but unavailable instead
//! of silently falling back, and [`start_capture_selected`] refuses it until it
//! reconnects or the user chooses another input.
//!
//! [`AudioRecorder`] keeps microphone ownership in the main process. It starts
//! one identified [`Recording`] at a time, rejects stale stop or cancel
//! requests, releases the input on every failure path and returns each session
//! its own bounded frame stream.
//!
//! [`PcmNormalizer`] converts supported input channel layouts, sample formats
//! and sample rates (including 44.1 kHz and 48 kHz device audio) into the
//! canonical mono 16 kHz signed 16-bit PCM [`Frame`] format negotiated with
//! the speech worker, preserving duration and continuity across arbitrary input
//! chunk boundaries.
//!
//! [`RecordingRetention`] keeps retryable canonical audio independent of any
//! speech worker in an owner-only temporary file under a private temporary
//! root. Memory stays bounded, configured byte, sample and duration limits fail
//! without truncating retry data, replay yields the exact same PCM sequence
//! after worker death, and cleanup removes temporary audio after success,
//! cancellation or expiry.
//!
//! [`InputMeter`] and [`MeterPublisher`] publish live input levels and waveform
//! data at a bounded audio-time rate directly from offered capture frames. They
//! run independently of transcription, and each subscriber observes only the
//! latest reading so a slow UI consumer never delays the capture callback.
//!
//! [`VoiceActivityDetector`] publishes speech boundaries from captured frames
//! with configurable pre-roll and end-of-speech silence independently of the
//! speech worker. Pre-roll frames are returned with each speech start so word
//! onsets are not clipped, short pauses do not emit false stops, and an end
//! boundary is reported only after the configured trailing silence or a flush.

#![forbid(unsafe_code)]

mod devices;
pub use devices::{
    InputDevice, InputDeviceId, InputDeviceProvider, InputSelection, InputSelectionStatus,
    InputSelector, MAX_DEVICE_ID_BYTES, MAX_DEVICE_NAME_BYTES, MAX_INPUT_DEVICES, TestInputDevices,
};

pub mod import;
pub use import::NormalizedAudioFile;

mod meter;
pub use meter::{
    CLIPPING_SAMPLE_THRESHOLD, DEFAULT_METER_INTERVAL, DEFAULT_WAVEFORM_BINS, InputMeter,
    MAX_METER_INTERVAL, MAX_WAVEFORM_BINS, MIN_METER_INTERVAL, MeterConfig, MeterPublisher,
    MeterReading, MeterSource, MeterSubscription,
};

mod normalize;
pub use normalize::{
    MAX_INPUT_CHANNELS, MAX_INPUT_SAMPLE_RATE_HZ, MIN_INPUT_SAMPLE_RATE_HZ, NormalizeReport,
    PcmFormat, PcmNormalizer, SampleFormat,
};

mod retention;
pub use retention::{
    BYTES_PER_SAMPLE, DEFAULT_RECOVERY_MAX_AGE, DEFAULT_RETENTION_DURATION, NANOS_PER_SAMPLE,
    RETENTION_IO_BUFFER_BYTES, RecordingRetention, RecoveryAudioStore, RetentionError,
    RetentionLimit, RetentionLimits, RetentionPolicy, RetentionReplay,
};

mod session;
pub use session::{
    AudioRecorder, DEFAULT_RECORDING_QUEUE, RecorderState, Recording, RecordingId, SessionError,
};

mod vad;
pub use vad::{
    DEFAULT_VAD_END_OF_SPEECH, DEFAULT_VAD_PRE_ROLL, DEFAULT_VAD_THRESHOLD, MAX_VAD_END_OF_SPEECH,
    MAX_VAD_PRE_ROLL, SpeechEnd, SpeechEndReason, SpeechStart, VadConfig, VadError, VadEvent,
    VoiceActivityDetector,
};

use std::{
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use voxa_core::Frame;
use voxa_platform::{Authorization, Permission, Permissions, Unavailable, permissions::Desktop};

/// Maximum samples in one capture frame, matching `voxa_core::Frame` and the
/// 40 ms callback buffer used by the macOS desktop app at 16 kHz.
pub const MAX_FRAME_SAMPLES: usize = 640;
/// Canonical capture rate expected by the speech worker.
pub const CANONICAL_SAMPLE_RATE_HZ: u32 = 16_000;

/// Backend selected for microphone capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptureBackendKind {
    /// macOS Audio Queue (Core Audio) input.
    MacOsAudioQueue,
    /// Windows WASAPI shared-mode capture.
    WindowsWasapi,
    /// Linux PipeWire capture.
    LinuxPipeWire,
    /// Linux PulseAudio capture.
    LinuxPulseAudio,
    /// Linux ALSA capture.
    LinuxAlsa,
    /// Deterministic test signal. Selected explicitly, never as a fallback for
    /// unavailable hardware.
    TestSignal,
}

/// Audio-server availability used to choose a Linux capture backend.
///
/// The caller probes the current session without opening a stream. On macOS
/// and Windows this value is ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackendAvailability {
    pub pipewire: bool,
    pub pulseaudio: bool,
    pub alsa: bool,
}

impl CaptureBackendKind {
    /// Select the capture backend for the active desktop session.
    ///
    /// Selection is deterministic and does not open a device or prompt for
    /// permission. A Linux session prefers PipeWire, then PulseAudio, then
    /// ALSA. The test signal is never selected automatically.
    pub fn select(
        desktop: Desktop,
        availability: BackendAvailability,
    ) -> Result<Self, CaptureError> {
        match desktop {
            Desktop::MacOS => Ok(Self::MacOsAudioQueue),
            Desktop::Windows => Ok(Self::WindowsWasapi),
            Desktop::X11 | Desktop::Wayland => {
                if availability.pipewire {
                    Ok(Self::LinuxPipeWire)
                } else if availability.pulseaudio {
                    Ok(Self::LinuxPulseAudio)
                } else if availability.alsa {
                    Ok(Self::LinuxAlsa)
                } else {
                    Err(CaptureError::Unsupported)
                }
            }
        }
    }
}

/// One captured PCM frame with a monotonic timestamp measured from the start
/// of the capture session. `timestamp` is derived from the sample clock, not
/// wall-clock time, so it is independent of system clock changes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CaptureFrame {
    pub frame: Frame,
    pub sequence: u64,
    pub timestamp: Duration,
}

impl fmt::Debug for CaptureFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaptureFrame")
            .field("sequence", &self.sequence)
            .field("timestamp", &self.timestamp)
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl CaptureFrame {
    /// Number of valid samples in this frame.
    pub fn len(&self) -> usize {
        self.frame.len
    }

    pub fn is_empty(&self) -> bool {
        self.frame.len == 0
    }

    /// Valid samples as a slice.
    pub fn samples(&self) -> &[i16] {
        &self.frame.data[..self.frame.len]
    }
}

/// Capture configuration. The canonical configuration matches the worker's
/// mono 16 kHz signed 16-bit PCM format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureConfig {
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub frame_samples: usize,
}

impl CaptureConfig {
    pub const CANONICAL: Self = Self {
        sample_rate_hz: CANONICAL_SAMPLE_RATE_HZ,
        channels: 1,
        frame_samples: MAX_FRAME_SAMPLES,
    };

    pub const fn canonical() -> Self {
        Self::CANONICAL
    }

    pub fn validate(&self) -> Result<(), CaptureError> {
        if self.sample_rate_hz == 0
            || !(1..=MAX_FRAME_SAMPLES).contains(&self.frame_samples)
            || !(1..=2).contains(&self.channels)
        {
            return Err(CaptureError::InvalidConfiguration);
        }
        Ok(())
    }

    pub const fn is_canonical(&self) -> bool {
        self.sample_rate_hz == CANONICAL_SAMPLE_RATE_HZ
            && self.channels == 1
            && self.frame_samples == MAX_FRAME_SAMPLES
    }

    /// Duration represented by one full frame.
    pub fn frame_duration(&self) -> Duration {
        if self.sample_rate_hz == 0 {
            return Duration::ZERO;
        }
        Duration::from_nanos(
            (self.frame_samples as u64).saturating_mul(1_000_000_000) / self.sample_rate_hz as u64,
        )
    }
}

/// Why a capture session could not start or continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureError {
    /// The OS has not decided microphone access yet. Request it from a user
    /// action, then start capture again.
    PermissionNotDetermined,
    /// Microphone access was denied or revoked.
    PermissionDenied,
    /// Access is restricted by system policy.
    PermissionRestricted,
    /// The desktop has no supported capture backend or no input device.
    HardwareUnavailable,
    /// The active desktop is not supported by this build.
    Unsupported,
    /// A capture session is already running.
    AlreadyRunning,
    /// The requested frame or stream configuration is invalid.
    InvalidConfiguration,
    /// The selected input device is not currently connected.
    SelectedDeviceUnavailable,
    /// Device metadata is empty, malformed, duplicated or exceeds bounds.
    InvalidDevice,
    /// No frame arrived before the caller's receive timeout.
    Timeout,
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionNotDetermined => {
                f.write_str("microphone permission has not been decided")
            }
            Self::PermissionDenied => f.write_str("microphone access is denied"),
            Self::PermissionRestricted => f.write_str("microphone access is restricted"),
            Self::HardwareUnavailable => f.write_str("microphone hardware is unavailable"),
            Self::Unsupported => f.write_str("microphone capture is unsupported on this desktop"),
            Self::AlreadyRunning => f.write_str("microphone capture is already running"),
            Self::InvalidConfiguration => f.write_str("invalid capture configuration"),
            Self::SelectedDeviceUnavailable => f.write_str("selected microphone is not connected"),
            Self::InvalidDevice => f.write_str("invalid microphone device metadata"),
            Self::Timeout => f.write_str("timed out waiting for a capture frame"),
        }
    }
}

impl std::error::Error for CaptureError {}

impl From<Unavailable> for CaptureError {
    fn from(error: Unavailable) -> Self {
        match error {
            Unavailable::Unsupported => Self::Unsupported,
            Unavailable::PermissionRequired(_) => Self::PermissionDenied,
            Unavailable::TemporarilyUnavailable | Unavailable::ShortcutInUse => {
                Self::HardwareUnavailable
            }
        }
    }
}

/// Check the current microphone authorization without prompting. The caller
/// rechecks immediately before starting a capture session.
pub fn check_microphone_permission(permissions: &impl Permissions) -> Result<(), CaptureError> {
    match permissions.authorization(Permission::Microphone) {
        Ok(Authorization::Granted) => Ok(()),
        Ok(Authorization::NotDetermined) => Err(CaptureError::PermissionNotDetermined),
        Ok(Authorization::Denied) => Err(CaptureError::PermissionDenied),
        Ok(Authorization::Restricted) => Err(CaptureError::PermissionRestricted),
        Err(Unavailable::Unsupported) => Err(CaptureError::Unsupported),
        Err(Unavailable::PermissionRequired(_)) => Err(CaptureError::PermissionDenied),
        Err(_) => Err(CaptureError::HardwareUnavailable),
    }
}

/// Policy used when a frame arrives while the bounded capture queue is full.
///
/// The callback must never wait for the consumer. Under this policy the
/// arriving frame is dropped, earlier queued frames stay intact and contiguous,
/// and the loss is counted in [`CaptureMetrics::dropped_frames`]. A caller
/// that observes loss must report the incomplete recording rather than deliver
/// it as complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverflowPolicy {
    /// Drop the arriving frame, keep queued audio and report the loss.
    #[default]
    DropNewestReportLoss,
}

/// Snapshot of bounded-queue activity for one capture stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CaptureMetrics {
    /// Configured maximum number of queued frames.
    pub capacity: usize,
    /// Frames currently waiting for the consumer.
    pub queue_depth: usize,
    /// Highest queue depth observed while offering or draining frames.
    pub peak_queue_depth: usize,
    /// Frames offered by the audio callback, including dropped frames.
    pub offered_frames: u64,
    /// Frames accepted into the queue.
    pub queued_frames: u64,
    /// Frames dropped because the queue was full or closed.
    pub dropped_frames: u64,
    /// Longest time spent inside one nonblocking [`CaptureSink::offer`] call.
    pub max_offer_duration: Duration,
}

impl CaptureMetrics {
    /// True while every offered frame was accepted, so queued audio is intact.
    pub const fn is_intact(&self) -> bool {
        self.dropped_frames == 0
    }
}

pub(crate) struct QueueMetrics {
    capacity: usize,
    depth: AtomicUsize,
    peak_depth: AtomicUsize,
    offered: AtomicU64,
    queued: AtomicU64,
    dropped: AtomicU64,
    max_offer_nanos: AtomicU64,
}

impl QueueMetrics {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            depth: AtomicUsize::new(0),
            peak_depth: AtomicUsize::new(0),
            offered: AtomicU64::new(0),
            queued: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            max_offer_nanos: AtomicU64::new(0),
        }
    }

    fn reserve(&self) -> usize {
        self.depth.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn consumed(&self) {
        self.depth.fetch_sub(1, Ordering::Relaxed);
    }

    fn record(&self, elapsed: Duration, accepted: bool, reserved_depth: usize) {
        let nanos = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        self.max_offer_nanos.fetch_max(nanos, Ordering::Relaxed);
        self.offered.fetch_add(1, Ordering::Relaxed);
        if accepted {
            self.queued.fetch_add(1, Ordering::Relaxed);
            self.peak_depth.fetch_max(reserved_depth, Ordering::Relaxed);
        } else {
            // Reservation did not become a queued frame.
            self.depth.fetch_sub(1, Ordering::Relaxed);
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn snapshot(&self) -> CaptureMetrics {
        // `depth` temporarily includes offers that reserved a slot before
        // `try_send` completed. Clamp snapshots to the configured capacity so
        // reported measurements never claim more queued frames than possible.
        let capacity = self.capacity;
        CaptureMetrics {
            capacity,
            queue_depth: self.depth.load(Ordering::Relaxed).min(capacity),
            peak_queue_depth: self.peak_depth.load(Ordering::Relaxed).min(capacity),
            offered_frames: self.offered.load(Ordering::Relaxed),
            queued_frames: self.queued.load(Ordering::Relaxed),
            dropped_frames: self.dropped(),
            max_offer_duration: Duration::from_nanos(self.max_offer_nanos.load(Ordering::Relaxed)),
        }
    }
}

/// Bounded nonblocking queue for capture frames. The audio callback owns a
/// clone of [`CaptureSink`] and calls [`CaptureSink::offer`], which never waits
/// for the consumer. A full or disconnected queue applies the explicit
/// [`OverflowPolicy::DropNewestReportLoss`] policy: the arriving frame is
/// dropped and counted, earlier queued frames remain intact, and a stalled
/// consumer is reported through [`CaptureMetrics::dropped_frames`].
#[derive(Clone)]
pub struct CaptureSink {
    sender: SyncSender<CaptureFrame>,
    metrics: Arc<QueueMetrics>,
    meter: Option<Arc<CaptureMeter>>,
}

struct CaptureMeter {
    meter: Mutex<InputMeter>,
    publisher: MeterPublisher,
}

impl CaptureMeter {
    fn observe(&self, frame: &CaptureFrame) {
        let readings = {
            let mut meter = self.meter.lock().unwrap();
            meter.push_frame(frame)
        };
        for reading in readings {
            self.publisher.publish(reading);
        }
    }
}

impl CaptureSink {
    /// Policy applied to frames that arrive while the bounded queue is full.
    pub const OVERFLOW_POLICY: OverflowPolicy = OverflowPolicy::DropNewestReportLoss;

    /// Offer one frame. Returns `true` when queued and `false` when the queue
    /// was full or disconnected. Never blocks. A `false` result means audio was
    /// lost and is reflected in [`CaptureSink::metrics`].
    ///
    /// When metering was requested for this queue, every offered frame is also
    /// analyzed before queue acceptance. Metering therefore reflects live
    /// input even while the bounded audio queue is full or a UI subscriber is
    /// slow, and each subscriber receives only the latest reading.
    pub fn offer(&self, frame: CaptureFrame) -> bool {
        let started = Instant::now();
        let reserved = self.metrics.reserve();
        if let Some(meter) = &self.meter {
            meter.observe(&frame);
        }
        let accepted = self.sender.try_send(frame).is_ok();
        let elapsed = started.elapsed();
        self.metrics.record(elapsed, accepted, reserved);
        accepted
    }

    /// Number of frames dropped because the bounded queue was full or closed.
    pub fn overflowed(&self) -> u64 {
        self.metrics.dropped()
    }

    /// Current bounded-queue measurements. Readable from any thread without
    /// waiting for the audio callback or consumer.
    pub fn metrics(&self) -> CaptureMetrics {
        self.metrics.snapshot()
    }

    /// Shared metrics that stay readable after the capture session ends and
    /// drops this sink.
    pub(crate) fn metrics_handle(&self) -> Arc<QueueMetrics> {
        self.metrics.clone()
    }

    /// Live metering subscription when this queue was created with
    /// [`capture_queue_with_meter`].
    pub fn meter_source(&self) -> Option<MeterSource> {
        self.meter.as_ref().map(|meter| meter.publisher.source())
    }
}

/// Consumer side of a bounded capture queue.
pub struct CaptureReceiver {
    receiver: Receiver<CaptureFrame>,
    metrics: Arc<QueueMetrics>,
}

impl CaptureReceiver {
    fn take(&self, frame: CaptureFrame) -> CaptureFrame {
        self.metrics.consumed();
        frame
    }

    /// Current bounded-queue measurements.
    pub fn metrics(&self) -> CaptureMetrics {
        self.metrics.snapshot()
    }

    pub fn recv(&self) -> Result<CaptureFrame, CaptureError> {
        self.receiver
            .recv()
            .map(|frame| self.take(frame))
            .map_err(|_| CaptureError::HardwareUnavailable)
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<CaptureFrame, CaptureError> {
        match self.receiver.recv_timeout(timeout) {
            Ok(frame) => Ok(self.take(frame)),
            Err(RecvTimeoutError::Timeout) => Err(CaptureError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(CaptureError::HardwareUnavailable),
        }
    }

    pub fn try_recv(&self) -> Option<CaptureFrame> {
        self.receiver.try_recv().ok().map(|frame| self.take(frame))
    }

    /// Try to receive without waiting. `Ok(None)` means the queue is empty but
    /// the producer may still be running. A disconnected producer is reported
    /// as [`CaptureError::HardwareUnavailable`] so session owners can
    /// distinguish "nothing yet" from "capture ended".
    pub fn try_recv_status(&self) -> Result<Option<CaptureFrame>, CaptureError> {
        match self.receiver.try_recv() {
            Ok(frame) => Ok(Some(self.take(frame))),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(CaptureError::HardwareUnavailable),
        }
    }
}

/// Create a bounded capture queue. `capacity` must be greater than zero.
pub fn capture_queue(capacity: usize) -> Result<(CaptureSink, CaptureReceiver), CaptureError> {
    let (sink, receiver, _) = create_capture_queue(capacity, None)?;
    Ok((sink, receiver))
}

/// Create a bounded capture queue with live input metering.
///
/// Every frame offered through the returned sink updates the meter before the
/// bounded queue accepts or drops it, so metering stays live independently of
/// transcription backpressure. The returned [`MeterSource`] exposes latest
/// readings and coalescing subscriptions.
pub fn capture_queue_with_meter(
    capacity: usize,
    config: MeterConfig,
) -> Result<(CaptureSink, CaptureReceiver, MeterSource), CaptureError> {
    let (sink, receiver, source) = create_capture_queue(capacity, Some(config))?;
    Ok((sink, receiver, source.expect("meter source is created")))
}

fn create_capture_queue(
    capacity: usize,
    meter_config: Option<MeterConfig>,
) -> Result<(CaptureSink, CaptureReceiver, Option<MeterSource>), CaptureError> {
    if capacity == 0 {
        return Err(CaptureError::InvalidConfiguration);
    }
    let (sender, receiver) = mpsc::sync_channel(capacity);
    let metrics = Arc::new(QueueMetrics::new(capacity));
    let (meter, source) = match meter_config {
        Some(config) => {
            let input_meter = InputMeter::new(config)?;
            let publisher = MeterPublisher::new();
            let source = publisher.source();
            (
                Some(Arc::new(CaptureMeter {
                    meter: Mutex::new(input_meter),
                    publisher,
                })),
                Some(source),
            )
        }
        None => (None, None),
    };
    Ok((
        CaptureSink {
            sender,
            metrics: metrics.clone(),
            meter,
        },
        CaptureReceiver { receiver, metrics },
        source,
    ))
}

/// A live capture session. Stopping signals the capture thread and waits for
/// it to release the input. Dropping the handle also signals the thread.
pub struct CaptureSession {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureSession {
    /// Dropping the session signals and joins its capture thread.
    pub fn stop(self) {
        drop(self);
    }

    /// True after `stop` has been requested.
    pub fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// True once the backend thread has exited, either because capture was
    /// stopped, the device failed or a finite source reached its end.
    pub fn is_finished(&self) -> bool {
        match &self.thread {
            Some(thread) => thread.is_finished(),
            None => true,
        }
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Portable microphone capture backend.
///
/// Implementations own the native device and deliver frames from their audio
/// callback through [`CaptureSink::offer`]. `start` must fail without leaving
/// an open input when permission or hardware is unavailable.
pub trait MicrophoneCapture: Send {
    fn kind(&self) -> CaptureBackendKind;

    fn start(
        &mut self,
        config: CaptureConfig,
        sink: CaptureSink,
    ) -> Result<CaptureSession, CaptureError>;

    /// Start on an explicit selection without falling back to another device.
    /// The default rejects explicit devices as unavailable and delegates
    /// system default to [`Self::start`].
    fn start_selected(
        &mut self,
        selection: &InputSelection,
        config: CaptureConfig,
        sink: CaptureSink,
    ) -> Result<CaptureSession, CaptureError> {
        match selection {
            InputSelection::SystemDefault => self.start(config, sink),
            InputSelection::Device(_) => Err(CaptureError::SelectedDeviceUnavailable),
        }
    }
}

/// Check permission, validate configuration and start a backend. A failed
/// permission or configuration check never calls the backend.
pub fn start_capture<P: Permissions, B: MicrophoneCapture>(
    permissions: &P,
    backend: &mut B,
    config: CaptureConfig,
    sink: CaptureSink,
) -> Result<CaptureSession, CaptureError> {
    config.validate()?;
    check_microphone_permission(permissions)?;
    backend.start(config, sink)
}

/// Check permission, validate configuration and start a backend with an
/// explicit input selection. A disconnected explicit device fails without
/// calling the backend or falling back to system default.
pub fn start_capture_selected<P: Permissions, B: MicrophoneCapture>(
    permissions: &P,
    backend: &mut B,
    selection: &InputSelection,
    config: CaptureConfig,
    sink: CaptureSink,
) -> Result<CaptureSession, CaptureError> {
    config.validate()?;
    check_microphone_permission(permissions)?;
    backend.start_selected(selection, config, sink)
}

/// Deterministic test signal. It produces a low-amplitude 440 Hz sine wave so
/// tests can verify sample continuity and timestamps without hardware.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestSignal {
    pub sample_rate_hz: u32,
    pub frequency_hz: u32,
    pub amplitude: i16,
}

impl Default for TestSignal {
    fn default() -> Self {
        Self {
            sample_rate_hz: CANONICAL_SAMPLE_RATE_HZ,
            frequency_hz: 440,
            amplitude: 4_000,
        }
    }
}

impl TestSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Render one deterministic frame. The sample phase is derived from the
    /// absolute sequence number so consecutive frames remain continuous.
    pub fn frame(&self, config: CaptureConfig, sequence: u64) -> CaptureFrame {
        let mut frame = Frame {
            data: [0; MAX_FRAME_SAMPLES],
            len: config.frame_samples.min(MAX_FRAME_SAMPLES),
        };
        let sample_rate = self.sample_rate_hz.max(1) as f64;
        let frequency = self.frequency_hz as f64;
        let start = sequence.saturating_mul(config.frame_samples as u64);
        for (index, sample) in frame.data[..frame.len].iter_mut().enumerate() {
            let n = start.saturating_add(index as u64) as f64;
            let value = (2.0 * std::f64::consts::PI * frequency * n / sample_rate).sin();
            *sample = (value * self.amplitude as f64).round() as i16;
        }
        let timestamp = Duration::from_nanos(
            start.saturating_mul(1_000_000_000) / config.sample_rate_hz.max(1) as u64,
        );
        CaptureFrame {
            frame,
            sequence,
            timestamp,
        }
    }
}

struct ActiveTestCapture {
    selection: InputSelection,
    stop: Arc<AtomicBool>,
    thread: thread::Thread,
}

/// Deterministic microphone backend used for tests and machines without an
/// input device. It emits a known test signal and never opens hardware.
pub struct TestSignalBackend {
    signal: TestSignal,
    frames: Option<u64>,
    interval: Duration,
    available: bool,
    devices: Vec<InputDevice>,
    running: Arc<AtomicBool>,
    active: Option<ActiveTestCapture>,
    last_selection: Option<InputSelection>,
}

impl Default for TestSignalBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl TestSignalBackend {
    /// Emit a short deterministic test signal.
    pub fn new() -> Self {
        Self {
            signal: TestSignal::new(),
            frames: Some(3),
            interval: Duration::from_millis(1),
            available: true,
            devices: Vec::new(),
            running: Arc::new(AtomicBool::new(false)),
            active: None,
            last_selection: None,
        }
    }

    /// Emit an explicit number of frames.
    pub fn with_frames(mut self, frames: u64) -> Self {
        self.frames = Some(frames);
        self
    }

    /// Emit frames until stopped.
    pub fn continuous(mut self) -> Self {
        self.frames = None;
        self
    }

    /// Simulate a machine without input hardware.
    pub fn unavailable(mut self) -> Self {
        self.available = false;
        self
    }

    /// Change availability after construction, for example to simulate a
    /// device that disappears and returns between sessions or system suspend.
    /// Marking hardware unavailable while a capture session is running
    /// immediately interrupts the live capture thread.
    pub fn set_available(&mut self, available: bool) {
        self.available = available;
        if !available {
            self.interrupt_active();
        }
    }

    /// Most recent selection accepted by `start` or `start_selected`.
    pub fn last_selection(&self) -> Option<&InputSelection> {
        self.last_selection.as_ref()
    }

    /// Adjust the test signal interval between callbacks.
    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    /// Offer explicit input devices that may be selected for this backend.
    /// System default capture still works without any listed devices.
    pub fn with_devices(mut self, devices: impl IntoIterator<Item = InputDevice>) -> Self {
        self.devices.clear();
        for device in devices {
            self.connect_device(device);
        }
        self
    }

    /// Attach or update one explicit input device.
    pub fn connect_device(&mut self, device: InputDevice) {
        if let Some(existing) = self
            .devices
            .iter_mut()
            .find(|existing| existing.id() == device.id())
        {
            *existing = device;
        } else {
            self.devices.push(device);
        }
    }

    /// Simulate a device disappearing; future capture on it fails explicitly,
    /// and an active capture pinned to that device is interrupted immediately.
    pub fn disconnect_device(&mut self, id: &InputDeviceId) -> bool {
        let Some(index) = self.devices.iter().position(|device| device.id() == id) else {
            return false;
        };
        self.devices.remove(index);
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.selection.device_id() == Some(id))
        {
            self.interrupt_active();
        }
        true
    }

    fn interrupt_active(&mut self) {
        if let Some(active) = self.active.take() {
            active.stop.store(true, Ordering::Release);
            active.thread.unpark();
        }
    }

    fn start_with_selection(
        &mut self,
        selection: InputSelection,
        config: CaptureConfig,
        sink: CaptureSink,
    ) -> Result<CaptureSession, CaptureError> {
        config.validate()?;
        if self
            .running
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Acquire)
            .is_err()
        {
            return Err(CaptureError::AlreadyRunning);
        }
        if !self.available {
            self.running.store(false, Ordering::Release);
            return Err(CaptureError::HardwareUnavailable);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let thread_running = self.running.clone();
        let signal = self.signal;
        let frames = self.frames;
        let interval = self.interval;
        let thread = thread::Builder::new()
            .name("voxa-test-signal".into())
            .spawn(move || {
                let mut sequence = 0u64;
                loop {
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    if frames.is_some_and(|limit| sequence >= limit) {
                        break;
                    }
                    let frame = signal.frame(config, sequence);
                    sink.offer(frame);
                    sequence += 1;
                    if !interval.is_zero() {
                        thread::park_timeout(interval);
                    }
                }
                thread_running.store(false, Ordering::Release);
            })
            .map_err(|_| {
                self.running.store(false, Ordering::Release);
                CaptureError::HardwareUnavailable
            })?;
        self.active = Some(ActiveTestCapture {
            selection: selection.clone(),
            stop: stop.clone(),
            thread: thread.thread().clone(),
        });
        self.last_selection = Some(selection);
        Ok(CaptureSession {
            stop,
            thread: Some(thread),
        })
    }
}

impl MicrophoneCapture for TestSignalBackend {
    fn kind(&self) -> CaptureBackendKind {
        CaptureBackendKind::TestSignal
    }

    fn start(
        &mut self,
        config: CaptureConfig,
        sink: CaptureSink,
    ) -> Result<CaptureSession, CaptureError> {
        self.start_with_selection(InputSelection::SystemDefault, config, sink)
    }

    fn start_selected(
        &mut self,
        selection: &InputSelection,
        config: CaptureConfig,
        sink: CaptureSink,
    ) -> Result<CaptureSession, CaptureError> {
        match selection {
            InputSelection::SystemDefault => {
                self.start_with_selection(InputSelection::SystemDefault, config, sink)
            }
            InputSelection::Device(id) => {
                if !self.devices.iter().any(|device| device.id() == id) {
                    return Err(CaptureError::SelectedDeviceUnavailable);
                }
                self.start_with_selection(selection.clone(), config, sink)
            }
        }
    }
}

/// Build a backend for the active desktop. This function does not start
/// capture or check permission; it only records the selected native backend
/// and reports unsupported desktops without side effects.
pub fn select_backend(
    desktop: Desktop,
    availability: BackendAvailability,
) -> Result<CaptureBackendKind, CaptureError> {
    CaptureBackendKind::select(desktop, availability)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_signal_is_continuous_and_timestamped() {
        let config = CaptureConfig::CANONICAL;
        let signal = TestSignal::new();
        let first = signal.frame(config, 0);
        let second = signal.frame(config, 1);
        assert_eq!(first.len(), 640);
        assert_eq!(first.timestamp, Duration::ZERO);
        assert_eq!(second.timestamp, Duration::from_millis(40));
        assert_eq!(first.sequence, 0);
        assert_eq!(second.sequence, 1);
        assert_ne!(first.samples(), second.samples());
    }

    #[test]
    fn invalid_configuration_is_rejected_before_any_work() {
        for config in [
            CaptureConfig {
                sample_rate_hz: 0,
                ..CaptureConfig::CANONICAL
            },
            CaptureConfig {
                channels: 0,
                ..CaptureConfig::CANONICAL
            },
            CaptureConfig {
                frame_samples: 0,
                ..CaptureConfig::CANONICAL
            },
            CaptureConfig {
                frame_samples: MAX_FRAME_SAMPLES + 1,
                ..CaptureConfig::CANONICAL
            },
        ] {
            assert_eq!(config.validate(), Err(CaptureError::InvalidConfiguration));
        }
        assert!(CaptureConfig::CANONICAL.is_canonical());
    }

    #[test]
    fn full_queue_reports_overflow_without_waiting() {
        let (sink, receiver) = capture_queue(1).unwrap();
        let signal = TestSignal::new();
        assert!(sink.offer(signal.frame(CaptureConfig::CANONICAL, 0)));
        assert!(!sink.offer(signal.frame(CaptureConfig::CANONICAL, 1)));
        assert_eq!(sink.overflowed(), 1);
        let metrics = sink.metrics();
        assert_eq!(metrics.capacity, 1);
        assert_eq!(metrics.queue_depth, 1);
        assert_eq!(metrics.peak_queue_depth, 1);
        assert_eq!(metrics.offered_frames, 2);
        assert_eq!(metrics.queued_frames, 1);
        assert_eq!(metrics.dropped_frames, 1);
        assert!(!metrics.is_intact());
        assert_eq!(receiver.try_recv().unwrap().sequence, 0);
        assert_eq!(receiver.metrics().queue_depth, 0);
        assert!(receiver.try_recv().is_none());
        assert_eq!(
            CaptureSink::OVERFLOW_POLICY,
            OverflowPolicy::DropNewestReportLoss
        );
    }
}
