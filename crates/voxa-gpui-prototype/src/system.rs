//! Native macOS platform wiring for the GPUI host: capability probing, the
//! menu-bar tray restoration surface and the Dock fallback when no tray
//! exists.
//!
//! All native calls run on the main thread. No paths, menu contents or raw OS
//! error strings enter diagnostics.

use std::sync::Mutex;
use voxa_platform::{
    Capability, Fallback, Platform, Unavailable,
    tray::{TrayAction, TrayController},
};
use voxa_platform_macos::{MacOsPlatform, MacOsTray};

use crate::{
    preferences::{CapabilityAvailability, GeneralCapabilities},
    startup::{TrayInstallOutcome, install_tray},
};

/// Translate a platform probe result into a settings-view capability status.
pub fn capability_availability(
    probe: Result<(), Unavailable>,
    unsupported_reason: &'static str,
    fallback: Fallback,
) -> CapabilityAvailability {
    let fallback = fallback_copy(fallback);
    match probe {
        Ok(()) => CapabilityAvailability::Available,
        Err(Unavailable::Unsupported) => CapabilityAvailability::Unsupported {
            reason: unsupported_reason,
            fallback,
        },
        Err(_) => CapabilityAvailability::Unavailable {
            reason: unsupported_reason,
            fallback,
        },
    }
}

const fn fallback_copy(fallback: Fallback) -> &'static str {
    match fallback {
        Fallback::LaunchManually => {
            "Start Voxa manually or configure Login Items in System Settings."
        }
        Fallback::OpenFromDock => "Open Voxa from the Dock or application menu.",
        Fallback::OpenSystemSettingsManually => "Open System Settings manually.",
        Fallback::AdjustPlaybackManually => "Adjust output volume manually.",
        Fallback::PauseMediaManually => "Pause playback manually before recording.",
        Fallback::SelectTextManually => "Copy-only fallback remains available.",
        Fallback::ReviewPermission(_) => "Review the permission in System Settings.",
        Fallback::SelectAnotherShortcut => "Choose another shortcut.",
        Fallback::UseAppControls => "Use the window controls instead.",
        Fallback::ImportAudioFile => "Import an audio file instead.",
        Fallback::Retry => "Try again.",
    }
}

/// Passive capability snapshot for General Preferences on the macOS host.
pub fn probe_general_capabilities(platform: &MacOsPlatform) -> GeneralCapabilities {
    let launch_probe = platform.probe(Capability::LaunchAtLogin);
    let launch_at_login = capability_availability(
        launch_probe,
        "Launch at login is unavailable on this Mac.",
        Capability::LaunchAtLogin.fallback(launch_probe.err().unwrap_or(Unavailable::Unsupported)),
    );
    let media_probe = platform.probe(Capability::MediaPause);
    let media_pause = capability_availability(
        media_probe,
        "Media pause is not connected in the GPUI prototype.",
        Capability::MediaPause.fallback(media_probe.err().unwrap_or(Unavailable::Unsupported)),
    );
    let volume_probe = platform.probe(Capability::PlaybackVolume);
    let playback_volume = capability_availability(
        volume_probe,
        "Playback ducking is not connected in the GPUI prototype.",
        Capability::PlaybackVolume.fallback(volume_probe.err().unwrap_or(Unavailable::Unsupported)),
    );
    GeneralCapabilities {
        launch_at_login,
        media_pause,
        playback_volume,
        automatic_paste: CapabilityAvailability::Unavailable {
            reason: "Automatic paste requires Accessibility permission in the desktop adapter.",
            fallback: "Copy-only fallback remains available.",
        },
    }
}

/// Owns the installed menu-bar tray for the host process. Dropping it removes
/// the status item and invalidates any pending menu callback.
pub struct SystemTrayHost {
    controller: Mutex<TrayController<MacOsTray>>,
}

impl SystemTrayHost {
    /// Install the menu-bar tray. When unsupported, return `None`; the host
    /// keeps the dashboard reachable from the Dock instead of hiding with no
    /// way back.
    pub fn install(
        action_sink: std::sync::Arc<dyn Fn(TrayAction) + Send + Sync + 'static>,
    ) -> Option<Self> {
        let mut controller = TrayController::new(MacOsTray::new());
        let outcome = install_tray(&mut controller, Box::new(move |action| action_sink(action)));
        match outcome {
            TrayInstallOutcome::Installed => Some(Self {
                controller: Mutex::new(controller),
            }),
            TrayInstallOutcome::Fallback(_) => None,
        }
    }

    pub fn uninstall(&self) {
        if let Ok(mut controller) = self.controller.lock() {
            controller.uninstall();
        }
    }
}

impl Drop for SystemTrayHost {
    fn drop(&mut self) {
        self.uninstall();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_mapping_turns_unsupported_and_unavailable_into_explanations() {
        let available = capability_availability(
            Ok(()),
            "Launch at login is unavailable.",
            Fallback::LaunchManually,
        );
        assert!(available.is_available());

        let unsupported = capability_availability(
            Err(Unavailable::Unsupported),
            "Launch at login is unavailable on this Mac.",
            Fallback::LaunchManually,
        );
        assert!(!unsupported.is_available());
        let text = unsupported.explanation().unwrap();
        assert!(text.contains("unavailable"));
        assert!(text.contains("Start Voxa manually"));

        let temporary = capability_availability(
            Err(Unavailable::TemporarilyUnavailable),
            "Launch at login is unavailable on this Mac.",
            Fallback::LaunchManually,
        );
        assert!(matches!(
            temporary,
            CapabilityAvailability::Unavailable { .. }
        ));
    }

    #[test]
    fn probe_general_capabilities_uses_launch_at_login_support() {
        let platform = MacOsPlatform::new();
        let capabilities = probe_general_capabilities(&platform);
        assert!(capabilities.launch_at_login.is_available());
        assert_eq!(
            platform.probe(Capability::SystemTray),
            Ok(()),
            "macOS status bar should be reported available"
        );
    }

    #[test]
    fn tray_install_off_main_thread_fails_closed_with_dock_fallback() {
        let off_main = std::thread::spawn(|| SystemTrayHost::install(std::sync::Arc::new(|_| {})))
            .join()
            .unwrap();
        assert!(off_main.is_none());
        assert_eq!(
            Capability::SystemTray.fallback(Unavailable::TemporarilyUnavailable),
            Fallback::Retry
        );
        assert_eq!(
            Capability::SystemTray.fallback(Unavailable::Unsupported),
            Fallback::OpenFromDock
        );
    }
}
