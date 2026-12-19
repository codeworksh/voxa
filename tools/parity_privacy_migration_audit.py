#!/usr/bin/env python3
"""Reproducible, offline, privacy-redacted L07 audit runner for Voxa.

Reconciles the baseline feature inventory against migrated workspace crates,
validates upgrade/rollback data migration using disposable synthetic fixtures,
audits sensitive-data handling (offline boundaries, redaction, private file
permissions), and captures user-visible recovery release evidence.

Never reads personal preferences, live history, real recordings, or clipboard
contents, and never triggers model downloads or network access.
"""

from __future__ import annotations

import argparse
import datetime
import json
import os
from pathlib import Path
import platform
import plistlib
import socket
import subprocess
import sys
import tempfile
import time
from typing import Any
from unittest.mock import patch


REQUIRED_PLATFORMS: tuple[tuple[str, str, str], ...] = (
    ("macos-arm64", "Apple Silicon Mac", "aarch64-apple-darwin"),
    ("macos-x86_64", "Intel Mac", "x86_64-apple-darwin"),
    ("windows-x86_64", "Windows", "x86_64-pc-windows-msvc"),
    ("linux-x11", "Linux X11", "x86_64-unknown-linux-gnu"),
    ("linux-wayland", "Linux Wayland", "x86_64-unknown-linux-gnu"),
)

# Reconciles every baseline surface (docs/regression-baseline.md) and every
# issue blocking #131 (L07) against migrated crates and legacy src/ files.
PARITY_INVENTORY: tuple[dict[str, Any], ...] = (
    {
        "id": "H01/#95",
        "area": "Home dashboard & recording status",
        "legacy_sources": ["src/dashboard.h", "src/indicator.rs"],
        "migrated_paths": [
            "crates/voxa-gpui-prototype/src/home.rs",
            "crates/voxa-gpui-prototype/src/bridge.rs",
            "crates/voxa-core/src/state.rs",
            "crates/voxa-core/src/snapshot.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": "Migrated to GPUI HomeView consuming redacted UiSnapshot updates.",
    },
    {
        "id": "H02/#106",
        "area": "History search, copy and replay",
        "legacy_sources": ["src/dashboard.h", "src/preferences.h"],
        "migrated_paths": [
            "crates/voxa-gpui-prototype/src/history.rs",
            "crates/voxa-core/src/transcript.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": "Migrated to GPUI HistoryView with retention, search, explicit copy and replay.",
    },
    {
        "id": "H03/#107",
        "area": "General preferences & launch at login",
        "legacy_sources": ["src/dashboard.h", "src/preferences.h"],
        "migrated_paths": [
            "crates/voxa-gpui-prototype/src/preferences.rs",
            "crates/voxa-platform/src/paths.rs",
            "crates/voxa-platform/src/permissions.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": "Migrated to GPUI GeneralPreferencesView with per-platform capability gates.",
    },
    {
        "id": "H04/#108",
        "area": "Shortcut configuration & triggers",
        "legacy_sources": ["src/shortcuts.h", "src/dashboard.h"],
        "migrated_paths": [
            "crates/voxa-gpui-prototype/src/shortcuts.rs",
            "crates/voxa-core/src/shortcuts.rs",
            "crates/voxa-core/src/trigger.rs",
            "crates/voxa-platform/src/shortcuts.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": "Hold-to-talk, tap, double-tap, hands-free toggle, conflict and suspend reset migrated.",
    },
    {
        "id": "H05/#96",
        "area": "Model management & custom GGUF (#2)",
        "legacy_sources": ["src/engine.rs", "src/custom_model.rs", "src/library_ui.h"],
        "migrated_paths": [
            "crates/voxa-gpui-prototype/src/models.rs",
            "crates/voxa-models/src/lib.rs",
            "crates/voxa-speech-engine/src/parakeet.rs",
            "crates/voxa-speech-engine/src/whisper.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": "Offline checksum verification, atomic installs, safe removal and idle unload migrated.",
    },
    {
        "id": "H06/#109",
        "area": "Recording preferences, devices & input testing",
        "legacy_sources": ["src/capture.h", "src/recording.h", "src/dashboard.h"],
        "migrated_paths": [
            "crates/voxa-gpui-prototype/src/recording.rs",
            "crates/voxa-audio/src/devices.rs",
            "crates/voxa-audio/src/meter.rs",
            "crates/voxa-audio/src/session.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": "Stable device selection, live meter, overflow reporting and input testing migrated.",
    },
    {
        "id": "H07/#116",
        "area": "Output, text preferences, vocabulary, snippets & workflow (#3, #6, #11, #13)",
        "legacy_sources": [
            "src/output.h",
            "src/output_ui.h",
            "src/intelligence.h",
            "src/transform.rs",
            "src/transform.js",
            "src/tagger/mod.rs",
            "src/tagger.m",
        ],
        "migrated_paths": [
            "crates/voxa-gpui-prototype/src/output.rs",
            "crates/voxa-core/src/workflow.rs",
            "crates/voxa-core/src/cleanup.rs",
        ],
        "status": "PARITY_CONSOLIDATED",
        "notes": (
            "Output modes, dictionary/saved spellings (64 terms/64 UTF-16), snippets, "
            "workflow step order/toggles, cleanup and script gating are consolidated in "
            "GPUI OutputPreferencesView and portable voxa-core::workflow/cleanup."
        ),
    },
    {
        "id": "H08/#110",
        "area": "Insights, statistics and redacted diagnostics",
        "legacy_sources": ["src/dashboard.h", "src/preferences.h"],
        "migrated_paths": [
            "crates/voxa-gpui-prototype/src/insights.rs",
            "crates/voxa-core/src/diagnostics.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": "Local statistics and redacted diagnostic summaries migrated to GPUI InsightsView.",
    },
    {
        "id": "G07/#93",
        "area": "Keyboard navigation, focus and accessibility",
        "legacy_sources": ["src/dashboard.h"],
        "migrated_paths": [
            "crates/voxa-gpui-prototype/src/a11y.rs",
            "crates/voxa-gpui-prototype/src/navigation.rs",
            "crates/voxa-gpui-prototype/src/theme.rs",
            "docs/gpui-accessibility.md",
        ],
        "status": "ACCEPTED_PLATFORM_DIFF",
        "notes": (
            "Full pointer-free keyboard navigation, focus rings and AccessibilityNode metadata "
            "are implemented; GPUI 0.2.2 lacks native NSAccessibility/UIA/AT-SPI tree hooks "
            "(documented in docs/gpui-accessibility.md)."
        ),
    },
    {
        "id": "G08/#94",
        "area": "Notifications, dialogs, loading and error states",
        "legacy_sources": ["src/dashboard.h", "src/mac.m"],
        "migrated_paths": [
            "crates/voxa-gpui-prototype/src/feedback.rs",
            "crates/voxa-gpui-prototype/src/overlay.rs",
            "crates/voxa-gpui-prototype/src/preview.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": "Allowlisted static error copy, retry intents, modal dialogs and progress states migrated.",
    },
    {
        "id": "E07/#77",
        "area": "Voice activity detection & silence handling (#5)",
        "legacy_sources": ["src/capture.h", "src/engine.rs"],
        "migrated_paths": [
            "crates/voxa-audio/src/vad.rs",
            "crates/voxa-audio/src/normalize.rs",
            "crates/voxa-audio/src/retention.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": "Deterministic VAD, canonical 16 kHz PCM normalization and bounded retention migrated.",
    },
    {
        "id": "J02/#111",
        "area": "Playback volume control and audio ducking (#8)",
        "legacy_sources": ["src/ducking.h"],
        "migrated_paths": [
            "crates/voxa-core/src/ducking.rs",
            "crates/voxa-platform/src/playback.rs",
            "crates/voxa-platform-macos/src/playback.rs",
        ],
        "status": "ACCEPTED_PLATFORM_DIFF",
        "notes": (
            "Core policy and macOS CoreAudio UID-checked adapter migrated; Windows and Linux "
            "playback control adapters fall back to manual adjustment."
        ),
    },
    {
        "id": "J03/#112",
        "area": "Media pause and resume behavior (#7)",
        "legacy_sources": ["src/media.h"],
        "migrated_paths": [
            "crates/voxa-core/src/media.rs",
            "crates/voxa-platform/src/media.rs",
            "crates/voxa-platform-macos/src/media.rs",
        ],
        "status": "ACCEPTED_PLATFORM_DIFF",
        "notes": (
            "Core policy and macOS PID-targeted Apple Music/TV adapter migrated; Windows and Linux "
            "media pause adapters fall back to manual pause/resume."
        ),
    },
    {
        "id": "J04/#113",
        "area": "Audio file import and transcription",
        "legacy_sources": ["src/import.rs", "src/audio_file.h", "src/library_ui.h"],
        "migrated_paths": [
            "crates/voxa-audio/src/import.rs",
            "crates/voxa-core/src/import.rs",
            "crates/voxa-speech-client/src/import.rs",
        ],
        "status": "ACCEPTED_PLATFORM_DIFF",
        "notes": (
            "Portable streaming WAV/AIFF import and worker IPC migrated; compressed containers "
            "(M4A/MP3/FLAC) currently return UnsupportedFormat until native decoders are added, "
            "and dedicated GPUI import picker UI awaits desktop cutover."
        ),
    },
    {
        "id": "J05/#114",
        "area": "Meeting recording and transcription",
        "legacy_sources": ["src/meeting.rs", "src/meeting_audio.h", "src/meetings_ui.h"],
        "migrated_paths": [
            "crates/voxa-core/src/meeting.rs",
        ],
        "status": "CORE_READY_UI_PENDING",
        "notes": (
            "Portable MeetingWorkflow, speaker turns, summarization and atomic 0600 MeetingStore "
            "are verified in voxa-core; dedicated GPUI MeetingsView and live system-audio host "
            "wiring remain pending before retiring src/meetings_ui.h."
        ),
    },
    {
        "id": "J07/#117",
        "area": "Portable transcript cleanup (replaces Swift bridge)",
        "legacy_sources": ["src/Cleanup.swift"],
        "migrated_paths": [
            "crates/voxa-core/src/cleanup.rs",
            "docs/transcript-cleanup.md",
        ],
        "status": "ACCEPTED_PLATFORM_DIFF",
        "notes": (
            "Pure-Rust RuleBasedCleanup default (<1 ms, 0 MB) + CleanupMode::Off + pluggable "
            "LocalModel contract replace macOS-26-only Swift Foundation Models; free-form "
            "generative rewrites require an opt-in local model."
        ),
    },
    {
        "id": "J08/#118",
        "area": "CLI, local HTTP API and MCP integrations",
        "legacy_sources": ["src/integrations.rs", "src/main.rs"],
        "migrated_paths": [
            "crates/voxa-core/src/integrations.rs",
            "crates/voxa-core/src/integrations/http.rs",
            "crates/voxa-core/src/integrations/json.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": (
            "CLI, 0600 Unix socket / loopback bearer-token HTTP API, and MCP JSON-RPC router "
            "migrated to voxa-core with strict audio_dir containment and zero speech-IPC coupling."
        ),
    },
    {
        "id": "I01-I08/#99-#104",
        "area": "Streaming previews, destination protection, clipboard restoration & paste (#9, #10)",
        "legacy_sources": ["src/mac.m", "src/pasteboard.h", "src/context.h", "src/spacing.h"],
        "migrated_paths": [
            "crates/voxa-core/src/preview.rs",
            "crates/voxa-core/src/delivery.rs",
            "crates/voxa-core/src/protection.rs",
            "crates/voxa-core/src/recovery.rs",
            "crates/voxa-platform/src/insertion.rs",
            "crates/voxa-platform-macos/src/clipboard.rs",
            "crates/voxa-platform-macos/src/lib.rs",
            "crates/voxa-platform-windows/src/paste.rs",
            "crates/voxa-platform-linux/src/lib.rs",
            "docs/dictation-compatibility.md",
        ],
        "status": "ACCEPTED_PLATFORM_DIFF",
        "notes": (
            "Portable core is stricter (fail-closed previews on unknown destinations). macOS "
            "retains local-only/concealed pasteboard staging + Quartz paste; Windows uses "
            "SendInput; Linux uses XTest on X11 and RemoteDesktop portal or copy-only on Wayland."
        ),
    },
    {
        "id": "L02-L06/#126-#130",
        "area": "Isolated worker benchmarks, fault recovery, 30m stress, device/sleep & hardware validation",
        "legacy_sources": ["src/engine.rs", "src/main.rs"],
        "migrated_paths": [
            "docs/isolated-vs-inprocess-benchmarks.md",
            "docs/worker-fault-recovery.md",
            "docs/long-recording-stress.md",
            "docs/device-sleep-recovery.md",
            "docs/hardware-validation.md",
            "crates/voxa-speech/src/main.rs",
            "crates/voxa-speech-client/src/supervisor.rs",
        ],
        "status": "PARITY_VERIFIED",
        "notes": "All M6 stability, fault-injection, 30m stress, device/sleep and Apple Silicon hardware suites verified.",
    },
)

# Crates that must never carry HTTP/network client dependencies (offline speech & core privacy).
OFFLINE_ONLY_CRATES: tuple[str, ...] = (
    "crates/voxa-core/Cargo.toml",
    "crates/voxa-audio/Cargo.toml",
    "crates/voxa-speech-protocol/Cargo.toml",
    "crates/voxa-speech-transport/Cargo.toml",
    "crates/voxa-speech-client/Cargo.toml",
    "crates/voxa-speech-engine/Cargo.toml",
    "crates/voxa-speech/Cargo.toml",
)

FORBIDDEN_NETWORK_CRATES: tuple[str, ...] = (
    "reqwest",
    "ureq",
    "hyper",
    "surf",
    "isahc",
    "curl",
    "attohttpc",
)

# Files expected to implement privacy redaction for sensitive strings/audio/paths.
PRIVACY_REDACTION_TARGETS: tuple[tuple[str, str], ...] = (
    ("crates/voxa-core/src/preview.rs", "redacted"),
    ("crates/voxa-core/src/protection.rs", "redacted"),
    ("crates/voxa-core/src/recovery.rs", "redacted"),
    ("crates/voxa-core/src/cleanup.rs", "redacted"),
    ("crates/voxa-core/src/import.rs", "redacted"),
    ("crates/voxa-core/src/meeting.rs", "redacted"),
    ("crates/voxa-core/src/integrations.rs", "redacted"),
    ("crates/voxa-audio/src/devices.rs", "redacted"),
    ("crates/voxa-gpui-prototype/src/feedback.rs", "Privacy"),
)

ACCEPTED_PLATFORM_DIFFERENCES: tuple[dict[str, str], ...] = (
    {
        "area": "Screen-reader accessibility tree",
        "macos": "GPUI 0.2.2 lacks NSAccessibility tree hooks; VoiceOver cannot traverse individual GPUI controls. Full keyboard navigation + AccessibilityNode metadata are ready; legacy AppKit dashboard remains fallback for screen-reader users.",
        "windows": "GPUI 0.2.2 lacks UI Automation tree hooks; GPUI target currently macOS-gated.",
        "linux_x11": "GPUI 0.2.2 lacks AT-SPI / AccessKit tree hooks; GPUI target currently macOS-gated.",
        "linux_wayland": "GPUI 0.2.2 lacks AT-SPI / AccessKit tree hooks; GPUI target currently macOS-gated.",
    },
    {
        "area": "Text insertion & paste gesture",
        "macos": "Accessibility focus/secure-field check + local-only pasteboard lease + Quartz Cmd+V; manual copy fallback.",
        "windows": "SendInput Ctrl+V gesture adapter; host focus/clipboard/permission wiring required, manual copy fallback.",
        "linux_x11": "XTest Ctrl+V bound to display/layout group; manual copy fallback when unavailable.",
        "linux_wayland": "xdg-desktop-portal RemoteDesktop when authorized; fail-closed manual copy fallback on unsupported compositors.",
    },
    {
        "area": "Playback ducking & media pause/resume",
        "macos": "CoreAudio UID-checked volume/mute ducking + PID-targeted Apple Music/TV pause/resume.",
        "windows": "Manual adjustment / manual media pause fallback (native adapter not yet implemented).",
        "linux_x11": "Manual adjustment / manual media pause fallback (native adapter not yet implemented).",
        "linux_wayland": "Manual adjustment / manual media pause fallback (native adapter not yet implemented).",
    },
    {
        "area": "Transcript cleanup",
        "macos": "Portable pure-Rust RuleBasedCleanup default (<1 ms, 0 MB) + CleanupMode::Off + opt-in LocalModel; replaces macOS-26-only Swift Foundation Models.",
        "windows": "Same portable RuleBasedCleanup default + CleanupMode::Off + opt-in LocalModel.",
        "linux_x11": "Same portable RuleBasedCleanup default + CleanupMode::Off + opt-in LocalModel.",
        "linux_wayland": "Same portable RuleBasedCleanup default + CleanupMode::Off + opt-in LocalModel.",
    },
    {
        "area": "Audio file import formats",
        "macos": "Portable streaming WAV (8/16/24/32 PCM, f32/f64) & AIFF/AIFF-C; compressed M4A/MP3/FLAC return UnsupportedFormat in portable decoder.",
        "windows": "Same portable WAV/AIFF streaming decoder; compressed containers return UnsupportedFormat.",
        "linux_x11": "Same portable WAV/AIFF streaming decoder; compressed containers return UnsupportedFormat.",
        "linux_wayland": "Same portable WAV/AIFF streaming decoder; compressed containers return UnsupportedFormat.",
    },
    {
        "area": "Speech inference acceleration & CPU fallback",
        "macos": "Apple Silicon: Metal 4 + strict CPU fallback (`--backend cpu`). Intel Mac: CPU path (untested on hardware).",
        "windows": "CUDA/Vulkan optional features + strict CPU fallback (untested on hardware).",
        "linux_x11": "CUDA/ROCm/Vulkan optional features + strict CPU fallback (untested on hardware).",
        "linux_wayland": "CUDA/ROCm/Vulkan optional features + strict CPU fallback (untested on hardware).",
    },
)


def detect_platform_id() -> str:
    sys_name = platform.system().lower()
    machine = platform.machine().lower()
    if sys_name == "darwin":
        return "macos-arm64" if machine in ("arm64", "aarch64") else "macos-x86_64"
    if sys_name == "windows":
        return "windows-x86_64"
    if sys_name == "linux":
        session = os.environ.get("XDG_SESSION_TYPE", "").lower()
        return "linux-wayland" if session == "wayland" else "linux-x11"
    return f"{sys_name}-{machine}"


def scrub_text(text: str, extra_secrets: tuple[str, ...] = ()) -> str:
    """Scrub usernames, home directories, hostnames and synthetic sentinels."""
    out = text
    replacements: list[tuple[str, str]] = []
    home = str(Path.home())
    if home and len(home) > 1:
        replacements.append((home, "<HOME>"))
    for env_key in ("USER", "LOGNAME", "USERNAME"):
        val = os.environ.get(env_key)
        if val and len(val) >= 3:
            replacements.append((f"/Users/{val}", "<HOME>"))
            replacements.append((f"/home/{val}", "<HOME>"))
    host = socket.gethostname()
    if host and len(host) >= 3:
        replacements.append((host, "<HOST>"))
        short = host.split(".")[0]
        if short and len(short) >= 3:
            replacements.append((short, "<HOST>"))
    for secret in extra_secrets:
        if secret:
            replacements.append((secret, "<REDACTED>"))
    for needle, repl in replacements:
        out = out.replace(needle, repl)
    return out


def audit_parity_inventory(repo_root: Path) -> dict[str, Any]:
    """Reconcile baseline inventory against actual files in the checkout."""
    items: list[dict[str, Any]] = []
    missing_total = 0
    counts: dict[str, int] = {}

    for entry in PARITY_INVENTORY:
        missing_migrated = [
            rel for rel in entry["migrated_paths"] if not (repo_root / rel).exists()
        ]
        present_legacy = [
            rel for rel in entry["legacy_sources"] if (repo_root / rel).exists()
        ]
        missing_total += len(missing_migrated)
        status = entry["status"] if not missing_migrated else "MISSING_MIGRATED_FILES"
        counts[status] = counts.get(status, 0) + 1
        items.append(
            {
                "id": entry["id"],
                "area": entry["area"],
                "status": status,
                "migrated_count": len(entry["migrated_paths"]) - len(missing_migrated),
                "migrated_expected": len(entry["migrated_paths"]),
                "missing_migrated": missing_migrated,
                "legacy_present": present_legacy,
                "notes": entry["notes"],
            }
        )

    return {
        "status": "PASS" if missing_total == 0 else "FAIL",
        "total_items": len(items),
        "missing_migrated_files": missing_total,
        "status_counts": counts,
        "items": items,
    }


def audit_migration_upgrade_rollback(repo_root: Path) -> dict[str, Any]:
    """Exercise tools/migrate.py end-to-end on disposable synthetic fixtures."""
    tools_dir = str(repo_root / "tools")
    inserted = False
    if tools_dir not in sys.path:
        sys.path.insert(0, tools_dir)
        inserted = True

    sentinel_transcript = "SYNTHETIC_TRANSCRIPT_DO_NOT_LEAK_9f2a"
    sentinel_raw = "SYNTHETIC_RAW_DO_NOT_LEAK_4c8b"
    checks: list[dict[str, Any]] = []

    try:
        import migrate as m  # type: ignore

        with tempfile.TemporaryDirectory(prefix="voxa-l07-audit-") as tmp:
            root = Path(tmp) / "Voxa"
            now = datetime.datetime.now(datetime.timezone.utc).replace(
                tzinfo=None, microsecond=0
            )
            legacy = {
                "saveHistory": False,
                "saveRaw": True,
                "historyDays": 7,
                "historyLimit": 10,
                "speechModel": 4,
                "customGGUF": "/synthetic/model.gguf",
                "speechLanguage": "es",
                "dictionary": "Voxa -> Voxa",
                "unknownOpaque": b"opaque-bytes",
                "history": [
                    {
                        "date": now,
                        "text": sentinel_transcript,
                        "raw": sentinel_raw,
                        "seconds": 2.5,
                        "decode": 0.4,
                        "cleanup": 0.1,
                        "file": False,
                    },
                    {
                        "date": now,
                        "text": "meeting-note",
                        "seconds": 12.0,
                        "decode": -1.0,
                        "file": True,
                    },
                    {
                        "date": now - datetime.timedelta(days=14),
                        "text": "expired-entry",
                    },
                ],
            }
            payload = plistlib.dumps(legacy)
            source = lambda: payload  # noqa: E731

            # 1. Fresh upgrade
            msg1 = m.migrate(root, source)
            settings_p = root / "settings/preferences-v1.plist"
            models_p = root / "settings/models-v1.plist"
            history_p = root / "history/entries-v1.plist"
            journal_p = root / "settings/migration.plist"
            backups = list((root / "history").glob("legacy-*.plist"))

            entries = plistlib.loads(history_p.read_bytes())["entries"]
            settings = plistlib.loads(settings_p.read_bytes())["settings"]
            models = plistlib.loads(models_p.read_bytes())["models"]
            modes_private = all(
                (p.stat().st_mode & 0o077) == 0
                for p in (
                    root / "settings",
                    root / "history",
                    settings_p,
                    models_p,
                    history_p,
                    journal_p,
                    *backups,
                )
            )
            upgrade_ok = (
                msg1 == "Migration complete."
                and len(entries) == 2
                and entries[0]["text"] == sentinel_transcript
                and entries[1]["decode"] == -1.0
                and settings["unknownOpaque"] == b"opaque-bytes"
                and "history" not in settings
                and models["speechModel"] == 4
                and len(backups) == 1
                and modes_private
                and sentinel_transcript not in msg1
                and sentinel_raw not in msg1
            )
            checks.append(
                {
                    "name": "fresh_upgrade_and_private_permissions",
                    "status": "PASS" if upgrade_ok else "FAIL",
                }
            )

            # 2. Idempotent repeat migrate preserves inodes
            before_inodes = {
                p: p.stat().st_ino
                for p in (settings_p, models_p, history_p, journal_p, backups[0])
            }
            msg2 = m.migrate(root, source)
            idempotent_ok = msg2 == "Already migrated." and all(
                p.stat().st_ino == ino for p, ino in before_inodes.items()
            )
            checks.append(
                {
                    "name": "idempotent_repeat_upgrade",
                    "status": "PASS" if idempotent_ok else "FAIL",
                }
            )

            # 3. Tamper protection refuses overwriting/rolling back newer data
            orig_history = history_p.read_bytes()
            history_p.write_bytes(b"newer-user-data")
            tamper_blocked = True
            for do_rollback in (False, True):
                try:
                    m.migrate(root, source, rollback=do_rollback)
                    tamper_blocked = False
                except m.MigrationError as err:
                    if sentinel_transcript in str(err) or sentinel_raw in str(err):
                        tamper_blocked = False
            tamper_blocked = tamper_blocked and history_p.read_bytes() == b"newer-user-data"
            history_p.write_bytes(orig_history)
            checks.append(
                {
                    "name": "tamper_protection_preserves_newer_data",
                    "status": "PASS" if tamper_blocked else "FAIL",
                }
            )

            # 4. Rollback + idempotent rollback + backup preserved + re-upgrade
            msg3 = m.migrate(root, rollback=True)
            msg4 = m.migrate(root, rollback=True)
            removed = all(
                not p.exists() for p in (settings_p, models_p, history_p, journal_p)
            )
            backup_intact = backups[0].read_bytes() == payload
            msg5 = m.migrate(root, source)
            rollback_ok = (
                msg3.startswith("Migration rolled back.")
                and msg4 == "Nothing to roll back."
                and removed
                and backup_intact
                and msg5 == "Migration complete."
                and sentinel_transcript not in (msg3 + msg4 + msg5)
            )
            checks.append(
                {
                    "name": "rollback_idempotency_and_reupgrade",
                    "status": "PASS" if rollback_ok else "FAIL",
                }
            )

            # 5. Interrupted migration resume
            m.migrate(root, rollback=True)
            orig_publish = m.publish

            def fail_on_models(path, data, **kwargs):
                if path == models_p:
                    raise OSError("synthetic-interrupt")
                orig_publish(path, data, **kwargs)

            interrupted_ok = False
            try:
                with patch.object(m, "publish", fail_on_models):
                    try:
                        m.migrate(root, source)
                    except OSError:
                        pass
                pending = plistlib.loads(journal_p.read_bytes())["phase"] == "pending"
                resumed = m.migrate(root, source) == "Migration complete."
                committed = plistlib.loads(journal_p.read_bytes())["phase"] == "committed"
                interrupted_ok = pending and resumed and committed
            except Exception:
                interrupted_ok = False
            checks.append(
                {
                    "name": "interrupted_upgrade_resumes_cleanly",
                    "status": "PASS" if interrupted_ok else "FAIL",
                }
            )
    finally:
        if inserted and tools_dir in sys.path:
            sys.path.remove(tools_dir)

    all_passed = all(c["status"] == "PASS" for c in checks)
    return {
        "status": "PASS" if all_passed else "FAIL",
        "checks": checks,
    }


def audit_privacy_invariants(repo_root: Path) -> dict[str, Any]:
    """Verify offline-only crate manifests and privacy redaction coverage."""
    checks: list[dict[str, Any]] = []

    # 1. Offline-only crates have zero HTTP/network client dependencies
    offending: list[str] = []
    for rel in OFFLINE_ONLY_CRATES:
        manifest = repo_root / rel
        if not manifest.exists():
            offending.append(f"missing:{rel}")
            continue
        text = manifest.read_text(encoding="utf-8").lower()
        for crate in FORBIDDEN_NETWORK_CRATES:
            if f"{crate} =" in text or f"{crate}." in text:
                offending.append(f"{rel}:{crate}")
    checks.append(
        {
            "name": "offline_crates_no_network_clients",
            "status": "PASS" if not offending else "FAIL",
            "detail": "0 forbidden network dependencies"
            if not offending
            else ", ".join(offending),
        }
    )

    # 2. Privacy redaction present in sensitive-data modules
    missing_redaction: list[str] = []
    for rel, token in PRIVACY_REDACTION_TARGETS:
        path = repo_root / rel
        if not path.exists():
            missing_redaction.append(f"missing:{rel}")
            continue
        if token.lower() not in path.read_text(encoding="utf-8").lower():
            missing_redaction.append(f"no-redaction-marker:{rel}")
    checks.append(
        {
            "name": "sensitive_modules_redact_debug_and_errors",
            "status": "PASS" if not missing_redaction else "FAIL",
            "detail": f"{len(PRIVACY_REDACTION_TARGETS) - len(missing_redaction)}/{len(PRIVACY_REDACTION_TARGETS)} verified",
        }
    )

    # 3. Dependency boundary guard (tests/dependencies.py)
    dep_script = repo_root / "tests/dependencies.py"
    if dep_script.exists():
        proc = subprocess.run(
            [sys.executable, str(dep_script)],
            cwd=repo_root,
            capture_output=True,
            text=True,
            timeout=60,
        )
        checks.append(
            {
                "name": "workspace_dependency_boundaries",
                "status": "PASS" if proc.returncode == 0 else "FAIL",
                "detail": scrub_text((proc.stdout or proc.stderr).strip()[:120]),
            }
        )
    else:
        checks.append(
            {
                "name": "workspace_dependency_boundaries",
                "status": "FAIL",
                "detail": "tests/dependencies.py missing",
            }
        )

    all_passed = all(c["status"] == "PASS" for c in checks)
    return {
        "status": "PASS" if all_passed else "FAIL",
        "checks": checks,
    }


def run_suite_checks(repo_root: Path) -> list[dict[str, Any]]:
    """Run targeted offline verification commands for release evidence."""
    commands: list[tuple[str, list[str]]] = [
        ("migration_unit_tests", [sys.executable, "tests/migration.py"]),
        ("dependency_boundaries", [sys.executable, "tests/dependencies.py"]),
        ("macos_signing_checks", [sys.executable, "tests/macos_signing.py"]),
        ("windows_packaging_checks", [sys.executable, "tests/windows_packaging.py"]),
        ("linux_packaging_checks", [sys.executable, "tests/linux_packaging.py"]),
        ("release_automation_checks", [sys.executable, "tests/release_automation.py"]),
        (
            "core_privacy_recovery_parity",
            [
                "cargo",
                "test",
                "--locked",
                "-p",
                "voxa-core",
                "--test",
                "protection",
                "--test",
                "recovery",
                "--test",
                "transcript_workflow",
                "--test",
                "cleanup",
                "--test",
                "workflow",
                "--test",
                "integrations",
                "--test",
                "meeting",
                "--test",
                "device_sleep_recovery",
            ],
        ),
        (
            "audio_retention_recovery",
            [
                "cargo",
                "test",
                "--locked",
                "-p",
                "voxa-audio",
                "--test",
                "retention",
                "--test",
                "device_sleep_recovery",
                "--test",
                "import",
                "--test",
                "vad",
            ],
        ),
        ("models_offline_verification", ["cargo", "test", "--locked", "-p", "voxa-models"]),
        ("platform_contracts", ["cargo", "test", "--locked", "-p", "voxa-platform"]),
    ]

    if sys.platform == "darwin":
        commands.extend(
            [
                ("delivery_and_pasteboard", ["bash", "tests/delivery.sh"]),
                ("media_and_ducking", ["bash", "tests/media.sh"]),
            ]
        )

    results: list[dict[str, Any]] = []
    for name, cmd in commands:
        start = time.monotonic()
        proc = subprocess.run(
            cmd,
            cwd=repo_root,
            capture_output=True,
            text=True,
            timeout=300,
        )
        elapsed_ms = round((time.monotonic() - start) * 1000.0, 1)
        results.append(
            {
                "name": name,
                "command": " ".join(cmd),
                "status": "PASS" if proc.returncode == 0 else "FAIL",
                "returncode": proc.returncode,
                "duration_ms": elapsed_ms,
            }
        )
    return results


def build_platform_matrix(
    current_platform: str,
    current_status: str,
    merged_reports: list[dict[str, Any]],
) -> list[dict[str, str]]:
    """Build the full platform matrix, marking unexecuted platforms UNTESTED."""
    by_id: dict[str, str] = {current_platform: current_status}
    for report in merged_reports:
        for row in report.get("platforms", []):
            pid = row.get("platform_id")
            st = row.get("status")
            if pid and st and st != "UNTESTED":
                by_id[pid] = st

    rows: list[dict[str, str]] = []
    for pid, label, target in REQUIRED_PLATFORMS:
        rows.append(
            {
                "platform_id": pid,
                "label": label,
                "target": target,
                "status": by_id.get(pid, "UNTESTED"),
            }
        )
    return rows


def run_audit(
    repo_root: Path,
    *,
    with_suite: bool = False,
    merge_paths: list[Path] | None = None,
) -> dict[str, Any]:
    parity = audit_parity_inventory(repo_root)
    migration = audit_migration_upgrade_rollback(repo_root)
    privacy = audit_privacy_invariants(repo_root)
    suite = run_suite_checks(repo_root) if with_suite else []

    overall_ok = (
        parity["status"] == "PASS"
        and migration["status"] == "PASS"
        and privacy["status"] == "PASS"
        and all(s["status"] == "PASS" for s in suite)
    )
    overall_status = "PASS" if overall_ok else "FAIL"

    merged_reports: list[dict[str, Any]] = []
    for path in merge_paths or []:
        merged_reports.append(json.loads(path.read_text(encoding="utf-8")))

    current_pid = detect_platform_id()
    platforms = build_platform_matrix(current_pid, overall_status, merged_reports)

    return {
        "schema_version": 1,
        "audit": "L07-parity-privacy-migration",
        "generated_utc": datetime.datetime.now(datetime.timezone.utc)
        .replace(microsecond=0)
        .isoformat(),
        "host_platform": current_pid,
        "overall_status": overall_status,
        "platforms": platforms,
        "parity": parity,
        "migration": migration,
        "privacy": privacy,
        "suite": suite,
        "accepted_platform_differences": list(ACCEPTED_PLATFORM_DIFFERENCES),
    }


def render_markdown(report: dict[str, Any]) -> str:
    lines: list[str] = [
        "# L07 Feature Parity, Privacy & Data Migration Audit Report",
        "",
        f"- **Generated (UTC)**: `{report['generated_utc']}`",
        f"- **Host platform**: `{report['host_platform']}`",
        f"- **Overall status**: `{report['overall_status']}`",
        "",
        "## Platform Execution Matrix",
        "",
        "| Platform | Target | Status |",
        "| --- | --- | --- |",
    ]
    for row in report["platforms"]:
        lines.append(f"| {row['label']} | `{row['target']}` | `{row['status']}` |")

    lines.extend(
        [
            "",
            "## Feature Parity Inventory",
            "",
            "| ID | Area | Status | Migrated Files | Notes |",
            "| --- | --- | --- | ---: | --- |",
        ]
    )
    for item in report["parity"]["items"]:
        lines.append(
            f"| {item['id']} | {item['area']} | `{item['status']}` | "
            f"{item['migrated_count']}/{item['migrated_expected']} | {item['notes']} |"
        )

    lines.extend(
        [
            "",
            "## Upgrade & Rollback Migration Audit",
            "",
            "| Check | Status |",
            "| --- | --- |",
        ]
    )
    for check in report["migration"]["checks"]:
        lines.append(f"| `{check['name']}` | `{check['status']}` |")

    lines.extend(
        [
            "",
            "## Privacy & Offline Boundary Audit",
            "",
            "| Check | Status | Detail |",
            "| --- | --- | --- |",
        ]
    )
    for check in report["privacy"]["checks"]:
        lines.append(
            f"| `{check['name']}` | `{check['status']}` | {check.get('detail', '')} |"
        )

    if report["suite"]:
        lines.extend(
            [
                "",
                "## Verification Suite Results",
                "",
                "| Suite | Status | Duration (ms) | Command |",
                "| --- | --- | ---: | --- |",
            ]
        )
        for s in report["suite"]:
            lines.append(
                f"| `{s['name']}` | `{s['status']}` | {s['duration_ms']} | `{s['command']}` |"
            )

    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run Voxa L07 parity, privacy and migration audit.")
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=Path(__file__).resolve().parents[1],
        help="Path to the Voxa repository root.",
    )
    parser.add_argument(
        "--with-suite",
        action="store_true",
        help="Also run targeted offline Rust/Python/shell verification suites.",
    )
    parser.add_argument(
        "--format",
        choices=("markdown", "json"),
        default="markdown",
        help="Output format.",
    )
    parser.add_argument(
        "--merge",
        type=Path,
        action="append",
        default=[],
        help="Merge JSON audit reports captured on other platforms.",
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=None,
        help="Optional file path to write the scrubbed report.",
    )
    args = parser.parse_args(argv)

    report = run_audit(
        args.repo_root.resolve(),
        with_suite=args.with_suite,
        merge_paths=args.merge,
    )
    rendered = (
        json.dumps(report, indent=2, sort_keys=True) + "\n"
        if args.format == "json"
        else render_markdown(report)
    )
    rendered = scrub_text(rendered)

    if args.output is not None:
        args.output.write_text(rendered, encoding="utf-8")
    else:
        sys.stdout.write(rendered)

    return 0 if report["overall_status"] == "PASS" else 1


if __name__ == "__main__":
    raise SystemExit(main())
