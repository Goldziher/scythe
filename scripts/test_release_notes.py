#!/usr/bin/env python3
"""Tests for scripts/release_notes.py. Run with `python3 scripts/test_release_notes.py`."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "release_notes.py"
REPO_CHANGELOG = Path(__file__).resolve().parent.parent / "CHANGELOG.md"

CHANGELOG = """# Changelog

## [Unreleased]

## [1.2.0] - 2026-01-02

### Added

- new thing

## [1.1.0] - 2026-01-01

### Fixed

- old thing

## [1.0.0] - 2025-12-31
"""


def run(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run([sys.executable, str(SCRIPT), *args], capture_output=True, text=True)


class ReleaseNotesTest(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.changelog = Path(self.dir.name) / "CHANGELOG.md"
        self.changelog.write_text(CHANGELOG, encoding="utf-8")

    def test_prints_only_the_requested_section_body(self) -> None:
        result = run("v1.2.0", str(self.changelog))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "### Added\n\n- new thing\n")

    def test_accepts_a_bare_version_and_the_middle_section(self) -> None:
        result = run("1.1.0", str(self.changelog))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, "### Fixed\n\n- old thing\n")

    def test_an_oversized_section_is_truncated_below_the_release_body_limit(self) -> None:
        self.changelog.write_text("## [2.0.0]\n\n" + "- entry\n" * 20_000, encoding="utf-8")
        result = run("v2.0.0", str(self.changelog))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLessEqual(len(result.stdout), 125_000)
        self.assertIn("- entry\n\nTruncated; see CHANGELOG.md", result.stdout)

    def test_an_oversized_line_is_cut_at_the_limit(self) -> None:
        self.changelog.write_text("## [2.0.0]\n\n" + "x" * 130_000, encoding="utf-8")
        result = run("v2.0.0", str(self.changelog))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLessEqual(len(result.stdout), 125_000)
        self.assertIn("x\n\nTruncated; see CHANGELOG.md", result.stdout)

    def test_a_missing_section_exits_1_with_no_output(self) -> None:
        result = run("v9.9.9", str(self.changelog))
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")

    def test_an_empty_section_exits_1_with_no_output(self) -> None:
        result = run("v1.0.0", str(self.changelog))
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")

    def test_a_version_prefix_does_not_match_a_longer_version(self) -> None:
        result = run("v1.2", str(self.changelog))
        self.assertEqual(result.returncode, 1)

    def test_a_missing_changelog_exits_1(self) -> None:
        result = run("v1.2.0", str(Path(self.dir.name) / "absent.md"))
        self.assertEqual(result.returncode, 1)

    def test_the_repository_changelog_has_notes_for_a_released_version(self) -> None:
        result = run("v0.22.2", str(REPO_CHANGELOG))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("@allow", result.stdout)


if __name__ == "__main__":
    unittest.main()
