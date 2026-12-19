use std::sync::{Arc, Mutex};
use voxa_platform::{
    Capability, Fallback, Unavailable,
    tray::{TrayAction, TrayBackend, TrayController},
};

type Trigger = Arc<Mutex<Option<Box<dyn FnMut(TrayAction) + Send + 'static>>>>;

struct MockTray {
    available: Result<(), Unavailable>,
    installs: Arc<Mutex<usize>>,
    uninstalls: Arc<Mutex<usize>>,
    trigger: Trigger,
}

impl MockTray {
    fn new(
        available: Result<(), Unavailable>,
    ) -> (Self, Arc<Mutex<usize>>, Arc<Mutex<usize>>, Trigger) {
        let installs = Arc::new(Mutex::new(0));
        let uninstalls = Arc::new(Mutex::new(0));
        let trigger: Trigger = Arc::new(Mutex::new(None));
        (
            Self {
                available,
                installs: Arc::clone(&installs),
                uninstalls: Arc::clone(&uninstalls),
                trigger: Arc::clone(&trigger),
            },
            installs,
            uninstalls,
            trigger,
        )
    }
}

impl TrayBackend for MockTray {
    type Handle = u32;

    fn availability(&self) -> Result<(), Unavailable> {
        self.available
    }

    fn install(
        &mut self,
        on_action: Box<dyn FnMut(TrayAction) + Send + 'static>,
    ) -> Result<Self::Handle, Unavailable> {
        self.available?;
        *self.installs.lock().unwrap() += 1;
        // Keep one trigger callback to simulate menu selections.
        *self.trigger.lock().unwrap() = Some(on_action);
        Ok(7)
    }

    fn uninstall(&mut self, _handle: Self::Handle) {
        *self.uninstalls.lock().unwrap() += 1;
        *self.trigger.lock().unwrap() = None;
    }
}

#[test]
fn unavailable_tray_reports_dock_fallback_without_installing() {
    let (backend, installs, uninstalls, _trigger) = MockTray::new(Err(Unavailable::Unsupported));
    let mut controller = TrayController::new(backend);
    assert_eq!(controller.fallback(), Some(Fallback::OpenFromDock));
    assert_eq!(
        Capability::SystemTray.fallback(Unavailable::Unsupported),
        Fallback::OpenFromDock
    );
    assert_eq!(
        controller.install(Box::new(|_| {})),
        Err(Unavailable::Unsupported)
    );
    assert!(!controller.is_installed());
    assert_eq!(*installs.lock().unwrap(), 0);
    controller.uninstall();
    assert_eq!(*uninstalls.lock().unwrap(), 0);
}

#[test]
fn available_tray_installs_once_and_uninstalls_on_drop() {
    let (backend, installs, uninstalls, trigger) = MockTray::new(Ok(()));
    let mut controller = TrayController::new(backend);
    assert_eq!(controller.fallback(), None);
    controller.install(Box::new(|_| {})).unwrap();
    controller.install(Box::new(|_| {})).unwrap();
    assert!(controller.is_installed());
    assert_eq!(*installs.lock().unwrap(), 1);

    // Trigger the registered callback with a real action.
    if let Some(callback) = trigger.lock().unwrap().as_mut() {
        callback(TrayAction::OpenDashboard);
    }
    drop(controller);
    assert_eq!(*uninstalls.lock().unwrap(), 1);
}
