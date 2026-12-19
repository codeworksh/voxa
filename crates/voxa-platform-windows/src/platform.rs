//! Windows implementation of [`voxa_platform::Platform`].
//!
//! Uses a passive session probe so every [`Platform::probe`] and
//! [`Permissions::authorization`] call reflects live desktop state without
//! prompting or caching authorization decisions.

use crate::capabilities::{
    ALL_CAPABILITIES, CapabilityStatus, SessionSnapshot, desktop, evaluate_authorization,
    evaluate_capability, insertion_facility,
};
use crate::launch_at_login::{LaunchAtLogin, RegistryOps};
use voxa_platform::{
    Authorization, Capability, Clipboard, Permission, Permissions, Platform, Restoration, Shortcut,
    Shortcuts, SystemIntegration, Unavailable, insertion::InsertionFacility, permissions::Desktop,
};

/// Passive source of current Windows session state.
pub trait SessionProbe {
    fn snapshot(&self) -> SessionSnapshot;
}

impl<F> SessionProbe for F
where
    F: Fn() -> SessionSnapshot,
{
    fn snapshot(&self) -> SessionSnapshot {
        self()
    }
}

/// Default Windows session probe.
///
/// On Windows, queries the live process window station and desktop session
/// passively via Win32 APIs. On non-Windows hosts (e.g. cross-platform tests),
/// reports a non-interactive session by default; tests inject a custom probe
/// via [`WindowsPlatform::with_probe`].
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveWindowsProbe;

impl SessionProbe for LiveWindowsProbe {
    fn snapshot(&self) -> SessionSnapshot {
        #[cfg(target_os = "windows")]
        {
            crate::native::probe_live_session()
        }
        #[cfg(not(target_os = "windows"))]
        {
            SessionSnapshot::non_interactive()
        }
    }
}

/// Opaque shortcut registration handle for Windows global shortcuts.
#[derive(Debug)]
pub struct WindowsShortcutRegistration {
    _private: (),
}

/// Opaque clipboard lease handle for Windows local clipboard staging.
#[derive(Debug)]
pub struct WindowsClipboardLease {
    _private: (),
}

/// Windows platform adapter implementing [`voxa_platform::Platform`].
pub struct WindowsPlatform<P = LiveWindowsProbe, L: crate::launch_at_login::LaunchOps = RegistryOps>
{
    probe: P,
    launch: LaunchAtLogin<L>,
}

impl WindowsPlatform<LiveWindowsProbe, RegistryOps> {
    /// Construct a Windows platform adapter backed by the live OS probe.
    pub fn new() -> Self {
        Self {
            probe: LiveWindowsProbe,
            launch: LaunchAtLogin::default(),
        }
    }
}

impl Default for WindowsPlatform<LiveWindowsProbe, RegistryOps> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: SessionProbe> WindowsPlatform<P, RegistryOps> {
    /// Construct a Windows platform adapter with an injected passive probe.
    pub fn with_probe(probe: P) -> Self {
        Self {
            probe,
            launch: LaunchAtLogin::default(),
        }
    }
}

impl<P: SessionProbe, L: crate::launch_at_login::LaunchOps> WindowsPlatform<P, L> {
    /// Construct a Windows platform adapter with injected probe and login
    /// registration operations for deterministic tests.
    pub const fn with_probe_and_launch(probe: P, launch: LaunchAtLogin<L>) -> Self {
        Self { probe, launch }
    }

    /// Active desktop environment (`Desktop::Windows`).
    pub const fn desktop(&self) -> Desktop {
        desktop()
    }

    /// Native insertion facility (`InsertionFacility::WindowsSendInput`).
    pub fn insertion_facility(&self) -> Option<InsertionFacility> {
        insertion_facility()
    }

    /// Capture a fresh passive snapshot of the current Windows session.
    pub fn session_snapshot(&self) -> SessionSnapshot {
        self.probe.snapshot()
    }

    /// Report availability and fallback actions for every platform capability.
    pub fn capability_report(&self) -> Vec<CapabilityStatus> {
        ALL_CAPABILITIES
            .iter()
            .copied()
            .map(|capability| {
                let availability = self.probe(capability);
                CapabilityStatus {
                    capability,
                    availability,
                    fallback: availability.err().map(|reason| capability.fallback(reason)),
                }
            })
            .collect()
    }
}

impl<P: SessionProbe, L: crate::launch_at_login::LaunchOps> Platform for WindowsPlatform<P, L> {
    fn probe(&self, capability: Capability) -> Result<(), Unavailable> {
        if capability == Capability::LaunchAtLogin {
            // Passive query only: registry access failures fail closed.
            return self.launch.is_enabled().map(|_| ());
        }
        evaluate_capability(&self.probe.snapshot(), capability)
    }
}

impl<P: SessionProbe, L: crate::launch_at_login::LaunchOps> Permissions for WindowsPlatform<P, L> {
    fn authorization(&self, permission: Permission) -> Result<Authorization, Unavailable> {
        evaluate_authorization(&self.probe.snapshot(), permission)
    }

    fn request_permission(&mut self, permission: Permission) -> Result<(), Unavailable> {
        // Win32 desktop apps do not have an in-process OS permission prompt
        // dialog for microphone or UIPI text insertion; users manage access
        // through Windows Settings or destination elevation.
        let _ = self.authorization(permission)?;
        Err(Unavailable::Unsupported)
    }
}

impl<P: SessionProbe, L: crate::launch_at_login::LaunchOps> Shortcuts for WindowsPlatform<P, L> {
    type Registration = WindowsShortcutRegistration;

    fn register(&mut self, _action: Shortcut) -> Result<Self::Registration, Unavailable> {
        Err(Unavailable::Unsupported)
    }
}

impl<P: SessionProbe, L: crate::launch_at_login::LaunchOps> Clipboard for WindowsPlatform<P, L> {
    type Lease = WindowsClipboardLease;

    fn copy(&mut self, _text: &str) -> Result<(), Unavailable> {
        Err(Unavailable::Unsupported)
    }

    fn stage_local(&mut self, _text: &str) -> Result<Self::Lease, Unavailable> {
        Err(Unavailable::Unsupported)
    }

    fn is_current(&mut self, _lease: &Self::Lease) -> Result<bool, Unavailable> {
        Err(Unavailable::Unsupported)
    }

    fn restore_if_current(&mut self, _lease: Self::Lease) -> Result<Restoration, Unavailable> {
        Err(Unavailable::Unsupported)
    }
}

impl<P: SessionProbe, L: crate::launch_at_login::LaunchOps> SystemIntegration
    for WindowsPlatform<P, L>
{
    fn open_permission_settings(&mut self, _permission: Permission) -> Result<(), Unavailable> {
        Err(Unavailable::Unsupported)
    }

    fn launch_at_login(&self) -> Result<bool, Unavailable> {
        self.launch.is_enabled()
    }

    fn set_launch_at_login(&mut self, enabled: bool) -> Result<(), Unavailable> {
        self.launch.set_enabled(enabled)
    }
}
