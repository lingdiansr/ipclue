#!/usr/bin/env python3
"""Tests for release preparation scripts and workflow version guards."""

from __future__ import annotations

import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"
sys.path.insert(0, str(SCRIPTS))

import prepare_release  # noqa: E402

CHANGELOG_TEXT = """# Changelog

## [Unreleased]

## [0.3.10] - 2026-12-26

### Added

- Latest change.

## [0.3.9] - 2026-12-25

### Fixed

- Older fix.

[Unreleased]: https://github.com/example/ipclue/compare/v0.3.10...HEAD
[0.3.10]: https://github.com/example/ipclue/compare/v0.3.9...v0.3.10
[0.3.9]: https://github.com/example/ipclue/compare/v0.3.8...v0.3.9
"""


class PrepareReleaseTests(unittest.TestCase):
    def test_normalize_version_and_release_tag_pattern(self) -> None:
        for raw, expected in [
            ("0.3.10", "0.3.10"),
            ("v0.3.10", "0.3.10"),
            (" 0.3.10 ", "0.3.10"),
        ]:
            self.assertEqual(prepare_release.normalize_version(raw), expected)

        self.assertIsNotNone(prepare_release.RELEASE_TAG_RE.match("v0.3.10"))
        self.assertEqual(
            prepare_release.version_tuple("v0.3.10"),
            (0, 3, 10),
        )
        self.assertIsNone(prepare_release.RELEASE_TAG_RE.match("0.3.10"))

        for bad in ["0.3.04", "00.4.0", "1.02.3"]:
            with self.subTest(bad=bad):
                with self.assertRaises(SystemExit):
                    prepare_release.normalize_version(bad)
                with self.assertRaises(SystemExit):
                    prepare_release.normalize_version(f"v{bad}")
                self.assertIsNone(prepare_release.RELEASE_TAG_RE.match(f"v{bad}"))

    def test_invalid_version_fails_before_worktree_check(self) -> None:
        result = subprocess.run(
            [
                sys.executable,
                str(SCRIPTS / "prepare_release.py"),
                "0.3.04",
            ],
            cwd=ROOT,
            text=True,
            capture_output=True,
        )
        output = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, output)
        self.assertIn("invalid version", output)
        self.assertNotIn("working tree", output)


class WorkflowVersionGuardTests(unittest.TestCase):
    @staticmethod
    def _condition(relative_path: str, variable: str) -> str:
        text = (ROOT / relative_path).read_text()
        lines = [
            line.strip()
            for line in text.splitlines()
            if "if [[ !" in line and f'"${variable}"' in line
        ]
        if len(lines) != 1:
            raise AssertionError(
                f"{relative_path}: expected one version condition for ${variable}, got {lines!r}"
            )
        return lines[0]

    @staticmethod
    def _run_condition(condition: str, variable: str, value: str) -> int:
        script = f"{condition}\n  exit 42\nfi\nexit 0\n"
        env = os.environ.copy()
        env[variable] = value
        result = subprocess.run(
            ["bash", "-c", script],
            env=env,
            text=True,
            capture_output=True,
        )
        return result.returncode

    def test_prepare_release_workflow_condition(self) -> None:
        condition = self._condition(
            ".github/workflows/prepare-release.yml", "version"
        )
        self.assertEqual(self._run_condition(condition, "version", "0.3.10"), 0)
        for bad in ["0.3.04", "00.4.0", "1.02.3"]:
            with self.subTest(bad=bad):
                self.assertNotEqual(
                    self._run_condition(condition, "version", bad), 0
                )

    def test_release_workflow_condition(self) -> None:
        condition = self._condition(".github/workflows/release.yml", "TAG")
        self.assertEqual(self._run_condition(condition, "TAG", "v0.3.10"), 0)
        self.assertNotEqual(self._run_condition(condition, "TAG", "0.3.10"), 0)
        for bad in ["v0.3.04", "v00.4.0", "v1.02.3"]:
            with self.subTest(bad=bad):
                self.assertNotEqual(
                    self._run_condition(condition, "TAG", bad), 0
                )


class ExtractChangelogTests(unittest.TestCase):
    @staticmethod
    def _run(
        changelog: pathlib.Path,
        version: str,
        *extra: str,
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [
                sys.executable,
                str(SCRIPTS / "extract_changelog.py"),
                version,
                "--changelog",
                str(changelog),
                *extra,
            ],
            cwd=ROOT,
            text=True,
            capture_output=True,
        )

    def test_check_latest_accepts_latest_section(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            changelog = pathlib.Path(tmp) / "CHANGELOG.md"
            changelog.write_text(CHANGELOG_TEXT)
            result = self._run(changelog, "v0.3.10", "--check-latest")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("Latest change.", result.stdout)
            self.assertIn(
                "**Full Changelog**: [v0.3.9 -> v0.3.10](https://github.com/example/ipclue/compare/v0.3.9...v0.3.10)",
                result.stdout,
            )

    def test_check_latest_rejects_historical_only_match(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            changelog = pathlib.Path(tmp) / "CHANGELOG.md"
            changelog.write_text(CHANGELOG_TEXT)
            result = self._run(changelog, "v0.3.9", "--check-latest")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(
                "latest CHANGELOG section is 0.3.10, expected 0.3.9",
                result.stderr,
            )

    def test_check_latest_rejects_empty_latest_section(self) -> None:
        text = """# Changelog

## [Unreleased]

## [0.3.10]

## [0.3.9]

### Fixed

- Older fix.

[0.3.9]: https://github.com/example/ipclue/compare/v0.3.8...v0.3.9
"""
        with tempfile.TemporaryDirectory() as tmp:
            changelog = pathlib.Path(tmp) / "CHANGELOG.md"
            changelog.write_text(text)
            result = self._run(changelog, "v0.3.10", "--check-latest")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(
                "CHANGELOG section for 0.3.10 is empty",
                result.stderr,
            )

    def test_check_latest_rejects_missing_section(self) -> None:
        text = """# Changelog

## [Unreleased]
"""
        with tempfile.TemporaryDirectory() as tmp:
            changelog = pathlib.Path(tmp) / "CHANGELOG.md"
            changelog.write_text(text)
            result = self._run(changelog, "v0.3.10", "--check-latest")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(
                "CHANGELOG.md has no section for version 0.3.10",
                result.stderr,
            )

    def test_historical_extraction_without_check_latest_keeps_full_changelog(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            changelog = pathlib.Path(tmp) / "CHANGELOG.md"
            changelog.write_text(CHANGELOG_TEXT)
            result = self._run(changelog, "v0.3.9")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("Older fix.", result.stdout)
            self.assertIn(
                "**Full Changelog**: [v0.3.8 -> v0.3.9](https://github.com/example/ipclue/compare/v0.3.8...v0.3.9)",
                result.stdout,
            )


if __name__ == "__main__":
    unittest.main()
