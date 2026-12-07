#!/usr/bin/env python3
"""Validate installation instructions against a supplied release manifest."""

import argparse
from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument(
    "--manifest",
    type=Path,
    default=ROOT / "docs/distribution/release-manifest-preview.txt",
    help="release manifest snapshot to check (default: current preview snapshot)",
)
parser.add_argument(
    "--channel",
    choices=("stable", "preview"),
    default="preview",
    help="release channel shown by the install commands",
)
args = parser.parse_args()
doc = (ROOT / "docs/distribution/INSTALL.md").read_text(encoding="utf-8")
manifest = args.manifest if args.manifest.is_absolute() else ROOT / args.manifest

manifest_assets = set()
for line in manifest.read_text(encoding="utf-8").splitlines():
    fields = line.split(maxsplit=1)
    if len(fields) != 2:
        continue
    # The release uploader changes RPM/DEB separators from '~' to '.' in
    # public asset names; retain the manifest's digest while checking the URL
    # name that users actually download.
    name = Path(fields[1].removeprefix("dist/")).name.replace("~alpha.", ".alpha.")
    manifest_assets.add(name)


def is_install_asset(name: str) -> bool:
    return name.endswith((".zip", ".tar.gz", ".deb", ".rpm", ".dmg")) or bool(
        re.search(r"-setup\.exe$", name, re.IGNORECASE)
    )


available_install_assets = {name for name in manifest_assets if is_install_asset(name)}
documented_assets = {
    name
    for name in re.findall(r"`([^`]+)`", doc)
    if name.startswith(("mailswiftsync", "MailSwiftSync")) and is_install_asset(name)
}
if documented_assets != available_install_assets:
    raise SystemExit(
        "installation guide's platform artifacts differ from the supplied release manifest; "
        f"missing={sorted(available_install_assets - documented_assets)}, "
        f"not published={sorted(documented_assets - available_install_assets)}"
    )
if not available_install_assets:
    raise SystemExit("release manifest contains no supported installation artifacts")

unix_command = "install.sh | sh -s -- --prerelease" in doc
windows_command = "install.ps1))) -Prerelease" in doc
if args.channel == "preview" and not (unix_command and windows_command):
    raise SystemExit("preview channel commands must opt into preview releases")
if args.channel == "stable" and (unix_command or windows_command):
    raise SystemExit("stable channel commands must not opt into preview releases")
if "releases/latest" in doc:
    raise SystemExit("installation guide must not use releases/latest for previews")

print(f"installation docs match {len(available_install_assets)} artifacts in {manifest.name} ({args.channel} channel)")
