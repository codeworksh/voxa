use voxa_platform::*;

#[derive(Default)]
struct Mock {
    authorized: bool,
    prompts: usize,
    local_only: bool,
    leased: bool,
    clipboard: String,
    generation: u64,
}

impl Platform for Mock {
    fn probe(&self, capability: Capability) -> Result<(), Unavailable> {
        match capability {
            Capability::GlobalShortcuts
            | Capability::LaunchAtLogin
            | Capability::SystemTray
            | Capability::PermissionSettings => Err(Unavailable::Unsupported),
            Capability::LocalClipboardLease if !self.local_only => Err(Unavailable::Unsupported),
            Capability::Microphone if !self.authorized => {
                Err(Unavailable::PermissionRequired(Permission::Microphone))
            }
            Capability::TextInsertion => Err(Unavailable::Unsupported),
            _ => Ok(()),
        }
    }
}

impl Permissions for Mock {
    fn authorization(&self, permission: Permission) -> Result<Authorization, Unavailable> {
        match permission {
            Permission::TextInsertion => Err(Unavailable::Unsupported),
            Permission::Microphone if self.authorized => Ok(Authorization::Granted),
            Permission::Microphone => Ok(Authorization::Denied),
        }
    }

    fn request_permission(&mut self, permission: Permission) -> Result<(), Unavailable> {
        self.authorization(permission)?;
        self.prompts += 1;
        Ok(())
    }
}

impl Shortcuts for Mock {
    type Registration = ();
    fn register(&mut self, _: Shortcut) -> Result<Self::Registration, Unavailable> {
        self.probe(Capability::GlobalShortcuts)
    }
}

impl SystemIntegration for Mock {
    fn open_permission_settings(&mut self, _: Permission) -> Result<(), Unavailable> {
        self.probe(Capability::PermissionSettings)
    }
    fn set_launch_at_login(&mut self, _: bool) -> Result<(), Unavailable> {
        self.probe(Capability::LaunchAtLogin)
    }
}

struct Lease {
    generation: u64,
    previous: String,
}

impl Clipboard for Mock {
    type Lease = Lease;
    fn copy(&mut self, text: &str) -> Result<(), Unavailable> {
        self.clipboard = text.to_owned();
        self.generation += 1;
        Ok(())
    }

    fn stage_local(&mut self, text: &str) -> Result<Lease, Unavailable> {
        self.probe(Capability::LocalClipboardLease)?;
        if self.leased {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        self.leased = true;
        let previous = std::mem::replace(&mut self.clipboard, text.to_owned());
        self.generation += 1;
        Ok(Lease {
            generation: self.generation,
            previous,
        })
    }

    fn is_current(&mut self, lease: &Lease) -> Result<bool, Unavailable> {
        Ok(self.leased && self.generation == lease.generation)
    }

    fn restore_if_current(&mut self, lease: Lease) -> Result<Restoration, Unavailable> {
        self.leased = false;
        if self.generation != lease.generation {
            return Ok(Restoration::PreservedNewerCopy);
        }
        self.clipboard = lease.previous;
        self.generation += 1;
        Ok(Restoration::Restored)
    }
}

#[test]
fn runtime_probes_track_revocation_without_prompting() {
    let mut platform = Mock::default();
    let mic = Capability::Microphone;
    platform.authorized = true;
    assert_eq!(platform.probe(mic), Ok(()));
    platform.authorized = false;
    assert_eq!(
        mic.fallback(platform.probe(mic).unwrap_err()),
        Fallback::ReviewPermission(Permission::Microphone)
    );
    assert_eq!(platform.prompts, 0);
}

#[test]
fn unavailable_services_offer_manual_actions_without_side_effects() {
    let mut platform = Mock::default();
    for (capability, action) in [
        (Capability::GlobalShortcuts, Fallback::UseAppControls),
        (Capability::TextInsertion, Fallback::SelectTextManually),
        (Capability::LaunchAtLogin, Fallback::LaunchManually),
        (Capability::SystemTray, Fallback::OpenFromDock),
        (
            Capability::PermissionSettings,
            Fallback::OpenSystemSettingsManually,
        ),
    ] {
        assert_eq!(
            capability.fallback(platform.probe(capability).unwrap_err()),
            action
        );
    }
    assert_eq!(
        platform.register(Shortcut::HoldToTalk),
        Err(Unavailable::Unsupported)
    );
    assert_eq!(
        platform.set_launch_at_login(true),
        Err(Unavailable::Unsupported)
    );
    assert_eq!(platform.probe(Capability::ExplicitCopy), Ok(()));
    assert!(matches!(
        platform.stage_local("synthetic"),
        Err(Unavailable::Unsupported)
    ));
    assert_eq!(platform.generation, 0);
    assert_eq!(platform.prompts, 0);
}

#[test]
fn newer_copy_wins_even_when_text_is_identical() {
    let mut platform = Mock {
        local_only: true,
        ..Mock::default()
    };
    platform.copy("original").unwrap();
    let lease = platform.stage_local("synthetic").unwrap();
    assert_eq!(
        platform.restore_if_current(lease),
        Ok(Restoration::Restored)
    );
    assert!(platform.clipboard == "original");
    let lease = platform.stage_local("synthetic").unwrap();
    platform.copy("synthetic").unwrap();
    assert_eq!(
        platform.restore_if_current(lease),
        Ok(Restoration::PreservedNewerCopy)
    );
    assert!(platform.clipboard == "synthetic");
}

#[test]
fn overlapping_staging_cannot_save_temporary_text_as_the_original() {
    let mut platform = Mock {
        local_only: true,
        ..Mock::default()
    };
    platform.copy("original").unwrap();
    let first = platform.stage_local("first").unwrap();
    assert!(matches!(
        platform.stage_local("second"),
        Err(Unavailable::TemporarilyUnavailable)
    ));
    assert!(platform.clipboard == "first");
    assert_eq!(
        platform.restore_if_current(first),
        Ok(Restoration::Restored)
    );
    assert!(platform.clipboard == "original");
}
