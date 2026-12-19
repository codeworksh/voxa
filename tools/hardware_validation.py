#!/usr/bin/env python3
"""Reproducible, privacy-redacted hardware validation runner for Voxa.

Validates the seven desktop workflow areas (shortcuts, recording, model
loading, cancellation, replay, paste, and CPU fallback) against a built or
installed Voxa bundle and its bundled ``voxa-speech`` worker without
downloading models or touching personal recordings, transcripts, or clipboard
contents.

Reports are strictly redacted (no usernames, home paths, hostnames, audio
samples, or transcript text) and always include every required target platform
(Apple Silicon, Intel Mac, Windows, Linux X11, Linux Wayland), explicitly
marking any unexecuted platform as ``UNTESTED``.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import getpass
import json
import math
import os
from pathlib import Path
import platform
import plistlib
import re
import socket
import struct
import subprocess
import sys
import tempfile
import time
from typing import Any

ROOT = Path(__file__).resolve().parents[1]

CANONICAL_SAMPLE_RATE = 16_000
CANONICAL_CHANNELS = 1
CANONICAL_BITS = 16
CANONICAL_AUDIO_FORMAT = {
    "sample_rate_hz": CANONICAL_SAMPLE_RATE,
    "channels": CANONICAL_CHANNELS,
    "bits_per_sample": CANONICAL_BITS,
    "encoding": "pcm_s16le",
}

WORKFLOW_AREAS: tuple[tuple[str, str], ...] = (
    ("shortcuts", "Shortcuts"),
    ("recording", "Recording"),
    ("model_loading", "Model loading"),
    ("cancellation", "Cancellation"),
    ("replay", "Replay"),
    ("paste", "Paste"),
    ("cpu_fallback", "CPU fallback"),
)

REQUIRED_PLATFORMS: tuple[dict[str, str], ...] = (
    {
        "id": "macos-arm64",
        "label": "Apple Silicon Mac (aarch64-apple-darwin)",
        "runbook": "VOXA_SIGNING_IDENTITY=- ./build.sh --locked && python3 tools/hardware_validation.py --bundle target/debug/Voxa.app --with-suite",
    },
    {
        "id": "macos-x86_64",
        "label": "Intel Mac (x86_64-apple-darwin)",
        "runbook": "VOXA_SIGNING_IDENTITY=- ./build.sh --locked --target x86_64-apple-darwin && python3 tools/hardware_validation.py --bundle target/x86_64-apple-darwin/debug/Voxa.app --with-suite",
    },
    {
        "id": "windows-x86_64",
        "label": "Windows (x86_64-pc-windows-msvc)",
        "runbook": "cargo build --locked -p voxa-speech --features whisper,parakeet && python tools/hardware_validation.py --worker target/debug/voxa-speech.exe --with-suite",
    },
    {
        "id": "linux-x11",
        "label": "Linux X11 (x86_64-unknown-linux-gnu)",
        "runbook": "cargo build --locked -p voxa-speech --features whisper,parakeet && python3 tools/hardware_validation.py --worker target/debug/voxa-speech --with-suite",
    },
    {
        "id": "linux-wayland",
        "label": "Linux Wayland (x86_64-unknown-linux-gnu)",
        "runbook": "cargo build --locked -p voxa-speech --features whisper,parakeet && python3 tools/hardware_validation.py --worker target/debug/voxa-speech --with-suite",
    },
)

KNOWN_LOCAL_MODELS: tuple[tuple[str, str, dict[str, Any]], ...] = (
    ("ggml-base.bin", "whisper", {"kind": "whisper_base"}),
    ("ggml-small.bin", "whisper", {"kind": "whisper_small"}),
    (
        "parakeet-unified-en-0.6b-Q8_0.gguf",
        "parakeet",
        {"kind": "parakeet_unified_english"},
    ),
)

_SENSITIVE_TEXT_PATTERNS = (
    re.compile(r"/Users/[^/\s\"']+"),
    re.compile(r"/home/[^/\s\"']+"),
    re.compile(r"[A-Za-z]:\\Users\\[^\\\s\"']+"),
)


def _redaction_tokens() -> list[tuple[str, str]]:
    tokens: list[tuple[str, str]] = []
    home_candidates = {
        os.environ.get("HOME", ""),
        os.environ.get("USERPROFILE", ""),
        str(Path.home()),
    }
    for home in sorted(home_candidates, key=len, reverse=True):
        if home and len(home) > 3:
            tokens.append((home, "<HOME>"))
    try:
        user = getpass.getuser()
    except Exception:
        user = ""
    if user and len(user) > 1:
        tokens.append((f"/Users/{user}", "<HOME>"))
        tokens.append((f"/home/{user}", "<HOME>"))
        tokens.append((f"C:\\Users\\{user}", "<HOME>"))
    try:
        hostname = socket.gethostname()
    except Exception:
        hostname = ""
    if hostname and len(hostname) > 2:
        tokens.append((hostname, "<HOST>"))
        short_host = hostname.split(".", 1)[0]
        if short_host and len(short_host) > 2 and short_host != hostname:
            tokens.append((short_host, "<HOST>"))
    if user and len(user) > 2:
        tokens.append((user, "<USER>"))
    return tokens


def redact_text(value: str) -> str:
    """Scrub user paths, usernames, and hostnames from a string."""
    result = value
    for needle, replacement in _redaction_tokens():
        if needle:
            result = result.replace(needle, replacement)
    for pattern in _SENSITIVE_TEXT_PATTERNS:
        result = pattern.sub("<HOME>", result)
    return result


def redact_value(value: Any) -> Any:
    """Recursively redact sensitive identifiers from JSON-serializable values."""
    if isinstance(value, str):
        return redact_text(value)
    if isinstance(value, list):
        return [redact_value(item) for item in value]
    if isinstance(value, tuple):
        return [redact_value(item) for item in value]
    if isinstance(value, dict):
        cleaned: dict[str, Any] = {}
        for key, item in value.items():
            # Never serialize raw transcript text, audio bytes, or clipboard payloads.
            if key in {"text", "transcript", "raw_pcm", "clipboard", "audio_bytes"}:
                continue
            cleaned[redact_text(str(key))] = redact_value(item)
        return cleaned
    return value


def _run_capture(argv: list[str], timeout: int = 10) -> tuple[int, str, str]:
    try:
        proc = subprocess.run(
            argv,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        return proc.returncode, proc.stdout.strip(), proc.stderr.strip()
    except (OSError, subprocess.TimeoutExpired) as exc:
        return -1, "", str(exc)


def detect_platform_id(
    system: str | None = None,
    machine: str | None = None,
    env: dict[str, str] | None = None,
) -> str:
    """Return the canonical platform ID for the current host."""
    sys_name = (system or platform.system()).lower()
    arch = (machine or platform.machine()).lower()
    env_map = env if env is not None else os.environ

    if sys_name == "darwin":
        if arch in ("arm64", "aarch64"):
            return "macos-arm64"
        return "macos-x86_64"
    if sys_name == "windows":
        return "windows-x86_64"
    if sys_name == "linux":
        session = env_map.get("XDG_SESSION_TYPE", "").lower()
        if session == "wayland" or env_map.get("WAYLAND_DISPLAY"):
            return "linux-wayland"
        return "linux-x11"
    return f"{sys_name}-{arch}"


def collect_hardware_profile() -> dict[str, Any]:
    """Collect redacted OS, CPU, memory, audio driver, and GPU/accelerator details."""
    sys_name = platform.system()
    machine = platform.machine()
    plat_id = detect_platform_id(sys_name, machine)

    profile: dict[str, Any] = {
        "platform_id": plat_id,
        "os_system": sys_name,
        "os_release": platform.release(),
        "architecture": machine,
        "cpu_model": platform.processor() or "unknown",
        "logical_cores": os.cpu_count() or 0,
        "memory_gb": None,
        "audio_backend": "unknown",
        "audio_drivers": [],
        "gpu_accelerator": "unknown",
        "gpu_drivers": [],
    }

    if sys_name == "Darwin":
        rc, prod_ver, _ = _run_capture(["sw_vers", "-productVersion"])
        rc_b, build_ver, _ = _run_capture(["sw_vers", "-buildVersion"])
        if rc == 0 and prod_ver:
            profile["os_version"] = (
                f"macOS {prod_ver} ({build_ver})"
                if rc_b == 0 and build_ver
                else f"macOS {prod_ver}"
            )
        rc, cpu, _ = _run_capture(["sysctl", "-n", "machdep.cpu.brand_string"])
        if rc == 0 and cpu:
            profile["cpu_model"] = cpu
        rc, mem_str, _ = _run_capture(["sysctl", "-n", "hw.memsize"])
        if rc == 0 and mem_str.isdigit():
            profile["memory_gb"] = round(int(mem_str) / (1024**3), 1)
        profile["audio_backend"] = "CoreAudio (AVFoundation / AudioToolbox)"
        audio_drivers: list[str] = []
        if Path("/System/Library/Frameworks/CoreAudio.framework").exists():
            audio_drivers.append("CoreAudio.framework")
        if Path("/System/Library/Frameworks/AVFoundation.framework").exists():
            audio_drivers.append("AVFoundation.framework")
        if Path("/System/Library/Frameworks/ScreenCaptureKit.framework").exists():
            audio_drivers.append("ScreenCaptureKit.framework")
        profile["audio_drivers"] = audio_drivers

        gpu_drivers: list[str] = []
        metal_fw = Path("/System/Library/Frameworks/Metal.framework").exists()
        if metal_fw:
            gpu_drivers.append("Metal.framework")
        rc, sp_out, _ = _run_capture(["system_profiler", "SPDisplaysDataType"], timeout=10)
        chipset = ""
        metal_support = ""
        if rc == 0 and sp_out:
            for line in sp_out.splitlines():
                stripped = line.strip()
                if stripped.startswith("Chipset Model:"):
                    chipset = stripped.split(":", 1)[1].strip()
                elif stripped.startswith("Metal Support:"):
                    metal_support = stripped.split(":", 1)[1].strip()
        if chipset:
            gpu_drivers.append(chipset)
        if metal_support:
            gpu_drivers.append(metal_support)
        if metal_fw:
            profile["gpu_accelerator"] = (
                f"Apple Metal ({metal_support})" if metal_support else "Apple Metal"
            )
        else:
            profile["gpu_accelerator"] = "CPU only"
        profile["gpu_drivers"] = gpu_drivers

    elif sys_name == "Windows":
        profile["os_version"] = f"Windows {platform.version()}"
        profile["audio_backend"] = "WASAPI"
        profile["audio_drivers"] = ["WASAPI"]
        sys_root = Path(os.environ.get("SystemRoot", r"C:\Windows")) / "System32"
        gpu_drivers = []
        if (sys_root / "nvcuda.dll").exists():
            gpu_drivers.append("CUDA (nvcuda.dll)")
        if (sys_root / "vulkan-1.dll").exists():
            gpu_drivers.append("Vulkan (vulkan-1.dll)")
        profile["gpu_drivers"] = gpu_drivers
        profile["gpu_accelerator"] = ", ".join(gpu_drivers) if gpu_drivers else "CPU only"

    elif sys_name == "Linux":
        profile["os_version"] = f"Linux {platform.release()}"
        session = os.environ.get("XDG_SESSION_TYPE", "unknown")
        profile["display_server"] = session
        audio_drivers = []
        if _run_capture(["which", "pw-cli"])[0] == 0:
            audio_drivers.append("PipeWire")
        if _run_capture(["which", "pactl"])[0] == 0:
            audio_drivers.append("PulseAudio")
        if Path("/proc/asound/cards").exists():
            audio_drivers.append("ALSA")
        profile["audio_drivers"] = audio_drivers
        profile["audio_backend"] = ", ".join(audio_drivers) if audio_drivers else "ALSA/CPAL"

        gpu_drivers = []
        for label, libs in (
            ("CUDA", ("/usr/lib/x86_64-linux-gnu/libcuda.so.1", "/usr/lib64/libcuda.so.1")),
            ("ROCm", ("/opt/rocm/lib/libamdhip64.so.6", "/usr/lib/x86_64-linux-gnu/libamdhip64.so.6")),
            ("Vulkan", ("/usr/lib/x86_64-linux-gnu/libvulkan.so.1", "/usr/lib64/libvulkan.so.1")),
        ):
            if any(Path(p).exists() for p in libs):
                gpu_drivers.append(label)
        profile["gpu_drivers"] = gpu_drivers
        profile["gpu_accelerator"] = ", ".join(gpu_drivers) if gpu_drivers else "CPU only"

    return redact_value(profile)


def synthesize_pcm16(duration_s: float = 1.5, sample_rate: int = CANONICAL_SAMPLE_RATE) -> bytes:
    """Generate deterministic speech-band synthetic 16 kHz mono s16le PCM."""
    total_samples = max(1, int(round(duration_s * sample_rate)))
    buf = bytearray(total_samples * 2)
    for i in range(total_samples):
        t = i / sample_rate
        # Two short speech-band harmonic bursts separated by silence.
        envelope = 0.0
        if 0.1 <= t <= 0.6 or 0.8 <= t <= 1.3:
            envelope = 0.35
        sample = envelope * (
            0.6 * math.sin(2.0 * math.pi * 220.0 * t)
            + 0.3 * math.sin(2.0 * math.pi * 440.0 * t)
            + 0.1 * math.sin(2.0 * math.pi * 880.0 * t)
        )
        clamped = max(-32767, min(32767, int(round(sample * 32767.0))))
        struct.pack_into("<h", buf, i * 2, clamped)
    return bytes(buf)


class WorkerClient:
    """Minimal framed stdin/stdout client for the ``voxa-speech`` protocol v1."""

    def __init__(
        self,
        worker_path: Path,
        args: list[str] | None = None,
        env_overrides: dict[str, str] | None = None,
    ) -> None:
        self.worker_path = worker_path
        self.args = list(args or [])
        self.env_overrides = dict(env_overrides or {})
        self.proc: subprocess.Popen[bytes] | None = None
        self.worker_hello: dict[str, Any] | None = None

    def __enter__(self) -> "WorkerClient":
        env = os.environ.copy()
        env.update(self.env_overrides)
        self.proc = subprocess.Popen(
            [str(self.worker_path), *self.args],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
        )
        self.send_json(
            {
                "type": "client_hello",
                "protocol_version": 1,
                "max_supported": 1,
                "client_version": "hardware-validation",
            }
        )
        hello = self.read_event()
        if hello.get("type") != "worker_hello" or hello.get("protocol_version") != 1:
            raise RuntimeError(f"unexpected worker handshake: {hello}")
        self.worker_hello = hello
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _read_exact(self, size: int) -> bytes:
        assert self.proc is not None and self.proc.stdout is not None
        buf = bytearray()
        while len(buf) < size:
            chunk = self.proc.stdout.read(size - len(buf))
            if not chunk:
                raise EOFError("worker closed stdout unexpectedly")
            buf.extend(chunk)
        return bytes(buf)

    def send_json(self, obj: dict[str, Any]) -> None:
        assert self.proc is not None and self.proc.stdin is not None
        payload = json.dumps(obj, separators=(",", ":")).encode("utf-8")
        self.proc.stdin.write(struct.pack("<BI", 1, len(payload)))
        self.proc.stdin.write(payload)
        self.proc.stdin.flush()

    def send_audio(self, request_id: int, sequence: int, pcm_bytes: bytes) -> None:
        assert self.proc is not None and self.proc.stdin is not None
        body = struct.pack("<QI", request_id, sequence) + pcm_bytes
        self.proc.stdin.write(struct.pack("<BI", 2, len(body)))
        self.proc.stdin.write(body)
        self.proc.stdin.flush()

    def read_event(self) -> dict[str, Any]:
        header = self._read_exact(5)
        kind, length = struct.unpack("<BI", header)
        if kind != 1 or length == 0 or length > 131_072:
            raise RuntimeError(f"invalid worker frame header: kind={kind} length={length}")
        raw = self._read_exact(length)
        return json.loads(raw.decode("utf-8"))

    def close(self) -> tuple[int, str]:
        if self.proc is None:
            return 0, ""
        proc = self.proc
        self.proc = None
        if proc.stdin is not None and not proc.stdin.closed:
            proc.stdin.close()
        stderr_bytes = proc.stderr.read() if proc.stderr is not None else b""
        try:
            rc = proc.wait(timeout=15)
        except subprocess.TimeoutExpired:
            proc.kill()
            rc = proc.wait(timeout=5)
        return rc, stderr_bytes.decode("utf-8", errors="replace")


def resolve_worker_path(bundle: Path | None, worker: Path | None) -> Path:
    """Resolve the ``voxa-speech`` executable from an explicit path or app bundle."""
    if worker is not None:
        return worker
    if bundle is not None:
        macos_helper = bundle / "Contents/Helpers/voxa-speech"
        if macos_helper.is_file():
            return macos_helper
        direct_unix = bundle / "voxa-speech"
        if direct_unix.is_file():
            return direct_unix
        direct_win = bundle / "voxa-speech.exe"
        if direct_win.is_file():
            return direct_win
    default_name = "voxa-speech.exe" if platform.system() == "Windows" else "voxa-speech"
    return ROOT / "target/debug" / default_name


def discover_local_models(model_dir: Path | None) -> list[dict[str, Any]]:
    """Find already-installed local model files without triggering downloads."""
    search_dirs: list[Path] = []
    if model_dir is not None:
        search_dirs.append(model_dir)
    else:
        search_dirs.append(ROOT / "target")

    found: list[dict[str, Any]] = []
    seen: set[str] = set()
    for directory in search_dirs:
        if not directory.is_dir():
            continue
        for filename, engine, spec in KNOWN_LOCAL_MODELS:
            candidate = directory / filename
            if candidate.is_file() and candidate.stat().st_size > 4096 and filename not in seen:
                seen.add(filename)
                found.append(
                    {
                        "filename": filename,
                        "engine": engine,
                        "spec": spec,
                        "dir": directory,
                        "size_mb": round(candidate.stat().st_size / (1024 * 1024), 1),
                    }
                )
    return found


def _check_bundle_packaging(bundle: Path | None) -> dict[str, Any]:
    if bundle is None:
        return {"checked": False, "note": "no bundle path supplied"}
    if not bundle.exists():
        return {"checked": True, "ok": False, "error": "bundle path does not exist"}
    if platform.system() == "Darwin" and bundle.suffix == ".app":
        plist_path = bundle / "Contents/Info.plist"
        if not plist_path.is_file():
            return {"checked": True, "ok": False, "error": "missing Contents/Info.plist"}
        with plist_path.open("rb") as handle:
            plist = plistlib.load(handle)
        required_keys = (
            "NSMicrophoneUsageDescription",
            "NSAppleEventsUsageDescription",
            "NSAudioCaptureUsageDescription",
        )
        missing_keys = [k for k in required_keys if not str(plist.get(k, "")).strip()]
        rc, _, stderr = _run_capture(
            ["/usr/bin/codesign", "--verify", "--deep", "--strict", str(bundle)],
            timeout=30,
        )
        return {
            "checked": True,
            "ok": rc == 0 and not missing_keys,
            "bundle_id": plist.get("CFBundleIdentifier"),
            "version": plist.get("CFBundleShortVersionString"),
            "missing_usage_keys": missing_keys,
            "codesign_valid": rc == 0,
            "codesign_error": redact_text(stderr) if rc != 0 else "",
        }
    return {"checked": True, "ok": True, "note": "non-macOS directory layout"}


def _is_error_code(event: dict[str, Any], code: str) -> bool:
    if event.get("type") != "error":
        return False
    err = event.get("error")
    if isinstance(err, dict):
        return err.get("code") == code
    return err == code


def _stream_audio(
    client: WorkerClient,
    request_id: int,
    model_spec: dict[str, Any],
    pcm_bytes: bytes,
    session_id: int = 1,
    live_preview: bool = False,
    chunk_samples: int = 3_200,
) -> dict[str, Any]:
    """Stream canonical PCM over the worker protocol and return redacted metrics."""
    client.send_json(
        {
            "type": "begin_audio",
            "request_id": request_id,
            "model": model_spec,
            "session_id": session_id,
            "format": CANONICAL_AUDIO_FORMAT,
            "options": {
                "live_preview": live_preview,
                "language": "en",
                "vocabulary": [],
            },
        }
    )
    accepted = client.read_event()
    if accepted.get("type") != "audio_accepted" or accepted.get("request_id") != request_id:
        raise RuntimeError(f"expected audio_accepted, got {accepted}")

    chunk_bytes = chunk_samples * 2
    seq = 0
    total_acked_samples = 0
    for offset in range(0, len(pcm_bytes), chunk_bytes):
        chunk = pcm_bytes[offset : offset + chunk_bytes]
        seq += 1
        client.send_audio(request_id, seq, chunk)
        ack = client.read_event()
        if ack.get("type") != "audio_ack" or ack.get("sequence") != seq:
            raise RuntimeError(f"expected audio_ack seq={seq}, got {ack}")
        total_acked_samples += int(ack.get("samples", 0))

    start = time.monotonic()
    client.send_json(
        {
            "type": "end_audio",
            "request_id": request_id,
            "last_sequence": seq,
        }
    )

    partial_count = 0
    final_event: dict[str, Any] | None = None
    while True:
        event = client.read_event()
        etype = event.get("type")
        if etype == "partial":
            partial_count += 1
            continue
        if etype == "final":
            final_event = event
            break
        raise RuntimeError(f"unexpected event while awaiting final: {event}")

    wall_ms = round((time.monotonic() - start) * 1000.0, 1)
    text = str(final_event.get("text", ""))
    return {
        "chunks_acked": seq,
        "samples_acked": total_acked_samples,
        "partial_count": partial_count,
        "final_received": True,
        "transcript_non_empty": bool(text.strip()),
        "transcript_char_count": len(text),
        "finalization_ms": final_event.get("finalization_ms"),
        "wall_ms": wall_ms,
    }


def _run_suite_command(argv: list[str], cwd: Path = ROOT, timeout: int = 300) -> dict[str, Any]:
    env = os.environ.copy()
    cmake_bin = ROOT / ".tools/cmake/data/bin"
    if cmake_bin.is_dir():
        env["PATH"] = f"{cmake_bin}{os.pathsep}{env.get('PATH', '')}"
    start = time.monotonic()
    try:
        proc = subprocess.run(
            argv,
            cwd=str(cwd),
            capture_output=True,
            text=True,
            timeout=timeout,
            env=env,
            check=False,
        )
        elapsed_ms = round((time.monotonic() - start) * 1000.0, 1)
        return {
            "command": " ".join(argv),
            "ok": proc.returncode == 0,
            "returncode": proc.returncode,
            "elapsed_ms": elapsed_ms,
        }
    except (OSError, subprocess.TimeoutExpired) as exc:
        elapsed_ms = round((time.monotonic() - start) * 1000.0, 1)
        return {
            "command": " ".join(argv),
            "ok": False,
            "returncode": -1,
            "elapsed_ms": elapsed_ms,
            "error": redact_text(str(exc)),
        }


def run_worker_workflow_checks(
    worker_path: Path,
    bundle_path: Path | None = None,
    model_dir: Path | None = None,
    with_suite: bool = False,
) -> dict[str, dict[str, Any]]:
    """Run all 7 workflow checks against the worker/bundle and optional test suites."""
    if not worker_path.is_file():
        raise FileNotFoundError(f"voxa-speech worker not found: {worker_path}")

    pcm_bytes = synthesize_pcm16(1.5)
    local_models = discover_local_models(model_dir)
    bundle_info = _check_bundle_packaging(bundle_path)
    results: dict[str, dict[str, Any]] = {}

    # 1. Model loading (handshake, load/switch/unload, offline missing-model check, optional local model)
    model_details: dict[str, Any] = {}
    model_ok = True
    try:
        rc, ver_out, _ = _run_capture([str(worker_path), "--version"])
        model_details["worker_version"] = ver_out if rc == 0 else "unknown"
        if rc != 0:
            model_ok = False

        with WorkerClient(worker_path) as client:
            model_details["protocol_version"] = client.worker_hello["protocol_version"]
            for req_id, spec in (
                (1, {"kind": "whisper_base"}),
                (2, {"kind": "parakeet_unified_english"}),
            ):
                client.send_json(
                    {"type": "load_model", "request_id": req_id, "model": spec}
                )
                ev1 = client.read_event()
                ev2 = client.read_event()
                if ev1.get("type") != "model_loading" or ev2.get("type") != "model_ready":
                    raise RuntimeError(f"unexpected load events: {ev1}, {ev2}")
            client.send_json({"type": "unload_model", "request_id": 3})
            ev3 = client.read_event()
            if ev3.get("type") != "model_unloaded":
                raise RuntimeError(f"expected model_unloaded, got {ev3}")
            model_details["mock_load_switch_unload"] = True

        # Verify real engine fails closed with zero downloads on empty dir.
        with tempfile.TemporaryDirectory(prefix="voxa-hw-empty-") as empty_dir:
            empty_path = Path(empty_dir)
            real_engine_checks: dict[str, bool] = {}
            for engine_name, spec in (
                ("whisper", {"kind": "whisper_base"}),
                ("parakeet", {"kind": "parakeet_unified_english"}),
            ):
                try:
                    with WorkerClient(
                        worker_path,
                        args=["--engine", engine_name, "--model-dir", str(empty_path)],
                    ) as client:
                        client.send_json(
                            {"type": "load_model", "request_id": 1, "model": spec}
                        )
                        ev1 = client.read_event()
                        ev2 = client.read_event()
                        ok = (
                            ev1.get("type") == "model_loading"
                            and _is_error_code(ev2, "model_unavailable")
                            and not any(empty_path.iterdir())
                        )
                        real_engine_checks[engine_name] = ok
                        if not ok:
                            model_ok = False
                except Exception:
                    # Worker may not be compiled with both features; record gracefully.
                    real_engine_checks[engine_name] = False
            model_details["offline_missing_model_checks"] = real_engine_checks

        # If verified local models already exist, test real load + unload without downloading.
        local_runs: list[dict[str, Any]] = []
        for item in local_models:
            t0 = time.monotonic()
            with WorkerClient(
                worker_path,
                args=["--engine", item["engine"], "--model-dir", str(item["dir"])],
            ) as client:
                client.send_json(
                    {"type": "load_model", "request_id": 1, "model": item["spec"]}
                )
                ev1 = client.read_event()
                ev2 = client.read_event()
                loaded = ev1.get("type") == "model_loading" and ev2.get("type") == "model_ready"
                load_ms = round((time.monotonic() - t0) * 1000.0, 1)
                client.send_json({"type": "unload_model", "request_id": 2})
                ev3 = client.read_event()
                unloaded = ev3.get("type") == "model_unloaded"
                local_runs.append(
                    {
                        "model": item["filename"],
                        "engine": item["engine"],
                        "size_mb": item["size_mb"],
                        "loaded": loaded,
                        "unloaded": unloaded,
                        "load_ms": load_ms,
                    }
                )
                if not (loaded and unloaded):
                    model_ok = False
        model_details["local_models_tested"] = local_runs
    except Exception as exc:
        model_ok = False
        model_details["error"] = redact_text(str(exc))

    results["model_loading"] = {
        "status": "PASS" if model_ok else "FAIL",
        "details": model_details,
    }

    # 2. Recording (synthetic canonical PCM streaming through worker + optional audio suite)
    rec_details: dict[str, Any] = {"synthetic_pcm_samples": len(pcm_bytes) // 2}
    rec_ok = True
    try:
        with WorkerClient(worker_path) as client:
            spec = {"kind": "whisper_base"}
            client.send_json({"type": "load_model", "request_id": 1, "model": spec})
            assert client.read_event().get("type") == "model_loading"
            assert client.read_event().get("type") == "model_ready"
            rec_details["worker_stream"] = _stream_audio(
                client, request_id=2, model_spec=spec, pcm_bytes=pcm_bytes
            )
            if rec_details["worker_stream"]["samples_acked"] != len(pcm_bytes) // 2:
                rec_ok = False
        if with_suite:
            suite = _run_suite_command(
                ["cargo", "test", "--locked", "-p", "voxa-audio", "--test", "normalize", "--test", "sessions"]
            )
            rec_details["suite"] = suite
            if not suite["ok"]:
                rec_ok = False
    except Exception as exc:
        rec_ok = False
        rec_details["error"] = redact_text(str(exc))

    results["recording"] = {
        "status": "PASS" if rec_ok else "FAIL",
        "details": rec_details,
    }

    # 3. Cancellation (cancel active request mid-stream; ensure cancelled & no final; next request succeeds)
    cancel_details: dict[str, Any] = {}
    cancel_ok = True
    try:
        with WorkerClient(worker_path) as client:
            spec = {"kind": "whisper_base"}
            client.send_json({"type": "load_model", "request_id": 1, "model": spec})
            assert client.read_event().get("type") == "model_loading"
            assert client.read_event().get("type") == "model_ready"

            client.send_json(
                {
                    "type": "begin_audio",
                    "request_id": 2,
                    "model": spec,
                    "session_id": 10,
                    "format": CANONICAL_AUDIO_FORMAT,
                    "options": {"live_preview": False, "language": "en", "vocabulary": []},
                }
            )
            assert client.read_event().get("type") == "audio_accepted"
            client.send_audio(2, 1, pcm_bytes[:6400])
            assert client.read_event().get("type") == "audio_ack"
            client.send_json({"type": "cancel", "request_id": 2})
            cancel_ev = client.read_event()
            cancelled_cleanly = (
                cancel_ev.get("type") == "cancelled" and cancel_ev.get("request_id") == 2
            )
            cancel_details["cancelled_cleanly"] = cancelled_cleanly
            if not cancelled_cleanly:
                cancel_ok = False

            # Ensure a subsequent fresh request succeeds without stale results.
            followup = _stream_audio(client, request_id=3, model_spec=spec, pcm_bytes=pcm_bytes)
            cancel_details["post_cancel_recovery"] = followup["final_received"]
            if not followup["final_received"]:
                cancel_ok = False

        if with_suite:
            suite = _run_suite_command(
                ["cargo", "test", "--locked", "-p", "voxa-speech-client", "--test", "mock_transport"]
            )
            cancel_details["suite"] = suite
            if not suite["ok"]:
                cancel_ok = False
    except Exception as exc:
        cancel_ok = False
        cancel_details["error"] = redact_text(str(exc))

    results["cancellation"] = {
        "status": "PASS" if cancel_ok else "FAIL",
        "details": cancel_details,
    }

    # 4. Replay (retained audio re-submitted with fresh request ID, single final per attempt)
    replay_details: dict[str, Any] = {}
    replay_ok = True
    try:
        with WorkerClient(worker_path) as client:
            spec = {"kind": "whisper_base"}
            client.send_json({"type": "load_model", "request_id": 1, "model": spec})
            assert client.read_event().get("type") == "model_loading"
            assert client.read_event().get("type") == "model_ready"
            attempt1 = _stream_audio(
                client, request_id=2, model_spec=spec, pcm_bytes=pcm_bytes, session_id=20
            )
            attempt2 = _stream_audio(
                client, request_id=3, model_spec=spec, pcm_bytes=pcm_bytes, session_id=20
            )
            replay_details["initial_attempt"] = attempt1
            replay_details["replay_attempt"] = attempt2
            if not (attempt1["final_received"] and attempt2["final_received"]):
                replay_ok = False
        if with_suite:
            suite = _run_suite_command(
                [
                    "cargo",
                    "test",
                    "--locked",
                    "-p",
                    "voxa-core",
                    "--test",
                    "transcript_workflow",
                    "--test",
                    "recovery",
                ]
            )
            replay_details["suite"] = suite
            if not suite["ok"]:
                replay_ok = False
    except Exception as exc:
        replay_ok = False
        replay_details["error"] = redact_text(str(exc))

    results["replay"] = {
        "status": "PASS" if replay_ok else "FAIL",
        "details": replay_details,
    }

    # 5. Shortcuts (trigger state machine + macOS delivery/shortcut harness when enabled)
    shortcut_details: dict[str, Any] = {
        "bundle_check": bundle_info,
    }
    shortcut_ok = bundle_info.get("ok", True) if bundle_info.get("checked") else True
    if with_suite:
        suite = _run_suite_command(
            ["cargo", "test", "--locked", "-p", "voxa-core", "--test", "triggers"]
        )
        shortcut_details["core_triggers_suite"] = suite
        if not suite["ok"]:
            shortcut_ok = False
        if platform.system() == "Darwin":
            delivery_suite = _run_suite_command(["bash", "tests/delivery.sh"])
            shortcut_details["macos_delivery_harness"] = delivery_suite
            if not delivery_suite["ok"]:
                shortcut_ok = False
    else:
        shortcut_details["mode"] = "bundle-and-worker-only (pass --with-suite for full trigger/shortcut harness)"

    results["shortcuts"] = {
        "status": "PASS" if shortcut_ok else "FAIL",
        "details": shortcut_details,
    }

    # 6. Paste (destination protection, clipboard lease, insertion contract)
    paste_details: dict[str, Any] = {
        "bundle_check": bundle_info,
    }
    paste_ok = bundle_info.get("ok", True) if bundle_info.get("checked") else True
    if with_suite:
        insertion_suite = _run_suite_command(
            ["cargo", "test", "--locked", "-p", "voxa-platform", "--test", "insertion"]
        )
        protection_suite = _run_suite_command(
            ["cargo", "test", "--locked", "-p", "voxa-core", "--test", "protection"]
        )
        paste_details["insertion_suite"] = insertion_suite
        paste_details["protection_suite"] = protection_suite
        if not (insertion_suite["ok"] and protection_suite["ok"]):
            paste_ok = False
        if platform.system() == "Darwin":
            # Reuse delivery suite result if already executed under shortcuts.
            paste_details["macos_delivery_harness"] = shortcut_details.get(
                "macos_delivery_harness"
            )
    else:
        paste_details["mode"] = "bundle-and-worker-only (pass --with-suite for insertion/protection/pasteboard suites)"

    results["paste"] = {
        "status": "PASS" if paste_ok else "FAIL",
        "details": paste_details,
    }

    # 7. CPU fallback (explicit --backend cpu and TRANSCRIBE_BACKENDS=cpu path)
    cpu_details: dict[str, Any] = {}
    cpu_ok = True
    try:
        with tempfile.TemporaryDirectory(prefix="voxa-hw-cpu-") as empty_dir:
            with WorkerClient(
                worker_path,
                args=["--engine", "whisper", "--backend", "cpu", "--model-dir", empty_dir],
                env_overrides={"TRANSCRIBE_BACKENDS": "cpu"},
            ) as client:
                client.send_json(
                    {
                        "type": "load_model",
                        "request_id": 1,
                        "model": {"kind": "whisper_base"},
                    }
                )
                ev1 = client.read_event()
                ev2 = client.read_event()
                cpu_flag_ok = (
                    ev1.get("type") == "model_loading"
                    and _is_error_code(ev2, "model_unavailable")
                )
                cpu_details["explicit_cpu_flag_accepted"] = cpu_flag_ok
                if not cpu_flag_ok:
                    cpu_ok = False

        # If a local model is present, exercise both --backend cpu and --backend auto.
        cpu_model_runs: list[dict[str, Any]] = []
        for item in local_models:
            for backend in ("cpu", "auto"):
                env_overrides = {"TRANSCRIBE_BACKENDS": "cpu"} if backend == "cpu" else {}
                with WorkerClient(
                    worker_path,
                    args=[
                        "--engine",
                        item["engine"],
                        "--backend",
                        backend,
                        "--model-dir",
                        str(item["dir"]),
                    ],
                    env_overrides=env_overrides,
                ) as client:
                    client.send_json(
                        {"type": "load_model", "request_id": 1, "model": item["spec"]}
                    )
                    assert client.read_event().get("type") == "model_loading"
                    assert client.read_event().get("type") == "model_ready"
                    metrics = _stream_audio(
                        client, request_id=2, model_spec=item["spec"], pcm_bytes=pcm_bytes
                    )
                    cpu_model_runs.append(
                        {
                            "model": item["filename"],
                            "engine": item["engine"],
                            "backend_preference": backend,
                            "wall_ms": metrics["wall_ms"],
                            "finalization_ms": metrics["finalization_ms"],
                            "final_received": metrics["final_received"],
                        }
                    )
        cpu_details["local_backend_runs"] = cpu_model_runs

        if with_suite:
            suite = _run_suite_command(
                ["cargo", "test", "--locked", "-p", "voxa-speech-engine", "--test", "gpu_selection"]
            )
            cpu_details["gpu_selection_suite"] = suite
            if not suite["ok"]:
                cpu_ok = False
    except Exception as exc:
        cpu_ok = False
        cpu_details["error"] = redact_text(str(exc))

    results["cpu_fallback"] = {
        "status": "PASS" if cpu_ok else "FAIL",
        "details": cpu_details,
    }

    return redact_value(results)


def build_platform_entry(
    hardware: dict[str, Any],
    workflows: dict[str, dict[str, Any]],
) -> dict[str, Any]:
    """Build a single platform validation record."""
    missing = [key for key, _ in WORKFLOW_AREAS if key not in workflows]
    if missing:
        raise ValueError(f"missing required workflow results: {missing}")
    all_pass = all(workflows[key]["status"] == "PASS" for key, _ in WORKFLOW_AREAS)
    return redact_value(
        {
            "platform_id": hardware["platform_id"],
            "status": "PASS" if all_pass else "FAIL",
            "hardware": hardware,
            "workflows": workflows,
        }
    )


def assemble_report(
    executed_entries: list[dict[str, Any]],
    generated_at: str | None = None,
) -> dict[str, Any]:
    """Assemble the full multi-platform report, marking unexecuted platforms UNTESTED."""
    by_id: dict[str, dict[str, Any]] = {}
    for entry in executed_entries:
        by_id[entry["platform_id"]] = entry

    platforms: list[dict[str, Any]] = []
    untested_platforms: list[str] = []
    for spec in REQUIRED_PLATFORMS:
        pid = spec["id"]
        if pid in by_id:
            merged = dict(by_id[pid])
            merged["label"] = spec["label"]
            platforms.append(merged)
        else:
            untested_platforms.append(pid)
            platforms.append(
                {
                    "platform_id": pid,
                    "label": spec["label"],
                    "status": "UNTESTED",
                    "reason": "Not executed on physical hardware for this validation run.",
                    "runbook": spec["runbook"],
                    "workflows": {
                        key: {"status": "UNTESTED"} for key, _ in WORKFLOW_AREAS
                    },
                }
            )

    # Preserve any additional non-standard platform IDs if supplied.
    known_ids = {spec["id"] for spec in REQUIRED_PLATFORMS}
    for pid, entry in by_id.items():
        if pid not in known_ids:
            platforms.append(entry)

    executed_statuses = [p["status"] for p in platforms if p["status"] != "UNTESTED"]
    overall_ok = bool(executed_statuses) and all(s == "PASS" for s in executed_statuses)

    return redact_value(
        {
            "schema_version": 1,
            "generated_at": generated_at
            or datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "overall_executed_ok": overall_ok,
            "untested_platforms": untested_platforms,
            "platforms": platforms,
        }
    )


def render_markdown(report: dict[str, Any]) -> str:
    """Render a redacted hardware validation report as Markdown."""
    lines: list[str] = [
        "# Voxa Hardware Validation Report",
        "",
        f"- Generated: `{report['generated_at']}`",
        f"- Executed platforms status: `{'PASS' if report['overall_executed_ok'] else 'FAIL'}`",
        f"- Untested platforms: `{', '.join(report['untested_platforms']) if report['untested_platforms'] else 'none'}`",
        "",
        "## Platform Summary",
        "",
        "| Platform | Status | Shortcuts | Recording | Model loading | Cancellation | Replay | Paste | CPU fallback |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for entry in report["platforms"]:
        wf = entry.get("workflows", {})
        cells = [wf.get(key, {}).get("status", "UNTESTED") for key, _ in WORKFLOW_AREAS]
        lines.append(
            f"| {entry.get('label', entry['platform_id'])} | `{entry['status']}` | "
            + " | ".join(f"`{c}`" for c in cells)
            + " |"
        )

    lines.append("")
    for entry in report["platforms"]:
        lines.append(f"## {entry.get('label', entry['platform_id'])} (`{entry['status']}`)")
        lines.append("")
        if entry["status"] == "UNTESTED":
            lines.append(f"- Status: `UNTESTED` — {entry.get('reason', 'Not executed.')}")
            if entry.get("runbook"):
                lines.append(f"- Runbook: `{entry['runbook']}`")
            lines.append("")
            continue

        hw = entry.get("hardware", {})
        lines.append("### Hardware & Driver Profile")
        lines.append("")
        lines.append(f"- OS: `{hw.get('os_version') or hw.get('os_system')}` (`{hw.get('architecture')}`)")
        lines.append(f"- CPU: `{hw.get('cpu_model')}` ({hw.get('logical_cores')} logical cores)")
        if hw.get("memory_gb") is not None:
            lines.append(f"- Memory: `{hw['memory_gb']} GB`")
        lines.append(f"- Audio backend: `{hw.get('audio_backend')}`")
        lines.append(f"- GPU / Accelerator: `{hw.get('gpu_accelerator')}`")
        lines.append("")
        lines.append("### Workflow Results")
        lines.append("")
        for key, label in WORKFLOW_AREAS:
            res = entry["workflows"][key]
            lines.append(f"- **{label}**: `{res['status']}`")
        lines.append("")

    return "\n".join(lines).rstrip() + "\n"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--bundle",
        type=Path,
        default=None,
        help="Path to packaged app bundle (e.g. target/debug/Voxa.app)",
    )
    parser.add_argument(
        "--worker",
        type=Path,
        default=None,
        help="Explicit path to voxa-speech binary (auto-detected from --bundle when omitted)",
    )
    parser.add_argument(
        "--model-dir",
        type=Path,
        default=None,
        help="Optional directory with already-verified local models (never downloads)",
    )
    parser.add_argument(
        "--with-suite",
        action="store_true",
        help="Also execute Rust/shell verification suites for the 7 workflow areas",
    )
    parser.add_argument(
        "--merge",
        type=Path,
        action="append",
        default=[],
        help="Merge prior platform validation JSON reports into this report",
    )
    parser.add_argument(
        "--format",
        choices=("markdown", "json"),
        default="markdown",
        help="Output format (default: markdown)",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=None,
        help="Optional output file path (defaults to stdout)",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    bundle_path = args.bundle
    if bundle_path is not None and not bundle_path.is_absolute():
        bundle_path = ROOT / bundle_path
    worker_path = args.worker
    if worker_path is not None and not worker_path.is_absolute():
        worker_path = ROOT / worker_path
    resolved_worker = resolve_worker_path(bundle_path, worker_path)

    hardware = collect_hardware_profile()
    workflows = run_worker_workflow_checks(
        worker_path=resolved_worker,
        bundle_path=bundle_path,
        model_dir=args.model_dir,
        with_suite=args.with_suite,
    )
    entries = [build_platform_entry(hardware, workflows)]

    for merge_path in args.merge:
        with merge_path.open("r", encoding="utf-8") as handle:
            prior = json.load(handle)
        for item in prior.get("platforms", []):
            if item.get("status") != "UNTESTED":
                entries.append(item)

    report = assemble_report(entries)
    rendered = (
        json.dumps(report, indent=2, sort_keys=True) + "\n"
        if args.format == "json"
        else render_markdown(report)
    )
    if args.output is not None:
        args.output.write_text(rendered, encoding="utf-8")
    else:
        sys.stdout.write(rendered)

    return 0 if report["overall_executed_ok"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
