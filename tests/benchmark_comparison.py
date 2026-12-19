#!/usr/bin/env python3
"""Deterministic verification tests for tools/benchmark_comparison.py."""

import getpass
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))

import benchmark_comparison as cmp_mod  # noqa: E402


FAKE_WORKER_SCRIPT = """#!{python}
import json, struct, sys, time

CANARY = "SECRET_ISOLATED_TRANSCRIPT_DO_NOT_LEAK"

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
    mode = "mock"
    if "--engine" in sys.argv:
        mode = "whisper"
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
            if mode == "whisper":
                time.sleep(0.005)
            write_json({{
                "type": "model_ready",
                "request_id": req_id,
                "model": cmd["model"],
                "audio": {{"sample_rate_hz": 16000, "channels": 1, "bits_per_sample": 16, "encoding": "pcm_s16le"}},
            }})
        elif ctype == "begin_audio":
            write_json({{"type": "audio_accepted", "request_id": req_id, "format": cmd["format"]}})
        elif ctype == "end_audio":
            if mode == "whisper":
                time.sleep(0.006)
            write_json({{"type": "final", "request_id": req_id, "text": CANARY, "language": "en"}})
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
"""


FAKE_LEGACY_MCP_SCRIPT = """#!{python}
import json, sys, time

CANARY = "SECRET_LEGACY_TRANSCRIPT_DO_NOT_LEAK"

def main():
    loaded = False
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        req = json.loads(line)
        rid = req.get("id")
        method = req.get("method")
        if method == "initialize":
            resp = {{"jsonrpc": "2.0", "id": rid, "result": {{"protocolVersion": "2024-11-05"}}}}
        elif method == "tools/call":
            if not loaded:
                time.sleep(0.005)
                loaded = True
            time.sleep(0.006)
            resp = {{
                "jsonrpc": "2.0",
                "id": rid,
                "result": {{"isError": False, "content": [{{"type": "text", "text": CANARY}}]}},
            }}
        else:
            resp = {{"jsonrpc": "2.0", "id": rid, "result": {{}}}}
        sys.stdout.write(json.dumps(resp) + "\\n")
        sys.stdout.flush()
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
"""


def _stat(p50):
    return {"n": 5, "min": p50, "p50": p50, "p95": p50, "mean": p50, "stdev": 0.0, "variance": 0.0}


class TestBenchmarkComparison(unittest.TestCase):
    def test_compute_delta_math(self):
        d = cmp_mod.compute_delta(330.0, 300.0)
        self.assertEqual(d["isolated"], 330.0)
        self.assertEqual(d["legacy"], 300.0)
        self.assertEqual(d["delta"], 30.0)
        self.assertEqual(d["delta_pct"], 10.0)

        faster = cmp_mod.compute_delta(270.0, 300.0)
        self.assertEqual(faster["delta"], -30.0)
        self.assertEqual(faster["delta_pct"], -10.0)

        zero_base = cmp_mod.compute_delta(5.0, 0.0)
        self.assertIsNone(zero_base["delta_pct"])
        self.assertIsNone(cmp_mod.compute_delta(None, 10.0))

    def test_ipc_overhead_extraction_and_net_inference_separation(self):
        mock_scenarios = [
            {
                "component": "voxa-speech (mock)",
                "temperature": "cold",
                "fixture": "5s",
                "duration_s": 5.0,
                "runs": 5,
                "summary": {
                    "startup_ms": _stat(3.5),
                    "model_load_ms": _stat(0.2),
                    "recording_ms": _stat(2.4),
                    "finalization_ms": _stat(0.05),
                },
            },
            {
                "component": "voxa-speech (mock)",
                "temperature": "warm",
                "fixture": "5s",
                "duration_s": 5.0,
                "runs": 5,
                "summary": {
                    "recording_ms": _stat(2.2),
                    "finalization_ms": _stat(0.04),
                    "idle_rss_mib": _stat(2.5),
                    "active_rss_mib": _stat(2.8),
                    "cpu_total_ms": _stat(1.4),
                },
            },
        ]
        ipc = cmp_mod.extract_ipc_overhead(mock_scenarios)
        self.assertIn("5s", ipc)
        self.assertEqual(ipc["5s"]["ipc_startup_ms"], 3.5)
        self.assertEqual(ipc["5s"]["ipc_ingest_ms"], 2.2)
        self.assertEqual(ipc["5s"]["ipc_finalize_ms"], 0.04)
        self.assertAlmostEqual(ipc["5s"]["ipc_total_warm_ms"], 2.24, places=3)
        self.assertEqual(ipc["5s"]["ipc_active_rss_mib"], 2.8)
        self.assertEqual(ipc["5s"]["ipc_cpu_ms"], 1.4)

        iso_scenarios = [
            {
                "component": "voxa-speech (base/auto)",
                "temperature": "cold",
                "fixture": "5s",
                "duration_s": 5.0,
                "runs": 5,
                "summary": {
                    "startup_ms": _stat(4.0),
                    "model_load_ms": _stat(700.0),
                    "recording_ms": _stat(2.5),
                    "finalization_ms": _stat(350.0),
                    "peak_rss_mib": _stat(520.0),
                    "cpu_total_ms": _stat(3200.0),
                },
            },
            {
                "component": "voxa-speech (base/auto)",
                "temperature": "warm",
                "fixture": "5s",
                "duration_s": 5.0,
                "runs": 5,
                "summary": {
                    "recording_ms": _stat(2.24),
                    "finalization_ms": _stat(355.0),
                    "active_rss_mib": _stat(520.0),
                    "cpu_total_ms": _stat(2650.0),
                },
            },
        ]
        leg_scenarios = [
            {
                "component": "legacy-voxa (base)",
                "temperature": "cold",
                "fixture": "5s",
                "duration_s": 5.0,
                "runs": 5,
                "summary": {
                    "startup_ms": _stat(7.0),
                    "finalization_ms": _stat(1100.0),
                    "peak_rss_mib": _stat(510.0),
                    "cpu_total_ms": _stat(3150.0),
                },
            },
            {
                "component": "legacy-voxa (base)",
                "temperature": "warm",
                "fixture": "5s",
                "duration_s": 5.0,
                "runs": 5,
                "summary": {
                    "finalization_ms": _stat(350.0),
                    "active_rss_mib": _stat(510.0),
                    "cpu_total_ms": _stat(2600.0),
                },
            },
        ]

        rows = cmp_mod.build_comparisons(iso_scenarios, leg_scenarios, ipc, "base", "auto")
        self.assertEqual(len(rows), 2)
        cold, warm = rows[0], rows[1]
        self.assertEqual(cold["temperature"], "cold")
        self.assertEqual(cold["startup_ms"]["delta"], -3.0)
        self.assertEqual(cold["cold_e2e_ms"]["isolated"], 1052.5)
        self.assertEqual(cold["cold_e2e_ms"]["delta"], -47.5)

        self.assertEqual(warm["temperature"], "warm")
        self.assertEqual(warm["finalization_ms"]["delta"], 5.0)
        # warm_total = 357.24, minus ipc_total_warm (2.24) = 355.0 -> delta vs 350.0 = +5.0
        self.assertAlmostEqual(warm["net_inference_ms"]["isolated"], 355.0, places=3)
        self.assertAlmostEqual(warm["net_inference_ms"]["delta"], 5.0, places=3)

        ev = cmp_mod.evaluate_thresholds(rows, ipc)
        self.assertEqual(ev["overall_status"], "PASS")
        self.assertEqual(ev["counts"]["FAIL"], 0)
        self.assertEqual(ev["regressions"], [])

    def test_threshold_regression_detection(self):
        ipc = {
            "5s": {
                "fixture": "5s",
                "duration_s": 5.0,
                "ipc_startup_ms": 65.0,      # FAIL (> 50 ms)
                "ipc_ingest_ms": 30.0,
                "ipc_finalize_ms": 3.5,      # WARN (> 2 ms, <= 5 ms)
                "ipc_total_warm_ms": 33.5,   # WARN (> 20 ms, <= 50 ms)
                "ipc_active_rss_mib": 4.0,
                "ipc_cpu_ms": 2.0,
            }
        }
        rows = [
            {
                "model": "base",
                "backend": "auto",
                "temperature": "warm",
                "fixture": "5s",
                "duration_s": 5.0,
                "runs": 5,
                "ipc_overhead": ipc["5s"],
                "isolated_recording_ms": 30.0,
                "isolated_model_load_ms": None,
                "finalization_ms": cmp_mod.compute_delta(480.0, 300.0),  # +180 ms (+60%) -> FAIL
                "rss_mib": cmp_mod.compute_delta(700.0, 500.0),          # +200 MiB (+40%) -> FAIL
                "cpu_total_ms": cmp_mod.compute_delta(3500.0, 2500.0),   # +1000 ms (+40%) -> FAIL
            }
        ]
        ev = cmp_mod.evaluate_thresholds(rows, ipc)
        self.assertEqual(ev["overall_status"], "FAIL")
        self.assertGreaterEqual(ev["counts"]["FAIL"], 4)
        self.assertGreaterEqual(ev["counts"]["WARN"], 2)
        failed_ids = {c["id"] for c in ev["regressions"] if c["status"] == "FAIL"}
        self.assertIn("worker_startup_ms", failed_ids)
        self.assertIn("warm_finalization_delta", failed_ids)
        self.assertIn("warm_rss_delta", failed_ids)
        self.assertIn("warm_cpu_delta", failed_ids)

    def test_end_to_end_fake_binaries_and_privacy_redaction(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            fake_worker = tmp_path / "fake-voxa-speech"
            fake_worker.write_text(FAKE_WORKER_SCRIPT.format(python=sys.executable), encoding="utf-8")
            fake_worker.chmod(fake_worker.stat().st_mode | stat.S_IXUSR)

            fake_legacy = tmp_path / "fake-voxa"
            fake_legacy.write_text(FAKE_LEGACY_MCP_SCRIPT.format(python=sys.executable), encoding="utf-8")
            fake_legacy.chmod(fake_legacy.stat().st_mode | stat.S_IXUSR)

            json_out = tmp_path / "comparison.json"
            md_out = tmp_path / "comparison.md"
            proc = subprocess.run(
                [
                    sys.executable,
                    str(ROOT / "tools/benchmark_comparison.py"),
                    "--worker-bin",
                    str(fake_worker),
                    "--legacy-bin",
                    str(fake_legacy),
                    "--worker-engine-args",
                    "--engine whisper",
                    "--models",
                    "base",
                    "--backends",
                    "auto",
                    "--durations",
                    "0.2,0.4",
                    "--runs",
                    "2",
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
            raw_json = json_out.read_text(encoding="utf-8")
            md_text = md_out.read_text(encoding="utf-8")

            # Verify canary transcripts and user paths never appear anywhere.
            home = os.environ.get("HOME") or ""
            user = getpass.getuser()
            for blob in (raw_json, md_text):
                self.assertNotIn("SECRET_ISOLATED_TRANSCRIPT_DO_NOT_LEAK", blob)
                self.assertNotIn("SECRET_LEGACY_TRANSCRIPT_DO_NOT_LEAK", blob)
                if len(home) > 3:
                    self.assertNotIn(home, blob)
                if len(user) > 2:
                    self.assertNotIn(f"/Users/{user}", blob)

            self.assertEqual(report["schema_version"], 1)
            self.assertEqual(set(report["ipc_overhead"].keys()), {"0.2s", "0.4s"})
            self.assertEqual(len(report["comparisons"]), 4)
            self.assertIn("## Isolated IPC Overhead Floor (Reported Separately)", md_text)
            self.assertIn("## Cold Comparison: Isolated vs. In-Process (p50)", md_text)
            self.assertIn("## Warm Comparison: Isolated vs. In-Process (p50)", md_text)
            self.assertIn("## Release Threshold Evaluation", md_text)


if __name__ == "__main__":
    unittest.main()
