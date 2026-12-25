#!/usr/bin/env bash
set -euo pipefail

tag="${1:-${GITHUB_REF_NAME:-}}"
if [[ -z "$tag" ]]; then
  echo "release tag is required" >&2
  exit 2
fi

if [[ "$tag" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  channel=stable
elif [[ "$tag" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+-(alpha|beta|rc)\.[0-9]+$ ]]; then
  channel=preview
else
  echo "invalid release tag: $tag" >&2
  exit 2
fi

# When GitHub already has a release for this tag, pass its API response as the
# second argument. New tags have no release metadata yet, so tag syntax is the
# initial policy source; existing metadata must agree exactly.
metadata_file="${2:-}"
if [[ -n "$metadata_file" ]]; then
  python3 - "$tag" "$channel" "$metadata_file" <<'PY'
import json
import sys

tag, channel, path = sys.argv[1:]
try:
    with open(path, encoding="utf-8") as source:
        value = json.load(source)
except (OSError, json.JSONDecodeError) as error:
    raise SystemExit(f"invalid release metadata: {error}")
if not isinstance(value, dict):
    raise SystemExit("invalid release metadata: expected an object")
if value.get("tag_name") != tag:
    raise SystemExit("release metadata tag does not match requested tag")
draft = value.get("draft")
prerelease = value.get("prerelease")
if type(draft) is not bool or type(prerelease) is not bool:
    raise SystemExit("invalid release metadata: draft and prerelease must be Booleans")
if draft:
    raise SystemExit("release metadata describes a draft release")
if prerelease != (channel == "preview"):
    raise SystemExit("release metadata conflicts with the tag's release channel")
print(channel)
PY
else
  echo "$channel"
fi
