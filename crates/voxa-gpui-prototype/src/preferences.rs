//! General preferences persistence, validation and GPUI settings view.
//!
//! Preferences are persisted as a versioned JSON document with strict schema
//! validation and atomic same-directory replacement. User-facing errors and
//! diagnostics carry only static copy so paths and user data are never leaked.

use crate::{
    a11y::{AccessibilityNode, AccessibleRole, AccessibleState},
    bridge::AppBridge,
    controls::{
        Button, ButtonVariant, Select, SelectOptionClick, TextField, TextFieldState, Toggle,
        ValidationMessage,
    },
    feedback::{NotificationBanner, NotificationCenter, ServiceFailure},
    theme::{StyledText, Theme, ThemeAppearance},
};
use gpui::{
    App, Context, FocusHandle, Render, SharedString, Subscription, Window, div, prelude::*, px,
};
use std::{
    cell::RefCell,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};
use voxa_core::AppCommand;
use voxa_platform::Unavailable;

/// Supported on-disk preferences schema version.
pub const PREFERENCES_SCHEMA_VERSION: u32 = 1;
/// Minimum allowed local dictation history entry limit.
pub const HISTORY_LIMIT_MIN: u16 = 10;
/// Maximum allowed local dictation history entry limit.
pub const HISTORY_LIMIT_MAX: u16 = 250;
/// Supported history retention day presets (`0` means no age limit).
pub const HISTORY_DAYS_OPTIONS: [u16; 5] = [0, 1, 7, 30, 90];
/// Supported idle model unload timeouts in minutes (`None` means never).
pub const IDLE_UNLOAD_OPTIONS: [Option<u16>; 4] = [None, Some(1), Some(5), Some(15)];

const MAX_PREFERENCES_BYTES: u64 = 64 * 1024;
const PREFERENCES_FILENAME: &str = "general-preferences-v1.json";

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

type AppearanceChangeListener = Rc<dyn Fn(ThemeAppearance, &mut Window, &mut App)>;
type PreferencesChangeListener = Rc<dyn Fn(&GeneralPreferences, &mut Window, &mut App)>;
type ClearHistoryListener = Rc<dyn Fn(&mut Window, &mut App)>;
type LaunchAtLoginListener = Rc<dyn Fn(bool, &mut Window, &mut App) -> Result<(), Unavailable>>;

/// User-selectable color theme preference.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AppearancePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl AppearancePreference {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "Match system",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }

    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::System),
            1 => Some(Self::Light),
            2 => Some(Self::Dark),
            _ => None,
        }
    }

    pub const fn resolve(self, system: ThemeAppearance) -> ThemeAppearance {
        match self {
            Self::System => system,
            Self::Light => ThemeAppearance::Light,
            Self::Dark => ThemeAppearance::Dark,
        }
    }
}

/// Validation failures for individual general preference values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationIssue {
    IdleUnload,
    HistoryLimit,
    HistoryDays,
    Appearance,
}

impl ValidationIssue {
    pub const fn message(self) -> &'static str {
        match self {
            Self::IdleUnload => "Choose Never, 1 minute, 5 minutes, or 15 minutes.",
            Self::HistoryLimit => "Enter a whole number between 10 and 250.",
            Self::HistoryDays => "Choose a supported history retention period.",
            Self::Appearance => "Choose Match system, Light, or Dark appearance.",
        }
    }
}

/// Typed, redacted persistence errors. Never embeds file paths or raw contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreferencesError {
    IoRead,
    IoWrite,
    InvalidFormat,
    UnsupportedVersion,
    UnsafePath,
    Validation(ValidationIssue),
}

impl PreferencesError {
    pub fn to_service_failure(self) -> ServiceFailure {
        match self {
            Self::IoRead => ServiceFailure::OperationFailed {
                code: "preferences_read_failed",
                title: "Could not load preferences",
                message: "Voxa could not read saved preferences and loaded defaults instead.",
                retry: None,
            },
            Self::IoWrite => ServiceFailure::OperationFailed {
                code: "preferences_write_failed",
                title: "Could not save preferences",
                message: "Your previous preferences remain on disk. Check folder permissions and try again.",
                retry: None,
            },
            Self::InvalidFormat => ServiceFailure::OperationFailed {
                code: "preferences_invalid_format",
                title: "Saved preferences are unreadable",
                message: "Voxa loaded defaults without overwriting the existing file.",
                retry: None,
            },
            Self::UnsupportedVersion => ServiceFailure::OperationFailed {
                code: "preferences_unsupported_version",
                title: "Unsupported preferences version",
                message: "The saved preferences file was written by a newer version. Loaded defaults without overwriting it.",
                retry: None,
            },
            Self::UnsafePath => ServiceFailure::OperationFailed {
                code: "preferences_unsafe_path",
                title: "Preferences location rejected",
                message: "Refusing to read or write preferences through an unsafe or redirected path.",
                retry: None,
            },
            Self::Validation(issue) => ServiceFailure::OperationFailed {
                code: "preferences_validation_failed",
                title: "Invalid preference value",
                message: issue.message(),
                retry: None,
            },
        }
    }
}

/// General preferences persisted by the GPUI settings view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneralPreferences {
    pub appearance: AppearancePreference,
    pub sounds: bool,
    pub live_transcription: bool,
    pub idle_unload_minutes: Option<u16>,
    pub save_history: bool,
    pub save_raw: bool,
    pub history_limit: u16,
    pub history_days: u16,
    pub launch_at_login: bool,
    pub pause_media: bool,
    pub duck_playback: bool,
}

impl Default for GeneralPreferences {
    fn default() -> Self {
        Self {
            appearance: AppearancePreference::System,
            sounds: false,
            live_transcription: false,
            idle_unload_minutes: None,
            save_history: false,
            save_raw: false,
            history_limit: 50,
            history_days: 0,
            launch_at_login: false,
            pause_media: false,
            duck_playback: false,
        }
    }
}

impl GeneralPreferences {
    pub fn validate(&self) -> Result<(), ValidationIssue> {
        if !IDLE_UNLOAD_OPTIONS.contains(&self.idle_unload_minutes) {
            return Err(ValidationIssue::IdleUnload);
        }
        if !(HISTORY_LIMIT_MIN..=HISTORY_LIMIT_MAX).contains(&self.history_limit) {
            return Err(ValidationIssue::HistoryLimit);
        }
        if !HISTORY_DAYS_OPTIONS.contains(&self.history_days) {
            return Err(ValidationIssue::HistoryDays);
        }
        Ok(())
    }

    pub fn parse_history_limit(raw: &str) -> Result<u16, ValidationIssue> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ValidationIssue::HistoryLimit);
        }
        let parsed = trimmed
            .parse::<u16>()
            .map_err(|_| ValidationIssue::HistoryLimit)?;
        if !(HISTORY_LIMIT_MIN..=HISTORY_LIMIT_MAX).contains(&parsed) {
            return Err(ValidationIssue::HistoryLimit);
        }
        Ok(parsed)
    }

    fn idle_unload_index(&self) -> usize {
        IDLE_UNLOAD_OPTIONS
            .iter()
            .position(|&candidate| candidate == self.idle_unload_minutes)
            .unwrap_or(0)
    }

    fn history_days_index(&self) -> usize {
        HISTORY_DAYS_OPTIONS
            .iter()
            .position(|&candidate| candidate == self.history_days)
            .unwrap_or(0)
    }
}

/// Outcome of loading general preferences from a [`PreferencesStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadOutcome {
    Loaded(GeneralPreferences),
    NotFound(GeneralPreferences),
}

#[derive(Clone)]
enum StoreBackend {
    File(PathBuf),
    Memory(Rc<RefCell<Option<GeneralPreferences>>>),
}

/// Configurable store for general preferences.
///
/// Production code uses [`PreferencesStore::default_user_store`] (or a path
/// override); tests inject a disposable temp file via [`PreferencesStore::file`]
/// or an isolated [`PreferencesStore::memory`] backend so live user settings
/// are never touched.
#[derive(Clone)]
pub struct PreferencesStore {
    backend: StoreBackend,
}

impl PreferencesStore {
    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self {
            backend: StoreBackend::File(path.into()),
        }
    }

    pub fn memory() -> Self {
        Self {
            backend: StoreBackend::Memory(Rc::new(RefCell::new(None))),
        }
    }

    /// Resolve the default per-user settings file path without creating it.
    #[cfg_attr(test, allow(dead_code))]
    pub fn default_user_store() -> Option<Self> {
        if let Some(override_path) = env::var_os("VOXA_PREFERENCES_PATH") {
            let path = PathBuf::from(override_path);
            return path.is_absolute().then(|| Self::file(path));
        }
        let home = env::var_os("HOME").map(PathBuf::from)?;
        if !home.is_absolute() {
            return None;
        }
        Some(Self::file(
            home.join("Library/Application Support/Voxa/settings")
                .join(PREFERENCES_FILENAME),
        ))
    }

    pub fn load(&self) -> Result<LoadOutcome, PreferencesError> {
        match &self.backend {
            StoreBackend::Memory(cell) => Ok(match cell.borrow().clone() {
                Some(prefs) => LoadOutcome::Loaded(prefs),
                None => LoadOutcome::NotFound(GeneralPreferences::default()),
            }),
            StoreBackend::File(path) => load_file(path),
        }
    }

    pub fn save(&self, prefs: &GeneralPreferences) -> Result<(), PreferencesError> {
        prefs.validate().map_err(PreferencesError::Validation)?;
        match &self.backend {
            StoreBackend::Memory(cell) => {
                *cell.borrow_mut() = Some(prefs.clone());
                Ok(())
            }
            StoreBackend::File(path) => save_file_atomic(path, prefs),
        }
    }
}

fn check_regular_or_missing(path: &Path) -> Result<bool, PreferencesError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err(PreferencesError::UnsafePath);
            }
            if metadata.len() > MAX_PREFERENCES_BYTES {
                return Err(PreferencesError::InvalidFormat);
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(PreferencesError::IoRead),
    }
}

fn load_file(path: &Path) -> Result<LoadOutcome, PreferencesError> {
    if !path.is_absolute() {
        return Err(PreferencesError::UnsafePath);
    }
    if !check_regular_or_missing(path)? {
        return Ok(LoadOutcome::NotFound(GeneralPreferences::default()));
    }
    let contents = fs::read_to_string(path).map_err(|_| PreferencesError::IoRead)?;
    let prefs = parse_preferences(&contents)?;
    prefs.validate().map_err(PreferencesError::Validation)?;
    Ok(LoadOutcome::Loaded(prefs))
}

fn ensure_private_parent(parent: &Path) -> Result<(), PreferencesError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(parent)
        .map_err(|_| PreferencesError::IoWrite)?;
    let metadata = fs::symlink_metadata(parent).map_err(|_| PreferencesError::IoWrite)?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(PreferencesError::UnsafePath);
    }
    Ok(())
}

fn save_file_atomic(path: &Path, prefs: &GeneralPreferences) -> Result<(), PreferencesError> {
    if !path.is_absolute() {
        return Err(PreferencesError::UnsafePath);
    }
    let Some(parent) = path.parent() else {
        return Err(PreferencesError::UnsafePath);
    };
    ensure_private_parent(parent)?;
    if let Ok(metadata) = fs::symlink_metadata(path)
        && (metadata.file_type().is_symlink() || !metadata.file_type().is_file())
    {
        return Err(PreferencesError::UnsafePath);
    }

    let payload = serialize_preferences(prefs);
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".{PREFERENCES_FILENAME}.{}.{seq}.tmp",
        std::process::id()
    ));

    let write_result = (|| -> Result<(), PreferencesError> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp_path)
            .map_err(|_| PreferencesError::IoWrite)?;
        file.write_all(payload.as_bytes())
            .map_err(|_| PreferencesError::IoWrite)?;
        file.sync_all().map_err(|_| PreferencesError::IoWrite)?;
        drop(file);
        fs::rename(&tmp_path, path).map_err(|_| PreferencesError::IoWrite)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

/// Serialize validated preferences as canonical versioned JSON.
pub fn serialize_preferences(prefs: &GeneralPreferences) -> String {
    let idle = match prefs.idle_unload_minutes {
        Some(minutes) => minutes.to_string(),
        None => "null".to_owned(),
    };
    format!(
        "{{\n  \"version\": {PREFERENCES_SCHEMA_VERSION},\n  \"appearance\": \"{}\",\n  \"sounds\": {},\n  \"live_transcription\": {},\n  \"idle_unload_minutes\": {idle},\n  \"save_history\": {},\n  \"save_raw\": {},\n  \"history_limit\": {},\n  \"history_days\": {},\n  \"launch_at_login\": {},\n  \"pause_media\": {},\n  \"duck_playback\": {}\n}}\n",
        prefs.appearance.as_str(),
        prefs.sounds,
        prefs.live_transcription,
        prefs.save_history,
        prefs.save_raw,
        prefs.history_limit,
        prefs.history_days,
        prefs.launch_at_login,
        prefs.pause_media,
        prefs.duck_playback,
    )
}

#[derive(Debug, PartialEq, Eq)]
enum JsonValue {
    Bool(bool),
    Null,
    Int(i64),
    Str(String),
}

struct JsonScanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonScanner<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\n' | b'\r' | b'\t') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn expect_byte(&mut self, expected: u8) -> Result<(), PreferencesError> {
        self.skip_ws();
        if self.peek() == Some(expected) {
            self.pos += 1;
            Ok(())
        } else {
            Err(PreferencesError::InvalidFormat)
        }
    }

    fn parse_string(&mut self) -> Result<String, PreferencesError> {
        self.expect_byte(b'"')?;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(&escaped) = self.bytes.get(self.pos) else {
                        return Err(PreferencesError::InvalidFormat);
                    };
                    self.pos += 1;
                    match escaped {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        _ => return Err(PreferencesError::InvalidFormat),
                    }
                }
                b if b < 0x20 => return Err(PreferencesError::InvalidFormat),
                b => out.push(char::from(b)),
            }
        }
        Err(PreferencesError::InvalidFormat)
    }

    fn parse_value(&mut self) -> Result<JsonValue, PreferencesError> {
        self.skip_ws();
        match self.peek() {
            Some(b'"') => self.parse_string().map(JsonValue::Str),
            Some(b't') => {
                if self.bytes[self.pos..].starts_with(b"true") {
                    self.pos += 4;
                    Ok(JsonValue::Bool(true))
                } else {
                    Err(PreferencesError::InvalidFormat)
                }
            }
            Some(b'f') => {
                if self.bytes[self.pos..].starts_with(b"false") {
                    self.pos += 5;
                    Ok(JsonValue::Bool(false))
                } else {
                    Err(PreferencesError::InvalidFormat)
                }
            }
            Some(b'n') => {
                if self.bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    Ok(JsonValue::Null)
                } else {
                    Err(PreferencesError::InvalidFormat)
                }
            }
            Some(b'-' | b'0'..=b'9') => {
                let start = self.pos;
                if self.peek() == Some(b'-') {
                    self.pos += 1;
                }
                let digits_start = self.pos;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
                if self.pos == digits_start {
                    return Err(PreferencesError::InvalidFormat);
                }
                let slice = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| PreferencesError::InvalidFormat)?;
                let value = slice
                    .parse::<i64>()
                    .map_err(|_| PreferencesError::InvalidFormat)?;
                Ok(JsonValue::Int(value))
            }
            _ => Err(PreferencesError::InvalidFormat),
        }
    }
}

/// Parse and validate a versioned general-preferences JSON document.
pub fn parse_preferences(input: &str) -> Result<GeneralPreferences, PreferencesError> {
    let mut scanner = JsonScanner::new(input);
    scanner.expect_byte(b'{')?;
    let mut prefs = GeneralPreferences::default();
    let mut version: Option<i64> = None;

    scanner.skip_ws();
    if scanner.peek() != Some(b'}') {
        loop {
            let key = scanner.parse_string()?;
            scanner.expect_byte(b':')?;
            let value = scanner.parse_value()?;
            match key.as_str() {
                "version" => match value {
                    JsonValue::Int(v) => version = Some(v),
                    _ => return Err(PreferencesError::InvalidFormat),
                },
                "appearance" => match value {
                    JsonValue::Str(s) => {
                        prefs.appearance = AppearancePreference::parse(&s)
                            .ok_or(PreferencesError::Validation(ValidationIssue::Appearance))?;
                    }
                    _ => return Err(PreferencesError::InvalidFormat),
                },
                "sounds" => prefs.sounds = expect_bool(value)?,
                "live_transcription" => prefs.live_transcription = expect_bool(value)?,
                "idle_unload_minutes" => match value {
                    JsonValue::Null => prefs.idle_unload_minutes = None,
                    JsonValue::Int(n) => {
                        let minutes = u16::try_from(n).map_err(|_| {
                            PreferencesError::Validation(ValidationIssue::IdleUnload)
                        })?;
                        if !IDLE_UNLOAD_OPTIONS.contains(&Some(minutes)) {
                            return Err(PreferencesError::Validation(ValidationIssue::IdleUnload));
                        }
                        prefs.idle_unload_minutes = Some(minutes);
                    }
                    _ => return Err(PreferencesError::InvalidFormat),
                },
                "save_history" => prefs.save_history = expect_bool(value)?,
                "save_raw" => prefs.save_raw = expect_bool(value)?,
                "history_limit" => match value {
                    JsonValue::Int(n) => {
                        let limit = u16::try_from(n).map_err(|_| {
                            PreferencesError::Validation(ValidationIssue::HistoryLimit)
                        })?;
                        if !(HISTORY_LIMIT_MIN..=HISTORY_LIMIT_MAX).contains(&limit) {
                            return Err(PreferencesError::Validation(
                                ValidationIssue::HistoryLimit,
                            ));
                        }
                        prefs.history_limit = limit;
                    }
                    _ => return Err(PreferencesError::InvalidFormat),
                },
                "history_days" => match value {
                    JsonValue::Int(n) => {
                        let days = u16::try_from(n).map_err(|_| {
                            PreferencesError::Validation(ValidationIssue::HistoryDays)
                        })?;
                        if !HISTORY_DAYS_OPTIONS.contains(&days) {
                            return Err(PreferencesError::Validation(ValidationIssue::HistoryDays));
                        }
                        prefs.history_days = days;
                    }
                    _ => return Err(PreferencesError::InvalidFormat),
                },
                "launch_at_login" => prefs.launch_at_login = expect_bool(value)?,
                "pause_media" => prefs.pause_media = expect_bool(value)?,
                "duck_playback" => prefs.duck_playback = expect_bool(value)?,
                _ => {
                    // Ignore unknown forward-compatible scalar fields.
                }
            }
            scanner.skip_ws();
            match scanner.peek() {
                Some(b',') => {
                    scanner.pos += 1;
                }
                Some(b'}') => break,
                _ => return Err(PreferencesError::InvalidFormat),
            }
        }
    }
    scanner.expect_byte(b'}')?;
    scanner.skip_ws();
    if scanner.pos != scanner.bytes.len() {
        return Err(PreferencesError::InvalidFormat);
    }
    match version {
        Some(v) if v == i64::from(PREFERENCES_SCHEMA_VERSION) => {}
        Some(_) => return Err(PreferencesError::UnsupportedVersion),
        None => return Err(PreferencesError::InvalidFormat),
    }
    prefs.validate().map_err(PreferencesError::Validation)?;
    Ok(prefs)
}

fn expect_bool(value: JsonValue) -> Result<bool, PreferencesError> {
    match value {
        JsonValue::Bool(flag) => Ok(flag),
        _ => Err(PreferencesError::InvalidFormat),
    }
}

/// Runtime availability of a platform-dependent general preference control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityAvailability {
    Available,
    #[cfg_attr(not(test), allow(dead_code))]
    Unsupported {
        reason: &'static str,
        fallback: &'static str,
    },
    Unavailable {
        reason: &'static str,
        fallback: &'static str,
    },
}

impl CapabilityAvailability {
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }

    pub fn explanation(self) -> Option<String> {
        match self {
            Self::Available => None,
            Self::Unsupported { reason, fallback } | Self::Unavailable { reason, fallback } => {
                Some(format!("{reason} {fallback}"))
            }
        }
    }
}

/// Platform capability snapshot used to gate unsupported controls in General Preferences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GeneralCapabilities {
    pub launch_at_login: CapabilityAvailability,
    pub media_pause: CapabilityAvailability,
    pub playback_volume: CapabilityAvailability,
    pub automatic_paste: CapabilityAvailability,
}

impl GeneralCapabilities {
    /// Capabilities currently wired in the macOS GPUI prototype.
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn prototype_default() -> Self {
        Self {
            launch_at_login: CapabilityAvailability::Unavailable {
                reason: "Launch at login is not yet connected in the GPUI prototype.",
                fallback: "Open Voxa manually or configure Login Items in System Settings.",
            },
            media_pause: CapabilityAvailability::Available,
            playback_volume: CapabilityAvailability::Available,
            automatic_paste: CapabilityAvailability::Unavailable {
                reason: "Automatic paste requires Accessibility permission in the desktop adapter.",
                fallback: "Copy-only fallback remains available.",
            },
        }
    }

    #[cfg(test)]
    pub const fn all_available() -> Self {
        Self {
            launch_at_login: CapabilityAvailability::Available,
            media_pause: CapabilityAvailability::Available,
            playback_volume: CapabilityAvailability::Available,
            automatic_paste: CapabilityAvailability::Available,
        }
    }
}

fn idle_unload_labels() -> Vec<SharedString> {
    vec![
        SharedString::new_static("Never"),
        SharedString::new_static("After 1 minute"),
        SharedString::new_static("After 5 minutes"),
        SharedString::new_static("After 15 minutes"),
    ]
}

fn history_days_labels() -> Vec<SharedString> {
    vec![
        SharedString::new_static("No age limit"),
        SharedString::new_static("Last 24 hours"),
        SharedString::new_static("Last 7 days"),
        SharedString::new_static("Last 30 days"),
        SharedString::new_static("Last 90 days"),
    ]
}

fn appearance_labels() -> Vec<SharedString> {
    AppearancePreference::ALL
        .iter()
        .map(|choice| SharedString::new_static(choice.label()))
        .collect()
}

/// GPUI view for the General Preferences (`Settings`) dashboard section.
pub struct GeneralPreferencesView {
    theme: Theme,
    system_appearance: ThemeAppearance,
    store: PreferencesStore,
    capabilities: GeneralCapabilities,
    preferences: GeneralPreferences,
    bridge: AppBridge,
    on_appearance_change: Option<AppearanceChangeListener>,
    on_preferences_change: Option<PreferencesChangeListener>,
    on_clear_history: Option<ClearHistoryListener>,
    on_launch_at_login_change: Option<LaunchAtLoginListener>,
    history_entry_count: usize,
    appearance_open: bool,
    idle_unload_open: bool,
    history_days_open: bool,
    history_limit_field: TextFieldState,
    history_limit_error: Option<&'static str>,
    status_note: Option<&'static str>,
    notifications: NotificationCenter,
    appearance_focus: FocusHandle,
    sounds_focus: FocusHandle,
    live_transcription_focus: FocusHandle,
    idle_unload_focus: FocusHandle,
    save_history_focus: FocusHandle,
    save_raw_focus: FocusHandle,
    history_limit_focus: FocusHandle,
    apply_history_limit_focus: FocusHandle,
    history_days_focus: FocusHandle,
    clear_history_focus: FocusHandle,
    launch_at_login_focus: FocusHandle,
    pause_media_focus: FocusHandle,
    duck_playback_focus: FocusHandle,
    last_focus: FocusHandle,
    _focus_subscriptions: Vec<Subscription>,
}

impl GeneralPreferencesView {
    pub fn new(
        store: PreferencesStore,
        capabilities: GeneralCapabilities,
        theme: Theme,
        bridge: AppBridge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut notifications = NotificationCenter::default();
        let (preferences, status_note) = match store.load() {
            Ok(LoadOutcome::Loaded(loaded)) => (loaded, Some("Loaded saved preferences.")),
            Ok(LoadOutcome::NotFound(defaults)) => (defaults, None),
            Err(error) => {
                notifications.push_failure(error.to_service_failure());
                (GeneralPreferences::default(), None)
            }
        };

        // Sync core-owned general settings only when loaded preferences differ from defaults.
        if preferences.live_transcription {
            let _ = bridge.dispatch_action(AppCommand::SetLiveTranscription(true));
        }
        if let Some(minutes) = preferences.idle_unload_minutes {
            let _ = bridge.dispatch_action(AppCommand::SetIdleUnloadMinutes(Some(minutes)));
        }

        let system_appearance = theme.appearance;
        let resolved_theme =
            Theme::from_appearance(preferences.appearance.resolve(system_appearance));

        let active_focus = |cx: &mut Context<Self>| cx.focus_handle().tab_stop(true);
        let appearance_focus = active_focus(cx);
        let sounds_focus = active_focus(cx);
        let live_transcription_focus = active_focus(cx);
        let idle_unload_focus = active_focus(cx);
        let save_history_focus = active_focus(cx);
        let save_raw_focus = active_focus(cx);
        let history_limit_focus = active_focus(cx);
        let apply_history_limit_focus = active_focus(cx);
        let history_days_focus = active_focus(cx);
        let clear_history_focus = cx.focus_handle().tab_stop(false);
        let launch_at_login_focus = cx
            .focus_handle()
            .tab_stop(capabilities.launch_at_login.is_available());
        let pause_media_focus = cx
            .focus_handle()
            .tab_stop(capabilities.media_pause.is_available());
        let duck_playback_focus = cx
            .focus_handle()
            .tab_stop(capabilities.playback_volume.is_available());

        let tracked = [
            appearance_focus.clone(),
            sounds_focus.clone(),
            live_transcription_focus.clone(),
            idle_unload_focus.clone(),
            save_history_focus.clone(),
            save_raw_focus.clone(),
            history_limit_focus.clone(),
            apply_history_limit_focus.clone(),
            history_days_focus.clone(),
            clear_history_focus.clone(),
            launch_at_login_focus.clone(),
            pause_media_focus.clone(),
            duck_playback_focus.clone(),
        ];
        let mut focus_subscriptions = Vec::with_capacity(tracked.len());
        for handle in tracked {
            let remembered = handle.clone();
            focus_subscriptions.push(cx.on_focus(&handle, window, move |this: &mut Self, _, _| {
                this.last_focus = remembered.clone();
            }));
        }

        let history_limit_field = TextFieldState::new(preferences.history_limit.to_string());
        let last_focus = appearance_focus.clone();

        Self {
            theme: resolved_theme,
            system_appearance,
            store,
            capabilities,
            preferences,
            bridge,
            on_appearance_change: None,
            on_preferences_change: None,
            on_clear_history: None,
            on_launch_at_login_change: None,
            history_entry_count: 0,
            appearance_open: false,
            idle_unload_open: false,
            history_days_open: false,
            history_limit_field,
            history_limit_error: None,
            status_note,
            notifications,
            appearance_focus,
            sounds_focus,
            live_transcription_focus,
            idle_unload_focus,
            save_history_focus,
            save_raw_focus,
            history_limit_focus,
            apply_history_limit_focus,
            history_days_focus,
            clear_history_focus,
            launch_at_login_focus,
            pause_media_focus,
            duck_playback_focus,
            last_focus,
            _focus_subscriptions: focus_subscriptions,
        }
    }

    pub fn set_on_appearance_change(
        &mut self,
        listener: impl Fn(ThemeAppearance, &mut Window, &mut App) + 'static,
    ) {
        self.on_appearance_change = Some(Rc::new(listener));
    }

    pub fn set_on_preferences_change(
        &mut self,
        listener: impl Fn(&GeneralPreferences, &mut Window, &mut App) + 'static,
    ) {
        self.on_preferences_change = Some(Rc::new(listener));
    }

    pub fn set_on_clear_history(&mut self, listener: impl Fn(&mut Window, &mut App) + 'static) {
        self.on_clear_history = Some(Rc::new(listener));
    }

    /// Wire explicit login registration to the platform adapter. The listener
    /// receives the requested state and must return a typed error on failure;
    /// a failure never persists the preference.
    pub fn set_on_launch_at_login_change(
        &mut self,
        listener: impl Fn(bool, &mut Window, &mut App) -> Result<(), Unavailable> + 'static,
    ) {
        self.on_launch_at_login_change = Some(Rc::new(listener));
    }

    /// Reflect the current OS login-registration state without requiring a
    /// user toggle. Persist the synchronized value when it differs so restart
    /// behavior matches the OS.
    pub fn set_launch_at_login_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.preferences.launch_at_login == enabled {
            return;
        }
        let mut candidate = self.preferences.clone();
        candidate.launch_at_login = enabled;
        match self.store.save(&candidate) {
            Ok(()) => {
                self.preferences = candidate;
                self.status_note = Some("Synced login registration.");
            }
            Err(error) => {
                self.notifications.push_failure(error.to_service_failure());
            }
        }
        cx.notify();
    }

    pub fn set_history_entry_count(&mut self, count: usize, cx: &mut Context<Self>) {
        if self.history_entry_count != count {
            self.history_entry_count = count;
            cx.notify();
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn save_history(&self) -> bool {
        self.preferences.save_history
    }

    pub fn set_save_history(
        &mut self,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.preferences.save_history == enabled {
            return true;
        }
        let mut candidate = self.preferences.clone();
        candidate.save_history = enabled;
        self.persist_update(candidate, window, cx)
    }

    pub fn resolved_appearance(&self) -> ThemeAppearance {
        self.preferences.appearance.resolve(self.system_appearance)
    }

    pub fn set_system_appearance(&mut self, appearance: ThemeAppearance, cx: &mut Context<Self>) {
        self.system_appearance = appearance;
        let resolved = self.resolved_appearance();
        let next_theme = Theme::from_appearance(resolved);
        if self.theme != next_theme {
            self.theme = next_theme;
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn set_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        if self.theme != theme {
            self.theme = theme;
            cx.notify();
        }
    }

    pub fn focus_initial(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.last_focus.focus(window);
        cx.notify();
    }

    /// Close any open dropdown or dismiss the topmost preferences notification.
    pub fn dismiss_active(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.appearance_open || self.idle_unload_open || self.history_days_open {
            self.appearance_open = false;
            self.idle_unload_open = false;
            self.history_days_open = false;
            self.last_focus.focus(window);
            cx.notify();
            return true;
        }
        if self.notifications.dismiss_topmost().is_some() {
            cx.notify();
            return true;
        }
        false
    }

    pub fn preferences(&self) -> &GeneralPreferences {
        &self.preferences
    }

    #[cfg(test)]
    pub fn history_limit_error(&self) -> Option<&'static str> {
        self.history_limit_error
    }

    #[cfg(test)]
    pub fn notifications(&self) -> &NotificationCenter {
        &self.notifications
    }

    #[cfg(test)]
    pub fn focus_handles(&self) -> Vec<(&'static str, FocusHandle)> {
        vec![
            ("prefs-appearance", self.appearance_focus.clone()),
            ("prefs-sounds", self.sounds_focus.clone()),
            (
                "prefs-live-transcription",
                self.live_transcription_focus.clone(),
            ),
            ("prefs-idle-unload", self.idle_unload_focus.clone()),
            ("prefs-save-history", self.save_history_focus.clone()),
            ("prefs-save-raw", self.save_raw_focus.clone()),
            ("prefs-history-limit", self.history_limit_focus.clone()),
            (
                "prefs-apply-history-limit",
                self.apply_history_limit_focus.clone(),
            ),
            ("prefs-history-days", self.history_days_focus.clone()),
            ("prefs-launch-at-login", self.launch_at_login_focus.clone()),
            ("prefs-pause-media", self.pause_media_focus.clone()),
            ("prefs-duck-playback", self.duck_playback_focus.clone()),
        ]
    }

    fn persist_update(
        &mut self,
        candidate: GeneralPreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.store.save(&candidate) {
            Ok(()) => {
                let prev_live = self.preferences.live_transcription;
                let prev_idle = self.preferences.idle_unload_minutes;
                let prev_appearance = self.resolved_appearance();
                self.preferences = candidate;
                self.status_note = Some("Saved.");
                if self.preferences.live_transcription != prev_live {
                    let _ = self
                        .bridge
                        .dispatch_action(AppCommand::SetLiveTranscription(
                            self.preferences.live_transcription,
                        ));
                }
                if self.preferences.idle_unload_minutes != prev_idle {
                    let _ = self
                        .bridge
                        .dispatch_action(AppCommand::SetIdleUnloadMinutes(
                            self.preferences.idle_unload_minutes,
                        ));
                }
                let next_appearance = self.resolved_appearance();
                if next_appearance != prev_appearance {
                    self.theme = Theme::from_appearance(next_appearance);
                    if let Some(listener) = self.on_appearance_change.clone() {
                        listener(next_appearance, window, cx);
                    }
                }
                if let Some(listener) = self.on_preferences_change.clone() {
                    listener(&self.preferences, window, cx);
                }
                cx.notify();
                true
            }
            Err(error) => {
                self.notifications.push_failure(error.to_service_failure());
                cx.notify();
                false
            }
        }
    }

    fn apply_history_limit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match GeneralPreferences::parse_history_limit(self.history_limit_field.value()) {
            Ok(limit) => {
                self.history_limit_error = None;
                let mut candidate = self.preferences.clone();
                candidate.history_limit = limit;
                if self.persist_update(candidate, window, cx) {
                    self.history_limit_field.set_value(limit.to_string());
                }
            }
            Err(issue) => {
                self.history_limit_error = Some(issue.message());
                cx.notify();
            }
        }
    }

    /// Accessibility metadata for every control, validation message and availability note.
    pub fn accessible_nodes(&self) -> Vec<AccessibilityNode> {
        let mut nodes = Vec::new();
        for item in self.notifications.items() {
            let id = format!("prefs-notification-{}", item.id().get());
            nodes.push(
                AccessibilityNode::new(id, AccessibleRole::Alert, item.title())
                    .description(item.message()),
            );
        }

        nodes.push(
            AccessibilityNode::new("prefs-appearance", AccessibleRole::ComboBox, "Appearance")
                .description(self.preferences.appearance.label())
                .state(AccessibleState {
                    focusable: true,
                    expanded: Some(self.appearance_open),
                    ..Default::default()
                })
                .tab_stop(true),
        );
        nodes.push(
            AccessibilityNode::new(
                "prefs-sounds",
                AccessibleRole::Switch,
                "Play sounds when recording starts and stops",
            )
            .state(AccessibleState {
                focusable: true,
                checked: Some(self.preferences.sounds),
                ..Default::default()
            })
            .tab_stop(true),
        );
        nodes.push(
            AccessibilityNode::new(
                "prefs-live-transcription",
                AccessibleRole::Switch,
                "Show live provisional transcript",
            )
            .state(AccessibleState {
                focusable: true,
                checked: Some(self.preferences.live_transcription),
                ..Default::default()
            })
            .tab_stop(true),
        );
        nodes.push(
            AccessibilityNode::new(
                "prefs-idle-unload",
                AccessibleRole::ComboBox,
                "Unload idle speech model",
            )
            .state(AccessibleState {
                focusable: true,
                expanded: Some(self.idle_unload_open),
                ..Default::default()
            })
            .tab_stop(true),
        );
        nodes.push(
            AccessibilityNode::new(
                "prefs-save-history",
                AccessibleRole::Switch,
                "Save transcripts locally",
            )
            .state(AccessibleState {
                focusable: true,
                checked: Some(self.preferences.save_history),
                ..Default::default()
            })
            .tab_stop(true),
        );
        nodes.push(
            AccessibilityNode::new(
                "prefs-save-raw",
                AccessibleRole::Switch,
                "Include raw speech text",
            )
            .state(AccessibleState {
                focusable: true,
                checked: Some(self.preferences.save_raw),
                ..Default::default()
            })
            .tab_stop(true),
        );
        let mut limit_field = AccessibilityNode::new(
            "prefs-history-limit",
            AccessibleRole::TextField,
            "Max saved transcripts",
        )
        .state(AccessibleState {
            focusable: true,
            invalid: self.history_limit_error.is_some(),
            ..Default::default()
        })
        .tab_stop(true);
        if let Some(error) = self.history_limit_error {
            limit_field = limit_field.description(error);
        } else {
            limit_field = limit_field.description("Whole number between 10 and 250.");
        }
        nodes.push(limit_field);
        nodes.push(
            AccessibilityNode::new(
                "prefs-apply-history-limit",
                AccessibleRole::Button,
                "Apply limit",
            )
            .state(AccessibleState {
                focusable: true,
                ..Default::default()
            })
            .tab_stop(true),
        );
        if let Some(error) = self.history_limit_error {
            nodes.push(AccessibilityNode::new(
                "prefs-history-limit-validation",
                AccessibleRole::Alert,
                error,
            ));
        }
        nodes.push(
            AccessibilityNode::new(
                "prefs-history-days",
                AccessibleRole::ComboBox,
                "Keep saved transcripts for",
            )
            .state(AccessibleState {
                focusable: true,
                expanded: Some(self.history_days_open),
                ..Default::default()
            })
            .tab_stop(true),
        );
        let can_clear_history = self.history_entry_count > 0 && self.on_clear_history.is_some();
        nodes.push(
            AccessibilityNode::new(
                "prefs-clear-history",
                AccessibleRole::Button,
                "Clear history",
            )
            .state(AccessibleState {
                focusable: can_clear_history,
                disabled: !can_clear_history,
                ..Default::default()
            })
            .tab_stop(can_clear_history),
        );

        push_capability_toggle_node(
            &mut nodes,
            "prefs-launch-at-login",
            "Launch Voxa at login",
            self.preferences.launch_at_login,
            self.capabilities.launch_at_login,
        );
        push_capability_toggle_node(
            &mut nodes,
            "prefs-pause-media",
            "Pause media while recording",
            self.preferences.pause_media,
            self.capabilities.media_pause,
        );
        push_capability_toggle_node(
            &mut nodes,
            "prefs-duck-playback",
            "Reduce playback volume while recording",
            self.preferences.duck_playback,
            self.capabilities.playback_volume,
        );
        if let Some(explanation) = self.capabilities.automatic_paste.explanation() {
            nodes.push(AccessibilityNode::new(
                "prefs-automatic-paste-availability",
                AccessibleRole::Status,
                explanation,
            ));
        }

        nodes
    }
}

fn push_capability_toggle_node(
    nodes: &mut Vec<AccessibilityNode>,
    id: &'static str,
    label: &'static str,
    checked: bool,
    availability: CapabilityAvailability,
) {
    let available = availability.is_available();
    let mut node = AccessibilityNode::new(id, AccessibleRole::Switch, label)
        .state(AccessibleState {
            focusable: available,
            disabled: !available,
            checked: Some(checked),
            ..Default::default()
        })
        .tab_stop(available);
    if let Some(explanation) = availability.explanation() {
        node = node.description(explanation.clone());
        nodes.push(node);
        nodes.push(AccessibilityNode::new(
            format!("{id}-availability"),
            AccessibleRole::Status,
            explanation,
        ));
    } else {
        nodes.push(node);
    }
}

fn section_card(theme: Theme, id: &'static str, title: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .flex()
        .flex_col()
        .gap(px(theme.spacing.sm))
        .p(px(theme.spacing.md))
        .rounded(px(theme.radii.panel))
        .border_1()
        .border_color(theme.palette.border)
        .bg(theme.palette.surface)
        .child(
            div()
                .text_token(theme.typography.heading)
                .text_color(theme.palette.text_primary)
                .child(title),
        )
}

impl Render for GeneralPreferencesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let notifications: Vec<_> = self.notifications.items().to_vec();

        let appearance_select =
            Select::new(theme, "prefs-appearance", self.appearance_focus.clone())
                .label("Appearance")
                .options(appearance_labels())
                .selected(Some(self.preferences.appearance.index()))
                .expanded(self.appearance_open)
                .on_toggle(cx.listener(|this, _, _, cx| {
                    this.appearance_open = !this.appearance_open;
                    this.idle_unload_open = false;
                    this.history_days_open = false;
                    cx.notify();
                }))
                .on_select(cx.listener(|this, click: &SelectOptionClick, window, cx| {
                    this.appearance_open = false;
                    if let Some(choice) = AppearancePreference::from_index(click.index) {
                        let mut candidate = this.preferences.clone();
                        candidate.appearance = choice;
                        this.persist_update(candidate, window, cx);
                    }
                }));

        let sounds_toggle = Toggle::new(
            theme,
            "prefs-sounds",
            "Play sounds when recording starts and stops",
            self.preferences.sounds,
            self.sounds_focus.clone(),
        )
        .on_click(cx.listener(|this, _, window, cx| {
            this.last_focus = this.sounds_focus.clone();
            let mut candidate = this.preferences.clone();
            candidate.sounds = !candidate.sounds;
            this.persist_update(candidate, window, cx);
        }));

        let live_toggle = Toggle::new(
            theme,
            "prefs-live-transcription",
            "Show live provisional transcript",
            self.preferences.live_transcription,
            self.live_transcription_focus.clone(),
        )
        .on_click(cx.listener(|this, _, window, cx| {
            this.last_focus = this.live_transcription_focus.clone();
            let mut candidate = this.preferences.clone();
            candidate.live_transcription = !candidate.live_transcription;
            this.persist_update(candidate, window, cx);
        }));

        let idle_unload_select =
            Select::new(theme, "prefs-idle-unload", self.idle_unload_focus.clone())
                .label("Unload idle speech model")
                .options(idle_unload_labels())
                .selected(Some(self.preferences.idle_unload_index()))
                .expanded(self.idle_unload_open)
                .on_toggle(cx.listener(|this, _, _, cx| {
                    this.idle_unload_open = !this.idle_unload_open;
                    this.appearance_open = false;
                    this.history_days_open = false;
                    cx.notify();
                }))
                .on_select(cx.listener(|this, click: &SelectOptionClick, window, cx| {
                    this.idle_unload_open = false;
                    if let Some(&minutes) = IDLE_UNLOAD_OPTIONS.get(click.index) {
                        let mut candidate = this.preferences.clone();
                        candidate.idle_unload_minutes = minutes;
                        this.persist_update(candidate, window, cx);
                    }
                }));

        let save_history_toggle = Toggle::new(
            theme,
            "prefs-save-history",
            "Save transcripts locally",
            self.preferences.save_history,
            self.save_history_focus.clone(),
        )
        .on_click(cx.listener(|this, _, window, cx| {
            this.last_focus = this.save_history_focus.clone();
            let mut candidate = this.preferences.clone();
            candidate.save_history = !candidate.save_history;
            this.persist_update(candidate, window, cx);
        }));

        let save_raw_toggle = Toggle::new(
            theme,
            "prefs-save-raw",
            "Include raw speech text",
            self.preferences.save_raw,
            self.save_raw_focus.clone(),
        )
        .on_click(cx.listener(|this, _, window, cx| {
            this.last_focus = this.save_raw_focus.clone();
            let mut candidate = this.preferences.clone();
            candidate.save_raw = !candidate.save_raw;
            this.persist_update(candidate, window, cx);
        }));

        let history_limit_input = TextField::new(
            theme,
            "prefs-history-limit",
            self.history_limit_field.clone(),
            self.history_limit_focus.clone(),
        )
        .label("Max saved transcripts (10–250)")
        .placeholder("50")
        .invalid(self.history_limit_error.is_some())
        .on_change(cx.listener(|this, next: &TextFieldState, _, cx| {
            this.history_limit_field = next.clone();
            this.history_limit_error = GeneralPreferences::parse_history_limit(next.value())
                .err()
                .map(ValidationIssue::message);
            cx.notify();
        }));

        let apply_limit_button = Button::new(
            theme,
            "prefs-apply-history-limit",
            "Apply limit",
            self.apply_history_limit_focus.clone(),
        )
        .variant(ButtonVariant::Secondary)
        .compact(true)
        .on_click(cx.listener(|this, _, window, cx| {
            this.apply_history_limit(window, cx);
        }));

        let history_days_select =
            Select::new(theme, "prefs-history-days", self.history_days_focus.clone())
                .label("Keep saved transcripts for")
                .options(history_days_labels())
                .selected(Some(self.preferences.history_days_index()))
                .expanded(self.history_days_open)
                .on_toggle(cx.listener(|this, _, _, cx| {
                    this.history_days_open = !this.history_days_open;
                    this.appearance_open = false;
                    this.idle_unload_open = false;
                    cx.notify();
                }))
                .on_select(cx.listener(|this, click: &SelectOptionClick, window, cx| {
                    this.history_days_open = false;
                    if let Some(&days) = HISTORY_DAYS_OPTIONS.get(click.index) {
                        let mut candidate = this.preferences.clone();
                        candidate.history_days = days;
                        this.persist_update(candidate, window, cx);
                    }
                }));

        let launch_available = self.capabilities.launch_at_login.is_available();
        let mut launch_toggle = Toggle::new(
            theme,
            "prefs-launch-at-login",
            "Launch Voxa at login",
            self.preferences.launch_at_login,
            self.launch_at_login_focus.clone(),
        )
        .disabled(!launch_available);
        if let Some(explanation) = self.capabilities.launch_at_login.explanation() {
            launch_toggle = launch_toggle.accessible_description(explanation);
        }
        if launch_available {
            launch_toggle = launch_toggle.on_click(cx.listener(|this, _, window, cx| {
                let enabled = !this.preferences.launch_at_login;
                if let Some(listener) = this.on_launch_at_login_change.clone() {
                    match listener(enabled, window, cx) {
                        Ok(()) => {
                            // Re-read the platform state so store and UI match
                            // what the OS actually applied.
                            let mut candidate = this.preferences.clone();
                            candidate.launch_at_login = enabled;
                            this.persist_update(candidate, window, cx);
                        }
                        Err(reason) => {
                            this.notifications
                                .push_failure(ServiceFailure::OperationFailed {
                                    code: "launch_at_login_failed",
                                    title: "Could not update login registration",
                                    message: crate::startup::login_failure_note(reason),
                                    retry: None,
                                });
                            cx.notify();
                        }
                    }
                } else {
                    let mut candidate = this.preferences.clone();
                    candidate.launch_at_login = enabled;
                    this.persist_update(candidate, window, cx);
                }
            }));
        }

        let media_pause_available = self.capabilities.media_pause.is_available();
        let mut pause_media_toggle = Toggle::new(
            theme,
            "prefs-pause-media",
            "Pause media while recording",
            self.preferences.pause_media,
            self.pause_media_focus.clone(),
        )
        .disabled(!media_pause_available);
        if let Some(explanation) = self.capabilities.media_pause.explanation() {
            pause_media_toggle = pause_media_toggle.accessible_description(explanation);
        }
        if media_pause_available {
            pause_media_toggle = pause_media_toggle.on_click(cx.listener(|this, _, window, cx| {
                let mut candidate = this.preferences.clone();
                candidate.pause_media = !candidate.pause_media;
                this.persist_update(candidate, window, cx);
            }));
        }

        let duck_available = self.capabilities.playback_volume.is_available();
        let mut duck_playback_toggle = Toggle::new(
            theme,
            "prefs-duck-playback",
            "Reduce playback volume while recording",
            self.preferences.duck_playback,
            self.duck_playback_focus.clone(),
        )
        .disabled(!duck_available);
        if let Some(explanation) = self.capabilities.playback_volume.explanation() {
            duck_playback_toggle = duck_playback_toggle.accessible_description(explanation);
        }
        if duck_available {
            duck_playback_toggle =
                duck_playback_toggle.on_click(cx.listener(|this, _, window, cx| {
                    let mut candidate = this.preferences.clone();
                    candidate.duck_playback = !candidate.duck_playback;
                    this.persist_update(candidate, window, cx);
                }));
        }

        let general_card = section_card(theme, "prefs-section-general", "General & dictation")
            .child(appearance_select)
            .child(sounds_toggle)
            .child(live_toggle)
            .child(idle_unload_select);

        let can_clear_history = self.history_entry_count > 0 && self.on_clear_history.is_some();
        let on_clear_history = self.on_clear_history.clone();
        let clear_history_button = Button::new(
            theme,
            "prefs-clear-history",
            "Clear history",
            self.clear_history_focus.clone(),
        )
        .variant(ButtonVariant::Destructive)
        .compact(true)
        .disabled(!can_clear_history)
        .on_click(move |_, window, cx| {
            if let Some(callback) = &on_clear_history {
                callback(window, cx);
            }
        });

        let history_card = section_card(theme, "prefs-section-history", "Dictation history")
            .child(save_history_toggle)
            .child(save_raw_toggle)
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(theme.spacing.sm))
                    .child(div().flex_1().child(history_limit_input))
                    .child(apply_limit_button),
            )
            .when_some(self.history_limit_error, |card, error| {
                card.child(ValidationMessage::error(
                    theme,
                    "prefs-history-limit-validation",
                    error,
                ))
            })
            .child(history_days_select)
            .child(div().flex().child(clear_history_button))
            .child(ValidationMessage::hint(
                theme,
                "prefs-history-hint",
                "Turning saving off keeps existing entries until expiry.",
            ));

        let system_card = section_card(theme, "prefs-section-system", "System & playback")
            .child(launch_toggle)
            .when_some(
                self.capabilities.launch_at_login.explanation(),
                |card, explanation| {
                    card.child(ValidationMessage::hint(
                        theme,
                        "prefs-launch-at-login-availability",
                        explanation,
                    ))
                },
            )
            .child(pause_media_toggle)
            .when_some(
                self.capabilities.media_pause.explanation(),
                |card, explanation| {
                    card.child(ValidationMessage::hint(
                        theme,
                        "prefs-pause-media-availability",
                        explanation,
                    ))
                },
            )
            .child(duck_playback_toggle)
            .when_some(
                self.capabilities.playback_volume.explanation(),
                |card, explanation| {
                    card.child(ValidationMessage::hint(
                        theme,
                        "prefs-duck-playback-availability",
                        explanation,
                    ))
                },
            )
            .when_some(
                self.capabilities.automatic_paste.explanation(),
                |card, explanation| {
                    card.child(ValidationMessage::hint(
                        theme,
                        "prefs-automatic-paste-availability",
                        explanation,
                    ))
                },
            );

        div()
            .id("voxa-general-preferences")
            .debug_selector(|| "voxa-general-preferences".to_owned())
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .gap(px(theme.spacing.md))
            .overflow_y_scroll()
            .children(notifications.into_iter().map(|item| {
                let id = item.id();
                let banner_id = format!("prefs-notification-{}", id.get());
                NotificationBanner::new(theme, banner_id, item).on_dismiss(cx.listener(
                    move |this, _, window, cx| {
                        this.notifications.dismiss(id);
                        this.last_focus.focus(window);
                        cx.notify();
                    },
                ))
            }))
            .when_some(self.status_note, |root, note| {
                root.child(
                    div()
                        .id("prefs-status-note")
                        .debug_selector(|| "prefs-status-note".to_owned())
                        .text_token(theme.typography.caption)
                        .text_color(theme.palette.text_secondary)
                        .child(note),
                )
            })
            .child(general_card)
            .child(history_card)
            .child(system_card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::AppOwner;
    use gpui::{
        Bounds, Point, Size, TestAppContext, VisualTestContext, WindowBounds, WindowOptions,
    };

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "voxa-gpui-prefs-test-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn file(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn open_preferences_view(
        cx: &mut TestAppContext,
        store: PreferencesStore,
        capabilities: GeneralCapabilities,
    ) -> (
        AppOwner,
        gpui::Entity<GeneralPreferencesView>,
        VisualTestContext,
    ) {
        let (owner, bridge) = AppOwner::create();
        let bounds = Bounds::new(Point::default(), Size::new(px(740.), px(960.)));
        let handle = cx
            .update(|cx| {
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        ..Default::default()
                    },
                    |window, cx| {
                        let theme = Theme::for_window(window);
                        cx.new(|cx| {
                            GeneralPreferencesView::new(
                                store,
                                capabilities,
                                theme,
                                bridge,
                                window,
                                cx,
                            )
                        })
                    },
                )
            })
            .expect("preferences window opens");
        let view = handle.root(cx).expect("preferences view root");
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        (owner, view, visual)
    }

    #[test]
    fn store_loads_missing_file_as_defaults_and_persists_round_trip() {
        let dir = TempDir::new("roundtrip");
        let path = dir.file(PREFERENCES_FILENAME);
        let store = PreferencesStore::file(&path);

        assert_eq!(
            store.load(),
            Ok(LoadOutcome::NotFound(GeneralPreferences::default()))
        );
        assert!(!path.exists());

        let updated = GeneralPreferences {
            appearance: AppearancePreference::Dark,
            sounds: true,
            live_transcription: true,
            idle_unload_minutes: Some(5),
            save_history: true,
            save_raw: true,
            history_limit: 120,
            history_days: 30,
            launch_at_login: true,
            pause_media: true,
            duck_playback: true,
        };
        store.save(&updated).expect("save valid preferences");
        assert!(path.exists());

        let reopened = PreferencesStore::file(&path);
        assert_eq!(reopened.load(), Ok(LoadOutcome::Loaded(updated)));
    }

    #[test]
    fn store_rejects_invalid_values_and_corrupt_json_without_overwriting() {
        let dir = TempDir::new("validation");
        let path = dir.file(PREFERENCES_FILENAME);
        let store = PreferencesStore::file(&path);

        let initial = GeneralPreferences {
            sounds: true,
            history_limit: 100,
            ..Default::default()
        };
        store.save(&initial).expect("initial save");

        let invalid_limit = GeneralPreferences {
            history_limit: 5,
            ..initial.clone()
        };
        assert_eq!(
            store.save(&invalid_limit),
            Err(PreferencesError::Validation(ValidationIssue::HistoryLimit))
        );

        let invalid_idle = GeneralPreferences {
            idle_unload_minutes: Some(7),
            ..initial.clone()
        };
        assert_eq!(
            store.save(&invalid_idle),
            Err(PreferencesError::Validation(ValidationIssue::IdleUnload))
        );

        let invalid_days = GeneralPreferences {
            history_days: 14,
            ..initial.clone()
        };
        assert_eq!(
            store.save(&invalid_days),
            Err(PreferencesError::Validation(ValidationIssue::HistoryDays))
        );

        // Disk still holds the previous valid preferences.
        assert_eq!(store.load(), Ok(LoadOutcome::Loaded(initial)));

        // Unsupported version and malformed JSON fail cleanly.
        let version_path = dir.file("future-version.json");
        fs::write(&version_path, "{\"version\": 99, \"sounds\": true}").unwrap();
        assert_eq!(
            PreferencesStore::file(&version_path).load(),
            Err(PreferencesError::UnsupportedVersion)
        );

        let corrupt_path = dir.file("corrupt.json");
        fs::write(&corrupt_path, "{not valid json").unwrap();
        assert_eq!(
            PreferencesStore::file(&corrupt_path).load(),
            Err(PreferencesError::InvalidFormat)
        );
    }

    #[gpui::test]
    fn view_loads_existing_preferences_persists_changes_and_survives_restart(
        cx: &mut TestAppContext,
    ) {
        let dir = TempDir::new("restart");
        let path = dir.file(PREFERENCES_FILENAME);
        let seed = GeneralPreferences {
            appearance: AppearancePreference::Light,
            sounds: false,
            live_transcription: false,
            idle_unload_minutes: Some(1),
            save_history: false,
            save_raw: false,
            history_limit: 50,
            history_days: 7,
            launch_at_login: false,
            pause_media: false,
            duck_playback: false,
        };
        PreferencesStore::file(&path)
            .save(&seed)
            .expect("seed preferences on disk");

        // First session: load existing preferences, modify settings via UI controls.
        let (mut owner1, view1, mut visual1) = open_preferences_view(
            cx,
            PreferencesStore::file(&path),
            GeneralCapabilities::all_available(),
        );
        // Initial load syncs non-default idle_unload_minutes (Some(1)) to core.
        assert_eq!(owner1.dispatch_next().unwrap(), Ok(()));

        visual1.update(|_, cx| {
            assert_eq!(view1.read(cx).preferences(), &seed);
        });

        let sounds_center = visual1.debug_bounds("prefs-sounds").unwrap().center();
        visual1.simulate_click(sounds_center, Default::default());
        let live_center = visual1
            .debug_bounds("prefs-live-transcription")
            .unwrap()
            .center();
        visual1.simulate_click(live_center, Default::default());
        assert_eq!(owner1.dispatch_next().unwrap(), Ok(()));

        let history_center = visual1.debug_bounds("prefs-save-history").unwrap().center();
        visual1.simulate_click(history_center, Default::default());
        let pause_center = visual1.debug_bounds("prefs-pause-media").unwrap().center();
        visual1.simulate_click(pause_center, Default::default());

        // Edit history limit to a valid value and apply it.
        let limit_center = visual1
            .debug_bounds("prefs-history-limit")
            .unwrap()
            .center();
        visual1.simulate_click(limit_center, Default::default());
        visual1.simulate_keystrokes("backspace backspace 1 2 5");
        let apply_center = visual1
            .debug_bounds("prefs-apply-history-limit")
            .unwrap()
            .center();
        visual1.simulate_click(apply_center, Default::default());

        visual1.update(|_, cx| {
            let prefs = view1.read(cx).preferences();
            assert!(prefs.sounds);
            assert!(prefs.live_transcription);
            assert!(prefs.save_history);
            assert!(prefs.pause_media);
            assert_eq!(prefs.history_limit, 125);
            assert!(view1.read(cx).history_limit_error().is_none());
        });

        // Simulate full restart by opening a brand-new view against the same file.
        drop(owner1);
        let (_owner2, view2, mut visual2) = open_preferences_view(
            cx,
            PreferencesStore::file(&path),
            GeneralCapabilities::all_available(),
        );
        visual2.update(|_, cx| {
            let prefs = view2.read(cx).preferences();
            assert_eq!(prefs.appearance, AppearancePreference::Light);
            assert!(prefs.sounds);
            assert!(prefs.live_transcription);
            assert_eq!(prefs.idle_unload_minutes, Some(1));
            assert!(prefs.save_history);
            assert_eq!(prefs.history_limit, 125);
            assert_eq!(prefs.history_days, 7);
            assert!(prefs.pause_media);
        });
    }

    #[gpui::test]
    fn invalid_history_limit_shows_inline_validation_and_preserves_disk_state(
        cx: &mut TestAppContext,
    ) {
        let dir = TempDir::new("inline-validation");
        let path = dir.file(PREFERENCES_FILENAME);
        let seed = GeneralPreferences {
            history_limit: 75,
            ..Default::default()
        };
        PreferencesStore::file(&path).save(&seed).unwrap();

        let (_owner, view, mut visual) = open_preferences_view(
            cx,
            PreferencesStore::file(&path),
            GeneralCapabilities::prototype_default(),
        );

        let limit_center = visual.debug_bounds("prefs-history-limit").unwrap().center();
        visual.simulate_click(limit_center, Default::default());
        visual.simulate_keystrokes("backspace backspace 9 9 9");
        let apply_center = visual
            .debug_bounds("prefs-apply-history-limit")
            .unwrap()
            .center();
        visual.simulate_click(apply_center, Default::default());

        visual.update(|_, cx| {
            let prefs_view = view.read(cx);
            assert_eq!(
                prefs_view.history_limit_error(),
                Some(ValidationIssue::HistoryLimit.message())
            );
            assert_eq!(prefs_view.preferences().history_limit, 75);
            let nodes = prefs_view.accessible_nodes();
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            let field = nodes
                .iter()
                .find(|n| n.id == "prefs-history-limit")
                .unwrap();
            assert!(field.state.invalid);
            assert!(nodes.iter().any(
                |n| n.id == "prefs-history-limit-validation" && n.role == AccessibleRole::Alert
            ));
        });

        // Disk still contains the previously valid value (75).
        assert_eq!(
            PreferencesStore::file(&path).load(),
            Ok(LoadOutcome::Loaded(seed))
        );
    }

    #[gpui::test]
    fn unsupported_controls_stay_disabled_and_explain_availability(cx: &mut TestAppContext) {
        let dir = TempDir::new("unsupported");
        let path = dir.file(PREFERENCES_FILENAME);
        let capabilities = GeneralCapabilities {
            launch_at_login: CapabilityAvailability::Unsupported {
                reason: "Launch at login is unsupported on this desktop.",
                fallback: "Start Voxa manually after signing in.",
            },
            media_pause: CapabilityAvailability::Unsupported {
                reason: "Media pause is unavailable on this desktop.",
                fallback: "Pause playback manually before recording.",
            },
            playback_volume: CapabilityAvailability::Unavailable {
                reason: "Playback ducking is unavailable for this output device.",
                fallback: "Adjust output volume manually.",
            },
            automatic_paste: CapabilityAvailability::Unavailable {
                reason: "Automatic paste requires Accessibility permission.",
                fallback: "Copy-only fallback remains available.",
            },
        };

        let (_owner, view, mut visual) =
            open_preferences_view(cx, PreferencesStore::file(&path), capabilities);

        // Clicking disabled controls must not toggle or persist them.
        for id in [
            "prefs-launch-at-login",
            "prefs-pause-media",
            "prefs-duck-playback",
        ] {
            let center = visual.debug_bounds(id).unwrap().center();
            visual.simulate_click(center, Default::default());
        }

        visual.update(|_, cx| {
            let prefs_view = view.read(cx);
            assert!(!prefs_view.preferences().launch_at_login);
            assert!(!prefs_view.preferences().pause_media);
            assert!(!prefs_view.preferences().duck_playback);

            let nodes = prefs_view.accessible_nodes();
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            for id in [
                "prefs-launch-at-login",
                "prefs-pause-media",
                "prefs-duck-playback",
            ] {
                let node = nodes.iter().find(|n| n.id == id).unwrap();
                assert!(node.state.disabled, "{id} should be disabled");
                assert!(!node.tab_stop, "{id} must not be a tab stop");
                assert!(
                    node.description.is_some(),
                    "{id} should carry an availability explanation"
                );
            }
            assert!(nodes.iter().any(|n| {
                n.id == "prefs-launch-at-login-availability"
                    && n.role == AccessibleRole::Status
                    && n.name.contains("Start Voxa manually")
            }));
            assert!(nodes.iter().any(|n| {
                n.id == "prefs-pause-media-availability"
                    && n.role == AccessibleRole::Status
                    && n.name.contains("Pause playback manually")
            }));
            assert!(nodes.iter().any(|n| {
                n.id == "prefs-automatic-paste-availability"
                    && n.role == AccessibleRole::Status
                    && n.name.contains("Copy-only fallback")
            }));
        });
    }

    #[gpui::test]
    fn corrupt_file_surfaces_redacted_notification_without_leaking_path(cx: &mut TestAppContext) {
        let dir = TempDir::new("secret-user-folder");
        let path = dir.file(PREFERENCES_FILENAME);
        fs::write(&path, "{broken json with secret-transcript-text").unwrap();

        let (_owner, view, mut visual) = open_preferences_view(
            cx,
            PreferencesStore::file(&path),
            GeneralCapabilities::prototype_default(),
        );

        visual.update(|_, cx| {
            let prefs_view = view.read(cx);
            assert_eq!(prefs_view.notifications().len(), 1);
            let summary = prefs_view.notifications().diagnostic_summary();
            assert!(summary.contains("preferences_invalid_format"));
            assert!(!summary.contains("secret-user-folder"));
            assert!(!summary.contains("secret-transcript-text"));
        });
    }

    #[cfg(unix)]
    #[test]
    fn store_rejects_symlink_paths_for_read_and_write() {
        let dir = TempDir::new("symlink");
        let target = dir.file("real.json");
        let link = dir.file("link.json");
        fs::write(
            &target,
            serialize_preferences(&GeneralPreferences::default()),
        )
        .unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let store = PreferencesStore::file(&link);
        assert_eq!(store.load(), Err(PreferencesError::UnsafePath));
        assert_eq!(
            store.save(&GeneralPreferences::default()),
            Err(PreferencesError::UnsafePath)
        );
    }
    #[gpui::test]
    fn explicit_login_toggle_requires_platform_success_twice_and_persists(cx: &mut TestAppContext) {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering as AtomicOrdering},
        };

        let dir = TempDir::new("login");
        let path = dir.file(PREFERENCES_FILENAME);
        let state = Arc::new(AtomicBool::new(false));
        let failures = Arc::new(AtomicBool::new(false));
        let state_writer = Arc::clone(&state);
        let failure_flag = Arc::clone(&failures);

        let (owner, view, mut visual) = open_preferences_view(
            cx,
            PreferencesStore::file(&path),
            GeneralCapabilities::all_available(),
        );
        view.update(cx, |prefs, _| {
            prefs.set_on_launch_at_login_change(move |enabled, _, _| {
                if failure_flag.load(AtomicOrdering::SeqCst) {
                    return Err(voxa_platform::Unavailable::Unsupported);
                }
                state_writer.store(enabled, AtomicOrdering::SeqCst);
                Ok(())
            });
        });
        let _ = owner;

        // Toggle on twice: persisted state follows the platform result.
        let login_center = visual
            .debug_bounds("prefs-launch-at-login")
            .expect("login toggle")
            .center();
        visual.simulate_click(login_center, Default::default());
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        visual.update(|_, cx| {
            assert!(view.read(cx).preferences().launch_at_login);
            assert!(state.load(AtomicOrdering::SeqCst));
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let login_center = visual
            .debug_bounds("prefs-launch-at-login")
            .expect("login toggle")
            .center();
        visual.simulate_click(login_center, Default::default());
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        visual.update(|_, cx| {
            assert!(!view.read(cx).preferences().launch_at_login);
            assert!(!state.load(AtomicOrdering::SeqCst));
        });
        assert_eq!(
            PreferencesStore::file(&path).load().unwrap(),
            LoadOutcome::Loaded(GeneralPreferences {
                launch_at_login: false,
                ..Default::default()
            })
        );

        // Explicit platform failure must not flip persisted state or UI.
        failures.store(true, AtomicOrdering::SeqCst);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let login_center = visual
            .debug_bounds("prefs-launch-at-login")
            .expect("login toggle")
            .center();
        visual.simulate_click(login_center, Default::default());
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        visual.update(|_, cx| {
            let prefs = view.read(cx);
            assert!(!prefs.preferences().launch_at_login);
            assert!(
                prefs
                    .notifications()
                    .items()
                    .iter()
                    .any(|item| { item.title() == "Could not update login registration" })
            );
        });
        assert_eq!(
            PreferencesStore::file(&path).load().unwrap(),
            LoadOutcome::Loaded(GeneralPreferences {
                launch_at_login: false,
                ..Default::default()
            })
        );
    }

    #[gpui::test]
    fn os_login_state_syncs_into_preferences_without_overwriting_errors(cx: &mut TestAppContext) {
        let dir = TempDir::new("login-sync");
        let path = dir.file(PREFERENCES_FILENAME);
        let (_owner, view, _visual) = open_preferences_view(
            cx,
            PreferencesStore::file(&path),
            GeneralCapabilities::all_available(),
        );
        view.update(cx, |prefs, cx| prefs.set_launch_at_login_enabled(true, cx));
        view.update(cx, |prefs, _| {
            assert!(prefs.preferences().launch_at_login);
        });
        assert_eq!(
            PreferencesStore::file(&path).load().unwrap(),
            LoadOutcome::Loaded(GeneralPreferences {
                launch_at_login: true,
                ..Default::default()
            })
        );
    }
}
