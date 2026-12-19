//! Native macOS implementation of [`voxa_platform::Platform`].
//!
//! All [`Platform::probe`] and [`Permissions::authorization`] queries are
//! strictly passive: they inspect live OS state on every call without
//! prompting the user or mutating settings. Permission requests and system
//! settings links run only when explicitly invoked by user-initiated methods.

use std::{
    ffi::{CStr, c_void},
    ptr,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
use voxa_platform::{
    Authorization, Capability, Clipboard, Permission, Permissions, Platform, Restoration, Shortcut,
    Shortcuts, SystemIntegration, Unavailable, permissions::Desktop,
};

use crate::{
    clipboard::{MacOsClipboard, MacOsClipboardLease, general_pasteboard_available},
    objc::{AutoreleasePool, ns_string_from_cstr, objc_getClass, objc_msgSend, sel_registerName},
    playback::probe_volume_capability,
    tray::status_bar_available,
};

const MIC_SETTINGS_URL: &CStr =
    c"x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone";
const ACCESSIBILITY_SETTINGS_URL: &CStr =
    c"x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

const VOXA_HOTKEY_SIGNATURE: u32 = u32::from_be_bytes(*b"Voxa");
const EVENT_HOTKEY_EXISTS_ERR: i32 = -9878;

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    static AVMediaTypeAudio: *mut c_void;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: *mut c_void;
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
}

#[link(name = "ServiceManagement", kind = "framework")]
unsafe extern "C" {}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventHotKeyId {
    signature: u32,
    id: u32,
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn GetApplicationEventTarget() -> *mut c_void;
    fn RegisterEventHotKey(
        in_hot_key_code: u32,
        in_hot_key_modifiers: u32,
        in_hot_key_id: EventHotKeyId,
        in_target: *mut c_void,
        in_options: u32,
        out_ref: *mut *mut c_void,
    ) -> i32;
    fn UnregisterEventHotKey(in_hot_key: *mut c_void) -> i32;
}

unsafe extern "C" {
    static _NSConcreteGlobalBlock: *const c_void;
}

const BLOCK_IS_GLOBAL: i32 = 1 << 28;

#[repr(C)]
struct BlockDescriptor {
    reserved: usize,
    size: usize,
}

#[repr(C)]
struct NoopBoolBlock {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: extern "C" fn(*mut c_void, u8),
    descriptor: *const BlockDescriptor,
}

// SAFETY: `NoopBoolBlock` is an immutable global Objective-C block with no
// captured state (`BLOCK_IS_GLOBAL`). `Block_copy` and `Block_release` are
// no-ops on global blocks.
unsafe impl Sync for NoopBoolBlock {}

extern "C" fn noop_permission_completion(_block: *mut c_void, _granted: u8) {}

static NOOP_BLOCK_DESCRIPTOR: BlockDescriptor = BlockDescriptor {
    reserved: 0,
    size: std::mem::size_of::<NoopBoolBlock>(),
};

static NOOP_PERMISSION_BLOCK: NoopBoolBlock = NoopBoolBlock {
    isa: ptr::addr_of!(_NSConcreteGlobalBlock).cast(),
    flags: BLOCK_IS_GLOBAL,
    reserved: 0,
    invoke: noop_permission_completion,
    descriptor: ptr::addr_of!(NOOP_BLOCK_DESCRIPTOR),
};

fn av_authorization_status(status: isize) -> Authorization {
    match status {
        0 => Authorization::NotDetermined,
        1 => Authorization::Restricted,
        2 => Authorization::Denied,
        3 => Authorization::Granted,
        _ => Authorization::Denied,
    }
}

fn microphone_authorization_passive() -> Result<Authorization, Unavailable> {
    let _pool = AutoreleasePool::push();
    // SAFETY: `AVCaptureDevice authorizationStatusForMediaType:` is a passive
    // AVFoundation query that never triggers a permission prompt.
    unsafe {
        let cls = objc_getClass(c"AVCaptureDevice".as_ptr());
        if cls.is_null() {
            return Err(Unavailable::Unsupported);
        }
        let media_type = if !AVMediaTypeAudio.is_null() {
            AVMediaTypeAudio
        } else {
            ns_string_from_cstr(c"soun").ok_or(Unavailable::TemporarilyUnavailable)?
        };
        let sel = sel_registerName(c"authorizationStatusForMediaType:".as_ptr());
        let msg: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const ());
        Ok(av_authorization_status(msg(cls, sel, media_type)))
    }
}

fn text_insertion_authorization_passive() -> Authorization {
    // SAFETY: Both `AXIsProcessTrusted` and `CGPreflightPostEventAccess` are
    // passive, argument-free queries that never prompt the user.
    let trusted = unsafe { AXIsProcessTrusted() && CGPreflightPostEventAccess() };
    if trusted {
        Authorization::Granted
    } else {
        Authorization::Denied
    }
}

fn request_microphone_access() -> Result<(), Unavailable> {
    let _pool = AutoreleasePool::push();
    // SAFETY: Invokes `requestAccessForMediaType:completionHandler:` with an
    // immutable static global Objective-C block (`NOOP_PERMISSION_BLOCK`) that
    // remains valid for the entire process lifetime.
    unsafe {
        let cls = objc_getClass(c"AVCaptureDevice".as_ptr());
        if cls.is_null() {
            return Err(Unavailable::Unsupported);
        }
        let media_type = if !AVMediaTypeAudio.is_null() {
            AVMediaTypeAudio
        } else {
            ns_string_from_cstr(c"soun").ok_or(Unavailable::TemporarilyUnavailable)?
        };
        let sel = sel_registerName(c"requestAccessForMediaType:completionHandler:".as_ptr());
        let msg: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const NoopBoolBlock) =
            std::mem::transmute(objc_msgSend as *const ());
        msg(cls, sel, media_type, ptr::addr_of!(NOOP_PERMISSION_BLOCK));
        Ok(())
    }
}

fn request_accessibility_access() -> Result<(), Unavailable> {
    let _pool = AutoreleasePool::push();
    // SAFETY: Constructs an autoreleased `NSDictionary` (`@{kAXTrustedCheckOptionPrompt: @YES}`)
    // toll-free bridged to `CFDictionaryRef` and passes it synchronously to
    // `AXIsProcessTrustedWithOptions`.
    unsafe {
        if kAXTrustedCheckOptionPrompt.is_null() {
            return Err(Unavailable::Unsupported);
        }
        let num_cls = objc_getClass(c"NSNumber".as_ptr());
        let dict_cls = objc_getClass(c"NSDictionary".as_ptr());
        if num_cls.is_null() || dict_cls.is_null() {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        let sel_bool = sel_registerName(c"numberWithBool:".as_ptr());
        let sel_dict = sel_registerName(c"dictionaryWithObject:forKey:".as_ptr());
        let msg_bool: unsafe extern "C" fn(*mut c_void, *mut c_void, u8) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let msg_dict: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut c_void,
        ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());

        let yes = msg_bool(num_cls, sel_bool, 1);
        let opts = msg_dict(dict_cls, sel_dict, yes, kAXTrustedCheckOptionPrompt);
        if opts.is_null() {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        let _ = AXIsProcessTrustedWithOptions(opts);
        Ok(())
    }
}

pub(crate) fn permission_settings_url(permission: Permission) -> &'static CStr {
    match permission {
        Permission::Microphone => MIC_SETTINGS_URL,
        Permission::TextInsertion => ACCESSIBILITY_SETTINGS_URL,
    }
}

fn workspace_available() -> bool {
    let _pool = AutoreleasePool::push();
    // SAFETY: Passive singleton query on `NSWorkspace`.
    unsafe {
        let cls = objc_getClass(c"NSWorkspace".as_ptr());
        if cls.is_null() {
            return false;
        }
        let sel = sel_registerName(c"sharedWorkspace".as_ptr());
        let msg: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        !msg(cls, sel).is_null()
    }
}

fn sm_app_service_available() -> bool {
    // SAFETY: Passive Objective-C runtime class lookup; never prompts or mutates.
    unsafe { !objc_getClass(c"SMAppService".as_ptr()).is_null() }
}

/// Maps `SMAppServiceStatus` values to whether login registration is active.
pub const fn launch_at_login_enabled(status: isize) -> bool {
    matches!(status, 1 | 2)
}

/// Passively read `SMAppService.mainAppService.status` (macOS 13+).
fn launch_at_login_status() -> Result<isize, Unavailable> {
    let _pool = AutoreleasePool::push();
    // SAFETY: `mainAppService` and `status` are passive AppKit/ServiceManagement
    // selectors invoked with exact C ABI signatures. No error pointer is used.
    unsafe {
        let cls = objc_getClass(c"SMAppService".as_ptr());
        if cls.is_null() {
            return Err(Unavailable::Unsupported);
        }
        let sel_main = sel_registerName(c"mainAppService".as_ptr());
        let msg_main: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let service = msg_main(cls, sel_main);
        if service.is_null() {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        let sel_status = sel_registerName(c"status".as_ptr());
        let msg_status: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const ());
        Ok(msg_status(service, sel_status))
    }
}

/// Carbon virtual key code and modifier mask for a global macOS shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutBinding {
    pub key_code: u32,
    pub modifiers: u32,
}

fn shortcut_index(action: Shortcut) -> usize {
    match action {
        Shortcut::HoldToTalk => 0,
        Shortcut::ToggleRecording => 1,
        Shortcut::Cancel => 2,
        Shortcut::Replay => 3,
    }
}

fn shortcut_mask(action: Shortcut) -> u8 {
    1u8 << shortcut_index(action)
}

fn shortcut_id(action: Shortcut) -> u32 {
    match action {
        Shortcut::HoldToTalk => 19,
        Shortcut::ToggleRecording => 13,
        Shortcut::Cancel => 3,
        Shortcut::Replay => 4,
    }
}

/// Owned Carbon global hot-key registration that unregisters on drop.
pub struct MacOsShortcutRegistration {
    action: Shortcut,
    hot_key_ref: *mut c_void,
    active_mask: Arc<AtomicU8>,
}

impl MacOsShortcutRegistration {
    /// Returns the [`Shortcut`] action owned by this registration.
    pub const fn action(&self) -> Shortcut {
        self.action
    }
}

impl Drop for MacOsShortcutRegistration {
    fn drop(&mut self) {
        if !self.hot_key_ref.is_null() {
            // SAFETY: `self.hot_key_ref` was returned by `RegisterEventHotKey`
            // and is unregistered exactly once on drop.
            unsafe {
                let _ = UnregisterEventHotKey(self.hot_key_ref);
            }
            self.hot_key_ref = ptr::null_mut();
        }
        self.active_mask
            .fetch_and(!shortcut_mask(self.action), Ordering::AcqRel);
    }
}

/// Native macOS implementation of [`voxa_platform::Platform`].
pub struct MacOsPlatform {
    clipboard: MacOsClipboard,
    shortcut_bindings: [Option<ShortcutBinding>; 4],
    active_shortcuts: Arc<AtomicU8>,
}

impl Default for MacOsPlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl MacOsPlatform {
    /// Creates a new macOS platform adapter backed by live OS services.
    pub fn new() -> Self {
        Self {
            clipboard: MacOsClipboard::new(),
            shortcut_bindings: [None; 4],
            active_shortcuts: Arc::new(AtomicU8::new(0)),
        }
    }

    /// Creates a platform adapter with an isolated `NSPasteboard` for testing.
    #[cfg(test)]
    pub(crate) fn new_isolated() -> Option<Self> {
        Some(Self {
            clipboard: MacOsClipboard::new_isolated()?,
            shortcut_bindings: [None; 4],
            active_shortcuts: Arc::new(AtomicU8::new(0)),
        })
    }

    /// Returns [`Desktop::MacOS`].
    pub const fn desktop(&self) -> Desktop {
        Desktop::MacOS
    }

    /// Configures the Carbon key code and modifier mask for one [`Shortcut`].
    pub fn set_shortcut_binding(&mut self, action: Shortcut, binding: Option<ShortcutBinding>) {
        self.shortcut_bindings[shortcut_index(action)] = binding;
    }
}

impl Permissions for MacOsPlatform {
    fn authorization(&self, permission: Permission) -> Result<Authorization, Unavailable> {
        match permission {
            Permission::Microphone => microphone_authorization_passive(),
            Permission::TextInsertion => Ok(text_insertion_authorization_passive()),
        }
    }

    fn request_permission(&mut self, permission: Permission) -> Result<(), Unavailable> {
        match permission {
            Permission::Microphone => request_microphone_access(),
            Permission::TextInsertion => request_accessibility_access(),
        }
    }
}

impl Shortcuts for MacOsPlatform {
    type Registration = MacOsShortcutRegistration;

    fn register(&mut self, action: Shortcut) -> Result<Self::Registration, Unavailable> {
        let binding = self.shortcut_bindings[shortcut_index(action)]
            .ok_or(Unavailable::TemporarilyUnavailable)?;
        let mask = shortcut_mask(action);
        let prev = self.active_shortcuts.fetch_or(mask, Ordering::AcqRel);
        if prev & mask != 0 {
            return Err(Unavailable::ShortcutInUse);
        }

        // SAFETY: `GetApplicationEventTarget` returns the process's Carbon
        // application event target. `RegisterEventHotKey` writes an owned
        // `EventHotKeyRef` into `hot_key_ref` on status 0 (`noErr`).
        let (status, hot_key_ref) = unsafe {
            let target = GetApplicationEventTarget();
            if target.is_null() {
                self.active_shortcuts.fetch_and(!mask, Ordering::AcqRel);
                return Err(Unavailable::TemporarilyUnavailable);
            }
            let mut ref_out: *mut c_void = ptr::null_mut();
            let id = EventHotKeyId {
                signature: VOXA_HOTKEY_SIGNATURE,
                id: shortcut_id(action),
            };
            let status = RegisterEventHotKey(
                binding.key_code,
                binding.modifiers,
                id,
                target,
                0,
                &mut ref_out,
            );
            (status, ref_out)
        };

        if status != 0 || hot_key_ref.is_null() {
            self.active_shortcuts.fetch_and(!mask, Ordering::AcqRel);
            if status == EVENT_HOTKEY_EXISTS_ERR {
                return Err(Unavailable::ShortcutInUse);
            }
            return Err(Unavailable::TemporarilyUnavailable);
        }

        Ok(MacOsShortcutRegistration {
            action,
            hot_key_ref,
            active_mask: Arc::clone(&self.active_shortcuts),
        })
    }
}

impl Clipboard for MacOsPlatform {
    type Lease = MacOsClipboardLease;

    fn copy(&mut self, text: &str) -> Result<(), Unavailable> {
        self.clipboard.copy(text)
    }

    fn stage_local(&mut self, text: &str) -> Result<Self::Lease, Unavailable> {
        self.clipboard.stage_local(text)
    }

    fn is_current(&mut self, lease: &Self::Lease) -> Result<bool, Unavailable> {
        self.clipboard.is_current(lease)
    }

    fn restore_if_current(&mut self, lease: Self::Lease) -> Result<Restoration, Unavailable> {
        self.clipboard.restore_if_current(lease)
    }
}

impl SystemIntegration for MacOsPlatform {
    fn open_permission_settings(&mut self, permission: Permission) -> Result<(), Unavailable> {
        let _pool = AutoreleasePool::push();
        let url_cstr = permission_settings_url(permission);
        let ns_str = ns_string_from_cstr(url_cstr).ok_or(Unavailable::TemporarilyUnavailable)?;
        // SAFETY: Standard Foundation/AppKit calls (`NSURL URLWithString:` and
        // `NSWorkspace.sharedWorkspace openURL:`) inside an active pool.
        unsafe {
            let url_cls = objc_getClass(c"NSURL".as_ptr());
            let ws_cls = objc_getClass(c"NSWorkspace".as_ptr());
            if url_cls.is_null() || ws_cls.is_null() {
                return Err(Unavailable::Unsupported);
            }
            let sel_url = sel_registerName(c"URLWithString:".as_ptr());
            let sel_shared = sel_registerName(c"sharedWorkspace".as_ptr());
            let sel_open = sel_registerName(c"openURL:".as_ptr());

            let msg_url: unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                *mut c_void,
            ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
            let msg_shared: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let msg_open: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> u8 =
                std::mem::transmute(objc_msgSend as *const ());

            let url = msg_url(url_cls, sel_url, ns_str);
            let workspace = msg_shared(ws_cls, sel_shared);
            if url.is_null() || workspace.is_null() {
                return Err(Unavailable::TemporarilyUnavailable);
            }
            if msg_open(workspace, sel_open, url) != 0 {
                Ok(())
            } else {
                Err(Unavailable::TemporarilyUnavailable)
            }
        }
    }

    fn launch_at_login(&self) -> Result<bool, Unavailable> {
        launch_at_login_status().map(launch_at_login_enabled)
    }

    fn set_launch_at_login(&mut self, enabled: bool) -> Result<(), Unavailable> {
        // Idempotent: avoid ServiceManagement errors when already in the requested state.
        if let Ok(current) = self.launch_at_login()
            && current == enabled
        {
            return Ok(());
        }
        let _pool = AutoreleasePool::push();
        // SAFETY: Dynamically resolves `SMAppService` (macOS 13+) and invokes
        // `registerAndReturnError:` or `unregisterAndReturnError:` with a valid
        // out-pointer for `NSError*`.
        unsafe {
            let cls = objc_getClass(c"SMAppService".as_ptr());
            if cls.is_null() {
                return Err(Unavailable::Unsupported);
            }
            let sel_main = sel_registerName(c"mainAppService".as_ptr());
            let msg_main: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
                std::mem::transmute(objc_msgSend as *const ());
            let service = msg_main(cls, sel_main);
            if service.is_null() {
                return Err(Unavailable::TemporarilyUnavailable);
            }
            let sel_action = if enabled {
                sel_registerName(c"registerAndReturnError:".as_ptr())
            } else {
                sel_registerName(c"unregisterAndReturnError:".as_ptr())
            };
            let msg_action: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> u8 =
                std::mem::transmute(objc_msgSend as *const ());
            let mut err: *mut c_void = ptr::null_mut();
            if msg_action(service, sel_action, &mut err) != 0 {
                Ok(())
            } else {
                Err(Unavailable::TemporarilyUnavailable)
            }
        }
    }
}

impl Platform for MacOsPlatform {
    fn probe(&self, capability: Capability) -> Result<(), Unavailable> {
        match capability {
            Capability::Microphone => match self.authorization(Permission::Microphone)? {
                Authorization::Granted => Ok(()),
                Authorization::NotDetermined
                | Authorization::Denied
                | Authorization::Restricted => {
                    Err(Unavailable::PermissionRequired(Permission::Microphone))
                }
            },
            Capability::TextInsertion => match self.authorization(Permission::TextInsertion)? {
                Authorization::Granted => Ok(()),
                Authorization::NotDetermined
                | Authorization::Denied
                | Authorization::Restricted => {
                    Err(Unavailable::PermissionRequired(Permission::TextInsertion))
                }
            },
            Capability::GlobalShortcuts => {
                // SAFETY: Passive Carbon accessor; never registers a shortcut.
                if unsafe { !GetApplicationEventTarget().is_null() } {
                    Ok(())
                } else {
                    Err(Unavailable::TemporarilyUnavailable)
                }
            }
            Capability::ExplicitCopy | Capability::LocalClipboardLease => {
                if general_pasteboard_available() {
                    Ok(())
                } else {
                    Err(Unavailable::TemporarilyUnavailable)
                }
            }
            Capability::PermissionSettings => {
                if workspace_available() {
                    Ok(())
                } else {
                    Err(Unavailable::TemporarilyUnavailable)
                }
            }
            Capability::SystemTray => {
                if status_bar_available() {
                    Ok(())
                } else {
                    Err(Unavailable::Unsupported)
                }
            }
            Capability::LaunchAtLogin => {
                if sm_app_service_available() {
                    Ok(())
                } else {
                    Err(Unavailable::Unsupported)
                }
            }
            Capability::PlaybackVolume => probe_volume_capability(),
            Capability::MediaPause => {
                // SAFETY: Passive Objective-C class check; never launches players.
                if unsafe { !objc_getClass(c"NSRunningApplication".as_ptr()).is_null() } {
                    Ok(())
                } else {
                    Err(Unavailable::Unsupported)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voxa_platform::permissions::PermissionManager;

    #[test]
    fn passive_probes_cover_all_capabilities_without_prompting() {
        let platform = MacOsPlatform::new();
        assert_eq!(platform.desktop(), Desktop::MacOS);

        // Permission-backed probes must match passive `authorization()` results.
        let mic_auth = platform.authorization(Permission::Microphone).unwrap();
        assert_eq!(
            platform.probe(Capability::Microphone).is_ok(),
            mic_auth == Authorization::Granted
        );

        let ax_auth = platform.authorization(Permission::TextInsertion).unwrap();
        assert_eq!(
            platform.probe(Capability::TextInsertion).is_ok(),
            ax_auth == Authorization::Granted
        );

        // Always-supported passive desktop capabilities on macOS.
        assert_eq!(platform.probe(Capability::GlobalShortcuts), Ok(()));
        assert_eq!(platform.probe(Capability::SystemTray), Ok(()));
        assert_eq!(platform.probe(Capability::PermissionSettings), Ok(()));
        assert_eq!(platform.probe(Capability::MediaPause), Ok(()));

        // Pasteboard probes succeed in a desktop session and fail closed with
        // `TemporarilyUnavailable` in headless/sandboxed environments without
        // `pboard`.
        let explicit_copy = platform.probe(Capability::ExplicitCopy);
        let local_lease = platform.probe(Capability::LocalClipboardLease);
        assert!(matches!(
            explicit_copy,
            Ok(()) | Err(Unavailable::TemporarilyUnavailable)
        ));
        assert_eq!(explicit_copy, local_lease);

        // Hardware/OS-version-dependent capabilities must return a valid result
        // without panicking or prompting.
        let _ = platform.probe(Capability::LaunchAtLogin);
        let _ = platform.probe(Capability::PlaybackVolume);
    }

    #[test]
    fn sm_app_service_status_mapping_matches_login_availability() {
        assert!(!launch_at_login_enabled(0)); // NotRegistered
        assert!(launch_at_login_enabled(1)); // Enabled
        assert!(launch_at_login_enabled(2)); // RequiresApproval
        assert!(!launch_at_login_enabled(3)); // NotFound
        assert!(!launch_at_login_enabled(99));
    }

    #[test]
    fn permission_manager_integrates_passively_with_macos_platform() {
        let platform = MacOsPlatform::new();
        let mut manager = PermissionManager::new(platform.desktop());
        let mic_report = manager.check(&platform, Permission::Microphone);
        let ax_report = manager.check(&platform, Permission::TextInsertion);
        assert_eq!(mic_report.permission, Permission::Microphone);
        assert_eq!(ax_report.permission, Permission::TextInsertion);
    }

    #[test]
    fn av_authorization_status_maps_all_variants() {
        assert_eq!(av_authorization_status(0), Authorization::NotDetermined);
        assert_eq!(av_authorization_status(1), Authorization::Restricted);
        assert_eq!(av_authorization_status(2), Authorization::Denied);
        assert_eq!(av_authorization_status(3), Authorization::Granted);
        assert_eq!(av_authorization_status(99), Authorization::Denied);
    }

    #[test]
    fn permission_settings_urls_target_expected_privacy_panes() {
        assert_eq!(
            permission_settings_url(Permission::Microphone),
            MIC_SETTINGS_URL
        );
        assert_eq!(
            permission_settings_url(Permission::TextInsertion),
            ACCESSIBILITY_SETTINGS_URL
        );
    }

    #[test]
    fn shortcut_registration_rejects_unconfigured_and_tracks_active_slot() {
        let mut platform = MacOsPlatform::new();
        assert!(matches!(
            platform.register(Shortcut::ToggleRecording),
            Err(Unavailable::TemporarilyUnavailable)
        ));

        // Use an obscure F19 + Cmd+Option+Control+Shift chord so it cannot
        // conflict with system shortcuts during tests, and drop immediately.
        const K_VK_F19: u32 = 0x50;
        const ALL_CARBON_MODS: u32 = 0x0100 | 0x0200 | 0x0800 | 0x1000;
        platform.set_shortcut_binding(
            Shortcut::ToggleRecording,
            Some(ShortcutBinding {
                key_code: K_VK_F19,
                modifiers: ALL_CARBON_MODS,
            }),
        );

        let reg = platform.register(Shortcut::ToggleRecording).unwrap();
        assert_eq!(reg.action(), Shortcut::ToggleRecording);
        assert!(matches!(
            platform.register(Shortcut::ToggleRecording),
            Err(Unavailable::ShortcutInUse)
        ));
        drop(reg);

        // Re-registering after drop succeeds cleanly.
        let reg2 = platform.register(Shortcut::ToggleRecording).unwrap();
        drop(reg2);
    }

    #[test]
    fn platform_clipboard_delegates_to_isolated_pasteboard() {
        let mut platform = MacOsPlatform::new_isolated().unwrap();
        platform.copy("hello").unwrap();
        let lease = platform.stage_local("staged").unwrap();
        assert_eq!(platform.is_current(&lease), Ok(true));
        assert_eq!(
            platform.restore_if_current(lease),
            Ok(Restoration::Restored)
        );
    }
}
