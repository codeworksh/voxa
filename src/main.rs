use gpui::prelude::FluentBuilder;
mod custom_model;
mod engine;
mod import;
mod indicator;
mod integrations;
mod meeting;
mod tagger;
mod transform;
use gpui::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    ffi::{CStr, CString, c_char, c_void},
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};
use voxa_core::Frame;

unsafe extern "C" {
    fn meeting_file() -> *mut c_char;
    fn label_speakers() -> bool;
    fn meeting_update(code: i32, text: *const c_char);
    fn custom_path() -> *mut c_char;
    fn custom_error(message: *const c_char);
    fn speech_index() -> i32;
    fn speech_vocabulary() -> *mut c_char;
    fn speech_language() -> *mut c_char;
    fn speech_memory(loaded: bool);
    fn import_path() -> *mut c_char;
    fn import_options() -> *mut c_char;
    fn import_result(
        raw: *const c_char,
        cleaned: *const c_char,
        lang: *const c_char,
        seconds: f64,
        elapsed: f64,
    );
    fn model_state(state: i32);
    fn model_disabled() -> bool;
    fn sound(start: bool);
    fn prepare_text(text: *const c_char, language: *const c_char, stage: *mut i32) -> *mut c_char;
    fn cleanup_options() -> *mut c_char;
    fn cleanup_state(ready: bool);
    fn output_preview_ready(text: *const c_char, success: bool, report: i32);
    fn run_workflow(
        text: *const c_char,
        json: *const c_char,
        technical: bool,
        report: *mut i32,
    ) -> *mut c_char;
    fn end_edit();
    fn finish_text(
        text: *const c_char,
        seconds: f64,
        expanded: bool,
        raw: *const c_char,
        decode: f64,
        cleanup: f64,
        completed: bool,
    ) -> *mut c_char;
    fn free(text: *mut c_char);
    fn open_home();
    fn setup(view: *mut c_void) -> bool;
    fn display_status(message: *const c_char, visible: bool, last: bool);
    fn watch_escape(active: bool);
    fn microphone() -> bool;
    fn start_audio(sink: *const c_void) -> bool;
    fn stop_audio();
    fn preview_allowed() -> bool;
    fn begin_media_pause();
    fn end_media_pause();
    fn remember();
    fn paste_text(text: *const c_char) -> i32;
    fn copy_text(text: *const c_char) -> bool;
}

enum Event {
    Key(i32),
    Status(&'static str),
    Ready(bool),
    CustomError(String),
    Removed,
    Failed,
    Preview(String),
    Done(Result<engine::Speech, String>),
    MeetingReady(SyncSender<Frame>),
    Turn(meeting::Turn),
    Notes(Result<meeting::Report, String>),
    Imported(Result<import::Output, String>, f64),
    Resident(bool),
    Polished(CString, bool, bool),
    Tick(u64),
    Deliver(u64),
}
static EVENTS: OnceLock<async_channel::Sender<Event>> = OnceLock::new();
fn send(event: Event) {
    let _ = EVENTS.get().unwrap().try_send(event);
}
#[unsafe(no_mangle)]
extern "C" fn voxa_event(code: i32) {
    send(Event::Key(code))
}

// Called synchronously on the AppKit thread. mac.m keeps the borrowed
// guard block alive through the call. Neither pointer is stored or queued.
#[unsafe(no_mangle)]
unsafe extern "C" fn voxa_post_paste(
    context: *mut std::ffi::c_void,
    check: unsafe extern "C" fn(*mut std::ffi::c_void) -> bool,
) -> bool {
    voxa_platform_macos::MacOsPaste.post_checked(&mut || {
        // SAFETY: The caller supplies the matching block and trampoline above.
        unsafe { check(context) }
    })
}

struct Sink {
    tx: SyncSender<Frame>,
    peak: AtomicU32,
    samples: AtomicU32,
    last_voice: AtomicU32,
    noise: AtomicU32,
    failed: AtomicBool,
}
impl Sink {
    fn new(tx: SyncSender<Frame>) -> Box<Self> {
        Box::new(Self {
            tx,
            peak: AtomicU32::new(0),
            samples: AtomicU32::new(0),
            last_voice: AtomicU32::new(0),
            noise: AtomicU32::new(8),
            failed: AtomicBool::new(false),
        })
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn voxa_audio(ptr: *const Sink, pcm: *const i16, len: usize) {
    // The audio bridge detaches this sink under its callback lock before drop.
    let sink = unsafe { &*ptr };
    if len == 0 {
        return;
    }
    if len > 640 {
        sink.failed.store(true, Ordering::Release);
        return;
    }
    let mut frame = Frame {
        data: [0; 640],
        len,
    };
    frame.data[..len].copy_from_slice(unsafe { std::slice::from_raw_parts(pcm, len) });
    let peak = frame.data.iter().map(|v| v.unsigned_abs()).max().unwrap();
    sink.peak.fetch_max(peak.into(), Ordering::Relaxed);
    let end = sink.samples.fetch_add(len as u32, Ordering::Relaxed) + len as u32;
    let average = frame.data[..len]
        .iter()
        .map(|s| u32::from(s.unsigned_abs()))
        .sum::<u32>()
        / len as u32;
    let noise = sink.noise.load(Ordering::Relaxed);
    if average > (noise * 3).max(12) {
        sink.last_voice.store(end, Ordering::Relaxed);
    }
    sink.noise.store(
        if average < noise {
            (noise * 3 + average) / 4
        } else {
            noise + 1
        },
        Ordering::Relaxed,
    );
    if sink.tx.try_send(frame).is_err() {
        sink.failed.store(true, Ordering::Release);
    }
}

// Shared with the output stages in preferences.h and the report in output.h.
const TAG_AND_POLISH: i32 = 4;
const WORKFLOW_ONLY: i32 = 5;
const WORKFLOW_DONE: i32 = 1;
const REWRITE_APPLIED: i32 = 2;

enum Job {
    Load {
        install: bool,
        index: usize,
    },
    Remove(usize),
    Unload,
    Import(CString, String, tagger::Options),
    Meet(Option<CString>, String, bool),
    Record(Receiver<Frame>, String, Vec<String>),
    Polish {
        text: CString,
        stage: i32,
        preview: bool,
        options: tagger::Options,
    },
}

static CANCEL_MEETING: AtomicBool = AtomicBool::new(false);
fn notify_meeting(code: i32, text: &str) {
    let c = CString::new(text).unwrap_or_default();
    unsafe { meeting_update(code, c.as_ptr()) }
}
static PREVIEW_JOBS: OnceLock<SyncSender<Job>> = OnceLock::new();

// Copy both strings before returning to AppKit. Preview never enters the
// recording state machine, history, clipboard, or replay.
#[unsafe(no_mangle)]
unsafe extern "C" fn preview_output(input: *const c_char, json: *const c_char, stage: i32) -> bool {
    let Some(queue) = PREVIEW_JOBS.get() else {
        return false;
    };
    let text = unsafe { CStr::from_ptr(input) }.to_owned();
    let Ok(options) = serde_json::from_slice(unsafe { CStr::from_ptr(json) }.to_bytes()) else {
        return false;
    };
    queue
        .try_send(Job::Polish {
            text,
            stage,
            options,
            preview: true,
        })
        .is_ok()
}

fn bundled_tagger() -> anyhow::Result<tagger::Tagger> {
    let exe = std::env::current_exe()?;
    let resources = exe.parent().unwrap().join("../Resources/cleanup-v3");
    tagger::Tagger::load(&resources)
}

fn language() -> String {
    take_string(unsafe { speech_language() })
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn worker(rx: Receiver<Job>) {
    let mut tagger = None;
    let mut model = None;
    let mut selected = 0;
    let mut custom = None::<std::path::PathBuf>;
    for job in rx {
        if model.is_none() && matches!(job, Job::Record(..) | Job::Import(..) | Job::Meet(..)) {
            let reloaded = match custom.as_deref() {
                Some(path) => custom_model::load(path),
                None => engine::reload(selected),
            };
            match reloaded {
                Ok(session) => {
                    model = Some(session);
                    send(Event::Resident(true));
                }
                Err(e) => eprintln!("Reload failed: {e}"),
            }
        }
        match job {
            Job::Load { install, index } => {
                selected = index;
                drop(model.take());
                custom = if index == engine::CUSTOM {
                    take_string(unsafe { custom_path() })
                        .map(|s| std::path::PathBuf::from(s.to_string_lossy().as_ref()))
                } else {
                    None
                };
                let loaded = if index == engine::CUSTOM {
                    custom
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("Choose a GGUF file"))
                        .and_then(custom_model::load)
                        .map(|session| (session, true))
                } else {
                    engine::load(index, install, |s| send(Event::Status(s)))
                };
                match loaded {
                    Ok((session, local)) => {
                        model = Some(session);
                        tagger = bundled_tagger()
                            .map_err(|e| eprintln!("Cleanup unavailable: {e}"))
                            .ok();
                        unsafe { cleanup_state(tagger.is_some()) };
                        send(Event::Ready(local));
                    }
                    Err(err) => {
                        eprintln!("{err:#}");
                        if index == engine::CUSTOM {
                            send(Event::CustomError(err.to_string()));
                        } else {
                            send(Event::Failed);
                        }
                    }
                }
            }
            Job::Remove(index) => {
                drop(model.take());
                if index == engine::CUSTOM {
                    custom = None;
                    send(Event::Removed);
                    continue;
                }
                match engine::remove(index) {
                    Ok(()) => send(Event::Removed),
                    Err(err) => {
                        eprintln!("{err:#}");
                        send(Event::Failed);
                    }
                }
            }
            Job::Polish {
                text,
                stage,
                preview,
                options,
            } => {
                // Stages match preferences.h. Technical text skips both the tagger
                // and Apple rewrite but can still use the local workflow.
                let (mut output, success) = if stage == WORKFLOW_ONLY {
                    (text, false)
                } else {
                    let (tagged, success) = tagger::process(
                        tagger.as_ref(),
                        text.to_str().unwrap_or_default(),
                        &options,
                    );
                    (CString::new(tagged).unwrap_or(text), success)
                };
                let mut report = 0;
                if stage == TAG_AND_POLISH
                    && !options.has_instructions
                    && let Ok(text_str) = output.to_str()
                    && text_str.encode_utf16().count() <= 500
                    && !text_str.contains(['\n', '@', '/', '_', '`'])
                {
                    let mut cleaner = voxa_core::cleanup::TranscriptCleaner::new(
                        voxa_core::cleanup::CleanupConfig::default(),
                    );
                    let outcome = cleaner.polish(text_str, false);
                    if outcome.status() == voxa_core::cleanup::CleanupStatus::Applied
                        && outcome.text() != text_str
                        && let Ok(clean) = CString::new(outcome.into_text())
                    {
                        output = clean;
                        report |= REWRITE_APPLIED;
                    }
                }
                if !options.workflow.is_empty()
                    && let Ok(json) = CString::new(options.workflow)
                    && let Some(done) = take_string(unsafe {
                        run_workflow(
                            output.as_ptr(),
                            json.as_ptr(),
                            stage == WORKFLOW_ONLY,
                            &mut report,
                        )
                    })
                {
                    output = done;
                }
                if preview {
                    unsafe { output_preview_ready(output.as_ptr(), success, report) };
                } else {
                    send(Event::Polished(
                        output,
                        success,
                        report & WORKFLOW_DONE != 0,
                    ));
                }
            }
            Job::Meet(file, lang, labels) => {
                let result = (|| -> anyhow::Result<meeting::Report> {
                    let session = model
                        .as_mut()
                        .ok_or_else(|| anyhow::anyhow!("Verify speech model in Models"))?;
                    let diarizer = if labels {
                        Some(engine::speakers(true).map_err(|_| {
                            anyhow::anyhow!(
                                "Speaker model unavailable. Try without speaker labels."
                            )
                        })?)
                    } else {
                        None
                    };
                    anyhow::ensure!(!CANCEL_MEETING.load(Ordering::Acquire), "Cancelled");
                    let input = if let Some(path) = file {
                        meeting::Input::File(path)
                    } else {
                        let (tx, rx) = mpsc::sync_channel(1500);
                        send(Event::MeetingReady(tx));
                        meeting::Input::Live(rx)
                    };
                    meeting::run(
                        input,
                        session,
                        selected,
                        &lang,
                        diarizer,
                        |turn| {
                            send(Event::Turn(meeting::Turn {
                                start_ms: turn.start_ms,
                                speaker: turn.speaker,
                                text: turn.text.clone(),
                            }))
                        },
                        || CANCEL_MEETING.load(Ordering::Acquire),
                    )
                })();
                send(Event::Notes(result.map_err(|e| e.to_string())));
            }
            Job::Unload => {
                drop(model.take());
                send(Event::Resident(false));
            }
            Job::Import(path, lang, options) => {
                let start = Instant::now();
                let result = model
                    .as_mut()
                    .ok_or_else(|| "Reload the speech model".to_string())
                    .and_then(|session| {
                        import::run(&path, session, selected, &lang, tagger.as_ref(), &options)
                            .map_err(|e| e.to_string())
                    });
                send(Event::Imported(result, start.elapsed().as_secs_f64()));
            }
            Job::Record(frames, lang, terms) => {
                let result = model
                    .as_mut()
                    .ok_or_else(|| "Missing model".to_string())
                    .and_then(|session| {
                        engine::dictate(session, selected, &lang, &terms, frames, |s| {
                            send(Event::Preview(s))
                        })
                        .map_err(|e| e.to_string())
                    });
                send(Event::Done(result));
            }
        }
    }
}

// All non-null strings returned by the native bridges are strdup copies.
fn take_string(output: *mut c_char) -> Option<CString> {
    if output.is_null() {
        return None;
    }
    unsafe {
        let result = CStr::from_ptr(output).to_owned();
        free(output);
        Some(result)
    }
}

#[derive(PartialEq, Debug, Clone, Copy)]
enum Phase {
    Loading,
    Importing,
    Meeting,
    Idle,
    Recording,
    Processing,
    Delivering,
    Cancelled,
    Failed,
}
impl Phase {
    // Decide when the status arrives, so a later idle frame cannot show
    // a menu-only label after the animation has been cleared.
    fn overlay_notice(self, label: &'static str) -> Option<&'static str> {
        match self {
            Self::Recording | Self::Processing | Self::Delivering => None,
            _ => Some(label),
        }
    }

    fn complete(&mut self) -> bool {
        let deliver = *self == Self::Processing;
        *self = Self::Idle;
        deliver
    }
}

// At 16 kHz keep at least 80 ms of real audio, then stop after 120 ms
// of quiet. Bound the wait even when the device stalls or noise persists.
fn tail_complete(elapsed: Duration, fresh: u32, quiet: u32) -> bool {
    elapsed >= Duration::from_millis(440) || fresh >= 1280 && quiet >= 1920
}

struct Hud {
    release: Option<(Instant, u32)>,
    preview: String,
    show_preview: bool,
    phase: Phase,
    notice: Option<&'static str>,
    last: Option<CString>,
    edit: Option<CString>,
    sink: Option<Box<Sink>>,
    jobs: SyncSender<Job>,
    hands_free: bool,
    duration: Duration,
    raw: CString,
    stopped: Instant,
    decoded: Instant,
    transition: Option<indicator::Transition>,
    levels: [f32; 12],
    since: Instant,
    revision: u64,
    keys: bool,
}
impl Hud {
    fn status(&mut self, label: &'static str, temporary: bool) {
        if self.phase != Phase::Processing {
            self.transition = None;
        }
        self.notice = self.phase.overlay_notice(label);
        self.revision += 1;
        unsafe {
            display_status(
                CString::new(label).unwrap().as_ptr(),
                true,
                self.last.is_some(),
            )
        };
        if temporary || self.phase == Phase::Recording {
            let revision = self.revision;
            thread::spawn(move || {
                let duration = if temporary { 2400 } else { 50 };
                thread::sleep(Duration::from_millis(duration));
                send(Event::Tick(revision));
            });
        }
    }
    fn release(&mut self) {
        if self.release.is_none()
            && let Some(sink) = self.sink.as_ref()
        {
            self.release = Some((Instant::now(), sink.samples.load(Ordering::Relaxed)));
        }
    }

    fn stop(&mut self, cancel: bool) {
        self.release = None;
        self.preview.clear();
        if self.phase != Phase::Recording && self.phase != Phase::Processing {
            return;
        }
        if let Some(sink) = self.sink.take() {
            self.duration = self.since.elapsed();
            if !cancel {
                self.transition = Some(indicator::Transition::new(indicator::Frame::recording(
                    self.duration,
                    self.levels,
                )));
            }
            self.stopped = Instant::now();
            unsafe {
                stop_audio();
                end_media_pause();
                sound(false);
            };
            let lost = sink.failed.load(Ordering::Acquire);
            drop(sink);
            if lost {
                unsafe { watch_escape(false) };
                self.phase = Phase::Cancelled;
                self.status("Audio interrupted", true);
                return;
            }
        }
        if cancel {
            self.raw = CString::default();
            unsafe { watch_escape(false) };
        }
        self.phase = if cancel {
            Phase::Cancelled
        } else {
            Phase::Processing
        };
        self.status(
            if cancel {
                "Cancelled"
            } else {
                "Transcribing…"
            },
            cancel,
        );
    }
    fn finish(&mut self, text: CString, expanded: bool, completed: bool) {
        self.last = take_string(unsafe {
            finish_text(
                text.as_ptr(),
                self.duration.as_secs_f64(),
                expanded,
                self.raw.as_ptr(),
                self.decoded
                    .saturating_duration_since(self.stopped)
                    .as_secs_f64(),
                self.decoded.elapsed().as_secs_f64(),
                completed,
            )
        })
        .or(Some(text));
        self.raw = CString::default();
        self.begin_delivery(false);
    }

    fn prepare(&mut self, speech: engine::Speech) {
        self.decoded = Instant::now();
        let lang = CString::new(speech.language).unwrap_or_default();
        let original = speech.text;
        let mut stage = 0;
        let prepared = CString::new(original.clone()).ok().and_then(|input| {
            take_string(unsafe { prepare_text(input.as_ptr(), lang.as_ptr(), &mut stage) })
        });
        let Some(text) = prepared else {
            unsafe { watch_escape(false) };
            self.status(
                match stage {
                    -2 => "Spelling learned",
                    -3 => "No change made",
                    -4 => "Select editable text first",
                    -1 => "Only filler words heard",
                    _ => "Text cleanup failed",
                },
                true,
            );
            return;
        };
        if stage != 3 {
            self.raw = CString::new(original).unwrap_or_default();
        }
        match stage {
            1 | TAG_AND_POLISH | WORKFLOW_ONLY => {
                self.phase = Phase::Processing;
                self.status("Cleaning up…", false);
                if self
                    .jobs
                    .try_send(Job::Polish {
                        text: text.clone(),
                        stage,
                        preview: false,
                        options: take_string(unsafe { cleanup_options() })
                            .and_then(|s| serde_json::from_slice(s.as_bytes()).ok())
                            .unwrap_or_default(),
                    })
                    .is_err()
                {
                    self.finish(text, false, false);
                }
            }
            3 => {
                self.edit = Some(text);
                self.begin_delivery(false);
            }
            _ => self.finish(text, stage == 0, false),
        }
    }

    fn begin_delivery(&mut self, replay: bool) {
        if self.last.is_none() && self.edit.is_none() {
            self.status("No dictation yet", true);
            return;
        }
        if replay {
            self.transition = None;
            unsafe {
                remember();
                watch_escape(true);
            }
        }
        self.phase = Phase::Delivering;
        self.since = Instant::now();
        self.revision += 1;
        send(Event::Deliver(self.revision));
    }

    fn deliver(&mut self, cx: &mut Context<Self>) {
        let result =
            unsafe { paste_text(self.edit.as_ref().or(self.last.as_ref()).unwrap().as_ptr()) };
        // A previous unread paste can hold the clipboard for four seconds.
        let retry_ms = match result {
            7 => 1500,
            9 => 4250,
            _ => 0,
        };
        if self.since.elapsed() < Duration::from_millis(retry_ms) {
            let revision = self.revision;
            cx.spawn(async move |_, _| {
                Timer::after(Duration::from_millis(25)).await;
                send(Event::Deliver(revision));
            })
            .detach();
            return;
        }
        unsafe { watch_escape(false) };
        self.phase = Phase::Idle;
        if self.edit.take().is_some() {
            unsafe { end_edit() };
            self.status(
                if result == 8 {
                    "Edit copied"
                } else if result == 1 {
                    "Edit sent"
                } else {
                    "Edit skipped"
                },
                true,
            );
            return;
        }
        match result {
            1 => {
                self.revision += 1;
                if let Some(transition) = &mut self.transition {
                    let duration = transition.complete();
                    let revision = self.revision;
                    cx.spawn(async move |_, _| {
                        Timer::after(duration).await;
                        send(Event::Tick(revision));
                    })
                    .detach();
                } else {
                    unsafe { display_status(c"Ready".as_ptr(), false, true) }
                }
            }
            2 => self.status("Accessibility · See Recording", true),
            8 => self.status("Copied · ⌘V to paste", true),
            3 => self.status("Focus changed · Use replay", true),
            4 => self.status("Protected field · paste skipped", true),
            5 | 9 => self.status("Clipboard busy · Use replay", true),
            7 => self.status("Release keys · Use replay", true),
            _ => self.status("Check text · Copy last in Voxa", true),
        }
    }
    fn handle(&mut self, event: Event, cx: &mut Context<Self>) {
        use Event::*;
        use Phase::*;
        match event {
            Status(label) => self.status(label, false),
            Ready(local) => {
                unsafe { model_state(if local { 1 } else { 2 }) };
                self.phase = Idle;
                if self.keys {
                    self.status("Ready to dictate", true)
                } else {
                    self.status("Shortcut conflict", true)
                }
            }
            Removed => {
                unsafe { model_state(3) };
                self.phase = Phase::Failed;
                self.status("Model removed · open Models", true)
            }
            CustomError(message) => {
                unsafe { custom_error(CString::new(message).unwrap_or_default().as_ptr()) };
                self.phase = Phase::Failed;
                self.status("Check GGUF in Models", true);
            }
            Event::Failed => {
                unsafe { model_state(4) };
                self.phase = Phase::Failed;
                self.status("Model failed · open Models", true)
            }
            Key(code @ 14..=16) => {
                if matches!(self.phase, Idle | Phase::Failed) {
                    self.phase = Loading;
                    unsafe { model_state(0) };
                    self.status("Updating model…", false);
                    let job = if code == 16 {
                        Job::Remove(unsafe { speech_index() } as usize)
                    } else {
                        Job::Load {
                            install: code == 15,
                            index: unsafe { speech_index() } as usize,
                        }
                    };
                    if self.jobs.try_send(job).is_err() {
                        send(Event::Failed);
                    }
                }
            }
            Resident(loaded) => unsafe { speech_memory(loaded) },
            Key(22) => {
                let path = take_string(unsafe { meeting_file() });
                if self.phase != Idle {
                    notify_meeting(-1, "Finish the current task first.");
                } else if path.is_none() && !unsafe { microphone() } {
                    notify_meeting(-1, "Allow microphone access, then try again.");
                } else {
                    CANCEL_MEETING.store(false, Ordering::Release);
                    if self
                        .jobs
                        .try_send(Job::Meet(path, language(), unsafe { label_speakers() }))
                        .is_ok()
                    {
                        self.transition = None;
                        self.phase = Meeting;
                        self.revision += 1;
                        unsafe { display_status(c"Meeting".as_ptr(), false, self.last.is_some()) };
                    } else {
                        notify_meeting(-1, "Busy. Try again shortly.");
                    }
                }
            }
            MeetingReady(tx)
                if self.phase == Meeting && !CANCEL_MEETING.load(Ordering::Acquire) =>
            {
                let sink = Sink::new(tx);
                if unsafe { start_audio(std::ptr::from_ref(&*sink).cast()) } {
                    self.sink = Some(sink);
                    notify_meeting(1, "Recording");
                } else {
                    CANCEL_MEETING.store(true, Ordering::Release);
                    notify_meeting(4, "Microphone unavailable");
                }
            }
            Key(code @ (23 | 24)) if self.phase == Meeting => {
                if code == 24 {
                    CANCEL_MEETING.store(true, Ordering::Release);
                }
                if let Some(sink) = self.sink.take() {
                    unsafe { stop_audio() };
                    if sink.failed.load(Ordering::Acquire) {
                        notify_meeting(4, "Audio interrupted. Check transcript for gaps.");
                    }
                    drop(sink);
                }
            }
            Turn(turn) if self.phase == Meeting && !CANCEL_MEETING.load(Ordering::Acquire) => {
                notify_meeting(2, &serde_json::to_string(&turn).unwrap());
            }
            Notes(result) => {
                if self.sink.is_some() {
                    unsafe { stop_audio() };
                    self.sink = None;
                }
                self.phase = Idle;
                if CANCEL_MEETING.load(Ordering::Acquire) {
                    notify_meeting(-1, "Cancelled");
                } else {
                    match result {
                        Ok(notes) => notify_meeting(3, &serde_json::to_string(&notes).unwrap()),
                        Err(e) => notify_meeting(-1, &e),
                    }
                }
            }
            Key(20) if self.phase == Idle => {
                let _ = self.jobs.try_send(Job::Unload);
            }
            Key(21) => {
                let path = take_string(unsafe { import_path() });
                let options = take_string(unsafe { import_options() })
                    .and_then(|s| serde_json::from_slice(s.as_bytes()).ok())
                    .unwrap_or_default();
                if self.phase == Idle
                    && path.is_some_and(|path| {
                        self.jobs
                            .try_send(Job::Import(path, language(), options))
                            .is_ok()
                    })
                {
                    self.phase = Importing;
                } else {
                    unsafe {
                        import_result(
                            std::ptr::null(),
                            c"Busy. Try again shortly.".as_ptr(),
                            c"".as_ptr(),
                            0.,
                            0.,
                        )
                    };
                }
            }
            Imported(result, elapsed) => {
                self.phase = Idle;
                match result {
                    Ok(out) => unsafe {
                        import_result(
                            CString::new(out.raw).unwrap_or_default().as_ptr(),
                            CString::new(out.cleaned).unwrap_or_default().as_ptr(),
                            CString::new(out.language).unwrap_or_default().as_ptr(),
                            out.seconds,
                            elapsed,
                        )
                    },
                    Err(e) => {
                        let reason = match e.as_str() {
                            "Cancelled"
                            | "No speech detected"
                            | "Cannot decode this file"
                            | "Reload the speech model" => e.as_str(),
                            _ => "Could not transcribe audio",
                        };
                        unsafe {
                            import_result(
                                std::ptr::null(),
                                CString::new(reason).unwrap().as_ptr(),
                                c"".as_ptr(),
                                0.,
                                elapsed,
                            )
                        }
                    }
                }
            }
            Key(13) if self.phase == Recording && self.hands_free => self.release(),
            Key(code @ (1 | 13)) if self.phase == Idle => {
                if !unsafe { microphone() } {
                    self.status("Allow microphone access", true);
                    return;
                }
                let (tx, rx) = mpsc::sync_channel(250);
                let sink = Sink::new(tx);
                if !unsafe { start_audio(std::ptr::from_ref(&*sink).cast()) } {
                    self.status("Microphone unavailable", true);
                    return;
                }
                let terms = take_string(unsafe { speech_vocabulary() })
                    .unwrap_or_default()
                    .to_string_lossy()
                    .lines()
                    .map(str::to_owned)
                    .collect();
                if self
                    .jobs
                    .try_send(Job::Record(rx, language(), terms))
                    .is_err()
                {
                    unsafe { stop_audio() };
                    self.status("Restart Voxa", true);
                    return;
                }
                unsafe {
                    begin_media_pause();
                    remember();
                    sound(true);
                };
                self.show_preview = unsafe { preview_allowed() };
                self.hands_free = code == 13;
                self.sink = Some(sink);
                self.phase = Recording;
                self.since = Instant::now();
                self.levels.fill(0.);
                unsafe { watch_escape(true) };
                self.status(
                    if self.hands_free {
                        "Hands-free"
                    } else {
                        "Listening"
                    },
                    false,
                );
            }
            // A chord cancels just the current Fn hold, never hands-free or replay.
            Key(code @ (2 | 18)) if self.phase == Recording && !self.hands_free => {
                if code == 18 {
                    self.stop(true)
                } else {
                    self.release()
                }
            }
            Deliver(id) if self.phase == Delivering && id == self.revision => self.deliver(cx),
            Key(3) if self.phase == Delivering => {
                self.edit = None;
                unsafe { end_edit() };
                unsafe { watch_escape(false) };
                self.phase = Idle;
                self.status("Cancelled", true);
            }
            Key(3) => self.stop(true),
            Key(4) if self.phase == Idle => self.begin_delivery(true),
            Key(5) => {
                if let Some(s) = &self.last {
                    let copied = unsafe { copy_text(s.as_ptr()) };
                    if self.phase == Idle {
                        self.status(
                            if copied {
                                "Copied · ⌘V to paste"
                            } else {
                                "Clipboard unavailable"
                            },
                            true,
                        );
                    }
                }
            }
            Key(7) if self.phase == Idle => {
                if unsafe { microphone() } {
                    self.status("Microphone enabled", true)
                }
            }
            Key(10) if self.phase == Idle => self.status("Ready to dictate", true),
            Key(11) if self.phase == Idle => self.status("Microphone denied", true),
            Polished(text, success, completed) => {
                unsafe { cleanup_state(success) };
                if self.phase.complete() {
                    self.finish(text, false, completed);
                }
            }
            Preview(text) if self.phase == Recording && self.show_preview => {
                let text = text.trim();
                let start = text.char_indices().rev().nth(41).map_or(0, |(i, _)| i);
                self.preview = text[start..].replace(['\r', '\n'], " ");
            }
            Done(result) => {
                if self.phase == Recording {
                    self.stop(true);
                    self.status("Audio interrupted", true)
                }
                if self.phase.complete() {
                    match result {
                        Ok(text) => self.prepare(text),
                        Err(reason) => {
                            unsafe { watch_escape(false) };
                            self.status(
                                match reason.as_str() {
                                    "No speech detected" => "No speech detected",
                                    "No mic audio · Check input" => "No mic audio · Check input",
                                    "Hold Fn a little longer" => "Speak a little longer",
                                    "Mic silent · Check input" => "Mic silent · Check input",
                                    "Mic very quiet · Raise input" => {
                                        "Mic very quiet · Raise input"
                                    }
                                    "Missing model" => "Verify model in Models",
                                    _ => "Transcription failed",
                                },
                                true,
                            )
                        }
                    }
                }
            }
            Tick(revision) if revision == self.revision && self.phase != Meeting => {
                if let Some(sink) = &self.sink {
                    if sink.failed.load(Ordering::Acquire) {
                        self.stop(true)
                    } else if self.release.is_some_and(|(when, at)| {
                        let samples = sink.samples.load(Ordering::Relaxed);
                        tail_complete(
                            when.elapsed(),
                            samples.saturating_sub(at),
                            samples.saturating_sub(sink.last_voice.load(Ordering::Relaxed)),
                        )
                    }) {
                        self.stop(false)
                    } else {
                        self.levels.rotate_left(1);
                        self.levels[11] = (sink.peak.swap(0, Ordering::Relaxed) as f32 / 5000.)
                            .sqrt()
                            .min(1.);
                        cx.spawn(async move |_, _| {
                            Timer::after(Duration::from_millis(50)).await;
                            send(Tick(revision))
                        })
                        .detach();
                    }
                } else {
                    self.transition = None;
                    let notice = self.notice.take();
                    let label = if self.phase == Idle && self.keys {
                        "Ready"
                    } else {
                        notice.unwrap_or("Ready")
                    };
                    unsafe {
                        display_status(
                            CString::new(label).unwrap().as_ptr(),
                            false,
                            self.last.is_some(),
                        )
                    }
                }
            }
            _ => {}
        }
        cx.notify()
    }
}
impl Render for Hud {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let live = self.phase == Phase::Recording;
        let frame = if live {
            Some(indicator::Frame::recording(
                self.since.elapsed(),
                self.levels,
            ))
        } else {
            self.transition.as_ref().map(indicator::Transition::frame)
        };
        let content = if let Some(frame) = frame {
            window.request_animation_frame();
            frame.element().into_any_element()
        } else if let Some(notice) = self.notice {
            div()
                .flex()
                .items_center()
                .h(px(30.))
                .px(px(14.))
                .bg(rgb(indicator::FOREST))
                .rounded_full()
                .text_color(rgb(0xfff7e8))
                .text_size(px(14.))
                .child(notice)
                .into_any_element()
        } else {
            div().into_any_element()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .justify_end()
            .items_center()
            .gap(px(6.))
            .when(live && !self.preview.is_empty(), |view| {
                view.child(
                    div()
                        .max_w(px(436.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .bg(rgb(indicator::FOREST))
                        .rounded_lg()
                        .px(px(12.))
                        .py(px(5.))
                        .text_size(px(14.))
                        .text_color(rgb(0xfff7e8))
                        .child(self.preview.clone()),
                )
            })
            .child(content)
    }
}
// Debug-only fixture for testing the global replay shortcut without recording.
fn sample_transcript() -> Option<CString> {
    (cfg!(debug_assertions) && std::env::args().any(|a| a == "--sample-transcript"))
        .then(|| CString::new("The quick brown fox jumps over the lazy dog.").unwrap())
}
fn main() -> anyhow::Result<()> {
    // Handle --version before integration setup or opening any window.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg.to_str() == Some("--version"))
    {
        println!("voxa {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if integrations::launch()? {
        return Ok(());
    }
    if cfg!(debug_assertions) && std::env::args().nth(1).as_deref() == Some("--test-import") {
        let args: Vec<_> = std::env::args().collect();
        anyhow::ensure!(
            args.len() == 5,
            "Expected model index, language or auto, and audio file"
        );
        let index = args[2].parse::<usize>()?;
        let mut session = if index == 0 {
            engine::reload(0)?
        } else {
            engine::fixture(index)?
        };
        let tagger = bundled_tagger()?;
        let out = import::run(
            &CString::new(args[4].as_str())?,
            &mut session,
            index,
            if args[3] == "auto" { "" } else { &args[3] },
            Some(&tagger),
            &Default::default(),
        )?;
        println!(
            "{} {:.2}s {} -> {}",
            out.language, out.seconds, out.raw, out.cleaned
        );
        return Ok(());
    }
    if cfg!(debug_assertions) && std::env::args().nth(1).as_deref() == Some("--test-tagger") {
        let model = bundled_tagger()?;
        for line in std::io::stdin().lines() {
            let input = line?;
            let (output, success) = tagger::process(
                Some(&model),
                &input,
                &tagger::Options {
                    spoken: true,
                    developer: true,
                    ..Default::default()
                },
            );
            anyhow::ensure!(success, "Cleanup inference failed");
            println!("{output}");
        }
        return Ok(());
    }
    if let Some(path) = std::env::args().nth(1).filter(|p| p.ends_with(".pcm")) {
        return engine::smoke(&path);
    }
    let (tx, events) = async_channel::unbounded();
    EVENTS.set(tx).unwrap();
    let (jobs, rx) = mpsc::sync_channel(1);
    let _ = PREVIEW_JOBS.set(jobs.clone());
    let app = Application::new();
    app.on_reopen(|_| unsafe { open_home() });
    app.run(move |cx| {
        let bounds = Bounds::centered(None, size(px(450.), px(88.)), cx);
        let hud = cx
            .open_window(
                WindowOptions {
                    kind: WindowKind::PopUp,
                    focus: false,
                    show: false,
                    titlebar: None,
                    is_resizable: false,
                    is_movable: false,
                    window_background: WindowBackgroundAppearance::Transparent,
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                move |window, cx| {
                    let RawWindowHandle::AppKit(handle) =
                        HasWindowHandle::window_handle(window).unwrap().as_raw()
                    else {
                        unreachable!()
                    };
                    let keys = unsafe { setup(handle.ns_view.as_ptr()) };
                    if unsafe { model_disabled() } {
                        send(Event::Removed)
                    } else {
                        jobs.try_send(Job::Load {
                            install: false,
                            index: unsafe { speech_index() } as usize,
                        })
                        .unwrap();
                    }
                    cx.new(|_| Hud {
                        release: None,
                        preview: String::new(),
                        show_preview: false,
                        phase: Phase::Loading,
                        notice: None,
                        last: sample_transcript(),
                        edit: None,
                        sink: None,
                        jobs,
                        hands_free: false,
                        duration: Duration::ZERO,
                        raw: CString::default(),
                        stopped: Instant::now(),
                        decoded: Instant::now(),
                        transition: None,
                        levels: [0.; 12],
                        since: Instant::now(),
                        revision: 0,
                        keys,
                    })
                },
            )
            .unwrap();
        unsafe { open_home() };
        cx.spawn(async move |cx| {
            while let Ok(event) = events.recv().await {
                if hud.update(cx, |h, _, cx| h.handle(event, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        thread::spawn(move || worker(rx));
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{AtomicBool, AtomicU32, Ordering, Phase, Sink, mpsc, voxa_audio};
    #[test]
    fn dictation_progress_never_becomes_a_fallback_notice() {
        for (phase, label) in [
            (Phase::Recording, "Listening"),
            (Phase::Processing, "Transcribing…"),
            (Phase::Processing, "Cleaning up…"),
            (Phase::Delivering, "Cleaning up…"),
        ] {
            assert_eq!(phase.overlay_notice(label), None);
        }
        let mut phase = Phase::Processing;
        assert!(phase.complete());
        let error = "Transcription failed";
        assert_eq!(phase.overlay_notice(error), Some(error));
    }

    #[test]
    fn release_tail_observes_real_frames_and_deadline() {
        use super::{Duration, tail_complete};
        assert!(!tail_complete(Duration::from_millis(50), 640, 10000));
        assert!(tail_complete(Duration::from_millis(100), 1280, 2000));
        assert!(!tail_complete(Duration::from_millis(250), 3840, 640));
        assert!(tail_complete(Duration::from_millis(450), 0, 0));
    }
    #[test]
    fn only_released_recordings_deliver_once() {
        for mut phase in [
            Phase::Recording,
            Phase::Cancelled,
            Phase::Processing,
            Phase::Idle,
        ] {
            let expected = phase == Phase::Processing;
            assert_eq!(phase.complete(), expected);
            assert_eq!(phase, Phase::Idle);
            assert!(!phase.complete());
        }
    }
    #[test]
    fn callback_preserves_samples_and_flags_overflow() {
        let (tx, rx) = mpsc::sync_channel(1);
        let sink = Sink {
            tx,
            peak: AtomicU32::new(0),
            samples: AtomicU32::new(0),
            last_voice: AtomicU32::new(0),
            noise: AtomicU32::new(8),
            failed: AtomicBool::new(false),
        };
        let audio = [i16::MIN, 122, 300];
        unsafe { voxa_audio(&sink, audio.as_ptr(), audio.len()) };
        assert_eq!(sink.peak.load(Ordering::Relaxed), 32768);
        assert!(!sink.failed.load(Ordering::Acquire));
        unsafe { voxa_audio(&sink, audio.as_ptr(), audio.len()) };
        assert!(sink.failed.load(Ordering::Acquire));
        let f = rx.recv().unwrap();
        assert_eq!(audio, f.data[..f.len]);
    }
}
