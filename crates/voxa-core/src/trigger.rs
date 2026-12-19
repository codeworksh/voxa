//! Portable push-to-talk and hands-free trigger workflow.
//!
//! Shortcut adapters translate native key edges into [`TriggerAction`] values.
//! A [`TriggerController`] applies the configured gesture timing and routes the
//! resulting recording commands through [`AppState::apply_command`], so the
//! shared session state machine remains the only owner of recording
//! transitions, stale-session rejection and cancellation semantics.
//!
//! Time is supplied by the caller as a monotonic [`Duration`]. Production
//! adapters drive [`TriggerController::tick`] from their timer and call
//! [`TriggerController::handle`] for input edges; tests use the same methods
//! with simulated timestamps, so no wall clock is read here.

use crate::{AppCommand, AppState, CommandError, CommandOutcome, RecordingState, SessionId};
use std::time::Duration;

/// Default hold before push-to-talk starts recording. Shorter presses are
/// treated as taps and do not open the microphone.
pub const DEFAULT_HOLD_DELAY: Duration = Duration::from_millis(120);
/// Default maximum gap between the two releases of a double-tap trigger.
pub const DEFAULT_DOUBLE_TAP_WINDOW: Duration = Duration::from_millis(380);

/// One raw action delivered by a shortcut adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TriggerAction {
    /// The primary push-to-talk trigger went down.
    Press,
    /// The primary push-to-talk trigger went up.
    Release,
    /// A hands-free toggle trigger completed one press. Its release is not
    /// part of the action.
    Toggle,
}

/// How the primary press/release trigger starts and stops recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TriggerMode {
    /// Push-to-talk: hold past `hold_delay` to start, release to finish. Short
    /// taps are ignored.
    #[default]
    Hold,
    /// Each press/release toggles recording on and off.
    Tap,
    /// Two press/release taps within `double_tap_window` toggle recording.
    DoubleTap,
}

/// Configurable timing and gesture behavior for recording triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerConfig {
    /// Interpretation of the primary press and release trigger.
    pub mode: TriggerMode,
    /// Minimum hold in [`TriggerMode::Hold`] before recording starts.
    pub hold_delay: Duration,
    /// Maximum gap between taps in [`TriggerMode::DoubleTap`].
    pub double_tap_window: Duration,
}

impl Default for TriggerConfig {
    fn default() -> Self {
        Self {
            mode: TriggerMode::Hold,
            hold_delay: DEFAULT_HOLD_DELAY,
            double_tap_window: DEFAULT_DOUBLE_TAP_WINDOW,
        }
    }
}

impl TriggerConfig {
    pub const fn new(mode: TriggerMode) -> Self {
        Self {
            mode,
            hold_delay: DEFAULT_HOLD_DELAY,
            double_tap_window: DEFAULT_DOUBLE_TAP_WINDOW,
        }
    }

    pub const fn hold() -> Self {
        Self::new(TriggerMode::Hold)
    }

    pub const fn tap() -> Self {
        Self::new(TriggerMode::Tap)
    }

    pub const fn double_tap() -> Self {
        Self::new(TriggerMode::DoubleTap)
    }

    pub const fn with_hold_delay(mut self, hold_delay: Duration) -> Self {
        self.hold_delay = hold_delay;
        self
    }

    pub const fn with_double_tap_window(mut self, double_tap_window: Duration) -> Self {
        self.double_tap_window = double_tap_window;
        self
    }
}

/// One command routed through the shared application workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerOutcome {
    pub command: AppCommand,
    pub result: Result<CommandOutcome, CommandError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerSource {
    Primary,
    Toggle,
}

/// Translates press, release and toggle actions into recording commands.
///
/// At most one recording session is owned by the controller at a time. A
/// trigger can only stop the session it started, so a stale release cannot end
/// a newer hands-free recording and pressing the toggle cannot stop a held
/// push-to-talk session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerController {
    config: TriggerConfig,
    pressed: bool,
    pending_start: Option<Duration>,
    last_tap: Option<Duration>,
    owned: Option<(SessionId, TriggerSource)>,
}

impl Default for TriggerController {
    fn default() -> Self {
        Self::new(TriggerConfig::default())
    }
}

impl TriggerController {
    pub const fn new(config: TriggerConfig) -> Self {
        Self {
            config,
            pressed: false,
            pending_start: None,
            last_tap: None,
            owned: None,
        }
    }

    pub const fn config(&self) -> TriggerConfig {
        self.config
    }

    /// Replace trigger configuration. Clears pending hold and double-tap
    /// timing and requires a fresh press, matching settings changes that are
    /// only accepted while no recording is active.
    pub fn set_config(&mut self, config: TriggerConfig) {
        self.config = config;
        self.pressed = false;
        self.pending_start = None;
        self.last_tap = None;
    }

    /// Clear transient gesture state after an OS interruption such as system
    /// suspend, where key-up edges may be lost. Prevents stuck held keys or
    /// expired hold timers from starting a spurious recording after resume.
    pub fn reset(&mut self) {
        self.pressed = false;
        self.pending_start = None;
        self.last_tap = None;
        self.owned = None;
    }

    /// Earliest timestamp at which [`Self::tick`] will start a held trigger.
    pub const fn next_deadline(&self) -> Option<Duration> {
        self.pending_start
    }

    /// True while the primary trigger is down.
    pub const fn is_pressed(&self) -> bool {
        self.pressed
    }

    /// Apply one trigger action at monotonic timestamp `now`.
    ///
    /// Any hold whose deadline already passed is advanced first, so a late
    /// timer cannot lose a start or stop transition. Each returned outcome was
    /// applied once through [`AppState::apply_command`].
    pub fn handle(
        &mut self,
        action: TriggerAction,
        now: Duration,
        state: &mut AppState,
    ) -> Vec<TriggerOutcome> {
        let mut outcomes = Vec::new();
        self.prune_ownership(state);
        self.advance_pending(now, state, &mut outcomes);
        match action {
            TriggerAction::Press => self.on_press(now, state, &mut outcomes),
            TriggerAction::Release => self.on_release(now, state, &mut outcomes),
            TriggerAction::Toggle => self.toggle(TriggerSource::Toggle, state, &mut outcomes),
        }
        outcomes
    }

    /// Advance timer-driven work at monotonic timestamp `now`.
    pub fn tick(&mut self, now: Duration, state: &mut AppState) -> Vec<TriggerOutcome> {
        let mut outcomes = Vec::new();
        self.prune_ownership(state);
        self.advance_pending(now, state, &mut outcomes);
        outcomes
    }

    fn on_press(
        &mut self,
        now: Duration,
        state: &mut AppState,
        outcomes: &mut Vec<TriggerOutcome>,
    ) {
        if self.pressed {
            return;
        }
        self.pressed = true;
        if self.config.mode != TriggerMode::Hold {
            return;
        }
        if state.recording() != RecordingState::Idle {
            return;
        }
        if self.config.hold_delay.is_zero() {
            self.start(TriggerSource::Primary, state, outcomes);
        } else {
            self.pending_start = Some(now.saturating_add(self.config.hold_delay));
        }
    }

    fn on_release(
        &mut self,
        now: Duration,
        state: &mut AppState,
        outcomes: &mut Vec<TriggerOutcome>,
    ) {
        if !self.pressed {
            return;
        }
        self.pressed = false;
        match self.config.mode {
            TriggerMode::Hold => {
                // Releasing before the hold deadline is a short tap.
                if self.pending_start.take().is_some() {
                    return;
                }
                if let Some((session, TriggerSource::Primary)) = self.owned
                    && state.recording() == (RecordingState::Recording { session })
                {
                    self.stop(session, state, outcomes);
                }
            }
            TriggerMode::Tap => self.toggle(TriggerSource::Primary, state, outcomes),
            TriggerMode::DoubleTap => self.register_tap(now, state, outcomes),
        }
    }

    fn register_tap(
        &mut self,
        now: Duration,
        state: &mut AppState,
        outcomes: &mut Vec<TriggerOutcome>,
    ) {
        if let Some(last) = self.last_tap.take() {
            if now.saturating_sub(last) <= self.config.double_tap_window {
                self.toggle(TriggerSource::Primary, state, outcomes);
                return;
            }
            self.last_tap = Some(now);
        } else {
            self.last_tap = Some(now);
        }
    }

    fn advance_pending(
        &mut self,
        now: Duration,
        state: &mut AppState,
        outcomes: &mut Vec<TriggerOutcome>,
    ) {
        if let Some(deadline) = self.pending_start
            && now >= deadline
        {
            self.pending_start = None;
            if self.pressed && state.recording() == RecordingState::Idle {
                self.start(TriggerSource::Primary, state, outcomes);
            }
        }
    }

    fn prune_ownership(&mut self, state: &AppState) {
        if let Some((session, _)) = self.owned
            && state.recording() != (RecordingState::Recording { session })
        {
            self.owned = None;
        }
    }

    fn toggle(
        &mut self,
        source: TriggerSource,
        state: &mut AppState,
        outcomes: &mut Vec<TriggerOutcome>,
    ) {
        match state.recording() {
            RecordingState::Idle => self.start(source, state, outcomes),
            RecordingState::Recording { session } if self.owned == Some((session, source)) => {
                self.stop(session, state, outcomes);
            }
            _ => {}
        }
    }

    fn start(
        &mut self,
        source: TriggerSource,
        state: &mut AppState,
        outcomes: &mut Vec<TriggerOutcome>,
    ) {
        self.pending_start = None;
        let command = AppCommand::StartRecording;
        let result = state.apply_command(command);
        if let Ok(CommandOutcome::RecordingStarted(session)) = result {
            self.owned = Some((session, source));
        }
        outcomes.push(TriggerOutcome { command, result });
    }

    fn stop(
        &mut self,
        session: SessionId,
        state: &mut AppState,
        outcomes: &mut Vec<TriggerOutcome>,
    ) {
        let command = AppCommand::StopRecording(session);
        let result = state.apply_command(command);
        self.owned = None;
        outcomes.push(TriggerOutcome { command, result });
    }
}
