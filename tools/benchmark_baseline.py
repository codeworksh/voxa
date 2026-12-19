#!/usr/bin/env python3
"""Reproducible performance baseline harness for Voxa.

Measures cold and warm startup, recording/streaming ingest latency, transcript
finalization latency, resident/peak RSS memory, and CPU usage across repeated
trials with variance statistics.

Privacy and offline guarantees:
- Never downloads models or accesses the network.
- Never reads personal recordings, user preferences, or history databases.
- Runs legacy binaries with a disposable temporary HOME directory.
- Redacts all output: zero transcripts, audio bytes, usernames, or user paths.
"""

import argparse
import ctypes
import datetime
import getpass
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import statistics
import struct
import subprocess
import sys
import tempfile
import time
import wave

CANONICAL_SAMPLE_RATE = 16_000
CANONICAL_CHANNELS = 1
CANONICAL_SAMPLE_WIDTH = 2
CHUNK_SAMPLES = 640  # 40 ms canonical frame
FRAME_KIND_JSON = 1
FRAME_KIND_PCM = 2
PROTOCOL_VERSION = 1

DEFAULT_DURATIONS = (2.0, 5.0, 15.0)
SAY_SENTENCE = "The quick brown fox jumps over the lazy dog."


class BenchmarkError(RuntimeError):
    """Raised on benchmark harness errors using safe, non-sensitive messages."""


def percentile(sorted_values, pct):
    """Compute linear-interpolated percentile (0..100) on a non-empty sorted list."""
    if not sorted_values:
        raise ValueError("Cannot compute percentile of empty sequence")
    if len(sorted_values) == 1:
        return float(sorted_values[0])
    rank = (pct / 100.0) * (len(sorted_values) - 1)
    lo = int(math.floor(rank))
    hi = int(math.ceil(rank))
    if lo == hi:
        return float(sorted_values[lo])
    frac = rank - lo
    return float(sorted_values[lo] + frac * (sorted_values[hi] - sorted_values[lo]))


def compute_stats(values):
    """Return min, p50, p95, mean, stdev, and variance for a numeric sequence."""
    clean = [float(v) for v in values]
    if not clean:
        return None
    ordered = sorted(clean)
    n = len(ordered)
    mean = statistics.fmean(ordered)
    stdev = statistics.stdev(ordered) if n >= 2 else 0.0
    variance = stdev * stdev
    return {
        "n": n,
        "min": round(ordered[0], 3),
        "p50": round(percentile(ordered, 50.0), 3),
        "p95": round(percentile(ordered, 95.0), 3),
        "mean": round(mean, 3),
        "stdev": round(stdev, 3),
        "variance": round(variance, 3),
    }


def summarize_trials(trials, keys):
    """Aggregate a list of per-trial metric dicts into statistics per key."""
    summary = {}
    for key in keys:
        vals = [t[key] for t in trials if key in t and t[key] is not None]
        if vals:
            summary[key] = compute_stats(vals)
    return summary


# ---------------------------------------------------------------------------
# Privacy redaction
# ---------------------------------------------------------------------------

def _sensitive_tokens():
    tokens = []
    home = os.environ.get("HOME") or os.environ.get("USERPROFILE")
    if home and len(home) > 3:
        tokens.append(home)
    try:
        user = getpass.getuser()
        if user and len(user) > 2:
            tokens.append(f"/Users/{user}")
            tokens.append(f"/home/{user}")
            tokens.append(f"\\Users\\{user}")
    except Exception:
        pass
    return tokens


def redact_value(obj):
    """Recursively scrub user paths from structured output."""
    tokens = _sensitive_tokens()

    def _scrub(value):
        if isinstance(value, str):
            out = value
            for token in tokens:
                if token in out:
                    out = out.replace(token, "<redacted>")
            return out
        if isinstance(value, list):
            return [_scrub(item) for item in value]
        if isinstance(value, dict):
            return {k: _scrub(v) for k, v in value.items()}
        return value

    return _scrub(obj)


# ---------------------------------------------------------------------------
# Environment & hardware metadata (non-identifying)
# ---------------------------------------------------------------------------

def _run_short(cmd):
    try:
        out = subprocess.check_output(cmd, stderr=subprocess.DEVNULL, text=True, timeout=5)
        return out.strip()
    except Exception:
        return None


def collect_environment(repo_root=None):
    """Collect hardware, OS, and toolchain metadata without personal identifiers."""
    system = platform.system()
    arch = platform.machine()
    cpu = platform.processor() or "unknown"
    os_label = platform.platform()
    ram_bytes = None

    if system == "Darwin":
        prod = _run_short(["sw_vers", "-productName"]) or "macOS"
        ver = _run_short(["sw_vers", "-productVersion"]) or platform.mac_ver()[0]
        build = _run_short(["sw_vers", "-buildVersion"])
        os_label = f"{prod} {ver} ({build})" if build else f"{prod} {ver}"
        brand = _run_short(["sysctl", "-n", "machdep.cpu.brand_string"])
        if brand:
            cpu = brand
        mem = _run_short(["sysctl", "-n", "hw.memsize"])
        if mem and mem.isdigit():
            ram_bytes = int(mem)
    elif system == "Linux":
        os_release = Path("/etc/os-release")
        if os_release.is_file():
            for line in os_release.read_text(errors="replace").splitlines():
                if line.startswith("PRETTY_NAME="):
                    os_label = line.split("=", 1)[1].strip().strip('"')
                    break
        cpuinfo = Path("/proc/cpuinfo")
        if cpuinfo.is_file():
            for line in cpuinfo.read_text(errors="replace").splitlines():
                if line.lower().startswith("model name"):
                    cpu = line.split(":", 1)[1].strip()
                    break
        meminfo = Path("/proc/meminfo")
        if meminfo.is_file():
            for line in meminfo.read_text(errors="replace").splitlines():
                if line.startswith("MemTotal:"):
                    parts = line.split()
                    if len(parts) >= 2 and parts[1].isdigit():
                        ram_bytes = int(parts[1]) * 1024
                    break

    rustc = _run_short(["rustc", "--version"]) or "unavailable"
    git_commit = None
    if repo_root is not None:
        git_commit = _run_short(["git", "-C", str(repo_root), "rev-parse", "--short", "HEAD"])

    return redact_value({
        "recorded_utc": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "os": os_label,
        "arch": arch,
        "cpu": cpu,
        "cpu_cores": os.cpu_count() or 0,
        "ram_gib": round(ram_bytes / (1024 ** 3), 2) if ram_bytes else None,
        "rustc": rustc,
        "python": platform.python_version(),
        "git_commit": git_commit or "unknown",
    })


# ---------------------------------------------------------------------------
# Process RSS & CPU sampling (sandbox-safe, stdlib-only)
# ---------------------------------------------------------------------------

_MACOS_LIBPROC = None
_MACOS_TIMEBASE_NS = None


class _ProcTaskInfo(ctypes.Structure):
    _fields_ = [
        ("pti_virtual_size", ctypes.c_uint64),
        ("pti_resident_size", ctypes.c_uint64),
        ("pti_total_user", ctypes.c_uint64),
        ("pti_total_system", ctypes.c_uint64),
        ("pti_threads_user", ctypes.c_uint64),
        ("pti_threads_system", ctypes.c_uint64),
        ("pti_policy", ctypes.c_int32),
        ("pti_faults", ctypes.c_int32),
        ("pti_pageins", ctypes.c_int32),
        ("pti_cow_faults", ctypes.c_int32),
        ("pti_messages_sent", ctypes.c_int32),
        ("pti_messages_received", ctypes.c_int32),
        ("pti_syscalls_mach", ctypes.c_int32),
        ("pti_syscalls_unix", ctypes.c_int32),
        ("pti_csw", ctypes.c_int32),
        ("pti_threadnum", ctypes.c_int32),
        ("pti_numrunning", ctypes.c_int32),
        ("pti_priority", ctypes.c_int32),
    ]


class _MachTimebaseInfo(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


def _init_macos_proc():
    global _MACOS_LIBPROC, _MACOS_TIMEBASE_NS
    if _MACOS_LIBPROC is None:
        _MACOS_LIBPROC = ctypes.CDLL("/usr/lib/libproc.dylib")
        libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
        tb = _MachTimebaseInfo()
        libc.mach_timebase_info(ctypes.byref(tb))
        _MACOS_TIMEBASE_NS = (tb.numer / tb.denom) if tb.denom else 1.0


def sample_live_process(pid):
    """Sample live (rss_mib, cpu_user_ms, cpu_sys_ms) for a running child PID."""
    system = platform.system()
    if system == "Darwin":
        try:
            _init_macos_proc()
            info = _ProcTaskInfo()
            ret = _MACOS_LIBPROC.proc_pidinfo(
                int(pid), 4, 0, ctypes.byref(info), ctypes.sizeof(info)
            )
            if ret == ctypes.sizeof(info):
                rss_mib = info.pti_resident_size / (1024.0 * 1024.0)
                user_ms = (info.pti_total_user * _MACOS_TIMEBASE_NS) / 1e6
                sys_ms = (info.pti_total_system * _MACOS_TIMEBASE_NS) / 1e6
                return rss_mib, user_ms, sys_ms
        except Exception:
            return None, None, None
    elif system == "Linux":
        try:
            rss_mib = None
            status_path = Path(f"/proc/{pid}/status")
            for line in status_path.read_text(errors="replace").splitlines():
                if line.startswith("VmRSS:"):
                    rss_mib = int(line.split()[1]) / 1024.0
                    break
            stat_text = Path(f"/proc/{pid}/stat").read_text(errors="replace")
            fields = stat_text.rsplit(")", 1)[1].split()
            ticks = os.sysconf("SC_CLK_TCK")
            user_ms = (int(fields[11]) / ticks) * 1000.0
            sys_ms = (int(fields[12]) / ticks) * 1000.0
            return rss_mib, user_ms, sys_ms
        except Exception:
            return None, None, None
    return None, None, None


def wait_child_rusage(proc):
    """Wait for a Popen child and return (exit_code, max_rss_mib, user_ms, sys_ms)."""
    if hasattr(os, "wait4"):
        _, status, rusage = os.wait4(proc.pid, 0)
        proc.returncode = os.waitstatus_to_exitcode(status)
        if platform.system() == "Darwin":
            max_rss_mib = rusage.ru_maxrss / (1024.0 * 1024.0)
        else:
            max_rss_mib = rusage.ru_maxrss / 1024.0
        return (
            proc.returncode,
            max_rss_mib,
            rusage.ru_utime * 1000.0,
            rusage.ru_stime * 1000.0,
        )
    rc = proc.wait()
    return rc, None, None, None


# ---------------------------------------------------------------------------
# Deterministic synthetic audio fixtures
# ---------------------------------------------------------------------------

def synthesize_pcm16(duration_s, sample_rate=CANONICAL_SAMPLE_RATE):
    """Generate deterministic speech-like multi-formant mono 16-bit LE PCM bytes.

    Produces a bounded, non-silent waveform with syllable-rate modulation and
    short pauses so it exercises non-zero peak/RMS detection and streaming chunk
    paths identically across macOS, Linux, and Windows.
    """
    total_samples = int(round(duration_s * sample_rate))
    buf = bytearray(total_samples * 2)
    two_pi = 2.0 * math.pi
    inv_sr = 1.0 / sample_rate
    for i in range(total_samples):
        t = i * inv_sr
        phrase_pos = t % 2.0
        if phrase_pos >= 1.75:
            sample = 0
        else:
            env = 0.5 * (1.0 - math.cos(two_pi * 4.0 * phrase_pos))
            pitch = 145.0 + 20.0 * math.sin(two_pi * 0.8 * t)
            wave_val = (
                0.50 * math.sin(two_pi * pitch * t)
                + 0.25 * math.sin(two_pi * 520.0 * t)
                + 0.15 * math.sin(two_pi * 1480.0 * t)
                + 0.10 * math.sin(two_pi * 2460.0 * t)
            )
            sample = int(max(-32767, min(32767, round(wave_val * env * 11_000.0))))
        struct.pack_into("<h", buf, i * 2, sample)
    return bytes(buf)


def tile_pcm16(seed_pcm, duration_s, sample_rate=CANONICAL_SAMPLE_RATE, pause_s=0.25):
    """Deterministically tile or trim canonical PCM16 bytes to exact duration_s."""
    if not seed_pcm or len(seed_pcm) % 2 != 0:
        raise BenchmarkError("Seed PCM must be non-empty 16-bit little-endian mono audio")
    target_bytes = int(round(duration_s * sample_rate)) * 2
    gap = bytes(int(round(pause_s * sample_rate)) * 2)
    out = bytearray()
    while len(out) < target_bytes:
        if out and gap:
            out.extend(gap)
        out.extend(seed_pcm)
    return bytes(out[:target_bytes])


def read_canonical_wav_pcm(wav_path):
    """Read a mono 16 kHz 16-bit WAV file and return its raw PCM16 bytes."""
    with wave.open(str(wav_path), "rb") as w:
        if (
            w.getnchannels() != CANONICAL_CHANNELS
            or w.getsampwidth() != CANONICAL_SAMPLE_WIDTH
            or w.getframerate() != CANONICAL_SAMPLE_RATE
        ):
            raise BenchmarkError("Seed WAV must be mono 16 kHz 16-bit PCM")
        frames = w.readframes(w.getnframes())
    if not frames:
        raise BenchmarkError("Seed WAV contains zero audio frames")
    return frames


def generate_say_seed_pcm(tmp_dir):
    """Generate a synthetic English speech seed via macOS say + afconvert."""
    if platform.system() != "Darwin":
        raise BenchmarkError("--fixture-source say is only supported on macOS")
    aiff = tmp_dir / "seed.aiff"
    wav = tmp_dir / "seed.wav"
    subprocess.run(["say", "-o", str(aiff), SAY_SENTENCE], check=True, timeout=15)
    subprocess.run(
        ["afconvert", str(aiff), str(wav), "-d", "LEI16@16000", "-f", "WAVE", "-c", "1"],
        check=True,
        timeout=15,
    )
    return read_canonical_wav_pcm(wav)


def write_canonical_wav(wav_path, pcm_bytes):
    with wave.open(str(wav_path), "wb") as w:
        w.setnchannels(CANONICAL_CHANNELS)
        w.setsampwidth(CANONICAL_SAMPLE_WIDTH)
        w.setframerate(CANONICAL_SAMPLE_RATE)
        w.writeframes(pcm_bytes)


def generate_fixtures(tmp_dir, durations=DEFAULT_DURATIONS, source="synthetic", seed_wav=None):
    """Create deterministic temporary PCM16 + WAV fixtures and metadata."""
    seed_pcm = None
    if source == "wav":
        if not seed_wav:
            raise BenchmarkError("--seed-wav is required when --fixture-source wav is used")
        seed_pcm = read_canonical_wav_pcm(seed_wav)
    elif source == "say":
        seed_pcm = generate_say_seed_pcm(tmp_dir)
    elif source != "synthetic":
        raise BenchmarkError(f"Unsupported fixture source: {source}")

    fixtures = []
    for dur in durations:
        if source == "synthetic":
            pcm = synthesize_pcm16(dur)
        else:
            pcm = tile_pcm16(seed_pcm, dur)
        tag = f"{int(dur)}s" if float(dur).is_integer() else f"{dur:g}s"
        pcm_path = tmp_dir / f"fixture_{tag}.pcm"
        wav_path = tmp_dir / f"fixture_{tag}.wav"
        pcm_path.write_bytes(pcm)
        write_canonical_wav(wav_path, pcm)
        fixtures.append({
            "label": tag,
            "duration_s": float(dur),
            "source": source,
            "sample_rate_hz": CANONICAL_SAMPLE_RATE,
            "channels": CANONICAL_CHANNELS,
            "samples": len(pcm) // 2,
            "pcm_bytes": len(pcm),
            "sha256": hashlib.sha256(pcm).hexdigest(),
            "pcm_path": pcm_path,
            "wav_path": wav_path,
        })
    return fixtures


def fixture_metadata_only(fixtures):
    """Strip filesystem paths before embedding fixture metadata in reports."""
    return [
        {
            "label": f["label"],
            "duration_s": f["duration_s"],
            "source": f["source"],
            "sample_rate_hz": f["sample_rate_hz"],
            "channels": f["channels"],
            "samples": f["samples"],
            "pcm_bytes": f["pcm_bytes"],
            "sha256": f["sha256"],
        }
        for f in fixtures
    ]


# ---------------------------------------------------------------------------
# Framed voxa-speech protocol client (v1)
# ---------------------------------------------------------------------------

def write_json_frame(stream, payload):
    data = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    stream.write(struct.pack("<BI", FRAME_KIND_JSON, len(data)))
    stream.write(data)
    stream.flush()


def write_pcm_frame(stream, request_id, sequence, pcm_chunk):
    body_len = 8 + 4 + len(pcm_chunk)
    stream.write(struct.pack("<BIQI", FRAME_KIND_PCM, body_len, request_id, sequence))
    stream.write(pcm_chunk)
    stream.flush()


def _read_exact(stream, count):
    buf = bytearray()
    while len(buf) < count:
        chunk = stream.read(count - len(buf))
        if not chunk:
            raise BenchmarkError("Unexpected EOF from speech worker")
        buf.extend(chunk)
    return bytes(buf)


def read_json_frame(stream):
    header = _read_exact(stream, 5)
    kind, length = struct.unpack("<BI", header)
    if kind != FRAME_KIND_JSON:
        raise BenchmarkError(f"Expected JSON frame from worker, got kind={kind}")
    payload = _read_exact(stream, length)
    return json.loads(payload.decode("utf-8"))


def worker_handshake(proc):
    t0 = time.perf_counter()
    write_json_frame(proc.stdin, {
        "type": "client_hello",
        "protocol_version": PROTOCOL_VERSION,
        "max_supported": PROTOCOL_VERSION,
        "client_version": "benchmark-baseline",
    })
    hello = read_json_frame(proc.stdout)
    if hello.get("type") != "worker_hello":
        raise BenchmarkError(f"Unexpected worker handshake response: {hello.get('type')}")
    return (time.perf_counter() - t0) * 1000.0


def worker_load_model(proc, request_id, model_spec):
    t0 = time.perf_counter()
    write_json_frame(proc.stdin, {
        "type": "load_model",
        "request_id": request_id,
        "model": model_spec,
    })
    while True:
        ev = read_json_frame(proc.stdout)
        ev_type = ev.get("type")
        if ev_type == "model_loading":
            continue
        if ev_type == "model_ready":
            return (time.perf_counter() - t0) * 1000.0
        if ev_type == "error":
            raise BenchmarkError(f"Worker model load failed: {ev.get('code', 'unknown')}")
        raise BenchmarkError(f"Unexpected event during model load: {ev_type}")


def worker_transcribe_once(proc, request_id, session_id, model_spec, pcm_bytes, live_preview=False):
    """Run one framed transcription and return (recording_ms, finalization_ms).

    recording_ms covers begin_audio + streaming all canonical 640-sample PCM16
    chunks and receiving audio_ack responses.
    finalization_ms covers end_audio through the terminal final event.
    Transcript text is intentionally never read or stored.
    """
    t_rec_start = time.perf_counter()
    write_json_frame(proc.stdin, {
        "type": "begin_audio",
        "request_id": request_id,
        "model": model_spec,
        "session_id": session_id,
        "format": {
            "sample_rate_hz": CANONICAL_SAMPLE_RATE,
            "channels": CANONICAL_CHANNELS,
            "bits_per_sample": 16,
            "encoding": "pcm_s16le",
        },
        "options": {
            "live_preview": live_preview,
            "language": "en",
            "vocabulary": [],
        },
    })
    ev = read_json_frame(proc.stdout)
    if ev.get("type") != "audio_accepted":
        raise BenchmarkError(f"Worker rejected audio: {ev.get('type')}")

    chunk_bytes = CHUNK_SAMPLES * 2
    seq = 0
    for offset in range(0, len(pcm_bytes), chunk_bytes):
        seq += 1
        chunk = pcm_bytes[offset : offset + chunk_bytes]
        write_pcm_frame(proc.stdin, request_id, seq, chunk)
        while True:
            ack = read_json_frame(proc.stdout)
            ack_type = ack.get("type")
            if ack_type == "audio_ack":
                break
            if ack_type == "partial":
                continue
            if ack_type == "error":
                raise BenchmarkError(f"Worker audio error: {ack.get('code', 'unknown')}")
            raise BenchmarkError(f"Unexpected event during audio stream: {ack_type}")
    recording_ms = (time.perf_counter() - t_rec_start) * 1000.0

    t_fin_start = time.perf_counter()
    write_json_frame(proc.stdin, {
        "type": "end_audio",
        "request_id": request_id,
        "last_sequence": seq,
    })
    while True:
        ev = read_json_frame(proc.stdout)
        ev_type = ev.get("type")
        if ev_type == "partial":
            continue
        if ev_type == "final":
            finalization_ms = (time.perf_counter() - t_fin_start) * 1000.0
            return recording_ms, finalization_ms
        if ev_type == "error":
            raise BenchmarkError(f"Worker finalize error: {ev.get('code', 'unknown')}")
        raise BenchmarkError(f"Unexpected event during finalization: {ev_type}")


# ---------------------------------------------------------------------------
# Benchmark runners
# ---------------------------------------------------------------------------

def benchmark_cli_startup(binary, args, label, runs, env):
    """Measure cold CLI process startup wall time, peak RSS, and CPU time."""
    trials = []
    cmd = [str(binary)] + list(args)
    for _ in range(runs):
        t0 = time.perf_counter()
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=env,
        )
        rc, max_rss, user_ms, sys_ms = wait_child_rusage(proc)
        wall_ms = (time.perf_counter() - t0) * 1000.0
        if rc != 0:
            raise BenchmarkError(f"Startup benchmark {label} exited with code {rc}")
        cpu_total = (user_ms + sys_ms) if (user_ms is not None and sys_ms is not None) else None
        cpu_pct = (cpu_total / wall_ms * 100.0) if (cpu_total is not None and wall_ms > 0) else None
        trials.append({
            "startup_ms": wall_ms,
            "peak_rss_mib": max_rss,
            "cpu_user_ms": user_ms,
            "cpu_sys_ms": sys_ms,
            "cpu_total_ms": cpu_total,
            "cpu_percent": cpu_pct,
        })
    return {
        "label": label,
        "mode": "cold_cli_startup",
        "runs": runs,
        "summary": summarize_trials(
            trials,
            ["startup_ms", "peak_rss_mib", "cpu_user_ms", "cpu_sys_ms", "cpu_total_ms", "cpu_percent"],
        ),
    }


def benchmark_speech_worker(binary, engine_args, model_spec, label, fixtures, runs, warmup, env):
    """Measure cold and warm voxa-speech runs with separate recording/finalization timing."""
    cmd = [str(binary)] + list(engine_args)
    results = []

    # Cold runs: fresh process per trial for each fixture duration
    for fx in fixtures:
        pcm = fx["pcm_path"].read_bytes()
        cold_trials = []
        for idx in range(runs):
            t_spawn = time.perf_counter()
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                env=env,
                bufsize=0,
            )
            try:
                handshake_ms = worker_handshake(proc)
                startup_ms = (time.perf_counter() - t_spawn) * 1000.0
                model_load_ms = worker_load_model(proc, 1, model_spec)
                idle_rss, _, _ = sample_live_process(proc.pid)
                rec_ms, fin_ms = worker_transcribe_once(proc, 2, idx + 1, model_spec, pcm)
                active_rss, _, _ = sample_live_process(proc.pid)
            finally:
                try:
                    proc.stdin.close()
                except Exception:
                    pass
                rc, peak_rss, user_ms, sys_ms = wait_child_rusage(proc)
                try:
                    proc.stdout.close()
                except Exception:
                    pass
            total_wall_ms = (time.perf_counter() - t_spawn) * 1000.0
            if rc != 0:
                raise BenchmarkError(f"Worker {label} cold run exited with code {rc}")
            cpu_total = (user_ms + sys_ms) if (user_ms is not None and sys_ms is not None) else None
            cpu_pct = (cpu_total / total_wall_ms * 100.0) if (cpu_total is not None and total_wall_ms > 0) else None
            cold_trials.append({
                "startup_ms": startup_ms,
                "handshake_ms": handshake_ms,
                "model_load_ms": model_load_ms,
                "recording_ms": rec_ms,
                "finalization_ms": fin_ms,
                "total_latency_ms": rec_ms + fin_ms,
                "rtf": fin_ms / (fx["duration_s"] * 1000.0),
                "idle_rss_mib": idle_rss,
                "active_rss_mib": active_rss,
                "peak_rss_mib": peak_rss,
                "cpu_total_ms": cpu_total,
                "cpu_percent": cpu_pct,
            })
        results.append({
            "component": label,
            "temperature": "cold",
            "fixture": fx["label"],
            "duration_s": fx["duration_s"],
            "runs": runs,
            "summary": summarize_trials(
                cold_trials,
                [
                    "startup_ms",
                    "model_load_ms",
                    "recording_ms",
                    "finalization_ms",
                    "total_latency_ms",
                    "rtf",
                    "idle_rss_mib",
                    "active_rss_mib",
                    "peak_rss_mib",
                    "cpu_total_ms",
                    "cpu_percent",
                ],
            ),
        })

    # Warm runs: single persistent worker process with resident model
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
        bufsize=0,
    )
    try:
        worker_handshake(proc)
        worker_load_model(proc, 1, model_spec)
        idle_rss, _, _ = sample_live_process(proc.pid)
        req_id = 2
        session_id = 1
        first_pcm = fixtures[0]["pcm_path"].read_bytes()
        for _ in range(warmup):
            worker_transcribe_once(proc, req_id, session_id, model_spec, first_pcm)
            req_id += 1
            session_id += 1

        for fx in fixtures:
            pcm = fx["pcm_path"].read_bytes()
            warm_trials = []
            for _ in range(runs):
                _, u0, s0 = sample_live_process(proc.pid)
                rec_ms, fin_ms = worker_transcribe_once(proc, req_id, session_id, model_spec, pcm)
                req_id += 1
                session_id += 1
                active_rss, u1, s1 = sample_live_process(proc.pid)
                total_ms = rec_ms + fin_ms
                cpu_total = (
                    max(0.0, (u1 - u0) + (s1 - s0))
                    if None not in (u0, s0, u1, s1)
                    else None
                )
                cpu_pct = (cpu_total / total_ms * 100.0) if (cpu_total is not None and total_ms > 0) else None
                warm_trials.append({
                    "recording_ms": rec_ms,
                    "finalization_ms": fin_ms,
                    "total_latency_ms": total_ms,
                    "rtf": fin_ms / (fx["duration_s"] * 1000.0),
                    "idle_rss_mib": idle_rss,
                    "active_rss_mib": active_rss,
                    "cpu_total_ms": cpu_total,
                    "cpu_percent": cpu_pct,
                })
            results.append({
                "component": label,
                "temperature": "warm",
                "fixture": fx["label"],
                "duration_s": fx["duration_s"],
                "runs": runs,
                "warmup": warmup,
                "summary": summarize_trials(
                    warm_trials,
                    [
                        "recording_ms",
                        "finalization_ms",
                        "total_latency_ms",
                        "rtf",
                        "idle_rss_mib",
                        "active_rss_mib",
                        "cpu_total_ms",
                        "cpu_percent",
                    ],
                ),
            })
    finally:
        try:
            proc.stdin.close()
        except Exception:
            pass
        rc, _, _, _ = wait_child_rusage(proc)
        try:
            proc.stdout.close()
        except Exception:
            pass
    if rc != 0:
        raise BenchmarkError(f"Worker {label} warm process exited with code {rc}")
    return results


def _mcp_rpc(proc, req_id, method, params):
    payload = {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}
    proc.stdin.write(json.dumps(payload, separators=(",", ":")) + "\n")
    proc.stdin.flush()
    line = proc.stdout.readline()
    if not line:
        raise BenchmarkError("Unexpected EOF from legacy voxa mcp process")
    return json.loads(line)


def benchmark_legacy_mcp(binary, model_name, fixtures, audio_dir, runs, warmup, env):
    """Measure cold and warm legacy monolithic voxa via `voxa mcp --audio-dir`.

    Never logs or retains transcript text from responses.
    """
    label = f"legacy-voxa ({model_name})"
    cmd = [str(binary), "mcp", "--audio-dir", str(audio_dir)]
    results = []

    # Cold runs: fresh process per trial for each fixture
    for fx in fixtures:
        cold_trials = []
        for _ in range(runs):
            t_spawn = time.perf_counter()
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                env=env,
                text=True,
            )
            try:
                _mcp_rpc(proc, 1, "initialize", {})
                startup_ms = (time.perf_counter() - t_spawn) * 1000.0
                idle_rss, _, _ = sample_live_process(proc.pid)
                t_call = time.perf_counter()
                resp = _mcp_rpc(proc, 2, "tools/call", {
                    "name": "transcribe",
                    "arguments": {
                        "file": fx["wav_path"].name,
                        "model": model_name,
                        "language": "en",
                    },
                })
                fin_ms = (time.perf_counter() - t_call) * 1000.0
                if resp.get("result", {}).get("isError"):
                    raise BenchmarkError(
                        f"Legacy transcribe failed for {model_name}/{fx['label']} "
                        "(ensure model weights exist and fixture contains speech)"
                    )
                active_rss, _, _ = sample_live_process(proc.pid)
            finally:
                try:
                    proc.stdin.close()
                except Exception:
                    pass
                rc, peak_rss, user_ms, sys_ms = wait_child_rusage(proc)
                try:
                    proc.stdout.close()
                except Exception:
                    pass
            total_wall_ms = (time.perf_counter() - t_spawn) * 1000.0
            if rc != 0:
                raise BenchmarkError(f"Legacy {label} cold run exited with code {rc}")
            cpu_total = (user_ms + sys_ms) if (user_ms is not None and sys_ms is not None) else None
            cpu_pct = (cpu_total / total_wall_ms * 100.0) if (cpu_total is not None and total_wall_ms > 0) else None
            cold_trials.append({
                "startup_ms": startup_ms,
                "finalization_ms": fin_ms,
                "total_latency_ms": startup_ms + fin_ms,
                "rtf": fin_ms / (fx["duration_s"] * 1000.0),
                "idle_rss_mib": idle_rss,
                "active_rss_mib": active_rss,
                "peak_rss_mib": peak_rss,
                "cpu_total_ms": cpu_total,
                "cpu_percent": cpu_pct,
            })
        results.append({
            "component": label,
            "temperature": "cold",
            "fixture": fx["label"],
            "duration_s": fx["duration_s"],
            "runs": runs,
            "notes": "Cold process: finalization_ms includes model load, decode, and bundled tagger cleanup.",
            "summary": summarize_trials(
                cold_trials,
                [
                    "startup_ms",
                    "finalization_ms",
                    "total_latency_ms",
                    "rtf",
                    "idle_rss_mib",
                    "active_rss_mib",
                    "peak_rss_mib",
                    "cpu_total_ms",
                    "cpu_percent",
                ],
            ),
        })

    # Warm runs: persistent legacy process with resident model
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
        text=True,
    )
    try:
        _mcp_rpc(proc, 1, "initialize", {})
        idle_rss, _, _ = sample_live_process(proc.pid)
        rpc_id = 2
        for _ in range(max(1, warmup)):
            resp = _mcp_rpc(proc, rpc_id, "tools/call", {
                "name": "transcribe",
                "arguments": {
                    "file": fixtures[0]["wav_path"].name,
                    "model": model_name,
                    "language": "en",
                },
            })
            rpc_id += 1
            if resp.get("result", {}).get("isError"):
                raise BenchmarkError(f"Legacy warmup failed for {model_name}")

        for fx in fixtures:
            warm_trials = []
            for _ in range(runs):
                _, u0, s0 = sample_live_process(proc.pid)
                t_call = time.perf_counter()
                resp = _mcp_rpc(proc, rpc_id, "tools/call", {
                    "name": "transcribe",
                    "arguments": {
                        "file": fx["wav_path"].name,
                        "model": model_name,
                        "language": "en",
                    },
                })
                fin_ms = (time.perf_counter() - t_call) * 1000.0
                rpc_id += 1
                if resp.get("result", {}).get("isError"):
                    raise BenchmarkError(f"Legacy warm transcribe failed for {model_name}/{fx['label']}")
                active_rss, u1, s1 = sample_live_process(proc.pid)
                cpu_total = (
                    max(0.0, (u1 - u0) + (s1 - s0))
                    if None not in (u0, s0, u1, s1)
                    else None
                )
                cpu_pct = (cpu_total / fin_ms * 100.0) if (cpu_total is not None and fin_ms > 0) else None
                warm_trials.append({
                    "finalization_ms": fin_ms,
                    "total_latency_ms": fin_ms,
                    "rtf": fin_ms / (fx["duration_s"] * 1000.0),
                    "idle_rss_mib": idle_rss,
                    "active_rss_mib": active_rss,
                    "cpu_total_ms": cpu_total,
                    "cpu_percent": cpu_pct,
                })
            results.append({
                "component": label,
                "temperature": "warm",
                "fixture": fx["label"],
                "duration_s": fx["duration_s"],
                "runs": runs,
                "warmup": max(1, warmup),
                "notes": "Warm resident model: finalization_ms measures decode + bundled tagger cleanup on pre-recorded WAV.",
                "summary": summarize_trials(
                    warm_trials,
                    [
                        "finalization_ms",
                        "total_latency_ms",
                        "rtf",
                        "idle_rss_mib",
                        "active_rss_mib",
                        "cpu_total_ms",
                        "cpu_percent",
                    ],
                ),
            })
    finally:
        try:
            proc.stdin.close()
        except Exception:
            pass
        rc, _, _, _ = wait_child_rusage(proc)
        try:
            proc.stdout.close()
        except Exception:
            pass
    if rc != 0:
        raise BenchmarkError(f"Legacy {label} warm process exited with code {rc}")
    return results


# ---------------------------------------------------------------------------
# Markdown formatting
# ---------------------------------------------------------------------------

def _fmt(stat, unit=""):
    if not stat:
        return "—"
    suffix = f" {unit}" if unit else ""
    return f"{stat['p50']:.2f}{suffix} (±{stat['stdev']:.2f})"


def _fmt_range(stat):
    if not stat:
        return "—"
    return f"{stat['min']:.2f} / {stat['p50']:.2f} / {stat['p95']:.2f} (sd {stat['stdev']:.2f})"


def render_markdown(report):
    """Render structured benchmark report to privacy-safe Markdown tables."""
    env = report["environment"]
    lines = [
        "# Voxa Performance Baseline Report",
        "",
        f"- **Recorded (UTC)**: `{env['recorded_utc']}`",
        f"- **OS**: {env['os']}",
        f"- **CPU / Arch**: {env['cpu']} (`{env['arch']}`, {env['cpu_cores']} cores)",
        f"- **RAM**: {env['ram_gib']} GiB" if env.get("ram_gib") else "- **RAM**: unknown",
        f"- **Rust**: `{env['rustc']}`",
        f"- **Python**: `{env['python']}`",
        f"- **Git commit**: `{env['git_commit']}`",
        "",
        "## Audio Fixtures",
        "",
        "| Fixture | Source | Format | Samples | PCM Bytes | SHA-256 (prefix) |",
        "| --- | --- | --- | ---: | ---: | --- |",
    ]
    for fx in report["fixtures"]:
        lines.append(
            f"| {fx['label']} | `{fx['source']}` | {fx['sample_rate_hz']} Hz, "
            f"{fx['channels']}ch s16le | {fx['samples']} | {fx['pcm_bytes']} | `{fx['sha256'][:16]}` |"
        )

    if report.get("startup"):
        lines.extend([
            "",
            "## Cold CLI Process Startup",
            "",
            "| Binary | Runs | Startup ms (min / p50 / p95 / sd) | Peak RSS (MiB) | CPU Total (ms) | CPU % |",
            "| --- | ---: | --- | --- | --- | --- |",
        ])
        for item in report["startup"]:
            s = item["summary"]
            lines.append(
                f"| `{item['label']}` | {item['runs']} | {_fmt_range(s.get('startup_ms'))} | "
                f"{_fmt(s.get('peak_rss_mib'))} | {_fmt(s.get('cpu_total_ms'))} | {_fmt(s.get('cpu_percent'))} |"
            )

    if report.get("scenarios"):
        lines.extend([
            "",
            "## Recording, Finalization, Memory, and CPU Baselines",
            "",
            "| Component | Temp | Fixture | Runs | Startup (ms) | Recording (ms) | Finalization (ms) | RTF | Idle RSS (MiB) | Active/Peak RSS (MiB) | CPU (ms) | CPU % |",
            "| --- | --- | --- | ---: | --- | --- | --- | --- | --- | --- | --- | --- |",
        ])
        for sc in report["scenarios"]:
            s = sc["summary"]
            rss_stat = s.get("peak_rss_mib") or s.get("active_rss_mib")
            lines.append(
                f"| `{sc['component']}` | {sc['temperature']} | {sc['fixture']} | {sc['runs']} | "
                f"{_fmt(s.get('startup_ms'))} | {_fmt(s.get('recording_ms'))} | "
                f"{_fmt(s.get('finalization_ms'))} | {_fmt(s.get('rtf'))} | "
                f"{_fmt(s.get('idle_rss_mib'))} | {_fmt(rss_stat)} | "
                f"{_fmt(s.get('cpu_total_ms'))} | {_fmt(s.get('cpu_percent'))} |"
            )

    if report.get("skipped"):
        lines.extend(["", "## Skipped Scenarios", ""])
        for note in report["skipped"]:
            lines.append(f"- {note}")

    lines.append("")
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Discovery & CLI entry point
# ---------------------------------------------------------------------------

def _legacy_model_present(legacy_bin, model_name):
    filenames = {
        "parakeet": "parakeet-unified-en-0.6b-Q8_0.gguf",
        "base": "ggml-base.bin",
        "small": "ggml-small.bin",
    }
    fname = filenames.get(model_name)
    if not fname:
        return False
    # Match src/engine.rs fixture_path: current_exe()/../../../../<name>
    fixture_candidate = Path(legacy_bin).resolve().parent.joinpath("..", "..", "..", "..", fname).resolve()
    if fixture_candidate.is_file():
        return True
    home = Path.home()
    for folder in ("Library/Application Support/Voxa/models", "Library/Application Support/hex/models"):
        if (home / folder / fname).is_file():
            return True
    return False


def run_benchmark(args):
    repo_root = Path(__file__).resolve().parents[1]
    durations = [float(x.strip()) for x in args.durations.split(",") if x.strip()]
    if not durations or any(d <= 0 for d in durations):
        raise BenchmarkError("All durations must be positive numbers")

    worker_bin = Path(args.worker_bin) if args.worker_bin else (repo_root / "target/debug/voxa-speech")
    legacy_bin = Path(args.legacy_bin) if args.legacy_bin else (repo_root / "target/debug/Voxa.app/Contents/MacOS/voxa")

    report = {
        "schema_version": 1,
        "environment": collect_environment(repo_root),
        "config": {
            "mode": args.mode,
            "runs": args.runs,
            "warmup": args.warmup,
            "durations_s": durations,
            "fixture_source": args.fixture_source,
        },
        "fixtures": [],
        "startup": [],
        "scenarios": [],
        "skipped": [],
    }

    with tempfile.TemporaryDirectory(prefix="voxa-bench-") as tmp:
        tmp_path = Path(tmp)
        disposable_home = tmp_path / "home"
        disposable_home.mkdir(mode=0o700)
        bench_env = dict(os.environ, HOME=str(disposable_home))

        fixtures = generate_fixtures(
            tmp_path,
            durations=durations,
            source=args.fixture_source,
            seed_wav=args.seed_wav,
        )
        report["fixtures"] = fixture_metadata_only(fixtures)

        if args.mode in ("all", "startup", "worker"):
            if worker_bin.is_file():
                report["startup"].append(
                    benchmark_cli_startup(worker_bin, ["--version"], "voxa-speech --version", args.runs, bench_env)
                )
            else:
                report["skipped"].append("voxa-speech binary not found; skipped worker startup and IPC runs.")

        if args.mode in ("all", "startup", "legacy"):
            if legacy_bin.is_file():
                report["startup"].append(
                    benchmark_cli_startup(legacy_bin, ["--help"], "voxa --help", args.runs, bench_env)
                )
            else:
                report["skipped"].append("Legacy voxa binary not found; skipped legacy startup and model runs.")

        if args.mode in ("all", "worker") and worker_bin.is_file():
            report["scenarios"].extend(
                benchmark_speech_worker(
                    worker_bin,
                    engine_args=[],
                    model_spec={"kind": "parakeet_unified_english"},
                    label="voxa-speech (mock)",
                    fixtures=fixtures,
                    runs=args.runs,
                    warmup=args.warmup,
                    env=bench_env,
                )
            )

        if args.mode in ("all", "legacy") and legacy_bin.is_file():
            models = [m.strip() for m in args.legacy_models.split(",") if m.strip()]
            for model in models:
                if not _legacy_model_present(legacy_bin, model):
                    report["skipped"].append(f"Legacy model '{model}' weights not installed locally; skipped.")
                    continue
                if args.fixture_source == "synthetic":
                    report["skipped"].append(
                        f"Legacy model '{model}' skipped with --fixture-source synthetic "
                        "(pass --fixture-source wav --seed-wav <path> or --fixture-source say for speech decoding)."
                    )
                    continue
                report["scenarios"].extend(
                    benchmark_legacy_mcp(
                        legacy_bin,
                        model_name=model,
                        fixtures=fixtures,
                        audio_dir=tmp_path,
                        runs=args.runs,
                        warmup=args.warmup,
                        env=bench_env,
                    )
                )

    return redact_value(report)


def parse_args(argv=None):
    parser = argparse.ArgumentParser(description="Voxa reproducible performance baseline harness")
    parser.add_argument("--mode", choices=("all", "worker", "legacy", "startup"), default="all")
    parser.add_argument("--worker-bin", default=None, help="Path to voxa-speech binary")
    parser.add_argument("--legacy-bin", default=None, help="Path to legacy Voxa.app/Contents/MacOS/voxa binary")
    parser.add_argument("--legacy-models", default="base,small", help="Comma-separated legacy models (parakeet,base,small)")
    parser.add_argument("--durations", default="2,5,15", help="Comma-separated fixture durations in seconds")
    parser.add_argument("--runs", type=int, default=5, help="Number of measured trials per scenario")
    parser.add_argument("--warmup", type=int, default=1, help="Number of warmup iterations for warm runs")
    parser.add_argument(
        "--fixture-source",
        choices=("synthetic", "wav", "say"),
        default="synthetic",
        help="Deterministic audio fixture generator",
    )
    parser.add_argument("--seed-wav", default=None, help="Canonical 16 kHz mono WAV seed for --fixture-source wav")
    parser.add_argument("--format", choices=("markdown", "json", "both"), default="markdown")
    parser.add_argument("--json", dest="json_out", default=None, help="Write redacted JSON report to file")
    parser.add_argument("--markdown", dest="md_out", default=None, help="Write redacted Markdown report to file")
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_args(argv)
    if args.runs < 1:
        raise BenchmarkError("--runs must be at least 1")
    report = run_benchmark(args)
    md = render_markdown(report)
    js = json.dumps(report, indent=2, sort_keys=True) + "\n"

    if args.json_out:
        Path(args.json_out).write_text(js, encoding="utf-8")
    if args.md_out:
        Path(args.md_out).write_text(md, encoding="utf-8")

    if args.format == "json":
        sys.stdout.write(js)
    elif args.format == "markdown":
        sys.stdout.write(md)
    else:
        sys.stdout.write(md + "\n```json\n" + js + "```\n")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except BenchmarkError as exc:
        sys.stderr.write(f"benchmark_baseline: {exc}\n")
        raise SystemExit(2)
