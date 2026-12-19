//! Windows platform services implemented with direct Win32 Rust bindings.
//!
//! Pure message decoding, lifecycle state transitions, and capability
//! evaluation compile and run tests on any host OS. Native Win32 FFI bindings
//! (`SendInput`, message-only window, WTS session notifications, and desktop
//! session probing) are gated behind `#[cfg(target_os = "windows")]`.

pub mod capabilities;
pub mod launch_at_login;
pub mod lifecycle;
pub mod messages;
#[cfg(target_os = "windows")]
pub mod native;
#[cfg(any(target_os = "windows", test))]
pub mod paste;
pub mod platform;
pub mod shortcuts;

pub use capabilities::{
    ALL_CAPABILITIES, CapabilityStatus, SessionSnapshot, capability_report, desktop,
    evaluate_authorization, evaluate_capability, insertion_facility,
};
pub use launch_at_login::{LaunchAtLogin, LaunchOps, RegistryOps};
pub use lifecycle::{LifecycleEvent, LifecyclePhase, LifecycleRouter, ShutdownReason};
pub use messages::{MessageDisposition, RawMessage, WindowMessage, decode_message};
#[cfg(target_os = "windows")]
pub use native::{MessageHandle, MessageWindow, WindowsError, probe_live_session};
#[cfg(target_os = "windows")]
pub use paste::WindowsPaste;
pub use platform::{
    LiveWindowsProbe, SessionProbe, WindowsClipboardLease, WindowsPlatform,
    WindowsShortcutRegistration,
};
#[cfg(target_os = "windows")]
pub use shortcuts::Win32HotKeyOps;
pub use shortcuts::{
    ERROR_HOTKEY_ALREADY_REGISTERED, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    WindowsHotKeyOps, WindowsHotKeyToken, WindowsShortcutBackend, WindowsShortcutController,
    windows_modifiers, windows_virtual_key,
};
