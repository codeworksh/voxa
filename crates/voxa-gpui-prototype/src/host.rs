//! Testable desktop host controller for tray restoration, single-instance
//! gating and explicit launch-at-login wiring.
//!
//! The GPUI host in [`crate::desktop`] owns concrete platform adapters; this
//! module keeps orchestration logic deterministic so tests can exercise
//! reopening a closed dashboard, the no-tray fallback and login failures
//! without requiring AppKit or a live desktop session.

use std::{cell::RefCell, sync::Mutex};
use voxa_core::{ApplicationLifecycle, ReopenAction};
use voxa_platform::{Fallback, instance::SingleInstance};
#[cfg(test)]
use voxa_platform::{
    SystemIntegration, Unavailable,
    tray::{TrayAction, TrayBackend, TrayController},
};

/// Concrete result of restoring or focusing the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowRestoreOutcome {
    Created,
    Focused,
    IgnoredQuitting,
}

pub trait WindowSurface {
    fn create_dashboard(&mut self) -> bool;
    fn focus_dashboard(&mut self) -> bool;
}

/// Portable state owner for dashboard reopening. Holds the host's shared
/// lifecycle reference so services are preserved across close/reopen.
pub struct ReopenController<'a> {
    lifecycle: &'a RefCell<ApplicationLifecycle>,
}

impl<'a> ReopenController<'a> {
    pub fn new(lifecycle: &'a RefCell<ApplicationLifecycle>) -> Self {
        Self { lifecycle }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn is_window_open(&self) -> bool {
        self.lifecycle.borrow().is_window_open()
    }

    /// Close the dashboard without stopping services. Windows remain hidden
    /// and the tray can restore the same core session.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn close_dashboard(&mut self) {
        self.lifecycle.borrow_mut().close_window();
    }

    /// Restore or focus the dashboard exactly once using existing services.
    pub fn reopen(&mut self, surface: &mut impl WindowSurface) -> WindowRestoreOutcome {
        let action = self.lifecycle.borrow_mut().reopen_window();
        match action {
            ReopenAction::CreateWindow => {
                if surface.create_dashboard() {
                    WindowRestoreOutcome::Created
                } else {
                    // Roll back the lifecycle open flag so a later retry can
                    // create the window again.
                    self.lifecycle.borrow_mut().close_window();
                    WindowRestoreOutcome::Focused
                }
            }
            ReopenAction::FocusExisting => {
                if surface.focus_dashboard() {
                    WindowRestoreOutcome::Focused
                } else {
                    // The lifecycle believed a window was open but the surface
                    // reports it gone. Recreate it without restarting services.
                    self.lifecycle.borrow_mut().close_window();
                    let mut retry = ReopenController::new(self.lifecycle);
                    if retry.reopen(surface) == WindowRestoreOutcome::Created {
                        WindowRestoreOutcome::Created
                    } else {
                        WindowRestoreOutcome::Focused
                    }
                }
            }
            ReopenAction::Ignore => WindowRestoreOutcome::IgnoredQuitting,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn begin_quit(&mut self) -> bool {
        self.lifecycle.borrow_mut().begin_quit().is_some()
    }
}

/// Result of acquiring the single-instance lock at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceStartup {
    Primary,
    AlreadyRunning,
    Unavailable,
}

/// Try to acquire the single-instance lock, keeping the guard alive when this
/// process becomes the primary instance. A second process exits quietly.
pub fn startup_single_instance(
    slot: &Mutex<Option<SingleInstance>>,
    path: Option<&std::path::Path>,
) -> InstanceStartup {
    let mut slot = match slot.lock() {
        Ok(slot) => slot,
        Err(poisoned) => poisoned.into_inner(),
    };
    if slot.is_some() {
        return InstanceStartup::Primary;
    }
    let result = match path {
        Some(path) => SingleInstance::acquire(path),
        None => SingleInstance::acquire_default(),
    };
    match result {
        Ok(guard) => {
            *slot = Some(guard);
            InstanceStartup::Primary
        }
        Err(voxa_platform::instance::SingleInstanceError::AlreadyRunning) => {
            InstanceStartup::AlreadyRunning
        }
        Err(_) => InstanceStartup::Unavailable,
    }
}

/// Observable tray lifecycle and fallback state for a host.
#[cfg(test)]
pub struct TrayHost<B: TrayBackend> {
    controller: TrayController<B>,
    fallback: Option<Fallback>,
}

#[cfg(test)]
impl<B: TrayBackend> TrayHost<B> {
    pub fn new(backend: B) -> Self {
        Self {
            controller: TrayController::new(backend),
            fallback: None,
        }
    }

    /// Install the tray menu. Unsupported desktops keep the Dock fallback and
    /// never prevent startup.
    pub fn start(&mut self) -> Result<(), Fallback> {
        let action = self.controller.install(Box::new(|_| {}));
        match action {
            Ok(()) => Ok(()),
            Err(reason) => {
                let fallback = voxa_platform::Capability::SystemTray.fallback(reason);
                self.fallback = Some(fallback);
                Err(fallback)
            }
        }
    }

    pub fn fallback(&self) -> Option<Fallback> {
        self.fallback
    }

    pub fn is_installed(&self) -> bool {
        self.controller.is_installed()
    }

    pub fn stop(&mut self) {
        self.controller.uninstall();
    }
}

#[cfg(test)]
impl<B: TrayBackend> Drop for TrayHost<B> {
    fn drop(&mut self) {
        self.controller.uninstall();
    }
}

/// Explicit login registration controller used by settings and startup sync.
/// Failures never alter the persisted value and produce static user copy.
#[cfg(test)]
pub struct LoginRegistration<P: SystemIntegration> {
    platform: P,
    last_error: Option<Unavailable>,
}

#[cfg(test)]
impl<P: SystemIntegration> LoginRegistration<P> {
    pub fn new(platform: P) -> Self {
        Self {
            platform,
            last_error: None,
        }
    }

    /// Passive current state for syncing the UI at startup.
    pub fn current(&self) -> Result<bool, Unavailable> {
        self.platform.launch_at_login()
    }

    /// Apply an explicit toggle. Success returns the verified current state.
    pub fn set(&mut self, enabled: bool) -> Result<bool, Unavailable> {
        match self.platform.set_launch_at_login(enabled) {
            Ok(()) => match self.platform.launch_at_login() {
                Ok(actual) => {
                    self.last_error = None;
                    Ok(actual)
                }
                Err(error) => {
                    self.last_error = Some(error);
                    Err(error)
                }
            },
            Err(error) => {
                self.last_error = Some(error);
                Err(error)
            }
        }
    }

    pub fn last_error(&self) -> Option<Unavailable> {
        self.last_error
    }
}

/// Track whether the dashboard can be safely hidden when a tray exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseBehavior {
    KeepRunningInTray,
    KeepDashboardVisible { fallback: Fallback },
}

pub fn close_behavior(tray_installed: bool) -> CloseBehavior {
    if tray_installed {
        CloseBehavior::KeepRunningInTray
    } else {
        CloseBehavior::KeepDashboardVisible {
            fallback: Fallback::OpenFromDock,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };
    use voxa_core::lifecycle::Services;
    use voxa_platform::{
        Authorization, Capability, Clipboard, Permission, Platform, Restoration, Shortcut,
        Shortcuts,
    };

    struct MemoryTray {
        availability: Result<(), Unavailable>,
        installed: Arc<AtomicBool>,
    }

    impl MemoryTray {
        fn available() -> Self {
            Self {
                availability: Ok(()),
                installed: Arc::new(AtomicBool::new(false)),
            }
        }

        fn unavailable() -> Self {
            Self {
                availability: Err(Unavailable::Unsupported),
                installed: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    impl TrayBackend for MemoryTray {
        type Handle = Arc<AtomicBool>;

        fn availability(&self) -> Result<(), Unavailable> {
            self.availability
        }

        fn install(
            &mut self,
            _on_action: Box<dyn FnMut(TrayAction) + Send + 'static>,
        ) -> Result<Self::Handle, Unavailable> {
            self.availability?;
            self.installed.store(true, Ordering::SeqCst);
            Ok(Arc::clone(&self.installed))
        }

        fn uninstall(&mut self, handle: Self::Handle) {
            handle.store(false, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    struct MockWindow {
        created: usize,
        focused: usize,
        fail_create: bool,
        fail_focus: bool,
    }

    impl WindowSurface for MockWindow {
        fn create_dashboard(&mut self) -> bool {
            self.created += 1;
            !self.fail_create
        }

        fn focus_dashboard(&mut self) -> bool {
            self.focused += 1;
            !self.fail_focus
        }
    }

    fn lifecycle() -> RefCell<ApplicationLifecycle> {
        let services = Services::start(Vec::new(), Duration::from_secs(1)).unwrap();
        RefCell::new(ApplicationLifecycle::new(services))
    }

    #[test]
    fn closed_dashboard_is_restored_from_tray_menu_and_focuses_existing_window() {
        let lifecycle = lifecycle();
        let mut controller = ReopenController::new(&lifecycle);
        let mut window = MockWindow::default();
        controller.close_dashboard();
        assert!(!controller.is_window_open());

        assert_eq!(
            controller.reopen(&mut window),
            WindowRestoreOutcome::Created
        );
        assert_eq!(window.created, 1);
        assert!(controller.is_window_open());

        assert_eq!(
            controller.reopen(&mut window),
            WindowRestoreOutcome::Focused
        );
        assert_eq!(window.focused, 1);
        assert_eq!(window.created, 1);

        controller.close_dashboard();
        assert_eq!(
            controller.reopen(&mut window),
            WindowRestoreOutcome::Created
        );
        assert_eq!(window.created, 2);

        assert!(controller.begin_quit());
        assert_eq!(
            controller.reopen(&mut window),
            WindowRestoreOutcome::IgnoredQuitting
        );
        assert_eq!(window.created, 2);
    }

    #[test]
    fn failed_window_creation_rolls_back_open_flag_for_retry() {
        let lifecycle = lifecycle();
        let mut controller = ReopenController::new(&lifecycle);
        let mut window = MockWindow {
            fail_create: true,
            ..Default::default()
        };
        controller.close_dashboard();
        let _ = controller.reopen(&mut window);
        assert!(!controller.is_window_open());

        window.fail_create = false;
        assert_eq!(
            controller.reopen(&mut window),
            WindowRestoreOutcome::Created
        );
        assert_eq!(window.created, 2);
    }

    #[test]
    fn focus_failure_recreates_dashboard_without_restarting_services() {
        let lifecycle = lifecycle();
        let mut controller = ReopenController::new(&lifecycle);
        let mut window = MockWindow {
            fail_focus: true,
            ..Default::default()
        };
        assert_eq!(
            controller.reopen(&mut window),
            WindowRestoreOutcome::Created
        );
        assert_eq!(window.focused, 1);
        assert_eq!(window.created, 1);
    }

    #[test]
    fn second_launch_is_rejected_while_first_instance_guard_is_held() {
        let path =
            std::env::temp_dir().join(format!("voxa-host-instance-{}.lock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let slot = Mutex::new(None);
        assert_eq!(
            startup_single_instance(&slot, Some(&path)),
            InstanceStartup::Primary
        );
        assert_eq!(
            startup_single_instance(&slot, Some(&path)),
            InstanceStartup::Primary
        );
        assert_eq!(
            voxa_platform::instance::SingleInstance::acquire(&path).unwrap_err(),
            voxa_platform::instance::SingleInstanceError::AlreadyRunning
        );
        *slot.lock().unwrap() = None;
        assert_eq!(
            startup_single_instance(&slot, Some(&path)),
            InstanceStartup::Primary
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tray_unavailable_keeps_dashboard_visible_with_dock_fallback() {
        let mut host = TrayHost::new(MemoryTray::unavailable());
        assert_eq!(host.start(), Err(Fallback::OpenFromDock));
        assert_eq!(host.fallback(), Some(Fallback::OpenFromDock));
        assert!(!host.is_installed());
        assert_eq!(
            close_behavior(host.is_installed()),
            CloseBehavior::KeepDashboardVisible {
                fallback: Fallback::OpenFromDock
            }
        );
    }

    #[test]
    fn installed_tray_allows_background_close_and_uninstalls_on_stop() {
        let mut host = TrayHost::new(MemoryTray::available());
        assert_eq!(host.start(), Ok(()));
        assert_eq!(host.fallback(), None);
        assert!(host.is_installed());
        assert_eq!(
            close_behavior(host.is_installed()),
            CloseBehavior::KeepRunningInTray
        );
        host.stop();
        assert!(!host.is_installed());
        assert_eq!(
            close_behavior(host.is_installed()),
            CloseBehavior::KeepDashboardVisible {
                fallback: Fallback::OpenFromDock
            }
        );
    }

    #[derive(Default)]
    struct MockLoginPlatform {
        enabled: bool,
        calls: Vec<bool>,
        fail: Option<Unavailable>,
        supported: bool,
    }

    impl Platform for MockLoginPlatform {
        fn probe(&self, _: Capability) -> Result<(), Unavailable> {
            Ok(())
        }
    }
    impl voxa_platform::Permissions for MockLoginPlatform {
        fn authorization(&self, _: Permission) -> Result<Authorization, Unavailable> {
            Ok(Authorization::Granted)
        }
        fn request_permission(&mut self, _: Permission) -> Result<(), Unavailable> {
            Ok(())
        }
    }
    impl Shortcuts for MockLoginPlatform {
        type Registration = ();
        fn register(&mut self, _: Shortcut) -> Result<(), Unavailable> {
            Ok(())
        }
    }
    impl Clipboard for MockLoginPlatform {
        type Lease = ();
        fn copy(&mut self, _: &str) -> Result<(), Unavailable> {
            Ok(())
        }
        fn stage_local(&mut self, _: &str) -> Result<(), Unavailable> {
            Ok(())
        }
        fn is_current(&mut self, _: &()) -> Result<bool, Unavailable> {
            Ok(true)
        }
        fn restore_if_current(&mut self, _: ()) -> Result<Restoration, Unavailable> {
            Ok(Restoration::Restored)
        }
    }
    impl SystemIntegration for MockLoginPlatform {
        fn open_permission_settings(&mut self, _: Permission) -> Result<(), Unavailable> {
            Ok(())
        }
        fn launch_at_login(&self) -> Result<bool, Unavailable> {
            if self.supported {
                Ok(self.enabled)
            } else {
                Err(Unavailable::Unsupported)
            }
        }
        fn set_launch_at_login(&mut self, enabled: bool) -> Result<(), Unavailable> {
            if let Some(error) = self.fail {
                return Err(error);
            }
            self.calls.push(enabled);
            self.enabled = enabled;
            Ok(())
        }
    }

    #[test]
    fn login_registration_toggles_twice_and_syncs_verified_state() {
        let mut login = LoginRegistration::new(MockLoginPlatform {
            supported: true,
            ..Default::default()
        });
        assert_eq!(login.current(), Ok(false));
        assert_eq!(login.set(true), Ok(true));
        assert_eq!(login.set(false), Ok(false));
        assert_eq!(login.set(false), Ok(false));
        assert_eq!(login.current(), Ok(false));
    }

    #[test]
    fn login_registration_failure_leaves_state_unchanged_and_redacts_error() {
        let mut login = LoginRegistration::new(MockLoginPlatform {
            supported: true,
            fail: Some(Unavailable::TemporarilyUnavailable),
            ..Default::default()
        });
        assert_eq!(login.set(true), Err(Unavailable::TemporarilyUnavailable));
        assert_eq!(login.current(), Ok(false));
        assert_eq!(
            login.last_error(),
            Some(Unavailable::TemporarilyUnavailable)
        );
        assert_eq!(
            voxa_platform::Capability::LaunchAtLogin.fallback(Unavailable::TemporarilyUnavailable),
            Fallback::Retry
        );
        assert_eq!(
            voxa_platform::Capability::LaunchAtLogin.fallback(Unavailable::Unsupported),
            Fallback::LaunchManually
        );
    }
}
