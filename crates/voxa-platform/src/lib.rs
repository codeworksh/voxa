//! Portable contracts implemented by desktop adapters on their owning thread.
//! Probes must use the current desktop session and device state without
//! prompting or changing settings. Recheck on use, as access can be revoked.
//! Capability checks never authorize delivery to a particular destination.

#![forbid(unsafe_code)]

pub mod insertion;
pub mod instance;
pub mod media;
pub mod permissions;
pub mod playback;
pub mod registration;
pub mod shortcuts;
pub mod tray;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Microphone,
    TextInsertion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authorization {
    NotDetermined,
    Granted,
    Denied,
    Restricted,
}

/// Omit native error strings, device names and clipboard contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    Unsupported,
    PermissionRequired(Permission),
    TemporarilyUnavailable,
    ShortcutInUse,
}

pub trait Permissions {
    /// A passive query. Return Unsupported if the desktop lacks this capability.
    fn authorization(&self, permission: Permission) -> Result<Authorization, Unavailable>;
    /// Begin a user-initiated request without waiting for a prompt. Query
    /// authorization again after returning from the OS permission flow.
    fn request_permission(&mut self, permission: Permission) -> Result<(), Unavailable>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Shortcut {
    HoldToTalk,
    ToggleRecording,
    Cancel,
    Replay,
}

pub trait Shortcuts {
    /// Owns the native registration and unregisters it on drop.
    type Registration;
    /// Register the configured binding for this action. Deliver key edges
    /// through the adapter's event sink, outside the registration call.
    fn register(&mut self, action: Shortcut) -> Result<Self::Registration, Unavailable>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restoration {
    Restored,
    PreservedNewerCopy,
}

pub trait Clipboard {
    /// Private adapter state holding the prior contents and change identity.
    /// Never log it. On teardown, perform the same conditional restoration.
    type Lease;

    /// Explicit user copy. Never call as an automatic fallback.
    fn copy(&mut self, text: &str) -> Result<(), Unavailable>;
    /// Stage temporary local-only text without sending a paste. Fail closed
    /// if the adapter cannot preserve the old contents or track ownership.
    /// Reject overlapping leases with TemporarilyUnavailable so that a
    /// temporary dictation never becomes the next lease's saved clipboard.
    fn stage_local(&mut self, text: &str) -> Result<Self::Lease, Unavailable>;
    /// Compare native ownership or change identity, never clipboard contents.
    /// An unreadable generation cannot authorize a paste.
    fn is_current(&mut self, lease: &Self::Lease) -> Result<bool, Unavailable>;
    /// Restore locally only while this lease still owns the clipboard.
    fn restore_if_current(&mut self, lease: Self::Lease) -> Result<Restoration, Unavailable>;
}

pub trait SystemIntegration {
    fn open_permission_settings(&mut self, permission: Permission) -> Result<(), Unavailable>;
    fn set_launch_at_login(&mut self, enabled: bool) -> Result<(), Unavailable>;
    /// Passive query for the current login registration state.
    fn launch_at_login(&self) -> Result<bool, Unavailable> {
        Err(Unavailable::Unsupported)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    Microphone,
    TextInsertion,
    GlobalShortcuts,
    ExplicitCopy,
    LocalClipboardLease,
    PermissionSettings,
    SystemTray,
    LaunchAtLogin,
    PlaybackVolume,
    MediaPause,
}

/// Actions for the UI to offer. A fallback never performs an action on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    ReviewPermission(Permission),
    SelectAnotherShortcut,
    UseAppControls,
    ImportAudioFile,
    SelectTextManually,
    OpenSystemSettingsManually,
    OpenFromDock,
    LaunchManually,
    AdjustPlaybackManually,
    PauseMediaManually,
    Retry,
}

impl Capability {
    pub fn fallback(self, reason: Unavailable) -> Fallback {
        match reason {
            Unavailable::PermissionRequired(permission) => Fallback::ReviewPermission(permission),
            Unavailable::ShortcutInUse => Fallback::SelectAnotherShortcut,
            Unavailable::TemporarilyUnavailable => Fallback::Retry,
            Unavailable::Unsupported => match self {
                Self::GlobalShortcuts => Fallback::UseAppControls,
                Self::Microphone => Fallback::ImportAudioFile,
                Self::TextInsertion | Self::ExplicitCopy | Self::LocalClipboardLease => {
                    Fallback::SelectTextManually
                }
                Self::PermissionSettings => Fallback::OpenSystemSettingsManually,
                Self::SystemTray => Fallback::OpenFromDock,
                Self::LaunchAtLogin => Fallback::LaunchManually,
                Self::PlaybackVolume => Fallback::AdjustPlaybackManually,
                Self::MediaPause => Fallback::PauseMediaManually,
            },
        }
    }
}

pub trait Platform: Permissions + Shortcuts + Clipboard + SystemIntegration {
    /// Probe at runtime, including permission, compositor and device limitations.
    /// Explicit copy support alone cannot guarantee safe temporary staging.
    fn probe(&self, capability: Capability) -> Result<(), Unavailable>;
}

pub mod paths;
