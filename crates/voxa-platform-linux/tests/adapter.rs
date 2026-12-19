use std::cell::Cell;
use std::collections::HashMap;
use voxa_platform::{
    Authorization, Capability, Clipboard, Fallback, Permission, Permissions, Platform, Restoration,
    Shortcut, Shortcuts, SystemIntegration, Unavailable,
    insertion::{
        Blocked, Destination, DestinationState, InsertionFacility, InsertionOutcome,
        NativeInsertion, PasteGesture, insert_text,
    },
    permissions::{Access, Desktop, PermissionManager},
};
use voxa_platform_linux::{
    CapabilityProbe, Compositor, LinuxPlatform, PortalInterface, REMOTE_DESKTOP_KEYBOARD_DEVICE,
    RemoteDesktopPortal, SessionBackend, SessionEnv, SessionInfo, StaticProbe, SystemCapabilities,
    WaylandCapabilities, X11Capabilities, detect_session,
};

fn env_from(pairs: &[(&str, &str)]) -> SessionEnv {
    let map: HashMap<&str, &str> = pairs.iter().copied().collect();
    SessionEnv::from_lookup(|key| map.get(key).map(|value| (*value).to_owned()))
}

struct CountingProbe {
    inner: StaticProbe,
    x11_calls: Cell<usize>,
    wayland_calls: Cell<usize>,
}

impl CountingProbe {
    fn new(inner: StaticProbe) -> Self {
        Self {
            inner,
            x11_calls: Cell::new(0),
            wayland_calls: Cell::new(0),
        }
    }
}

impl CapabilityProbe for CountingProbe {
    fn probe_env(&self) -> SessionEnv {
        self.inner.probe_env()
    }

    fn probe_x11(&self, env: &SessionEnv) -> X11Capabilities {
        self.x11_calls.set(self.x11_calls.get() + 1);
        self.inner.probe_x11(env)
    }

    fn probe_wayland(&self, env: &SessionEnv) -> WaylandCapabilities {
        self.wayland_calls.set(self.wayland_calls.get() + 1);
        self.inner.probe_wayland(env)
    }

    fn probe_system(&self, env: &SessionEnv, session: SessionInfo) -> SystemCapabilities {
        self.inner.probe_system(env, session)
    }
}

struct StubDestination;

impl Destination for StubDestination {
    type Target = u64;

    fn capture(&mut self) -> Result<Self::Target, Unavailable> {
        Ok(1)
    }

    fn check(&mut self, _target: &Self::Target) -> DestinationState {
        DestinationState::Ready
    }

    fn modifiers_down(&mut self) -> bool {
        false
    }
}

struct StubGesture(InsertionFacility);

impl PasteGesture for StubGesture {
    fn facility(&self) -> InsertionFacility {
        self.0
    }

    fn post(&mut self, still_current: &mut dyn FnMut() -> bool) -> Result<(), Unavailable> {
        if still_current() {
            Ok(())
        } else {
            Err(Unavailable::TemporarilyUnavailable)
        }
    }
}

#[test]
fn detects_x11_wayland_xwayland_and_headless_sessions() {
    let x11 = detect_session(&env_from(&[
        ("XDG_SESSION_TYPE", "x11"),
        ("DISPLAY", ":0"),
        ("XDG_CURRENT_DESKTOP", "XFCE"),
    ]));
    assert_eq!(x11.backend, SessionBackend::X11);
    assert_eq!(x11.desktop(), Some(Desktop::X11));
    assert_eq!(x11.compositor, Compositor::Xfce);
    assert!(!x11.xwayland_present);

    // Wayland with XWayland DISPLAY must still select Wayland, never X11.
    let xwayland = detect_session(&env_from(&[
        ("XDG_SESSION_TYPE", "wayland"),
        ("WAYLAND_DISPLAY", "wayland-0"),
        ("DISPLAY", ":0"),
        ("XDG_CURRENT_DESKTOP", "ubuntu:GNOME"),
    ]));
    assert_eq!(xwayland.backend, SessionBackend::Wayland);
    assert_eq!(xwayland.desktop(), Some(Desktop::Wayland));
    assert_eq!(xwayland.compositor, Compositor::Gnome);
    assert!(xwayland.xwayland_present);

    // Without XDG_SESSION_TYPE, WAYLAND_DISPLAY takes precedence over DISPLAY.
    let inferred_wayland = detect_session(&env_from(&[
        ("WAYLAND_DISPLAY", "wayland-1"),
        ("DISPLAY", ":1"),
        ("XDG_CURRENT_DESKTOP", "KDE"),
    ]));
    assert_eq!(inferred_wayland.backend, SessionBackend::Wayland);
    assert_eq!(inferred_wayland.compositor, Compositor::Kde);
    assert!(inferred_wayland.xwayland_present);

    // Explicit wayland session with missing WAYLAND_DISPLAY must NOT fall back to DISPLAY.
    let broken_wayland = detect_session(&env_from(&[
        ("XDG_SESSION_TYPE", "WAYLAND"),
        ("DISPLAY", ":0"),
    ]));
    assert_eq!(broken_wayland.backend, SessionBackend::Unavailable);
    assert_eq!(broken_wayland.desktop(), None);
    assert!(!broken_wayland.xwayland_present);

    // Explicit x11 session with missing DISPLAY is unavailable.
    let broken_x11 = detect_session(&env_from(&[("XDG_SESSION_TYPE", "x11")]));
    assert_eq!(broken_x11.backend, SessionBackend::Unavailable);

    // TTY and completely empty environments are unavailable.
    let tty = detect_session(&env_from(&[("XDG_SESSION_TYPE", "tty"), ("DISPLAY", ":0")]));
    assert_eq!(tty.backend, SessionBackend::Unavailable);

    let headless = detect_session(&env_from(&[]));
    assert_eq!(headless.backend, SessionBackend::Unavailable);
    assert_eq!(headless.compositor, Compositor::Unknown);
}

#[test]
fn detects_compositors_from_current_and_fallback_session_vars() {
    for (var, value, expected) in [
        ("XDG_CURRENT_DESKTOP", "GNOME", Compositor::Gnome),
        ("XDG_CURRENT_DESKTOP", "ubuntu:GNOME", Compositor::Gnome),
        ("XDG_CURRENT_DESKTOP", "KDE", Compositor::Kde),
        ("XDG_CURRENT_DESKTOP", "sway", Compositor::Sway),
        ("XDG_CURRENT_DESKTOP", "Hyprland", Compositor::Hyprland),
        ("XDG_CURRENT_DESKTOP", "COSMIC", Compositor::Cosmic),
        ("XDG_CURRENT_DESKTOP", "niri", Compositor::Wlroots),
        ("XDG_CURRENT_DESKTOP", "river", Compositor::Wlroots),
        ("XDG_CURRENT_DESKTOP", "X-Cinnamon", Compositor::Cinnamon),
        ("XDG_CURRENT_DESKTOP", "MATE", Compositor::Mate),
        ("XDG_CURRENT_DESKTOP", "LXQt", Compositor::Lxqt),
        ("XDG_SESSION_DESKTOP", "plasmawayland", Compositor::Kde),
        ("DESKTOP_SESSION", "xfce", Compositor::Xfce),
        ("XDG_CURRENT_DESKTOP", "custom-wm", Compositor::Unknown),
    ] {
        let info = detect_session(&env_from(&[("WAYLAND_DISPLAY", "wayland-0"), (var, value)]));
        assert_eq!(info.compositor, expected, "{var}={value}");
    }
}

#[test]
fn x11_session_probes_only_x11_and_exposes_xtest_capabilities() {
    let probe = CountingProbe::new(StaticProbe {
        env: env_from(&[
            ("XDG_SESSION_TYPE", "x11"),
            ("DISPLAY", ":0"),
            ("XDG_CURRENT_DESKTOP", "XFCE"),
        ]),
        x11: X11Capabilities {
            display_openable: true,
            xtest_available: true,
            xfixes_available: true,
            clipboard_available: true,
            global_shortcuts_available: true,
        },
        wayland: WaylandCapabilities::default(),
        system: SystemCapabilities {
            microphone: Ok(Authorization::Granted),
            autostart_available: true,
            permission_settings_available: false,
            playback_volume_available: false,
            media_pause_available: false,
        },
    });
    let mut platform = LinuxPlatform::with_probe(probe);

    let caps = platform.discover();
    assert_eq!(caps.desktop(), Some(Desktop::X11));
    assert_eq!(caps.insertion_facility(), Some(InsertionFacility::X11XTest));
    assert_eq!(platform.probe_ref().x11_calls.get(), 1);
    assert_eq!(platform.probe_ref().wayland_calls.get(), 0);

    assert_eq!(platform.probe(Capability::TextInsertion), Ok(()));
    assert_eq!(platform.probe(Capability::GlobalShortcuts), Ok(()));
    assert_eq!(platform.probe(Capability::ExplicitCopy), Ok(()));
    assert_eq!(platform.probe(Capability::LocalClipboardLease), Ok(()));
    assert_eq!(platform.probe(Capability::LaunchAtLogin), Ok(()));
    assert_eq!(
        platform.probe(Capability::PermissionSettings),
        Err(Unavailable::Unsupported)
    );
    assert_eq!(
        platform.authorization(Permission::TextInsertion),
        Ok(Authorization::Granted)
    );

    let mut manager = PermissionManager::new(Desktop::X11);
    let report = manager.check(&platform, Permission::TextInsertion);
    assert_eq!(report.access, Access::Granted);
    assert_eq!(report.remediation, None);

    let registration = platform.register(Shortcut::HoldToTalk).unwrap();
    assert_eq!(registration.action(), Shortcut::HoldToTalk);
}

#[test]
fn x11_without_xtest_or_xfixes_falls_back_gracefully() {
    let mut platform = LinuxPlatform::with_probe(StaticProbe {
        env: env_from(&[("XDG_SESSION_TYPE", "x11"), ("DISPLAY", ":0")]),
        x11: X11Capabilities {
            display_openable: true,
            xtest_available: false,
            xfixes_available: false,
            clipboard_available: true,
            global_shortcuts_available: true,
        },
        ..StaticProbe::default()
    });

    assert_eq!(platform.insertion_facility(), None);
    let insertion_err = platform.probe(Capability::TextInsertion).unwrap_err();
    assert_eq!(insertion_err, Unavailable::Unsupported);
    assert_eq!(
        Capability::TextInsertion.fallback(insertion_err),
        Fallback::SelectTextManually
    );

    // Explicit copy still works, while local clipboard leasing fails closed without XFixes.
    assert_eq!(platform.probe(Capability::ExplicitCopy), Ok(()));
    assert_eq!(
        platform.probe(Capability::LocalClipboardLease),
        Err(Unavailable::Unsupported)
    );
    assert!(matches!(
        platform.stage_local("synthetic"),
        Err(Unavailable::Unsupported)
    ));

    // Unreachable X11 display maps to TemporarilyUnavailable -> Retry without crashing.
    platform.probe_mut().x11.display_openable = false;
    let err = platform.probe(Capability::TextInsertion).unwrap_err();
    assert_eq!(err, Unavailable::TemporarilyUnavailable);
    assert_eq!(Capability::TextInsertion.fallback(err), Fallback::Retry);
}

#[test]
fn wayland_with_portals_never_probes_x11_and_tracks_portal_authorization() {
    let probe = CountingProbe::new(StaticProbe {
        env: env_from(&[
            ("XDG_SESSION_TYPE", "wayland"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("DISPLAY", ":0"), // XWayland present, must be ignored for probing and insertion
            ("XDG_CURRENT_DESKTOP", "GNOME"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
        ]),
        x11: X11Capabilities {
            display_openable: true,
            xtest_available: true,
            xfixes_available: true,
            clipboard_available: true,
            global_shortcuts_available: true,
        },
        wayland: WaylandCapabilities {
            display_connectable: true,
            dbus_session_available: true,
            portal_service_available: true,
            remote_desktop: RemoteDesktopPortal::Available {
                version: 2,
                available_device_types: REMOTE_DESKTOP_KEYBOARD_DEVICE,
            },
            remote_desktop_authorization: Authorization::NotDetermined,
            global_shortcuts: PortalInterface::Available { version: 1 },
            clipboard_available: true,
            local_clipboard_lease_available: false,
        },
        system: SystemCapabilities::default(),
    });
    let mut platform = LinuxPlatform::with_probe(probe);

    let caps = platform.discover();
    assert_eq!(caps.desktop(), Some(Desktop::Wayland));
    assert!(caps.session.xwayland_present);
    assert_eq!(
        caps.insertion_facility(),
        Some(InsertionFacility::WaylandRemoteDesktopPortal)
    );
    assert_eq!(platform.probe_ref().wayland_calls.get(), 1);
    assert_eq!(platform.probe_ref().x11_calls.get(), 0);

    // Before portal consent, TextInsertion requires permission and offers ReviewPermission.
    let err = platform.probe(Capability::TextInsertion).unwrap_err();
    assert_eq!(
        err,
        Unavailable::PermissionRequired(Permission::TextInsertion)
    );
    assert_eq!(
        Capability::TextInsertion.fallback(err),
        Fallback::ReviewPermission(Permission::TextInsertion)
    );

    let mut manager = PermissionManager::new(Desktop::Wayland);
    let report = manager.check(&platform, Permission::TextInsertion);
    assert_eq!(report.access, Access::NotDetermined);
    assert!(report.remediation.unwrap().contains("portal"));

    // GlobalShortcuts portal is available and LocalClipboardLease stays fail-closed.
    assert_eq!(platform.probe(Capability::GlobalShortcuts), Ok(()));
    assert_eq!(
        platform.probe(Capability::LocalClipboardLease),
        Err(Unavailable::Unsupported)
    );

    // Once RemoteDesktop session is granted, TextInsertion becomes ready immediately (no stale cache).
    platform
        .probe_mut()
        .inner
        .wayland
        .remote_desktop_authorization = Authorization::Granted;
    assert_eq!(platform.probe(Capability::TextInsertion), Ok(()));
    assert_eq!(
        manager.check(&platform, Permission::TextInsertion).access,
        Access::Granted
    );

    // Revocation is observed immediately on next probe.
    platform
        .probe_mut()
        .inner
        .wayland
        .remote_desktop_authorization = Authorization::Denied;
    assert_eq!(
        platform.probe(Capability::TextInsertion),
        Err(Unavailable::PermissionRequired(Permission::TextInsertion))
    );
    assert_eq!(
        manager.check(&platform, Permission::TextInsertion).access,
        Access::Revoked
    );

    // NativeInsertion rejects XTest on Wayland even when portal is available.
    assert!(
        NativeInsertion::new(
            Desktop::Wayland,
            true,
            StubDestination,
            StubGesture(InsertionFacility::X11XTest),
        )
        .is_err()
    );
}

#[test]
fn wayland_unavailable_portals_fail_closed_without_crashing() {
    // Case 1: DBus session bus / portal service completely unavailable.
    let mut platform = LinuxPlatform::with_probe(StaticProbe {
        env: env_from(&[
            ("XDG_SESSION_TYPE", "wayland"),
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("XDG_CURRENT_DESKTOP", "sway"),
        ]),
        wayland: WaylandCapabilities {
            display_connectable: true,
            dbus_session_available: false,
            portal_service_available: false,
            remote_desktop: RemoteDesktopPortal::Unavailable,
            remote_desktop_authorization: Authorization::NotDetermined,
            global_shortcuts: PortalInterface::Unavailable,
            clipboard_available: true,
            local_clipboard_lease_available: false,
        },
        ..StaticProbe::default()
    });

    assert_eq!(platform.desktop(), Some(Desktop::Wayland));
    assert_eq!(platform.insertion_facility(), None);

    let caps = platform.discover();
    assert_eq!(
        caps.fallback(Capability::TextInsertion),
        Some(Fallback::SelectTextManually)
    );
    assert_eq!(
        caps.fallback(Capability::GlobalShortcuts),
        Some(Fallback::UseAppControls)
    );
    assert_eq!(platform.probe(Capability::ExplicitCopy), Ok(()));
    assert_eq!(
        platform.register(Shortcut::HoldToTalk).unwrap_err(),
        Unavailable::Unsupported
    );

    // Running insert_text against a Wayland session with no portal blocks cleanly with manual fallback.
    let mut insertion = NativeInsertion::new(
        Desktop::Wayland,
        true,
        StubDestination,
        StubGesture(InsertionFacility::WaylandRemoteDesktopPortal),
    )
    .unwrap();
    let outcome = insert_text(&mut platform, &mut insertion, &1, "synthetic");
    match outcome {
        InsertionOutcome::Blocked(blocked) => {
            assert_eq!(blocked, Blocked::Unsupported);
            assert_eq!(blocked.fallback(), Fallback::SelectTextManually);
        }
        InsertionOutcome::Inserted(_) => panic!("must not insert when portal is unavailable"),
    }

    // Case 2: RemoteDesktop portal exists, but only advertises pointer (no keyboard bit).
    platform.probe_mut().wayland.dbus_session_available = true;
    platform.probe_mut().wayland.portal_service_available = true;
    platform.probe_mut().wayland.remote_desktop = RemoteDesktopPortal::Available {
        version: 2,
        available_device_types: 0b10, // pointer only, no keyboard
    };
    assert_eq!(platform.insertion_facility(), None);
    assert_eq!(
        platform.probe(Capability::TextInsertion),
        Err(Unavailable::Unsupported)
    );
}

#[test]
fn headless_session_probes_neither_backend_and_returns_fallbacks() {
    let probe = CountingProbe::new(StaticProbe {
        env: env_from(&[]),
        ..StaticProbe::default()
    });
    let mut platform = LinuxPlatform::with_probe(probe);

    let caps = platform.discover();
    assert_eq!(caps.session.backend, SessionBackend::Unavailable);
    assert_eq!(caps.desktop(), None);
    assert_eq!(caps.insertion_facility(), None);
    assert_eq!(platform.probe_ref().x11_calls.get(), 0);
    assert_eq!(platform.probe_ref().wayland_calls.get(), 0);

    for (capability, expected_fallback) in [
        (Capability::TextInsertion, Fallback::SelectTextManually),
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
        (Capability::Microphone, Fallback::ImportAudioFile),
        (Capability::PlaybackVolume, Fallback::AdjustPlaybackManually),
        (Capability::MediaPause, Fallback::PauseMediaManually),
    ] {
        assert_eq!(caps.fallback(capability), Some(expected_fallback));
    }

    assert_eq!(
        platform.open_permission_settings(Permission::TextInsertion),
        Err(Unavailable::Unsupported)
    );
    assert_eq!(
        platform.set_launch_at_login(true),
        Err(Unavailable::Unsupported)
    );
}

#[test]
fn clipboard_lease_tracks_ownership_and_rejects_overlapping_leases() {
    let mut platform = LinuxPlatform::with_probe(StaticProbe {
        env: env_from(&[("XDG_SESSION_TYPE", "x11"), ("DISPLAY", ":0")]),
        x11: X11Capabilities {
            display_openable: true,
            xtest_available: true,
            xfixes_available: true,
            clipboard_available: true,
            global_shortcuts_available: true,
        },
        ..StaticProbe::default()
    });

    platform.copy("prior").unwrap();
    let lease = platform.stage_local("staged").unwrap();
    assert_eq!(platform.is_current(&lease), Ok(true));
    assert!(matches!(
        platform.stage_local("overlap"),
        Err(Unavailable::TemporarilyUnavailable)
    ));
    assert_eq!(
        platform.restore_if_current(lease),
        Ok(Restoration::Restored)
    );

    let lease = platform.stage_local("staged").unwrap();
    platform.copy("newer").unwrap();
    assert_eq!(platform.is_current(&lease), Ok(false));
    assert_eq!(
        platform.restore_if_current(lease),
        Ok(Restoration::PreservedNewerCopy)
    );
}

#[test]
fn live_system_probe_never_panics_on_any_host() {
    let platform = LinuxPlatform::new();
    let _caps = platform.discover();
    let _ = platform.probe(Capability::TextInsertion);
    let _ = platform.probe(Capability::GlobalShortcuts);
}
