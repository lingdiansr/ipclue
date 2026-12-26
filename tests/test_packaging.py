#!/usr/bin/env python3
"""Static checks for distro packaging templates, scripts, and release workflow."""

from __future__ import annotations

import pathlib
import subprocess
import sys
import tarfile
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
PACKAGING = ROOT / "packaging"


class PackagingTemplateTests(unittest.TestCase):
    def test_templates_use_injected_version(self) -> None:
        for path in [
            PACKAGING / "arch" / "PKGBUILD.in",
            PACKAGING / "debian" / "changelog.in",
            PACKAGING / "rpm" / "ipclue.spec.in",
        ]:
            text = path.read_text()
            self.assertIn("@VERSION@", text, f"{path} must use @VERSION@")
            self.assertNotIn("pkgver=0.", text)
            self.assertNotIn("Version:        0.", text)

    def test_runtime_dependencies_require_jq_1_8_2(self) -> None:
        self.assertIn("'jq>=1.8.2'", (PACKAGING / "arch" / "PKGBUILD.in").read_text())
        self.assertIn("jq (>= 1.8.2)", (PACKAGING / "debian" / "control").read_text())
        self.assertIn("Requires:       jq >= 1.8.2", (PACKAGING / "rpm" / "ipclue.spec.in").read_text())

    def test_packages_conflict_with_geoclue(self) -> None:
        self.assertIn("conflicts=('geoclue')", (PACKAGING / "arch" / "PKGBUILD.in").read_text())
        self.assertIn("Conflicts: geoclue-2.0", (PACKAGING / "debian" / "control").read_text())
        self.assertIn("Conflicts:      geoclue2", (PACKAGING / "rpm" / "ipclue.spec.in").read_text())

    def test_sysusers_creates_service_account(self) -> None:
        text = (PACKAGING / "common" / "ipclue.sysusers").read_text().strip()
        self.assertTrue(text.startswith("u ipclue "), text)
        self.assertIn("/usr/sbin/nologin", text)
        self.assertNotIn("DynamicUser", (PACKAGING / "arch" / "PKGBUILD.in").read_text())

    def test_scripts_are_executable_and_shell_valid(self) -> None:
        for script in sorted((PACKAGING / "scripts").glob("*.sh")):
            self.assertTrue(script.stat().st_mode & 0o111, f"{script} is not executable")
            result = subprocess.run(
                ["bash", "-n", str(script)],
                text=True,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 0, f"{script}: {result.stderr}")

    def test_source_tarball_has_expected_layout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            output = pathlib.Path(tmp) / "ipclue-0.3.4.tar.gz"
            result = subprocess.run(
                [
                    str(PACKAGING / "scripts" / "make-source-tarball.sh"),
                    "0.3.4",
                    str(output),
                ],
                cwd=ROOT,
                text=True,
                capture_output=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            with tarfile.open(output, "r:gz") as archive:
                names = set(archive.getnames())
            self.assertIn("ipclue-0.3.4/Cargo.toml", names)
            self.assertIn("ipclue-0.3.4/packaging/arch/PKGBUILD.in", names)
            self.assertFalse(any("/.git/" in name or "/target/" in name for name in names))

    def test_debian_rules_install_paths(self) -> None:
        rules = (PACKAGING / "debian" / "rules").read_text()
        for path in [
            "debian/ipclue/usr/bin/ipclue",
            "debian/ipclue/etc/ipclue/config.toml",
            "debian/ipclue/etc/ipclue/presets/",
            "debian/ipclue/usr/lib/systemd/system/ipclue.service",
            "debian/ipclue/usr/lib/sysusers.d/ipclue.conf",
            "debian/ipclue/usr/share/dbus-1/system.d/org.freedesktop.GeoClue2.conf",
            "debian/ipclue/usr/share/dbus-1/system-services/org.freedesktop.GeoClue2.service",
        ]:
            self.assertIn(path, rules)

    def test_release_workflow_publishes_distro_packages(self) -> None:
        text = (ROOT / ".github" / "workflows" / "release.yml").read_text()
        for token in [
            "package-arch",
            "package-deb",
            "package-rpm",
            "package-nix",
            ".pkg.tar.zst",
            ".deb",
            ".rpm",
            "ipclue-release-notes",
            "Generate package checksums",
        ]:
            self.assertIn(token, text)

    def test_nix_package_patches_jq_lookup(self) -> None:
        package = (ROOT / "nix" / "package.nix").read_text()
        self.assertIn("substituteInPlace src/parser/jq.rs", package)
        self.assertIn('Command::new("jq")', package)
        self.assertIn("lib.getExe jq", package)
        self.assertIn("services.ipclue", (ROOT / "nix" / "module.nix").read_text())
        self.assertIn("nixosModules.default", (ROOT / "flake.nix").read_text())

    def test_packaging_docs_cover_build_scripts(self) -> None:
        text = (ROOT / "docs" / "packaging.md").read_text()
        for token in ["build-arch.sh", "build-deb.sh", "build-rpm.sh", "flake.nix"]:
            self.assertIn(token, text)


if __name__ == "__main__":
    unittest.main()
