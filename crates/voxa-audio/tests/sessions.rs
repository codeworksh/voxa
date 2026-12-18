//! Deterministic coverage for main-process recording ownership and lifecycle.
//!
//! These tests use the test-signal backend, so no microphone is opened and no
//! audio or device metadata is written anywhere.

use std::{
    thread,
    time::{Duration, Instant},
};
use voxa_audio::{
    AudioRecorder, CaptureError, InputDevice, InputDeviceId, InputSelection, RecorderState,
    SessionError, TestSignalBackend,
};
use voxa_platform::{Authorization, Permission, Permissions, Unavailable};

#[derive(Clone, Copy)]
struct PermissionAdapter {
    status: Result<Authorization, Unavailable>,
}

impl Default for PermissionAdapter {
    fn default() -> Self {
        Self {
            status: Ok(Authorization::Granted),
        }
    }
}

impl Permissions for PermissionAdapter {
    fn authorization(&self, _: Permission) -> Result<Authorization, Unavailable> {
        self.status
    }

    fn request_permission(&mut self, _: Permission) -> Result<(), Unavailable> {
        Ok(())
    }
}

fn continuous_recorder(capacity: usize) -> AudioRecorder<TestSignalBackend> {
    AudioRecorder::new(TestSignalBackend::new().continuous()).with_queue_capacity(capacity)
}

fn receive(recording: &voxa_audio::Recording) -> voxa_audio::CaptureFrame {
    recording
        .recv_timeout(Duration::from_secs(1))
        .expect("test signal delivers a frame")
}

#[test]
fn repeated_start_and_stop_reuses_the_backend_and_closes_each_stream() {
    let granted = PermissionAdapter::default();
    let mut recorder = continuous_recorder(8);
    let mut sessions = Vec::new();

    for _ in 0..32 {
        let recording = recorder
            .start(&granted, &InputSelection::SystemDefault)
            .expect("start succeeds after the previous stop");
        sessions.push(recording.session());
        assert!(recorder.is_recording());
        assert_eq!(
            recorder.state(),
            RecorderState::Recording {
                session: recording.session()
            }
        );
        assert_eq!(recorder.active_session(), Some(recording.session()));

        // Every session starts its own sequence at zero; no frame leaks from
        // the previous recording.
        assert_eq!(receive(&recording).sequence, 0);

        recorder
            .stop(recording.session())
            .expect("stop releases the input");
        assert_eq!(recorder.state(), RecorderState::Idle);
        assert_eq!(recorder.active_session(), None);

        recording.discard();
        assert_eq!(
            recording.try_recv(),
            Err(SessionError::Ended {
                session: recording.session()
            })
        );
    }

    assert!(sessions.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(sessions.len(), 32);
}

#[test]
fn repeated_cancel_releases_the_input_and_old_handles_cannot_see_new_audio() {
    let granted = PermissionAdapter::default();
    let mut recorder = continuous_recorder(8);

    for _ in 0..16 {
        let cancelled = recorder
            .start(&granted, &InputSelection::SystemDefault)
            .expect("first start succeeds");
        assert_eq!(receive(&cancelled).sequence, 0);
        recorder
            .cancel(cancelled.session())
            .expect("cancel releases the input");
        assert_eq!(recorder.state(), RecorderState::Idle);

        // A newer session may run while the caller still holds the cancelled
        // handle. The old queue is closed and never receives new frames.
        let current = recorder
            .start(&granted, &InputSelection::SystemDefault)
            .expect("start after cancel succeeds");
        assert!(current.session() > cancelled.session());

        cancelled.discard();
        assert_eq!(
            cancelled.try_recv(),
            Err(SessionError::Ended {
                session: cancelled.session()
            })
        );
        assert_eq!(receive(&current).sequence, 0);

        recorder.stop(current.session()).unwrap();
    }
}

#[test]
fn stale_stop_or_cancel_cannot_release_a_newer_session() {
    let granted = PermissionAdapter::default();
    let mut recorder = continuous_recorder(8);

    let first = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .unwrap();
    recorder.stop(first.session()).unwrap();

    let second = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .unwrap();
    let stale = SessionError::StaleSession {
        active: Some(second.session()),
        received: first.session(),
    };
    assert_eq!(recorder.stop(first.session()), Err(stale));
    assert_eq!(recorder.cancel(first.session()), Err(stale));
    assert_eq!(recorder.active_session(), Some(second.session()));
    assert_eq!(receive(&second).sequence, 0);

    recorder.stop(second.session()).unwrap();
    assert_eq!(
        recorder.stop(second.session()),
        Err(SessionError::StaleSession {
            active: None,
            received: second.session()
        })
    );
}

#[test]
fn a_second_start_is_rejected_without_disturbing_the_active_session() {
    let granted = PermissionAdapter::default();
    let mut recorder = continuous_recorder(8);

    let active = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .unwrap();
    assert_eq!(
        recorder
            .start(&granted, &InputSelection::SystemDefault)
            .err(),
        Some(SessionError::AlreadyRecording {
            active: active.session()
        })
    );
    assert_eq!(recorder.active_session(), Some(active.session()));
    assert_eq!(receive(&active).sequence, 0);
    recorder.stop(active.session()).unwrap();
}

#[test]
fn denied_permission_leaves_no_session_and_does_not_consume_an_id() {
    let mut recorder = continuous_recorder(8);
    let denied = PermissionAdapter {
        status: Ok(Authorization::Denied),
    };
    assert_eq!(
        recorder
            .start(&denied, &InputSelection::SystemDefault)
            .err(),
        Some(SessionError::Capture(CaptureError::PermissionDenied))
    );
    assert_eq!(recorder.state(), RecorderState::Idle);
    assert_eq!(recorder.active_session(), None);

    // The failed attempt did not advance the ID counter, and the backend was
    // not left marked as running.
    let granted = PermissionAdapter::default();
    let recording = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .expect("granted retry starts");
    assert_eq!(recording.session().get(), 1);
    assert_eq!(receive(&recording).sequence, 0);
    recorder.stop(recording.session()).unwrap();
}

#[test]
fn unavailable_hardware_fails_without_leaving_the_input_owned() {
    let granted = PermissionAdapter::default();
    let mut backend = TestSignalBackend::new().with_frames(1);
    backend.set_available(false);
    let mut recorder = AudioRecorder::new(backend).with_queue_capacity(4);

    assert_eq!(
        recorder
            .start(&granted, &InputSelection::SystemDefault)
            .err(),
        Some(SessionError::Capture(CaptureError::HardwareUnavailable))
    );
    assert_eq!(recorder.state(), RecorderState::Idle);

    // A recovered device can be used by the same recorder, proving the failed
    // start released every guard and partial resource.
    recorder.backend_mut().set_available(true);
    let recording = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .expect("recovered hardware starts");
    assert_eq!(receive(&recording).sequence, 0);
    recorder.stop(recording.session()).unwrap();
}

#[test]
fn invalid_configuration_fails_without_opening_the_input() {
    let granted = PermissionAdapter::default();
    let mut recorder =
        AudioRecorder::new(TestSignalBackend::new()).with_config(voxa_audio::CaptureConfig {
            sample_rate_hz: 0,
            ..voxa_audio::CaptureConfig::CANONICAL
        });
    assert_eq!(
        recorder
            .start(&granted, &InputSelection::SystemDefault)
            .err(),
        Some(SessionError::Capture(CaptureError::InvalidConfiguration))
    );
    assert_eq!(recorder.state(), RecorderState::Idle);

    recorder = recorder.with_config(voxa_audio::CaptureConfig::CANONICAL);
    let recording = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .expect("valid configuration starts");
    recorder.stop(recording.session()).unwrap();
}

#[test]
fn explicit_disconnected_device_fails_without_fallback_and_can_be_retried() {
    let device = InputDevice::new(
        InputDeviceId::new("test-usb-microphone").unwrap(),
        "Test USB Microphone",
    )
    .unwrap();
    let selection = InputSelection::Device(device.id().clone());
    let granted = PermissionAdapter::default();
    let mut recorder = AudioRecorder::new(
        TestSignalBackend::new()
            .with_frames(1)
            .with_devices([device.clone()]),
    )
    .with_queue_capacity(4);

    let recording = recorder
        .start(&granted, &selection)
        .expect("connected device starts");
    recorder.stop(recording.session()).unwrap();

    recorder.backend_mut().disconnect_device(device.id());
    assert_eq!(
        recorder.start(&granted, &selection).err(),
        Some(SessionError::Capture(
            CaptureError::SelectedDeviceUnavailable
        ))
    );
    assert_eq!(recorder.state(), RecorderState::Idle);

    recorder.backend_mut().connect_device(device.clone());
    let recording = recorder
        .start(&granted, &selection)
        .expect("reconnected device starts");
    recorder.stop(recording.session()).unwrap();
}

#[test]
fn a_finite_source_ending_is_reported_and_can_still_be_stopped() {
    let granted = PermissionAdapter::default();
    let mut recorder =
        AudioRecorder::new(TestSignalBackend::new().with_frames(1)).with_queue_capacity(4);
    let recording = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .unwrap();

    assert_eq!(receive(&recording).sequence, 0);
    assert_eq!(
        recording.recv_timeout(Duration::from_secs(1)),
        Err(SessionError::Ended {
            session: recording.session()
        })
    );
    // The recorder still owns the (finished) session until the caller stops
    // it, and stopping is idempotent from the caller's perspective.
    assert!(recorder.is_recording());
    recorder.stop(recording.session()).unwrap();
    assert_eq!(recorder.state(), RecorderState::Idle);
}

#[test]
fn a_finished_capture_can_be_reaped_and_the_backend_reused() {
    let granted = PermissionAdapter::default();
    let mut recorder =
        AudioRecorder::new(TestSignalBackend::new().with_frames(1)).with_queue_capacity(4);
    let recording = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .unwrap();
    assert_eq!(receive(&recording).sequence, 0);

    // Wait for the finite source thread to exit on its own. The recorder
    // keeps the session tracked until it is reaped or explicitly stopped.
    let deadline = Instant::now() + Duration::from_secs(2);
    let reaped = loop {
        if let Some(session) = recorder.reap_finished() {
            break session;
        }
        assert!(
            Instant::now() < deadline,
            "capture thread must finish and be reapable"
        );
        thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(reaped, recording.session());
    assert_eq!(recorder.state(), RecorderState::Idle);
    assert_eq!(recorder.reap_finished(), None);

    // The handle drains buffered frames and then reports the closed stream.
    recording.discard();
    assert_eq!(
        recording.try_recv(),
        Err(SessionError::Ended {
            session: recording.session()
        })
    );

    // Reaping released the backend guard, so a new session starts cleanly.
    let next = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .expect("backend can be reused after reap");
    assert_eq!(next.session().get(), 2);
    assert_eq!(receive(&next).sequence, 0);
    recorder.stop(next.session()).unwrap();
}

#[test]
fn shutdown_releases_an_active_session_and_is_idempotent() {
    let granted = PermissionAdapter::default();
    let mut recorder = continuous_recorder(8);
    let recording = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .unwrap();
    assert_eq!(receive(&recording).sequence, 0);

    assert_eq!(recorder.shutdown(), Some(recording.session()));
    assert_eq!(recorder.state(), RecorderState::Idle);
    assert_eq!(recorder.shutdown(), None);

    recording.discard();
    assert_eq!(
        recording.try_recv(),
        Err(SessionError::Ended {
            session: recording.session()
        })
    );
}

#[test]
fn dropping_the_recorder_stops_the_session_and_releases_the_input() {
    let granted = PermissionAdapter::default();
    let mut recorder = continuous_recorder(8);
    let recording = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .unwrap();
    assert_eq!(receive(&recording).sequence, 0);

    drop(recorder);

    // Drop joined the capture thread, so no new frames can arrive and the
    // handle observes a closed stream.
    recording.discard();
    assert_eq!(
        recording.try_recv(),
        Err(SessionError::Ended {
            session: recording.session()
        })
    );
}

#[test]
fn per_session_overflow_is_reported_and_survives_release() {
    let granted = PermissionAdapter::default();
    let mut recorder = continuous_recorder(1);
    let recording = recorder
        .start(&granted, &InputSelection::SystemDefault)
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(2);
    while recording.overflowed() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        recording.overflowed() > 0,
        "bounded queue must report dropped frames"
    );

    recorder.cancel(recording.session()).unwrap();
    // The shared counter stays readable after the input is released so the
    // caller can report loss instead of delivering incomplete audio.
    assert!(recording.overflowed() > 0);
}

#[test]
fn cancel_and_shutdown_hide_queued_audio_but_stop_preserves_it() {
    for action in ["cancel", "shutdown", "stop"] {
        let mut recorder = continuous_recorder(1);
        let recording = recorder
            .start(
                &PermissionAdapter::default(),
                &InputSelection::SystemDefault,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while recording.overflowed() == 0 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(2));
        }
        let session = recording.session();
        match action {
            "cancel" => recorder.cancel(session).unwrap(),
            "shutdown" => assert_eq!(recorder.shutdown(), Some(session)),
            _ => {
                recorder.stop(session).unwrap();
                assert_eq!(receive(&recording).sequence, 0);
            }
        }
        assert!(matches!(
            recording.try_recv(),
            Err(SessionError::Ended { .. })
        ));
    }
}

#[test]
fn stopping_interrupts_a_long_interval_between_callbacks() {
    let mut recorder = AudioRecorder::new(
        TestSignalBackend::new()
            .continuous()
            .with_interval(Duration::from_secs(3)),
    );
    let recording = recorder
        .start(
            &PermissionAdapter::default(),
            &InputSelection::SystemDefault,
        )
        .unwrap();
    receive(&recording);
    let start = Instant::now();
    recorder.cancel(recording.session()).unwrap();
    assert!(start.elapsed() < Duration::from_secs(1));
}
