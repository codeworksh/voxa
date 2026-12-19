//! Long-recording (30-minute) stress, memory-pressure and audio-integrity tests.
//!
//! These deterministic tests exercise the full 30-minute canonical PCM budget
//! (`28_800_000` samples = `57_600_000` bytes = `45_000` frames at 16 kHz mono
//! i16) in accelerated wall-clock time without opening a microphone, loading a
//! model or touching the network.
//!
//! What is verified against declared limits:
//! - Sample counts, byte counts, timestamps and duration for 30 minutes of PCM.
//! - Peak heap memory during 57.6 MB streaming capture, retention and replay
//!   versus `DEFAULT_RECORDING_QUEUE` (64 frames) and
//!   `RETENTION_IO_BUFFER_BYTES` (4 KiB).
//! - Nonblocking capture callback responsiveness and deterministic overflow
//!   surfacing (`OverflowPolicy::DropNewestReportLoss`, `!is_intact()`) under a
//!   slow consumer.
//! - Simulated storage and retention caps (`DEFAULT_RETENTION_DURATION`, tight
//!   byte caps, and unwritable roots) failing explicitly without silent
//!   truncation or leaked temporary files.
//! - Bit-exact replay fidelity (FNV-1a 64-bit checksum across all 28.8M
//!   samples) and complete cleanup on success, cancellation, expiry and drop.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    env, fs,
    mem::size_of,
    path::PathBuf,
    process,
    sync::{
        Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use voxa_audio::{
    AudioRecorder, BYTES_PER_SAMPLE, CANONICAL_SAMPLE_RATE_HZ, CaptureConfig, CaptureError,
    CaptureFrame, CaptureSink, DEFAULT_RECORDING_QUEUE, DEFAULT_RETENTION_DURATION, InputSelection,
    MAX_FRAME_SAMPLES, OverflowPolicy, RETENTION_IO_BUFFER_BYTES, RecordingRetention,
    RecoveryAudioStore, RetentionError, RetentionLimit, RetentionLimits, RetentionPolicy,
    SessionError,
};
use voxa_core::{
    AppState, Frame,
    recovery::{RetainError, RetainedAudio},
};
use voxa_platform::{Authorization, Permission, Permissions, Unavailable};

const THIRTY_MINUTES: Duration = Duration::from_secs(30 * 60);
const THIRTY_MINUTE_SAMPLES: u64 = THIRTY_MINUTES.as_secs() * CANONICAL_SAMPLE_RATE_HZ as u64;
const THIRTY_MINUTE_FRAMES: u64 = THIRTY_MINUTE_SAMPLES / MAX_FRAME_SAMPLES as u64;
const THIRTY_MINUTE_BYTES: u64 = THIRTY_MINUTE_SAMPLES * BYTES_PER_SAMPLE;
const DEFAULT_RETENTION_FRAMES: u64 = (DEFAULT_RETENTION_DURATION.as_secs()
    * CANONICAL_SAMPLE_RATE_HZ as u64)
    / MAX_FRAME_SAMPLES as u64;
const DEFAULT_RETENTION_SAMPLES: u64 = DEFAULT_RETENTION_FRAMES * MAX_FRAME_SAMPLES as u64;
const DEFAULT_RETENTION_BYTES: u64 = DEFAULT_RETENTION_SAMPLES * BYTES_PER_SAMPLE;

/// Generous upper bound for peak live heap delta during a 57.6 MB streaming
/// 30-minute capture + retention + replay pass. The declared streaming buffers
/// are `DEFAULT_RECORDING_QUEUE * size_of::<CaptureFrame>()` (~84 KiB) plus
/// `RETENTION_IO_BUFFER_BYTES` (4 KiB); 2 MiB leaves ample headroom for thread
/// and stdlib bookkeeping while proving the 57.6 MB recording is never buffered
/// in memory.
const MAX_STREAMING_PEAK_HEAP_BYTES: usize = 2 * 1024 * 1024;

/// Tracking allocator wrapping `std::alloc::System` so this integration test
/// binary can measure live and peak heap allocations during streaming stress
/// runs without modifying any library crate.
struct TrackingAllocator;

static LIVE_HEAP_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_HEAP_BYTES: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Every method delegates directly to `std::alloc::System` with the
// exact same layout and pointer arguments, only updating relaxed atomic byte
// counters around the system allocator call.
unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Caller upholds `GlobalAlloc::alloc` preconditions for `System`.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE_HEAP_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK_HEAP_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_HEAP_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: Caller upholds `GlobalAlloc::dealloc` preconditions for `System`.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed` preconditions for `System`.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            let live = LIVE_HEAP_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK_HEAP_BYTES.fetch_max(live, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: Caller upholds `GlobalAlloc::realloc` preconditions for `System`.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                let delta = new_size - layout.size();
                let live = LIVE_HEAP_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
                PEAK_HEAP_BYTES.fetch_max(live, Ordering::Relaxed);
            } else {
                LIVE_HEAP_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: TrackingAllocator = TrackingAllocator;

/// Serializes heap-measured tests so concurrent tests in the same binary do not
/// inflate peak heap measurements.
static HEAP_MEASURE_LOCK: Mutex<()> = Mutex::new(());

struct HeapWindow {
    baseline: usize,
}

impl HeapWindow {
    fn start() -> Self {
        let baseline = LIVE_HEAP_BYTES.load(Ordering::Relaxed);
        PEAK_HEAP_BYTES.store(baseline, Ordering::Relaxed);
        Self { baseline }
    }

    fn peak_delta_bytes(&self) -> usize {
        PEAK_HEAP_BYTES
            .load(Ordering::Relaxed)
            .saturating_sub(self.baseline)
    }

    fn live_delta_bytes(&self) -> isize {
        LIVE_HEAP_BYTES.load(Ordering::Relaxed) as isize - self.baseline as isize
    }
}

#[derive(Clone, Copy)]
struct GrantedPermissions;

impl Permissions for GrantedPermissions {
    fn authorization(&self, _: Permission) -> Result<Authorization, Unavailable> {
        Ok(Authorization::Granted)
    }

    fn request_permission(&mut self, _: Permission) -> Result<(), Unavailable> {
        Ok(())
    }
}

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("voxa-long-stress-{label}-{}-{id}", process::id()));
        fs::create_dir(&path).unwrap();
        Self { path }
    }

    fn entries(&self) -> Vec<PathBuf> {
        let mut entries = fs::read_dir(&self.path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        entries.sort();
        entries
    }

    fn assert_empty(&self) {
        assert_eq!(
            self.entries(),
            Vec::<PathBuf>::new(),
            "temporary retention root must be empty after cleanup"
        );
    }

    fn total_file_bytes(&self) -> u64 {
        fn walk(dir: &PathBuf) -> u64 {
            let mut total = 0;
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = fs::symlink_metadata(&path).unwrap();
                if meta.is_dir() {
                    total += walk(&path);
                } else {
                    total += meta.len();
                }
            }
            total
        }
        walk(&self.path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Fast, deterministic synthetic PCM frame generator.
///
/// Produces non-trivial, non-repeating signed 16-bit samples keyed by
/// `(sequence, sample_index)` so every frame in a 30-minute recording has a
/// distinct waveform and any dropped, reordered or corrupted sample changes the
/// checksum.
fn deterministic_frame(config: CaptureConfig, sequence: u64) -> CaptureFrame {
    let len = config.frame_samples.min(MAX_FRAME_SAMPLES);
    let mut frame = Frame {
        data: [0; MAX_FRAME_SAMPLES],
        len,
    };
    let mut state = sequence
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(0xD1B5_4A32_D192_ED03);
    for sample in &mut frame.data[..len] {
        // SplitMix64 step scaled to a realistic speech-like amplitude range.
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        *sample = ((z >> 48) as i16) / 2;
    }
    let start_sample = sequence.saturating_mul(config.frame_samples as u64);
    let timestamp = Duration::from_nanos(
        start_sample.saturating_mul(1_000_000_000) / config.sample_rate_hz.max(1) as u64,
    );
    CaptureFrame {
        frame,
        sequence,
        timestamp,
    }
}

/// Streaming FNV-1a 64-bit hasher over canonical little-endian PCM samples.
struct PcmChecksum(u64);

impl PcmChecksum {
    const OFFSET_BASIS: u64 = 0xCBF2_9CE4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01B3;

    fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }

    fn update(&mut self, samples: &[i16]) {
        for sample in samples {
            for byte in sample.to_le_bytes() {
                self.0 ^= u64::from(byte);
                self.0 = self.0.wrapping_mul(Self::PRIME);
            }
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

#[test]
fn thirty_minute_lossless_capture_retention_replay_and_cleanup() {
    let _guard = HEAP_MEASURE_LOCK.lock().unwrap();
    let temp = TempRoot::new("lossless-30m");
    let config = CaptureConfig::CANONICAL;

    // Declared streaming memory bounds for comparison.
    let queue_capacity = DEFAULT_RECORDING_QUEUE;
    let queue_budget_bytes = queue_capacity * size_of::<CaptureFrame>();

    let policy = RetentionPolicy::new(
        RetentionLimits::from_duration(THIRTY_MINUTES),
        Duration::from_secs(60 * 60),
    );
    assert_eq!(policy.limits.max_samples, THIRTY_MINUTE_SAMPLES);
    assert_eq!(policy.limits.max_bytes, THIRTY_MINUTE_BYTES);

    let started = Instant::now();
    let heap = HeapWindow::start();

    let (sink, receiver, meter) =
        voxa_audio::capture_queue_with_meter(queue_capacity, voxa_audio::MeterConfig::default())
            .unwrap();

    let producer = thread::spawn(move || {
        let mut expected = PcmChecksum::new();
        for sequence in 0..THIRTY_MINUTE_FRAMES {
            let frame = deterministic_frame(config, sequence);
            expected.update(frame.samples());
            while sink.metrics().queue_depth + 2 >= sink.metrics().capacity {
                thread::yield_now();
            }
            assert!(
                sink.offer(frame),
                "lossless 30-minute stream unexpectedly dropped frame {sequence}"
            );
        }
        (sink.metrics(), expected.finish())
    });

    let mut retention = RecordingRetention::start(&temp.path, policy).unwrap();
    let mut received_frames = 0u64;
    let mut received_samples = 0u64;
    let mut consumer_checksum = PcmChecksum::new();

    loop {
        match receiver.recv() {
            Ok(frame) => {
                assert_eq!(frame.sequence, received_frames);
                assert_eq!(frame.timestamp, Duration::from_millis(received_frames * 40));
                assert_eq!(frame.len(), MAX_FRAME_SAMPLES);
                consumer_checksum.update(frame.samples());
                retention.append_frame(&frame).unwrap();
                received_frames += 1;
                received_samples += frame.len() as u64;
            }
            Err(CaptureError::HardwareUnavailable) => break,
            Err(other) => panic!("unexpected capture receive error: {other}"),
        }
    }

    let (capture_metrics, expected_checksum) = producer.join().unwrap();
    retention.seal().unwrap();

    // Verify exact 30-minute sample counts, byte counts, duration and integrity.
    assert_eq!(capture_metrics.offered_frames, THIRTY_MINUTE_FRAMES);
    assert_eq!(capture_metrics.queued_frames, THIRTY_MINUTE_FRAMES);
    assert_eq!(capture_metrics.dropped_frames, 0);
    assert!(capture_metrics.is_intact());
    assert!(capture_metrics.peak_queue_depth <= queue_capacity);
    assert!(
        capture_metrics.max_offer_duration < Duration::from_millis(50),
        "slowest capture offer took {:?}",
        capture_metrics.max_offer_duration
    );
    assert_eq!(received_frames, THIRTY_MINUTE_FRAMES);
    assert_eq!(received_samples, THIRTY_MINUTE_SAMPLES);
    assert_eq!(consumer_checksum.finish(), expected_checksum);
    assert!(meter.latest().is_some(), "live meter should have readings");

    assert_eq!(retention.retained_samples(), THIRTY_MINUTE_SAMPLES);
    assert_eq!(retention.retained_bytes(), THIRTY_MINUTE_BYTES);
    assert_eq!(retention.retained_duration(), THIRTY_MINUTES);
    assert_eq!(retention.remaining_capacity_bytes(), 0);
    assert_eq!(temp.total_file_bytes(), THIRTY_MINUTE_BYTES);

    // Next sample beyond the 30-minute retention cap fails explicitly without
    // modifying or truncating the 30 minutes already retained.
    assert_eq!(retention.append_samples(&[0]), Err(RetentionError::Sealed));

    // Replay the full 30-minute recording twice (simulating worker crash +
    // retry) and verify bit-exact checksum and chunk counts.
    for attempt in 1..=2 {
        let mut replay = retention.replay().unwrap();
        assert_eq!(replay.total_bytes(), THIRTY_MINUTE_BYTES);
        assert_eq!(replay.remaining_samples(), THIRTY_MINUTE_SAMPLES);

        let mut replayed_frames = 0u64;
        let mut replayed_samples = 0u64;
        let mut replay_checksum = PcmChecksum::new();
        while let Some(chunk) = replay.next_chunk().unwrap() {
            assert_eq!(chunk.len, MAX_FRAME_SAMPLES);
            replay_checksum.update(&chunk.data[..chunk.len]);
            replayed_frames += 1;
            replayed_samples += chunk.len as u64;
        }
        assert_eq!(replayed_frames, THIRTY_MINUTE_FRAMES);
        assert_eq!(replayed_samples, THIRTY_MINUTE_SAMPLES);
        assert_eq!(replay.consumed_bytes(), THIRTY_MINUTE_BYTES);
        assert_eq!(replay.remaining_bytes(), 0);
        assert_eq!(
            replay_checksum.finish(),
            expected_checksum,
            "replay attempt {attempt} diverged from original 30-minute PCM"
        );
    }

    let peak_heap_delta = heap.peak_delta_bytes();
    assert!(
        peak_heap_delta <= MAX_STREAMING_PEAK_HEAP_BYTES,
        "peak heap delta {peak_heap_delta} bytes exceeded streaming budget {MAX_STREAMING_PEAK_HEAP_BYTES} bytes for a {THIRTY_MINUTE_BYTES}-byte recording"
    );

    // Complete cleanup removes the 57.6 MB temporary file and its directory.
    retention.cleanup().unwrap();
    assert!(retention.is_cleaned());
    temp.assert_empty();
    assert_eq!(temp.total_file_bytes(), 0);
    drop(retention);
    drop(receiver);
    drop(meter);

    let elapsed = started.elapsed();
    let live_heap_delta = heap.live_delta_bytes();
    eprintln!(
        "30m lossless stress: frames={received_frames}/{THIRTY_MINUTE_FRAMES}, \
         samples={received_samples}, bytes={THIRTY_MINUTE_BYTES}, \
         peak_queue={}/{queue_capacity} (queue_budget={queue_budget_bytes}B, io_buf={RETENTION_IO_BUFFER_BYTES}B), \
         max_offer={:?}, peak_heap_delta={peak_heap_delta}B, live_heap_delta={live_heap_delta}B, \
         checksum={expected_checksum:#018x}, elapsed={elapsed:?}",
        capture_metrics.peak_queue_depth, capture_metrics.max_offer_duration,
    );
}

#[test]
fn thirty_minute_recording_with_slow_worker_surfaces_overflow_and_bounds_queue() {
    let _guard = HEAP_MEASURE_LOCK.lock().unwrap();
    let temp = TempRoot::new("slow-worker-30m");
    let config = CaptureConfig::CANONICAL;
    let queue_capacity = DEFAULT_RECORDING_QUEUE;
    let queue_budget_bytes = queue_capacity * size_of::<CaptureFrame>();

    let started = Instant::now();
    let heap = HeapWindow::start();

    let (sink, receiver, meter) =
        voxa_audio::capture_queue_with_meter(queue_capacity, voxa_audio::MeterConfig::default())
            .unwrap();

    // Producer feeds a full 30-minute stream at maximum callback speed without
    // waiting for the slow worker consumer.
    let producer = thread::spawn(move || {
        let offer_start = Instant::now();
        for sequence in 0..THIRTY_MINUTE_FRAMES {
            let frame = deterministic_frame(config, sequence);
            let _ = sink.offer(frame);
        }
        (sink.metrics(), offer_start.elapsed())
    });

    // Slow consumer drains frames with periodic stalls (simulating a worker
    // falling behind during inference) and retains every accepted frame.
    let mut retention = RecordingRetention::start(
        &temp.path,
        RetentionPolicy::new(
            RetentionLimits::from_duration(THIRTY_MINUTES),
            Duration::from_secs(60 * 60),
        ),
    )
    .unwrap();

    let mut accepted_frames = 0u64;
    let mut accepted_samples = 0u64;
    let mut last_sequence: Option<u64> = None;
    let mut retained_checksum = PcmChecksum::new();

    loop {
        match receiver.recv() {
            Ok(frame) => {
                if let Some(prev) = last_sequence {
                    assert!(
                        frame.sequence > prev,
                        "frame sequences must remain strictly increasing under overflow"
                    );
                }
                assert_eq!(frame.timestamp, Duration::from_millis(frame.sequence * 40));
                // Verify accepted frames are never torn or corrupted.
                let expected = deterministic_frame(config, frame.sequence);
                assert_eq!(frame.samples(), expected.samples());

                retained_checksum.update(frame.samples());
                retention.append_frame(&frame).unwrap();
                last_sequence = Some(frame.sequence);
                accepted_frames += 1;
                accepted_samples += frame.len() as u64;

                // Simulate slow worker backpressure every 16 frames.
                if accepted_frames.is_multiple_of(16) {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            Err(CaptureError::HardwareUnavailable) => break,
            Err(other) => panic!("unexpected receive error: {other}"),
        }
    }

    let (metrics, producer_elapsed) = producer.join().unwrap();
    retention.seal().unwrap();

    // Producer offered all 30 minutes without blocking on the slow worker.
    assert_eq!(metrics.offered_frames, THIRTY_MINUTE_FRAMES);
    assert_eq!(metrics.queued_frames, accepted_frames);
    assert_eq!(
        metrics.offered_frames,
        metrics.queued_frames + metrics.dropped_frames
    );
    assert_eq!(
        CaptureSink::OVERFLOW_POLICY,
        OverflowPolicy::DropNewestReportLoss
    );
    assert!(
        metrics.dropped_frames > 0,
        "slow worker should trigger measurable backpressure overflow"
    );
    assert!(
        !metrics.is_intact(),
        "overflow must be explicitly surfaced via is_intact() == false"
    );
    assert!(metrics.peak_queue_depth <= queue_capacity);
    assert_eq!(receiver.metrics().queue_depth, 0);
    assert!(
        metrics.max_offer_duration < Duration::from_millis(50),
        "capture callback blocked during slow worker backpressure: {:?}",
        metrics.max_offer_duration
    );
    assert!(
        meter.latest().is_some(),
        "live meter must keep updating during queue overflow"
    );

    // Every accepted frame retained on disk replays bit-exactly.
    assert_eq!(retention.retained_samples(), accepted_samples);
    let mut replay_checksum = PcmChecksum::new();
    let mut replayed_samples = 0u64;
    for chunk in retention.replay().unwrap() {
        let frame = chunk.unwrap();
        replay_checksum.update(&frame.data[..frame.len]);
        replayed_samples += frame.len as u64;
    }
    assert_eq!(replayed_samples, accepted_samples);
    assert_eq!(replay_checksum.finish(), retained_checksum.finish());

    let peak_heap_delta = heap.peak_delta_bytes();
    assert!(
        peak_heap_delta <= MAX_STREAMING_PEAK_HEAP_BYTES,
        "slow-worker peak heap delta {peak_heap_delta}B exceeded {MAX_STREAMING_PEAK_HEAP_BYTES}B"
    );

    // Cleanup removes all retained temporary files.
    retention.cleanup().unwrap();
    temp.assert_empty();

    eprintln!(
        "30m slow-worker stress: offered={}, queued={}, dropped={}, intact={}, \
         peak_queue={}/{queue_capacity} (queue_budget={queue_budget_bytes}B), \
         max_offer={:?}, producer_elapsed={producer_elapsed:?}, \
         peak_heap_delta={peak_heap_delta}B, total_elapsed={:?}",
        metrics.offered_frames,
        metrics.queued_frames,
        metrics.dropped_frames,
        metrics.is_intact(),
        metrics.peak_queue_depth,
        metrics.max_offer_duration,
        started.elapsed(),
    );
}

#[test]
fn simulated_storage_and_retention_limits_fail_explicitly_without_truncation_or_leaks() {
    let temp = TempRoot::new("storage-limits");
    let config = CaptureConfig::CANONICAL;

    // 1. Default 10-minute retention policy fed a 30-minute stream stops at
    //    exactly 10 minutes without corrupting or truncating retained audio.
    let mut default_retention =
        RecordingRetention::start(&temp.path, RetentionPolicy::default()).unwrap();
    let mut expected_10m_checksum = PcmChecksum::new();
    let mut accepted_10m_frames = 0u64;
    let mut first_limit_error = None;

    for sequence in 0..THIRTY_MINUTE_FRAMES {
        let frame = deterministic_frame(config, sequence);
        match default_retention.append_frame(&frame) {
            Ok(()) => {
                expected_10m_checksum.update(frame.samples());
                accepted_10m_frames += 1;
            }
            Err(err) => {
                first_limit_error = Some(err);
                break;
            }
        }
    }

    assert_eq!(accepted_10m_frames, DEFAULT_RETENTION_FRAMES);
    assert_eq!(
        first_limit_error,
        Some(RetentionError::LimitExceeded(RetentionLimit::Bytes))
    );
    assert_eq!(
        default_retention.retained_samples(),
        DEFAULT_RETENTION_SAMPLES
    );
    assert_eq!(default_retention.retained_bytes(), DEFAULT_RETENTION_BYTES);
    assert_eq!(
        default_retention.retained_duration(),
        DEFAULT_RETENTION_DURATION
    );
    assert_eq!(default_retention.remaining_capacity_bytes(), 0);

    default_retention.seal().unwrap();
    assert_eq!(temp.total_file_bytes(), DEFAULT_RETENTION_BYTES);
    let mut replay_10m_checksum = PcmChecksum::new();
    let mut replay_10m_samples = 0u64;
    for chunk in default_retention.replay().unwrap() {
        let frame = chunk.unwrap();
        replay_10m_checksum.update(&frame.data[..frame.len]);
        replay_10m_samples += frame.len as u64;
    }
    assert_eq!(replay_10m_samples, DEFAULT_RETENTION_SAMPLES);
    assert_eq!(replay_10m_checksum.finish(), expected_10m_checksum.finish());
    default_retention.cleanup().unwrap();
    temp.assert_empty();

    // 2. Tight simulated storage cap (1 MiB) via RecoveryAudioStore maps
    //    LimitExceeded -> RetainError::Full, keeps prior audio replayable, and
    //    cleans up cleanly on clear/drop.
    let tight_cap_bytes: u64 = 1024 * 1024;
    let tight_policy = RetentionPolicy::new(
        RetentionLimits::from_bytes(tight_cap_bytes),
        Duration::from_secs(60),
    );
    let mut app = AppState::default();
    let session = app.begin_recording().unwrap();
    let mut store = RecoveryAudioStore::new(&temp.path, tight_policy);
    let mut tight_checksum = PcmChecksum::new();
    let mut tight_frames = 0u64;
    let mut hit_full = false;
    for sequence in 0..1_000 {
        let frame = deterministic_frame(config, sequence);
        match store.append(session, frame.samples()) {
            Ok(()) => {
                tight_checksum.update(frame.samples());
                tight_frames += 1;
            }
            Err(RetainError::Full) => {
                hit_full = true;
                break;
            }
            Err(other) => panic!("unexpected retain error: {other:?}"),
        }
    }
    assert!(
        hit_full,
        "tight 1 MiB storage cap must report RetainError::Full"
    );
    let expected_tight_frames = tight_cap_bytes / (MAX_FRAME_SAMPLES as u64 * BYTES_PER_SAMPLE);
    assert_eq!(tight_frames, expected_tight_frames);
    assert_eq!(
        store.retained_samples(session),
        expected_tight_frames * MAX_FRAME_SAMPLES as u64
    );
    assert!(temp.total_file_bytes() <= tight_cap_bytes);

    let mut replayed_tight = PcmChecksum::new();
    let mut replayed_tight_samples = 0u64;
    store
        .replay(session, &mut |samples| {
            replayed_tight.update(samples);
            replayed_tight_samples += samples.len() as u64;
        })
        .unwrap();
    assert_eq!(replayed_tight_samples, store.retained_samples(session));
    assert_eq!(replayed_tight.finish(), tight_checksum.finish());

    store.clear(session);
    assert_eq!(store.active_sessions(), 0);
    temp.assert_empty();

    // 3. Simulated unwritable / missing storage root fails explicitly without
    //    panicking or leaking files.
    let missing_root = temp.path.join("does-not-exist");
    assert!(matches!(
        RecordingRetention::start(&missing_root, RetentionPolicy::default()),
        Err(RetentionError::Io(_))
    ));
    let mut missing_store = RecoveryAudioStore::new(&missing_root, RetentionPolicy::default());
    assert_eq!(
        missing_store.append(session, &[1, 2, 3]),
        Err(RetainError::Io)
    );
    assert_eq!(missing_store.active_sessions(), 0);
    temp.assert_empty();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let readonly_root = temp.path.join("readonly-root");
        fs::create_dir(&readonly_root).unwrap();
        fs::set_permissions(&readonly_root, fs::Permissions::from_mode(0o500)).unwrap();
        let mut readonly_store =
            RecoveryAudioStore::new(&readonly_root, RetentionPolicy::default());
        assert_eq!(
            readonly_store.append(session, &[1, 2, 3]),
            Err(RetainError::Io)
        );
        assert_eq!(readonly_store.active_sessions(), 0);
        // Restore write permission before cleanup removes the test directory.
        fs::set_permissions(&readonly_root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir(&readonly_root).unwrap();
    }
    temp.assert_empty();

    // 4. Expiry and Drop cleanup leave zero leaked temp files.
    let expiry_policy = RetentionPolicy::new(
        RetentionLimits::from_bytes(64 * 1024),
        Duration::from_secs(30),
    );
    let mut expiring = RecordingRetention::start(&temp.path, expiry_policy).unwrap();
    expiring.append_samples(&[42; MAX_FRAME_SAMPLES]).unwrap();
    let expired_at = expiring.started_at() + Duration::from_secs(30);
    assert_eq!(expiring.cleanup_if_expired_at(expired_at), Ok(true));
    assert!(expiring.is_cleaned());
    temp.assert_empty();

    {
        let mut dropped = RecordingRetention::start(&temp.path, expiry_policy).unwrap();
        dropped.append_samples(&[-17; MAX_FRAME_SAMPLES]).unwrap();
        assert_eq!(temp.entries().len(), 1);
    }
    temp.assert_empty();

    eprintln!(
        "storage/retention limits: default_10m={DEFAULT_RETENTION_BYTES}B ({DEFAULT_RETENTION_FRAMES} frames), \
         tight_1m={tight_cap_bytes}B ({tight_frames} frames), zero leaked temp files"
    );
}

#[test]
fn recorder_cancellation_under_backpressure_releases_input_and_preserves_loss_metric() {
    // Exercise AudioRecorder end-to-end with a continuous accelerated backend
    // and DEFAULT_RECORDING_QUEUE, proving cancellation stops cleanly and keeps
    // overflow metrics intact.
    let mut recorder = AudioRecorder::new(
        voxa_audio::TestSignalBackend::new()
            .continuous()
            .with_interval(Duration::ZERO),
    )
    .with_queue_capacity(DEFAULT_RECORDING_QUEUE);

    let recording = recorder
        .start(&GrantedPermissions, &InputSelection::SystemDefault)
        .unwrap();

    // Wait for sustained overflow while consumer is stalled.
    let deadline = Instant::now() + Duration::from_secs(3);
    while recording.overflowed() < 2_000 {
        assert!(
            Instant::now() < deadline,
            "recorder did not surface overflow under stalled consumer"
        );
        thread::sleep(Duration::from_millis(2));
    }

    let metrics = recording.metrics();
    assert_eq!(metrics.capacity, DEFAULT_RECORDING_QUEUE);
    assert_eq!(metrics.peak_queue_depth, DEFAULT_RECORDING_QUEUE);
    assert!(!metrics.is_intact());
    assert!(metrics.max_offer_duration < Duration::from_millis(50));

    recorder.cancel(recording.session()).unwrap();
    assert!(!recorder.is_recording());
    assert!(!recording.is_intact());
    assert_eq!(
        recording.try_recv(),
        Err(SessionError::Ended {
            session: recording.session()
        })
    );
    recording.discard();
    assert_eq!(recording.metrics().queue_depth, 0);
}
