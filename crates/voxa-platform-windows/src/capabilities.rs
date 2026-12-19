//! Passive Windows session capability evaluation and fallback reporting.
//!
//! Probes inspect the current Windows desktop session without prompting or
//! modifying OS state. Capabilities whose Windows adapters have not yet landed
//! fail closed with [`Unavailable::Unsupported`] so the UI offers the matching
//! manual [`Fallback`].

use voxa_platform::{
    Authorization, Capability, Fallback, Permission, Unavailable, insertion::InsertionFacility,
    permissions::Desktop,
};

/// Every capability evaluated by [`capability_report`].
pub const ALL_CAPABILITIES: [Capability; 10] = [
    Capability::Microphone,
    Capability::TextInsertion,
    Capability::GlobalShortcuts,
    Capability::ExplicitCopy,
    Capability::LocalClipboardLease,
    Capability::PermissionSettings,
    Capability::SystemTray,
    Capability::LaunchAtLogin,
    Capability::PlaybackVolume,
    Capability::MediaPause,
];

/// Passive point-in-time snapshot of the current Windows desktop session.
///
/// Contains only boolean/enum session state — never user names, window titles,
/// device names, or clipboard contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionSnapshot {
    /// True when the process is attached to a visible interactive window station
    /// (`WSF_VISIBLE`). Non-interactive services (such as Session 0) cannot
    /// show UI or inject input.
    pub interactive_desktop: bool,
    /// True while the desktop session is locked (`WTS_SESSION_LOCK`).
    pub session_locked: bool,
    /// True when running inside a Remote Desktop session (`SM_REMOTESESSION`).
    pub remote_session: bool,
    /// Current passive microphone authorization state.
    pub microphone_access: Authorization,
    /// Current passive text-insertion authorization state (e.g. non-elevated
    /// desktop session able to post `SendInput`).
    pub text_insertion_access: Authorization,
}

impl SessionSnapshot {
    /// Standard unlocked interactive Windows desktop session with granted
    /// desktop-app access.
    pub const fn interactive_default() -> Self {
        Self {
            interactive_desktop: true,
            session_locked: false,
            remote_session: false,
            microphone_access: Authorization::Granted,
            text_insertion_access: Authorization::Granted,
        }
    }

    /// Non-interactive session (e.g. Session 0 service or headless runner).
    pub const fn non_interactive() -> Self {
        Self {
            interactive_desktop: false,
            session_locked: false,
            remote_session: false,
            microphone_access: Authorization::NotDetermined,
            text_insertion_access: Authorization::NotDetermined,
        }
    }
}

/// Evaluation result for one [`Capability`], including the UI [`Fallback`]
/// whenever the capability is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityStatus {
    pub capability: Capability,
    pub availability: Result<(), Unavailable>,
    pub fallback: Option<Fallback>,
}

/// Windows desktop identifier.
pub const fn desktop() -> Desktop {
    Desktop::Windows
}

/// Native insertion facility for Windows (`SendInput`).
pub fn insertion_facility() -> Option<InsertionFacility> {
    InsertionFacility::select(Desktop::Windows, false)
}

/// Passively evaluate authorization for a [`Permission`] from a session snapshot.
pub const fn evaluate_authorization(
    snapshot: &SessionSnapshot,
    permission: Permission,
) -> Result<Authorization, Unavailable> {
    if !snapshot.interactive_desktop {
        return Err(Unavailable::TemporarilyUnavailable);
    }
    match permission {
        Permission::Microphone => Ok(snapshot.microphone_access),
        Permission::TextInsertion => {
            if snapshot.session_locked {
                Err(Unavailable::TemporarilyUnavailable)
            } else {
                Ok(snapshot.text_insertion_access)
            }
        }
    }
}

/// Passively evaluate one [`Capability`] from a session snapshot.
pub const fn evaluate_capability(
    snapshot: &SessionSnapshot,
    capability: Capability,
) -> Result<(), Unavailable> {
    match capability {
        Capability::Microphone => {
            if !snapshot.interactive_desktop {
                return Err(Unavailable::TemporarilyUnavailable);
            }
            match snapshot.microphone_access {
                Authorization::Granted => Ok(()),
                Authorization::NotDetermined
                | Authorization::Denied
                | Authorization::Restricted => {
                    Err(Unavailable::PermissionRequired(Permission::Microphone))
                }
            }
        }
        Capability::TextInsertion => {
            if !snapshot.interactive_desktop || snapshot.session_locked {
                return Err(Unavailable::TemporarilyUnavailable);
            }
            match snapshot.text_insertion_access {
                Authorization::Granted => Ok(()),
                Authorization::NotDetermined
                | Authorization::Denied
                | Authorization::Restricted => {
                    Err(Unavailable::PermissionRequired(Permission::TextInsertion))
                }
            }
        }
        // Services not yet wired in the Windows adapter fail closed so callers
        // offer explicit manual fallbacks rather than assuming support.
        Capability::GlobalShortcuts
        | Capability::ExplicitCopy
        | Capability::LocalClipboardLease
        | Capability::PermissionSettings
        | Capability::SystemTray
        | Capability::LaunchAtLogin
        | Capability::PlaybackVolume
        | Capability::MediaPause => Err(Unavailable::Unsupported),
    }
}

/// Evaluate every [`Capability`] and compute its corresponding [`Fallback`].
pub fn capability_report(snapshot: &SessionSnapshot) -> Vec<CapabilityStatus> {
    ALL_CAPABILITIES
        .iter()
        .copied()
        .map(|capability| {
            let availability = evaluate_capability(snapshot, capability);
            let fallback = availability.err().map(|reason| capability.fallback(reason));
            CapabilityStatus {
                capability,
                availability,
                fallback,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_session_supports_send_input_and_maps_unwired_fallbacks() {
        assert_eq!(desktop(), Desktop::Windows);
        assert_eq!(
            insertion_facility(),
            Some(InsertionFacility::WindowsSendInput)
        );

        let snapshot = SessionSnapshot::interactive_default();
        assert_eq!(
            evaluate_capability(&snapshot, Capability::Microphone),
            Ok(())
        );
        assert_eq!(
            evaluate_capability(&snapshot, Capability::TextInsertion),
            Ok(())
        );

        let report = capability_report(&snapshot);
        assert_eq!(report.len(), ALL_CAPABILITIES.len());

        let expected_fallbacks = [
            (Capability::GlobalShortcuts, Fallback::UseAppControls),
            (Capability::ExplicitCopy, Fallback::SelectTextManually),
            (
                Capability::LocalClipboardLease,
                Fallback::SelectTextManually,
            ),
            (
                Capability::PermissionSettings,
                Fallback::OpenSystemSettingsManually,
            ),
            (Capability::SystemTray, Fallback::OpenFromDock),
            (Capability::LaunchAtLogin, Fallback::LaunchManually),
            (Capability::PlaybackVolume, Fallback::AdjustPlaybackManually),
            (Capability::MediaPause, Fallback::PauseMediaManually),
        ];

        for (capability, expected) in expected_fallbacks {
            let status = report
                .iter()
                .find(|entry| entry.capability == capability)
                .unwrap();
            assert_eq!(status.availability, Err(Unavailable::Unsupported));
            assert_eq!(status.fallback, Some(expected));
        }
    }

    #[test]
    fn locked_or_non_interactive_sessions_fail_closed_with_retry_fallback() {
        let locked = SessionSnapshot {
            session_locked: true,
            ..SessionSnapshot::interactive_default()
        };
        assert_eq!(
            evaluate_capability(&locked, Capability::TextInsertion),
            Err(Unavailable::TemporarilyUnavailable)
        );
        assert_eq!(
            Capability::TextInsertion
                .fallback(evaluate_capability(&locked, Capability::TextInsertion).unwrap_err()),
            Fallback::Retry
        );
        assert_eq!(
            evaluate_authorization(&locked, Permission::TextInsertion),
            Err(Unavailable::TemporarilyUnavailable)
        );

        let headless = SessionSnapshot::non_interactive();
        assert_eq!(
            evaluate_capability(&headless, Capability::Microphone),
            Err(Unavailable::TemporarilyUnavailable)
        );
        assert_eq!(
            evaluate_capability(&headless, Capability::TextInsertion),
            Err(Unavailable::TemporarilyUnavailable)
        );
    }

    #[test]
    fn denied_permissions_map_to_review_permission_fallback() {
        let denied = SessionSnapshot {
            microphone_access: Authorization::Denied,
            text_insertion_access: Authorization::Restricted,
            ..SessionSnapshot::interactive_default()
        };
        assert_eq!(
            evaluate_capability(&denied, Capability::Microphone),
            Err(Unavailable::PermissionRequired(Permission::Microphone))
        );
        assert_eq!(
            Capability::Microphone
                .fallback(evaluate_capability(&denied, Capability::Microphone).unwrap_err()),
            Fallback::ReviewPermission(Permission::Microphone)
        );
        assert_eq!(
            evaluate_capability(&denied, Capability::TextInsertion),
            Err(Unavailable::PermissionRequired(Permission::TextInsertion))
        );
    }
}
