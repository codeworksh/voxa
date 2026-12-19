//! Linux platform adapters for X11 and Wayland.
//!
//! Provides deterministic session and compositor detection, passive
//! `xdg-desktop-portal` and X11 extension discovery, a [`LinuxPlatform`]
//! implementation of [`voxa_platform::Platform`], and native paste gestures
//! ([`XTest`] and [`WaylandPortal`] on Linux targets).
//!
//! A compositor portal is not a focus oracle. The caller must independently
//! verify destination, protection and modifiers or fall back to manual copy.
//! Once V-down is attempted, success means the paste may have been sent; keep
//! the lease armed even if key release or the portal reply failed.

pub mod autostart;
pub mod capabilities;
#[cfg(target_os = "linux")]
mod native;
pub mod platform;
pub mod session;
pub mod shortcuts;

pub use autostart::Autostart;
pub use capabilities::{
    CapabilityProbe, LinuxCapabilities, PortalInterface, REMOTE_DESKTOP_KEYBOARD_DEVICE,
    RemoteDesktopPortal, StaticProbe, SystemCapabilities, SystemProbe, WaylandCapabilities,
    X11Capabilities,
};
#[cfg(target_os = "linux")]
pub use native::{WaylandPortal, XTest};
pub use platform::{ClipboardLease, LinuxPlatform, ShortcutRegistration};
pub use session::{Compositor, SessionBackend, SessionEnv, SessionInfo, detect_session};
pub use shortcuts::{
    LinuxNativeError, LinuxShortcutBackend, LinuxShortcutController, LinuxShortcutOps,
    LinuxShortcutToken, PortalShortcutSignal, X11_BAD_ACCESS, X11_CONTROL_MASK, X11_LOCK_MASK,
    X11_MOD1_MASK, X11_MOD2_MASK, X11_MOD4_MASK, X11_SHIFT_MASK, x11_keysym, x11_modifiers,
    xdg_portal_trigger,
};
#[cfg(target_os = "linux")]
pub use shortcuts::{WaylandGlobalShortcutsClient, X11KeyGrabber};

#[cfg(any(target_os = "linux", test))]
use voxa_platform::Unavailable;
#[cfg(any(target_os = "linux", test))]
pub(crate) const CONTROL_L: i32 = 0xffe3;
#[cfg(any(target_os = "linux", test))]
pub(crate) const V: i32 = b'v' as i32;

// A failed press may have reached the desktop before its reply was lost.
// Always attempt releases in reverse order and never retry a press.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn chord(
    still_current: &mut dyn FnMut() -> bool,
    mut emit: impl FnMut(i32, bool) -> bool,
) -> Result<(), Unavailable> {
    if !still_current() {
        return Err(Unavailable::TemporarilyUnavailable);
    }
    let ctrl = emit(CONTROL_L, true);
    let try_v = ctrl && still_current();
    if try_v {
        // Once V-down has been submitted a lost reply or failed key-up
        // cannot rule out a pending paste. Keep the lease armed for the
        // read grace period even if the transport reports an error.
        emit(V, true);
        emit(V, false);
    }
    emit(CONTROL_L, false);
    if try_v {
        Ok(())
    } else {
        Err(Unavailable::TemporarilyUnavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lost_lease_sends_no_events() {
        assert!(chord(&mut || false, |_, _| panic!("unexpected key event")).is_err());
    }

    #[test]
    fn loss_between_keys_releases_only_control() {
        let mut events = vec![];
        let mut checks = [true, false].into_iter();
        assert!(
            chord(&mut || checks.next().unwrap(), |key, down| {
                events.push((key, down));
                true
            })
            .is_err()
        );
        assert_eq!(events, [(CONTROL_L, true), (CONTROL_L, false)]);
    }

    #[test]
    fn uncertain_paste_keeps_lease_and_never_retries() {
        for fail in 0..=4 {
            let mut events = vec![];
            let result = chord(&mut || true, |key, down| {
                events.push((key, down));
                events.len() != fail
            });
            assert_eq!(result.is_ok(), fail != 1);
            if fail == 1 {
                assert_eq!(events, [(CONTROL_L, true), (CONTROL_L, false)]);
            } else {
                assert_eq!(
                    events,
                    [(CONTROL_L, true), (V, true), (V, false), (CONTROL_L, false)]
                );
            }
        }
    }
}
