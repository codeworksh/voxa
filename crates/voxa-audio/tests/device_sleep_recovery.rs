//! Integration tests for GitHub issue #129:
//! microphone switching, unplugging/reconnecting, and system suspend/resume
//! both while idle and while actively recording.
//!
//! Covers the full 2x3 matrix across `InputSelector`, `TestSignalBackend`,
//! `AudioRecorder`, `RecoveryAudioStore`, `RecoveryWorkflow`, `AppState`,
//! `SnapshotPublisher` and `TriggerController` using deterministic synthetic
//! PCM and private temporary roots (no microphone hardware, real models or
//! network access).

use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::pin,
    sync::atomic::{AtomicU64, Ordering},
    task::{Context, Poll, Waker},
    thread,
    time::{Duration, Instant},
};
use voxa_audio::{
    AudioRecorder, CaptureError, InputDevice, InputDeviceId, InputSelection, InputSelectionStatus,
    InputSelector, RecorderState, Recording, RecoveryAudioStore, RetentionPolicy, SessionError,
    TestInputDevices, TestSignalBackend,
};
use voxa_core::{
    AppCommand, AppError, AppEvent, AppState, AttemptEvent, AttemptId, AttemptRequest,
    BackendError, CommandOutcome, InputChange, RecordingState, RecoveryOutcome, RecoveryWorkflow,
    RetryPolicy, SessionId, TranscriptionBackend,
    preview::Preview,
    snapshot::{SnapshotPublisher, UiSnapshot},
    trigger::{TriggerAction, TriggerConfig, TriggerController},
};
use voxa_platform::{Authorization, Permission, Permissions, Unavailable};

#[derive(Clone, Copy)]
struct GrantedPermissions;

impl Permissions for GrantedPermissions {
    fn authorization(&self, _: Permission) -> Result<Authorization, Unavailable> {
        Ok(Authorization::Granted)
    }

    fn request_permission(&mut self, _: Permission) -> Result<(), Unavailable> {
        Ok(())
    }
}

fn device(id: &str, name: &str) -> InputDevice {
    InputDevice::new(InputDeviceId::new(id).unwrap(), name).unwrap()
}

fn ready<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("expected an immediate snapshot"),
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "voxa-device-sleep-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create private test temp root");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn entry_count(&self) -> usize {
        fs::read_dir(&self.path)
            .map(|entries| entries.count())
            .unwrap_or(0)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Default)]
struct MockTranscriptionBackend {
    started: Vec<AttemptRequest>,
    audio_samples: Vec<(AttemptId, usize)>,
    ended: Vec<AttemptId>,
    cancelled: Vec<SessionId>,
}

impl TranscriptionBackend for MockTranscriptionBackend {
    fn begin_attempt(&mut self, request: AttemptRequest) -> Result<(), BackendError> {
        self.started.push(request);
        Ok(())
    }

    fn send_audio(&mut self, attempt: AttemptId, samples: &[i16]) -> Result<(), BackendError> {
        self.audio_samples.push((attempt, samples.len()));
        Ok(())
    }

    fn end_audio(&mut self, attempt: AttemptId) -> Result<(), BackendError> {
        self.ended.push(attempt);
        Ok(())
    }

    fn cancel_session(&mut self, session: SessionId) {
        self.cancelled.push(session);
    }
}

fn receive_frame(recording: &Recording) -> voxa_audio::CaptureFrame {
    recording
        .recv_timeout(Duration::from_secs(1))
        .expect("capture delivers a frame")
}

fn wait_until_stream_ends(recording: &Recording) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match recording.recv_timeout(Duration::from_millis(50)) {
            Ok(_) => {
                assert!(
                    Instant::now() < deadline,
                    "interrupted capture stream did not close in time"
                );
            }
            Err(SessionError::Ended { session }) => {
                assert_eq!(session, recording.session());
                return;
            }
            Err(SessionError::Capture(CaptureError::Timeout)) => {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for interrupted capture stream to close"
                );
            }
            Err(other) => panic!("unexpected stream error: {other:?}"),
        }
    }
}

fn reap_within_timeout(recorder: &mut AudioRecorder<TestSignalBackend>) -> voxa_audio::RecordingId {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(session) = recorder.reap_finished() {
            return session;
        }
        assert!(
            Instant::now() < deadline,
            "finished capture thread was not reaped in time"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// 1. Microphone switching while idle
// ---------------------------------------------------------------------------

#[test]
fn mic_switch_while_idle_uses_newly_selected_mic_on_next_recording() {
    let builtin = device("builtin", "Built-in Microphone");
    let usb_a = device("usb-a", "Studio USB A");
    let usb_b = device("usb-b", "Desk Headset B");

    let mut provider = TestInputDevices::new([builtin.clone(), usb_a.clone(), usb_b.clone()]);
    let mut selector = InputSelector::default();
    selector.refresh(&mut provider).unwrap();

    let mut recorder = AudioRecorder::new(TestSignalBackend::new().continuous().with_devices([
        builtin.clone(),
        usb_a.clone(),
        usb_b.clone(),
    ]))
    .with_queue_capacity(8);

    // Start on usb-a while idle, record, stop cleanly.
    selector
        .select(InputSelection::Device(usb_a.id().clone()))
        .unwrap();
    assert_eq!(selector.status(), InputSelectionStatus::Available);

    let first = recorder
        .start(&GrantedPermissions, selector.selection())
        .expect("recording on usb-a starts");
    assert_eq!(
        recorder.backend().last_selection(),
        Some(&InputSelection::Device(usb_a.id().clone()))
    );
    assert_eq!(receive_frame(&first).sequence, 0);
    recorder.stop(first.session()).unwrap();
    assert_eq!(recorder.state(), RecorderState::Idle);

    // Switch microphone while idle to usb-b.
    selector
        .select(InputSelection::Device(usb_b.id().clone()))
        .unwrap();
    assert_eq!(selector.selected_device(), Some(&usb_b));
    assert_eq!(selector.status(), InputSelectionStatus::Available);
    assert_eq!(recorder.state(), RecorderState::Idle);

    // Next recording opens usb-b with fresh sequence 0.
    let second = recorder
        .start(&GrantedPermissions, selector.selection())
        .expect("recording on usb-b starts");
    assert!(second.session() > first.session());
    assert_eq!(
        recorder.backend().last_selection(),
        Some(&InputSelection::Device(usb_b.id().clone()))
    );
    assert_eq!(receive_frame(&second).sequence, 0);
    recorder.stop(second.session()).unwrap();
    assert_eq!(recorder.state(), RecorderState::Idle);

    // Switching back to SystemDefault while idle also works cleanly.
    selector.select(InputSelection::SystemDefault).unwrap();
    let third = recorder
        .start(&GrantedPermissions, selector.selection())
        .expect("recording on system default starts");
    assert_eq!(
        recorder.backend().last_selection(),
        Some(&InputSelection::SystemDefault)
    );
    assert_eq!(receive_frame(&third).sequence, 0);
    recorder.stop(third.session()).unwrap();
    assert_eq!(recorder.state(), RecorderState::Idle);
}

// ---------------------------------------------------------------------------
// 2. Microphone switching while recording
// ---------------------------------------------------------------------------

#[test]
fn mic_switch_while_recording_does_not_corrupt_active_session_and_applies_to_next() {
    let usb_a = device("usb-a", "Studio USB A");
    let usb_b = device("usb-b", "Desk Headset B");

    let mut provider = TestInputDevices::new([usb_a.clone(), usb_b.clone()]);
    let mut selector = InputSelector::new(InputSelection::Device(usb_a.id().clone()));
    selector.refresh(&mut provider).unwrap();

    let mut recorder = AudioRecorder::new(
        TestSignalBackend::new()
            .continuous()
            .with_devices([usb_a.clone(), usb_b.clone()]),
    )
    .with_queue_capacity(8);
    let mut state = AppState::default();
    let publisher = SnapshotPublisher::new(&state);
    let mut view = publisher.subscribe();
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Idle
    );

    // Begin recording on usb-a.
    let CommandOutcome::RecordingStarted(core_session_1) =
        state.apply_command(AppCommand::StartRecording).unwrap()
    else {
        panic!("expected recording start");
    };
    let rec_1 = recorder
        .start(&GrantedPermissions, selector.selection())
        .unwrap();
    state
        .accept_event(AppEvent::RecordingStarted(core_session_1))
        .unwrap();
    publisher.publish(&state);
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Recording {
            session: core_session_1
        }
    );
    let f0 = receive_frame(&rec_1);
    assert_eq!(f0.sequence, 0);

    // Switch selector to usb-b while recording is active.
    selector
        .select(InputSelection::Device(usb_b.id().clone()))
        .unwrap();
    assert!(
        state
            .accept_event(AppEvent::InputChanged(InputChange::DefaultChanged))
            .is_some()
    );

    // Attempting to start a new capture on usb-b while usb-a is active is
    // rejected explicitly without disturbing the active recording.
    assert_eq!(
        recorder
            .start(&GrantedPermissions, selector.selection())
            .err(),
        Some(SessionError::AlreadyRecording {
            active: rec_1.session()
        })
    );
    assert_eq!(
        recorder.backend().last_selection(),
        Some(&InputSelection::Device(usb_a.id().clone()))
    );

    // Unplugging the *unrelated* usb-b while usb-a is recording must not
    // interrupt the active usb-a stream.
    assert!(recorder.backend_mut().disconnect_device(usb_b.id()));
    let f1 = receive_frame(&rec_1);
    assert_eq!(f1.sequence, 1);
    assert!(recorder.is_recording());

    // Reconnect usb-b so it is ready for the next recording, then finish rec_1.
    recorder.backend_mut().connect_device(usb_b.clone());
    recorder.stop(rec_1.session()).unwrap();
    assert_eq!(recorder.state(), RecorderState::Idle);
    state
        .apply_command(AppCommand::StopRecording(core_session_1))
        .unwrap();
    state
        .accept_event(AppEvent::CaptureFinalized(core_session_1))
        .unwrap();
    state
        .accept_event(AppEvent::Completed {
            session: core_session_1,
            text: "first session".into(),
        })
        .unwrap();
    state
        .accept_event(AppEvent::Delivered(core_session_1))
        .unwrap();
    publisher.publish(&state);
    let idle_snap = ready(view.changed()).unwrap();
    assert_eq!(idle_snap.recording, RecordingState::Idle);
    assert_eq!(idle_snap.error, None);

    // Next recording uses the newly selected usb-b cleanly.
    let CommandOutcome::RecordingStarted(core_session_2) =
        state.apply_command(AppCommand::StartRecording).unwrap()
    else {
        panic!("expected second recording start");
    };
    let rec_2 = recorder
        .start(&GrantedPermissions, selector.selection())
        .unwrap();
    assert_eq!(
        recorder.backend().last_selection(),
        Some(&InputSelection::Device(usb_b.id().clone()))
    );
    assert_eq!(receive_frame(&rec_2).sequence, 0);
    recorder.stop(rec_2.session()).unwrap();
    state
        .apply_command(AppCommand::CancelRecording(core_session_2))
        .unwrap();
    assert_eq!(recorder.state(), RecorderState::Idle);
    assert_eq!(state.recording(), RecordingState::Idle);
}

// ---------------------------------------------------------------------------
// 3. Microphone unplug while idle
// ---------------------------------------------------------------------------

#[test]
fn mic_unplug_while_idle_preserves_selection_fails_explicitly_and_recovers_on_reconnect_or_switch()
{
    let builtin = device("builtin", "Built-in Microphone");
    let usb = device("usb-mic", "Studio USB");

    let mut provider = TestInputDevices::new([builtin.clone(), usb.clone()]);
    let mut selector = InputSelector::new(InputSelection::Device(usb.id().clone()));
    selector.refresh(&mut provider).unwrap();

    let mut recorder = AudioRecorder::new(
        TestSignalBackend::new()
            .continuous()
            .with_devices([builtin.clone(), usb.clone()]),
    )
    .with_queue_capacity(8);

    // Unplug usb while idle.
    assert!(provider.disconnect(usb.id()));
    assert!(recorder.backend_mut().disconnect_device(usb.id()));
    selector.refresh(&mut provider).unwrap();

    // Selection is preserved as disconnected, never silently falls back.
    assert_eq!(
        selector.selection(),
        &InputSelection::Device(usb.id().clone())
    );
    assert_eq!(selector.status(), InputSelectionStatus::Disconnected);
    assert_eq!(
        selector.validate_selection(),
        Err(CaptureError::SelectedDeviceUnavailable)
    );

    // Attempting to record fails explicitly and keeps recorder idle without
    // consuming a session ID.
    assert_eq!(
        recorder
            .start(&GrantedPermissions, selector.selection())
            .err(),
        Some(SessionError::Capture(
            CaptureError::SelectedDeviceUnavailable
        ))
    );
    assert_eq!(recorder.state(), RecorderState::Idle);
    assert_eq!(recorder.active_session(), None);

    // Recovery path A: reconnect the same USB mic.
    provider.connect(usb.clone());
    recorder.backend_mut().connect_device(usb.clone());
    selector.refresh(&mut provider).unwrap();
    assert_eq!(selector.status(), InputSelectionStatus::Available);

    let rec_reconnected = recorder
        .start(&GrantedPermissions, selector.selection())
        .expect("recording succeeds after reconnect");
    assert_eq!(rec_reconnected.session().get(), 1);
    assert_eq!(
        recorder.backend().last_selection(),
        Some(&InputSelection::Device(usb.id().clone()))
    );
    assert_eq!(receive_frame(&rec_reconnected).sequence, 0);
    recorder.stop(rec_reconnected.session()).unwrap();

    // Unplug again, then take recovery path B: switch to built-in mic.
    assert!(provider.disconnect(usb.id()));
    assert!(recorder.backend_mut().disconnect_device(usb.id()));
    selector.refresh(&mut provider).unwrap();
    assert_eq!(selector.status(), InputSelectionStatus::Disconnected);

    selector
        .select(InputSelection::Device(builtin.id().clone()))
        .unwrap();
    assert_eq!(selector.status(), InputSelectionStatus::Available);

    let rec_switched = recorder
        .start(&GrantedPermissions, selector.selection())
        .expect("recording succeeds after switching to available mic");
    assert_eq!(rec_switched.session().get(), 2);
    assert_eq!(
        recorder.backend().last_selection(),
        Some(&InputSelection::Device(builtin.id().clone()))
    );
    assert_eq!(receive_frame(&rec_switched).sequence, 0);
    recorder.stop(rec_switched.session()).unwrap();
    assert_eq!(recorder.state(), RecorderState::Idle);
}

// ---------------------------------------------------------------------------
// 4. Microphone unplug while recording
// ---------------------------------------------------------------------------

#[test]
fn mic_unplug_while_recording_interrupts_explicitly_never_pastes_partial_and_recovers() {
    let builtin = device("builtin", "Built-in Microphone");
    let usb = device("usb-mic", "Studio USB");

    let mut provider = TestInputDevices::new([builtin.clone(), usb.clone()]);
    let mut selector = InputSelector::new(InputSelection::Device(usb.id().clone()));
    selector.refresh(&mut provider).unwrap();

    let mut recorder = AudioRecorder::new(
        TestSignalBackend::new()
            .continuous()
            .with_devices([builtin.clone(), usb.clone()]),
    )
    .with_queue_capacity(8);

    let temp_root = TempRoot::new("unplug-recording");
    let store = RecoveryAudioStore::new(temp_root.path(), RetentionPolicy::default());
    let mut workflow = RecoveryWorkflow::new(store, RetryPolicy::new(2));
    let mut backend = MockTranscriptionBackend::default();
    let mut state = AppState::default();
    state
        .apply_command(AppCommand::SetLiveTranscription(true))
        .unwrap();
    let publisher = SnapshotPublisher::new(&state);
    let mut view = publisher.subscribe();
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Idle
    );

    // Start recording on USB mic and stream a few frames into retained audio.
    let CommandOutcome::RecordingStarted(session_1) = workflow
        .apply_command(&mut state, AppCommand::StartRecording, &mut backend)
        .unwrap()
    else {
        panic!("expected start");
    };
    let rec_1 = recorder
        .start(&GrantedPermissions, selector.selection())
        .unwrap();
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::RecordingStarted(session_1),
            &mut backend
        ),
        RecoveryOutcome::Accepted
    );
    publisher.publish(&state);
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Recording { session: session_1 }
    );

    let RecoveryOutcome::AttemptStarted {
        attempt: attempt_1, ..
    } = workflow.start_attempt(&mut state, session_1, &mut backend)
    else {
        panic!("expected attempt start");
    };

    for expected_seq in 0..3 {
        let frame = receive_frame(&rec_1);
        assert_eq!(frame.sequence, expected_seq);
        assert_eq!(
            workflow.append_audio(&mut state, session_1, frame.samples(), &mut backend),
            RecoveryOutcome::Accepted
        );
    }
    assert!(
        temp_root.entry_count() > 0,
        "retained audio file exists while recording"
    );

    // A provisional preview was visible before unplug.
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Partial {
                attempt: attempt_1,
                session: session_1,
                sequence: 1,
                text: "partial before unplug".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Preview
    );
    assert!(matches!(workflow.preview(), Preview::Text(_)));

    // Hot-unplug the active USB microphone mid-recording!
    assert!(provider.disconnect(usb.id()));
    assert!(recorder.backend_mut().disconnect_device(usb.id()));
    selector.refresh(&mut provider).unwrap();
    assert_eq!(selector.status(), InputSelectionStatus::Disconnected);

    // The live capture stream closes immediately because the active device vanished.
    wait_until_stream_ends(&rec_1);
    let reaped = reap_within_timeout(&mut recorder);
    assert_eq!(reaped, rec_1.session());
    assert_eq!(recorder.state(), RecorderState::Idle);

    // Core handles the interrupted recording explicitly with CaptureFailed.
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::InputChanged(InputChange::Disconnected),
            &mut backend,
        ),
        RecoveryOutcome::Accepted
    );
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::Failed {
                session: session_1,
                error: AppError::CaptureFailed,
            },
            &mut backend,
        ),
        RecoveryOutcome::Accepted
    );
    publisher.publish(&state);

    // Indicator returns to Idle with explicit error (never stuck), preview is
    // cleared, pending delivery is empty, retained audio is cleaned up on disk.
    let failed_snap = ready(view.changed()).unwrap();
    assert_eq!(
        failed_snap,
        UiSnapshot {
            recording: RecordingState::Idle,
            error: Some(AppError::CaptureFailed),
            ..failed_snap
        }
    );
    assert_eq!(workflow.preview(), Preview::Empty);
    assert!(workflow.pending_delivery().is_none());
    assert_eq!(backend.cancelled, vec![session_1]);
    assert_eq!(
        temp_root.entry_count(),
        0,
        "retained audio for interrupted session must be cleaned up"
    );

    // Late final from the interrupted attempt must NEVER be accepted or pasted.
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Final {
                attempt: attempt_1,
                session: session_1,
                text: "interrupted partial must never paste".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Rejected
    );
    assert!(workflow.pending_delivery().is_none());
    assert_eq!(state.recording(), RecordingState::Idle);

    // Reconnect USB mic and verify the very next recording succeeds end-to-end.
    provider.connect(usb.clone());
    recorder.backend_mut().connect_device(usb.clone());
    selector.refresh(&mut provider).unwrap();
    assert_eq!(selector.status(), InputSelectionStatus::Available);

    let CommandOutcome::RecordingStarted(session_2) = workflow
        .apply_command(&mut state, AppCommand::StartRecording, &mut backend)
        .unwrap()
    else {
        panic!("expected second start");
    };
    assert!(session_2 > session_1);
    let rec_2 = recorder
        .start(&GrantedPermissions, selector.selection())
        .expect("next recording starts cleanly after reconnect");
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::RecordingStarted(session_2),
            &mut backend
        ),
        RecoveryOutcome::Accepted
    );
    let RecoveryOutcome::AttemptStarted {
        attempt: attempt_2, ..
    } = workflow.start_attempt(&mut state, session_2, &mut backend)
    else {
        panic!("expected second attempt");
    };
    let frame = receive_frame(&rec_2);
    assert_eq!(frame.sequence, 0);
    assert_eq!(
        workflow.append_audio(&mut state, session_2, frame.samples(), &mut backend),
        RecoveryOutcome::Accepted
    );
    recorder.stop(rec_2.session()).unwrap();
    workflow
        .apply_command(
            &mut state,
            AppCommand::StopRecording(session_2),
            &mut backend,
        )
        .unwrap();
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::CaptureFinalized(session_2),
            &mut backend
        ),
        RecoveryOutcome::Accepted
    );
    let RecoveryOutcome::Deliver(pending) = workflow.accept_attempt_event(
        &mut state,
        AttemptEvent::Final {
            attempt: attempt_2,
            session: session_2,
            text: "clean post-reconnect dictation".into(),
        },
        &mut backend,
    ) else {
        panic!("expected single delivery");
    };
    assert_eq!(pending.text(), "clean post-reconnect dictation");
    assert!(workflow.confirm_delivery(&mut state, session_2));
    publisher.publish(&state);
    let final_snap = ready(view.changed()).unwrap();
    assert_eq!(final_snap.recording, RecordingState::Idle);
    assert_eq!(final_snap.error, None);
    assert_eq!(temp_root.entry_count(), 0);
}

// ---------------------------------------------------------------------------
// 5. System suspend & resume while idle
// ---------------------------------------------------------------------------

#[test]
fn system_suspend_and_resume_while_idle_prevents_spurious_recording_and_recovers() {
    let mut recorder =
        AudioRecorder::new(TestSignalBackend::new().continuous()).with_queue_capacity(8);
    let mut state = AppState::default();
    let publisher = SnapshotPublisher::new(&state);
    let mut view = publisher.subscribe();
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Idle
    );

    // User presses push-to-talk right before the lid closes (hold timer armed,
    // recording not yet started).
    let mut trigger = TriggerController::new(TriggerConfig::hold());
    assert!(
        trigger
            .handle(TriggerAction::Press, Duration::from_millis(100), &mut state)
            .is_empty()
    );
    assert!(trigger.is_pressed());
    assert!(trigger.next_deadline().is_some());

    // System suspends while idle: hardware goes unavailable and trigger state
    // resets so the lost key-up and elapsed sleep time cannot fire a start.
    recorder.backend_mut().set_available(false);
    trigger.reset();
    assert_eq!(recorder.shutdown(), None);
    assert_eq!(recorder.state(), RecorderState::Idle);
    assert_eq!(state.recording(), RecordingState::Idle);

    // Attempting to start capture while suspended fails explicitly.
    assert_eq!(
        recorder
            .start(&GrantedPermissions, &InputSelection::SystemDefault)
            .err(),
        Some(SessionError::Capture(CaptureError::HardwareUnavailable))
    );
    assert_eq!(recorder.state(), RecorderState::Idle);

    // System resumes 10 minutes later.
    let after_resume = Duration::from_secs(600);
    recorder.backend_mut().set_available(true);
    assert!(trigger.tick(after_resume, &mut state).is_empty());
    assert!(
        trigger
            .handle(TriggerAction::Release, after_resume, &mut state)
            .is_empty()
    );
    assert_eq!(state.recording(), RecordingState::Idle);
    assert_eq!(recorder.state(), RecorderState::Idle);

    // Next push-to-talk recording after resume works cleanly.
    let press_at = after_resume + Duration::from_millis(10);
    assert!(
        trigger
            .handle(TriggerAction::Press, press_at, &mut state)
            .is_empty()
    );
    let hold_at = trigger.next_deadline().unwrap();
    let started = trigger.tick(hold_at, &mut state);
    assert_eq!(started.len(), 1);
    let Ok(CommandOutcome::RecordingStarted(session)) = started[0].result else {
        panic!("expected recording start after resume");
    };
    let rec = recorder
        .start(&GrantedPermissions, &InputSelection::SystemDefault)
        .expect("capture starts cleanly after resume");
    state
        .accept_event(AppEvent::RecordingStarted(session))
        .unwrap();
    publisher.publish(&state);
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Recording { session }
    );
    assert_eq!(receive_frame(&rec).sequence, 0);

    // Release stops cleanly and returns to idle.
    let stopped = trigger.handle(
        TriggerAction::Release,
        hold_at + Duration::from_millis(200),
        &mut state,
    );
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].result, Ok(CommandOutcome::Finalizing(session)));
    recorder.stop(rec.session()).unwrap();
    state
        .accept_event(AppEvent::CaptureFinalized(session))
        .unwrap();
    state
        .accept_event(AppEvent::Completed {
            session,
            text: "post-resume idle".into(),
        })
        .unwrap();
    state.accept_event(AppEvent::Delivered(session)).unwrap();
    publisher.publish(&state);
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Idle
    );
    assert_eq!(recorder.state(), RecorderState::Idle);
}

// ---------------------------------------------------------------------------
// 6. System suspend & resume while recording
// ---------------------------------------------------------------------------

#[test]
fn system_suspend_and_resume_while_recording_releases_resources_discards_late_frames_and_recovers()
{
    let mut recorder =
        AudioRecorder::new(TestSignalBackend::new().continuous()).with_queue_capacity(8);
    let temp_root = TempRoot::new("suspend-recording");
    let store = RecoveryAudioStore::new(temp_root.path(), RetentionPolicy::default());
    let mut workflow = RecoveryWorkflow::new(store, RetryPolicy::new(2));
    let mut backend = MockTranscriptionBackend::default();
    let mut state = AppState::default();
    state
        .apply_command(AppCommand::SetLiveTranscription(true))
        .unwrap();
    let publisher = SnapshotPublisher::new(&state);
    let mut view = publisher.subscribe();
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Idle
    );

    // Start recording via push-to-talk hold.
    let mut trigger = TriggerController::new(TriggerConfig::hold());
    let t0 = Duration::from_millis(50);
    trigger.handle(TriggerAction::Press, t0, &mut state);
    let t_hold = trigger.next_deadline().unwrap();
    // Apply through RecoveryWorkflow so retained audio & preview state stay synchronized.
    let mut trigger_state_probe = state.clone();
    let triggered = trigger.tick(t_hold, &mut trigger_state_probe);
    assert_eq!(triggered.len(), 1);
    assert_eq!(triggered[0].command, AppCommand::StartRecording);
    let CommandOutcome::RecordingStarted(session_1) = workflow
        .apply_command(&mut state, AppCommand::StartRecording, &mut backend)
        .unwrap()
    else {
        panic!("expected recording start");
    };
    let rec_1 = recorder
        .start(&GrantedPermissions, &InputSelection::SystemDefault)
        .unwrap();
    workflow.accept_event(
        &mut state,
        AppEvent::RecordingStarted(session_1),
        &mut backend,
    );
    publisher.publish(&state);
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Recording { session: session_1 }
    );

    let RecoveryOutcome::AttemptStarted {
        attempt: attempt_1, ..
    } = workflow.start_attempt(&mut state, session_1, &mut backend)
    else {
        panic!("expected attempt start");
    };

    for expected_seq in 0..3 {
        let frame = receive_frame(&rec_1);
        assert_eq!(frame.sequence, expected_seq);
        assert_eq!(
            workflow.append_audio(&mut state, session_1, frame.samples(), &mut backend),
            RecoveryOutcome::Accepted
        );
    }
    assert!(temp_root.entry_count() > 0);
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Partial {
                attempt: attempt_1,
                session: session_1,
                sequence: 1,
                text: "partial before sleep".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Preview
    );

    // System suspends mid-recording:
    // 1. Reset trigger so lost key-up cannot stick.
    // 2. Hardware goes unavailable and recorder shuts down (cancelling handle
    //    so any buffered/late frames are discarded immediately).
    // 3. Core marks the session failed with CaptureFailed and cleans up.
    trigger.reset();
    recorder.backend_mut().set_available(false);
    assert_eq!(recorder.shutdown(), Some(rec_1.session()));
    assert_eq!(recorder.state(), RecorderState::Idle);
    assert_eq!(
        rec_1.try_recv(),
        Err(SessionError::Ended {
            session: rec_1.session()
        })
    );

    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::Failed {
                session: session_1,
                error: AppError::CaptureFailed,
            },
            &mut backend,
        ),
        RecoveryOutcome::Accepted
    );
    publisher.publish(&state);

    // Indicator returns to Idle with explicit error; preview hidden; temp file removed.
    let suspended_snap = ready(view.changed()).unwrap();
    assert_eq!(suspended_snap.recording, RecordingState::Idle);
    assert_eq!(suspended_snap.error, Some(AppError::CaptureFailed));
    assert_eq!(workflow.preview(), Preview::Empty);
    assert!(workflow.pending_delivery().is_none());
    assert_eq!(backend.cancelled, vec![session_1]);
    assert_eq!(
        temp_root.entry_count(),
        0,
        "retained audio must be removed when recording is interrupted by suspend"
    );

    // Late frames, late attempt results and stray release after suspend are all ignored.
    assert_eq!(
        workflow.append_audio(&mut state, session_1, &[123; 640], &mut backend),
        RecoveryOutcome::Rejected
    );
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Final {
                attempt: attempt_1,
                session: session_1,
                text: "late post-suspend transcript".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Rejected
    );
    assert!(workflow.pending_delivery().is_none());

    // System resumes: hardware is available again; stray release & tick do nothing.
    let t_resume = Duration::from_secs(3600);
    recorder.backend_mut().set_available(true);
    assert!(trigger.tick(t_resume, &mut state).is_empty());
    assert!(
        trigger
            .handle(TriggerAction::Release, t_resume, &mut state)
            .is_empty()
    );
    assert_eq!(state.recording(), RecordingState::Idle);

    // Next recording after resume succeeds cleanly.
    let CommandOutcome::RecordingStarted(session_2) = workflow
        .apply_command(&mut state, AppCommand::StartRecording, &mut backend)
        .unwrap()
    else {
        panic!("expected post-resume recording start");
    };
    let rec_2 = recorder
        .start(&GrantedPermissions, &InputSelection::SystemDefault)
        .expect("capture starts cleanly after resume");
    assert_eq!(
        workflow.accept_event(
            &mut state,
            AppEvent::RecordingStarted(session_2),
            &mut backend
        ),
        RecoveryOutcome::Accepted
    );
    let RecoveryOutcome::AttemptStarted {
        attempt: attempt_2, ..
    } = workflow.start_attempt(&mut state, session_2, &mut backend)
    else {
        panic!("expected post-resume attempt");
    };
    let frame = receive_frame(&rec_2);
    assert_eq!(frame.sequence, 0);
    assert_eq!(
        workflow.append_audio(&mut state, session_2, frame.samples(), &mut backend),
        RecoveryOutcome::Accepted
    );
    recorder.stop(rec_2.session()).unwrap();
    workflow
        .apply_command(
            &mut state,
            AppCommand::StopRecording(session_2),
            &mut backend,
        )
        .unwrap();
    workflow.accept_event(
        &mut state,
        AppEvent::CaptureFinalized(session_2),
        &mut backend,
    );
    let RecoveryOutcome::Deliver(pending) = workflow.accept_attempt_event(
        &mut state,
        AttemptEvent::Final {
            attempt: attempt_2,
            session: session_2,
            text: "post-resume dictation succeeded".into(),
        },
        &mut backend,
    ) else {
        panic!("expected post-resume delivery");
    };
    assert_eq!(pending.text(), "post-resume dictation succeeded");
    assert!(workflow.confirm_delivery(&mut state, session_2));
    publisher.publish(&state);

    let recovered_snap = ready(view.changed()).unwrap();
    assert_eq!(recovered_snap.recording, RecordingState::Idle);
    assert_eq!(recovered_snap.error, None);
    assert_eq!(recorder.state(), RecorderState::Idle);
    assert_eq!(temp_root.entry_count(), 0);
}
