#!/usr/bin/env bash
# Build the double-click macOS disk image: MailSwiftSync.app plus a link to
# Applications. macOS only. The release and the macOS disk image workflow
# both use this, so what people download is what CI opened.
#
# With MACOS_SIGNING_IDENTITY the app gets a Developer ID signature. Without
# it (previews) the whole bundle still gets an ad-hoc signature: the linker
# signs only the executable, and a downloaded app whose bundle does not match
# its signature is reported as damaged, with no way to open it anyway.
set -euo pipefail

(($# == 3)) || { echo "usage: $0 BINARY VERSION OUTPUT.dmg" >&2; exit 2; }
binary="$1" version="$2" output="$3"
[[ -x "$binary" ]] || { echo "not an executable: $binary" >&2; exit 1; }
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$ ]] || { echo "invalid version: $version" >&2; exit 1; }
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
work="$(mktemp -d "${TMPDIR:-/tmp}/mailswiftsync-dmg.XXXXXX")"
trap 'rm -rf -- "${work:?}"' EXIT

app="$work/image/MailSwiftSync.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/mailswiftsync"
chmod 0755 "$app/Contents/MacOS/mailswiftsync"
cat >"$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>MailSwiftSync</string>
  <key>CFBundleDisplayName</key><string>MailSwiftSync</string>
  <key>CFBundleIdentifier</key><string>com.cyberducttape.mailswiftsync</string>
  <key>CFBundleExecutable</key><string>mailswiftsync</string>
  <key>CFBundleIconFile</key><string>MailSwiftSync</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
</dict></plist>
PLIST
plutil -lint "$app/Contents/Info.plist"
cp "$root/README.md" "$root/LICENSE" "$app/Contents/Resources/"

# Finder and the Dock show this icon instead of a generic one.
iconset="$work/MailSwiftSync.iconset"
mkdir -p "$iconset"
for size in 16 32 128 256; do
  sips -z "$size" "$size" "$root/assets/icons/mailswiftsync-256.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
done
for size in 16 32 128; do
  double=$((size * 2))
  sips -z "$double" "$double" "$root/assets/icons/mailswiftsync-256.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/MailSwiftSync.icns"

if [[ -n "${MACOS_SIGNING_IDENTITY:-}" ]]; then
  codesign --force --deep --options runtime --timestamp --sign "$MACOS_SIGNING_IDENTITY" "$app"
else
  echo "Bundle signature before ad-hoc signing:"
  codesign --verify --deep --strict --verbose=2 "$app" || true
  codesign --force --deep --sign - "$app"
fi
codesign --verify --deep --strict --verbose=2 "$app"

ln -s /Applications "$work/image/Applications"
mkdir -p "$(dirname -- "$output")"
hdiutil create -volname MailSwiftSync -srcfolder "$work/image" -ov -format UDZO "$output"
echo "PASS: built $output"
