#!/bin/sh
# Launch the installed MailSwiftSync on macOS, wait until it owns an on-screen
# window, then ask it to quit and require that it exits. State goes to a
# private temporary directory so the smoke never touches a real workspace.
#
# A bare executable has no bundle identifier for AppleScript to address, so
# the quit request is SIGTERM rather than a click on the close button.
set -eu

[ "$#" -eq 1 ] || { echo "usage: $0 /path/to/mailswiftsync" >&2; exit 2; }
app=$1
[ -x "$app" ] || { echo "installed app is not executable: $app" >&2; exit 1; }
root=$(mktemp -d "${TMPDIR:-/tmp}/mailswiftsync-gui-smoke.XXXXXX")
trap 'rm -rf "$root"' EXIT HUP INT TERM
mkdir -p "$root/home"

# Lists the layer-0 (normal) windows a process owns. Window owner and layer
# need no Screen Recording permission, unlike window titles.
cat >"$root/windows.swift" <<'SWIFT'
import CoreGraphics
let pid = Int32(CommandLine.arguments[1])!
let windows = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] ?? []
let owned = windows.filter {
    ($0[kCGWindowOwnerPID as String] as? Int32) == pid && ($0[kCGWindowLayer as String] as? Int) == 0
}
print(owned.count)
SWIFT
swiftc -O -o "$root/windows" "$root/windows.swift"

HOME="$root/home" MAILSWIFTSYNC_STATE_PATH="$root/smoke.db" "$app" >"$root/gui.log" 2>&1 &
pid=$!
count=0
i=0
while [ "$i" -lt 60 ]; do
  if ! kill -0 "$pid" 2>/dev/null; then
    wait "$pid" || true
    cat "$root/gui.log" >&2
    echo "installed GUI exited before its first window appeared" >&2
    exit 1
  fi
  count=$("$root/windows" "$pid")
  [ "$count" -gt 0 ] && break
  sleep 1
  i=$((i + 1))
done
if [ "$count" -eq 0 ]; then
  kill "$pid" 2>/dev/null || true
  wait "$pid" || true
  cat "$root/gui.log" >&2
  echo "installed GUI did not display a window within 60 seconds" >&2
  exit 1
fi
echo "Native first-run window opened ($count window(s) owned by pid $pid)"
# Still alive a few seconds after the first frame: the renderer survived.
sleep 5
kill -0 "$pid" 2>/dev/null || { cat "$root/gui.log" >&2; echo "installed GUI exited after its first window" >&2; exit 1; }
kill -TERM "$pid"
i=0
while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 30 ]; do
  sleep 1
  i=$((i + 1))
done
if kill -0 "$pid" 2>/dev/null; then
  kill -KILL "$pid" 2>/dev/null || true
  cat "$root/gui.log" >&2
  echo "installed GUI did not exit after the quit request" >&2
  exit 1
fi
echo "MailSwiftSync quit after the request."
