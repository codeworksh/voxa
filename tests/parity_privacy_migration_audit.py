"""Deterministic unit tests for tools/parity_privacy_migration_audit.py.

Uses only synthetic fixtures and checkout metadata; never reads live user
preferences, history, recordings, or clipboard contents.
"""

from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
REPO_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO_ROOT / "tools"))

import parity_privacy_migration_audit as audit  # noqa: E402


class ParityPrivacyMigrationAuditTests(unittest.TestCase):
    def test_parity_inventory_reconciles_against_checkout(self):
        result = audit.audit_parity_inventory(REPO_ROOT)
        self.assertEqual(result["status"], "PASS", result)
        self.assertEqual(result["missing_migrated_files"], 0)
        self.assertGreaterEqual(result["total_items"], 18)
        statuses = {item["id"]: item["status"] for item in result["items"]}
        self.assertEqual(statuses["H01/#95"], "PARITY_VERIFIED")
        self.assertEqual(statuses["H07/#116"], "PARITY_CONSOLIDATED")
        self.assertEqual(statuses["J05/#114"], "CORE_READY_UI_PENDING")
        self.assertEqual(statuses["G07/#93"], "ACCEPTED_PLATFORM_DIFF")
        self.assertEqual(statuses["J07/#117"], "ACCEPTED_PLATFORM_DIFF")

    def test_migration_upgrade_rollback_audit_passes_with_synthetic_fixtures(self):
        result = audit.audit_migration_upgrade_rollback(REPO_ROOT)
        self.assertEqual(result["status"], "PASS", result)
        names = {c["name"]: c["status"] for c in result["checks"]}
        self.assertEqual(names["fresh_upgrade_and_private_permissions"], "PASS")
        self.assertEqual(names["idempotent_repeat_upgrade"], "PASS")
        self.assertEqual(names["tamper_protection_preserves_newer_data"], "PASS")
        self.assertEqual(names["rollback_idempotency_and_reupgrade"], "PASS")
        self.assertEqual(names["interrupted_upgrade_resumes_cleanly"], "PASS")

    def test_privacy_invariants_audit_passes(self):
        result = audit.audit_privacy_invariants(REPO_ROOT)
        self.assertEqual(result["status"], "PASS", result)
        for check in result["checks"]:
            self.assertEqual(check["status"], "PASS", check)

    def test_full_audit_json_and_markdown_scrub_sensitive_data(self):
        report = audit.run_audit(REPO_ROOT, with_suite=False)
        self.assertEqual(report["overall_status"], "PASS")
        json_text = audit.scrub_text(json.dumps(report, sort_keys=True))
        md_text = audit.scrub_text(audit.render_markdown(report))
        for rendered in (json_text, md_text):
            self.assertNotIn("SYNTHETIC_TRANSCRIPT_DO_NOT_LEAK", rendered)
            self.assertNotIn("SYNTHETIC_RAW_DO_NOT_LEAK", rendered)
            home = str(Path.home())
            if len(home) > 1:
                self.assertNotIn(home, rendered)

    def test_platform_matrix_marks_unexecuted_platforms_untested_and_merges(self):
        with tempfile.TemporaryDirectory() as tmp:
            win_report = Path(tmp) / "windows.json"
            win_report.write_text(
                json.dumps(
                    {
                        "platforms": [
                            {"platform_id": "windows-x86_64", "status": "PASS"},
                            {"platform_id": "linux-x11", "status": "UNTESTED"},
                        ]
                    }
                ),
                encoding="utf-8",
            )
            report = audit.run_audit(
                REPO_ROOT, with_suite=False, merge_paths=[win_report]
            )
            by_id = {row["platform_id"]: row["status"] for row in report["platforms"]}
            self.assertEqual(by_id[report["host_platform"]], "PASS")
            self.assertEqual(by_id["windows-x86_64"], "PASS")
            self.assertEqual(by_id["linux-x11"], "UNTESTED")
            self.assertEqual(by_id["linux-wayland"], "UNTESTED")


if __name__ == "__main__":
    unittest.main()
