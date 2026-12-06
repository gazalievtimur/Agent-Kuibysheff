#!/usr/bin/env python3
"""Offline unit checks for scripts/coverage_ratchet.py."""

from __future__ import annotations

import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from collections import defaultdict

from coverage_ratchet import (
    changed_line_coverage,
    coverage_gate_failed,
    git_changed_lines,
    parse_lcov,
)


class CoverageRatchetTests(unittest.TestCase):
    def test_parse_lcov_totals(self) -> None:
        raw = """\
TN:
SF:src/foo.rs
DA:1,1
DA:2,0
DA:3,5
end_of_record
SF:src/bar.rs
DA:10,0
end_of_record
"""
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "lcov.info"
            path.write_text(raw, encoding="utf-8")
            files, percent, hits, found = parse_lcov(path)
        self.assertEqual(found, 4)
        self.assertEqual(hits, 2)
        self.assertAlmostEqual(percent, 50.0)
        self.assertEqual(files["src/foo.rs"][2], 0)

    def test_changed_line_coverage(self) -> None:
        lcov = {
            "src/foo.rs": {1: 1, 2: 0, 3: 1},
            "/abs/src/bar.rs": {4: 1},
        }
        changed = defaultdict(set)
        changed["src/foo.rs"].update({1, 2, 99})  # 99 not executable
        changed["src/bar.rs"].update({4})
        percent, covered, total, details = changed_line_coverage(lcov, changed)
        self.assertEqual(total, 3)
        self.assertEqual(covered, 2)
        self.assertAlmostEqual(percent, 200.0 / 3.0)
        self.assertTrue(any("src/foo.rs:2" in d for d in details))

    def test_git_changed_lines_decodes_non_cp1252_diff(self) -> None:
        # Byte 0x81 is undefined in cp1252 and appears inside UTF-8 text.
        diff = (
            b"diff --git a/src/foo.rs b/src/foo.rs\n"
            b"+++ b/src/foo.rs\n"
            b"@@ -1 +10 @@\n"
            b"+// \x81\n"
        )
        completed = subprocess.CompletedProcess(
            args=["git"], returncode=0, stdout=diff, stderr=b""
        )
        with patch("coverage_ratchet.subprocess.run", return_value=completed):
            changed = git_changed_lines("origin/main")
        self.assertEqual(changed["src/foo.rs"], {10})

    def test_changed_lines_all_missing_from_lcov_skips_gate(self) -> None:
        changed = defaultdict(set)
        changed["src/only_in_diff.rs"].update({1, 2})
        percent, covered, total, details = changed_line_coverage({}, changed)
        self.assertEqual(total, 0)
        self.assertEqual(covered, 0)
        self.assertAlmostEqual(percent, 100.0)
        self.assertTrue(all("skip" in d for d in details))
        self.assertFalse(
            coverage_gate_failed(
                percent=0.0,
                changed_percent=percent,
                changed_total=total,
                changed_min=70.0,
            )
        )

    def test_coverage_gate_floor_failure(self) -> None:
        self.assertTrue(coverage_gate_failed(percent=49.9, floor=50.0))
        self.assertFalse(coverage_gate_failed(percent=50.0, floor=50.0))

    def test_coverage_gate_vs_main_failure(self) -> None:
        self.assertTrue(
            coverage_gate_failed(
                percent=80.0,
                vs_base_percent=81.0,
                tolerance=0.5,
            )
        )
        self.assertFalse(
            coverage_gate_failed(
                percent=80.5,
                vs_base_percent=81.0,
                tolerance=0.5,
            )
        )

    def test_coverage_gate_changed_min_failure(self) -> None:
        self.assertTrue(
            coverage_gate_failed(
                percent=90.0,
                changed_percent=65.0,
                changed_total=10,
                changed_min=70.0,
            )
        )
        self.assertFalse(
            coverage_gate_failed(
                percent=90.0,
                changed_percent=70.0,
                changed_total=10,
                changed_min=70.0,
            )
        )


if __name__ == "__main__":
    unittest.main()
