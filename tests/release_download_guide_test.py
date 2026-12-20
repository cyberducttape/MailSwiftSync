#!/usr/bin/env python3
"""The release page's download guide lists exactly the installers a release has."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "release-download-guide.py"
REPO = "cyberducttape/MailSwiftSync"


def run(files, tag="v0.1.0-alpha.6"):
    with tempfile.TemporaryDirectory(prefix="mss-download-guide-") as temporary:
        dist = Path(temporary)
        for name in files:
            (dist / name).write_bytes(b"x")
        return subprocess.run(
            [sys.executable, str(SCRIPT), str(dist), tag, REPO],
            capture_output=True,
            text=True,
            check=False,
        )


class DownloadGuideTests(unittest.TestCase):
    def test_full_release_lists_every_installer_with_its_published_name(self):
        result = run(
            [
                "MailSwiftSync-Windows-Setup.exe",
                "MailSwiftSync-Windows-Setup.exe.sha256",
                "MailSwiftSync-Mac-AppleSilicon.dmg",
                "MailSwiftSync-Mac-Intel.dmg",
                "mailswiftsync_0.1.0~alpha.6_amd64.deb",
                "mailswiftsync_0.1.0~alpha.6_arm64.deb",
                "mailswiftsync-0.1.0~alpha.6-1.x86_64.rpm",
                "mailswiftsync-0.1.0~alpha.6-1.aarch64.rpm",
                "mailswiftsync-x86_64-pc-windows-msvc.zip",
                "mailswiftsync-rust-sbom.cdx.json",
            ]
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        out = result.stdout
        base = f"https://github.com/{REPO}/releases/download/v0.1.0-alpha.6/"
        for name in [
            "MailSwiftSync-Windows-Setup.exe",
            "MailSwiftSync-Mac-AppleSilicon.dmg",
            "MailSwiftSync-Mac-Intel.dmg",
            # GitHub publishes '~' as '.', so links must use the dotted name.
            "mailswiftsync_0.1.0.alpha.6_amd64.deb",
            "mailswiftsync_0.1.0.alpha.6_arm64.deb",
            "mailswiftsync-0.1.0.alpha.6-1.x86_64.rpm",
            "mailswiftsync-0.1.0.alpha.6-1.aarch64.rpm",
        ]:
            self.assertIn(f"({base}{name})", out)
        self.assertNotIn("~", out)
        self.assertNotIn(".sha256)", out)
        self.assertNotIn("sbom", out)
        self.assertNotIn("windows-msvc.zip", out)
        self.assertIn("Which file do I download?", out)
        self.assertIn("Open Anyway", out)
        self.assertIn("Run anyway", out)
        self.assertIn("The Windows setup installs it for you", out)
        self.assertEqual(out.count("\n| "), 8)  # header row plus seven installers

    def test_missing_installers_are_left_out_not_invented(self):
        result = run(["mailswiftsync_0.1.0~alpha.6_amd64.deb"])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("_amd64.deb", result.stdout)
        self.assertNotIn("Setup.exe", result.stdout)
        self.assertNotIn(".dmg", result.stdout)

    def test_a_release_without_installers_fails(self):
        result = run(["mailswiftsync-x86_64-unknown-linux-gnu.tar.gz"])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no installer files", result.stderr)


if __name__ == "__main__":
    unittest.main()
