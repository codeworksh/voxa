//! Native macOS platform services, Quartz paste gesture, CoreAudio playback
//! control, and Apple Events media control.
//!
//! Quartz Command-V for the checked destination: posting provides no
//! acknowledgement from the editor, so never retry a submitted event.
#![cfg(target_os = "macos")]

pub mod clipboard;
pub mod lifecycle;
pub mod media;
mod objc;
pub mod platform;
pub mod playback;
pub mod shortcuts;
pub mod tray;

pub use clipboard::{MacOsClipboard, MacOsClipboardLease};
pub use lifecycle::{
    ActivationPolicy, BootstrapOptions, LifecycleCallback, LifecycleEvent, LifecycleHandle,
    LifecycleObserver, MacOsBootstrap, MacOsPlatformServices,
};
pub use platform::{MacOsPlatform, MacOsShortcutRegistration, ShortcutBinding};
pub use shortcuts::{
    CarbonHotKeyHandle, CarbonHotKeyOps, EVENT_HOTKEY_EXISTS_ERR, HotKeyEdgeCallback,
    LiveCarbonOps, MacOsCarbonEventHandler, MacOsShortcutBackend, MacOsShortcutManager,
    macos_key_code, macos_modifiers,
};
pub use tray::{MacOsTray, MacOsTrayHandle};

use std::ffi::c_void;
use std::ptr::NonNull;
use voxa_platform::{
    Permission, Unavailable,
    insertion::{InsertionFacility, PasteGesture},
};

const PRIVATE_STATE: i32 = -1;
const ANSI_V: u16 = 9;
const COMMAND: u64 = 1 << 20;
const HID_TAP: u32 = 0;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGEventSourceCreate(state: i32) -> *mut c_void;
    fn CGEventCreateKeyboardEvent(source: *mut c_void, key: u16, down: bool) -> *mut c_void;
    fn CGEventSetFlags(event: *mut c_void, flags: u64);
    fn CGEventPost(tap: u32, event: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: *const c_void);
}

struct Owned(NonNull<c_void>);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: Only non-null Create-rule objects enter this private owner.
        // Quartz borrows the events, so each reference is released exactly once.
        unsafe { CFRelease(self.0.as_ptr()) }
    }
}

fn command_v() -> Result<[Owned; 2], Unavailable> {
    // SAFETY: The private source stays live until both keyboard events have
    // been created. Every allocation is checked before use and owned on success.
    unsafe {
        let source = Owned(
            NonNull::new(CGEventSourceCreate(PRIVATE_STATE))
                .ok_or(Unavailable::TemporarilyUnavailable)?,
        );
        let event = |down| {
            let key = Owned(
                NonNull::new(CGEventCreateKeyboardEvent(source.0.as_ptr(), ANSI_V, down))
                    .ok_or(Unavailable::TemporarilyUnavailable)?,
            );
            CGEventSetFlags(key.0.as_ptr(), COMMAND);
            Ok(key)
        };
        Ok([event(true)?, event(false)?])
    }
}

fn paste(
    still_current: &mut dyn FnMut() -> bool,
    mut post: impl FnMut(&Owned),
) -> Result<(), Unavailable> {
    let events = command_v()?;
    if !still_current() {
        return Err(Unavailable::TemporarilyUnavailable);
    }
    for event in &events {
        post(event);
    }
    Ok(())
}

pub struct MacOsPaste;

impl MacOsPaste {
    /// For the desktop bridge, which owns the target and pasteboard lease.
    /// The callback must revalidate both before permitting the first key.
    pub fn post_checked(&mut self, still_current: &mut dyn FnMut() -> bool) -> bool {
        self.post(still_current).is_ok()
    }
}

impl PasteGesture for MacOsPaste {
    fn facility(&self) -> InsertionFacility {
        InsertionFacility::MacOsAccessibility
    }

    fn post(&mut self, still_current: &mut dyn FnMut() -> bool) -> Result<(), Unavailable> {
        // SAFETY: Passive, argument-free query that never requests access.
        if !unsafe { CGPreflightPostEventAccess() } {
            return Err(Unavailable::PermissionRequired(Permission::TextInsertion));
        }
        paste(still_current, |event| {
            // SAFETY: Both events exist before either post and remain live
            // for the duration of the calls. No callbacks or pointers escape.
            unsafe { CGEventPost(HID_TAP, event.0.as_ptr()) }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" {
        fn CGEventGetType(event: *mut c_void) -> u32;
        fn CGEventGetFlags(event: *mut c_void) -> u64;
        fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
    }

    #[test]
    fn creates_command_v_down_and_up_without_posting() {
        let mut kinds = Vec::new();
        paste(&mut || true, |event| {
            // SAFETY: Inspect our own live Quartz events without sending input.
            unsafe {
                kinds.push(CGEventGetType(event.0.as_ptr()));
                assert_eq!(CGEventGetFlags(event.0.as_ptr()), COMMAND);
                // kCGKeyboardEventKeycode
                assert_eq!(
                    CGEventGetIntegerValueField(event.0.as_ptr(), 9),
                    i64::from(ANSI_V)
                );
            }
        })
        .unwrap();
        assert_eq!(kinds, [10, 11]);
    }

    #[test]
    fn invalidated_destination_sends_neither_key() {
        assert!(paste(&mut || false, |_| panic!("unexpected post")).is_err());
    }
}
