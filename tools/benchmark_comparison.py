#!/usr/bin/env python3
"""Isolated vs. in-process speech inference comparison benchmark for Voxa.

Compares the legacy monolithic in-process binary (`voxa mcp`) against the
isolated speech worker (`voxa-speech`) on identical hardware, identical local
model files, and identical deterministic synthetic audio fixtures.

Measures and compares:
- Cold startup (spawn + protocol handshake)
- Cold end-to-end load + transcription vs. warm resident transcription
- Recording/streaming ingest latency vs. finalization latency
- Resident/peak RSS memory and CPU time
- Isolated IPC overhead floor (measured separately against the mock engine)
- Explicit release threshold evaluation (PASS / WARN / FAIL)

Privacy and offline guarantees:
- Never downloads models or accesses the network.
- Never reads personal recordings, user preferences, or history databases.
- Runs binaries with a disposable temporary HOME directory.
- Redacts all output: zero transcripts, audio bytes, usernames, or user paths.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile

_TOOLS_DIR = Path(__file__).resolve().parent
if str(_TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(_TOOLS_DIR))

import benchmark_baseline as base  # noqa: E402

SCHEMA_VERSION = 1

MODEL_CATALOG = {
    "base": {
        "display_name": "Whisper Base",
        "filename": "ggml-base.bin",
        "worker_spec": {"kind": "whisper_base"},
        "engine": "whisper",
    },
    "small": {
        "display_name": "Whisper Small",
        "filename": "ggml-small.bin",
        "worker_spec": {"kind": "whisper_small"},
        "engine": "whisper",
    },
}

DEFAULT_THRESHOLDS = {
    "worker_startup_ms": {
        "label": "Isolated worker cold startup (p50)",
        "unit": "ms",
        "pass_max": 25.0,
        "warn_max": 50.0,
        "rationale": "Worker spawn + framed handshake must stay imperceptible relative to a push-to-talk keypress.",
    },
    "startup_delta_ms": {
        "label": "Cold startup overhead vs. in-process (p50)",
        "unit": "ms",
        "pass_max": 15.0,
        "warn_max": 30.0,
        "rationale": "Isolated worker startup should not regress substantially beyond the legacy monolithic binary.",
    },
    "ipc_warm_total_ms": {
        "label": "IPC streaming + finalize floor (mock, p50)",
        "unit": "ms",
        "pass_max": 20.0,
        "warn_max": 50.0,
        "rationale": "Framed 40 ms binary PCM streaming, audio_ack, and end_audio/final round-trip must stay <50 ms even for 15 s audio.",
    },
    "ipc_finalize_ms": {
        "label": "IPC finalize round-trip floor (mock, p50)",
        "unit": "ms",
        "pass_max": 2.0,
        "warn_max": 5.0,
        "rationale": "Control-plane end_audio -> final latency after recording stops must remain low single-digit milliseconds.",
    },
    "warm_finalization_delta": {
        "label": "Warm finalization latency delta vs. in-process",
        "unit": "%",
        "pass_max_pct": 10.0,
        "warn_max_pct": 20.0,
        "pass_max_abs_ms": 25.0,
        "warn_max_abs_ms": 50.0,
        "rationale": "After releasing the shortcut, isolated finalization must not add noticeable delay over in-process inference.",
    },
    "cold_e2e_delta": {
        "label": "Cold end-to-end latency delta vs. in-process",
        "unit": "%",
        "pass_max_pct": 15.0,
        "warn_max_pct": 30.0,
        "pass_max_abs_ms": 150.0,
        "warn_max_abs_ms": 300.0,
        "rationale": "First-use cold model verification, load, and inference should remain comparable to in-process execution.",
    },
    "warm_rss_delta": {
        "label": "Warm active RSS memory delta vs. in-process",
        "unit": "MiB",
        "pass_max_mib": 64.0,
        "warn_max_mib": 128.0,
        "pass_max_pct": 10.0,
        "warn_max_pct": 20.0,
        "rationale": "Process isolation adds a small fixed worker baseline and must not duplicate model weights or leak across warm runs.",
    },
    "warm_cpu_delta": {
        "label": "Warm CPU time delta vs. in-process",
        "unit": "%",
        "pass_max_pct": 10.0,
        "warn_max_pct": 25.0,
        "pass_max_abs_ms": 50.0,
        "warn_max_abs_ms": 150.0,
        "rationale": "IPC framing and worker isolation should not materially increase total CPU burn per dictation.",
    },
}


# ---------------------------------------------------------------------------
# Delta math, IPC floor extraction, and threshold evaluation
# ---------------------------------------------------------------------------

def _p50(summary, key):
    stat = summary.get(key) if summary else None
    if not stat or "p50" not in stat:
        return None
    return float(stat["p50"])


def compute_delta(isolated_val, legacy_val):
    """Compute signed delta (isolated - legacy) and percentage change."""
    if isolated_val is None or legacy_val is None:
        return None
    iso = float(isolated_val)
    leg = float(legacy_val)
    delta = iso - leg
    delta_pct = (delta / leg * 100.0) if leg > 0.0 else None
    return {
        "isolated": round(iso, 3),
        "legacy": round(leg, 3),
        "delta": round(delta, 3),
        "delta_pct": round(delta_pct, 2) if delta_pct is not None else None,
    }


def extract_ipc_overhead(mock_scenarios):
    """Extract per-fixture IPC overhead floor from mock voxa-speech scenarios."""
    by_fixture = {}
    for sc in mock_scenarios:
        fx = sc["fixture"]
        entry = by_fixture.setdefault(
            fx,
            {
                "fixture": fx,
                "duration_s": sc["duration_s"],
                "ipc_startup_ms": None,
                "ipc_model_load_ms": None,
                "ipc_ingest_ms": None,
                "ipc_finalize_ms": None,
                "ipc_total_warm_ms": None,
                "ipc_idle_rss_mib": None,
                "ipc_active_rss_mib": None,
                "ipc_cpu_ms": None,
            },
        )
        s = sc["summary"]
        if sc["temperature"] == "cold":
            entry["ipc_startup_ms"] = _p50(s, "startup_ms")
            entry["ipc_model_load_ms"] = _p50(s, "model_load_ms")
        elif sc["temperature"] == "warm":
            rec = _p50(s, "recording_ms")
            fin = _p50(s, "finalization_ms")
            entry["ipc_ingest_ms"] = rec
            entry["ipc_finalize_ms"] = fin
            if rec is not None and fin is not None:
                entry["ipc_total_warm_ms"] = round(rec + fin, 3)
            entry["ipc_idle_rss_mib"] = _p50(s, "idle_rss_mib")
            entry["ipc_active_rss_mib"] = _p50(s, "active_rss_mib")
            entry["ipc_cpu_ms"] = _p50(s, "cpu_total_ms")
    return by_fixture


def build_comparisons(isolated_scenarios, legacy_scenarios, ipc_overhead, model_name, backend):
    """Pair matching isolated and legacy scenarios and separate IPC overhead."""
    iso_map = {(sc["temperature"], sc["fixture"]): sc for sc in isolated_scenarios}
    leg_map = {(sc["temperature"], sc["fixture"]): sc for sc in legacy_scenarios}

    comparisons = []
    for key in sorted(
        set(iso_map.keys()) & set(leg_map.keys()),
        key=lambda item: (0 if item[0] == "cold" else 1, iso_map[item]["duration_s"]),
    ):
        temp, fx = key
        iso = iso_map[key]
        leg = leg_map[key]
        iso_s = iso["summary"]
        leg_s = leg["summary"]
        ipc = ipc_overhead.get(fx, {})

        iso_rec = _p50(iso_s, "recording_ms")
        iso_fin = _p50(iso_s, "finalization_ms")
        iso_load = _p50(iso_s, "model_load_ms")
        leg_fin = _p50(leg_s, "finalization_ms")

        row = {
            "model": model_name,
            "backend": backend,
            "temperature": temp,
            "fixture": fx,
            "duration_s": iso["duration_s"],
            "runs": min(iso["runs"], leg["runs"]),
            "ipc_overhead": {
                "ipc_startup_ms": ipc.get("ipc_startup_ms"),
                "ipc_ingest_ms": ipc.get("ipc_ingest_ms"),
                "ipc_finalize_ms": ipc.get("ipc_finalize_ms"),
                "ipc_total_warm_ms": ipc.get("ipc_total_warm_ms"),
                "ipc_active_rss_mib": ipc.get("ipc_active_rss_mib"),
                "ipc_cpu_ms": ipc.get("ipc_cpu_ms"),
            },
            "isolated_recording_ms": iso_rec,
            "isolated_model_load_ms": iso_load,
        }

        if temp == "cold":
            row["startup_ms"] = compute_delta(_p50(iso_s, "startup_ms"), _p50(leg_s, "startup_ms"))
            iso_cold_e2e = None
            if iso_load is not None and iso_rec is not None and iso_fin is not None:
                iso_cold_e2e = iso_load + iso_rec + iso_fin
            row["cold_e2e_ms"] = compute_delta(iso_cold_e2e, leg_fin)
            row["finalization_ms"] = compute_delta(iso_fin, leg_fin)
            row["rss_mib"] = compute_delta(
                _p50(iso_s, "peak_rss_mib") or _p50(iso_s, "active_rss_mib"),
                _p50(leg_s, "peak_rss_mib") or _p50(leg_s, "active_rss_mib"),
            )
        else:
            row["finalization_ms"] = compute_delta(iso_fin, leg_fin)
            iso_warm_total = (iso_rec + iso_fin) if (iso_rec is not None and iso_fin is not None) else None
            row["warm_total_ms"] = compute_delta(iso_warm_total, leg_fin)
            ipc_warm = ipc.get("ipc_total_warm_ms")
            if iso_warm_total is not None and ipc_warm is not None and leg_fin is not None:
                net_iso = max(0.0, iso_warm_total - ipc_warm)
                row["net_inference_ms"] = compute_delta(net_iso, leg_fin)
            else:
                row["net_inference_ms"] = None
            row["rss_mib"] = compute_delta(_p50(iso_s, "active_rss_mib"), _p50(leg_s, "active_rss_mib"))

        row["cpu_total_ms"] = compute_delta(_p50(iso_s, "cpu_total_ms"), _p50(leg_s, "cpu_total_ms"))
        comparisons.append(row)

    return comparisons


def _grade_simple(value, pass_max, warn_max):
    if value is None:
        return "SKIP"
    if value <= pass_max:
        return "PASS"
    if value <= warn_max:
        return "WARN"
    return "FAIL"


def _grade_pct_or_abs(delta_val, delta_pct, pass_pct, warn_pct, pass_abs, warn_abs):
    if delta_val is None:
        return "SKIP"
    if delta_val <= pass_abs or (delta_pct is not None and delta_pct <= pass_pct):
        return "PASS"
    if delta_val <= warn_abs or (delta_pct is not None and delta_pct <= warn_pct):
        return "WARN"
    return "FAIL"


def evaluate_thresholds(comparisons, ipc_overhead, thresholds=None):
    """Evaluate comparison metrics and IPC floors against agreed release thresholds."""
    spec = thresholds or DEFAULT_THRESHOLDS
    checks = []

    # 1. IPC floor checks (per fixture)
    for fx, ipc in sorted(ipc_overhead.items(), key=lambda item: item[1]["duration_s"]):
        st_rule = spec["worker_startup_ms"]
        if ipc.get("ipc_startup_ms") is not None:
            val = ipc["ipc_startup_ms"]
            checks.append({
                "id": "worker_startup_ms",
                "scope": f"ipc-mock / {fx}",
                "metric": st_rule["label"],
                "measured": f"{val:.2f} ms",
                "threshold": f"<= {st_rule['pass_max']:.0f} ms (warn <= {st_rule['warn_max']:.0f} ms)",
                "status": _grade_simple(val, st_rule["pass_max"], st_rule["warn_max"]),
                "rationale": st_rule["rationale"],
            })

        tot_rule = spec["ipc_warm_total_ms"]
        if ipc.get("ipc_total_warm_ms") is not None:
            val = ipc["ipc_total_warm_ms"]
            checks.append({
                "id": "ipc_warm_total_ms",
                "scope": f"ipc-mock / {fx}",
                "metric": tot_rule["label"],
                "measured": f"{val:.2f} ms",
                "threshold": f"<= {tot_rule['pass_max']:.0f} ms (warn <= {tot_rule['warn_max']:.0f} ms)",
                "status": _grade_simple(val, tot_rule["pass_max"], tot_rule["warn_max"]),
                "rationale": tot_rule["rationale"],
            })

        fin_rule = spec["ipc_finalize_ms"]
        if ipc.get("ipc_finalize_ms") is not None:
            val = ipc["ipc_finalize_ms"]
            checks.append({
                "id": "ipc_finalize_ms",
                "scope": f"ipc-mock / {fx}",
                "metric": fin_rule["label"],
                "measured": f"{val:.2f} ms",
                "threshold": f"<= {fin_rule['pass_max']:.0f} ms (warn <= {fin_rule['warn_max']:.0f} ms)",
                "status": _grade_simple(val, fin_rule["pass_max"], fin_rule["warn_max"]),
                "rationale": fin_rule["rationale"],
            })

    # 2. Head-to-head isolated vs. legacy checks
    for row in comparisons:
        scope = f"{row['model']} ({row['backend']}) / {row['temperature']} / {row['fixture']}"
        if row["temperature"] == "cold":
            st = row.get("startup_ms")
            if st is not None:
                rule = spec["startup_delta_ms"]
                checks.append({
                    "id": "startup_delta_ms",
                    "scope": scope,
                    "metric": rule["label"],
                    "measured": f"{st['delta']:+.2f} ms",
                    "threshold": f"<= +{rule['pass_max']:.0f} ms (warn <= +{rule['warn_max']:.0f} ms)",
                    "status": _grade_simple(st["delta"], rule["pass_max"], rule["warn_max"]),
                    "rationale": rule["rationale"],
                })
            e2e = row.get("cold_e2e_ms")
            if e2e is not None:
                rule = spec["cold_e2e_delta"]
                pct_str = f"{e2e['delta_pct']:+.2f}%" if e2e["delta_pct"] is not None else "n/a"
                checks.append({
                    "id": "cold_e2e_delta",
                    "scope": scope,
                    "metric": rule["label"],
                    "measured": f"{e2e['delta']:+.2f} ms ({pct_str})",
                    "threshold": (
                        f"<= +{rule['pass_max_pct']:.0f}% or +{rule['pass_max_abs_ms']:.0f} ms "
                        f"(warn <= +{rule['warn_max_pct']:.0f}% or +{rule['warn_max_abs_ms']:.0f} ms)"
                    ),
                    "status": _grade_pct_or_abs(
                        e2e["delta"],
                        e2e["delta_pct"],
                        rule["pass_max_pct"],
                        rule["warn_max_pct"],
                        rule["pass_max_abs_ms"],
                        rule["warn_max_abs_ms"],
                    ),
                    "rationale": rule["rationale"],
                })
        else:
            fin = row.get("finalization_ms")
            if fin is not None:
                rule = spec["warm_finalization_delta"]
                pct_str = f"{fin['delta_pct']:+.2f}%" if fin["delta_pct"] is not None else "n/a"
                checks.append({
                    "id": "warm_finalization_delta",
                    "scope": scope,
                    "metric": rule["label"],
                    "measured": f"{fin['delta']:+.2f} ms ({pct_str})",
                    "threshold": (
                        f"<= +{rule['pass_max_pct']:.0f}% or +{rule['pass_max_abs_ms']:.0f} ms "
                        f"(warn <= +{rule['warn_max_pct']:.0f}% or +{rule['warn_max_abs_ms']:.0f} ms)"
                    ),
                    "status": _grade_pct_or_abs(
                        fin["delta"],
                        fin["delta_pct"],
                        rule["pass_max_pct"],
                        rule["warn_max_pct"],
                        rule["pass_max_abs_ms"],
                        rule["warn_max_abs_ms"],
                    ),
                    "rationale": rule["rationale"],
                })
            rss = row.get("rss_mib")
            if rss is not None:
                rule = spec["warm_rss_delta"]
                pct_str = f"{rss['delta_pct']:+.2f}%" if rss["delta_pct"] is not None else "n/a"
                checks.append({
                    "id": "warm_rss_delta",
                    "scope": scope,
                    "metric": rule["label"],
                    "measured": f"{rss['delta']:+.2f} MiB ({pct_str})",
                    "threshold": (
                        f"<= +{rule['pass_max_mib']:.0f} MiB or +{rule['pass_max_pct']:.0f}% "
                        f"(warn <= +{rule['warn_max_mib']:.0f} MiB or +{rule['warn_max_pct']:.0f}%)"
                    ),
                    "status": _grade_pct_or_abs(
                        rss["delta"],
                        rss["delta_pct"],
                        rule["pass_max_pct"],
                        rule["warn_max_pct"],
                        rule["pass_max_mib"],
                        rule["warn_max_mib"],
                    ),
                    "rationale": rule["rationale"],
                })
            cpu = row.get("cpu_total_ms")
            if cpu is not None:
                rule = spec["warm_cpu_delta"]
                pct_str = f"{cpu['delta_pct']:+.2f}%" if cpu["delta_pct"] is not None else "n/a"
                checks.append({
                    "id": "warm_cpu_delta",
                    "scope": scope,
                    "metric": rule["label"],
                    "measured": f"{cpu['delta']:+.2f} ms ({pct_str})",
                    "threshold": (
                        f"<= +{rule['pass_max_pct']:.0f}% or +{rule['pass_max_abs_ms']:.0f} ms "
                        f"(warn <= +{rule['warn_max_pct']:.0f}% or +{rule['warn_max_abs_ms']:.0f} ms)"
                    ),
                    "status": _grade_pct_or_abs(
                        cpu["delta"],
                        cpu["delta_pct"],
                        rule["pass_max_pct"],
                        rule["warn_max_pct"],
                        rule["pass_max_abs_ms"],
                        rule["warn_max_abs_ms"],
                    ),
                    "rationale": rule["rationale"],
                })

    counts = {"PASS": 0, "WARN": 0, "FAIL": 0, "SKIP": 0}
    for chk in checks:
        counts[chk["status"]] = counts.get(chk["status"], 0) + 1

    if counts["FAIL"] > 0:
        overall = "FAIL"
    elif counts["WARN"] > 0:
        overall = "WARN"
    else:
        overall = "PASS"

    regressions = [c for c in checks if c["status"] in ("WARN", "FAIL")]
    return {
        "overall_status": overall,
        "counts": counts,
        "checks": checks,
        "regressions": regressions,
    }


# ---------------------------------------------------------------------------
# Model & binary discovery (offline, read-only)
# ---------------------------------------------------------------------------

def _sha256_prefix(path, length=16):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        while True:
            chunk = fh.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()[:length]


def discover_model_dir(explicit_dir, repo_root, legacy_bin, filenames):
    """Find a local directory containing at least one requested model file."""
    candidates = []
    if explicit_dir:
        candidates.append(Path(explicit_dir))
    env_dir = os.environ.get("VOXA_MODEL_DIR")
    if env_dir:
        candidates.append(Path(env_dir))
    candidates.append(repo_root / "target")
    if legacy_bin is not None:
        # Match src/engine.rs fixture_path: current_exe()/../../../../<name>
        candidates.append(Path(legacy_bin).resolve().parent.joinpath("..", "..", "..", "..").resolve())
    home = Path.home()
    candidates.append(home / "Library/Application Support/Voxa/models")
    candidates.append(home / "Library/Application Support/hex/models")

    for cand in candidates:
        if cand.is_dir() and any((cand / fn).is_file() for fn in filenames):
            return cand
    return None


def inspect_model_file(model_dir, model_name):
    meta = MODEL_CATALOG.get(model_name)
    if not meta or model_dir is None:
        return None
    path = Path(model_dir) / meta["filename"]
    if not path.is_file():
        return None
    return {
        "model": model_name,
        "display_name": meta["display_name"],
        "filename": meta["filename"],
        "size_bytes": path.stat().st_size,
        "size_mb": round(path.stat().st_size / 1_000_000.0, 2),
        "sha256_prefix": _sha256_prefix(path),
    }


# ---------------------------------------------------------------------------
# Markdown renderer
# ---------------------------------------------------------------------------

def _fmt_delta(d, unit=""):
    if not d:
        return "—"
    suffix = f" {unit}" if unit else ""
    pct = f" ({d['delta_pct']:+.1f}%)" if d.get("delta_pct") is not None else ""
    return f"{d['isolated']:.2f} vs {d['legacy']:.2f}{suffix} [{d['delta']:+.2f}{pct}]"


def render_markdown(report):
    """Render privacy-safe Markdown comparison report."""
    env = report["environment"]
    th = report["threshold_evaluation"]
    lines = [
        "# Voxa Isolated vs. In-Process Speech Inference Benchmark",
        "",
        f"- **Recorded (UTC)**: `{env['recorded_utc']}`",
        f"- **OS**: {env['os']}",
        f"- **CPU / Arch**: {env['cpu']} (`{env['arch']}`, {env['cpu_cores']} cores)",
        f"- **RAM**: {env['ram_gib']} GiB" if env.get("ram_gib") else "- **RAM**: unknown",
        f"- **Rust**: `{env['rustc']}`",
        f"- **Python**: `{env['python']}`",
        f"- **Git commit**: `{env['git_commit']}`",
        f"- **Overall threshold status**: **{th['overall_status']}** "
        f"(PASS: {th['counts']['PASS']}, WARN: {th['counts']['WARN']}, FAIL: {th['counts']['FAIL']})",
    ]

    if report.get("models"):
        lines.extend([
            "",
            "## Identical Local Models Verified",
            "",
            "| Model | Artifact | Size (MB) | SHA-256 (prefix) |",
            "| --- | --- | ---: | --- |",
        ])
        for m in report["models"]:
            lines.append(
                f"| {m['display_name']} (`{m['model']}`) | `{m['filename']}` | "
                f"{m['size_mb']:.2f} | `{m['sha256_prefix']}` |"
            )

    if report.get("fixtures"):
        lines.extend([
            "",
            "## Identical Deterministic Audio Fixtures",
            "",
            "| Fixture | Source | Format | Samples | PCM Bytes | SHA-256 (prefix) |",
            "| --- | --- | --- | ---: | ---: | --- |",
        ])
        for fx in report["fixtures"]:
            lines.append(
                f"| {fx['label']} | `{fx['source']}` | {fx['sample_rate_hz']} Hz, "
                f"{fx['channels']}ch s16le | {fx['samples']} | {fx['pcm_bytes']} | `{fx['sha256'][:16]}` |"
            )

    if report.get("ipc_overhead"):
        lines.extend([
            "",
            "## Isolated IPC Overhead Floor (Reported Separately)",
            "",
            "Measured using `voxa-speech` with its built-in mock engine on the same fixtures to isolate spawn, handshake, framed 40 ms binary PCM streaming + `audio_ack`, and `end_audio -> final` round-trip cost:",
            "",
            "| Fixture | Cold Startup (ms) | Warm Ingest / Streaming (ms) | Warm Finalize Floor (ms) | Warm Total IPC (ms) | Worker RSS (MiB) | Warm IPC CPU (ms) |",
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: |",
        ])
        for fx, ipc in sorted(report["ipc_overhead"].items(), key=lambda item: item[1]["duration_s"]):
            def _v(k):
                val = ipc.get(k)
                return f"{val:.2f}" if val is not None else "—"

            lines.append(
                f"| {fx} | {_v('ipc_startup_ms')} | {_v('ipc_ingest_ms')} | "
                f"{_v('ipc_finalize_ms')} | {_v('ipc_total_warm_ms')} | "
                f"{_v('ipc_active_rss_mib')} | {_v('ipc_cpu_ms')} |"
            )

    cold_rows = [r for r in report.get("comparisons", []) if r["temperature"] == "cold"]
    warm_rows = [r for r in report.get("comparisons", []) if r["temperature"] == "warm"]

    if cold_rows:
        lines.extend([
            "",
            "## Cold Comparison: Isolated vs. In-Process (p50)",
            "",
            "Format: `isolated vs legacy [delta (%)]`. Isolated cold end-to-end = `model_load_ms + recording_ms + finalization_ms`.",
            "",
            "| Model (Backend) | Fixture | Startup (ms) | Cold E2E (ms) | Peak RSS (MiB) | CPU Total (ms) |",
            "| --- | --- | --- | --- | --- | --- |",
        ])
        for r in cold_rows:
            lines.append(
                f"| `{r['model']}` ({r['backend']}) | {r['fixture']} | "
                f"{_fmt_delta(r.get('startup_ms'))} | "
                f"{_fmt_delta(r.get('cold_e2e_ms'))} | "
                f"{_fmt_delta(r.get('rss_mib'))} | "
                f"{_fmt_delta(r.get('cpu_total_ms'))} |"
            )

    if warm_rows:
        lines.extend([
            "",
            "## Warm Comparison: Isolated vs. In-Process (p50)",
            "",
            "Format: `isolated vs legacy [delta (%)]`. `Net Inference` subtracts the measured mock IPC floor from isolated `recording_ms + finalization_ms`.",
            "",
            "| Model (Backend) | Fixture | Isolated Ingest (ms) | Finalization (ms) | Net Inference vs. Legacy (ms) | Active RSS (MiB) | CPU Total (ms) |",
            "| --- | --- | ---: | --- | --- | --- | --- |",
        ])
        for r in warm_rows:
            ing = f"{r['isolated_recording_ms']:.2f}" if r.get("isolated_recording_ms") is not None else "—"
            lines.append(
                f"| `{r['model']}` ({r['backend']}) | {r['fixture']} | {ing} | "
                f"{_fmt_delta(r.get('finalization_ms'))} | "
                f"{_fmt_delta(r.get('net_inference_ms'))} | "
                f"{_fmt_delta(r.get('rss_mib'))} | "
                f"{_fmt_delta(r.get('cpu_total_ms'))} |"
            )

    if th.get("checks"):
        lines.extend([
            "",
            "## Release Threshold Evaluation",
            "",
            "| Status | Scope | Metric | Measured | Threshold |",
            "| --- | --- | --- | --- | --- |",
        ])
        for chk in th["checks"]:
            lines.append(
                f"| **{chk['status']}** | `{chk['scope']}` | {chk['metric']} | "
                f"{chk['measured']} | {chk['threshold']} |"
            )

    if th.get("regressions"):
        lines.extend(["", "## Regressions & Warnings", ""])
        for reg in th["regressions"]:
            lines.append(
                f"- **{reg['status']}** `{reg['scope']}` — {reg['metric']}: "
                f"measured {reg['measured']} against {reg['threshold']} ({reg['rationale']})"
            )

    if report.get("skipped"):
        lines.extend(["", "## Skipped Scenarios", ""])
        for note in report["skipped"]:
            lines.append(f"- {note}")

    lines.append("")
    return "\n".join(lines)


# ---------------------------------------------------------------------------
# Runner & CLI
# ---------------------------------------------------------------------------

def run_comparison(args):
    repo_root = Path(__file__).resolve().parents[1]
    durations = [float(x.strip()) for x in args.durations.split(",") if x.strip()]
    if not durations or any(d <= 0 for d in durations):
        raise base.BenchmarkError("All durations must be positive numbers")

    worker_bin = Path(args.worker_bin) if args.worker_bin else (repo_root / "target/debug/voxa-speech")
    legacy_bin = Path(args.legacy_bin) if args.legacy_bin else (repo_root / "target/debug/Voxa.app/Contents/MacOS/voxa")

    models = [m.strip() for m in args.models.split(",") if m.strip()]
    for m in models:
        if m not in MODEL_CATALOG:
            raise base.BenchmarkError(f"Unsupported model '{m}'; expected one of: {', '.join(sorted(MODEL_CATALOG))}")

    backends = [b.strip() for b in args.backends.split(",") if b.strip()]
    for b in backends:
        if b not in ("auto", "cpu"):
            raise base.BenchmarkError(f"Unsupported backend '{b}'; expected 'auto' or 'cpu'")

    model_filenames = [MODEL_CATALOG[m]["filename"] for m in models]
    model_dir = discover_model_dir(args.model_dir, repo_root, legacy_bin if legacy_bin.is_file() else None, model_filenames)

    report = {
        "schema_version": SCHEMA_VERSION,
        "environment": base.collect_environment(repo_root),
        "config": {
            "models": models,
            "backends": backends,
            "runs": args.runs,
            "warmup": args.warmup,
            "durations_s": durations,
            "fixture_source": args.fixture_source,
        },
        "models": [],
        "fixtures": [],
        "ipc_overhead": {},
        "raw_scenarios": {
            "ipc_mock": [],
            "isolated": [],
            "legacy": [],
        },
        "comparisons": [],
        "thresholds": DEFAULT_THRESHOLDS,
        "threshold_evaluation": {"overall_status": "PASS", "counts": {"PASS": 0, "WARN": 0, "FAIL": 0, "SKIP": 0}, "checks": [], "regressions": []},
        "skipped": [],
    }

    with tempfile.TemporaryDirectory(prefix="voxa-cmp-") as tmp:
        tmp_path = Path(tmp)
        disposable_home = tmp_path / "home"
        disposable_home.mkdir(mode=0o700)
        bench_env = dict(os.environ, HOME=str(disposable_home))

        fixtures = base.generate_fixtures(
            tmp_path,
            durations=durations,
            source=args.fixture_source,
            seed_wav=args.seed_wav,
        )
        report["fixtures"] = base.fixture_metadata_only(fixtures)

        if not worker_bin.is_file():
            raise base.BenchmarkError("voxa-speech binary not found; build it or pass --worker-bin")

        # 1. Measure IPC floor with mock engine (no engine args)
        mock_scenarios = base.benchmark_speech_worker(
            worker_bin,
            engine_args=[],
            model_spec={"kind": "parakeet_unified_english"},
            label="voxa-speech (mock)",
            fixtures=fixtures,
            runs=args.runs,
            warmup=args.warmup,
            env=bench_env,
        )
        report["raw_scenarios"]["ipc_mock"] = mock_scenarios
        report["ipc_overhead"] = extract_ipc_overhead(mock_scenarios)

        # 2. Measure head-to-head isolated vs. legacy per model
        legacy_available = legacy_bin.is_file()
        if not legacy_available:
            report["skipped"].append("Legacy voxa binary not found; skipped in-process comparison.")

        for model_name in models:
            meta = MODEL_CATALOG[model_name]
            model_info = inspect_model_file(model_dir, model_name) if model_dir else None
            if model_info is not None:
                report["models"].append(model_info)

            if args.worker_engine_args is None and model_info is None:
                report["skipped"].append(f"Model '{model_name}' ({meta['filename']}) not found locally; skipped.")
                continue

            legacy_scenarios = []
            if legacy_available:
                if args.worker_engine_args is None and args.fixture_source == "synthetic":
                    report["skipped"].append(
                        f"Legacy model '{model_name}' requires speech audio; pass --fixture-source wav --seed-wav <path> or --fixture-source say."
                    )
                else:
                    legacy_scenarios = base.benchmark_legacy_mcp(
                        legacy_bin,
                        model_name=model_name,
                        fixtures=fixtures,
                        audio_dir=tmp_path,
                        runs=args.runs,
                        warmup=args.warmup,
                        env=bench_env,
                    )
                    report["raw_scenarios"]["legacy"].extend(legacy_scenarios)

            for backend in backends:
                if args.worker_engine_args is not None:
                    engine_args = [a for a in args.worker_engine_args.split() if a]
                else:
                    engine_args = [
                        "--engine",
                        meta["engine"],
                        "--model-dir",
                        str(model_dir),
                        "--backend",
                        backend,
                    ]
                iso_scenarios = base.benchmark_speech_worker(
                    worker_bin,
                    engine_args=engine_args,
                    model_spec=meta["worker_spec"],
                    label=f"voxa-speech ({model_name}/{backend})",
                    fixtures=fixtures,
                    runs=args.runs,
                    warmup=args.warmup,
                    env=bench_env,
                )
                report["raw_scenarios"]["isolated"].extend(iso_scenarios)

                if legacy_scenarios:
                    report["comparisons"].extend(
                        build_comparisons(
                            iso_scenarios,
                            legacy_scenarios,
                            report["ipc_overhead"],
                            model_name=model_name,
                            backend=backend,
                        )
                    )

    report["threshold_evaluation"] = evaluate_thresholds(
        report["comparisons"],
        report["ipc_overhead"],
        DEFAULT_THRESHOLDS,
    )
    return base.redact_value(report)


def parse_args(argv=None):
    parser = argparse.ArgumentParser(
        description="Voxa isolated vs. in-process speech inference comparison benchmark"
    )
    parser.add_argument("--worker-bin", default=None, help="Path to voxa-speech binary")
    parser.add_argument("--legacy-bin", default=None, help="Path to legacy Voxa.app/Contents/MacOS/voxa binary")
    parser.add_argument("--model-dir", default=None, help="Directory containing local ggml-*.bin model weights")
    parser.add_argument("--models", default="base", help="Comma-separated models to compare (base,small)")
    parser.add_argument("--backends", default="auto", help="Comma-separated worker backends (auto,cpu)")
    parser.add_argument("--durations", default="2,5,15", help="Comma-separated fixture durations in seconds")
    parser.add_argument("--runs", type=int, default=5, help="Measured trials per scenario (default: 5)")
    parser.add_argument("--warmup", type=int, default=1, help="Warmup iterations for warm runs (default: 1)")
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
    parser.add_argument(
        "--fail-on-regression",
        action="store_true",
        help="Exit with code 1 if any release threshold check is FAIL",
    )
    parser.add_argument(
        "--worker-engine-args",
        default=None,
        help="Override voxa-speech engine CLI args (for test harnesses)",
    )
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_args(argv)
    if args.runs < 1:
        raise base.BenchmarkError("--runs must be at least 1")
    report = run_comparison(args)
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

    if args.fail_on_regression and report["threshold_evaluation"]["overall_status"] == "FAIL":
        return 1
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except base.BenchmarkError as exc:
        sys.stderr.write(f"benchmark_comparison: {exc}\n")
        raise SystemExit(2)
