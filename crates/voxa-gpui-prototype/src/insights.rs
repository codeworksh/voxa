//! Insights view with local activity totals, timing aggregates and privacy-safe
//! diagnostic status.
//!
//! Statistics contain only counts and timings. They never require saved
//! transcripts and continue to work while dictation history is disabled.
//! Diagnostics show allowlisted codes, messages, session numbers and repeat
//! counts projected from [`ServiceFailure`] and the core snapshot—never
//! transcripts, audio, clipboard contents, paths or free-form errors.

// Surface consumed incrementally by the dashboard.
#![allow(dead_code)]

use crate::{
    a11y::{AccessibilityNode, AccessibleRole, AccessibleState},
    bridge::{AppBridge, BridgeSubscription, SnapshotUpdate},
    controls::{Button, ButtonVariant, ValidationMessage},
    feedback::{
        DialogState, ModalDialog, NotificationCenter, NotificationSeverity, ServiceFailure,
    },
    home::ActivityTotals,
    theme::{StyledText, Theme},
};
use gpui::{App, Context, FocusHandle, Render, SharedString, Window, div, prelude::*, px};
use std::{
    cell::RefCell,
    fs,
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};
use voxa_core::{ModelSelection, RecordingState, WorkerReadiness, snapshot::UiSnapshot};

pub const STATISTICS_SCHEMA_VERSION: u32 = 1;
const STATISTICS_FILENAME: &str = "insights-statistics-v1.json";
pub const MAX_RECENT_DIAGNOSTICS: usize = 4;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Local usage and timing aggregates. Contains no transcript or audio text.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UsageStatistics {
    pub activity: ActivityTotals,
    pub timed_count: u64,
    pub decode_total_seconds: f64,
    pub cleanup_total_seconds: f64,
}

impl UsageStatistics {
    fn sanitize_seconds(value: f64) -> f64 {
        if value.is_finite() && value > 0.0 {
            value
        } else {
            0.0
        }
    }

    pub fn record_dictation(&mut self, words: u64, duration_seconds: f64) {
        self.activity
            .record_dictation(words, Self::sanitize_seconds(duration_seconds));
    }

    /// Record one timed dictation. Non-finite or negative timings are ignored
    /// rather than corrupting the averages.
    pub fn record_timing(&mut self, finalization_seconds: f64, cleanup_seconds: f64) {
        if !finalization_seconds.is_finite()
            || !cleanup_seconds.is_finite()
            || finalization_seconds < 0.0
            || cleanup_seconds < 0.0
        {
            return;
        }
        self.timed_count = self.timed_count.saturating_add(1);
        self.decode_total_seconds =
            Self::sanitize_seconds(self.decode_total_seconds + finalization_seconds);
        self.cleanup_total_seconds =
            Self::sanitize_seconds(self.cleanup_total_seconds + cleanup_seconds);
    }

    pub fn record_session(
        &mut self,
        words: u64,
        duration_seconds: f64,
        finalization_seconds: Option<f64>,
        cleanup_seconds: Option<f64>,
    ) {
        self.record_dictation(words, duration_seconds);
        if let (Some(finalization), Some(cleanup)) = (finalization_seconds, cleanup_seconds) {
            self.record_timing(finalization, cleanup);
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn is_empty(&self) -> bool {
        self.activity.is_empty() && self.timed_count == 0
    }

    pub fn has_activity(&self) -> bool {
        !self.activity.is_empty()
    }

    pub fn has_timing(&self) -> bool {
        self.timed_count > 0
    }

    pub fn average_finalization_ms(&self) -> Option<u64> {
        self.timed_count
            .checked_sub(1)
            .map(|_| self.average_ms(self.decode_total_seconds))
    }

    pub fn average_cleanup_ms(&self) -> Option<u64> {
        self.timed_count
            .checked_sub(1)
            .map(|_| self.average_ms(self.cleanup_total_seconds))
    }

    pub fn average_total_ms(&self) -> Option<u64> {
        self.timed_count
            .checked_sub(1)
            .map(|_| self.average_ms(self.decode_total_seconds + self.cleanup_total_seconds))
    }

    fn average_ms(&self, total_seconds: f64) -> u64 {
        if self.timed_count == 0 || !total_seconds.is_finite() || total_seconds <= 0.0 {
            return 0;
        }
        let average = (total_seconds / self.timed_count as f64) * 1000.0;
        if average.is_finite() && average >= 0.0 {
            average.round().min(u64::MAX as f64) as u64
        } else {
            0
        }
    }

    pub fn timing_summary(&self) -> String {
        match (
            self.average_finalization_ms(),
            self.average_cleanup_ms(),
            self.average_total_ms(),
        ) {
            (Some(finalization), Some(cleanup), Some(total)) => {
                format!("Finalization {finalization} ms · Cleanup {cleanup} ms · Total {total} ms")
            }
            _ => "Timing starts with your next completed dictation.".to_owned(),
        }
    }

    pub fn formatted_words(&self) -> String {
        self.activity.formatted_words()
    }

    pub fn formatted_dictations(&self) -> String {
        self.activity.formatted_dictations()
    }

    pub fn formatted_minutes(&self) -> String {
        self.activity.formatted_minutes()
    }

    pub fn formatted_wpm(&self) -> String {
        self.activity.formatted_wpm()
    }
}

/// Typed, path-free statistics persistence failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatisticsError {
    IoRead,
    IoWrite,
    InvalidFormat,
    UnsupportedVersion,
    UnsafePath,
    InvalidValue,
}

impl StatisticsError {
    pub fn to_service_failure(self) -> ServiceFailure {
        match self {
            Self::IoRead => ServiceFailure::OperationFailed {
                code: "statistics_read_failed",
                title: "Could not load statistics",
                message: "Voxa loaded zeroed statistics instead.",
                retry: None,
            },
            Self::IoWrite => ServiceFailure::OperationFailed {
                code: "statistics_write_failed",
                title: "Could not save statistics",
                message: "Your previous statistics remain on disk. Check folder permissions and try again.",
                retry: None,
            },
            Self::InvalidFormat | Self::InvalidValue => ServiceFailure::OperationFailed {
                code: "statistics_invalid_format",
                title: "Saved statistics are unreadable",
                message: "Voxa loaded zeroed statistics without overwriting the existing file.",
                retry: None,
            },
            Self::UnsupportedVersion => ServiceFailure::OperationFailed {
                code: "statistics_unsupported_version",
                title: "Unsupported statistics version",
                message: "The saved file was written by a newer version. Loaded zeroed statistics without overwriting it.",
                retry: None,
            },
            Self::UnsafePath => ServiceFailure::OperationFailed {
                code: "statistics_unsafe_path",
                title: "Statistics location rejected",
                message: "Refusing to read or write statistics through an unsafe path.",
                retry: None,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum StatisticsLoadOutcome {
    Loaded(UsageStatistics),
    NotFound(UsageStatistics),
}

#[derive(Clone)]
enum StoreBackend {
    File(PathBuf),
    Memory(Rc<RefCell<Option<UsageStatistics>>>),
}

/// Versioned local statistics store with atomic replacement.
#[derive(Clone)]
pub struct StatisticsStore {
    backend: StoreBackend,
}

impl StatisticsStore {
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

    pub fn default_user_store() -> Option<Self> {
        if let Some(override_path) = std::env::var_os("VOXA_STATISTICS_PATH") {
            let path = PathBuf::from(override_path);
            return path.is_absolute().then(|| Self::file(path));
        }
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        if !home.is_absolute() {
            return None;
        }
        Some(Self::file(
            home.join("Library/Application Support/Voxa/settings")
                .join(STATISTICS_FILENAME),
        ))
    }

    pub fn load(&self) -> Result<StatisticsLoadOutcome, StatisticsError> {
        match &self.backend {
            StoreBackend::Memory(cell) => Ok(match *cell.borrow() {
                Some(stats) => StatisticsLoadOutcome::Loaded(stats),
                None => StatisticsLoadOutcome::NotFound(UsageStatistics::default()),
            }),
            StoreBackend::File(path) => load_statistics_file(path),
        }
    }

    pub fn save(&self, stats: &UsageStatistics) -> Result<(), StatisticsError> {
        validate_statistics(stats)?;
        match &self.backend {
            StoreBackend::Memory(cell) => {
                *cell.borrow_mut() = Some(*stats);
                Ok(())
            }
            StoreBackend::File(path) => save_statistics_file(path, stats),
        }
    }
}

fn validate_statistics(stats: &UsageStatistics) -> Result<(), StatisticsError> {
    let values = [
        stats.activity.seconds,
        stats.decode_total_seconds,
        stats.cleanup_total_seconds,
    ];
    if values
        .iter()
        .any(|value| !value.is_finite() || *value < 0.0)
    {
        return Err(StatisticsError::InvalidValue);
    }
    Ok(())
}

fn check_regular_or_missing(path: &Path) -> Result<bool, StatisticsError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_file() {
                return Err(StatisticsError::UnsafePath);
            }
            if metadata.len() > 64 * 1024 {
                return Err(StatisticsError::InvalidFormat);
            }
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(StatisticsError::IoRead),
    }
}

fn load_statistics_file(path: &Path) -> Result<StatisticsLoadOutcome, StatisticsError> {
    if !path.is_absolute() {
        return Err(StatisticsError::UnsafePath);
    }
    if !check_regular_or_missing(path)? {
        return Ok(StatisticsLoadOutcome::NotFound(UsageStatistics::default()));
    }
    let contents = fs::read_to_string(path).map_err(|_| StatisticsError::IoRead)?;
    let stats = parse_statistics(&contents)?;
    Ok(StatisticsLoadOutcome::Loaded(stats))
}

fn ensure_parent(parent: &Path) -> Result<(), StatisticsError> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(parent)
        .map_err(|_| StatisticsError::IoWrite)?;
    let metadata = fs::symlink_metadata(parent).map_err(|_| StatisticsError::IoWrite)?;
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return Err(StatisticsError::UnsafePath);
    }
    Ok(())
}

fn save_statistics_file(path: &Path, stats: &UsageStatistics) -> Result<(), StatisticsError> {
    if !path.is_absolute() {
        return Err(StatisticsError::UnsafePath);
    }
    let Some(parent) = path.parent() else {
        return Err(StatisticsError::UnsafePath);
    };
    ensure_parent(parent)?;
    if let Ok(metadata) = fs::symlink_metadata(path)
        && (metadata.file_type().is_symlink() || !metadata.file_type().is_file())
    {
        return Err(StatisticsError::UnsafePath);
    }
    let payload = serialize_statistics(stats);
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".{STATISTICS_FILENAME}.{}.{seq}.tmp",
        std::process::id()
    ));
    let result = (|| -> Result<(), StatisticsError> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp_path)
            .map_err(|_| StatisticsError::IoWrite)?;
        file.write_all(payload.as_bytes())
            .map_err(|_| StatisticsError::IoWrite)?;
        file.sync_all().map_err(|_| StatisticsError::IoWrite)?;
        drop(file);
        fs::rename(&tmp_path, path).map_err(|_| StatisticsError::IoWrite)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

pub fn serialize_statistics(stats: &UsageStatistics) -> String {
    format!(
        "{{\n  \"version\": {STATISTICS_SCHEMA_VERSION},\n  \"words\": {},\n  \"dictations\": {},\n  \"seconds\": {},\n  \"timed_count\": {},\n  \"decode_total_seconds\": {},\n  \"cleanup_total_seconds\": {}\n}}\n",
        stats.activity.words,
        stats.activity.dictations,
        stats.activity.seconds,
        stats.timed_count,
        stats.decode_total_seconds,
        stats.cleanup_total_seconds,
    )
}

#[derive(Debug, PartialEq)]
enum JsonValue {
    Int(i64),
    Float(f64),
}

struct Scanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&byte) = self.bytes.get(self.pos) {
            if matches!(byte, b' ' | b'\n' | b'\r' | b'\t') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), StatisticsError> {
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(StatisticsError::InvalidFormat)
        }
    }

    fn string(&mut self) -> Result<String, StatisticsError> {
        self.expect(b'"')?;
        let mut out = String::new();
        while let Some(&byte) = self.bytes.get(self.pos) {
            self.pos += 1;
            match byte {
                b'"' => return Ok(out),
                b'\\' => {
                    let Some(&escaped) = self.bytes.get(self.pos) else {
                        return Err(StatisticsError::InvalidFormat);
                    };
                    self.pos += 1;
                    match escaped {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        _ => return Err(StatisticsError::InvalidFormat),
                    }
                }
                b if b < 0x20 => return Err(StatisticsError::InvalidFormat),
                b => out.push(char::from(b)),
            }
        }
        Err(StatisticsError::InvalidFormat)
    }

    fn number(&mut self) -> Result<JsonValue, StatisticsError> {
        self.skip_ws();
        let start = self.pos;
        while let Some(&byte) = self.bytes.get(self.pos) {
            if byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if start == self.pos {
            return Err(StatisticsError::InvalidFormat);
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| StatisticsError::InvalidFormat)?;
        if !raw.contains(['.', 'e', 'E']) {
            raw.parse::<i64>()
                .map(JsonValue::Int)
                .map_err(|_| StatisticsError::InvalidFormat)
        } else {
            raw.parse::<f64>()
                .map(JsonValue::Float)
                .map_err(|_| StatisticsError::InvalidFormat)
        }
    }
}

pub fn parse_statistics(input: &str) -> Result<UsageStatistics, StatisticsError> {
    let mut scanner = Scanner::new(input);
    scanner.expect(b'{')?;
    let mut stats = UsageStatistics::default();
    let mut version = None;
    scanner.skip_ws();
    if scanner.bytes.get(scanner.pos) != Some(&b'}') {
        loop {
            let key = scanner.string()?;
            scanner.expect(b':')?;
            let value = scanner.number()?;
            match key.as_str() {
                "version" => match value {
                    JsonValue::Int(v) => version = Some(v),
                    _ => return Err(StatisticsError::InvalidFormat),
                },
                "words" => match value {
                    JsonValue::Int(v) if v >= 0 => stats.activity.words = v as u64,
                    _ => return Err(StatisticsError::InvalidValue),
                },
                "dictations" => match value {
                    JsonValue::Int(v) if v >= 0 => stats.activity.dictations = v as u64,
                    _ => return Err(StatisticsError::InvalidValue),
                },
                "seconds" => stats.activity.seconds = number_to_nonnegative(value)?,
                "timed_count" => match value {
                    JsonValue::Int(v) if v >= 0 => stats.timed_count = v as u64,
                    _ => return Err(StatisticsError::InvalidValue),
                },
                "decode_total_seconds" => {
                    stats.decode_total_seconds = number_to_nonnegative(value)?
                }
                "cleanup_total_seconds" => {
                    stats.cleanup_total_seconds = number_to_nonnegative(value)?
                }
                _ => {}
            }
            scanner.skip_ws();
            match scanner.bytes.get(scanner.pos) {
                Some(b',') => scanner.pos += 1,
                Some(b'}') => break,
                _ => return Err(StatisticsError::InvalidFormat),
            }
        }
    }
    scanner.expect(b'}')?;
    scanner.skip_ws();
    if scanner.pos != scanner.bytes.len() {
        return Err(StatisticsError::InvalidFormat);
    }
    match version {
        Some(v) if v == i64::from(STATISTICS_SCHEMA_VERSION) => {}
        Some(_) => return Err(StatisticsError::UnsupportedVersion),
        None => return Err(StatisticsError::InvalidFormat),
    }
    validate_statistics(&stats)?;
    Ok(stats)
}

fn number_to_nonnegative(value: JsonValue) -> Result<f64, StatisticsError> {
    let number = match value {
        JsonValue::Int(value) => value as f64,
        JsonValue::Float(value) => value,
    };
    if number.is_finite() && number >= 0.0 {
        Ok(number)
    } else {
        Err(StatisticsError::InvalidValue)
    }
}

/// One bounded, allowlisted diagnostic entry. Never contains transcript, audio,
/// clipboard text, file paths or free-form exception strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiagnosticEntry {
    code: &'static str,
    title: &'static str,
    message: &'static str,
    session: Option<u64>,
    occurrences: usize,
}

impl DiagnosticEntry {
    pub fn from_failure(failure: ServiceFailure) -> Self {
        Self {
            code: failure.code(),
            title: failure.title(),
            message: failure.user_message(),
            session: failure.session().map(|session| session.get()),
            occurrences: 1,
        }
    }

    pub const fn code(self) -> &'static str {
        self.code
    }

    pub const fn title(self) -> &'static str {
        self.title
    }

    pub const fn message(self) -> &'static str {
        self.message
    }

    pub const fn session(self) -> Option<u64> {
        self.session
    }

    pub const fn occurrences(self) -> usize {
        self.occurrences
    }

    pub fn diagnostic_line(self) -> String {
        match self.session {
            Some(session) => format!("failure code={} session={session}", self.code),
            None => format!("failure code={}", self.code),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiagnosticsConnection {
    #[default]
    Connecting,
    Connected,
    Disconnected,
}

impl DiagnosticsConnection {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting…",
            Self::Connected => "Connected",
            Self::Disconnected => "Disconnected",
        }
    }
}

fn recording_label(recording: RecordingState) -> String {
    match recording {
        RecordingState::Idle => "Idle".to_owned(),
        RecordingState::Recording { session } => format!("Recording #{}", session.get()),
        RecordingState::Finalizing { session } => format!("Finalizing #{}", session.get()),
        RecordingState::Inferring { session } => format!("Inferring #{}", session.get()),
        RecordingState::Delivering { session } => format!("Delivering #{}", session.get()),
    }
}

fn worker_label(worker: WorkerReadiness) -> &'static str {
    match worker {
        WorkerReadiness::NotStarted => "Worker not started",
        WorkerReadiness::Starting => "Worker starting",
        WorkerReadiness::Ready => "Worker ready",
        WorkerReadiness::Unavailable => "Worker unavailable",
    }
}

fn model_label(model: ModelSelection) -> &'static str {
    match model {
        ModelSelection::ParakeetUnifiedEnglish => "Parakeet English",
        ModelSelection::WhisperBase => "Whisper Base",
        ModelSelection::WhisperSmall => "Whisper Small",
        ModelSelection::Custom => "Custom",
    }
}

type StatisticsChangeListener = Rc<dyn Fn(UsageStatistics, &mut Window, &mut App)>;
type ResetListener = Rc<dyn Fn(&mut Window, &mut App)>;

/// GPUI view for Insights statistics and diagnostic status.
pub struct InsightsView {
    theme: Theme,
    store: StatisticsStore,
    statistics: UsageStatistics,
    history_enabled: bool,
    connection: DiagnosticsConnection,
    snapshot: Option<UiSnapshot>,
    diagnostics: Vec<DiagnosticEntry>,
    notifications: NotificationCenter,
    status_note: Option<&'static str>,
    reset_dialog: Option<DialogState>,
    dialog_return_focus: Option<FocusHandle>,
    dialog_confirm_focus: FocusHandle,
    dialog_cancel_focus: FocusHandle,
    on_statistics_change: Option<StatisticsChangeListener>,
    on_reset: Option<ResetListener>,
    reset_focus: FocusHandle,
    view_focus: FocusHandle,
    last_focus: FocusHandle,
    _subscription: BridgeSubscription,
}

impl InsightsView {
    pub fn new(
        theme: Theme,
        store: StatisticsStore,
        history_enabled: bool,
        bridge: AppBridge,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut notifications = NotificationCenter::default();
        let (statistics, status_note) = match store.load() {
            Ok(StatisticsLoadOutcome::Loaded(stats)) => (stats, Some("Loaded saved statistics.")),
            Ok(StatisticsLoadOutcome::NotFound(zeros)) => (zeros, None),
            Err(error) => {
                notifications.push_failure(error.to_service_failure());
                (UsageStatistics::default(), None)
            }
        };
        let subscription = bridge.subscribe(cx, |this: &mut Self, update, _cx| {
            this.apply_snapshot_update(update);
        });
        let reset_focus = cx.focus_handle().tab_stop(true);
        let view_focus = cx.focus_handle().tab_stop(true);
        let dialog_confirm_focus = cx.focus_handle().tab_stop(true);
        let dialog_cancel_focus = cx.focus_handle().tab_stop(true);
        let last_focus = view_focus.clone();
        Self {
            theme,
            store,
            statistics,
            history_enabled,
            connection: DiagnosticsConnection::Connecting,
            snapshot: None,
            diagnostics: Vec::new(),
            notifications,
            status_note,
            reset_dialog: None,
            dialog_return_focus: None,
            dialog_confirm_focus,
            dialog_cancel_focus,
            on_statistics_change: None,
            on_reset: None,
            reset_focus,
            view_focus,
            last_focus,
            _subscription: subscription,
        }
    }

    fn apply_snapshot_update(&mut self, update: SnapshotUpdate) {
        match update {
            SnapshotUpdate::Snapshot(snapshot) => {
                let previous_error = self.snapshot.and_then(|previous| previous.error);
                self.snapshot = Some(snapshot);
                self.connection = DiagnosticsConnection::Connected;
                if let Some(error) = snapshot.error
                    && previous_error != Some(error)
                {
                    let failure =
                        ServiceFailure::from_app_error(error, snapshot.recording.session());
                    self.record_failure(failure);
                }
            }
            SnapshotUpdate::Disconnected => {
                self.connection = DiagnosticsConnection::Disconnected;
                self.record_failure(ServiceFailure::CoreDisconnected);
            }
        }
    }

    pub fn set_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        if self.theme != theme {
            self.theme = theme;
            cx.notify();
        }
    }

    pub fn set_history_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.history_enabled != enabled {
            self.history_enabled = enabled;
            cx.notify();
        }
    }

    pub fn set_on_statistics_change(
        &mut self,
        listener: impl Fn(UsageStatistics, &mut Window, &mut App) + 'static,
    ) {
        self.on_statistics_change = Some(Rc::new(listener));
    }

    pub fn set_on_reset(&mut self, listener: impl Fn(&mut Window, &mut App) + 'static) {
        self.on_reset = Some(Rc::new(listener));
    }

    pub fn statistics(&self) -> &UsageStatistics {
        &self.statistics
    }

    pub fn activity_totals(&self) -> ActivityTotals {
        self.statistics.activity
    }

    #[cfg(test)]
    pub fn notifications(&self) -> &NotificationCenter {
        &self.notifications
    }

    pub fn diagnostic_entries(&self) -> &[DiagnosticEntry] {
        &self.diagnostics
    }

    /// Redacted diagnostic status summary safe for logs and tests.
    pub fn diagnostic_summary(&self) -> String {
        let mut parts = vec![
            format!("connection={}", self.connection.label()),
            format!("timed_count={}", self.statistics.timed_count),
        ];
        if let Some(entry) = self.diagnostics.first() {
            parts.push(entry.diagnostic_line());
        }
        parts.join(" ")
    }

    /// Record a privacy-safe failure from a feature adapter.
    pub fn record_failure(&mut self, failure: ServiceFailure) {
        let entry = DiagnosticEntry::from_failure(failure);
        if let Some(existing) = self
            .diagnostics
            .iter_mut()
            .find(|candidate| candidate.code == entry.code && candidate.session == entry.session)
        {
            existing.occurrences = existing.occurrences.saturating_add(1);
        } else {
            self.diagnostics.insert(0, entry);
            if self.diagnostics.len() > MAX_RECENT_DIAGNOSTICS {
                self.diagnostics.truncate(MAX_RECENT_DIAGNOSTICS);
            }
        }
    }

    pub fn record_dictation(
        &mut self,
        words: u64,
        duration_seconds: f64,
        finalization_seconds: Option<f64>,
        cleanup_seconds: Option<f64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut candidate = self.statistics;
        candidate.record_session(
            words,
            duration_seconds,
            finalization_seconds,
            cleanup_seconds,
        );
        self.persist(candidate, window, cx);
    }

    fn persist(
        &mut self,
        candidate: UsageStatistics,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match self.store.save(&candidate) {
            Ok(()) => {
                self.statistics = candidate;
                self.status_note = Some("Statistics saved.");
                if let Some(listener) = self.on_statistics_change.clone() {
                    listener(self.statistics, window, cx);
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

    pub fn focus_initial(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.statistics.is_empty() {
            self.reset_focus.focus(window);
        } else {
            self.view_focus.focus(window);
        }
        self.last_focus = self.view_focus.clone();
        cx.notify();
    }

    pub fn dismiss_active(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.reset_dialog.is_some() {
            self.close_dialog(window, cx);
            return true;
        }
        if self.notifications.dismiss_topmost().is_some() {
            cx.notify();
            return true;
        }
        false
    }

    fn request_reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.statistics.is_empty() {
            return;
        }
        self.dialog_return_focus = window.focused(cx);
        self.reset_dialog = Some(DialogState::destructive(
            "insights-reset-dialog",
            "Reset usage statistics?",
            "This resets all totals. Saved dictations will stay on this Mac.",
            "Reset statistics",
        ));
        self.dialog_cancel_focus.focus(window);
        cx.notify();
    }

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_dialog = None;
        if let Some(focus) = self.dialog_return_focus.take() {
            focus.focus(window);
        }
        cx.notify();
    }

    fn confirm_reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_dialog = None;
        let zeros = UsageStatistics::default();
        if self.persist(zeros, window, cx) {
            self.status_note = Some("Statistics reset.");
            self.notifications.push_notice(
                NotificationSeverity::Success,
                "statistics_reset",
                "Statistics reset",
                "Activity and timing totals were cleared. Saved dictations are unchanged.",
            );
            if let Some(listener) = self.on_reset.clone() {
                listener(window, cx);
            }
        }
        if let Some(focus) = self.dialog_return_focus.take() {
            focus.focus(window);
        }
        cx.notify();
    }

    fn diagnostic_core_line(&self) -> String {
        match self.snapshot {
            Some(snapshot) => format!(
                "{} · {} · {} · Live transcription: {} · Idle unload: {}",
                recording_label(snapshot.recording),
                worker_label(snapshot.worker),
                model_label(snapshot.model),
                if snapshot.live_transcription {
                    "on"
                } else {
                    "off"
                },
                snapshot
                    .idle_unload_minutes
                    .map_or_else(|| "never".to_owned(), |minutes| format!("{minutes} min")),
            ),
            None => "Waiting for local speech core…".to_owned(),
        }
    }

    fn active_failure(&self) -> Option<ServiceFailure> {
        self.snapshot
            .and_then(|snapshot| snapshot.error)
            .map(|error| {
                ServiceFailure::from_app_error(
                    error,
                    self.snapshot
                        .and_then(|snapshot| snapshot.recording.session()),
                )
            })
    }

    pub fn accessible_nodes(&self) -> Vec<AccessibilityNode> {
        let mut nodes = Vec::new();
        for item in self.notifications.items() {
            let id = format!("insights-notification-{}", item.id().get());
            nodes.push(
                AccessibilityNode::new(id, AccessibleRole::Alert, item.title())
                    .description(item.message()),
            );
        }
        nodes.push(
            AccessibilityNode::new(
                "insights-activity-card",
                AccessibleRole::Region,
                "Activity totals",
            )
            .description(format!(
                "{} words, {} dictations, {} minutes, {} words per minute",
                self.statistics.formatted_words(),
                self.statistics.formatted_dictations(),
                self.statistics.formatted_minutes(),
                self.statistics.formatted_wpm(),
            )),
        );
        nodes.push(
            AccessibilityNode::new(
                "insights-timing-card",
                AccessibleRole::Region,
                "Average processing time",
            )
            .description(self.statistics.timing_summary()),
        );
        nodes.push(AccessibilityNode::new(
            "insights-history-status",
            AccessibleRole::Status,
            if self.history_enabled {
                "Dictation history is on • Statistics do not require saved transcripts"
            } else {
                "Dictation history is off • Totals and timing still work without saving transcripts"
            },
        ));
        nodes.push(
            AccessibilityNode::new(
                "insights-diagnostics-card",
                AccessibleRole::Region,
                "Diagnostic status",
            )
            .description(format!("Connection: {}", self.connection.label()))
            .description(self.diagnostic_core_line()),
        );
        if let Some(failure) = self.active_failure() {
            nodes.push(
                AccessibilityNode::new(
                    "insights-active-failure",
                    AccessibleRole::Alert,
                    failure.title(),
                )
                .description(failure.user_message())
                .description(failure.diagnostic_line()),
            );
        } else {
            nodes.push(AccessibilityNode::new(
                "insights-diagnostics-ready",
                AccessibleRole::Status,
                "No active failure",
            ));
        }
        if self.diagnostics.is_empty() {
            nodes.push(AccessibilityNode::new(
                "insights-diagnostics-empty",
                AccessibleRole::Status,
                "No failures recorded in this session.",
            ));
        }
        for entry in &self.diagnostics {
            nodes.push(
                AccessibilityNode::new(
                    format!("insights-diagnostic-{}", entry.code),
                    AccessibleRole::Status,
                    entry.title,
                )
                .description(format!(
                    "{} (count {})",
                    entry.diagnostic_line(),
                    entry.occurrences
                )),
            );
        }
        let enabled = !self.statistics.is_empty();
        nodes.push(
            AccessibilityNode::new(
                "insights-reset-statistics",
                AccessibleRole::Button,
                "Reset statistics",
            )
            .state(AccessibleState {
                focusable: enabled,
                disabled: !enabled,
                ..Default::default()
            })
            .tab_stop(enabled),
        );
        nodes.push(AccessibilityNode::new(
            "insights-privacy-note",
            AccessibleRole::Status,
            "Statistics contain counts and timings only. Transcripts, audio and clipboard contents are never stored here.",
        ));
        nodes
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

fn metric_tile(
    theme: Theme,
    id: &'static str,
    label: &'static str,
    value: String,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .flex()
        .flex_col()
        .flex_1()
        .min_w(px(110.))
        .gap(px(theme.spacing.xxs))
        .p(px(theme.spacing.sm))
        .rounded(px(theme.radii.control))
        .border_1()
        .border_color(theme.palette.border)
        .bg(theme.palette.canvas)
        .child(
            div()
                .text_token(theme.typography.heading)
                .text_color(theme.palette.text_primary)
                .child(value),
        )
        .child(
            div()
                .text_token(theme.typography.caption)
                .text_color(theme.palette.text_secondary)
                .child(label),
        )
}

impl Render for InsightsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let stats = self.statistics;
        let active_failure = self.active_failure();
        let diagnostics = self.diagnostics.clone();
        let notifications = self.notifications.items().to_vec();
        let active_dialog = self.reset_dialog;
        let core_line = self.diagnostic_core_line();
        let history_enabled = self.history_enabled;
        let enabled = !stats.is_empty();

        let activity_card = section_card(theme, "insights-activity-card", "Activity")
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(theme.spacing.sm))
                    .child(metric_tile(theme, "insights-metric-words", "Total words", stats.formatted_words()))
                    .child(metric_tile(theme, "insights-metric-dictations", "Completed dictations", stats.formatted_dictations()))
                    .child(metric_tile(theme, "insights-metric-minutes", "Minutes recorded", stats.formatted_minutes()))
                    .child(metric_tile(theme, "insights-metric-wpm", "Words per minute", stats.formatted_wpm())),
            )
            .when(stats.activity.is_empty(), |card| {
                card.child(ValidationMessage::hint(
                    theme,
                    "insights-activity-empty",
                    "Activity totals update after your first completed dictation.",
                ))
            })
            .child(
                div()
                    .id("insights-history-status")
                    .debug_selector(|| "insights-history-status".to_owned())
                    .text_token(theme.typography.caption)
                    .text_color(theme.palette.text_secondary)
                    .whitespace_normal()
                    .child(if history_enabled {
                        "Dictation history is on • Statistics do not require saved transcripts."
                    } else {
                        "Dictation history is off • Totals and timing still work without saving transcripts."
                    }),
            )
            .child(ValidationMessage::hint(
                theme,
                "insights-history-note",
                "Lifetime totals on this Mac include dictations you copied manually.",
            ));

        let timing_card = section_card(theme, "insights-timing-card", "Average processing time")
            .child(
                div()
                    .id("insights-timing-summary")
                    .debug_selector(|| "insights-timing-summary".to_owned())
                    .text_token(theme.typography.label)
                    .text_color(if stats.has_timing() {
                        theme.palette.text_accent
                    } else {
                        theme.palette.text_secondary
                    })
                    .whitespace_normal()
                    .child(stats.timing_summary()),
            )
            .child(ValidationMessage::hint(
                theme,
                "insights-timing-note",
                "Excludes recording, pasting, replays and file imports.",
            ));

        let diagnostic_card = section_card(theme, "insights-diagnostics-card", "Diagnostic status")
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(theme.spacing.xs))
                    .child(
                        div()
                            .id("insights-diagnostics-connection")
                            .debug_selector(|| "insights-diagnostics-connection".to_owned())
                            .text_token(theme.typography.label)
                            .text_color(match self.connection {
                                DiagnosticsConnection::Connected => theme.palette.text_accent,
                                DiagnosticsConnection::Connecting => theme.palette.warning,
                                DiagnosticsConnection::Disconnected => theme.palette.danger,
                            })
                            .child(format!("Core: {}", self.connection.label())),
                    )
                    .child(
                        div()
                            .id("insights-diagnostics-core")
                            .debug_selector(|| "insights-diagnostics-core".to_owned())
                            .text_token(theme.typography.small)
                            .text_color(theme.palette.text_secondary)
                            .whitespace_normal()
                            .child(core_line),
                    ),
            )
            .when_some(active_failure, |card, failure| {
                card.child(
                    div()
                        .id("insights-active-failure")
                        .debug_selector(|| "insights-active-failure".to_owned())
                        .flex()
                        .flex_col()
                        .gap(px(theme.spacing.xxs))
                        .p(px(theme.spacing.sm))
                        .rounded(px(theme.radii.control))
                        .border_1()
                        .border_color(theme.palette.danger)
                        .bg(theme.palette.canvas)
                        .child(
                            div()
                                .text_token(theme.typography.label)
                                .text_color(theme.palette.danger)
                                .child(failure.title()),
                        )
                        .child(
                            div()
                                .text_token(theme.typography.small)
                                .text_color(theme.palette.text_secondary)
                                .whitespace_normal()
                                .child(failure.user_message()),
                        )
                        .child(
                            div()
                                .text_token(theme.typography.caption)
                                .text_color(theme.palette.text_secondary)
                                .child(failure.diagnostic_line()),
                        ),
                )
            })
            .when(active_failure.is_none(), |card| {
                card.child(
                    div()
                        .id("insights-diagnostics-ready")
                        .debug_selector(|| "insights-diagnostics-ready".to_owned())
                        .text_token(theme.typography.small)
                        .text_color(theme.palette.text_secondary)
                        .child("No active failure."),
                )
            })
            .child(
                div()
                    .text_token(theme.typography.label)
                    .text_color(theme.palette.text_primary)
                    .child("Recent diagnostics"),
            )
            .when(diagnostics.is_empty(), |card| {
                card.child(
                    div()
                        .id("insights-diagnostics-empty")
                        .debug_selector(|| "insights-diagnostics-empty".to_owned())
                        .text_token(theme.typography.small)
                        .text_color(theme.palette.text_secondary)
                        .child("No failures recorded in this session."),
                )
            })
            .children(diagnostics.iter().map(|entry| {
                let selector_id = format!("insights-diagnostic-{}", entry.code);
                let selector_id_clone = selector_id.clone();
                div()
                    .id(SharedString::from(selector_id))
                    .debug_selector(move || selector_id_clone.clone())
                    .flex()
                    .flex_col()
                    .gap(px(theme.spacing.xxs))
                    .p(px(theme.spacing.sm))
                    .rounded(px(theme.radii.control))
                    .bg(theme.palette.canvas)
                    .child(
                        div()
                            .text_token(theme.typography.label)
                            .text_color(theme.palette.text_primary)
                            .child(format!("{} • count {}", entry.title(), entry.occurrences())),
                    )
                    .child(
                        div()
                            .text_token(theme.typography.caption)
                            .text_color(theme.palette.text_secondary)
                            .child(entry.diagnostic_line()),
                    )
                    .child(
                        div()
                            .text_token(theme.typography.small)
                            .text_color(theme.palette.text_secondary)
                            .whitespace_normal()
                            .child(entry.message()),
                    )
            }));

        let reset_button = Button::new(
            theme,
            "insights-reset-statistics",
            "Reset statistics",
            self.reset_focus.clone(),
        )
        .variant(ButtonVariant::Destructive)
        .compact(true)
        .disabled(!enabled)
        .on_click(cx.listener(|this, _, window, cx| this.request_reset(window, cx)));

        let view_focus = self.view_focus.clone();
        div()
            .id("voxa-insights-view")
            .debug_selector(|| "voxa-insights-view".to_owned())
            .track_focus(&view_focus)
            .tab_stop(true)
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .gap(px(theme.spacing.md))
            .overflow_y_scroll()
            .children(notifications.into_iter().map(|item| {
                let id = item.id();
                let banner_id = format!("insights-notification-{}", id.get());
                crate::feedback::NotificationBanner::new(theme, banner_id, item).on_dismiss(
                    cx.listener(move |this, _, _, cx| {
                        this.notifications.dismiss(id);
                        cx.notify();
                    }),
                )
            }))
            .when_some(self.status_note, |root, note| {
                root.child(
                    div()
                        .id("insights-status-note")
                        .debug_selector(|| "insights-status-note".to_owned())
                        .text_token(theme.typography.caption)
                        .text_color(theme.palette.text_secondary)
                        .child(note),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(theme.spacing.sm))
                    .child(reset_button),
            )
            .child(activity_card)
            .child(timing_card)
            .child(diagnostic_card)
            .child(ValidationMessage::hint(
                theme,
                "insights-privacy-note",
                "Statistics contain counts and timings only. Transcripts, audio and clipboard contents are never stored here.",
            ))
            .when_some(active_dialog, |root, dialog| {
                root.child(
                    ModalDialog::new(
                        theme,
                        dialog,
                        self.dialog_confirm_focus.clone(),
                        self.dialog_cancel_focus.clone(),
                    )
                    .on_confirm(cx.listener(|this, _, window, cx| {
                        this.confirm_reset(window, cx);
                    }))
                    .on_cancel(cx.listener(|this, _, window, cx| {
                        this.close_dialog(window, cx);
                    })),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{AppOwner, StartRecording};
    use gpui::{
        Bounds, Point, Size, TestAppContext, VisualTestContext, WindowBounds, WindowOptions,
    };
    use voxa_core::AppEvent;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            let id = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "voxa-insights-test-{label}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open_insights_view(
        cx: &mut TestAppContext,
        store: StatisticsStore,
        history_enabled: bool,
        bridge: AppBridge,
    ) -> (gpui::Entity<InsightsView>, VisualTestContext) {
        let bounds = Bounds::new(Point::default(), Size::new(px(740.), px(960.)));
        let handle = cx
            .update(|cx| {
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        ..Default::default()
                    },
                    |window, cx| {
                        cx.new(|cx| {
                            InsightsView::new(
                                Theme::for_window(window),
                                store,
                                history_enabled,
                                bridge,
                                cx,
                            )
                        })
                    },
                )
            })
            .expect("insights window opens");
        let view = handle.root(cx).expect("insights root view");
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        (view, visual)
    }

    #[test]
    fn statistics_compute_aggregates_sanitize_and_reset() {
        let mut stats = UsageStatistics::default();
        assert!(stats.is_empty());
        assert_eq!(
            stats.timing_summary(),
            "Timing starts with your next completed dictation."
        );
        assert_eq!(stats.formatted_words(), "0");
        stats.record_dictation(100, 60.0);
        stats.record_timing(0.4, 0.1);
        stats.record_timing(0.6, 0.3);
        assert_eq!(stats.formatted_words(), "100");
        assert_eq!(stats.formatted_dictations(), "1");
        assert_eq!(stats.formatted_minutes(), "1.0");
        assert_eq!(stats.formatted_wpm(), "100");
        assert_eq!(stats.average_finalization_ms(), Some(500));
        assert_eq!(stats.average_cleanup_ms(), Some(200));
        assert_eq!(stats.average_total_ms(), Some(700));
        assert_eq!(
            stats.timing_summary(),
            "Finalization 500 ms · Cleanup 200 ms · Total 700 ms"
        );
        // Invalid timings and durations never corrupt aggregates.
        stats.record_dictation(5, f64::NAN);
        stats.record_dictation(5, -3.0);
        stats.record_timing(f64::INFINITY, 0.1);
        stats.record_timing(-1.0, 0.1);
        assert_eq!(stats.activity.words, 110);
        assert_eq!(stats.activity.dictations, 3);
        assert_eq!(stats.activity.seconds, 60.0);
        assert_eq!(stats.timed_count, 2);
        stats.reset();
        assert!(stats.is_empty());
        assert_eq!(stats.average_finalization_ms(), None);
    }

    #[test]
    fn statistics_store_round_trips_and_rejects_corrupt_documents() {
        let dir = TempDir::new("store");
        let path = dir.0.join(STATISTICS_FILENAME);
        let store = StatisticsStore::file(&path);
        assert_eq!(
            store.load(),
            Ok(StatisticsLoadOutcome::NotFound(UsageStatistics::default()))
        );
        let stats = UsageStatistics {
            activity: ActivityTotals::new(1_240, 7, 252.5),
            timed_count: 5,
            decode_total_seconds: 2.5,
            cleanup_total_seconds: 0.5,
        };
        store.save(&stats).unwrap();
        assert_eq!(store.load(), Ok(StatisticsLoadOutcome::Loaded(stats)));
        fs::write(&path, "{\"version\": 99}").unwrap();
        assert_eq!(store.load(), Err(StatisticsError::UnsupportedVersion));
        fs::write(&path, "{broken").unwrap();
        assert_eq!(store.load(), Err(StatisticsError::InvalidFormat));
        let invalid = UsageStatistics {
            decode_total_seconds: f64::NAN,
            ..UsageStatistics::default()
        };
        assert_eq!(store.save(&invalid), Err(StatisticsError::InvalidValue));
        // History-disabled operation is independent from statistics storage.
        let zeros = UsageStatistics::default();
        store.save(&zeros).unwrap();
        assert_eq!(store.load(), Ok(StatisticsLoadOutcome::Loaded(zeros)));
    }

    #[gpui::test]
    fn empty_data_and_history_disabled_operation_render_without_transcripts(
        cx: &mut TestAppContext,
    ) {
        let dir = TempDir::new("empty");
        let path = dir.0.join(STATISTICS_FILENAME);
        let (owner, bridge) = AppOwner::create();
        let (view, mut visual) =
            open_insights_view(cx, StatisticsStore::file(&path), false, bridge);
        visual.update(|window, cx| {
            let view = view.read(cx);
            assert!(view.statistics().is_empty());
            let nodes = view.accessible_nodes();
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            let reset = nodes
                .iter()
                .find(|node| node.id == "insights-reset-statistics")
                .unwrap();
            assert!(reset.state.disabled);
            assert!(!reset.tab_stop);
            assert!(nodes.iter().any(|node| {
                node.id == "insights-history-status" && node.name.contains("history is off")
            }));
            assert!(
                nodes
                    .iter()
                    .any(|node| node.id == "insights-diagnostics-ready")
            );
            assert!(
                nodes
                    .iter()
                    .any(|node| node.id == "insights-diagnostics-empty")
            );
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("voxa-insights-view").is_some());
        assert!(visual.debug_bounds("insights-metric-words").is_some());
        assert!(visual.debug_bounds("insights-timing-summary").is_some());
        assert!(visual.debug_bounds("insights-diagnostics-card").is_some());
        // A disabled reset button does not open a dialog or alter stored data.
        let reset = visual
            .debug_bounds("insights-reset-statistics")
            .unwrap()
            .center();
        visual.simulate_click(reset, Default::default());
        visual.update(|_, cx| {
            assert!(view.read(cx).reset_dialog.is_none());
        });
        drop(owner);
    }

    #[gpui::test]
    fn seeded_statistics_show_aggregates_and_reset_confirmation(cx: &mut TestAppContext) {
        let dir = TempDir::new("reset");
        let path = dir.0.join(STATISTICS_FILENAME);
        let seed = UsageStatistics {
            activity: ActivityTotals::new(1_520, 14, 600.0),
            timed_count: 4,
            decode_total_seconds: 1.2,
            cleanup_total_seconds: 0.4,
        };
        StatisticsStore::file(&path).save(&seed).unwrap();
        let (_owner, bridge) = AppOwner::create();
        let (view, mut visual) =
            open_insights_view(cx, StatisticsStore::file(&path), false, bridge);
        let reset_called = Rc::new(std::cell::Cell::new(0usize));
        let reset_ref = reset_called.clone();
        visual.update(|_, cx| {
            view.update(cx, |view, _| {
                view.set_on_reset(move |_, _| reset_ref.set(reset_ref.get() + 1));
            });
        });
        visual.update(|window, cx| {
            let view = view.read(cx);
            assert_eq!(view.statistics().formatted_words(), "1,520");
            assert_eq!(view.statistics().formatted_dictations(), "14");
            assert_eq!(view.statistics().formatted_minutes(), "10.0");
            assert_eq!(view.statistics().formatted_wpm(), "152");
            assert_eq!(view.statistics().average_finalization_ms(), Some(300));
            assert_eq!(view.statistics().average_cleanup_ms(), Some(100));
            assert_eq!(view.statistics().average_total_ms(), Some(400));
            let nodes = view.accessible_nodes();
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            assert!(nodes.iter().any(|node| {
                node.id == "insights-activity-card"
                    && node
                        .description
                        .as_ref()
                        .is_some_and(|d| d.contains("1,520"))
            }));
            assert!(nodes.iter().any(|node| {
                node.id == "insights-timing-card"
                    && node
                        .description
                        .as_ref()
                        .is_some_and(|d| d.contains("400 ms"))
            }));
            let _ = window.draw(cx);
        });

        // Cancel keeps all totals.
        let reset = visual
            .debug_bounds("insights-reset-statistics")
            .unwrap()
            .center();
        visual.simulate_click(reset, Default::default());
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("insights-reset-dialog-card").is_some());
        let cancel = visual
            .debug_bounds("insights-reset-dialog-cancel")
            .unwrap()
            .center();
        visual.simulate_click(cancel, Default::default());
        visual.update(|window, cx| {
            let view = view.read(cx);
            assert_eq!(view.statistics(), &seed);
            assert_eq!(reset_called.get(), 0);
            let _ = window.draw(cx);
        });

        // Confirm resets totals, persists zeros and notifies the host.
        let reset = visual
            .debug_bounds("insights-reset-statistics")
            .unwrap()
            .center();
        visual.simulate_click(reset, Default::default());
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let confirm = visual
            .debug_bounds("insights-reset-dialog-confirm")
            .unwrap()
            .center();
        visual.simulate_click(confirm, Default::default());
        visual.update(|window, cx| {
            let view = view.read(cx);
            assert!(view.statistics().is_empty());
            assert_eq!(
                StatisticsStore::file(&path).load(),
                Ok(StatisticsLoadOutcome::Loaded(UsageStatistics::default()))
            );
            assert_eq!(reset_called.get(), 1);
            let nodes = view.accessible_nodes();
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            let reset = nodes
                .iter()
                .find(|node| node.id == "insights-reset-statistics")
                .unwrap();
            assert!(reset.state.disabled);
            let _ = window.draw(cx);
        });
    }

    #[gpui::test]
    fn diagnostics_show_core_status_and_redacted_failures_without_content(cx: &mut TestAppContext) {
        let dir = TempDir::new("diagnostics");
        let path = dir.0.join(STATISTICS_FILENAME);
        let (mut owner, bridge) = AppOwner::create();
        bridge.dispatch_action(StartRecording).unwrap();
        assert_eq!(owner.dispatch_next().unwrap(), Ok(()));
        let session = owner.active_session().unwrap();
        let secret = "private-medical-transcript-993";
        let _ = owner.accept_event(AppEvent::RecordingStarted(session));
        let _ = owner.accept_event(AppEvent::Partial {
            session,
            sequence: 1,
            text: secret.to_owned(),
        });
        let _ = owner.accept_event(AppEvent::Failed {
            session,
            error: voxa_core::AppError::WorkerUnavailable,
        });
        let (view, mut visual) =
            open_insights_view(cx, StatisticsStore::file(&path), false, bridge.clone());
        visual.run_until_parked();
        visual.update(|window, cx| {
            let view = view.read(cx);
            let summary = view.diagnostic_summary();
            assert!(summary.contains("connection=Connected"));
            assert!(summary.contains("failure code=worker_unavailable"));
            assert!(!summary.contains(secret));
            let nodes = view.accessible_nodes();
            assert_eq!(crate::a11y::validate_nodes(&nodes), Ok(()));
            assert!(nodes.iter().any(|node| {
                node.id == "insights-active-failure"
                    && node
                        .description
                        .as_ref()
                        .is_some_and(|d| d.contains("worker_unavailable"))
            }));
            assert!(
                nodes
                    .iter()
                    .any(|node| node.id == "insights-diagnostic-worker_unavailable")
            );
            for node in &nodes {
                assert!(!node.name.contains(secret));
                if let Some(description) = &node.description {
                    assert!(!description.contains(secret));
                }
            }
            let _ = window.draw(cx);
        });
        assert!(visual.debug_bounds("insights-active-failure").is_some());

        // Feed another feature failure through the privacy-safe entry point.
        visual.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.record_failure(ServiceFailure::ModelDownloadFailed);
                view.record_failure(ServiceFailure::ModelDownloadFailed);
                cx.notify();
            });
        });
        visual.update(|window, cx| {
            let view = view.read(cx);
            let entry = view
                .diagnostic_entries()
                .iter()
                .find(|entry| entry.code() == "model_download_failed")
                .unwrap();
            assert_eq!(entry.occurrences(), 2);
            assert!(!format!("{:?}", view.diagnostic_entries()).contains(secret));
            let _ = window.draw(cx);
        });

        // Disconnect records a static core_disconnected diagnostic.
        drop(owner);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let view = view.read(cx);
            assert_eq!(view.connection, DiagnosticsConnection::Disconnected);
            assert!(
                view.diagnostic_entries()
                    .iter()
                    .any(|entry| entry.code() == "core_disconnected")
            );
            let _ = window.draw(cx);
        });
    }

    #[gpui::test]
    fn record_dictation_persists_and_notifies_host(cx: &mut TestAppContext) {
        let dir = TempDir::new("record");
        let path = dir.0.join(STATISTICS_FILENAME);
        let (_owner, bridge) = AppOwner::create();
        let (view, mut visual) =
            open_insights_view(cx, StatisticsStore::file(&path), false, bridge);
        let notified = Rc::new(std::cell::Cell::new(0usize));
        let notified_ref = notified.clone();
        visual.update(|_, cx| {
            view.update(cx, |view, _| {
                view.set_on_statistics_change(move |_, _, _| {
                    notified_ref.set(notified_ref.get() + 1);
                });
            });
        });
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.record_dictation(12, 6.0, Some(0.4), Some(0.1), window, cx);
            });
        });
        visual.update(|window, cx| {
            let view = view.read(cx);
            assert_eq!(view.statistics().formatted_dictations(), "1");
            assert_eq!(view.statistics().average_total_ms(), Some(500));
            assert_eq!(notified.get(), 1);
            let _ = window.draw(cx);
        });
        let loaded = StatisticsStore::file(&path).load().unwrap();
        let StatisticsLoadOutcome::Loaded(loaded) = loaded else {
            panic!("expected loaded statistics");
        };
        assert_eq!(loaded.formatted_dictations(), "1");
        assert_eq!(loaded.average_finalization_ms(), Some(400));
    }

    #[gpui::test]
    fn insights_view_renders_in_light_and_dark_appearances(cx: &mut TestAppContext) {
        let dir = TempDir::new("themes");
        let path = dir.0.join(STATISTICS_FILENAME);
        let (_owner, bridge) = AppOwner::create();
        let (view, mut visual) = open_insights_view(cx, StatisticsStore::file(&path), true, bridge);
        for appearance in [
            crate::theme::ThemeAppearance::Light,
            crate::theme::ThemeAppearance::Dark,
        ] {
            visual.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.set_theme(Theme::from_appearance(appearance), cx);
                });
                let _ = window.draw(cx);
            });
            assert!(visual.debug_bounds("voxa-insights-view").is_some());
            assert!(visual.debug_bounds("insights-activity-card").is_some());
            assert!(visual.debug_bounds("insights-timing-card").is_some());
            assert!(visual.debug_bounds("insights-diagnostics-card").is_some());
        }
    }
}
