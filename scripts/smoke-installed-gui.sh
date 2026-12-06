#!/bin/sh
# Launch the PR-built executable in an isolated desktop environment, wait for
# its native window to appear, then close it through a window manager and
# require clean exit. Set WGPU_BACKEND to qualify a backend independently.
set -eu

[ "$#" -eq 1 ] || { echo "usage: $0 /path/to/mailswiftsync" >&2; exit 2; }
app=$1
[ -x "$app" ] || { echo "installed app is not executable: $app" >&2; exit 1; }
root=$(mktemp -d "${TMPDIR:-/tmp}/mailswiftsync-gui-smoke.XXXXXX")
trap 'rm -rf "$root"' EXIT HUP INT TERM
mkdir -p "$root/home" "$root/config" "$root/data" "$root/state" "$root/cache" "$root/runtime"
chmod 700 "$root/runtime"

# The single-quoted program is intentionally passed literally to the child shell.
# shellcheck disable=SC2016
HOME="$root/home" \
XDG_CONFIG_HOME="$root/config" \
XDG_DATA_HOME="$root/data" \
XDG_STATE_HOME="$root/state" \
XDG_CACHE_HOME="$root/cache" \
XDG_RUNTIME_DIR="$root/runtime" \
MAILSWIFTSYNC_STATE_PATH="$root/state/smoke.db" \
LIBGL_ALWAYS_SOFTWARE=1 \
xvfb-run -a -s "-screen 0 1280x1024x24 +extension GLX +render -noreset" sh -c '
  app=$1
  root=$2
  openbox --sm-disable >"$root/window-manager.log" 2>&1 &
  wm_pid=$!
  sleep 1
  if ! kill -0 "$wm_pid" 2>/dev/null; then
    cat "$root/window-manager.log" >&2
    echo "Openbox exited before the GUI smoke started" >&2
    exit 1
  fi
  glxinfo -B
  vulkaninfo --summary
  "$app" >"$root/gui.log" 2>&1 &
  pid=$!
  window=
  i=0
  while [ "$i" -lt 30 ]; do
    window=$(xdotool search --onlyvisible --name "MailSwiftSync" 2>/dev/null | head -n 1 || true)
    [ -n "$window" ] && break
    if ! kill -0 "$pid" 2>/dev/null; then
      wait "$pid" || true
      cat "$root/gui.log" >&2
      echo "installed GUI exited before its first window appeared" >&2
      exit 1
    fi
    sleep 1
    i=$((i + 1))
  done
  if [ -z "$window" ]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" || true
    cat "$root/gui.log" >&2
    echo "installed GUI did not display its first window within 30 seconds" >&2
    exit 1
  fi
  title=$(xdotool getwindowname "$window")
  case "$title" in
    *MailSwiftSync*) ;;
    *) echo "unexpected application window: $title" >&2; exit 1 ;;
  esac
  echo "Native first-run window opened: $title"
  xdotool windowactivate --sync "$window"
  xdotool key --clearmodifiers alt+F4
  i=0
  while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 15 ]; do
    sleep 1
    i=$((i + 1))
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" || true
    cat "$root/gui.log" >&2
    echo "installed GUI did not exit after the window was closed" >&2
    exit 1
  fi
  set +e
  wait "$pid"
  status=$?
  set -e
  if [ "$status" -ne 0 ]; then
    cat "$root/gui.log" >&2
    echo "GUI process exited with status $status after its window was closed" >&2
    exit "$status"
  fi
' sh "$app" "$root"
