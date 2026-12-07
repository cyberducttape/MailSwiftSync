#!/usr/bin/env bash
set -euo pipefail

package="${1:?usage: verify-deb-package.sh PACKAGE.deb}"
command -v dpkg-deb >/dev/null 2>&1 || { echo "dpkg-deb is required" >&2; exit 2; }
[[ -f "$package" ]] || { echo "package not found: $package" >&2; exit 1; }
script_dir="$(CDPATH="" cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
extracted="$(mktemp -d "${TMPDIR:-/tmp}/mailswiftsync-deb-check.XXXXXX")"
cleanup() { rm -rf -- "$extracted"; }
trap cleanup EXIT

mapfile -t files < <(dpkg-deb --contents "$package" | awk '{print $NF}')
for required in \
  "./usr/bin/mailswiftsync" \
  "./usr/share/doc/mailswiftsync/README.md" \
  "./usr/share/doc/mailswiftsync/docs/container.md" \
  "./usr/share/doc/mailswiftsync/docs/distribution/INSTALL.md" \
  "./usr/share/doc/mailswiftsync/docs/distribution/release-manifest-preview.txt" \
  "./usr/share/doc/mailswiftsync/docs/distribution/SERVICE.md" \
  "./usr/share/doc/mailswiftsync/docs/distribution/CREDENTIAL-LIFECYCLE.md" \
  "./usr/share/doc/mailswiftsync/docs/distribution/mailswiftsync-supervise.service" \
  "./usr/share/doc/mailswiftsync/docs/distribution/mailswiftsync-control.service" \
  "./usr/share/doc/mailswiftsync/OFL-IBM-Plex.txt" \
  "./usr/share/man/man1/mailswiftsync.1.gz" \
  "./usr/share/bash-completion/completions/mailswiftsync" \
  "./usr/share/zsh/vendor-completions/_mailswiftsync" \
  "./usr/share/fish/vendor_completions.d/mailswiftsync.fish" \
  "./usr/share/applications/mailswiftsync.desktop" \
  "./usr/share/icons/hicolor/scalable/apps/mailswiftsync.svg"; do
  printf '%s\n' "${files[@]}" | grep -Fxq "$required" || {
    echo "package is missing required file: $required" >&2
    exit 1
  }
done
if printf '%s\n' "${files[@]}" | grep -Eq '(^|/)\.git(/|$)'; then
  echo "package contains repository history" >&2
  exit 1
fi
dpkg-deb --info "$package" | grep -Fq 'Package: mailswiftsync'
dpkg-deb --extract "$package" "$extracted"
python3 "$script_dir/verify-markdown-links.py" \
  "$extracted/usr/share/doc/mailswiftsync/docs"
printf 'PASS: Debian package verified: %s\n' "$package"
