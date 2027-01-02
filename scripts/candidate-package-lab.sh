#!/usr/bin/env bash
set -euo pipefail

# Qualify one built Linux package, not a source build: install it on a clean
# distribution with the system package manager, let the installed program
# install its engine, and run the real-server mail fixture through it.
#
# Run as root in a disposable container or CI host. Installs packages.
#
# usage: candidate-package-lab.sh PACKAGE EXPECTED_COMMIT
package="$(realpath -- "${1:?usage: $0 PACKAGE EXPECTED_COMMIT}")"
commit="${2:?usage: $0 PACKAGE EXPECTED_COMMIT}"
script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
[[ "$(id -u)" == 0 ]] || { echo "FAIL: run as root in a disposable host" >&2; exit 2; }
if command -v mailswiftsync >/dev/null 2>&1; then
  echo "FAIL: MailSwiftSync is already installed; this is not a clean host" >&2
  exit 2
fi
# shellcheck disable=SC1091
. /etc/os-release
echo "Candidate: $(basename -- "$package") on $PRETTY_NAME ($(uname -m))"
sha256sum -- "$package"

case "$package" in
  *.deb)
    export DEBIAN_FRONTEND=noninteractive
    apt-get -qq update
    apt-get -qq install --yes --no-install-recommends "$package" >/dev/null
    remove=(apt-get -qq remove --yes mailswiftsync)
    fixture=(apt-get -qq install --yes --no-install-recommends dovecot-imapd openssl procps python3)
    ;;
  *.rpm)
    dnf -q -y install --setopt=install_weak_deps=False "$package" >/dev/null
    remove=(dnf -q -y remove mailswiftsync)
    fixture=(dnf -q -y install --setopt=install_weak_deps=False dovecot openssl procps-ng python3 findutils diffutils)
    ;;
  *) echo "FAIL: expected a .deb or .rpm package" >&2; exit 2 ;;
esac

[[ "$(command -v mailswiftsync)" == /usr/bin/mailswiftsync ]]
version="$(mailswiftsync --version)"
echo "$version"
[[ "$version" == *"$commit"* ]] || {
  echo "FAIL: the installed program was not built from $commit" >&2
  exit 1
}
sha256sum /usr/bin/mailswiftsync
echo "PASS: the package installs on a clean system and was built from the candidate commit"

home="$(mktemp -d)"
export HOME="$home" XDG_CONFIG_HOME="$home/config" XDG_RUNTIME_DIR="$home/runtime"
export MAILSWIFTSYNC_STATE_PATH="$home/state/state.db"
install -d -m 0700 "$XDG_CONFIG_HOME" "$XDG_RUNTIME_DIR" "$home/state"
if mailswiftsync doctor --strict --json >/dev/null 2>&1; then
  echo "FAIL: doctor --strict passed with no engine installed" >&2
  exit 1
fi
echo "PASS: doctor --strict refuses a computer without the engine"
mailswiftsync install-engine --yes
report="$(mailswiftsync doctor --strict --json)" || {
  printf '%s\n' "$report" >&2
  echo "FAIL: doctor --strict rejects the engine the program just installed" >&2
  exit 1
}
echo "PASS: the installed program installs its own qualified engine"

"${fixture[@]}" >/dev/null
# The Fedora route keeps the engine in the private engines directory.
engine="$(python3 - "$report" <<'PY'
import json, sys
found = []
def walk(value):
    if isinstance(value, dict):
        for item in value.values():
            walk(item)
    elif isinstance(value, list):
        for item in value:
            walk(item)
    elif isinstance(value, str):
        found.extend(w.strip("'\"(),;") for w in value.split() if w.startswith("/") and "imapsync" in w)
walk(json.loads(sys.argv[1]))
print(found[0] if found else "")
PY
)"
if ! command -v imapsync >/dev/null 2>&1; then
  [[ -n "$engine" && -x "$engine" ]] || engine="$(find "$home" -type f -name 'imapsync*' -perm -u+x -print -quit)"
  [[ -x "$engine" ]] || { echo "FAIL: cannot find the installed engine" >&2; exit 1; }
  PATH="$(dirname -- "$engine"):$PATH"
  export PATH
fi
bash "$script_dir/imap-integration-smoke.sh"

"${remove[@]}" >/dev/null
[[ ! -e /usr/bin/mailswiftsync ]] || { echo "FAIL: removal left the program behind" >&2; exit 1; }
echo "PASS: candidate package qualified on $PRETTY_NAME ($(uname -m))"
