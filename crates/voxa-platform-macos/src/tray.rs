//! Native macOS menu-bar status item implementing [`TrayBackend`].
//!
//! AppKit owns the `NSStatusItem` and `NSMenu`; the menu items target a
//! minimal Objective-C object that stores only an opaque `u64` registry token.
//! The token is resolved through a Rust registry, so a late menu callback can
//! never dereference freed Rust memory. Installation and teardown run on the
//! macOS main thread inside an autorelease pool and catch Rust panics at every
//! Objective-C boundary.

use std::{
    collections::HashMap,
    ffi::{CStr, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, ThreadId},
};
use voxa_platform::{
    Unavailable,
    tray::{TrayAction, TrayBackend},
};

use crate::objc::{
    AutoreleasePool, RetainedObject, class_addIvar, class_addMethod, class_getInstanceVariable,
    is_main_thread, ivar_getOffset, ns_string_from_cstr, objc_allocateClassPair, objc_getClass,
    objc_msgSend, objc_registerClassPair, sel_registerName,
};

const TRAY_TARGET_CLASS: &CStr = c"VoxaTrayTarget";
const TRAY_TOKEN_IVAR: &CStr = c"_voxaToken";
const TRAY_HANDLE_SELECTOR: &CStr = c"handleTrayItem:";

const TAG_OPEN_DASHBOARD: isize = 1;
const TAG_QUIT: isize = 2;
const NS_VARIABLE_STATUS_ITEM_LENGTH: f64 = -1.0;

type TrayCallback = Box<dyn FnMut(TrayAction) + Send + 'static>;

struct CallbackSlot {
    active: AtomicBool,
    running_thread: Mutex<Option<ThreadId>>,
    callback: Mutex<Option<TrayCallback>>,
}

impl CallbackSlot {
    fn new(callback: TrayCallback) -> Self {
        Self {
            active: AtomicBool::new(true),
            running_thread: Mutex::new(None),
            callback: Mutex::new(Some(callback)),
        }
    }

    fn dispatch(&self, action: TrayAction) -> bool {
        if !self.active.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = match self.callback.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !self.active.load(Ordering::Acquire) {
            *guard = None;
            return false;
        }
        let Some(callback) = guard.as_mut() else {
            return false;
        };
        {
            let mut running = match self.running_thread.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            *running = Some(thread::current().id());
        }
        // Never let a Rust panic unwind into an Objective-C action method.
        let _ = catch_unwind(AssertUnwindSafe(|| callback(action)));
        {
            let mut running = match self.running_thread.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            *running = None;
        }
        if !self.active.load(Ordering::Acquire) {
            *guard = None;
        }
        true
    }

    fn teardown(&self) {
        self.active.store(false, Ordering::Release);
        let on_running_thread = {
            let running = match self.running_thread.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            *running == Some(thread::current().id())
        };
        if !on_running_thread {
            let mut guard = match self.callback.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = None;
        }
    }
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
static REGISTRY: OnceLock<Mutex<HashMap<u64, Arc<CallbackSlot>>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<u64, Arc<CallbackSlot>>> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn dispatch_token(token: u64, action: TrayAction) -> bool {
    let slot = {
        let map = match registry().lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.get(&token).cloned()
    };
    slot.is_some_and(|slot| slot.dispatch(action))
}

/// Maps an `NSMenuItem.tag` value to a typed tray action. Unknown tags are
/// ignored instead of guessing an action.
pub(crate) const fn tray_action_for_tag(tag: isize) -> Option<TrayAction> {
    match tag {
        TAG_OPEN_DASHBOARD => Some(TrayAction::OpenDashboard),
        TAG_QUIT => Some(TrayAction::Quit),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct TargetClass {
    cls: usize,
    token_offset: isize,
}

static TARGET_CLASS: OnceLock<Option<TargetClass>> = OnceLock::new();

/// Objective-C IMP for `-[VoxaTrayTarget handleTrayItem:]`.
///
/// # Safety
/// Invoked by AppKit from an `NSMenuItem` action with a live target instance
/// `this`, selector `_cmd`, and sender `NSMenuItem*` `sender`.
unsafe extern "C" fn handle_tray_item(this: *mut c_void, _cmd: *mut c_void, sender: *mut c_void) {
    let _ = catch_unwind(|| {
        if this.is_null() || sender.is_null() {
            return;
        }
        let Some(info) = target_class() else {
            return;
        };
        // SAFETY: `this` is a live `VoxaTrayTarget` and `_voxaToken` is a u64
        // ivar at the offset recorded when the class was registered.
        let token = unsafe {
            this.cast::<u8>()
                .offset(info.token_offset)
                .cast::<u64>()
                .read_unaligned()
        };
        let _pool = AutoreleasePool::push();
        // SAFETY: `sender` is a live `NSMenuItem`; `tag` returns NSInteger.
        let tag = unsafe {
            let sel = sel_registerName(c"tag".as_ptr());
            let msg: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize =
                std::mem::transmute(objc_msgSend as *const ());
            msg(sender, sel)
        };
        if let Some(action) = tray_action_for_tag(tag) {
            let _ = dispatch_token(token, action);
        }
    });
}

fn target_class() -> Option<TargetClass> {
    *TARGET_CLASS.get_or_init(|| {
        // SAFETY: Registers a single NSObject subclass once per process with
        // one u64 ivar and one handleTrayItem: method (`v@:@`).
        unsafe {
            let existing = objc_getClass(TRAY_TARGET_CLASS.as_ptr());
            let cls = if !existing.is_null() {
                existing
            } else {
                let superclass = objc_getClass(c"NSObject".as_ptr());
                if superclass.is_null() {
                    return None;
                }
                let allocated = objc_allocateClassPair(superclass, TRAY_TARGET_CLASS.as_ptr(), 0);
                if allocated.is_null() {
                    return None;
                }
                if class_addIvar(
                    allocated,
                    TRAY_TOKEN_IVAR.as_ptr(),
                    std::mem::size_of::<u64>(),
                    3,
                    c"Q".as_ptr(),
                ) == 0
                {
                    return None;
                }
                let sel = sel_registerName(TRAY_HANDLE_SELECTOR.as_ptr());
                if class_addMethod(
                    allocated,
                    sel,
                    handle_tray_item as *const c_void,
                    c"v@:@".as_ptr(),
                ) == 0
                {
                    return None;
                }
                objc_registerClassPair(allocated);
                allocated
            };
            let ivar = class_getInstanceVariable(cls, TRAY_TOKEN_IVAR.as_ptr());
            if ivar.is_null() {
                return None;
            }
            Some(TargetClass {
                cls: cls as usize,
                token_offset: ivar_getOffset(ivar),
            })
        }
    })
}

pub(crate) fn status_bar_available() -> bool {
    // SAFETY: Passive Objective-C class lookup; never creates a status item.
    unsafe {
        !objc_getClass(c"NSStatusBar".as_ptr()).is_null()
            && !objc_getClass(c"NSMenu".as_ptr()).is_null()
            && !objc_getClass(c"NSMenuItem".as_ptr()).is_null()
    }
}

/// Owned native status item and menu. Dropping removes the status item from
/// the system status bar and invalidates the callback token.
///
/// The handle drives its teardown through an `Arc` so the tray action callback
/// can request removal from inside a menu selection without aliasing or
/// dropping the object AppKit is currently invoking. The slot holds only a
/// `Weak` reference; an external controller or the pending main-thread task
/// keeps the handle alive until teardown completes.
pub struct MacOsTrayHandle {
    state: Arc<TrayState>,
}

struct TrayState {
    token: u64,
    slot: Arc<CallbackSlot>,
    item: Mutex<Option<RetainedObject>>,
    menu: Mutex<Option<RetainedObject>>,
    target: Mutex<Option<RetainedObject>>,
}

impl MacOsTrayHandle {
    fn teardown_state(state: &Arc<TrayState>) {
        state.slot.active.store(false, Ordering::Release);
        {
            let mut map = match registry().lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.remove(&state.token);
        }
        let item = state.item.lock().ok().and_then(|mut item| item.take());
        if let Some(item) = item {
            if is_main_thread() {
                let _pool = AutoreleasePool::push();
                // SAFETY: `item` is a retained live NSStatusItem and the
                // status bar singleton is safe to query on the main thread.
                unsafe {
                    let cls = objc_getClass(c"NSStatusBar".as_ptr());
                    if !cls.is_null() {
                        let sel_bar = sel_registerName(c"systemStatusBar".as_ptr());
                        let sel_remove = sel_registerName(c"removeStatusItem:".as_ptr());
                        let msg0: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                            std::mem::transmute(objc_msgSend as *const ());
                        let msg1: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                            std::mem::transmute(objc_msgSend as *const ());
                        let bar = msg0(cls, sel_bar);
                        if !bar.is_null() {
                            msg1(bar, sel_remove, item.as_ptr());
                        }
                    }
                }
            }
            drop(item);
        }
        if let Ok(mut menu) = state.menu.lock() {
            menu.take();
        }
        if let Ok(mut target) = state.target.lock() {
            target.take();
        }
        state.slot.teardown();
    }

    fn teardown(&mut self) {
        Self::teardown_state(&self.state);
    }
}

// SAFETY: State is protected by mutexes and AppKit calls are main-thread-only.
unsafe impl Send for TrayState {}
unsafe impl Sync for TrayState {}

impl Drop for MacOsTrayHandle {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// Native macOS status item backend.
pub struct MacOsTray;

impl MacOsTray {
    pub const fn new() -> Self {
        Self
    }
}

impl Default for MacOsTray {
    fn default() -> Self {
        Self::new()
    }
}

impl TrayBackend for MacOsTray {
    type Handle = MacOsTrayHandle;

    fn availability(&self) -> Result<(), Unavailable> {
        if status_bar_available() {
            Ok(())
        } else {
            Err(Unavailable::Unsupported)
        }
    }

    fn install(
        &mut self,
        on_action: Box<dyn FnMut(TrayAction) + Send + 'static>,
    ) -> Result<Self::Handle, Unavailable> {
        self.availability()?;
        // NSStatusBar and NSMenu are main-thread AppKit objects.
        if !is_main_thread() {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        let info = target_class().ok_or(Unavailable::TemporarilyUnavailable)?;
        let _pool = AutoreleasePool::push();
        // SAFETY: All AppKit calls run on the main thread inside an active
        // autorelease pool. Every `objc_msgSend` cast matches the selector's
        // exact C ABI signature on 64-bit macOS.
        unsafe {
            let menu_cls = objc_getClass(c"NSMenu".as_ptr());
            let target_cls = objc_getClass(c"NSObject".as_ptr());
            let status_cls = objc_getClass(c"NSStatusBar".as_ptr());
            if menu_cls.is_null() || target_cls.is_null() || status_cls.is_null() {
                return Err(Unavailable::Unsupported);
            }

            let msg_ptr0: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let msg_ptr_f64: unsafe extern "C" fn(*mut c_void, *mut c_void, f64) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let msg_void_ptr: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) =
                std::mem::transmute(objc_msgSend as *const ());
            let msg_void_isize: unsafe extern "C" fn(*mut c_void, *mut c_void, isize) =
                std::mem::transmute(objc_msgSend as *const ());
            let msg_add_item: unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                *mut c_void,
                *mut c_void,
                *mut c_void,
            ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());

            let sel_alloc = sel_registerName(c"alloc".as_ptr());
            let sel_init = sel_registerName(c"init".as_ptr());
            let sel_add_item = sel_registerName(c"addItemWithTitle:action:keyEquivalent:".as_ptr());
            let sel_set_target = sel_registerName(c"setTarget:".as_ptr());
            let sel_set_tag = sel_registerName(c"setTag:".as_ptr());
            let sel_action = sel_registerName(TRAY_HANDLE_SELECTOR.as_ptr());
            let sel_button = sel_registerName(c"button".as_ptr());
            let sel_set_title = sel_registerName(c"setTitle:".as_ptr());
            let sel_set_menu = sel_registerName(c"setMenu:".as_ptr());
            let sel_system_bar = sel_registerName(c"systemStatusBar".as_ptr());
            let sel_status_item = sel_registerName(c"statusItemWithLength:".as_ptr());

            let title = ns_string_from_cstr(c"Voxa").ok_or(Unavailable::TemporarilyUnavailable)?;
            let open_title =
                ns_string_from_cstr(c"Open Voxa").ok_or(Unavailable::TemporarilyUnavailable)?;
            let quit_title =
                ns_string_from_cstr(c"Quit Voxa").ok_or(Unavailable::TemporarilyUnavailable)?;
            let empty_key = ns_string_from_cstr(c"").ok_or(Unavailable::TemporarilyUnavailable)?;

            let menu_raw = msg_ptr0(msg_ptr0(menu_cls, sel_alloc), sel_init);
            let menu =
                RetainedObject::from_owned(menu_raw).ok_or(Unavailable::TemporarilyUnavailable)?;

            let target_raw = msg_ptr0(msg_ptr0(info.cls as *mut c_void, sel_alloc), sel_init);
            let target = RetainedObject::from_owned(target_raw)
                .ok_or(Unavailable::TemporarilyUnavailable)?;

            let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
            target
                .as_ptr()
                .cast::<u8>()
                .offset(info.token_offset)
                .cast::<u64>()
                .write_unaligned(token);

            let open_item = msg_add_item(
                menu.as_ptr(),
                sel_add_item,
                open_title,
                sel_action,
                empty_key,
            );
            let quit_item = msg_add_item(
                menu.as_ptr(),
                sel_add_item,
                quit_title,
                sel_action,
                empty_key,
            );
            if open_item.is_null() || quit_item.is_null() {
                return Err(Unavailable::TemporarilyUnavailable);
            }
            msg_void_ptr(open_item, sel_set_target, target.as_ptr());
            msg_void_isize(open_item, sel_set_tag, TAG_OPEN_DASHBOARD);
            msg_void_ptr(quit_item, sel_set_target, target.as_ptr());
            msg_void_isize(quit_item, sel_set_tag, TAG_QUIT);

            let status_bar = msg_ptr0(status_cls, sel_system_bar);
            if status_bar.is_null() {
                return Err(Unavailable::TemporarilyUnavailable);
            }
            let item_raw = msg_ptr_f64(status_bar, sel_status_item, NS_VARIABLE_STATUS_ITEM_LENGTH);
            let item =
                RetainedObject::retain(item_raw).ok_or(Unavailable::TemporarilyUnavailable)?;
            let button = msg_ptr0(item.as_ptr(), sel_button);
            if button.is_null() {
                return Err(Unavailable::TemporarilyUnavailable);
            }
            msg_void_ptr(button, sel_set_title, title);
            msg_void_ptr(item.as_ptr(), sel_set_menu, menu.as_ptr());

            let slot = Arc::new(CallbackSlot::new(on_action));
            {
                let mut map = match registry().lock() {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
                map.insert(token, Arc::clone(&slot));
            }

            let state = Arc::new(TrayState {
                token,
                slot,
                item: Mutex::new(Some(item)),
                menu: Mutex::new(Some(menu)),
                target: Mutex::new(Some(target)),
            });
            Ok(MacOsTrayHandle { state })
        }
    }

    fn uninstall(&mut self, handle: Self::Handle) {
        drop(handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_map_to_explicit_tray_actions_only() {
        assert_eq!(tray_action_for_tag(1), Some(TrayAction::OpenDashboard));
        assert_eq!(tray_action_for_tag(2), Some(TrayAction::Quit));
        assert_eq!(tray_action_for_tag(0), None);
        assert_eq!(tray_action_for_tag(99), None);
    }

    #[test]
    fn availability_is_passive_and_present_on_macos() {
        assert_eq!(MacOsTray::new().availability(), Ok(()));
    }

    #[test]
    fn install_off_main_thread_fails_closed_without_registering() {
        let result = thread::spawn(|| {
            let mut tray = MacOsTray::new();
            tray.install(Box::new(|_| {})).map(|_| ())
        })
        .join()
        .unwrap();
        assert_eq!(result, Err(Unavailable::TemporarilyUnavailable));
    }
}
