use crate::process::ChildProcessService;
use crate::windows::DesktopWindows;
use gpui::{
    App, Application, Bounds, KeyBinding, WindowBounds, WindowOptions, actions, prelude::*, px,
    size,
};
use std::{
    cell::RefCell,
    process::{Command, ExitCode},
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};
use voxa_core::{ApplicationLifecycle, lifecycle::Services, overlay::OverlayCapabilities};
use voxa_platform::tray::TrayAction;
use voxa_platform_macos::MacOsPlatform;

use crate::{
    bridge::{AppBridge, SnapshotUpdate},
    host::{
        CloseBehavior, InstanceStartup, ReopenController, WindowSurface, close_behavior,
        startup_single_instance,
    },
    navigation::{self, Dashboard, SystemActions},
    overlay::OverlayViewState,
    startup::InstanceSlot,
    system::{SystemTrayHost, probe_general_capabilities},
    theme::LayoutTokens,
};

actions!(voxa, [Quit]);

fn open(
    cx: &mut App,
    bridge: &AppBridge,
    windows: &RefCell<DesktopWindows>,
    platform: &Rc<RefCell<MacOsPlatform>>,
    capabilities: crate::preferences::GeneralCapabilities,
) {
    let layout = LayoutTokens::standard();
    let bounds = Bounds::centered(
        None,
        size(px(layout.dashboard_width), px(layout.dashboard_height)),
        cx,
    );
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(
            px(layout.dashboard_min_width),
            px(layout.dashboard_min_height),
        )),
        ..Default::default()
    };
    let bridge = bridge.clone();
    let platform = platform.clone();
    match cx.open_window(options, move |window, cx| {
        window.set_window_title("Voxa");
        let store = crate::preferences::PreferencesStore::default_user_store()
            .unwrap_or_else(crate::preferences::PreferencesStore::memory);
        cx.new(|cx| {
            let mut dashboard =
                Dashboard::new_with_preferences(bridge, store, capabilities, window, cx);
            let actions = SystemActions::from_platform(platform);
            dashboard.attach_system_actions(actions, cx);
            dashboard
        })
    }) {
        Ok(handle) => {
            windows.borrow_mut().set_dashboard(handle.into());
            cx.activate(true);
        }
        Err(_) => {
            eprintln!("Voxa could not open a GPUI window.");
            cx.quit();
        }
    }
}

struct GpuiWindowSurface<'a> {
    cx: &'a mut App,
    bridge: &'a AppBridge,
    windows: &'a RefCell<DesktopWindows>,
    platform: &'a Rc<RefCell<MacOsPlatform>>,
    capabilities: crate::preferences::GeneralCapabilities,
}

impl WindowSurface for GpuiWindowSurface<'_> {
    fn create_dashboard(&mut self) -> bool {
        let before = self.cx.windows().len();
        open(
            self.cx,
            self.bridge,
            self.windows,
            self.platform,
            self.capabilities,
        );
        self.cx.windows().len() > before
    }

    fn focus_dashboard(&mut self) -> bool {
        let dashboard = self.windows.borrow().dashboard();
        if let Some(handle) = dashboard.filter(|handle| self.cx.windows().contains(handle)) {
            let _ = handle.update(self.cx, |_, window, _| window.activate_window());
            self.cx.activate(true);
            true
        } else {
            false
        }
    }
}

fn reopen(
    cx: &mut App,
    lifecycle: &RefCell<ApplicationLifecycle>,
    bridge: &AppBridge,
    windows: &RefCell<DesktopWindows>,
    platform: &Rc<RefCell<MacOsPlatform>>,
    capabilities: crate::preferences::GeneralCapabilities,
) {
    let mut surface = GpuiWindowSurface {
        cx,
        bridge,
        windows,
        platform,
        capabilities,
    };
    let mut controller = ReopenController::new(lifecycle);
    let _ = controller.reopen(&mut surface);
}

pub fn run() -> ExitCode {
    // One running instance: a second launch exits quietly instead of competing
    // for the microphone, shortcuts and speech worker.
    let instance_slot: InstanceSlot = Arc::new(Mutex::new(None));
    match startup_single_instance(&instance_slot, None) {
        InstanceStartup::Primary => {}
        InstanceStartup::AlreadyRunning => return ExitCode::SUCCESS,
        InstanceStartup::Unavailable => {
            eprintln!("Voxa could not verify the single-instance lock.");
            return ExitCode::FAILURE;
        }
    }
    let platform = Rc::new(RefCell::new(MacOsPlatform::new()));
    let capabilities = {
        let platform = platform.borrow();
        probe_general_capabilities(&platform)
    };
    // Start once before the UI loop. The synthetic worker never receives audio.
    let Ok(path) = std::env::current_exe() else {
        return ExitCode::FAILURE;
    };
    let mut command = Command::new(path);
    command.arg("--prototype-child");
    let worker = ChildProcessService::new(command);
    let Ok(services) = Services::start(vec![Box::new(worker)], Duration::from_secs(1)) else {
        eprintln!("Voxa could not start the prototype worker.");
        return ExitCode::FAILURE;
    };
    let lifecycle = Rc::new(RefCell::new(ApplicationLifecycle::new(services)));
    let bridge = match AppBridge::spawn() {
        Ok(bridge) => bridge,
        Err(_) => {
            eprintln!("Voxa could not start the application core.");
            return ExitCode::FAILURE;
        }
    };
    // GPUI 0.2.2 maps WindowKind::PopUp to NSWindowStyleMaskNonactivatingPanel on
    // macOS and supports choosing a display and window bounds.
    let windows = Rc::new(RefCell::new(DesktopWindows::new(
        OverlayCapabilities::non_activating(),
    )));
    let app = Application::new();
    let owner = lifecycle.clone();
    let reopen_bridge = bridge.clone();
    let owner_windows = windows.clone();
    let reopen_platform = platform.clone();
    app.on_reopen(move |cx| {
        reopen(
            cx,
            &owner,
            &reopen_bridge,
            &owner_windows,
            &reopen_platform,
            capabilities,
        )
    });
    let (tray_tx, tray_rx) = async_channel::unbounded::<TrayAction>();
    let tray_actions: Arc<dyn Fn(TrayAction) + Send + Sync + 'static> = Arc::new(move |action| {
        let _ = tray_tx.try_send(action);
    });
    app.run(move |cx| {
        navigation::bind_keys(cx);
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        // Install AppKit's status item only after GPUI has initialized NSApp.
        let tray_host = Rc::new(SystemTrayHost::install(tray_actions));
        let tray_available = tray_host.is_some();
        let quit_tray = tray_host.clone();
        let quit_instance = instance_slot.clone();
        // The tray handle and single-instance guard must stay alive for the
        // full GPUI event loop, which outlives this launch closure.
        let keepalive = (tray_host, instance_slot);
        let owner = lifecycle.clone();
        let reopen_bridge = bridge.clone();
        let owner_windows = windows.clone();
        let reopen_platform = platform.clone();
        cx.spawn(async move |cx| {
            while let Ok(action) = tray_rx.recv().await {
                let _ = cx.update(|cx| match action {
                    TrayAction::OpenDashboard => reopen(
                        cx,
                        &owner,
                        &reopen_bridge,
                        &owner_windows,
                        &reopen_platform,
                        capabilities,
                    ),
                    TrayAction::Quit => cx.quit(),
                });
            }
        })
        .detach();
        if let CloseBehavior::KeepDashboardVisible { fallback } = close_behavior(tray_available) {
            // No tray: the dashboard remains reachable from the Dock and the
            // application menu. Do not hide the app.
            eprintln!("System tray unavailable ({fallback:?}); open Voxa from the Dock.");
        }
        // Keep startup resources alive until GPUI releases this task on quit.
        cx.spawn(async move |_cx| {
            let _keepalive = keepalive;
            std::future::pending::<()>().await;
        })
        .detach();
        let owner = lifecycle.clone();
        cx.on_window_closed(move |cx| {
            // The overlay is not the dashboard. Only closing the last
            // dashboard window marks the lifecycle window as closed.
            let dashboard_open = cx
                .windows()
                .iter()
                .any(|handle| handle.downcast::<Dashboard>().is_some());
            if !dashboard_open {
                owner.borrow_mut().close_window();
            }
        })
        .detach();
        cx.on_app_quit(move |cx| {
            // Remove the menu-bar item synchronously on the main thread and
            // release the single-instance lock during shutdown.
            if let Some(tray) = quit_tray.as_ref() {
                tray.uninstall();
            }
            if let Ok(mut guard) = quit_instance.lock() {
                *guard = None;
            }
            // Signal the child synchronously. GPUI allows only 100 ms for
            // the future, so the wait must run on the background executor.
            let pending = lifecycle.borrow_mut().begin_quit();
            cx.background_spawn(async move {
                if let Some(pending) = pending
                    && !pending.wait(Duration::from_millis(80)).is_empty()
                {
                    eprintln!("Voxa could not confirm worker shutdown.");
                }
            })
        })
        .detach();
        let latest_preview: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let overlay_windows = windows.clone();
        let snapshot_preview = latest_preview.clone();
        let subscription = bridge.subscribe_app(cx, move |cx, update| {
            let mut windows = overlay_windows.borrow_mut();
            match update {
                SnapshotUpdate::Snapshot(snapshot) => {
                    let mut state = OverlayViewState::from_snapshot(snapshot);
                    if state.is_active() {
                        state.preview = snapshot_preview.borrow().clone();
                    } else {
                        *snapshot_preview.borrow_mut() = None;
                    }
                    windows.sync_from_app(cx, state);
                }
                SnapshotUpdate::Disconnected => {
                    *snapshot_preview.borrow_mut() = None;
                    windows.close(cx);
                }
            }
        });
        subscription.detach();
        let preview_windows = windows.clone();
        let preview_text = latest_preview;
        let preview_subscription = bridge.subscribe_preview_app(cx, move |cx, preview| {
            let text = preview.text().map(str::to_owned);
            *preview_text.borrow_mut() = text.clone();
            preview_windows.borrow_mut().set_preview(cx, text);
        });
        preview_subscription.detach();
        open(cx, &bridge, &windows, &platform, capabilities);
    });
    ExitCode::SUCCESS
}
