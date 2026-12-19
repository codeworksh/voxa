#!/usr/bin/env python3
"""Deterministic unit tests for tools/hardware_validation.py."""

from __future__ import annotations

import getpass
import json
import os
from pathlib import Path
import socket
import stat
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))

import hardware_validation as hv  # noqa: E402


FAKE_WORKER_SCRIPT = """#!{python}
import json, struct, sys

CANARY = "PRIVATE_SPEECH_CANARY_MUST_NOT_LEAK"

def read_exact(n):
    buf = bytearray()
    while len(buf) < n:
        chunk = sys.stdin.buffer.read(n - len(buf))
        if not chunk:
            return None
        buf.extend(chunk)
    return bytes(buf)

def write_json(obj):
    data = json.dumps(obj, separators=(",", ":")).encode("utf-8")
    sys.stdout.buffer.write(struct.pack("<BI", 1, len(data)))
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()

def main():
    args = sys.argv[1:]
    if args == ["--version"]:
        sys.stdout.write("voxa-speech 0.1.0-fake\\n")
        return 0
    is_real_engine = "--engine" in args
    fail_cancel = os.environ.get("FAKE_FAIL_CANCEL") == "1"

    hdr = read_exact(5)
    if hdr is None:
        return 0
    kind, length = struct.unpack("<BI", hdr)
    assert kind == 1
    hello = json.loads(read_exact(length).decode("utf-8"))
    assert hello["type"] == "client_hello"
    write_json({{
        "type": "worker_hello",
        "protocol_version": 1,
        "min_supported": 1,
        "max_supported": 1,
        "worker_version": "0.1.0-fake",
    }})

    while True:
        hdr = read_exact(5)
        if hdr is None:
            return 0
        kind, length = struct.unpack("<BI", hdr)
        body = read_exact(length)
        if kind == 2:
            req_id, seq = struct.unpack_from("<QI", body, 0)
            samples = (len(body) - 12) // 2
            write_json({{
                "type": "audio_ack",
                "request_id": req_id,
                "sequence": seq,
                "samples": samples,
            }})
            continue
        cmd = json.loads(body.decode("utf-8"))
        ctype = cmd["type"]
        req_id = cmd["request_id"]
        if ctype == "load_model":
            write_json({{"type": "model_loading", "request_id": req_id, "model": cmd["model"]}})
            if is_real_engine:
                write_json({{"type": "error", "request_id": req_id, "error": {{"code": "model_unavailable"}}}})
            else:
                write_json({{
                    "type": "model_ready",
                    "request_id": req_id,
                    "model": cmd["model"],
                    "audio": {{
                        "sample_rate_hz": 16000,
                        "channels": 1,
                        "bits_per_sample": 16,
                        "encoding": "pcm_s16le",
                    }},
                }})
        elif ctype == "unload_model":
            write_json({{"type": "model_unloaded", "request_id": req_id}})
        elif ctype == "begin_audio":
            write_json({{"type": "audio_accepted", "request_id": req_id, "format": cmd["format"]}})
        elif ctype == "cancel":
            if fail_cancel:
                write_json({{"type": "final", "request_id": req_id, "text": CANARY, "finalization_ms": 5}})
            else:
                write_json({{"type": "cancelled", "request_id": req_id}})
        elif ctype == "end_audio":
            write_json({{
                "type": "final",
                "request_id": req_id,
                "text": CANARY,
                "model": {{"kind": "whisper_base"}},
                "language": "en",
                "duration_ms": 1500,
                "finalization_ms": 7,
            }})
    return 0

import os
if __name__ == "__main__":
    raise SystemExit(main())
"""


def _write_fake_worker(directory: Path) -> Path:
    worker = directory / "voxa-speech"
    worker.write_text(FAKE_WORKER_SCRIPT.format(python=sys.executable), encoding="utf-8")
    worker.chmod(worker.stat().st_mode | stat.S_IXUSR)
    return worker


class TestHardwareValidation(unittest.TestCase):
    def test_platform_detection(self):
        self.assertEqual(hv.detect_platform_id("Darwin", "arm64", {}), "macos-arm64")
        self.assertEqual(hv.detect_platform_id("Darwin", "x86_64", {}), "macos-x86_64")
        self.assertEqual(hv.detect_platform_id("Windows", "AMD64", {}), "windows-x86_64")
        self.assertEqual(
            hv.detect_platform_id("Linux", "x86_64", {"XDG_SESSION_TYPE": "x11"}),
            "linux-x11",
        )
        self.assertEqual(
            hv.detect_platform_id("Linux", "x86_64", {"XDG_SESSION_TYPE": "wayland"}),
            "linux-wayland",
        )
        self.assertEqual(
            hv.detect_platform_id("Linux", "x86_64", {"WAYLAND_DISPLAY": "wayland-0"}),
            "linux-wayland",
        )

    def test_redaction_scrubs_paths_user_host_and_private_fields(self):
        home = os.environ.get("HOME") or str(Path.home())
        user = getpass.getuser()
        host = socket.gethostname()
        dirty = {
            "path": f"{home}/Library/Application Support/Voxa/model.bin",
            "unix_path": "/Users/alice/secret.wav",
            "win_path": r"C:\Users\bob\Desktop\notes.txt",
            "host_line": f"Darwin {host} 25.5.0",
            "text": "DO_NOT_SERIALIZE_TRANSCRIPT",
            "transcript": "ALSO_FORBIDDEN",
            "clipboard": "SECRET_CLIPBOARD",
            "safe": "Apple M4 Pro",
        }
        cleaned = hv.redact_value(dirty)
        serialized = json.dumps(cleaned)
        if len(home) > 3:
            self.assertNotIn(home, serialized)
        if len(user) > 2:
            self.assertNotIn(user, serialized)
        if len(host) > 2:
            self.assertNotIn(host, serialized)
        self.assertNotIn("alice", serialized)
        self.assertNotIn("bob", serialized)
        self.assertNotIn("DO_NOT_SERIALIZE_TRANSCRIPT", serialized)
        self.assertNotIn("ALSO_FORBIDDEN", serialized)
        self.assertNotIn("SECRET_CLIPBOARD", serialized)
        self.assertEqual(cleaned["safe"], "Apple M4 Pro")

    def test_synthetic_pcm_is_deterministic_and_canonical(self):
        pcm_a = hv.synthesize_pcm16(1.0)
        pcm_b = hv.synthesize_pcm16(1.0)
        self.assertEqual(pcm_a, pcm_b)
        self.assertEqual(len(pcm_a), 16_000 * 2)
        self.assertNotEqual(pcm_a, bytes(len(pcm_a)))

    def test_untested_platforms_are_explicitly_marked_and_mergeable(self):
        workflows = {key: {"status": "PASS", "details": {}} for key, _ in hv.WORKFLOW_AREAS}
        mac_arm = hv.build_platform_entry(
            {"platform_id": "macos-arm64", "os_version": "macOS 26.5.1", "architecture": "arm64"},
            workflows,
        )
        report = hv.assemble_report([mac_arm], generated_at="2026-12-19T12:00:00Z")
        self.assertTrue(report["overall_executed_ok"])
        self.assertEqual(
            report["untested_platforms"],
            ["macos-x86_64", "windows-x86_64", "linux-x11", "linux-wayland"],
        )
        by_id = {p["platform_id"]: p for p in report["platforms"]}
        self.assertEqual(by_id["macos-arm64"]["status"], "PASS")
        for pid in ("macos-x86_64", "windows-x86_64", "linux-x11", "linux-wayland"):
            self.assertEqual(by_id[pid]["status"], "UNTESTED")
            for key, _ in hv.WORKFLOW_AREAS:
                self.assertEqual(by_id[pid]["workflows"][key]["status"], "UNTESTED")

        # Merging a second platform removes it from untested_platforms without losing others.
        linux_x11 = hv.build_platform_entry(
            {"platform_id": "linux-x11", "os_version": "Linux 6.12", "architecture": "x86_64"},
            workflows,
        )
        merged = hv.assemble_report([mac_arm, linux_x11], generated_at="2026-12-19T12:00:00Z")
        self.assertEqual(
            merged["untested_platforms"],
            ["macos-x86_64", "windows-x86_64", "linux-wayland"],
        )
        md = hv.render_markdown(merged)
        self.assertIn("`UNTESTED`", md)
        self.assertIn("Intel Mac (x86_64-apple-darwin)", md)
        self.assertIn("Windows (x86_64-pc-windows-msvc)", md)
        self.assertIn("Linux Wayland (x86_64-unknown-linux-gnu)", md)

    def test_end_to_end_fake_worker_cli_and_canary_privacy(self):
        with tempfile.TemporaryDirectory() as tmp:
            worker = _write_fake_worker(Path(tmp))
            proc = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/hardware_validation.py"),
                    "--worker",
                    str(worker),
                    "--format",
                    "json",
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertNotIn("PRIVATE_SPEECH_CANARY_MUST_NOT_LEAK", proc.stdout)
            report = json.loads(proc.stdout)
            self.assertTrue(report["overall_executed_ok"])
            self.assertGreaterEqual(len(report["untested_platforms"]), 4)
            current_id = hv.detect_platform_id()
            by_id = {p["platform_id"]: p for p in report["platforms"]}
            self.assertEqual(by_id[current_id]["status"], "PASS")
            for key, _ in hv.WORKFLOW_AREAS:
                self.assertEqual(by_id[current_id]["workflows"][key]["status"], "PASS")

            # Markdown output also succeeds and contains no canary.
            md_proc = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/hardware_validation.py"),
                    "--worker",
                    str(worker),
                    "--format",
                    "markdown",
                ],
                capture_output=True,
                text=True,
                timeout=30,
                check=False,
            )
            self.assertEqual(md_proc.returncode, 0, md_proc.stderr)
            self.assertNotIn("PRIVATE_SPEECH_CANARY_MUST_NOT_LEAK", md_proc.stdout)
            self.assertIn("# Voxa Hardware Validation Report", md_proc.stdout)
            self.assertIn("`UNTESTED`", md_proc.stdout)

    def test_failed_cancellation_causes_nonzero_exit(self):
        with tempfile.TemporaryDirectory() as tmp:
            worker = _write_fake_worker(Path(tmp))
            env = os.environ.copy()
            env["FAKE_FAIL_CANCEL"] = "1"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/hardware_validation.py"),
                    "--worker",
                    str(worker),
                    "--format",
                    "json",
                ],
                capture_output=True,
                text=True,
                timeout=30,
                env=env,
                check=False,
            )
            self.assertEqual(proc.returncode, 1)
            report = json.loads(proc.stdout)
            self.assertFalse(report["overall_executed_ok"])
            current_id = hv.detect_platform_id()
            by_id = {p["platform_id"]: p for p in report["platforms"]}
            self.assertEqual(by_id[current_id]["workflows"]["cancellation"]["status"], "FAIL")


if __name__ == "__main__":
    unittest.main()
