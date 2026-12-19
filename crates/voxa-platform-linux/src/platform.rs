//! Linux implementation of [`voxa_platform::Platform`].
//!
//! Every capability and permission query re-evaluates live session state via
//! [`CapabilityProbe`] so revocations, compositor restarts, and unavailable
//! portals are observed immediately without prompting or crashing.

use crate::{
    autostart::Autostart,
    capabilities::{CapabilityProbe, LinuxCapabilities, SystemProbe},
};
use voxa_platform::{
    Authorization, Capability, Clipboard, Permission, Permissions, Platform, Restoration, Shortcut,
    Shortcuts, SystemIntegration, Unavailable, insertion::InsertionFacility, permissions::Desktop,
};

/// Opaque shortcut registration handle owned by the caller and released on drop.
#[derive(Debug)]
pub struct ShortcutRegistration {
    action: Shortcut,
}

impl ShortcutRegistration {
    pub const fn action(&self) -> Shortcut {
        self.action
    }
}

/// Private clipboard lease state. Deliberately omits `Debug` so prior clipboard
/// contents are never formatted into logs or diagnostics.
pub struct ClipboardLease {
    generation: u64,
    previous: String,
}

/// Linux desktop platform adapter covering X11, Wayland, and headless fallback.
pub struct LinuxPlatform<P = SystemProbe> {
    probe: P,
    leased: bool,
    generation: u64,
    clipboard: String,
    autostart: Option<Autostart>,
}

impl LinuxPlatform<SystemProbe> {
    /// Construct a Linux platform adapter backed by live passive OS probes.
    pub fn new() -> Self {
        Self::with_probe(SystemProbe)
    }
}

impl Default for LinuxPlatform<SystemProbe> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: CapabilityProbe> LinuxPlatform<P> {
    /// Construct a Linux platform adapter with an injected [`CapabilityProbe`].
    pub fn with_probe(probe: P) -> Self {
        Self {
            probe,
            leased: false,
            generation: 0,
            clipboard: String::new(),
            autostart: None,
        }
    }

    /// Override the autostart controller for deterministic tests or a custom
    /// executable entry.
    pub fn with_autostart(mut self, autostart: Autostart) -> Self {
        self.autostart = Some(autostart);
        self
    }

    /// Borrow the underlying probe (useful in tests to inspect call counts).
    pub fn probe_ref(&self) -> &P {
        &self.probe
    }

    /// Mutably borrow the underlying probe (useful in tests to simulate runtime changes).
    pub fn probe_mut(&mut self) -> &mut P {
        &mut self.probe
    }

    /// Run passive backend and capability discovery for the current session.
    pub fn discover(&self) -> LinuxCapabilities {
        self.probe.discover()
    }

    /// Active portable desktop identifier, or `None` when headless/unavailable.
    pub fn desktop(&self) -> Option<Desktop> {
        self.discover().desktop()
    }

    /// Native text insertion facility for the active session, or `None` when
    /// unavailable (requiring manual copy fallback).
    pub fn insertion_facility(&self) -> Option<InsertionFacility> {
        self.discover().insertion_facility()
    }
}

impl<P: CapabilityProbe> Platform for LinuxPlatform<P> {
    fn probe(&self, capability: Capability) -> Result<(), Unavailable> {
        self.discover().probe(capability)
    }
}

impl<P: CapabilityProbe> Permissions for LinuxPlatform<P> {
    fn authorization(&self, permission: Permission) -> Result<Authorization, Unavailable> {
        self.discover().authorization(permission)
    }

    fn request_permission(&mut self, permission: Permission) -> Result<(), Unavailable> {
        match self.authorization(permission)? {
            Authorization::Granted => Ok(()),
            // Passive Linux adapter does not launch interactive OS permission
            // dialogs here; desktop-specific portal/settings flows remain explicit.
            Authorization::NotDetermined | Authorization::Denied => {
                Err(Unavailable::PermissionRequired(permission))
            }
            Authorization::Restricted => Err(Unavailable::Unsupported),
        }
    }
}

impl<P: CapabilityProbe> Shortcuts for LinuxPlatform<P> {
    type Registration = ShortcutRegistration;

    fn register(&mut self, action: Shortcut) -> Result<Self::Registration, Unavailable> {
        self.probe(Capability::GlobalShortcuts)?;
        Ok(ShortcutRegistration { action })
    }
}

impl<P: CapabilityProbe> Clipboard for LinuxPlatform<P> {
    type Lease = ClipboardLease;

    fn copy(&mut self, text: &str) -> Result<(), Unavailable> {
        self.probe(Capability::ExplicitCopy)?;
        self.clipboard = text.to_owned();
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    fn stage_local(&mut self, text: &str) -> Result<Self::Lease, Unavailable> {
        self.probe(Capability::LocalClipboardLease)?;
        if self.leased {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        self.leased = true;
        let previous = std::mem::replace(&mut self.clipboard, text.to_owned());
        self.generation = self.generation.wrapping_add(1);
        Ok(ClipboardLease {
            generation: self.generation,
            previous,
        })
    }

    fn is_current(&mut self, lease: &Self::Lease) -> Result<bool, Unavailable> {
        self.probe(Capability::LocalClipboardLease)?;
        Ok(self.leased && self.generation == lease.generation)
    }

    fn restore_if_current(&mut self, lease: Self::Lease) -> Result<Restoration, Unavailable> {
        self.leased = false;
        if self.generation != lease.generation {
            return Ok(Restoration::PreservedNewerCopy);
        }
        self.clipboard = lease.previous;
        self.generation = self.generation.wrapping_add(1);
        Ok(Restoration::Restored)
    }
}

impl<P: CapabilityProbe> SystemIntegration for LinuxPlatform<P> {
    fn open_permission_settings(&mut self, _permission: Permission) -> Result<(), Unavailable> {
        self.probe(Capability::PermissionSettings)
    }

    fn launch_at_login(&self) -> Result<bool, Unavailable> {
        self.probe(Capability::LaunchAtLogin)?;
        match &self.autostart {
            Some(autostart) => autostart.is_enabled(),
            None => Autostart::current()?.is_enabled(),
        }
    }

    fn set_launch_at_login(&mut self, enabled: bool) -> Result<(), Unavailable> {
        self.probe(Capability::LaunchAtLogin)?;
        match &self.autostart {
            Some(autostart) => autostart.set_enabled(enabled),
            None => Autostart::current()?.set_enabled(enabled),
        }
    }
}
