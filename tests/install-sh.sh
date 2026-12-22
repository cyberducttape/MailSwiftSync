#!/usr/bin/env bash
set -euo pipefail

# Regression tests for install.sh's file installation, PATH line quoting,
# release selection, and token handling. The installer's functions are
# loaded without running it (MAILSWIFTSYNC_INSTALLER_TEST=1); each case runs
# in a subshell because `die` exits.
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
failures=0
fail() { echo "FAIL: $*" >&2; failures=$((failures + 1)); }

load() {
  # shellcheck disable=SC1091
  HOME="$work/home" MAILSWIFTSYNC_INSTALLER_TEST=1 . "$root/install.sh" "$@"
}

printf '#!/bin/sh\necho new\n' >"$work/program"

# --- install_binary ------------------------------------------------------
case_dir() { rm -rf "$work/dir"; mkdir -p "$work/dir"; }

case_dir
( load --dir "$work/dir"; install_binary "$work/program" ) 2>/dev/null ||
  fail "fresh install failed"
if [ ! -f "$work/dir/mailswiftsync" ] || [ ! -x "$work/dir/mailswiftsync" ]; then
  fail "fresh install did not produce an executable file"
fi

printf 'old\n' >"$work/dir/mailswiftsync"
( load --dir "$work/dir"; install_binary "$work/program" ) 2>/dev/null ||
  fail "replacing an existing file failed"
grep -q new "$work/dir/mailswiftsync" || fail "existing file was not replaced"

( load --dir "$work/dir"; install_binary "$work/program" ) 2>/dev/null ||
  fail "repeated install failed"

case_dir
mkdir "$work/dir/mailswiftsync"
if ( load --dir "$work/dir"; install_binary "$work/program" ) 2>/dev/null; then
  fail "install reported success over an existing directory"
fi
[ -z "$(ls -A "$work/dir/mailswiftsync")" ] ||
  fail "the program was moved inside the existing directory"

case_dir
mkdir "$work/elsewhere"
ln -s "$work/elsewhere" "$work/dir/mailswiftsync"
( load --dir "$work/dir"; install_binary "$work/program" ) 2>/dev/null ||
  fail "replacing a symlink to a directory failed"
if [ ! -f "$work/dir/mailswiftsync" ] || [ -L "$work/dir/mailswiftsync" ]; then
  fail "a symlink to a directory was followed instead of replaced"
fi
[ -z "$(ls -A "$work/elsewhere")" ] || fail "the link target directory was written to"

case_dir
printf 'target\n' >"$work/linked-file"
ln -s "$work/linked-file" "$work/dir/mailswiftsync"
( load --dir "$work/dir"; install_binary "$work/program" ) 2>/dev/null ||
  fail "replacing a symlink to a file failed"
grep -q target "$work/linked-file" || fail "the symlink's target file was overwritten"

# An interrupted earlier install leaves a stale staging file; it must not
# break the next install or be left behind by it.
case_dir
printf 'partial' >"$work/dir/.mailswiftsync.new.12345"
( load --dir "$work/dir"; install_binary "$work/program" ) 2>/dev/null ||
  fail "install failed with a stale staging file present"
for leftover in "$work/dir"/.mailswiftsync.new.*; do
  case "$leftover" in */.mailswiftsync.new.12345) ;; *) fail "install left $leftover behind" ;; esac
done

# A missing source fails without touching the installed program.
case_dir
printf 'old\n' >"$work/dir/mailswiftsync"
if ( load --dir "$work/dir"; install_binary "$work/missing" ) 2>/dev/null; then
  fail "install reported success for a missing source"
fi
grep -q old "$work/dir/mailswiftsync" || fail "a failed install changed the installed program"
ls "$work/dir"/.mailswiftsync.new.* >/dev/null 2>&1 && fail "a failed install left a staging file"

# --- PATH line quoting -----------------------------------------------------
marker="$work/injected"
# shellcheck disable=SC2016
for dir in "$work/plain dir" "$work/q'uote" "$work/\$(touch $marker)" "$work/\`touch $marker\`" "$work/back\\slash" "$work/\$HOME"; do
  line="$( load --dir "$dir"; path_line )"
  (
    PATH=/usr/bin:/bin
    eval "$line"
    case "$PATH" in
      "$dir:/usr/bin:/bin") ;;
      *) echo "FAIL: PATH line for '$dir' produced '$PATH'" >&2; exit 1 ;;
    esac
  ) || failures=$((failures + 1))
done
[ ! -e "$marker" ] || fail "a PATH line executed text from the install directory"

# The installer must show a working command whether PATH was already set up
# or the operator needs to use the explicit install path.
command="$(load --dir "$work/plain dir"; launch_command 0)"
[ "$command" = "'$work/plain dir/mailswiftsync'" ] ||
  fail "an off-PATH install printed an unsafe or unusable command: $command"
command="$(load --dir "$work/plain dir"; launch_command 1)"
[ "$command" = "mailswiftsync" ] ||
  fail "an on-PATH install did not print the short command: $command"

newline_dir="$work/new
line"
if ( load --dir "$newline_dir" ) 2>/dev/null; then
  fail "an install directory containing a newline was accepted"
fi

# --- release selection and failure classification --------------------------
while IFS= read -r fixture; do
  expected="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["expected"])' "$fixture")"
  tag="$(python3 -c 'import json,sys; print(json.loads(sys.argv[1])["tag_name"])' "$fixture")"
  python3 - "$fixture" "$work/shared-release-fixture.json" <<'PY'
import json
import sys

release = json.loads(sys.argv[1])
release.pop("expected")
release["assets"] = [{
    "name": "mailswiftsync-x86_64-unknown-linux-gnu.tar.gz",
    "browser_download_url": "https://example.invalid/shared-fixture.tar.gz",
}]
with open(sys.argv[2], "w", encoding="utf-8") as output:
    json.dump([release], output)
PY
  case "$expected" in
    stable)
      selected="$( load; select_release_asset "$work/shared-release-fixture.json" mailswiftsync-x86_64-unknown-linux-gnu '' 0 )"
      [ "$selected" = "https://example.invalid/shared-fixture.tar.gz" ] ||
        fail "Bash did not classify shared stable fixture $tag as stable"
      ;;
    preview)
      selected="$( load; select_release_asset "$work/shared-release-fixture.json" mailswiftsync-x86_64-unknown-linux-gnu '' 0 )"
      [ -z "$selected" ] || fail "Bash selected shared preview fixture $tag without opt-in"
      selected="$( load; select_release_asset "$work/shared-release-fixture.json" mailswiftsync-x86_64-unknown-linux-gnu '' 1 )"
      [ "$selected" = "https://example.invalid/shared-fixture.tar.gz" ] ||
        fail "Bash did not classify shared preview fixture $tag as preview"
      ;;
    draft|unsupported)
      for allow_preview in 0 1; do
        selected="$( load; select_release_asset "$work/shared-release-fixture.json" mailswiftsync-x86_64-unknown-linux-gnu '' "$allow_preview" )"
        [ -z "$selected" ] || fail "Bash selected shared $expected fixture $tag"
      done
      if [ "$expected" = unsupported ] &&
        ( load; select_release_asset "$work/shared-release-fixture.json" mailswiftsync-x86_64-unknown-linux-gnu "$tag" 1 ) >/dev/null 2>&1; then
        fail "Bash accepted explicitly requested unsupported fixture $tag"
      fi
      ;;
    malformed)
      if ( load; select_release_asset "$work/shared-release-fixture.json" mailswiftsync-x86_64-unknown-linux-gnu '' 1 ) >/dev/null 2>&1; then
        fail "Bash accepted malformed shared release metadata for $tag"
      fi
      if ( load; has_published_stable_release "$work/shared-release-fixture.json" ) >/dev/null 2>&1; then
        fail "Bash stable-release detection accepted malformed metadata for $tag"
      fi
      if ( load; classify_missing_release_asset "$work/shared-release-fixture.json" mailswiftsync-x86_64-unknown-linux-gnu '' 1 ) >/dev/null 2>&1; then
        fail "Bash missing-asset classification accepted malformed metadata for $tag"
      fi
      ;;
  esac
done < <(python3 -c 'import json,sys; [print(json.dumps(row)) for row in json.load(open(sys.argv[1], encoding="utf-8"))]' "$root/tests/release-metadata-fixtures.json")

cat >"$work/releases.json" <<'JSON'
[{"tag_name":"v9.9.9","draft":true,"prerelease":false,"assets":[{"name":"mailswiftsync-x86_64-unknown-linux-gnu.tar.gz","browser_download_url":"https://github.com/o/r/releases/download/untagged-1/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz"}]},
 {"tag_name":"v1.0.0","draft":false,"prerelease":false,"assets":[{"name":"mailswiftsync-x86_64-unknown-linux-gnu.tar.gz","browser_download_url":"https://github.com/o/r/releases/download/v1.0.0/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz"}]},
 {"tag_name":"v1.1.0-beta.1","draft":false,"prerelease":true,"assets":[{"name":"mailswiftsync-x86_64-unknown-linux-gnu.tar.gz","browser_download_url":"https://github.com/o/r/releases/download/v1.1.0-beta.1/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz"}] }]
JSON
selected="$( load; select_release_asset "$work/releases.json" mailswiftsync-x86_64-unknown-linux-gnu '' 0 )"
[ "$selected" = "https://github.com/o/r/releases/download/v1.0.0/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz" ] ||
  fail "stable release selection picked '$selected'"
selected="$( load; select_release_asset "$work/releases.json" mailswiftsync-x86_64-unknown-linux-gnu '' 1 )"
[ "$selected" = "https://github.com/o/r/releases/download/v1.1.0-beta.1/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz" ] ||
  fail "prerelease opt-in picked '$selected'"
selected="$( load; select_default_release_asset "$work/releases.json" mailswiftsync-x86_64-unknown-linux-gnu '' )"
[ "$selected" = "https://github.com/o/r/releases/download/v1.0.0/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz" ] ||
  fail "default selection did not prefer a published stable release"
printf '[{"tag_name":"v1.0.0","draft":false,"prerelease":true,"assets":[{"name":"mailswiftsync-x86_64-unknown-linux-gnu.tar.gz","browser_download_url":"https://github.com/o/r/releases/download/v1.0.0/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz"}]}]' >"$work/stable-tag-prerelease.json"
selected="$( load; select_release_asset "$work/stable-tag-prerelease.json" mailswiftsync-x86_64-unknown-linux-gnu '' 0 )"
[ -z "$selected" ] || fail "stable-only selection accepted a stable tag marked prerelease"
cat >"$work/historical-release-catalog.json" <<'JSON'
[{"tag_name":"1.0.0","draft":true,"prerelease":false,"assets":[]},
 {"tag_name":"v0.1.0-alpha.4","draft":false,"prerelease":true,"assets":[{"name":"mailswiftsync-x86_64-unknown-linux-gnu.tar.gz","browser_download_url":"https://github.com/o/r/releases/download/v0.1.0-alpha.4/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz"}]},
 {"tag_name":"0.1.6","draft":false,"prerelease":true,"assets":[]},
 {"tag_name":"v0.1.0-alpha","draft":false,"prerelease":true,"assets":[]}]
JSON
selected="$( load; select_release_asset "$work/historical-release-catalog.json" mailswiftsync-x86_64-unknown-linux-gnu '' 1 )"
[ "$selected" = "https://github.com/o/r/releases/download/v0.1.0-alpha.4/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz" ] ||
  fail "historical invalid releases blocked selection of a valid preview"
if ( load; select_release_asset "$work/historical-release-catalog.json" mailswiftsync-x86_64-unknown-linux-gnu 0.1.6 1 ) >/dev/null 2>&1; then
  fail "an explicitly requested numeric prerelease with conflicting metadata was accepted"
fi
for malformed_flag in '"0"' '0' 'null'; do
  printf '[{"tag_name":"v1.0.0","draft":%s,"prerelease":false,"assets":[]}]' "$malformed_flag" >"$work/malformed-boolean.json"
  if ( load; select_release_asset "$work/malformed-boolean.json" mailswiftsync-x86_64-unknown-linux-gnu '' 0 ) >/dev/null 2>&1; then
    fail "a non-Boolean draft field (%s) was accepted" "$malformed_flag"
  fi
done
printf '[{"tag_name":"v1.0.0-alpha.3","draft":false,"prerelease":true,"assets":[{"name":"mailswiftsync-x86_64-unknown-linux-gnu.tar.gz","browser_download_url":"https://github.com/o/r/releases/download/v1.0.0-alpha.3/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz"}]}]' >"$work/previews-only.json"
selected="$( load; select_default_release_asset "$work/previews-only.json" mailswiftsync-x86_64-unknown-linux-gnu '' )"
[ "$selected" = "https://github.com/o/r/releases/download/v1.0.0-alpha.3/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz" ] ||
  fail "default selection did not fall back to preview-only inventory"
selected="$( load; select_release_asset "$work/previews-only.json" mailswiftsync-x86_64-unknown-linux-gnu '' 0 )"
[ -z "$selected" ] || fail "stable-only selection unexpectedly chose a preview from preview-only inventory"
selected="$( load; select_release_asset "$work/previews-only.json" mailswiftsync-x86_64-unknown-linux-gnu '' 1 )"
[ "$selected" = "https://github.com/o/r/releases/download/v1.0.0-alpha.3/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz" ] ||
  fail "the documented prerelease opt-in did not select the preview-only inventory"
cat >"$work/stable-without-platform.json" <<'JSON'
[{"tag_name":"v2.0.0","draft":false,"prerelease":false,"assets":[]},{"tag_name":"v1.0.0-alpha.3","draft":false,"prerelease":true,"assets":[{"name":"mailswiftsync-x86_64-unknown-linux-gnu.tar.gz","browser_download_url":"https://github.com/o/r/releases/download/v1.0.0-alpha.3/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz"}]}]
JSON
selected="$( load; select_default_release_asset "$work/stable-without-platform.json" mailswiftsync-x86_64-unknown-linux-gnu '' )"
[ -z "$selected" ] || fail "preview fallback masked a stable release missing this platform asset"
selected="$( load; select_release_asset "$work/previews-only.json" mailswiftsync-x86_64-unknown-linux-gnu v1.0.0-alpha.3 1 )"
[ "$selected" = "https://github.com/o/r/releases/download/v1.0.0-alpha.3/mailswiftsync-x86_64-unknown-linux-gnu.tar.gz" ] ||
  fail "explicit preview tag did not select its release"
python3 -c 'import json,sys; print(json.dumps(json.load(open(sys.argv[1])), indent=2))' "$work/releases.json" >"$work/pretty.json"
selected="$( load; select_release_asset "$work/pretty.json" mailswiftsync-x86_64-unknown-linux-gnu v1.0.0 0 )"
case "$selected" in */v1.0.0/*) ;; *) fail "pretty-printed selection picked '$selected'" ;; esac
printf '[{"assets":[{"browser_download_url":"https://x/y.tar.gz"}]}]' >"$work/nodraft.json"
if ( load; select_release_asset "$work/nodraft.json" asset '' 0 ) >/dev/null; then
  fail "an asset without a draft field was selected"
fi
selected="$( load; select_release_asset "$work/releases.json" mailswiftsync-aarch64-apple-darwin '' 0 )"
[ -z "$selected" ] ||
  fail "an asset for another architecture was selected"

# Failed GitHub requests are not reported as absent platform binaries and
# never enable source compilation implicitly.
for failure in network rate_limit authentication release_not_found invalid_metadata missing_curl; do
  message="$( load; release_lookup_failure="$failure"; release_lookup_message )"
  case "$message" in *"--from-source"*|*"no source build was started"*) ;;
    *) fail "$failure did not produce actionable no-build guidance: $message" ;;
  esac
done
http_failure() (
  local status="$1" tag="$2" expected="$3"
  load
  work="$work/http-${status}-${tag:-latest}"
  mkdir -p "$work"
  version="$tag"
  need() { return 0; }
  curl() {
    local output=""
    while [ "$#" -gt 0 ]; do
      case "$1" in
        -o) output="$2"; shift 2 ;;
        -w) shift 2 ;;
        *) shift ;;
      esac
    done
    [ -z "$output" ] || printf '[]' >"$output"
    printf '%s' "$status"
  }
  if [ "$status" = network ]; then
    curl() { return 6; }
  fi
  if [ "$status" = missing_json_parser ]; then
    perl() { return 1; }
    status=200
  fi
  find_asset_url mailswiftsync-x86_64-unknown-linux-gnu && exit 1
  [ "$release_lookup_failure" = "$expected" ]
)
http_failure network '' network || fail "DNS/network failure was not classified as network"
http_failure 401 '' authentication || fail "HTTP 401 was not classified as authentication failure"
http_failure 403 '' rate_limit || fail "HTTP 403 was not classified as rate limiting"
http_failure 429 '' rate_limit || fail "HTTP 429 was not classified as rate limiting"
http_failure 404 v9.9.9 release_not_found || fail "a missing explicit release was not classified as not found"
http_failure 404 '' invalid_metadata || fail "a failed release inventory lookup was not classified distinctly"
http_failure missing_json_parser '' missing_json_parser || fail "Perl without JSON::PP was not classified as a missing release parser"
(
  load
  find_asset_url() { release_lookup_failure=network; return 1; }
  find_published x86_64-test-target && exit 1
  [ "$release_lookup_failure" = network ]
) || fail "find_published lost the release lookup failure reason in a command-substitution subshell"
message="$( load; release_lookup_failure=asset_missing; release_lookup_message )"
case "$message" in *"release inventory"*) ;; *) fail "missing asset did not point users to the release inventory" ;; esac
(
  load --from-source
  [ "$from_source" -eq 1 ]
) || fail "--from-source was not an explicit installer option"

# Release-channel failures preserve useful context rather than recommending
# source builds for missing tags or platforms.
classify() {
  load
  classify_missing_release_asset "$1" "$2" "$3" "$4"
}
classification="$(classify "$work/previews-only.json" mailswiftsync-x86_64-unknown-linux-gnu v1.0.0-alpha.3 0)"
[ "$classification" = preview_opt_in_required ] || fail "explicit preview tag was classified as '$classification'"
message="$( load; version=v1.0.0-alpha.3; release_lookup_failure=preview_opt_in_required; release_lookup_message )"
case "$message" in *"--version v1.0.0-alpha.3 --prerelease"*) ;; *) fail "preview-version recovery command was not explicit: $message" ;; esac
printf '[{"tag_name":"v2.0.0","draft":false,"prerelease":false,"assets":[]}]' >"$work/empty-release.json"
classification="$(classify "$work/empty-release.json" mailswiftsync-x86_64-unknown-linux-gnu '' 0)"
[ "$classification" = release_no_assets ] || fail "empty release was classified as '$classification'"
printf '[{"tag_name":"v2.0.0","draft":false,"prerelease":false,"assets":[{"name":"mailswiftsync-aarch64-unknown-linux-gnu.tar.gz"}]}]' >"$work/other-arch.json"
classification="$(classify "$work/other-arch.json" mailswiftsync-x86_64-unknown-linux-gnu '' 0)"
[ "$classification" = unsupported_architecture ] || fail "wrong architecture was classified as '$classification'"
printf '[{"tag_name":"v2.0.0","draft":false,"prerelease":false,"assets":[{"name":"mailswiftsync-x86_64-pc-windows-msvc.zip"}]}]' >"$work/other-platform.json"
classification="$(classify "$work/other-platform.json" mailswiftsync-x86_64-unknown-linux-gnu '' 0)"
[ "$classification" = no_compatible_assets ] || fail "wrong platform was classified as '$classification'"
printf '[{"tag_name":"1.0.0","draft":false,"prerelease":false,"assets":[{"name":"mailswiftsync-x86_64-unknown-linux-gnu.tar.gz","browser_download_url":"https://example.invalid/app.tar.gz"}]}]' >"$work/no-v-stable.json"
selected="$( load; select_release_asset "$work/no-v-stable.json" mailswiftsync-x86_64-unknown-linux-gnu '' 0 )"
[ "$selected" = "https://example.invalid/app.tar.gz" ] ||
  fail "a valid unprefixed stable tag was not selected"
if ! ( load; is_stable_tag 1.0.0 ); then
  fail "an unprefixed numeric stable tag was not protected by signature enforcement"
fi
selected="$( load; select_default_release_asset "$work/no-v-stable.json" mailswiftsync-x86_64-unknown-linux-gnu '' )"
[ "$selected" = "https://example.invalid/app.tar.gz" ] ||
  fail "an unprefixed numeric stable tag was not selected by default"

# --- token handling --------------------------------------------------------
# shellcheck disable=SC2034 # read by github_token_usable
( load; GITHUB_TOKEN='ghs_abc.DEF-123_x'; github_token_usable ) 2>/dev/null ||
  fail "a normal token was rejected"
# shellcheck disable=SC2034 # read by github_token_usable
if ( load; GITHUB_TOKEN='abc" -o /tmp/x'; github_token_usable ) 2>/dev/null; then
  fail "a token with quotes was accepted"
fi
# shellcheck disable=SC2016 # matching the literal source text
grep -q 'Authorization: Bearer \$GITHUB_TOKEN" *\\$' "$root/install.sh" &&
  fail "the token is still passed on curl's command line"

# --- publisher signature (MSS-04) -----------------------------------------
if command -v gpg >/dev/null 2>&1; then
  keys="$work/keys"
  mkdir -m 700 "$keys" "$keys/trusted" "$keys/other"
  for name in trusted other; do
    gpg --homedir "$keys/$name" --batch --passphrase '' --quick-gen-key \
      "MailSwiftSync $name test <$name@example.invalid>" ed25519 sign never 2>/dev/null
  done
  fingerprint="$(gpg --homedir "$keys/trusted" --with-colons --list-keys 2>/dev/null | awk -F: '/^fpr/ { print $10; exit }')"
  gpg --homedir "$keys/trusted" --armor --export >"$keys/trusted.asc"
  printf '%s  mailswiftsync-x86_64-unknown-linux-gnu.tar.gz\n' "$(printf x | sha256sum | cut -d ' ' -f 1)" >"$work/sum"
  gpg --homedir "$keys/trusted" --batch --yes --armor --detach-sign -o "$work/sum.good.asc" "$work/sum" 2>/dev/null
  gpg --homedir "$keys/other" --batch --yes --armor --detach-sign -o "$work/sum.other.asc" "$work/sum" 2>/dev/null
  printf 'tampered\n' >"$work/sum.tampered"

  signed() {
    # signed TAG CHECKSUM SIGNATURE: run the check with the test key trusted.
    (
      load
      # shellcheck disable=SC2034 # read by verify_checksum_signature
      RELEASE_GPG_FINGERPRINT="$fingerprint"
      # shellcheck disable=SC2329 # replaces the installer's embedded key
      release_public_key() { cat "$keys/trusted.asc"; }
      verify_checksum_signature "$@"
    ) >/dev/null 2>&1
  }
  signed v1.0.0 "$work/sum" "$work/sum.good.asc" || fail "a valid signature was rejected"
  signed v1.0.0-alpha.1 "$work/sum" "$work/sum.good.asc" || fail "a valid preview signature was rejected"
  signed v1.0.0 "$work/sum.tampered" "$work/sum.good.asc" && fail "a tampered checksum was accepted"
  signed v1.0.0 "$work/sum" "$work/sum.other.asc" && fail "a signature by another key was accepted"
  signed v1.0.0-alpha.1 "$work/sum" "$work/sum.other.asc" && fail "a foreign signature was accepted on a preview"
  signed v1.0.0 "$work/sum" "" && fail "a stable release without a signature was accepted"
  signed v1.0.0-alpha.1 "$work/sum" "" || fail "an unsigned preview was rejected"
  # Empty trust anchors fail closed for stable releases.
  if ( load; verify_checksum_signature v1.0.0 "$work/sum" "" ) >/dev/null 2>&1; then
    fail "the unconfigured installer accepted a stable release"
  fi
  message="$( ( load; verify_checksum_signature v1.0.0 "$work/sum" "" ) 2>&1 || true )"
  printf '%s' "$message" | grep -q "no pinned release signing key" ||
    fail "the unconfigured installer did not explain the stable-release block"
else
  echo "skipping publisher signature tests: gpg is not installed" >&2
fi

if [ "$failures" -ne 0 ]; then
  echo "install.sh tests: $failures failure(s)" >&2
  exit 1
fi
echo "install.sh tests passed"
