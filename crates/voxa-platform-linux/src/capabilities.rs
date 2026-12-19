//! Passive discovery of Linux compositor, X11 extension and xdg-desktop-portal
//! capabilities.
//!
//! Probes inspect only the selected backend and never trigger user consent
//! dialogs or modify desktop state.

use crate::session::{SessionBackend, SessionEnv, SessionInfo, detect_session};
use voxa_platform::{
    Authorization, Capability, Fallback, Permission, Unavailable, insertion::InsertionFacility,
    permissions::Desktop,
};

/// `org.freedesktop.portal.RemoteDesktop` `AvailableDeviceTypes` bit for keyboard.
pub const REMOTE_DESKTOP_KEYBOARD_DEVICE: u32 = 1 << 0;

/// Passive availability of a versioned `xdg-desktop-portal` interface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PortalInterface {
    #[default]
    Unavailable,
    Available {
        version: u32,
    },
}

impl PortalInterface {
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available { .. })
    }
}

/// Passive availability of `org.freedesktop.portal.RemoteDesktop`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RemoteDesktopPortal {
    #[default]
    Unavailable,
    Available {
        version: u32,
        available_device_types: u32,
    },
}

impl RemoteDesktopPortal {
    /// True when the portal is reachable and advertises keyboard injection.
    pub const fn supports_keyboard(self) -> bool {
        match self {
            Self::Unavailable => false,
            Self::Available {
                available_device_types,
                ..
            } => available_device_types & REMOTE_DESKTOP_KEYBOARD_DEVICE != 0,
        }
    }
}

/// Passive capabilities observed on an X11 display session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct X11Capabilities {
    pub display_openable: bool,
    pub xtest_available: bool,
    pub xfixes_available: bool,
    pub clipboard_available: bool,
    pub global_shortcuts_available: bool,
}

/// Passive capabilities observed on a Wayland session and its desktop portals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaylandCapabilities {
    pub display_connectable: bool,
    pub dbus_session_available: bool,
    pub portal_service_available: bool,
    pub remote_desktop: RemoteDesktopPortal,
    /// Current passive authorization state for an active RemoteDesktop session.
    /// Defaults to [`Authorization::NotDetermined`] until granted.
    pub remote_desktop_authorization: Authorization,
    pub global_shortcuts: PortalInterface,
    pub clipboard_available: bool,
    /// Local-only temporary clipboard leasing is fail-closed on Wayland unless
    /// a compositor-supported ownership mechanism is explicitly available.
    pub local_clipboard_lease_available: bool,
}

impl Default for WaylandCapabilities {
    fn default() -> Self {
        Self {
            display_connectable: false,
            dbus_session_available: false,
            portal_service_available: false,
            remote_desktop: RemoteDesktopPortal::Unavailable,
            remote_desktop_authorization: Authorization::NotDetermined,
            global_shortcuts: PortalInterface::Unavailable,
            clipboard_available: false,
            local_clipboard_lease_available: false,
        }
    }
}

/// Session-independent Linux host capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemCapabilities {
    pub microphone: Result<Authorization, Unavailable>,
    pub autostart_available: bool,
    pub permission_settings_available: bool,
    pub playback_volume_available: bool,
    pub media_pause_available: bool,
}

impl Default for SystemCapabilities {
    fn default() -> Self {
        Self {
            microphone: Err(Unavailable::Unsupported),
            autostart_available: false,
            permission_settings_available: false,
            playback_volume_available: false,
            media_pause_available: false,
        }
    }
}

/// Complete passive capability snapshot for the current Linux session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinuxCapabilities {
    pub session: SessionInfo,
    pub x11: Option<X11Capabilities>,
    pub wayland: Option<WaylandCapabilities>,
    pub system: SystemCapabilities,
}

impl LinuxCapabilities {
    /// Active portable [`Desktop`], or `None` when headless/unavailable.
    pub const fn desktop(&self) -> Option<Desktop> {
        self.session.desktop()
    }

    /// True when the Wayland RemoteDesktop portal is reachable and supports keyboard input.
    pub const fn wayland_remote_desktop_available(&self) -> bool {
        match self.wayland {
            Some(wayland) => {
                wayland.display_connectable
                    && wayland.dbus_session_available
                    && wayland.portal_service_available
                    && wayland.remote_desktop.supports_keyboard()
            }
            None => false,
        }
    }

    /// True when the Wayland GlobalShortcuts portal is reachable.
    pub const fn wayland_global_shortcuts_available(&self) -> bool {
        match self.wayland {
            Some(wayland) => {
                wayland.display_connectable
                    && wayland.dbus_session_available
                    && wayland.portal_service_available
                    && wayland.global_shortcuts.is_available()
            }
            None => false,
        }
    }

    /// Select the native text insertion facility for this session, or `None`
    /// when automatic insertion is unavailable and manual copy is required.
    pub fn insertion_facility(&self) -> Option<InsertionFacility> {
        match self.session.backend {
            SessionBackend::X11 => {
                let x11 = self.x11?;
                if x11.display_openable && x11.xtest_available {
                    InsertionFacility::select(Desktop::X11, false)
                } else {
                    None
                }
            }
            SessionBackend::Wayland => {
                InsertionFacility::select(Desktop::Wayland, self.wayland_remote_desktop_available())
            }
            SessionBackend::Unavailable => None,
        }
    }

    /// Passive permission query matching [`voxa_platform::Permissions::authorization`].
    pub fn authorization(&self, permission: Permission) -> Result<Authorization, Unavailable> {
        match permission {
            Permission::Microphone => self.system.microphone,
            Permission::TextInsertion => match self.session.backend {
                SessionBackend::Unavailable => Err(Unavailable::Unsupported),
                SessionBackend::X11 => match self.x11 {
                    Some(x11) if x11.display_openable && x11.xtest_available => {
                        Ok(Authorization::Granted)
                    }
                    Some(x11) if !x11.display_openable => Err(Unavailable::TemporarilyUnavailable),
                    _ => Err(Unavailable::Unsupported),
                },
                SessionBackend::Wayland => match self.wayland {
                    Some(wayland) if !wayland.display_connectable => {
                        Err(Unavailable::TemporarilyUnavailable)
                    }
                    Some(wayland) if self.wayland_remote_desktop_available() => {
                        Ok(wayland.remote_desktop_authorization)
                    }
                    _ => Err(Unavailable::Unsupported),
                },
            },
        }
    }

    /// Passive capability probe matching [`voxa_platform::Platform::probe`].
    pub fn probe(&self, capability: Capability) -> Result<(), Unavailable> {
        match capability {
            Capability::Microphone => match self.system.microphone {
                Ok(Authorization::Granted) => Ok(()),
                Ok(Authorization::NotDetermined | Authorization::Denied) => {
                    Err(Unavailable::PermissionRequired(Permission::Microphone))
                }
                Ok(Authorization::Restricted) => Err(Unavailable::Unsupported),
                Err(error) => Err(error),
            },
            Capability::TextInsertion => match self.authorization(Permission::TextInsertion) {
                Ok(Authorization::Granted) => Ok(()),
                Ok(Authorization::NotDetermined | Authorization::Denied) => {
                    Err(Unavailable::PermissionRequired(Permission::TextInsertion))
                }
                Ok(Authorization::Restricted) => Err(Unavailable::Unsupported),
                Err(error) => Err(error),
            },
            Capability::GlobalShortcuts => match self.session.backend {
                SessionBackend::Unavailable => Err(Unavailable::Unsupported),
                SessionBackend::X11 => match self.x11 {
                    Some(x11) if !x11.display_openable => Err(Unavailable::TemporarilyUnavailable),
                    Some(x11) if x11.global_shortcuts_available => Ok(()),
                    _ => Err(Unavailable::Unsupported),
                },
                SessionBackend::Wayland => match self.wayland {
                    Some(wayland) if !wayland.display_connectable => {
                        Err(Unavailable::TemporarilyUnavailable)
                    }
                    Some(_) if self.wayland_global_shortcuts_available() => Ok(()),
                    _ => Err(Unavailable::Unsupported),
                },
            },
            Capability::ExplicitCopy => match self.session.backend {
                SessionBackend::Unavailable => Err(Unavailable::Unsupported),
                SessionBackend::X11 => match self.x11 {
                    Some(x11) if !x11.display_openable => Err(Unavailable::TemporarilyUnavailable),
                    Some(x11) if x11.clipboard_available => Ok(()),
                    _ => Err(Unavailable::Unsupported),
                },
                SessionBackend::Wayland => match self.wayland {
                    Some(wayland) if !wayland.display_connectable => {
                        Err(Unavailable::TemporarilyUnavailable)
                    }
                    Some(wayland) if wayland.clipboard_available => Ok(()),
                    _ => Err(Unavailable::Unsupported),
                },
            },
            Capability::LocalClipboardLease => match self.session.backend {
                SessionBackend::Unavailable => Err(Unavailable::Unsupported),
                SessionBackend::X11 => match self.x11 {
                    Some(x11) if !x11.display_openable => Err(Unavailable::TemporarilyUnavailable),
                    Some(x11) if x11.clipboard_available && x11.xfixes_available => Ok(()),
                    _ => Err(Unavailable::Unsupported),
                },
                SessionBackend::Wayland => match self.wayland {
                    Some(wayland) if !wayland.display_connectable => {
                        Err(Unavailable::TemporarilyUnavailable)
                    }
                    Some(wayland)
                        if wayland.clipboard_available
                            && wayland.local_clipboard_lease_available =>
                    {
                        Ok(())
                    }
                    _ => Err(Unavailable::Unsupported),
                },
            },
            Capability::PermissionSettings => {
                if self.session.backend != SessionBackend::Unavailable
                    && self.system.permission_settings_available
                {
                    Ok(())
                } else {
                    Err(Unavailable::Unsupported)
                }
            }
            Capability::SystemTray => Err(Unavailable::Unsupported),
            Capability::LaunchAtLogin => {
                if self.session.backend != SessionBackend::Unavailable
                    && self.system.autostart_available
                {
                    Ok(())
                } else {
                    Err(Unavailable::Unsupported)
                }
            }
            Capability::PlaybackVolume => {
                if self.system.playback_volume_available {
                    Ok(())
                } else {
                    Err(Unavailable::Unsupported)
                }
            }
            Capability::MediaPause => {
                if self.system.media_pause_available {
                    Ok(())
                } else {
                    Err(Unavailable::Unsupported)
                }
            }
        }
    }

    /// Return the UI fallback action when `capability` is unavailable, or `None` when ready.
    pub fn fallback(&self, capability: Capability) -> Option<Fallback> {
        self.probe(capability)
            .err()
            .map(|reason| capability.fallback(reason))
    }
}

/// Injectable passive probe interface for live Linux discovery and deterministic tests.
pub trait CapabilityProbe {
    fn probe_env(&self) -> SessionEnv;
    fn probe_x11(&self, env: &SessionEnv) -> X11Capabilities;
    fn probe_wayland(&self, env: &SessionEnv) -> WaylandCapabilities;
    fn probe_system(&self, env: &SessionEnv, session: SessionInfo) -> SystemCapabilities;

    /// Discover capabilities for the active backend only.
    ///
    /// X11 is never probed on Wayland (including XWayland), and Wayland/portals
    /// are never probed on X11. Headless sessions probe neither display backend.
    fn discover(&self) -> LinuxCapabilities {
        let env = self.probe_env();
        let session = detect_session(&env);
        let (x11, wayland) = match session.backend {
            SessionBackend::X11 => (Some(self.probe_x11(&env)), None),
            SessionBackend::Wayland => (None, Some(self.probe_wayland(&env))),
            SessionBackend::Unavailable => (None, None),
        };
        let system = self.probe_system(&env, session);
        LinuxCapabilities {
            session,
            x11,
            wayland,
            system,
        }
    }
}

/// Live OS probe. On Linux, loads only the selected backend's libraries via
/// `dlopen` and queries passive metadata. On non-Linux hosts, reports
/// unavailable capabilities safely without crashing.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProbe;

impl CapabilityProbe for SystemProbe {
    fn probe_env(&self) -> SessionEnv {
        SessionEnv::from_env()
    }

    fn probe_x11(&self, env: &SessionEnv) -> X11Capabilities {
        #[cfg(target_os = "linux")]
        {
            crate::native::probe_x11(env)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = env;
            X11Capabilities::default()
        }
    }

    fn probe_wayland(&self, env: &SessionEnv) -> WaylandCapabilities {
        #[cfg(target_os = "linux")]
        {
            crate::native::probe_wayland(env)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = env;
            WaylandCapabilities::default()
        }
    }

    fn probe_system(&self, env: &SessionEnv, session: SessionInfo) -> SystemCapabilities {
        #[cfg(target_os = "linux")]
        {
            crate::native::probe_system(env, session)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (env, session);
            SystemCapabilities::default()
        }
    }
}

/// Deterministic, mutable probe for testing X11, Wayland, portal unavailability,
/// revocation, and headless sessions on any host OS.
#[derive(Debug, Clone, Default)]
pub struct StaticProbe {
    pub env: SessionEnv,
    pub x11: X11Capabilities,
    pub wayland: WaylandCapabilities,
    pub system: SystemCapabilities,
}

impl CapabilityProbe for StaticProbe {
    fn probe_env(&self) -> SessionEnv {
        self.env.clone()
    }

    fn probe_x11(&self, _env: &SessionEnv) -> X11Capabilities {
        self.x11
    }

    fn probe_wayland(&self, _env: &SessionEnv) -> WaylandCapabilities {
        self.wayland
    }

    fn probe_system(&self, _env: &SessionEnv, _session: SessionInfo) -> SystemCapabilities {
        self.system
    }
}
