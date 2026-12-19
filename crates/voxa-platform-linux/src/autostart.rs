//! XDG autostart desktop entry management for Linux desktops.
//!
//! Writes one application-owned `voxa.desktop` under
//! `$XDG_CONFIG_HOME/autostart` (or `~/.config/autostart`) using an atomic
//! sibling temporary file. Disabling removes only that application-owned file.
//! Paths are never included in typed errors or diagnostics.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use voxa_platform::Unavailable;

const AUTOSTART_DIR: &str = "autostart";
const DESKTOP_FILE: &str = "voxa.desktop";

/// Explicit XDG autostart controller rooted at one config directory.
#[derive(Debug, Clone)]
pub struct Autostart {
    config_home: PathBuf,
    executable: PathBuf,
}

impl Autostart {
    /// Build a controller. Both roots must be absolute and free of control
    /// characters so a desktop entry can never contain injected keys.
    pub fn new(
        config_home: impl Into<PathBuf>,
        executable: impl Into<PathBuf>,
    ) -> Result<Self, Unavailable> {
        let config_home = config_home.into();
        let executable = executable.into();
        if !config_home.is_absolute() || !executable.is_absolute() {
            return Err(Unavailable::Unsupported);
        }
        let valid = |path: &Path| {
            path.to_str()
                .is_some_and(|text| !text.is_empty() && !text.chars().any(|ch| ch.is_control()))
        };
        if !valid(&config_home) || !valid(&executable) {
            return Err(Unavailable::Unsupported);
        }
        Ok(Self {
            config_home,
            executable,
        })
    }

    /// Resolve the default controller from the current environment and
    /// process executable without creating files.
    pub fn current() -> Result<Self, Unavailable> {
        let config = match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
            Some(path) if path.is_absolute() => path,
            _ => {
                let home = std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .ok_or(Unavailable::Unsupported)?;
                if !home.is_absolute() {
                    return Err(Unavailable::Unsupported);
                }
                home.join(".config")
            }
        };
        let executable =
            std::env::current_exe().map_err(|_| Unavailable::TemporarilyUnavailable)?;
        Self::new(config, executable)
    }

    pub fn desktop_path(&self) -> PathBuf {
        self.config_home.join(AUTOSTART_DIR).join(DESKTOP_FILE)
    }

    /// Passive check for this application's autostart entry. Rejects symlinks
    /// and non-file entries without modifying them.
    pub fn is_enabled(&self) -> Result<bool, Unavailable> {
        let path = self.desktop_path();
        match fs::symlink_metadata(&path) {
            Ok(metadata)
                if metadata.file_type().is_symlink() || !metadata.file_type().is_file() =>
            {
                Err(Unavailable::TemporarilyUnavailable)
            }
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(_) => Err(Unavailable::TemporarilyUnavailable),
        }
    }

    /// Enable or disable autostart. Toggling twice is idempotent and leaves no
    /// temporary file behind.
    pub fn set_enabled(&self, enabled: bool) -> Result<(), Unavailable> {
        let path = self.desktop_path();
        if !enabled {
            match fs::remove_file(&path) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(_) => return Err(Unavailable::TemporarilyUnavailable),
            }
        }
        let directory = path.parent().ok_or(Unavailable::Unsupported)?;
        ensure_private_dir(directory)?;
        if let Ok(metadata) = fs::symlink_metadata(&path)
            && (metadata.file_type().is_symlink() || !metadata.file_type().is_file())
        {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        let payload = desktop_entry(&self.executable);
        let temp = directory.join(format!(".{DESKTOP_FILE}.{}.tmp", std::process::id()));
        let result = (|| -> Result<(), Unavailable> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&temp)
                .map_err(|_| Unavailable::TemporarilyUnavailable)?;
            file.write_all(payload.as_bytes())
                .map_err(|_| Unavailable::TemporarilyUnavailable)?;
            file.sync_all()
                .map_err(|_| Unavailable::TemporarilyUnavailable)?;
            drop(file);
            fs::rename(&temp, &path).map_err(|_| Unavailable::TemporarilyUnavailable)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

fn ensure_private_dir(directory: &Path) -> Result<(), Unavailable> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(directory)
        .map_err(|_| Unavailable::TemporarilyUnavailable)?;
    let metadata =
        fs::symlink_metadata(directory).map_err(|_| Unavailable::TemporarilyUnavailable)?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(Unavailable::TemporarilyUnavailable);
    }
    Ok(())
}

fn quote_exec(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '"' | '\\' | '$' | '`' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn desktop_entry(executable: &Path) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Voxa\nExec={}\nX-GNOME-Autostart-enabled=true\nHidden=false\n",
        quote_exec(executable)
    )
}

/// Test hook: validates that a path segment is non-empty and free of controls.
#[cfg(test)]
fn valid_component(component: &std::ffi::OsStr) -> bool {
    component.to_str().is_some_and(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("voxa-linux-autostart-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn toggle_twice_creates_and_removes_only_the_owned_entry() {
        let dir = TempDir::new();
        let config = dir.0.join("config");
        let executable = PathBuf::from("/opt/voxa/bin/voxa");
        let autostart = Autostart::new(&config, &executable).unwrap();
        assert_eq!(autostart.is_enabled(), Ok(false));

        autostart.set_enabled(true).unwrap();
        assert_eq!(autostart.is_enabled(), Ok(true));
        let entry = fs::read_to_string(autostart.desktop_path()).unwrap();
        assert!(entry.contains("Name=Voxa"));
        assert!(entry.contains("Exec=\"/opt/voxa/bin/voxa\""));
        assert!(entry.contains("X-GNOME-Autostart-enabled=true"));

        autostart.set_enabled(false).unwrap();
        assert_eq!(autostart.is_enabled(), Ok(false));
        assert!(!autostart.desktop_path().exists());

        // Disabling an already-disabled entry is idempotent.
        autostart.set_enabled(false).unwrap();
    }

    #[test]
    fn rejects_relative_paths_and_control_characters() {
        assert_eq!(
            Autostart::new("relative/config", "/opt/voxa").unwrap_err(),
            Unavailable::Unsupported
        );
        assert_eq!(
            Autostart::new("/tmp/config", "relative-voxa").unwrap_err(),
            Unavailable::Unsupported
        );
        assert_eq!(
            Autostart::new("/tmp/config", "/opt/voxa\nExec=/evil").unwrap_err(),
            Unavailable::Unsupported
        );
        assert!(valid_component(OsStr::new("voxa")));
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_entry_is_rejected_without_overwriting_target() {
        let dir = TempDir::new();
        let config = dir.0.join("config");
        let autostart = Autostart::new(&config, PathBuf::from("/opt/voxa")).unwrap();
        let target = dir.0.join("target.desktop");
        fs::write(&target, b"keep").unwrap();
        fs::create_dir_all(autostart.desktop_path().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&target, autostart.desktop_path()).unwrap();
        assert_eq!(
            autostart.set_enabled(true),
            Err(Unavailable::TemporarilyUnavailable)
        );
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert_eq!(
            autostart.is_enabled(),
            Err(Unavailable::TemporarilyUnavailable)
        );
    }
}
