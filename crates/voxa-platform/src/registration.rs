//! Shared executable-path formatting for OS login registration entries.
//!
//! Login entries must preserve paths with spaces and must never include
//! control characters that could inject another entry or command. Callers keep
//! per-OS registration state private and expose only typed availability.

use std::path::Path;

/// Format an executable path as one quoted command for a login registration
/// entry. Embedded double quotes and control characters normalize to spaces so
/// a malformed path cannot break out of quoting or inject another line.
pub fn quoted_executable(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        if ch == '"' || ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_spaces_and_normalizes_control_characters() {
        assert_eq!(
            quoted_executable(Path::new("/Applications/Voxa.app/Contents/MacOS/voxa")),
            "\"/Applications/Voxa.app/Contents/MacOS/voxa\""
        );
        assert_eq!(
            quoted_executable(Path::new("/tmp/my voxa/voxa")),
            "\"/tmp/my voxa/voxa\""
        );
        let sanitized = quoted_executable(Path::new("/tmp/bad\"name\nx"));
        assert!(!sanitized.contains('"') || sanitized.starts_with('"'));
        assert!(!sanitized.contains('\n'));
        assert_eq!(sanitized.matches('"').count(), 2);
    }
}
