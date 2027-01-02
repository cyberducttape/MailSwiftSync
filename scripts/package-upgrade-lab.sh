#!/usr/bin/env bash
set -euo pipefail

# Upgrade real workspaces from a published package to a candidate package.
#
# The published program itself creates the workspaces: it copies and verifies
# mail between real servers, is interrupted and resumed, and is finally killed
# in the middle of a copy. The system package manager then upgrades the
# program, and the candidate must migrate every ledger without losing a row,
# keep a usable backup, stay refused by the old program, accept old evidence,
# and finish the killed copy without losing or duplicating a message.
#
# Run as root in a disposable container or CI host. Installs packages.
#
# OLD_FIXTURE is the published release's own scripts/imap-integration-smoke.sh,
# which knows the options that program accepts.
#
# usage: package-upgrade-lab.sh OLD_PACKAGE NEW_PACKAGE OLD_FIXTURE
usage="usage: $0 OLD_PACKAGE NEW_PACKAGE OLD_FIXTURE"
old_package="$(realpath -- "${1:?$usage}")"
new_package="$(realpath -- "${2:?$usage}")"
old_fixture="$(realpath -- "${3:?$usage}")"
script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
[[ "$(id -u)" == 0 ]] || { echo "FAIL: run as root in a disposable host" >&2; exit 2; }
if command -v mailswiftsync >/dev/null 2>&1; then
  echo "FAIL: MailSwiftSync is already installed; this is not a clean host" >&2
  exit 2
fi
fail() { echo "FAIL: $*" >&2; exit 1; }

export DEBIAN_FRONTEND=noninteractive
apt-get -qq update
# alpha.4 needs sudo to install its engine even as root.
apt-get -qq install --yes --no-install-recommends "$old_package" \
  dovecot-imapd openssl procps python3 sudo >/dev/null
home="$(mktemp -d)"
export HOME="$home" TMPDIR="$home/tmp"
# Dovecot's unprivileged workers have to reach the lab below TMPDIR.
install -d -m 0755 "$home" "$TMPDIR"
old_version="$(mailswiftsync --version)"
old_binary="$home/mailswiftsync-old"
cp -- /usr/bin/mailswiftsync "$old_binary"
mailswiftsync install-engine --yes

echo "== Workspaces written by $old_version =="
MAILSWIFTSYNC_KEEP_LAB=1 bash "$old_fixture"
labs=("$TMPDIR"/mailswiftsync-imap-lab.*)
[[ "${#labs[@]}" == 1 && -d "${labs[0]}" ]] || fail "expected one kept integration lab"
lab="${labs[0]}"
runtime="$lab/runtime"
export XDG_RUNTIME_DIR="$runtime"
main_config="$runtime/config"
kill_config="$runtime/drill-defaults-config"
killed_state="$runtime/drill-defaults-restored.db"
kill_user="drill-defaults@example.test"
secrets=(--source-secret-file "$runtime/source.secret" --destination-secret-file "$runtime/destination.secret")
consent=(--acknowledge-destination-loss --acknowledge-ambiguous-mailbox-identity)
old_consent=(--acknowledge-destination-loss)
if grep -q -- --acknowledge-ambiguous-mailbox-identity "$old_fixture"; then
  old_consent=("${consent[@]}")
fi

server_pids=()
cleanup() {
  local pid
  for pid in "${server_pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait 2>/dev/null || true
}
trap cleanup EXIT
for side in source destination; do
  rm -f -- "${lab:?}/${side:?}/run/master.pid"
  dovecot -F -c "$lab/$side.conf" >>"$lab/$side/dovecot.stdout" 2>&1 &
  server_pids+=("$!")
done
for port in "${MAILSWIFTSYNC_SOURCE_PORT:-19143}" "${MAILSWIFTSYNC_DESTINATION_PORT:-19144}"; do
  for attempt in {1..100}; do
    (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null && break
    [[ "$attempt" -lt 100 ]] || fail "Dovecot did not listen on port $port"
    sleep 0.1
  done
done

source_maildir="$lab/source/mail/$kill_user/Maildir"
destination_maildir="$lab/destination/mail/$kill_user/Maildir"
message_ids() {
  find "$1" -type f \( -path '*/cur/*' -o -path '*/new/*' \) \
    -exec grep -h -m1 -i '^Message-ID:' {} + | tr -d '\r' | LC_ALL=C sort
}
for index in $(seq 1 40); do
  message="$source_maildir/new/upgrade-$index.eml"
  printf 'From: upgrade-lab@example.test\nTo: %s\nSubject: Upgrade %d\nMessage-ID: <mailswiftsync-upgrade-%03d@example.test>\nDate: Tue, 01 Jan 2030 04:00:00 +0000\n\nUpgrade message %d.\n' \
    "$kill_user" "$index" "$index" "$index" >"$message"
  chown --reference="$source_maildir/new" "$message"
done
before="$(message_ids "$destination_maildir" | wc -l)"
XDG_CONFIG_HOME="$kill_config" mailswiftsync headless "$killed_state" live \
  "${old_consent[@]}" "${secrets[@]}" --reopen-reason "interrupted before the upgrade" \
  >"$runtime/killed-before-upgrade.log" 2>&1 &
killed_pid=$!
for attempt in {1..600}; do
  copied=$(($(message_ids "$destination_maildir" | wc -l) - before))
  ((copied < 5)) || break
  kill -0 "$killed_pid" 2>/dev/null || { cat "$runtime/killed-before-upgrade.log" >&2; fail "the copy ended before it could be killed"; }
  [[ "$attempt" -lt 600 ]] || fail "the copy never started"
  sleep 0.2
done
kill -KILL "$killed_pid"
wait "$killed_pid" 2>/dev/null || true
echo "PASS: $old_version was killed after copying $copied of 40 new messages"
for _ in {1..100}; do
  pgrep -f "imapsync.*$kill_user" >/dev/null || break
  sleep 0.2
done
if pgrep -f "imapsync.*$kill_user" >/dev/null; then
  fail "the imapsync child continued running after its controller was killed"
fi

shopt -s nullglob
ledgers=()
for ledger in "$runtime"/*.db; do
  [[ "$ledger" == *.pre-migrate-* ]] || ledgers+=("$ledger")
done
((${#ledgers[@]} >= 3)) || fail "the old program left only ${#ledgers[@]} ledgers"
python3 "$script_dir/ledger-upgrade-check.py" record "$home/before.json" "${ledgers[@]}"

echo "== Package upgrade =="
apt-get -qq install --yes --no-install-recommends "$new_package" >/dev/null
new_version="$(mailswiftsync --version)"
[[ "$new_version" != "$old_version" ]] || fail "the package upgrade did not change the program"
echo "PASS: $old_version upgraded to $new_version"
XDG_CONFIG_HOME="$main_config" mailswiftsync doctor --strict --json >/dev/null ||
  fail "the engine installed before the upgrade is no longer accepted"
echo "PASS: the engine installed before the upgrade is still qualified"

for ledger in "${ledgers[@]}"; do
  mailswiftsync recover "$ledger" >"$ledger.recover.json"
  mailswiftsync status "$ledger" >/dev/null
done
python3 "$script_dir/ledger-upgrade-check.py" compare "$home/before.json"
echo "PASS: every ledger was migrated intact, with a backup at the old schema"

for ledger in "${ledgers[@]}"; do
  digest="$(sha256sum <"$ledger")"
  if "$old_binary" status "$ledger" >"$home/old.log" 2>&1; then
    fail "the old program opened a ledger of the new version"
  fi
  [[ "$digest" == "$(sha256sum <"$ledger")" ]] || fail "the old program changed a newer ledger"
done
echo "PASS: the old program refuses upgraded ledgers and leaves them unchanged"
sed -n 1,3p "$home/old.log"

for ledger in "${ledgers[@]}"; do
  backups=("$ledger".pre-migrate-v*.db)
  rollback="$home/rollback-$(basename -- "$ledger")"
  "$old_binary" restore "${backups[0]}" "$rollback" >/dev/null
  "$old_binary" status "$rollback" >/dev/null
done
echo "PASS: the old program can go back to every pre-upgrade backup"

for proof in customer-proof.json customer-proof-post-delta.json; do
  mailswiftsync verify "$runtime/$proof" >/dev/null
done
echo "PASS: evidence exported by the old program still verifies"

live() {
  local config="$1" state="$2" status=0
  shift 2
  XDG_CONFIG_HOME="$config" mailswiftsync headless "$state" live \
    "${consent[@]}" "${secrets[@]}" "$@" || status=$?
  # 3, 4 and 5 are documented reviewable results; the ledger is checked next.
  case "$status" in 0 | 3 | 4 | 5) ;; *) fail "live copy exited with $status" ;; esac
}
live "$kill_config" "$killed_state"
[[ "$(message_ids "$destination_maildir")" == "$(message_ids "$source_maildir")" ]] ||
  fail "the resumed copy lost or duplicated messages"
mailswiftsync status "$killed_state" | grep -q '"state": "verified"' ||
  fail "the resumed copy did not verify"
echo "PASS: the copy killed under the old version finished under the new one, every Message-ID once"

user="lab@example.test"
message="$lab/source/mail/$user/Maildir/new/after-upgrade.eml"
printf 'From: upgrade-lab@example.test\nTo: %s\nSubject: After upgrade\nMessage-ID: <mailswiftsync-after-upgrade@example.test>\nDate: Tue, 01 Jan 2030 05:00:00 +0000\n\nArrived after the upgrade.\n' "$user" >"$message"
chown --reference="$lab/source/mail/$user/Maildir/new" "$message"
live "$main_config" "$runtime/state.db" --reopen-reason "first pass after the upgrade"
count="$(message_ids "$lab/destination/mail/$user/Maildir" | grep -c 'mailswiftsync-after-upgrade@' || true)"
[[ "$count" == 1 ]] || fail "the pass after the upgrade delivered the new message $count times"
mailswiftsync customer-proof "$runtime/state.db" "$runtime/proof-after-upgrade.json" \
  --source-provider generic_imap --destination-provider generic_imap \
  --source-auth password --destination-auth password --fixture-id package-upgrade \
  --scenario-ids idempotent-delta >/dev/null
mailswiftsync verify "$runtime/proof-after-upgrade.json" >/dev/null
mailswiftsync backup "$runtime/state.db" "$home/after-upgrade-backup.db" >/dev/null
mailswiftsync restore "$home/after-upgrade-backup.db" "$home/after-upgrade-restored.db" >/dev/null
mailswiftsync status "$home/after-upgrade-restored.db" >/dev/null
echo "PASS: incremental copy, evidence, backup and restore work on the upgraded ledger"
echo "PASS: upgrade lab finished: $old_version -> $new_version"
