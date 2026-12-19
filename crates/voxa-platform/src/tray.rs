//! Portable system-tray (status item) contract and controller.
//!
//! A tray restores the dashboard when the window is closed without keeping a
//! foreground window open. Providers whose desktop has no tray support fail
//! closed with `Unavailable::Unsupported`; [`Capability::SystemTray`] maps that
//! to [`Fallback::OpenFromDock`] so the app stays reachable from the Dock and
//! application switcher instead of hiding itself with no way back.
//!
//! The backend owns native menu/window objects and must invoke the supplied
//! action callback on its owning thread outside registration calls.

use crate::{Capability, Fallback, Unavailable};

/// Explicit user actions exposed by the system tray menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// Show the dashboard, restoring a closed window when needed.
    OpenDashboard,
    /// Quit the application and release its services.
    Quit,
}

/// Platform-specific tray implementation.
pub trait TrayBackend {
    /// Opaque native handle owned by the controller until uninstall/drop.
    type Handle;

    /// Passive check for tray/menu-bar support in the current session.
    fn availability(&self) -> Result<(), Unavailable>;

    /// Install the tray menu. Invoke `on_action` for user selections.
    fn install(
        &mut self,
        on_action: Box<dyn FnMut(TrayAction) + Send + 'static>,
    ) -> Result<Self::Handle, Unavailable>;

    /// Remove a previously installed tray and drop its native resources.
    fn uninstall(&mut self, handle: Self::Handle);
}

/// Owns at most one installed tray handle and maps unsupported desktops to a
/// usable Dock/dashboard fallback.
pub struct TrayController<B: TrayBackend> {
    backend: B,
    handle: Option<B::Handle>,
}

impl<B: TrayBackend> TrayController<B> {
    pub const fn new(backend: B) -> Self {
        Self {
            backend,
            handle: None,
        }
    }

    pub const fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn is_installed(&self) -> bool {
        self.handle.is_some()
    }

    /// UI fallback when the current desktop cannot provide a tray, or `None`
    /// when the backend is available.
    pub fn fallback(&self) -> Option<Fallback> {
        self.backend
            .availability()
            .err()
            .map(|reason| Capability::SystemTray.fallback(reason))
    }

    /// Install the tray once. Repeated calls while installed are no-ops.
    pub fn install(
        &mut self,
        on_action: Box<dyn FnMut(TrayAction) + Send + 'static>,
    ) -> Result<(), Unavailable> {
        if self.handle.is_some() {
            return Ok(());
        }
        self.backend.availability()?;
        let handle = self.backend.install(on_action)?;
        self.handle = Some(handle);
        Ok(())
    }

    /// Remove the tray if installed. Idempotent.
    pub fn uninstall(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.backend.uninstall(handle);
        }
    }
}

impl<B: TrayBackend> Drop for TrayController<B> {
    fn drop(&mut self) {
        self.uninstall();
    }
}
