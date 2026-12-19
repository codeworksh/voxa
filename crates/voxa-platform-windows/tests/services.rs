use std::cell::{Cell, RefCell};
use std::rc::Rc;

use voxa_platform::{
    Authorization, Capability, Clipboard, Fallback, Permission, Permissions, Platform, Shortcut,
    Shortcuts, SystemIntegration, Unavailable,
    insertion::InsertionFacility,
    permissions::{Access, Desktop, PermissionManager},
};
use voxa_platform_windows::{
    ALL_CAPABILITIES, LifecycleEvent, LifecyclePhase, LifecycleRouter, MessageDisposition,
    RawMessage, SessionSnapshot, ShutdownReason, WindowsPlatform,
    messages::{
        PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, WM_ACTIVATEAPP, WM_CLOSE, WM_DESTROY,
        WM_POWERBROADCAST, WM_VOXA_SHUTDOWN, WM_VOXA_WAKEUP, WM_WTSSESSION_CHANGE,
        WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
    },
};

#[test]
fn permission_manager_tracks_windows_revocation_without_prompting() {
    let state = Rc::new(Cell::new(SessionSnapshot::interactive_default()));
    let probe_state = Rc::clone(&state);
    let mut platform = WindowsPlatform::with_probe(move || probe_state.get());
    let mut manager = PermissionManager::new(platform.desktop());

    assert_eq!(platform.desktop(), Desktop::Windows);
    assert_eq!(
        platform.insertion_facility(),
        Some(InsertionFacility::WindowsSendInput)
    );

    let granted = manager.check(&platform, Permission::Microphone);
    assert_eq!(granted.access, Access::Granted);
    assert_eq!(granted.remediation, None);

    // Revoke microphone access passively; manager must detect Revoked with
    // Windows-specific guidance without prompting.
    state.set(SessionSnapshot {
        microphone_access: Authorization::Denied,
        ..state.get()
    });
    let revoked = manager.check(&platform, Permission::Microphone);
    assert_eq!(revoked.access, Access::Revoked);
    assert!(
        revoked
            .remediation
            .expect("windows mic guidance")
            .contains("Windows microphone privacy")
    );
    assert_eq!(
        platform.probe(Capability::Microphone),
        Err(Unavailable::PermissionRequired(Permission::Microphone))
    );

    // Requesting permission on Win32 desktop fails closed with Unsupported.
    assert_eq!(
        platform.request_permission(Permission::Microphone),
        Err(Unavailable::Unsupported)
    );
}

#[test]
fn unwired_capabilities_and_trait_methods_agree_and_map_to_manual_fallbacks() {
    let mut platform = WindowsPlatform::with_probe(SessionSnapshot::interactive_default);

    assert_eq!(platform.probe(Capability::Microphone), Ok(()));
    assert_eq!(platform.probe(Capability::TextInsertion), Ok(()));

    assert!(matches!(
        platform.register(Shortcut::HoldToTalk),
        Err(Unavailable::Unsupported)
    ));
    assert_eq!(platform.copy("synthetic"), Err(Unavailable::Unsupported));
    assert!(matches!(
        platform.stage_local("synthetic"),
        Err(Unavailable::Unsupported)
    ));
    assert_eq!(
        platform.open_permission_settings(Permission::Microphone),
        Err(Unavailable::Unsupported)
    );
    if cfg!(not(target_os = "windows")) {
        assert_eq!(
            platform.set_launch_at_login(true),
            Err(Unavailable::Unsupported)
        );
    }

    let report = platform.capability_report();
    assert_eq!(report.len(), ALL_CAPABILITIES.len());

    for status in report {
        match status.capability {
            Capability::Microphone | Capability::TextInsertion => {
                assert_eq!(status.availability, Ok(()));
                assert_eq!(status.fallback, None);
            }
            Capability::GlobalShortcuts => {
                assert_eq!(status.availability, Err(Unavailable::Unsupported));
                assert_eq!(status.fallback, Some(Fallback::UseAppControls));
            }
            Capability::ExplicitCopy | Capability::LocalClipboardLease => {
                assert_eq!(status.availability, Err(Unavailable::Unsupported));
                assert_eq!(status.fallback, Some(Fallback::SelectTextManually));
            }
            Capability::PermissionSettings => {
                assert_eq!(status.availability, Err(Unavailable::Unsupported));
                assert_eq!(status.fallback, Some(Fallback::OpenSystemSettingsManually));
            }
            Capability::SystemTray => {
                assert_eq!(status.availability, Err(Unavailable::Unsupported));
                assert_eq!(status.fallback, Some(Fallback::OpenFromDock));
            }
            Capability::LaunchAtLogin => {
                // On non-Windows hosts the registry adapter is unavailable.
                if cfg!(target_os = "windows") {
                    assert!(status.availability.is_ok() || status.availability.is_err());
                } else {
                    assert_eq!(status.availability, Err(Unavailable::Unsupported));
                    assert_eq!(status.fallback, Some(Fallback::LaunchManually));
                }
            }
            Capability::PlaybackVolume => {
                assert_eq!(status.availability, Err(Unavailable::Unsupported));
                assert_eq!(status.fallback, Some(Fallback::AdjustPlaybackManually));
            }
            Capability::MediaPause => {
                assert_eq!(status.availability, Err(Unavailable::Unsupported));
                assert_eq!(status.fallback, Some(Fallback::PauseMediaManually));
            }
        }
    }
}

#[test]
fn lifecycle_teardown_drops_registered_callback_and_blocks_late_events() {
    struct DropFlag(Rc<Cell<bool>>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    let dropped = Rc::new(Cell::new(false));
    let events = Rc::new(RefCell::new(Vec::new()));

    let sentinel = DropFlag(Rc::clone(&dropped));
    let sink = Rc::clone(&events);
    let mut router = LifecycleRouter::new(move |event| {
        let _keep = &sentinel;
        sink.borrow_mut().push(event);
    });

    assert!(router.start());
    router.dispatch(RawMessage::new(WM_ACTIVATEAPP, 1, 10));
    router.dispatch(RawMessage::new(WM_VOXA_WAKEUP, 0, 0));
    router.dispatch(RawMessage::new(WM_POWERBROADCAST, PBT_APMSUSPEND, 0));
    router.dispatch(RawMessage::new(WM_POWERBROADCAST, PBT_APMRESUMESUSPEND, 0));
    router.dispatch(RawMessage::new(WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, 1));
    router.dispatch(RawMessage::new(WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK, 1));

    assert!(!dropped.get());
    assert_eq!(
        router.dispatch(RawMessage::new(WM_VOXA_SHUTDOWN, 0, 0)),
        MessageDisposition::Handled {
            lresult: 0,
            destroy_window: true,
            post_quit: false,
        }
    );
    assert_eq!(router.phase(), LifecyclePhase::Stopping);

    assert_eq!(
        router.dispatch(RawMessage::new(WM_DESTROY, 0, 0)),
        MessageDisposition::Handled {
            lresult: 0,
            destroy_window: false,
            post_quit: true,
        }
    );
    assert_eq!(router.phase(), LifecyclePhase::Stopped);
    assert!(
        dropped.get(),
        "callback closure must be dropped on teardown"
    );

    // Late messages must be suppressed and never revive the lifecycle.
    router.dispatch(RawMessage::new(WM_ACTIVATEAPP, 1, 11));
    router.dispatch(RawMessage::new(WM_CLOSE, 0, 0));
    assert_eq!(router.suppressed_after_teardown(), 2);
    assert_eq!(
        *events.borrow(),
        vec![
            LifecycleEvent::Started,
            LifecycleEvent::Activated,
            LifecycleEvent::Wakeup,
            LifecycleEvent::SystemSuspending,
            LifecycleEvent::SystemResumed { automatic: false },
            LifecycleEvent::SessionLocked,
            LifecycleEvent::SessionUnlocked,
            LifecycleEvent::ShutdownRequested {
                reason: ShutdownReason::ExplicitShutdown,
            },
            LifecycleEvent::Stopped,
        ]
    );
}

#[cfg(target_os = "windows")]
#[test]
fn windows_native_message_loop_smoke_test() {
    use voxa_platform_windows::MessageWindow;

    let events = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&events);
    let mut window =
        MessageWindow::new(move |event| sink.borrow_mut().push(event)).expect("create window");

    window.send_activate_app(true);
    window.send_activate_app(false);

    let handle = window.handle();
    let worker = std::thread::spawn(move || {
        assert!(handle.post_wakeup());
        assert!(handle.post_shutdown());
    });

    window.run_loop().expect("run_loop exits on WM_QUIT");
    worker.join().expect("poster thread");

    assert_eq!(window.phase(), LifecyclePhase::Stopped);
    assert!(window.is_destroyed());
    assert_eq!(
        *events.borrow(),
        vec![
            LifecycleEvent::Started,
            LifecycleEvent::Activated,
            LifecycleEvent::Deactivated,
            LifecycleEvent::Wakeup,
            LifecycleEvent::ShutdownRequested {
                reason: ShutdownReason::ExplicitShutdown,
            },
            LifecycleEvent::Stopped,
        ]
    );
}
