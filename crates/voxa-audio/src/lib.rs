//! Portable microphone capture contract.
//!
//! This crate owns the platform-independent capture boundary: backend
//! selection, bounded timestamped frame delivery and permission/availability
//! errors. The audio callback only offers frames to a bounded queue and never
//! waits for a consumer or a speech worker. A slow or disconnected consumer is
//! reported through the overflow counter so callers can surface loss instead
//! of silently pasting an incomplete transcript.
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

#![forbid(unsafe_code)]

mod devices;
pub use devices::{
    InputDevice, InputDeviceId, InputDeviceProvider, InputSelection, InputSelectionStatus,
    InputSelector, MAX_DEVICE_ID_BYTES, MAX_DEVICE_NAME_BYTES, MAX_INPUT_DEVICES, TestInputDevices,
};

mod session;
pub use session::{
    AudioRecorder, DEFAULT_RECORDING_QUEUE, RecorderState, Recording, RecordingId, SessionError,
};

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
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

/// Bounded nonblocking queue for capture frames. The audio callback owns a
/// clone of [`CaptureSink`] and calls [`CaptureSink::offer`], which never waits
/// for the consumer. Full or disconnected queues increment the overflow count
/// so the session can report loss.
#[derive(Clone)]
pub struct CaptureSink {
    sender: SyncSender<CaptureFrame>,
    overflowed: Arc<AtomicU64>,
}

impl CaptureSink {
    /// Offer one frame. Returns `true` when queued and `false` when the queue
    /// was full or disconnected. Never blocks.
    pub fn offer(&self, frame: CaptureFrame) -> bool {
        match self.sender.try_send(frame) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.overflowed.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Number of frames dropped because the bounded queue was full or closed.
    pub fn overflowed(&self) -> u64 {
        self.overflowed.load(Ordering::Relaxed)
    }

    /// Shared overflow counter that stays readable after the capture session
    /// ends and drops this sink. Each recording keeps one handle so callers can
    /// report loss after the input is released.
    pub fn overflow_handle(&self) -> Arc<AtomicU64> {
        self.overflowed.clone()
    }
}

/// Consumer side of a bounded capture queue.
pub struct CaptureReceiver {
    receiver: Receiver<CaptureFrame>,
}

impl CaptureReceiver {
    pub fn recv(&self) -> Result<CaptureFrame, CaptureError> {
        self.receiver
            .recv()
            .map_err(|_| CaptureError::HardwareUnavailable)
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<CaptureFrame, CaptureError> {
        match self.receiver.recv_timeout(timeout) {
            Ok(frame) => Ok(frame),
            Err(RecvTimeoutError::Timeout) => Err(CaptureError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(CaptureError::HardwareUnavailable),
        }
    }

    pub fn try_recv(&self) -> Option<CaptureFrame> {
        self.receiver.try_recv().ok()
    }

    /// Try to receive without waiting. `Ok(None)` means the queue is empty but
    /// the producer may still be running. A disconnected producer is reported
    /// as [`CaptureError::HardwareUnavailable`] so session owners can
    /// distinguish "nothing yet" from "capture ended".
    pub fn try_recv_status(&self) -> Result<Option<CaptureFrame>, CaptureError> {
        match self.receiver.try_recv() {
            Ok(frame) => Ok(Some(frame)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(CaptureError::HardwareUnavailable),
        }
    }
}

/// Create a bounded capture queue. `capacity` must be greater than zero.
pub fn capture_queue(capacity: usize) -> Result<(CaptureSink, CaptureReceiver), CaptureError> {
    if capacity == 0 {
        return Err(CaptureError::InvalidConfiguration);
    }
    let (sender, receiver) = mpsc::sync_channel(capacity);
    Ok((
        CaptureSink {
            sender,
            overflowed: Arc::new(AtomicU64::new(0)),
        },
        CaptureReceiver { receiver },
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

/// Deterministic microphone backend used for tests and machines without an
/// input device. It emits a known test signal and never opens hardware.
pub struct TestSignalBackend {
    signal: TestSignal,
    frames: Option<u64>,
    interval: Duration,
    available: bool,
    devices: Vec<InputDevice>,
    running: Arc<AtomicBool>,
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
    /// device that disappears and returns between sessions.
    pub fn set_available(&mut self, available: bool) {
        self.available = available;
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

    /// Simulate a device disappearing; capture on it then fails explicitly.
    pub fn disconnect_device(&mut self, id: &InputDeviceId) -> bool {
        let Some(index) = self.devices.iter().position(|device| device.id() == id) else {
            return false;
        };
        self.devices.remove(index);
        true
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
        Ok(CaptureSession {
            stop,
            thread: Some(thread),
        })
    }

    fn start_selected(
        &mut self,
        selection: &InputSelection,
        config: CaptureConfig,
        sink: CaptureSink,
    ) -> Result<CaptureSession, CaptureError> {
        match selection {
            InputSelection::SystemDefault => self.start(config, sink),
            InputSelection::Device(id) => {
                if !self.devices.iter().any(|device| device.id() == id) {
                    return Err(CaptureError::SelectedDeviceUnavailable);
                }
                self.start(config, sink)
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
        assert_eq!(receiver.try_recv().unwrap().sequence, 0);
        assert!(receiver.try_recv().is_none());
    }
}
