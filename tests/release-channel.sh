#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
script="$root/scripts/release-channel.sh"
fixtures="$root/tests/release-metadata-fixtures.json"

python3 - "$script" "$fixtures" <<'PY'
import json
import subprocess
import sys
import tempfile

script, fixture_path = sys.argv[1:]
with open(fixture_path, encoding="utf-8") as source:
    fixtures = json.load(source)

def run(*args):
    return subprocess.run(["bash", script, *args], text=True, capture_output=True)

for fixture in fixtures:
    tag = fixture["tag_name"]
    tag_channel = fixture["tag_channel"]
    if isinstance(tag, str) and tag_channel != "invalid":
        result = run(tag)
        if result.returncode or result.stdout.strip() != tag_channel:
            raise SystemExit(f"tag classifier mismatch for {tag}: {result.stderr or result.stdout}")
    elif isinstance(tag, str) and run(tag).returncode == 0:
        raise SystemExit(f"tag classifier accepted malformed tag {tag}")

    with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8") as metadata:
        json.dump({key: fixture[key] for key in ("tag_name", "draft", "prerelease")}, metadata)
        metadata.flush()
        result = run(str(tag), metadata.name)
    accepted = fixture["expected"] in ("stable", "preview")
    if (result.returncode == 0) != accepted:
        raise SystemExit(f"metadata classifier mismatch for {tag}: {result.stderr or result.stdout}")
    if accepted and result.stdout.strip() != fixture["expected"]:
        raise SystemExit(f"metadata classifier returned wrong channel for {tag}")

print("shared release-channel and metadata fixtures passed")
PY
