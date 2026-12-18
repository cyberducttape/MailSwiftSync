#!/usr/bin/env python3
"""Write the "Which file do I download?" guide that opens each release page.

Usage: release-download-guide.py DIST_DIR TAG REPOSITORY

Only files that are really in DIST_DIR are listed, so the guide never points
at an installer that a release did not produce.
"""

from __future__ import annotations

import sys
from pathlib import Path


def published_name(name: str) -> str:
    """GitHub turns the '~' of Debian and RPM prerelease versions into '.'."""
    return name.replace("~", ".")


def find(files: list[str], *, exact: str | None = None, suffix: str | None = None) -> str | None:
    for name in files:
        if exact is not None and name == exact:
            return name
        if suffix is not None and name.startswith("mailswiftsync") and name.endswith(suffix):
            return name
    return None


def guide(files: list[str], tag: str, repository: str) -> str:
    files = sorted(files)

    def link(name: str) -> str:
        public = published_name(name)
        return f"[`{public}`](https://github.com/{repository}/releases/download/{tag}/{public})"

    rows: list[tuple[str, str, str]] = []
    choices = [
        ("Windows 10 or 11", find(files, exact="MailSwiftSync-Windows-Setup.exe"),
         "Double-click it and follow the setup. It installs the mail-copy engine too."),
        ("Mac with Apple silicon (M1 or newer)", find(files, exact="MailSwiftSync-Mac-AppleSilicon.dmg"),
         "Open it and drag **MailSwiftSync** into **Applications**."),
        ("Mac with an Intel processor", find(files, exact="MailSwiftSync-Mac-Intel.dmg"),
         "Open it and drag **MailSwiftSync** into **Applications**."),
        ("Ubuntu, Debian or Linux Mint", find(files, suffix="_amd64.deb"),
         "Double-click it to open your software installer."),
        ("Ubuntu, Debian or Linux Mint on ARM", find(files, suffix="_arm64.deb"),
         "Double-click it to open your software installer."),
        ("Fedora, RHEL, Rocky or AlmaLinux", find(files, suffix=".x86_64.rpm"),
         "Double-click it to open your software installer."),
        ("Fedora, RHEL, Rocky or AlmaLinux on ARM", find(files, suffix=".aarch64.rpm"),
         "Double-click it to open your software installer."),
    ]
    for computer, name, then in choices:
        if name is not None:
            rows.append((computer, link(name), then))
    if not rows:
        raise SystemExit("no installer files found; refusing to write an empty download guide")

    lines = [
        "## Which file do I download?",
        "",
        "| Your computer | Download | Then |",
        "|---|---|---|",
        *(f"| {computer} | {download} | {then} |" for computer, download, then in rows),
        "",
        "Not sure which Mac you have? Open the Apple menu and choose **About This Mac**. "
        "**Chip: Apple M…** means Apple silicon; **Processor: Intel** means Intel.",
        "",
        "MailSwiftSync copies mail with the imapsync 2.314 engine. The Windows setup installs it for you. "
        "On a Mac or Linux, MailSwiftSync offers it the first time it opens: click **Install imapsync 2.314** "
        "and approve the password prompt if one appears.",
        "",
        "**If your computer warns you the first time.** Preview builds may not be signed yet.",
        "",
        "- Windows: if you see **Windows protected your PC**, click **More info**, then **Run anyway**.",
        "- Mac: if macOS says MailSwiftSync was not opened, open **System Settings → Privacy & Security**, "
        "scroll down and click **Open Anyway** next to MailSwiftSync.",
        "",
        "Prefer the command line, or need the portable archives and checksums? See the "
        f"[installation guide](https://github.com/{repository}/blob/{tag}/docs/distribution/INSTALL.md). "
        "Every file has a matching `.sha256` checksum.",
        "",
    ]
    return "\n".join(lines)


def main(argv: list[str]) -> int:
    if len(argv) != 4:
        print(__doc__.strip().splitlines()[2], file=sys.stderr)
        return 2
    dist, tag, repository = Path(argv[1]), argv[2], argv[3]
    files = [path.name for path in dist.iterdir() if path.is_file()]
    sys.stdout.write(guide(files, tag, repository))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
