//! Desktop startup guards and tray/menu integration helpers.
//!
//! These helpers are independent of GPUI rendering so they can be unit-tested
//! deterministically. The host calls them on the main thread during startup.

use std::sync::{Arc, Mutex};
use voxa_platform::{
    Unavailable,
    instance::SingleInstance,
    tray::{TrayAction, TrayBackend, TrayController},
};

/// Decide how the host exposes its system menu. Unsupported desktops return a
/// [`TrayInstallOutcome::Fallback`] instead of failing startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayInstallOutcome {
    Installed,
    Fallback(Unavailable),
}

/// Install a tray if available. A missing tray leaves the dashboard reachable
/// from the Dock and app switcher rather than hiding the app with no recovery.
pub fn install_tray<B: TrayBackend>(
    controller: &mut TrayController<B>,
    on_action: Box<dyn FnMut(TrayAction) + Send + 'static>,
) -> TrayInstallOutcome {
    match controller.install(on_action) {
        Ok(()) => TrayInstallOutcome::Installed,
        Err(reason) => TrayInstallOutcome::Fallback(reason),
    }
}

/// Shared single-instance guard slot kept alive by the desktop host.
pub type InstanceSlot = Arc<Mutex<Option<SingleInstance>>>;

/// Translate a login-registration result into a privacy-safe user note.
pub fn login_failure_note(reason: Unavailable) -> &'static str {
    match reason {
        Unavailable::Unsupported => {
            "Launch at login is unavailable on this desktop. Start Voxa manually."
        }
        Unavailable::TemporarilyUnavailable => {
            "Could not update login registration. Check System Settings or try again."
        }
        Unavailable::PermissionRequired(_) => {
            "Allow Voxa in System Settings to register for login."
        }
        Unavailable::ShortcutInUse => "Login registration is busy. Try again.",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use voxa_platform::{
        Capability, Fallback,
        instance::{SingleInstance, SingleInstanceError},
    };

    #[test]
    fn login_failure_notes_are_redacted_and_actionable() {
        for (reason, expected) in [
            (Unavailable::Unsupported, "manually"),
            (Unavailable::TemporarilyUnavailable, "try again"),
            (
                Unavailable::PermissionRequired(voxa_platform::Permission::TextInsertion),
                "Settings",
            ),
        ] {
            assert!(login_failure_note(reason).contains(expected));
        }
    }

    struct MockTray {
        available: Result<(), Unavailable>,
    }

    impl TrayBackend for MockTray {
        type Handle = ();

        fn availability(&self) -> Result<(), Unavailable> {
            self.available
        }

        fn install(
            &mut self,
            _on_action: Box<dyn FnMut(TrayAction) + Send + 'static>,
        ) -> Result<(), Unavailable> {
            self.available
        }

        fn uninstall(&mut self, _: ()) {}
    }

    #[test]
    fn tray_install_reports_fallback_without_failing_startup() {
        let mut controller = TrayController::new(MockTray {
            available: Err(Unavailable::Unsupported),
        });
        assert_eq!(
            install_tray(&mut controller, Box::new(|_| {})),
            TrayInstallOutcome::Fallback(Unavailable::Unsupported)
        );
        assert_eq!(controller.fallback(), Some(Fallback::OpenFromDock));
        assert!(!controller.is_installed());

        let mut installed = TrayController::new(MockTray { available: Ok(()) });
        assert_eq!(
            install_tray(&mut installed, Box::new(|_| {})),
            TrayInstallOutcome::Installed
        );
        assert!(installed.is_installed());
    }

    #[test]
    fn single_instance_rejects_second_acquisition_until_drop() {
        let path =
            std::env::temp_dir().join(format!("voxa-gpui-instance-{}.lock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let first = SingleInstance::acquire(&path).unwrap();
        assert_eq!(
            SingleInstance::acquire(&path).unwrap_err(),
            SingleInstanceError::AlreadyRunning
        );
        drop(first);
        let _ = SingleInstance::acquire(&path).unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tray_actions_map_to_open_dashboard_and_quit() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let mut callback: Box<dyn FnMut(TrayAction) + Send + 'static> =
            Box::new(move |action| recorded.lock().unwrap().push(action));
        callback(TrayAction::OpenDashboard);
        callback(TrayAction::Quit);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![TrayAction::OpenDashboard, TrayAction::Quit]
        );
        assert_eq!(
            Capability::SystemTray.fallback(Unavailable::Unsupported),
            Fallback::OpenFromDock
        );
    }
}
