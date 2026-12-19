//! Core state-machine, indicator snapshot, trigger, media-restoration and
//! recovery-workflow tests for GitHub issue #129:
//! microphone switching, unplugging/reconnecting, and system suspend/resume
//! both while idle and while recording.

use std::{
    collections::HashMap,
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
    time::Duration,
};
use voxa_core::{
    AppCommand, AppError, AppEvent, AppState, AttemptEvent, AttemptId, AttemptRequest,
    BackendError, CommandOutcome, DuckingControl, DuckingOutcome, DuckingTransition, InputChange,
    MediaPauseOutcome, MediaPauseTransition, MediaPauser, MediaResumeOutcome, PlaybackDucker,
    RecordingState, RecoveryOutcome, RecoveryWorkflow, RestoreOutcome, RetainError, RetainedAudio,
    RetryPolicy, SessionId, TranscriptionBackend,
    preview::Preview,
    snapshot::{SnapshotPublisher, UiSnapshot},
    trigger::{TriggerAction, TriggerConfig, TriggerController},
};
use voxa_platform::{
    Unavailable,
    media::{MediaPlaybackState, MediaPlayerControl, MediaPlayerSnapshot, MediaTrackId},
    playback::{OutputState, PlaybackLevel, PlaybackProperties, PlaybackVolumeControl},
};

fn ready<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("expected an immediate snapshot"),
    }
}

#[derive(Default)]
struct MemoryAudio {
    buffers: HashMap<SessionId, Vec<i16>>,
    cleared: Vec<SessionId>,
}

impl RetainedAudio for MemoryAudio {
    fn append(&mut self, session: SessionId, samples: &[i16]) -> Result<(), RetainError> {
        self.buffers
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
        let Some(samples) = self.buffers.get(&session) else {
            return Err(RetainError::Missing);
        };
        consumer(samples);
        Ok(())
    }

    fn clear(&mut self, session: SessionId) {
        self.buffers.remove(&session);
        self.cleared.push(session);
    }
}

#[derive(Default)]
struct FakeBackend {
    started: Vec<AttemptRequest>,
    ended: Vec<AttemptId>,
    cancelled: Vec<SessionId>,
}

impl TranscriptionBackend for FakeBackend {
    fn begin_attempt(&mut self, request: AttemptRequest) -> Result<(), BackendError> {
        self.started.push(request);
        Ok(())
    }

    fn send_audio(&mut self, _: AttemptId, _: &[i16]) -> Result<(), BackendError> {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct OutputId(u32);

struct FakeOutput {
    volume: f32,
    muted: bool,
    reachable: bool,
}

struct FakePlayback {
    default: OutputId,
    outputs: HashMap<OutputId, FakeOutput>,
}

impl FakePlayback {
    fn speakers(volume: f32) -> Self {
        let mut outputs = HashMap::new();
        outputs.insert(
            OutputId(1),
            FakeOutput {
                volume,
                muted: false,
                reachable: true,
            },
        );
        Self {
            default: OutputId(1),
            outputs,
        }
    }

    fn volume(&self, id: OutputId) -> f32 {
        self.outputs[&id].volume
    }

    fn set_volume_manually(&mut self, id: OutputId, volume: f32) {
        self.outputs.get_mut(&id).unwrap().volume = volume;
    }

    fn unplug(&mut self, id: OutputId) {
        self.outputs.get_mut(&id).unwrap().reachable = false;
    }

    fn reconnect(&mut self, id: OutputId) {
        self.outputs.get_mut(&id).unwrap().reachable = true;
    }
}

impl PlaybackVolumeControl for FakePlayback {
    type Output = OutputId;

    fn default_output(&mut self) -> Result<Option<OutputState<Self::Output>>, Unavailable> {
        let Some(output) = self.outputs.get(&self.default) else {
            return Ok(None);
        };
        if !output.reachable {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        Ok(Some(OutputState {
            output: self.default,
            properties: PlaybackProperties::new(Some(output.muted), Some(output.volume)),
        }))
    }

    fn read_output(&mut self, output: &Self::Output) -> Result<PlaybackProperties, Unavailable> {
        let Some(device) = self.outputs.get(output) else {
            return Err(Unavailable::TemporarilyUnavailable);
        };
        if !device.reachable {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        Ok(PlaybackProperties::new(
            Some(device.muted),
            Some(device.volume),
        ))
    }

    fn set_mute(&mut self, output: &Self::Output, muted: bool) -> Result<(), Unavailable> {
        let Some(device) = self.outputs.get_mut(output) else {
            return Err(Unavailable::TemporarilyUnavailable);
        };
        if !device.reachable {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        device.muted = muted;
        Ok(())
    }

    fn set_volume(&mut self, output: &Self::Output, volume: f32) -> Result<(), Unavailable> {
        let Some(device) = self.outputs.get_mut(output) else {
            return Err(Unavailable::TemporarilyUnavailable);
        };
        if !device.reachable {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        device.volume = volume;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PlayerId(u32);

struct FakeMedia {
    state: MediaPlaybackState,
    track: MediaTrackId,
    position: f64,
    pause_calls: usize,
    resume_calls: usize,
}

impl FakeMedia {
    fn playing() -> Self {
        Self {
            state: MediaPlaybackState::Playing,
            track: MediaTrackId::new(b"track-1").unwrap(),
            position: 42.0,
            pause_calls: 0,
            resume_calls: 0,
        }
    }
}

impl MediaPlayerControl for FakeMedia {
    type Player = PlayerId;

    fn running_players(&mut self) -> Result<Vec<Self::Player>, Unavailable> {
        Ok(vec![PlayerId(1)])
    }

    fn snapshot(&mut self, _: &Self::Player) -> Result<MediaPlayerSnapshot, Unavailable> {
        Ok(MediaPlayerSnapshot {
            state: self.state,
            track: Some(self.track.clone()),
            position_seconds: Some(self.position),
        })
    }

    fn pause(&mut self, _: &Self::Player) -> Result<(), Unavailable> {
        self.pause_calls += 1;
        self.state = MediaPlaybackState::Paused;
        Ok(())
    }

    fn resume(&mut self, _: &Self::Player) -> Result<(), Unavailable> {
        self.resume_calls += 1;
        self.state = MediaPlaybackState::Playing;
        Ok(())
    }
}

#[test]
fn mic_switch_notifications_while_idle_and_recording_never_stick_indicator() {
    let mut state = AppState::default();
    let publisher = SnapshotPublisher::new(&state);
    let mut view = publisher.subscribe();
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Idle
    );

    // While idle, device connect/default-change notifications leave state idle.
    for change in [
        InputChange::Connected,
        InputChange::DefaultChanged,
        InputChange::Disconnected,
    ] {
        assert!(state.accept_event(AppEvent::InputChanged(change)).is_some());
    }
    assert_eq!(state.recording(), RecordingState::Idle);
    assert_eq!(state.error(), None);

    // While recording, device switch notifications do not corrupt active state.
    let CommandOutcome::RecordingStarted(session) =
        state.apply_command(AppCommand::StartRecording).unwrap()
    else {
        panic!("expected recording start");
    };
    state
        .accept_event(AppEvent::RecordingStarted(session))
        .unwrap();
    publisher.publish(&state);
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Recording { session }
    );

    assert!(
        state
            .accept_event(AppEvent::InputChanged(InputChange::DefaultChanged))
            .is_some()
    );
    assert_eq!(state.recording(), RecordingState::Recording { session });

    // Completing returns cleanly to Idle.
    state
        .apply_command(AppCommand::StopRecording(session))
        .unwrap();
    state
        .accept_event(AppEvent::CaptureFinalized(session))
        .unwrap();
    state
        .accept_event(AppEvent::Completed {
            session,
            text: "switched cleanly".into(),
        })
        .unwrap();
    state.accept_event(AppEvent::Delivered(session)).unwrap();
    publisher.publish(&state);
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Idle
    );
}

#[test]
fn mic_unplug_while_recording_restores_media_and_handles_co_unplugged_headset() {
    let mut state = AppState::default();
    state
        .apply_command(AppCommand::SetLiveTranscription(true))
        .unwrap();
    let publisher = SnapshotPublisher::new(&state);
    let mut view = publisher.subscribe();
    let _ = ready(view.changed()).unwrap();

    let mut workflow = RecoveryWorkflow::new(MemoryAudio::default(), RetryPolicy::new(2));
    let mut backend = FakeBackend::default();
    let mut ducker = PlaybackDucker::new(FakePlayback::speakers(0.8), PlaybackLevel::Half);
    let mut pauser = MediaPauser::new(FakeMedia::playing(), true);

    // Start recording: volume ducks to 0.4 and media pauses.
    let CommandOutcome::RecordingStarted(session_1) = workflow
        .apply_command(&mut state, AppCommand::StartRecording, &mut backend)
        .unwrap()
    else {
        panic!("expected start");
    };
    assert_eq!(
        ducker.sync(state.recording()),
        Some(DuckingTransition::Adjusted(DuckingOutcome::Adjusted {
            control: DuckingControl::Volume,
        }))
    );
    assert_eq!(
        pauser.sync(state.recording()),
        Some(MediaPauseTransition::Paused(MediaPauseOutcome::Paused {
            count: 1,
        }))
    );
    assert_eq!(ducker.control().volume(OutputId(1)), 0.4);
    assert_eq!(pauser.control().state, MediaPlaybackState::Paused);

    workflow.accept_event(
        &mut state,
        AppEvent::RecordingStarted(session_1),
        &mut backend,
    );
    let RecoveryOutcome::AttemptStarted {
        attempt: attempt_1, ..
    } = workflow.start_attempt(&mut state, session_1, &mut backend)
    else {
        panic!("expected attempt");
    };
    workflow.append_audio(&mut state, session_1, &[100; 640], &mut backend);
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Partial {
                attempt: attempt_1,
                session: session_1,
                sequence: 1,
                text: "partial before headset unplug".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Preview
    );
    publisher.publish(&state);
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Recording { session: session_1 }
    );

    // USB headset (both mic and speaker) is unplugged mid-recording.
    ducker.control_mut().unplug(OutputId(1));
    workflow.accept_event(
        &mut state,
        AppEvent::InputChanged(InputChange::Disconnected),
        &mut backend,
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

    // Indicator returns to Idle with explicit CaptureFailed; preview hidden.
    let snap = ready(view.changed()).unwrap();
    assert_eq!(snap.recording, RecordingState::Idle);
    assert_eq!(snap.error, Some(AppError::CaptureFailed));
    assert_eq!(workflow.preview(), Preview::Empty);
    assert!(workflow.pending_delivery().is_none());

    // Ducker handles missing output gracefully without staying active; media resumes.
    assert_eq!(
        ducker.sync(state.recording()),
        Some(DuckingTransition::Restored(RestoreOutcome::Unavailable))
    );
    assert!(!ducker.is_active());
    assert_eq!(
        pauser.sync(state.recording()),
        Some(MediaPauseTransition::Resumed(
            MediaResumeOutcome::Completed {
                resumed: 1,
                preserved: 0,
                unavailable: 0,
            }
        ))
    );
    assert!(!pauser.is_active());
    assert_eq!(pauser.control().state, MediaPlaybackState::Playing);

    // Late final from the interrupted attempt cannot revive or paste.
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Final {
                attempt: attempt_1,
                session: session_1,
                text: "stale interrupted transcript".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Rejected
    );

    // Headset reconnects; next recording ducks, pauses, completes and restores.
    ducker.control_mut().reconnect(OutputId(1));
    ducker.control_mut().set_volume_manually(OutputId(1), 0.8);
    let CommandOutcome::RecordingStarted(session_2) = workflow
        .apply_command(&mut state, AppCommand::StartRecording, &mut backend)
        .unwrap()
    else {
        panic!("expected second start");
    };
    assert_eq!(
        ducker.sync(state.recording()),
        Some(DuckingTransition::Adjusted(DuckingOutcome::Adjusted {
            control: DuckingControl::Volume,
        }))
    );
    assert_eq!(
        pauser.sync(state.recording()),
        Some(MediaPauseTransition::Paused(MediaPauseOutcome::Paused {
            count: 1,
        }))
    );
    workflow.accept_event(
        &mut state,
        AppEvent::RecordingStarted(session_2),
        &mut backend,
    );
    let RecoveryOutcome::AttemptStarted {
        attempt: attempt_2, ..
    } = workflow.start_attempt(&mut state, session_2, &mut backend)
    else {
        panic!("expected second attempt");
    };
    workflow
        .apply_command(
            &mut state,
            AppCommand::StopRecording(session_2),
            &mut backend,
        )
        .unwrap();
    assert_eq!(
        ducker.sync(state.recording()),
        Some(DuckingTransition::Restored(RestoreOutcome::Restored))
    );
    assert_eq!(ducker.control().volume(OutputId(1)), 0.8);
    assert_eq!(
        pauser.sync(state.recording()),
        Some(MediaPauseTransition::Resumed(
            MediaResumeOutcome::Completed {
                resumed: 1,
                preserved: 0,
                unavailable: 0,
            }
        ))
    );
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
            text: "recovered dictation".into(),
        },
        &mut backend,
    ) else {
        panic!("expected delivery");
    };
    assert_eq!(pending.text(), "recovered dictation");
    assert!(workflow.confirm_delivery(&mut state, session_2));
    assert_eq!(state.recording(), RecordingState::Idle);
    assert_eq!(state.error(), None);
}

#[test]
fn suspend_and_resume_while_idle_resets_all_trigger_modes_and_touches_no_media() {
    let mut ducker = PlaybackDucker::new(FakePlayback::speakers(0.8), PlaybackLevel::Half);
    let mut pauser = MediaPauser::new(FakeMedia::playing(), true);

    // 1. Hold mode: pending hold timer armed right before suspend must not fire on resume.
    let mut state = AppState::default();
    let mut hold = TriggerController::new(TriggerConfig::hold());
    assert!(
        hold.handle(TriggerAction::Press, Duration::from_millis(10), &mut state)
            .is_empty()
    );
    assert!(hold.is_pressed());
    assert!(hold.next_deadline().is_some());

    // Suspend while idle.
    hold.reset();
    assert!(!hold.is_pressed());
    assert_eq!(hold.next_deadline(), None);
    assert_eq!(ducker.sync(state.recording()), None);
    assert_eq!(pauser.sync(state.recording()), None);
    assert_eq!(ducker.control().volume(OutputId(1)), 0.8);
    assert_eq!(pauser.control().pause_calls, 0);

    // Resume hours later: tick and stray release produce nothing.
    let resumed = Duration::from_secs(7200);
    assert!(hold.tick(resumed, &mut state).is_empty());
    assert!(
        hold.handle(TriggerAction::Release, resumed, &mut state)
            .is_empty()
    );
    assert_eq!(state.recording(), RecordingState::Idle);

    // Fresh hold after resume starts cleanly.
    let t_press = resumed + Duration::from_millis(20);
    hold.handle(TriggerAction::Press, t_press, &mut state);
    let started = hold.tick(hold.next_deadline().unwrap(), &mut state);
    assert_eq!(started.len(), 1);
    assert!(matches!(
        started[0].result,
        Ok(CommandOutcome::RecordingStarted(_))
    ));

    // 2. DoubleTap mode: a single tap before suspend must not combine with a
    //    single tap after resume.
    let mut state = AppState::default();
    let mut double_tap = TriggerController::new(TriggerConfig::double_tap());
    double_tap.handle(TriggerAction::Press, Duration::from_millis(10), &mut state);
    double_tap.handle(
        TriggerAction::Release,
        Duration::from_millis(20),
        &mut state,
    );
    double_tap.reset();
    // Even if timestamps were close, reset cleared last_tap.
    double_tap.handle(TriggerAction::Press, Duration::from_millis(30), &mut state);
    assert!(
        double_tap
            .handle(
                TriggerAction::Release,
                Duration::from_millis(40),
                &mut state,
            )
            .is_empty()
    );
    assert_eq!(state.recording(), RecordingState::Idle);

    // 3. Tap mode: lost release before suspend does not block the next tap.
    let mut state = AppState::default();
    let mut tap = TriggerController::new(TriggerConfig::tap());
    tap.handle(TriggerAction::Press, Duration::from_millis(10), &mut state);
    tap.reset();
    tap.handle(TriggerAction::Press, Duration::from_secs(60), &mut state);
    let tapped = tap.handle(
        TriggerAction::Release,
        Duration::from_secs(60) + Duration::from_millis(30),
        &mut state,
    );
    assert_eq!(tapped.len(), 1);
    assert!(matches!(
        tapped[0].result,
        Ok(CommandOutcome::RecordingStarted(_))
    ));
}

#[test]
fn suspend_and_resume_while_recording_restores_media_respects_manual_edits_and_recovers() {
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

    let mut workflow = RecoveryWorkflow::new(MemoryAudio::default(), RetryPolicy::new(2));
    let mut backend = FakeBackend::default();
    let mut ducker = PlaybackDucker::new(FakePlayback::speakers(0.8), PlaybackLevel::Half);
    let mut pauser = MediaPauser::new(FakeMedia::playing(), true);
    let mut trigger = TriggerController::new(TriggerConfig::hold());

    // Start recording via push-to-talk.
    trigger.handle(TriggerAction::Press, Duration::from_millis(10), &mut state);
    let t_hold = trigger.next_deadline().unwrap();
    let CommandOutcome::RecordingStarted(session_1) = workflow
        .apply_command(&mut state, AppCommand::StartRecording, &mut backend)
        .unwrap()
    else {
        panic!("expected start");
    };
    assert_eq!(
        ducker.sync(state.recording()),
        Some(DuckingTransition::Adjusted(DuckingOutcome::Adjusted {
            control: DuckingControl::Volume,
        }))
    );
    assert_eq!(
        pauser.sync(state.recording()),
        Some(MediaPauseTransition::Paused(MediaPauseOutcome::Paused {
            count: 1,
        }))
    );
    workflow.accept_event(
        &mut state,
        AppEvent::RecordingStarted(session_1),
        &mut backend,
    );
    let RecoveryOutcome::AttemptStarted {
        attempt: attempt_1, ..
    } = workflow.start_attempt(&mut state, session_1, &mut backend)
    else {
        panic!("expected attempt");
    };
    workflow.append_audio(&mut state, session_1, &[55; 640], &mut backend);
    workflow.accept_attempt_event(
        &mut state,
        AttemptEvent::Partial {
            attempt: attempt_1,
            session: session_1,
            sequence: 1,
            text: "before suspend".into(),
        },
        &mut backend,
    );
    publisher.publish(&state);
    assert_eq!(
        ready(view.changed()).unwrap().recording,
        RecordingState::Recording { session: session_1 }
    );

    // User manually adjusted volume while recording; suspend restoration must
    // preserve their manual volume while still resuming the paused media player.
    ducker.control_mut().set_volume_manually(OutputId(1), 0.25);

    // System suspends while recording.
    trigger.reset();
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

    let snap = ready(view.changed()).unwrap();
    assert_eq!(
        snap,
        UiSnapshot {
            recording: RecordingState::Idle,
            error: Some(AppError::CaptureFailed),
            ..snap
        }
    );
    assert_eq!(workflow.preview(), Preview::Empty);
    assert!(workflow.pending_delivery().is_none());
    assert_eq!(backend.cancelled, vec![session_1]);

    // Volume preserves manual edit; media resumes cleanly; neither stays active.
    assert_eq!(
        ducker.sync(state.recording()),
        Some(DuckingTransition::Restored(RestoreOutcome::Preserved))
    );
    assert_eq!(ducker.control().volume(OutputId(1)), 0.25);
    assert!(!ducker.is_active());
    assert_eq!(
        pauser.sync(state.recording()),
        Some(MediaPauseTransition::Resumed(
            MediaResumeOutcome::Completed {
                resumed: 1,
                preserved: 0,
                unavailable: 0,
            }
        ))
    );
    assert_eq!(pauser.control().state, MediaPlaybackState::Playing);
    assert!(!pauser.is_active());

    // Late worker events or worker_ready cannot revive the suspended session.
    assert_eq!(
        workflow.accept_attempt_event(
            &mut state,
            AttemptEvent::Final {
                attempt: attempt_1,
                session: session_1,
                text: "must not paste after suspend".into(),
            },
            &mut backend,
        ),
        RecoveryOutcome::Rejected
    );
    assert_eq!(
        workflow.worker_ready(&mut state, &mut backend),
        RecoveryOutcome::Idle
    );

    // Resume and verify the next recording works end-to-end.
    let t_resume = t_hold + Duration::from_secs(1800);
    assert!(trigger.tick(t_resume, &mut state).is_empty());
    let CommandOutcome::RecordingStarted(session_2) = workflow
        .apply_command(&mut state, AppCommand::StartRecording, &mut backend)
        .unwrap()
    else {
        panic!("expected next recording start");
    };
    assert_eq!(
        ducker.sync(state.recording()),
        Some(DuckingTransition::Adjusted(DuckingOutcome::Adjusted {
            control: DuckingControl::Volume,
        }))
    );
    assert_eq!(
        pauser.sync(state.recording()),
        Some(MediaPauseTransition::Paused(MediaPauseOutcome::Paused {
            count: 1,
        }))
    );
    workflow.accept_event(
        &mut state,
        AppEvent::RecordingStarted(session_2),
        &mut backend,
    );
    let RecoveryOutcome::AttemptStarted {
        attempt: attempt_2, ..
    } = workflow.start_attempt(&mut state, session_2, &mut backend)
    else {
        panic!("expected second attempt");
    };
    workflow
        .apply_command(
            &mut state,
            AppCommand::StopRecording(session_2),
            &mut backend,
        )
        .unwrap();
    assert_eq!(
        ducker.sync(state.recording()),
        Some(DuckingTransition::Restored(RestoreOutcome::Restored))
    );
    assert_eq!(ducker.control().volume(OutputId(1)), 0.25);
    assert_eq!(
        pauser.sync(state.recording()),
        Some(MediaPauseTransition::Resumed(
            MediaResumeOutcome::Completed {
                resumed: 1,
                preserved: 0,
                unavailable: 0,
            }
        ))
    );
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
            text: "post-resume delivery".into(),
        },
        &mut backend,
    ) else {
        panic!("expected delivery");
    };
    assert_eq!(pending.text(), "post-resume delivery");
    assert!(workflow.confirm_delivery(&mut state, session_2));
    publisher.publish(&state);

    let recovered = ready(view.changed()).unwrap();
    assert_eq!(recovered.recording, RecordingState::Idle);
    assert_eq!(recovered.error, None);
}
