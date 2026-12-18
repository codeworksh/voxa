//! Recording session ownership and lifecycle.
//!
//! [`AudioRecorder`] is owned by the main process and keeps the microphone
//! backend with it. A speech worker receives PCM over a channel; it never
//! opens or owns the input device. At most one [`Recording`] is active at a
//! time, each one has a unique [`RecordingId`] and its own bounded frame
//! stream.
//!
//! Stop, cancel, shutdown, a failed start and dropping the recorder all release
//! the input. A stop or cancel that names an older session is rejected without
//! touching the current one, so a late release from the UI cannot end a newer
//! recording.

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::{
    CaptureConfig, CaptureError, CaptureFrame, CaptureReceiver, CaptureSession, InputSelection,
    MicrophoneCapture, capture_queue, start_capture_selected,
};
use voxa_platform::Permissions;

/// Frames buffered for one recording before the capture callback starts
/// counting overflow. Enough for several seconds of 40 ms frames while the
/// consumer catches up.
pub const DEFAULT_RECORDING_QUEUE: usize = 64;

/// A unique identifier for one recording attempt.
///
/// IDs are allocated only by [`AudioRecorder::start`] and are never reused
/// within one recorder, even after a session stops, fails or is cancelled.
/// [`RecordingId::get`] lets the application pair this capture identity with
/// its own user-facing session ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RecordingId(u64);

impl RecordingId {
    /// Monotonically increasing numeric value of this ID.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Public lifecycle state of an [`AudioRecorder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecorderState {
    /// The microphone is not held by a recording.
    #[default]
    Idle,
    /// Capture is active for the given session.
    Recording { session: RecordingId },
}

impl RecorderState {
    /// Session associated with this state, if any.
    pub const fn session(self) -> Option<RecordingId> {
        match self {
            Self::Idle => None,
            Self::Recording { session } => Some(session),
        }
    }

    pub const fn is_recording(self) -> bool {
        matches!(self, Self::Recording { .. })
    }
}

/// Why a recording session operation was rejected or ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionError {
    /// Capture could not start or the frame stream failed.
    Capture(CaptureError),
    /// A new start was requested while another recording owned the input.
    AlreadyRecording { active: RecordingId },
    /// The stop or cancel named a session that is not the active one.
    StaleSession {
        active: Option<RecordingId>,
        received: RecordingId,
    },
    /// The capture stream closed, either after a stop or because the backend
    /// failed and released the input.
    Ended { session: RecordingId },
    /// The monotonic recording counter cannot allocate another ID.
    SessionIdsExhausted,
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capture(error) => write!(f, "recording capture failed: {error}"),
            Self::AlreadyRecording { active } => {
                write!(f, "recording session {} is already active", active.get())
            }
            Self::StaleSession {
                active: Some(active),
                received,
            } => write!(
                f,
                "recording session {} is active, not {}",
                active.get(),
                received.get()
            ),
            Self::StaleSession {
                active: None,
                received,
            } => write!(
                f,
                "no recording session is active, cannot release {}",
                received.get()
            ),
            Self::Ended { session } => {
                write!(f, "recording session {} ended", session.get())
            }
            Self::SessionIdsExhausted => f.write_str("recording session IDs are exhausted"),
        }
    }
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Capture(error) => Some(error),
            _ => None,
        }
    }
}

impl From<CaptureError> for SessionError {
    fn from(error: CaptureError) -> Self {
        Self::Capture(error)
    }
}

/// One active recording's frame stream.
///
/// The recorder owns the capture thread. Stop preserves buffered frames.
/// Cancellation and shutdown invalidate this handle, including queued frames.
/// Dropping the handle alone does not release the recorder's input.
pub struct Recording {
    session: RecordingId,
    frames: CaptureReceiver,
    overflowed: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
}

impl Recording {
    /// Identity of this recording.
    pub const fn session(&self) -> RecordingId {
        self.session
    }

    /// Wait for the next frame. A closed stream reports [`SessionError::Ended`].
    pub fn recv(&self) -> Result<CaptureFrame, SessionError> {
        self.read(self.frames.recv())
    }

    /// Wait for the next frame for at most `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<CaptureFrame, SessionError> {
        self.read(self.frames.recv_timeout(timeout))
    }

    /// Read a queued frame without waiting. `Ok(None)` means the queue is
    /// empty; [`SessionError::Ended`] means the stream has closed.
    pub fn try_recv(&self) -> Result<Option<CaptureFrame>, SessionError> {
        self.read(self.frames.try_recv_status())
    }

    /// Discard frames that are already queued. Call this after cancelling when
    /// the caller still holds the handle.
    pub fn discard(&self) {
        while self.frames.try_recv().is_some() {}
    }

    /// Frames dropped because the consumer fell behind or the stream closed.
    /// The counter remains readable after the session ends.
    pub fn overflowed(&self) -> u64 {
        self.overflowed.load(Ordering::Relaxed)
    }

    // Check after receiving so a read that was already blocked when the
    // recorder cancelled cannot return a frame queued during teardown.
    fn read<T>(&self, result: Result<T, CaptureError>) -> Result<T, SessionError> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(SessionError::Ended {
                session: self.session,
            });
        }
        result.map_err(|error| self.map_error(error))
    }

    fn map_error(&self, error: CaptureError) -> SessionError {
        match error {
            // The receiver only sees a disconnect when the capture thread and
            // every sink have gone away, which means this session ended.
            CaptureError::HardwareUnavailable => SessionError::Ended {
                session: self.session,
            },
            other => SessionError::Capture(other),
        }
    }
}

impl fmt::Debug for Recording {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recording")
            .field("session", &self.session)
            .field("overflowed", &self.overflowed())
            .finish_non_exhaustive()
    }
}

struct ActiveRecording {
    session: RecordingId,
    capture: CaptureSession,
    cancelled: Arc<AtomicBool>,
}

/// Main-process owner of one microphone backend and at most one recording.
///
/// The recorder keeps the backend for its lifetime, so repeated start, stop
/// and cancel sequences reuse the same device without reopening a new native
/// capture object. [`AudioRecorder::start`] never leaves a partial session: a
/// permission, configuration, selection or hardware failure returns an error
/// with the recorder still [`RecorderState::Idle`] and the backend reusable.
///
/// Stop, cancel and shutdown join the capture thread to prove the input was
/// released. Call them off the UI thread if the backend can block while it
/// closes the device.
pub struct AudioRecorder<B: MicrophoneCapture> {
    backend: B,
    config: CaptureConfig,
    queue_capacity: usize,
    last_session: u64,
    active: Option<ActiveRecording>,
}

impl<B: MicrophoneCapture> AudioRecorder<B> {
    /// Create a recorder using the canonical 16 kHz mono configuration and
    /// [`DEFAULT_RECORDING_QUEUE`].
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            config: CaptureConfig::CANONICAL,
            queue_capacity: DEFAULT_RECORDING_QUEUE,
            last_session: 0,
            active: None,
        }
    }

    /// Override the capture configuration. Invalid configurations are rejected
    /// by [`Self::start`] without opening the input.
    pub fn with_config(mut self, config: CaptureConfig) -> Self {
        self.config = config;
        self
    }

    /// Override the per-recording frame queue capacity. Zero is rejected by
    /// [`Self::start`].
    pub fn with_queue_capacity(mut self, capacity: usize) -> Self {
        self.queue_capacity = capacity;
        self
    }

    /// The owned microphone backend.
    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Mutable backend access for device refresh or test setup.
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Configured capture format.
    pub const fn config(&self) -> CaptureConfig {
        self.config
    }

    /// Current lifecycle state.
    pub const fn state(&self) -> RecorderState {
        match &self.active {
            Some(active) => RecorderState::Recording {
                session: active.session,
            },
            None => RecorderState::Idle,
        }
    }

    /// Active recording identity, if any.
    pub fn active_session(&self) -> Option<RecordingId> {
        self.active.as_ref().map(|active| active.session)
    }

    /// True while the input is owned by a recording.
    pub const fn is_recording(&self) -> bool {
        self.active.is_some()
    }

    /// Check permission and start one recording on the selected input.
    ///
    /// The recorder allocates the ID only after the backend accepts the
    /// session, so a failed start consumes no ID and leaves no active state.
    pub fn start<P: Permissions>(
        &mut self,
        permissions: &P,
        selection: &InputSelection,
    ) -> Result<Recording, SessionError> {
        if let Some(active) = &self.active {
            return Err(SessionError::AlreadyRecording {
                active: active.session,
            });
        }
        self.config.validate()?;
        let next = self
            .last_session
            .checked_add(1)
            .ok_or(SessionError::SessionIdsExhausted)?;
        let (sink, frames) = capture_queue(self.queue_capacity)?;
        let overflowed = sink.overflow_handle();
        let capture =
            start_capture_selected(permissions, &mut self.backend, selection, self.config, sink)?;
        let session = RecordingId(next);
        self.last_session = next;
        let cancelled = Arc::new(AtomicBool::new(false));
        self.active = Some(ActiveRecording {
            session,
            capture,
            cancelled: cancelled.clone(),
        });
        Ok(Recording {
            session,
            frames,
            overflowed,
            cancelled,
        })
    }

    /// Stop the named recording, wait for the backend to release the input and
    /// return to [`RecorderState::Idle`]. Frames already queued remain readable
    /// through the handle until it is dropped.
    pub fn stop(&mut self, session: RecordingId) -> Result<(), SessionError> {
        self.release(session, false)
    }

    /// Cancel the named recording and release the input. The caller must
    /// discard its handle; queued audio must not be transcribed or delivered.
    pub fn cancel(&mut self, session: RecordingId) -> Result<(), SessionError> {
        self.release(session, true)
    }

    /// Reap an active recording whose capture thread has ended on its own,
    /// whether from a device failure or a finite source. The returned session
    /// is released and the recorder is idle, so the next start can reuse the
    /// backend. The caller's handle still drains buffered frames and then
    /// reports [`SessionError::Ended`].
    ///
    /// This is optional: stop and cancel remain valid until the session is
    /// reaped, and dropping the recorder releases it too.
    pub fn reap_finished(&mut self) -> Option<RecordingId> {
        let active = self.active.take_if(|active| active.capture.is_finished())?;
        active.capture.stop();
        Some(active.session)
    }

    /// Release an active recording regardless of its ID. Used during shutdown
    /// when the caller may no longer track the session. Returns the released ID.
    pub fn shutdown(&mut self) -> Option<RecordingId> {
        let active = self.active.take()?;
        active.cancelled.store(true, Ordering::Release);
        active.capture.stop();
        Some(active.session)
    }

    fn release(&mut self, session: RecordingId, cancel: bool) -> Result<(), SessionError> {
        match self.active.take() {
            Some(active) if active.session == session => {
                if cancel {
                    active.cancelled.store(true, Ordering::Release);
                }
                active.capture.stop();
                Ok(())
            }
            Some(active) => {
                let active_session = active.session;
                self.active = Some(active);
                Err(SessionError::StaleSession {
                    active: Some(active_session),
                    received: session,
                })
            }
            None => Err(SessionError::StaleSession {
                active: None,
                received: session,
            }),
        }
    }
}

impl<B: MicrophoneCapture> Drop for AudioRecorder<B> {
    fn drop(&mut self) {
        // Never leave the microphone open when the owner is destroyed.
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voxa_platform::{Authorization, Permission, Unavailable};

    struct Granted;

    impl Permissions for Granted {
        fn authorization(&self, _: Permission) -> Result<Authorization, Unavailable> {
            Ok(Authorization::Granted)
        }

        fn request_permission(&mut self, _: Permission) -> Result<(), Unavailable> {
            Ok(())
        }
    }

    #[test]
    fn exhausted_session_ids_leave_the_recorder_idle() {
        let mut recorder =
            AudioRecorder::new(crate::TestSignalBackend::new()).with_queue_capacity(4);
        recorder.last_session = u64::MAX;
        assert_eq!(
            recorder
                .start(&Granted, &InputSelection::SystemDefault)
                .err(),
            Some(SessionError::SessionIdsExhausted)
        );
        assert_eq!(recorder.state(), RecorderState::Idle);
        assert_eq!(recorder.active_session(), None);
    }

    #[test]
    fn zero_queue_capacity_fails_without_consuming_a_session_id() {
        let mut recorder =
            AudioRecorder::new(crate::TestSignalBackend::new()).with_queue_capacity(0);
        assert_eq!(
            recorder
                .start(&Granted, &InputSelection::SystemDefault)
                .err(),
            Some(SessionError::Capture(CaptureError::InvalidConfiguration))
        );
        assert_eq!(recorder.state(), RecorderState::Idle);
        // Restoring a valid capacity proves the failed attempt left no state.
        recorder.queue_capacity = 4;
        let recording = recorder
            .start(&Granted, &InputSelection::SystemDefault)
            .expect("retry starts");
        assert_eq!(recording.session().get(), 1);
        recorder.stop(recording.session()).unwrap();
    }

    #[test]
    fn default_recorder_uses_the_canonical_configuration() {
        let recorder = AudioRecorder::new(crate::TestSignalBackend::new());
        assert_eq!(recorder.config(), CaptureConfig::CANONICAL);
        assert_eq!(recorder.state(), RecorderState::Idle);
        assert!(!recorder.is_recording());
    }
}
