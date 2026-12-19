#!/usr/bin/env python3
"""Deterministic verification tests for tools/benchmark_baseline.py."""

import getpass
import json
import math
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
import wave

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))

import benchmark_baseline as bench  # noqa: E402


FAKE_WORKER_SCRIPT = """#!{python}
import json, struct, sys, time

CANARY = "SECRET_TRANSCRIPT_SHOULD_NEVER_LEAK"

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
    if len(sys.argv) == 2 and sys.argv[1] == "--version":
        sys.stdout.write("voxa-speech 0.1.0-fake\\n")
        return 0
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
            write_json({{"type": "audio_ack", "request_id": req_id, "sequence": seq, "samples": samples}})
            continue
        cmd = json.loads(body.decode("utf-8"))
        ctype = cmd["type"]
        req_id = cmd["request_id"]
        if ctype == "load_model":
            write_json({{"type": "model_loading", "request_id": req_id, "model": cmd["model"]}})
            time.sleep(0.002)
            write_json({{
                "type": "model_ready",
                "request_id": req_id,
                "model": cmd["model"],
                "audio": {{"sample_rate_hz": 16000, "channels": 1, "bits_per_sample": 16, "encoding": "pcm_s16le"}},
            }})
        elif ctype == "begin_audio":
            write_json({{"type": "audio_accepted", "request_id": req_id, "format": cmd["format"]}})
        elif ctype == "end_audio":
            time.sleep(0.003)
            write_json({{"type": "partial", "request_id": req_id, "sequence": cmd["last_sequence"], "text": CANARY}})
            write_json({{"type": "final", "request_id": req_id, "text": CANARY, "language": "en"}})
        elif ctype == "ping":
            write_json({{"type": "pong", "request_id": req_id}})
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
"""


class TestBenchmarkBaseline(unittest.TestCase):
    def test_statistics_and_variance(self):
        single = bench.compute_stats([42.5])
        self.assertEqual(single["n"], 1)
        self.assertEqual(single["min"], 42.5)
        self.assertEqual(single["p50"], 42.5)
        self.assertEqual(single["p95"], 42.5)
        self.assertEqual(single["mean"], 42.5)
        self.assertEqual(single["stdev"], 0.0)
        self.assertEqual(single["variance"], 0.0)

        sample = [10.0, 12.0, 14.0, 16.0, 18.0]
        stats = bench.compute_stats(sample)
        self.assertEqual(stats["n"], 5)
        self.assertEqual(stats["min"], 10.0)
        self.assertEqual(stats["p50"], 14.0)
        self.assertAlmostEqual(stats["p95"], 17.6, places=3)
        self.assertEqual(stats["mean"], 14.0)
        self.assertAlmostEqual(stats["stdev"], math.sqrt(10.0), places=3)
        self.assertAlmostEqual(stats["variance"], 10.0, places=3)

        self.assertIsNone(bench.compute_stats([]))
        with self.assertRaises(ValueError):
            bench.percentile([], 50.0)

    def test_deterministic_synthetic_fixtures(self):
        pcm_a = bench.synthesize_pcm16(2.0)
        pcm_b = bench.synthesize_pcm16(2.0)
        self.assertEqual(len(pcm_a), 2 * 16_000 * 2)
        self.assertEqual(pcm_a, pcm_b)
        self.assertNotEqual(pcm_a, bytes(len(pcm_a)))

        tiled_long = bench.tile_pcm16(pcm_a, 5.0)
        self.assertEqual(len(tiled_long), 5 * 16_000 * 2)
        tiled_short = bench.tile_pcm16(pcm_a, 1.0)
        self.assertEqual(len(tiled_short), 1 * 16_000 * 2)
        self.assertEqual(tiled_short, pcm_a[: len(tiled_short)])

        with tempfile.TemporaryDirectory() as tmp:
            fixtures = bench.generate_fixtures(Path(tmp), durations=(0.5, 1.0), source="synthetic")
            self.assertEqual([f["label"] for f in fixtures], ["0.5s", "1s"])
            for fx in fixtures:
                with wave.open(str(fx["wav_path"]), "rb") as w:
                    self.assertEqual(w.getnchannels(), 1)
                    self.assertEqual(w.getsampwidth(), 2)
                    self.assertEqual(w.getframerate(), 16_000)
                    self.assertEqual(w.getnframes(), fx["samples"])
            meta = bench.fixture_metadata_only(fixtures)
            for item in meta:
                self.assertNotIn("pcm_path", item)
                self.assertNotIn("wav_path", item)

    def test_redaction_scrubs_user_paths(self):
        home = os.environ.get("HOME") or str(Path.home())
        user = getpass.getuser()
        dirty = {
            "path": f"{home}/secret/file.wav",
            "nested": [f"/Users/{user}/Documents/notes.txt", "safe-value"],
        }
        clean = bench.redact_value(dirty)
        serialized = json.dumps(clean)
        if len(home) > 3:
            self.assertNotIn(home, serialized)
        if len(user) > 2:
            self.assertNotIn(f"/Users/{user}", serialized)
        self.assertIn("safe-value", serialized)

    def test_cold_warm_worker_separation_and_privacy(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_bin = tmp_path / "fake-voxa-speech"
            fake_bin.write_text(
                FAKE_WORKER_SCRIPT.format(python=sys.executable),
                encoding="utf-8",
            )
            fake_bin.chmod(fake_bin.stat().st_mode | stat.S_IXUSR)

            json_out = tmp_path / "report.json"
            md_out = tmp_path / "report.md"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/benchmark_baseline.py"),
                    "--mode",
                    "worker",
                    "--worker-bin",
                    str(fake_bin),
                    "--durations",
                    "0.2,0.4",
                    "--runs",
                    "3",
                    "--warmup",
                    "1",
                    "--fixture-source",
                    "synthetic",
                    "--json",
                    str(json_out),
                    "--markdown",
                    str(md_out),
                    "--format",
                    "json",
                ],
                capture_output=True,
                text=True,
                check=True,
                timeout=30,
            )

            report = json.loads(proc.stdout)
            md_text = md_out.read_text(encoding="utf-8")
            raw_json = json_out.read_text(encoding="utf-8")

            # Verify canary transcript and user paths never appear in any output.
            for blob in (raw_json, md_text):
                self.assertNotIn("SECRET_TRANSCRIPT_SHOULD_NEVER_LEAK", blob)
                home = os.environ.get("HOME")
                if home and len(home) > 3:
                    self.assertNotIn(home, blob)

            self.assertEqual(report["schema_version"], 1)
            self.assertEqual(len(report["startup"]), 1)
            self.assertEqual(report["startup"][0]["runs"], 3)
            self.assertEqual(len(report["scenarios"]), 4)

            cold = [s for s in report["scenarios"] if s["temperature"] == "cold"]
            warm = [s for s in report["scenarios"] if s["temperature"] == "warm"]
            self.assertEqual(len(cold), 2)
            self.assertEqual(len(warm), 2)

            for sc in cold:
                summary = sc["summary"]
                self.assertIn("startup_ms", summary)
                self.assertIn("model_load_ms", summary)
                self.assertIn("recording_ms", summary)
                self.assertIn("finalization_ms", summary)
                self.assertGreater(summary["finalization_ms"]["min"], 0.0)
                self.assertEqual(summary["recording_ms"]["n"], 3)
                self.assertIn("variance", summary["finalization_ms"])

            for sc in warm:
                summary = sc["summary"]
                self.assertNotIn("startup_ms", summary)
                self.assertNotIn("model_load_ms", summary)
                self.assertIn("recording_ms", summary)
                self.assertIn("finalization_ms", summary)
                self.assertEqual(summary["finalization_ms"]["n"], 3)

            self.assertIn("## Cold CLI Process Startup", md_text)
            self.assertIn("## Recording, Finalization, Memory, and CPU Baselines", md_text)


if __name__ == "__main__":
    unittest.main()
