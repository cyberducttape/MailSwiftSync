#!/usr/bin/env python3
"""Check published installation instructions against the alpha.4 manifest snapshot."""

from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]
DOC = (ROOT / "docs/distribution/INSTALL.md").read_text(encoding="utf-8")
MANIFEST = ROOT / "docs/distribution/release-manifest-v0.1.0-alpha.4.txt"

manifest_assets = {
    Path(line.split(maxsplit=1)[1].removeprefix("dist/")).name.replace("~alpha.", ".alpha.")
    for line in MANIFEST.read_text(encoding="utf-8").splitlines()
    if len(line.split(maxsplit=1)) == 2
}
available_install_assets = {
    asset
    for asset in manifest_assets
    if asset.endswith((".zip", ".tar.gz", ".deb", ".rpm"))
}
documented_assets = {
    name
    for name in re.findall(r"`([^`]+)`", DOC)
    if name.startswith("mailswiftsync")
    and (name.endswith(".zip") or name.endswith(".tar.gz") or name.endswith(".deb") or name.endswith(".rpm"))
}
missing = sorted(documented_assets - manifest_assets)
if missing:
    raise SystemExit(f"installation guide lists artifacts absent from alpha.4 manifest: {missing}")
if documented_assets != available_install_assets:
    raise SystemExit(
        "installation guide's platform artifacts differ from the release manifest; "
        f"missing={sorted(available_install_assets - documented_assets)}, "
        f"not published={sorted(documented_assets - available_install_assets)}"
    )

if "install.sh | sh -s -- --prerelease" not in DOC:
    raise SystemExit("Unix install command must explicitly select preview releases")
if "install.ps1))) -Prerelease" not in DOC:
    raise SystemExit("Windows install command must explicitly select preview releases")
if "releases/latest" in DOC:
    raise SystemExit("preview installation guide must not link to releases/latest")

# The current inventory has portable bundles; these installer formats are
# described only as planned, never as available downloads.
if "does **not** include a Windows graphical setup executable or a macOS DMG" not in DOC:
    raise SystemExit("guide must explain that setup.exe and DMG are not currently published")
if "Windows setup executables and macOS DMG bundles are planned formats" not in DOC:
    raise SystemExit("planned packaging formats must be clearly distinguished")

print(f"installation docs match {len(documented_assets)} alpha.4 artifact names")
