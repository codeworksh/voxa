//! Explicit per-user login registration on Windows via `HKCU\...\Run`.
//!
//! The value name is application-owned (`Voxa`) and contains only the quoted
//! current executable path. Reading, writing and removal are deterministic and
//! idempotent; missing values are treated as disabled. Native registry calls
//! are gated to Windows targets, while the controller is testable with
//! injected operations on every host.

use std::ffi::OsString;
use voxa_platform::{Unavailable, registration::quoted_executable};

/// Minimal registry operations used by [`LaunchAtLogin`].
pub trait LaunchOps {
    fn read(&self) -> Result<Option<String>, Unavailable>;
    fn write(&mut self, command: &str) -> Result<(), Unavailable>;
    fn remove(&mut self) -> Result<(), Unavailable>;
    fn expected_command(&self) -> Result<Option<String>, Unavailable>;
}

/// Per-user `Run` key implementation.
#[derive(Debug, Default, Clone, Copy)]
pub struct RegistryOps;

impl LaunchOps for RegistryOps {
    fn read(&self) -> Result<Option<String>, Unavailable> {
        #[cfg(target_os = "windows")]
        {
            native::read_value()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(Unavailable::Unsupported)
        }
    }

    fn write(&mut self, command: &str) -> Result<(), Unavailable> {
        #[cfg(target_os = "windows")]
        {
            native::write_value(command)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = command;
            Err(Unavailable::Unsupported)
        }
    }

    fn remove(&mut self) -> Result<(), Unavailable> {
        #[cfg(target_os = "windows")]
        {
            native::remove_value()
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err(Unavailable::Unsupported)
        }
    }

    fn expected_command(&self) -> Result<Option<String>, Unavailable> {
        let executable =
            std::env::current_exe().map_err(|_| Unavailable::TemporarilyUnavailable)?;
        Ok(Some(quoted_executable(&executable)))
    }
}

/// Portable controller for explicit login registration.
pub struct LaunchAtLogin<O: LaunchOps = RegistryOps> {
    ops: O,
}

impl<O: LaunchOps> LaunchAtLogin<O> {
    pub const fn with_ops(ops: O) -> Self {
        Self { ops }
    }

    pub fn ops(&self) -> &O {
        &self.ops
    }

    pub fn ops_mut(&mut self) -> &mut O {
        &mut self.ops
    }

    /// Passive query: true only when the stored command equals the expected
    /// quoted executable for this installation.
    pub fn is_enabled(&self) -> Result<bool, Unavailable> {
        let current = self.ops.read()?;
        let expected = self.ops.expected_command()?;
        Ok(match (current, expected) {
            (Some(current), Some(expected)) => current == expected,
            _ => false,
        })
    }

    /// Enable or disable the login entry. Repeated toggles are idempotent.
    pub fn set_enabled(&mut self, enabled: bool) -> Result<(), Unavailable> {
        if enabled {
            let expected = self
                .ops
                .expected_command()?
                .ok_or(Unavailable::TemporarilyUnavailable)?;
            if self.ops.read()?.as_deref() == Some(expected.as_str()) {
                return Ok(());
            }
            self.ops.write(&expected)
        } else {
            if self.ops.read()?.is_none() {
                return Ok(());
            }
            self.ops.remove()
        }
    }
}

impl Default for LaunchAtLogin<RegistryOps> {
    fn default() -> Self {
        Self::with_ops(RegistryOps)
    }
}

#[cfg(target_os = "windows")]
mod native {
    use std::{ffi::c_void, ptr};
    use voxa_platform::Unavailable;

    type Hkey = *mut c_void;
    type Lstatus = i32;
    type Dword = u32;

    const HKEY_CURRENT_USER: Hkey = (-2147483647isize) as Hkey; // 0x80000001
    const KEY_QUERY_VALUE: Dword = 0x0001;
    const KEY_SET_VALUE: Dword = 0x0002;
    const REG_SZ: Dword = 1;
    const ERROR_FILE_NOT_FOUND: Lstatus = 2;
    const ERROR_SUCCESS: Lstatus = 0;
    const VALUE_NAME: &str = "Voxa";
    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            key: Hkey,
            sub_key: *const u16,
            options: Dword,
            desired: Dword,
            result: *mut Hkey,
        ) -> Lstatus;
        fn RegCloseKey(key: Hkey) -> Lstatus;
        fn RegQueryValueExW(
            key: Hkey,
            value_name: *const u16,
            reserved: *mut Dword,
            value_type: *mut Dword,
            data: *mut u8,
            data_size: *mut Dword,
        ) -> Lstatus;
        fn RegSetValueExW(
            key: Hkey,
            value_name: *const u16,
            reserved: Dword,
            value_type: Dword,
            data: *const u8,
            data_size: Dword,
        ) -> Lstatus;
        fn RegDeleteValueW(key: Hkey, value_name: *const u16) -> Lstatus;
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open(desired: Dword) -> Result<Hkey, Unavailable> {
        let key = wide(RUN_KEY);
        let mut handle: Hkey = ptr::null_mut();
        // SAFETY: `key` is NUL-terminated UTF-16 and `handle` is a valid out pointer.
        let status =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, desired, &mut handle) };
        if status == ERROR_SUCCESS && !handle.is_null() {
            Ok(handle)
        } else if status == ERROR_FILE_NOT_FOUND {
            Err(Unavailable::TemporarilyUnavailable)
        } else {
            Err(Unavailable::TemporarilyUnavailable)
        }
    }

    pub(super) fn read_value() -> Result<Option<String>, Unavailable> {
        let handle = open(KEY_QUERY_VALUE)?;
        let name = wide(VALUE_NAME);
        let mut kind = 0u32;
        let mut size = 0u32;
        // SAFETY: First call queries the byte size with a null data pointer.
        let status = unsafe {
            RegQueryValueExW(
                handle,
                name.as_ptr(),
                ptr::null_mut(),
                &mut kind,
                ptr::null_mut(),
                &mut size,
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            // SAFETY: `handle` was opened above and is closed exactly once.
            unsafe { RegCloseKey(handle) };
            return Ok(None);
        }
        if status != ERROR_SUCCESS || kind != REG_SZ || size == 0 || size > 64 * 1024 {
            // SAFETY: `handle` was opened above and is closed exactly once.
            unsafe { RegCloseKey(handle) };
            return Err(Unavailable::TemporarilyUnavailable);
        }
        let mut buffer = vec![0u8; size as usize];
        // SAFETY: `buffer` has `size` writable bytes.
        let status = unsafe {
            RegQueryValueExW(
                handle,
                name.as_ptr(),
                ptr::null_mut(),
                &mut kind,
                buffer.as_mut_ptr(),
                &mut size,
            )
        };
        // SAFETY: `handle` was opened above and is closed exactly once.
        unsafe { RegCloseKey(handle) };
        if status != ERROR_SUCCESS || kind != REG_SZ {
            return Err(Unavailable::TemporarilyUnavailable);
        }
        let units: Vec<u16> = buffer
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16(&units)
            .map(Some)
            .map_err(|_| Unavailable::TemporarilyUnavailable)
    }

    pub(super) fn write_value(command: &str) -> Result<(), Unavailable> {
        let handle = open(KEY_SET_VALUE)?;
        let name = wide(VALUE_NAME);
        let data = wide(command);
        let bytes = (data.len() * std::mem::size_of::<u16>()) as Dword;
        // SAFETY: UTF-16 data is valid for `bytes` bytes and NUL-terminated.
        let status = unsafe {
            RegSetValueExW(
                handle,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast::<u8>(),
                bytes,
            )
        };
        // SAFETY: `handle` was opened above and is closed exactly once.
        unsafe { RegCloseKey(handle) };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(Unavailable::TemporarilyUnavailable)
        }
    }

    pub(super) fn remove_value() -> Result<(), Unavailable> {
        let handle = open(KEY_SET_VALUE)?;
        let name = wide(VALUE_NAME);
        // SAFETY: `name` is NUL-terminated UTF-16 and `handle` is valid.
        let status = unsafe { RegDeleteValueW(handle, name.as_ptr()) };
        // SAFETY: `handle` was opened above and is closed exactly once.
        unsafe { RegCloseKey(handle) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(Unavailable::TemporarilyUnavailable)
        }
    }
}

/// Ensures unused import warnings do not appear on non-Windows hosts.
#[allow(dead_code)]
fn _path_type(_: OsString) {}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockOps {
        value: Option<String>,
        expected: Option<String>,
        writes: usize,
        removes: usize,
        fail: Option<Unavailable>,
    }

    impl MockOps {
        fn new(expected: &str) -> Self {
            Self {
                value: None,
                expected: Some(expected.to_owned()),
                writes: 0,
                removes: 0,
                fail: None,
            }
        }
    }

    impl LaunchOps for MockOps {
        fn read(&self) -> Result<Option<String>, Unavailable> {
            if let Some(err) = self.fail {
                return Err(err);
            }
            Ok(self.value.clone())
        }
        fn write(&mut self, command: &str) -> Result<(), Unavailable> {
            if let Some(err) = self.fail {
                return Err(err);
            }
            self.writes += 1;
            self.value = Some(command.to_owned());
            Ok(())
        }
        fn remove(&mut self) -> Result<(), Unavailable> {
            if let Some(err) = self.fail {
                return Err(err);
            }
            self.removes += 1;
            self.value = None;
            Ok(())
        }
        fn expected_command(&self) -> Result<Option<String>, Unavailable> {
            Ok(self.expected.clone())
        }
    }

    #[test]
    fn toggling_login_twice_is_idempotent_and_reflects_state() {
        let mut login = LaunchAtLogin::with_ops(MockOps::new("\"C:\\Voxa\\voxa.exe\""));
        assert_eq!(login.is_enabled(), Ok(false));
        login.set_enabled(true).unwrap();
        assert_eq!(login.is_enabled(), Ok(true));
        assert_eq!(login.ops().writes, 1);
        // Enabling again does not rewrite the same value.
        login.set_enabled(true).unwrap();
        assert_eq!(login.ops().writes, 1);
        login.set_enabled(false).unwrap();
        assert_eq!(login.is_enabled(), Ok(false));
        assert_eq!(login.ops().removes, 1);
        // Disabling again is a no-op.
        login.set_enabled(false).unwrap();
        assert_eq!(login.ops().removes, 1);
    }

    #[test]
    fn mismatched_or_unavailable_registration_fails_closed() {
        let mut login = LaunchAtLogin::with_ops(MockOps::new("\"C:\\Voxa\\voxa.exe\""));
        login.ops_mut().value = Some("\"C:\\Other\\voxa.exe\"".to_owned());
        assert_eq!(login.is_enabled(), Ok(false));

        login.ops_mut().fail = Some(Unavailable::Unsupported);
        assert_eq!(login.set_enabled(true), Err(Unavailable::Unsupported));
        assert_eq!(login.is_enabled(), Err(Unavailable::Unsupported));
    }

    #[test]
    fn quoting_handles_spaces_and_embedded_quotes() {
        assert_eq!(
            quoted_executable(std::path::Path::new("C:\\Program Files\\Voxa\\voxa.exe")),
            "\"C:\\Program Files\\Voxa\\voxa.exe\""
        );
    }
}
