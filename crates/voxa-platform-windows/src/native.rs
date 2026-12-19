//! Native Win32 bindings for Windows message handling, lifecycle, session
//! probing, and deterministic resource cleanup.
//!
//! All Win32 calls use direct `extern "system"` FFI against `user32`,
//! `kernel32`, and `wtsapi32` with no extra crate dependencies.

use std::cell::RefCell;
use std::ffi::c_void;
use std::fmt;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};

use voxa_platform::Authorization;

use crate::capabilities::SessionSnapshot;
use crate::lifecycle::{LifecycleEvent, LifecyclePhase, LifecycleRouter};
use crate::messages::{
    MessageDisposition, RawMessage, WM_ACTIVATEAPP, WM_NCDESTROY, WM_VOXA_SHUTDOWN, WM_VOXA_WAKEUP,
};

type Bool = i32;
type Atom = u16;
type Dword = u32;
type Uint = u32;
type Hwnd = *mut c_void;
type Hinstance = *mut c_void;
type Hicon = *mut c_void;
type Hcursor = *mut c_void;
type Hbrush = *mut c_void;
type Hmenu = *mut c_void;
type Hwinsta = *mut c_void;
type Wparam = usize;
type Lparam = isize;
type Lresult = isize;
type WndProc = unsafe extern "system" fn(Hwnd, Uint, Wparam, Lparam) -> Lresult;

const HWND_MESSAGE: Hwnd = (-3isize) as Hwnd;
const GWLP_USERDATA: i32 = -21;
const PM_REMOVE: Uint = 0x0001;
const UOI_FLAGS: Dword = 1;
const WSF_VISIBLE: Dword = 0x0001;
const SM_REMOTESESSION: i32 = 0x1000;
const NOTIFY_FOR_THIS_SESSION: Dword = 0;

#[repr(C)]
struct WndClassExW {
    cb_size: Uint,
    style: Uint,
    lpfn_wnd_proc: Option<WndProc>,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: Hinstance,
    h_icon: Hicon,
    h_cursor: Hcursor,
    hbr_background: Hbrush,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
    h_icon_sm: Hicon,
}

#[repr(C)]
#[derive(Default)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: Uint,
    w_param: Wparam,
    l_param: Lparam,
    time: Dword,
    pt: Point,
}

impl Default for Msg {
    fn default() -> Self {
        Self {
            hwnd: null_mut(),
            message: 0,
            w_param: 0,
            l_param: 0,
            time: 0,
            pt: Point::default(),
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct UserObjectFlags {
    f_inherit: Bool,
    f_reserved: Bool,
    dw_flags: Dword,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassExW(wc: *const WndClassExW) -> Atom;
    fn UnregisterClassW(class_name: *const u16, instance: Hinstance) -> Bool;
    fn CreateWindowExW(
        ex_style: Dword,
        class_name: *const u16,
        window_name: *const u16,
        style: Dword,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Hwnd,
        menu: Hmenu,
        instance: Hinstance,
        param: *mut c_void,
    ) -> Hwnd;
    fn DestroyWindow(hwnd: Hwnd) -> Bool;
    fn DefWindowProcW(hwnd: Hwnd, msg: Uint, wparam: Wparam, lparam: Lparam) -> Lresult;
    fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: Uint, max: Uint) -> Bool;
    fn PeekMessageW(msg: *mut Msg, hwnd: Hwnd, min: Uint, max: Uint, remove: Uint) -> Bool;
    fn TranslateMessage(msg: *const Msg) -> Bool;
    fn DispatchMessageW(msg: *const Msg) -> Lresult;
    fn PostMessageW(hwnd: Hwnd, msg: Uint, wparam: Wparam, lparam: Lparam) -> Bool;
    fn SendMessageW(hwnd: Hwnd, msg: Uint, wparam: Wparam, lparam: Lparam) -> Lresult;
    fn PostQuitMessage(exit_code: i32);
    fn GetProcessWindowStation() -> Hwinsta;
    fn GetUserObjectInformationW(
        obj: Hwinsta,
        index: Dword,
        info: *mut c_void,
        length: Dword,
        length_needed: *mut Dword,
    ) -> Bool;
    fn GetSystemMetrics(index: i32) -> i32;

    #[cfg(target_pointer_width = "64")]
    fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, new_long: isize) -> isize;
    #[cfg(target_pointer_width = "64")]
    fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;

    #[cfg(target_pointer_width = "32")]
    fn SetWindowLongW(hwnd: Hwnd, index: i32, new_long: i32) -> i32;
    #[cfg(target_pointer_width = "32")]
    fn GetWindowLongW(hwnd: Hwnd, index: i32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(module_name: *const u16) -> Hinstance;
    fn GetCurrentProcessId() -> Dword;
    fn GetCurrentThreadId() -> Dword;
    fn GetLastError() -> Dword;
}

#[link(name = "wtsapi32")]
unsafe extern "system" {
    fn WTSRegisterSessionNotification(hwnd: Hwnd, flags: Dword) -> Bool;
    fn WTSUnRegisterSessionNotification(hwnd: Hwnd) -> Bool;
}

#[cfg(target_pointer_width = "64")]
unsafe fn set_window_userdata(hwnd: Hwnd, value: isize) -> isize {
    // SAFETY: Caller guarantees `hwnd` is a valid window owned by the current thread.
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, value) }
}

#[cfg(target_pointer_width = "64")]
unsafe fn get_window_userdata(hwnd: Hwnd) -> isize {
    // SAFETY: Caller guarantees `hwnd` is a valid window handle passed to WndProc.
    unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) }
}

#[cfg(target_pointer_width = "32")]
unsafe fn set_window_userdata(hwnd: Hwnd, value: isize) -> isize {
    // SAFETY: Caller guarantees `hwnd` is a valid window owned by the current thread.
    unsafe { SetWindowLongW(hwnd, GWLP_USERDATA, value as i32) as isize }
}

#[cfg(target_pointer_width = "32")]
unsafe fn get_window_userdata(hwnd: Hwnd) -> isize {
    // SAFETY: Caller guarantees `hwnd` is a valid window handle passed to WndProc.
    unsafe { GetWindowLongW(hwnd, GWLP_USERDATA) as isize }
}

/// Errors returned while bootstrapping or pumping the Windows message window.
/// Contains only numeric Win32 error codes, never user text or paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsError {
    ModuleHandleFailed(u32),
    RegisterClassFailed(u32),
    CreateWindowFailed(u32),
    MessageLoopFailed(u32),
}

impl fmt::Display for WindowsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModuleHandleFailed(code) => write!(f, "GetModuleHandleW failed ({code})"),
            Self::RegisterClassFailed(code) => write!(f, "RegisterClassExW failed ({code})"),
            Self::CreateWindowFailed(code) => write!(f, "CreateWindowExW failed ({code})"),
            Self::MessageLoopFailed(code) => write!(f, "GetMessageW failed ({code})"),
        }
    }
}

impl std::error::Error for WindowsError {}

fn last_error() -> u32 {
    // SAFETY: Thread-local Win32 error query with no pointer arguments.
    unsafe { GetLastError() }
}

fn encode_utf16_nul(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Passive probe of the current Windows desktop session.
///
/// Queries the process window station flags (`WSF_VISIBLE`) and Remote Desktop
/// metric (`SM_REMOTESESSION`) without prompting or modifying OS state.
pub fn probe_live_session() -> SessionSnapshot {
    // SAFETY: GetProcessWindowStation returns a borrowed process handle that
    // must not be closed. GetUserObjectInformationW writes into a stack-owned
    // UserObjectFlags struct with exact byte size.
    let interactive_desktop = unsafe {
        let station = GetProcessWindowStation();
        if station.is_null() {
            false
        } else {
            let mut flags = UserObjectFlags::default();
            let mut needed = 0u32;
            let ok = GetUserObjectInformationW(
                station,
                UOI_FLAGS,
                (&mut flags as *mut UserObjectFlags).cast::<c_void>(),
                size_of::<UserObjectFlags>() as Dword,
                &mut needed,
            );
            ok != 0 && (flags.dw_flags & WSF_VISIBLE) != 0
        }
    };

    // SAFETY: Passive, argument-free system metric query.
    let remote_session = unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 };

    if !interactive_desktop {
        return SessionSnapshot {
            remote_session,
            ..SessionSnapshot::non_interactive()
        };
    }

    SessionSnapshot {
        interactive_desktop: true,
        session_locked: false,
        remote_session,
        // Win32 desktop apps cannot distinguish OS microphone privacy toggle
        // without opening a capture device or reading privacy state; report
        // Granted on interactive desktops until WASAPI capture probes it.
        microphone_access: Authorization::Granted,
        text_insertion_access: Authorization::Granted,
    }
}

/// Thread-safe handle for posting wakeup or shutdown messages to a running
/// [`MessageWindow`]. Automatically becomes a no-op once the window is torn
/// down.
#[derive(Clone)]
pub struct MessageHandle {
    hwnd: Arc<AtomicIsize>,
}

impl MessageHandle {
    /// Post [`WM_VOXA_WAKEUP`] to the message window. Returns `false` if the
    /// window has already been torn down or `PostMessageW` failed.
    pub fn post_wakeup(&self) -> bool {
        self.post(WM_VOXA_WAKEUP, 0, 0)
    }

    /// Post [`WM_VOXA_SHUTDOWN`] to the message window. Returns `false` if the
    /// window has already been torn down or `PostMessageW` failed.
    pub fn post_shutdown(&self) -> bool {
        self.post(WM_VOXA_SHUTDOWN, 0, 0)
    }

    fn post(&self, msg: u32, wparam: usize, lparam: isize) -> bool {
        let raw = self.hwnd.load(Ordering::Acquire);
        if raw == 0 {
            return false;
        }
        // SAFETY: `PostMessageW` is documented thread-safe by Win32. If the
        // window is destroyed concurrently, Win32 rejects the handle with
        // ERROR_INVALID_WINDOW_HANDLE and returns 0 without dereferencing our
        // Rust state.
        unsafe { PostMessageW(raw as Hwnd, msg, wparam, lparam) != 0 }
    }
}

/// Heap-allocated context pointed to by `GWLP_USERDATA` while the native
/// `HWND` is live.
///
/// Ownership and lifetime invariant:
/// - Owned exclusively by `MessageWindow` on the creating thread.
/// - `RefCell` prevents aliasing `&mut` if a Win32 API (such as `DestroyWindow`)
///   synchronously re-enters `wnd_proc` on the same thread.
/// - `MessageWindow::drop` clears `GWLP_USERDATA` to `0` and destroys the
///   window BEFORE dropping this `Box`, so `wnd_proc` can never dereference
///   freed memory.
struct WindowContext {
    router: RefCell<LifecycleRouter>,
    destroyed: AtomicBool,
    shared_hwnd: Arc<AtomicIsize>,
}

static CLASS_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Thread-affine Windows message-only window (`HWND_MESSAGE`) driving the
/// [`LifecycleRouter`].
///
/// Must be created, pumped, and dropped on the same UI/platform thread.
pub struct MessageWindow {
    hwnd: Hwnd,
    hinstance: Hinstance,
    class_name: Vec<u16>,
    wts_registered: bool,
    owner_thread_id: u32,
    context: Box<WindowContext>,
    // Enforce !Send and !Sync: Win32 HWNDs are thread-affine.
    _not_send_sync: PhantomData<*mut ()>,
}

impl MessageWindow {
    /// Register a unique window class, create an `HWND_MESSAGE` window,
    /// subscribe to WTS session notifications when available, and start the
    /// lifecycle router.
    pub fn new(handler: impl FnMut(LifecycleEvent) + 'static) -> Result<Self, WindowsError> {
        // SAFETY: Passing null returns the module handle for the current executable.
        let hinstance = unsafe { GetModuleHandleW(null()) };
        if hinstance.is_null() {
            return Err(WindowsError::ModuleHandleFailed(last_error()));
        }

        // SAFETY: Process/thread ID queries take no pointers and cannot fail.
        let pid = unsafe { GetCurrentProcessId() };
        let owner_thread_id = unsafe { GetCurrentThreadId() };
        let seq = CLASS_COUNTER.fetch_add(1, Ordering::Relaxed);
        let class_name = encode_utf16_nul(&format!("VoxaMessageWindow_{pid}_{seq}"));
        let window_name = encode_utf16_nul("VoxaMessageHost");

        let wc = WndClassExW {
            cb_size: size_of::<WndClassExW>() as Uint,
            style: 0,
            lpfn_wnd_proc: Some(wnd_proc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinstance,
            h_icon: null_mut(),
            h_cursor: null_mut(),
            hbr_background: null_mut(),
            lpsz_menu_name: null(),
            lpsz_class_name: class_name.as_ptr(),
            h_icon_sm: null_mut(),
        };

        // SAFETY: `wc` is initialized with exact `cb_size` and valid NUL-terminated
        // UTF-16 `class_name` for the duration of this synchronous call.
        let atom = unsafe { RegisterClassExW(&wc) };
        if atom == 0 {
            return Err(WindowsError::RegisterClassFailed(last_error()));
        }

        // SAFETY: `class_name` and `window_name` are NUL-terminated UTF-16
        // buffers. `HWND_MESSAGE` creates a message-only window without UI.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                window_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                hinstance,
                null_mut(),
            )
        };
        if hwnd.is_null() {
            let err = last_error();
            // SAFETY: Roll back the registered class on window creation failure.
            unsafe {
                UnregisterClassW(class_name.as_ptr(), hinstance);
            }
            return Err(WindowsError::CreateWindowFailed(err));
        }

        let shared_hwnd = Arc::new(AtomicIsize::new(hwnd as isize));
        let context = Box::new(WindowContext {
            router: RefCell::new(LifecycleRouter::new(handler)),
            destroyed: AtomicBool::new(false),
            shared_hwnd,
        });

        let context_ptr = (&*context as *const WindowContext) as isize;
        // SAFETY: `hwnd` is live and owned by this thread. `context` is boxed at
        // a stable heap address and `Drop` clears `GWLP_USERDATA` before freeing it.
        unsafe {
            set_window_userdata(hwnd, context_ptr);
        }

        // Best-effort WTS session notification registration (may fail in
        // stripped headless containers; non-fatal).
        // SAFETY: `hwnd` is a valid window owned by the current thread.
        let wts_registered =
            unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) != 0 };

        let window = Self {
            hwnd,
            hinstance,
            class_name,
            wts_registered,
            owner_thread_id,
            context,
            _not_send_sync: PhantomData,
        };

        if let Ok(mut router) = window.context.router.try_borrow_mut() {
            router.start();
        }

        Ok(window)
    }

    /// Return a thread-safe handle for posting wakeup/shutdown messages.
    pub fn handle(&self) -> MessageHandle {
        MessageHandle {
            hwnd: Arc::clone(&self.context.shared_hwnd),
        }
    }

    /// Thread ID that created and owns this message window.
    pub fn owner_thread_id(&self) -> u32 {
        self.owner_thread_id
    }

    pub fn phase(&self) -> LifecyclePhase {
        self.context.router.borrow().phase()
    }

    pub fn is_active(&self) -> bool {
        self.context.router.borrow().is_active()
    }

    pub fn is_session_locked(&self) -> bool {
        self.context.router.borrow().is_session_locked()
    }

    pub fn is_destroyed(&self) -> bool {
        self.context.destroyed.load(Ordering::Acquire)
    }

    /// Synchronously send a `WM_ACTIVATEAPP` message to this window.
    /// Useful for testing activation transitions on Windows.
    pub fn send_activate_app(&self, active: bool) {
        if self.is_destroyed() {
            return;
        }
        // SAFETY: `self.hwnd` is live and owned by the current thread.
        unsafe {
            SendMessageW(
                self.hwnd,
                WM_ACTIVATEAPP,
                usize::from(active),
                self.owner_thread_id as isize,
            );
        }
    }

    /// Non-blocking drain of all currently queued messages for this window.
    /// Returns the number of messages dispatched.
    pub fn pump_pending(&mut self) -> usize {
        let mut count = 0;
        let mut msg = Msg::default();
        loop {
            // SAFETY: `msg` is a valid stack-allocated MSG struct; `PM_REMOVE`
            // dequeues messages on the owning thread without blocking.
            let has_msg = unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 };
            if !has_msg {
                break;
            }
            count += 1;
            if msg.message == crate::messages::WM_QUIT {
                break;
            }
            // SAFETY: `msg` was populated by `PeekMessageW` on this thread.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        count
    }

    /// Run the blocking Win32 message loop until `WM_QUIT` or an error.
    pub fn run_loop(&mut self) -> Result<(), WindowsError> {
        let mut msg = Msg::default();
        loop {
            // SAFETY: `msg` is a valid stack-allocated MSG struct on the owning thread.
            let status = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
            if status == -1 {
                return Err(WindowsError::MessageLoopFailed(last_error()));
            }
            if status == 0 {
                return Ok(());
            }
            // SAFETY: `msg` was populated by `GetMessageW` on this thread.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for MessageWindow {
    fn drop(&mut self) {
        // 1. Invalidate cross-thread handles immediately so no new posts target
        //    this HWND during teardown.
        self.context.shared_hwnd.store(0, Ordering::Release);

        // 2. Deterministically tear down the lifecycle and drop user callbacks
        //    before destroying the window.
        if let Ok(mut router) = self.context.router.try_borrow_mut() {
            router.teardown();
        }

        let already_destroyed = self.context.destroyed.swap(true, Ordering::AcqRel);
        if !already_destroyed && !self.hwnd.is_null() {
            if self.wts_registered {
                // SAFETY: Balances the successful `WTSRegisterSessionNotification`.
                unsafe {
                    WTSUnRegisterSessionNotification(self.hwnd);
                }
            }
            // SAFETY: Clear `GWLP_USERDATA` before `DestroyWindow` so `wnd_proc`
            // will never dereference `self.context` during or after destruction.
            unsafe {
                set_window_userdata(self.hwnd, 0);
                DestroyWindow(self.hwnd);
            }
        }

        // SAFETY: `class_name` is NUL-terminated UTF-16 and all windows of this
        // unique class have been destroyed above.
        unsafe {
            UnregisterClassW(self.class_name.as_ptr(), self.hinstance);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: Hwnd,
    msg: Uint,
    wparam: Wparam,
    lparam: Lparam,
) -> Lresult {
    let result = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `hwnd` is supplied by Win32 for this window procedure.
        let userdata = unsafe { get_window_userdata(hwnd) };
        if userdata == 0 {
            // SAFETY: No Rust state attached; delegate to default window procedure.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }

        // SAFETY: While `GWLP_USERDATA != 0`, `MessageWindow` is alive on this
        // thread and keeps `Box<WindowContext>` pinned at this address.
        let context = unsafe { &*(userdata as *const WindowContext) };

        if msg == WM_NCDESTROY {
            context.shared_hwnd.store(0, Ordering::Release);
            context.destroyed.store(true, Ordering::Release);
            if let Ok(mut router) = context.router.try_borrow_mut() {
                router.dispatch(RawMessage::new(msg, wparam, lparam));
            }
            // SAFETY: Detach pointer before the window handle becomes invalid.
            unsafe {
                set_window_userdata(hwnd, 0);
            }
            return 0;
        }

        let disposition = match context.router.try_borrow_mut() {
            Ok(mut router) => router.dispatch(RawMessage::new(msg, wparam, lparam)),
            Err(_) => MessageDisposition::DefaultWindowProc,
        };

        match disposition {
            MessageDisposition::Handled {
                lresult,
                destroy_window,
                post_quit,
            } => {
                if destroy_window {
                    // SAFETY: The `RefMut` borrow has been dropped above, so
                    // synchronous `WM_DESTROY` re-entry is safe.
                    unsafe {
                        DestroyWindow(hwnd);
                    }
                }
                if post_quit {
                    // SAFETY: Signals the owning thread's message loop to exit.
                    unsafe {
                        PostQuitMessage(0);
                    }
                }
                lresult
            }
            MessageDisposition::DefaultWindowProc => {
                // SAFETY: Unhandled message; delegate to Win32 default handler.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }));

    // Never unwind across an extern "system" FFI boundary.
    result.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::ShutdownReason;
    use crate::platform::WindowsPlatform;
    use std::rc::Rc;
    use voxa_platform::{Capability, Platform, insertion::InsertionFacility, permissions::Desktop};

    #[test]
    fn smoke_startup_activation_wakeup_and_resource_cleanup() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&events);

        let mut window =
            MessageWindow::new(move |event| sink.borrow_mut().push(event)).expect("create window");
        assert_eq!(window.phase(), LifecyclePhase::Running);
        assert!(!window.is_active());

        // Exercise application activation and deactivation.
        window.send_activate_app(true);
        assert!(window.is_active());
        window.send_activate_app(false);
        assert!(!window.is_active());

        // Exercise cross-thread wakeup and shutdown via MessageHandle.
        let handle = window.handle();
        assert!(handle.post_wakeup());
        assert!(handle.post_shutdown());
        let pumped = window.pump_pending();
        assert!(pumped >= 2);
        assert_eq!(window.phase(), LifecyclePhase::Stopped);
        assert!(window.is_destroyed());

        drop(window);
        // Handle must be invalidated after teardown/drop.
        assert!(!handle.post_wakeup());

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

    #[test]
    fn smoke_drop_cleans_up_without_explicit_shutdown() {
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&events);

        let handle = {
            let window = MessageWindow::new(move |event| sink.borrow_mut().push(event))
                .expect("create window");
            let handle = window.handle();
            window.send_activate_app(true);
            assert!(window.is_active());
            handle
        };

        assert!(!handle.post_wakeup());
        assert_eq!(
            *events.borrow(),
            vec![
                LifecycleEvent::Started,
                LifecycleEvent::Activated,
                LifecycleEvent::Stopped,
            ]
        );
    }

    #[test]
    fn smoke_live_platform_probe() {
        let platform = WindowsPlatform::new();
        assert_eq!(platform.desktop(), Desktop::Windows);
        assert_eq!(
            platform.insertion_facility(),
            Some(InsertionFacility::WindowsSendInput)
        );
        let report = platform.capability_report();
        assert_eq!(report.len(), 10);
        assert!(platform.probe(Capability::GlobalShortcuts).is_err());
    }
}
