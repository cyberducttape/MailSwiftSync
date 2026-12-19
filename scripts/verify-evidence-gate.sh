#!/usr/bin/env bash
# Evidence-based provider compatibility release gate.
# Requirements come from tests/provider-evidence/policy.json, never from
# wording in the Markdown compatibility matrix.
set -euo pipefail

REPOSITORY_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# Policy and schema are source-controlled contracts. Evidence is deliberately
# a separate input: release evidence is generated or downloaded after the
# release checkout, so an evidence record can name the immutable release SHA
# without requiring a commit to contain a hash of itself.
EVIDENCE_DIR="${MAILSWIFTSYNC_EVIDENCE_DIR:-$REPOSITORY_ROOT/tests/provider-evidence}"
POLICY_FILE="${MAILSWIFTSYNC_POLICY_FILE:-$REPOSITORY_ROOT/tests/provider-evidence/policy.json}"
SCHEMA_FILE="${MAILSWIFTSYNC_SCHEMA_FILE:-$REPOSITORY_ROOT/tests/provider-evidence/schema.json}"
MODE="preview"
case "${1:-}" in
  ""|--preview)
    MODE="preview"
    ;;
  --release)
    MODE="release"
    ;;
  -h|--help)
    printf 'Usage: %s [--preview|--release]\n' "${0##*/}"
    printf '  --preview  Validate evidence without blocking (default)\n'
    printf '  --release  Enforce signed evidence and require the pinned signer key\n'
    exit 0
    ;;
  *)
    printf 'Unknown argument: %s\nUsage: %s [--preview|--release]\n' "$1" "${0##*/}" >&2
    exit 2
    ;;
esac
if (( $# > 1 )); then
  printf 'Only one mode may be specified. Usage: %s [--preview|--release]\n' "${0##*/}" >&2
  exit 2
fi
export MAILSWIFTSYNC_GATE_MODE="$MODE"

if [[ "$MODE" == "release" && ! "${MAILSWIFTSYNC_PROVIDER_EVIDENCE_PUBLIC_KEY:-}" =~ ^[0-9a-fA-F]{64}$ ]]; then
  echo "FAIL: release provider evidence requires MAILSWIFTSYNC_PROVIDER_EVIDENCE_PUBLIC_KEY (pinned Ed25519 public key hex)" >&2
  exit 1
fi

if [[ ! -f "$POLICY_FILE" ]]; then
  echo "FAIL: provider evidence policy not found: $POLICY_FILE" >&2
  exit 1
fi
if [[ ! -f "$SCHEMA_FILE" ]]; then
  echo "FAIL: provider evidence schema not found: $SCHEMA_FILE" >&2
  exit 1
fi

echo "Provider Compatibility Evidence Gate (Mode: $MODE)"
echo "=================================================="

# Use Python only for JSON parsing so the gate does not depend on jq being
# installed on CI runners.
POLICY_OUTPUT="$(python3 - "$POLICY_FILE" <<'PY'
import json
import math
import sys

def reject_duplicate_keys(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise ValueError(f"duplicate JSON key: {key}")
        value[key] = item
    return value

def reject_nonfinite_constant(value):
    raise ValueError(f"non-finite JSON number is not permitted: {value}")

def parse_finite_float(value):
    parsed = float(value)
    significand = value.lower().split("e", 1)[0]
    if not math.isfinite(parsed) or (
        parsed == 0.0 and any(digit in "123456789" for digit in significand)
    ):
        raise ValueError(f"JSON number is outside the supported finite range: {value}")
    return parsed

def load_json(path, maximum):
    with open(path, "rb") as handle:
        raw = handle.read(maximum + 1)
    if len(raw) > maximum:
        raise ValueError(f"JSON exceeds the {maximum}-byte validation limit")
    return json.loads(
        raw.decode("utf-8"),
        object_pairs_hook=reject_duplicate_keys,
        parse_constant=reject_nonfinite_constant,
        parse_float=parse_finite_float,
    )

def valid_tsv_field(value):
    return (
        isinstance(value, str)
        and bool(value)
        and not any(ord(character) < 0x20 or ord(character) == 0x7f for character in value)
    )

try:
    policy = load_json(sys.argv[1], 1 * 1024 * 1024)
except (OSError, ValueError) as error:
    raise SystemExit(f"invalid provider evidence policy: {error}") from None

providers = policy.get("providers")
if not isinstance(providers, list) or not providers:
    raise SystemExit("provider evidence policy must contain a non-empty providers array")

seen = set()
for entry in providers:
    required = entry.get("required_phases")
    scenario_requirements = entry.get("scenario_requirements")
    scenarios_by_phase = entry.get("required_scenarios_by_phase")
    values = [entry.get("pair"), entry.get("source_provider"), entry.get("destination_provider"), entry.get("engine"), entry.get("engine_version")]
    auth_methods = [entry.get("source_auth_method"), entry.get("destination_auth_method")]
    thresholds = [entry.get("minimum_mailboxes"), entry.get("minimum_messages"), entry.get("minimum_folders"), entry.get("minimum_bytes")]
    if not all(isinstance(value, str) and value for value in values):
        raise SystemExit("each provider policy entry needs pair, source_provider, destination_provider, engine, and engine_version")
    if any(value not in {"password", "oauth2"} for value in auth_methods):
        raise SystemExit(f"{entry['pair']}: auth methods must be password or oauth2")
    if not all(type(value) is int and value > 0 for value in thresholds):
        raise SystemExit(f"{entry['pair']}: minimum thresholds must be positive integers")
    if not isinstance(entry.get("release_required"), bool):
        raise SystemExit(f"{entry['pair']}: release_required must be a boolean")
    if not all(valid_tsv_field(value) for value in values):
        raise SystemExit("provider policy TSV fields must be non-empty strings without control characters")
    if not isinstance(required, list) or not required or not all(
        valid_tsv_field(value) and "," not in value for value in required
    ):
        raise SystemExit(f"{entry.get('pair', '<unknown>')}: required_phases must be non-empty strings")
    if not isinstance(scenario_requirements, dict):
        raise SystemExit(f"{entry.get('pair', '<unknown>')}: scenario_requirements must be an object")
    if not isinstance(scenarios_by_phase, dict) or set(scenarios_by_phase) != set(required) or any(
        not isinstance(values, list) or not values or not all(isinstance(value, str) and value for value in values)
        for values in scenarios_by_phase.values()
    ):
        raise SystemExit(f"{entry.get('pair', '<unknown>')}: required_scenarios_by_phase must map each required phase to a non-empty string array")
    if entry["pair"] in seen:
        raise SystemExit(f"duplicate provider-pair policy entry: {entry['pair']}")
    seen.add(entry["pair"])
    print("\t".join([
        entry["pair"],
        entry["source_provider"],
        entry["destination_provider"],
        "true" if entry.get("release_required") is True else "false",
        entry["engine"],
        entry["engine_version"],
        entry["source_auth_method"],
        entry["destination_auth_method"],
        str(entry["minimum_mailboxes"]),
        str(entry["minimum_messages"]),
        str(entry["minimum_folders"]),
        str(entry["minimum_bytes"]),
        json.dumps(scenarios_by_phase, separators=(",", ":")),
        json.dumps(scenario_requirements, separators=(",", ":")),
        ",".join(required),
    ]))
PY
)"
POLICY_ROWS=()
if [[ -n "$POLICY_OUTPUT" ]]; then
  mapfile -t POLICY_ROWS <<< "$POLICY_OUTPUT"
fi

if [[ ${#POLICY_ROWS[@]} -eq 0 ]]; then
  echo "FAIL: provider evidence policy contains no providers" >&2
  exit 1
fi

mapfile -t EVIDENCE_FILES < <(find "$EVIDENCE_DIR" -maxdepth 1 -type f -name '*.json' ! -name 'schema.json' ! -name 'policy.json' | sort)
declare -a FAILURES=()

for row in "${POLICY_ROWS[@]}"; do
  IFS=$'\t' read -r pair source_provider destination_provider release_required expected_engine expected_version expected_source_auth expected_destination_auth minimum_mailboxes minimum_messages minimum_folders minimum_bytes required_scenarios_by_phase_json scenario_requirements_json required_phases <<< "$row"
  if [[ "$MODE" == "release" && "$release_required" != "true" ]]; then
    echo "Skipped non-release provider pair: $pair"
    continue
  fi
  provider_files=()
  for evidence_file in "${EVIDENCE_FILES[@]}"; do
    [[ -n "$evidence_file" ]] || continue
file_provider=$(python3 - "$evidence_file" <<'PY'
import json
import math
import sys

def reject_duplicate_keys(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise ValueError(f"duplicate JSON key: {key}")
        value[key] = item
    return value

def reject_nonfinite_constant(value):
    raise ValueError(f"non-finite JSON number is not permitted: {value}")

def parse_finite_float(value):
    parsed = float(value)
    significand = value.lower().split("e", 1)[0]
    if not math.isfinite(parsed) or (
        parsed == 0.0 and any(digit in "123456789" for digit in significand)
    ):
        raise ValueError(f"JSON number is outside the supported finite range: {value}")
    return parsed

def load_json(path, maximum):
    with open(path, "rb") as handle:
        raw = handle.read(maximum + 1)
    if len(raw) > maximum:
        raise ValueError(f"JSON exceeds the {maximum}-byte validation limit")
    return json.loads(
        raw.decode("utf-8"),
        object_pairs_hook=reject_duplicate_keys,
        parse_constant=reject_nonfinite_constant,
        parse_float=parse_finite_float,
    )

try:
    evidence = load_json(sys.argv[1], 16 * 1024 * 1024)
    value = f"{evidence.get('source_provider', '')}->{evidence.get('destination_provider', '')}"
except (OSError, ValueError) as error:
    print(f"{sys.argv[1]}: invalid JSON ({error})", file=sys.stderr)
    value = ""
print(value)
PY
)
    if [[ "$file_provider" == "$pair" || "$file_provider" == "$source_provider->$destination_provider" ]]; then
      provider_files+=("$evidence_file")
    fi
  done

  if [[ ${#provider_files[@]} -eq 0 ]]; then
    FAILURES+=("$pair: no evidence files")
    continue
  fi

policy_result=$(PYTHONPATH="$REPOSITORY_ROOT/scripts${PYTHONPATH:+:$PYTHONPATH}" python3 - "$SCHEMA_FILE" "$pair" "$source_provider" "$destination_provider" "$expected_engine" "$expected_version" "$expected_source_auth" "$expected_destination_auth" "$minimum_mailboxes" "$minimum_messages" "$minimum_folders" "$minimum_bytes" "$required_scenarios_by_phase_json" "$scenario_requirements_json" "$required_phases" "${provider_files[@]}" <<'PY'
import json
import hashlib
import math
import os
import re
import sys
from pathlib import Path

def reject_duplicate_keys(pairs):
    value = {}
    for key, item in pairs:
        if key in value:
            raise ValueError(f"duplicate JSON key: {key}")
        value[key] = item
    return value

def reject_nonfinite_constant(value):
    raise ValueError(f"non-finite JSON number is not permitted: {value}")

def parse_finite_float(value):
    parsed = float(value)
    significand = value.lower().split("e", 1)[0]
    if not math.isfinite(parsed) or (
        parsed == 0.0 and any(digit in "123456789" for digit in significand)
    ):
        raise ValueError(f"JSON number is outside the supported finite range: {value}")
    return parsed

def load_json(path, maximum):
    with open(path, "rb") as handle:
        raw = handle.read(maximum + 1)
    if len(raw) > maximum:
        raise ValueError(f"JSON exceeds the {maximum}-byte validation limit")
    return json.loads(
        raw.decode("utf-8"),
        object_pairs_hook=reject_duplicate_keys,
        parse_constant=reject_nonfinite_constant,
        parse_float=parse_finite_float,
    )

def sha256_file(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(64 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()

try:
    import jsonschema
    has_jsonschema = True
except ImportError:
    raise SystemExit("jsonschema is required; install tests/provider-evidence/requirements.txt with pip --require-hashes")

schema_file, pair, source_provider, destination_provider, expected_engine, expected_version, expected_source_auth, expected_destination_auth, minimum_mailboxes, minimum_messages, minimum_folders, minimum_bytes, scenarios_by_phase_json, scenario_requirements_json, phases_csv, *files = sys.argv[1:]
required_scenarios_by_phase = json.loads(scenarios_by_phase_json)
scenario_requirements = json.loads(scenario_requirements_json)
required_phases = set(phases_csv.split(","))
seen_phases = set()
errors = []

# Load schema for validation
schema = None
if has_jsonschema:
    try:
        schema = load_json(schema_file, 1 * 1024 * 1024)
        jsonschema.Draft7Validator.check_schema(schema)
        validator = jsonschema.Draft7Validator(schema)
    except (OSError, ValueError, jsonschema.SchemaError) as error:
        errors.append(f"schema could not be loaded or validated: {error}")
        schema = None

for filename in files:
    try:
        evidence = load_json(filename, 16 * 1024 * 1024)
    except (OSError, ValueError) as error:
        errors.append(f"{filename}: invalid JSON ({error})")
        continue

    # Validate against schema if available
    if schema is not None and has_jsonschema:
        try:
            # Validate with the draft the schema was checked against, not
            # whichever draft its own "$schema" member happens to name.
            validator.validate(evidence)
        except jsonschema.ValidationError as error:
            errors.append(f"{filename}: schema validation failed: {error.message}")
            continue

    required_root = {
        "provider", "source_provider", "destination_provider", "tested_at", "testing_phase", "source_version",
        "destination_version", "engine", "engine_version", "test_summary", "results",
        "source_auth_method", "destination_auth_method",
        "proof_digest", "proof_verification", "proof_file", "run_id", "selected_run_id", "run_type",
        "run_started_at", "run_finished_at", "fixture_id",
        "mailswiftsync_version", "mailswiftsync_commit", "mailswiftsync_binary_sha256",
        "imapsync_binary_sha256",
        "scenario_ids",
        "scenario_observations", "test_dataset_digest", "qualification_bundle_id",
    }
    missing_root = sorted(required_root - evidence.keys())
    if missing_root:
        errors.append(f"{filename}: missing required fields: {', '.join(missing_root)}")
        continue
    if evidence.get("source_provider") != source_provider or evidence.get("destination_provider") != destination_provider:
        errors.append(f"{filename}: source/destination provider pair does not match policy pair {pair}")
    phase = evidence.get("testing_phase")
    required_scenarios = set(required_scenarios_by_phase.get(phase, []))
    if not isinstance(evidence.get("scenario_ids"), list) or not required_scenarios.issubset(set(evidence.get("scenario_ids", []))):
        errors.append(f"{filename}: required qualification scenarios are missing")
    summary = evidence.get("test_summary")
    if not isinstance(summary, dict) or not all(
        isinstance(summary.get(field), int) and summary.get(field) >= minimum
        for field, minimum in (("mailboxes_tested", 1), ("messages_total", 0), ("bytes_total", 0), ("destination_messages_total", 0), ("destination_bytes_total", 0), ("folders_total", 0), ("destination_folders_total", 0))
    ):
        errors.append(f"{filename}: test_summary has invalid required counters")
    observations = evidence.get("scenario_observations")
    if not isinstance(observations, dict):
        errors.append(f"{filename}: scenario_observations are missing")
    else:
        for scenario, requirement in scenario_requirements.items():
            if scenario not in evidence.get("scenario_ids", []):
                continue
            if scenario == "large-mailbox-100k" and (observations.get("large_mailbox_100k", {}).get("messages", 0) < requirement.get("minimum_messages", 0) or (phase != "dry_pilot" and summary.get("messages_total", 0) < requirement.get("minimum_messages", 0))):
                errors.append(f"{filename}: large-mailbox-100k does not contain 100,000 messages")
            if scenario == "large-mailbox-1gb" and (observations.get("large_mailbox_1gb", {}).get("bytes", 0) < requirement.get("minimum_bytes", 0) or (phase != "dry_pilot" and summary.get("bytes_total", 0) < requirement.get("minimum_bytes", 0))):
                errors.append(f"{filename}: large-mailbox-1gb does not contain at least 1 GiB")
            if scenario == "large-mailbox-10gb" and (observations.get("large_mailbox_10gb", {}).get("bytes", 0) < requirement.get("minimum_bytes", 0) or (phase != "dry_pilot" and summary.get("bytes_total", 0) < requirement.get("minimum_bytes", 0))):
                errors.append(f"{filename}: large-mailbox-10gb does not contain at least 10 GiB")
            if scenario == "large-mailbox-20gb" and (observations.get("large_mailbox_20gb", {}).get("bytes", 0) < requirement.get("minimum_bytes", 0) or (phase != "dry_pilot" and summary.get("bytes_total", 0) < requirement.get("minimum_bytes", 0))):
                errors.append(f"{filename}: large-mailbox-20gb does not contain at least 20 GiB")
            if scenario == "large-mailbox-50gb" and (observations.get("large_mailbox_50gb", {}).get("bytes", 0) < requirement.get("minimum_bytes", 0) or (phase != "dry_pilot" and summary.get("bytes_total", 0) < requirement.get("minimum_bytes", 0))):
                errors.append(f"{filename}: large-mailbox-50gb does not contain at least 50 GiB")
            if scenario == "large-mailbox-100gb" and (observations.get("large_mailbox_100gb", {}).get("bytes", 0) < requirement.get("minimum_bytes", 0) or (phase != "dry_pilot" and summary.get("bytes_total", 0) < requirement.get("minimum_bytes", 0))):
                errors.append(f"{filename}: large-mailbox-100gb does not contain at least 100 GiB")
            if phase == "live_pilot" and scenario in {
                "large-mailbox-1gb", "large-mailbox-10gb", "large-mailbox-20gb",
                "large-mailbox-50gb", "large-mailbox-100gb",
            }:
                key = scenario.replace("-", "_")
                comparison = observations.get(key, {}).get("direct_imapsync_comparison")
                if not isinstance(comparison, dict):
                    errors.append(f"{filename}: {scenario} lacks a direct-imapsync A/B comparison")
                else:
                    for field in (
                        "dataset_digest", "engine_binary_sha256",
                        "engine_settings_sha256", "source_snapshot_sha256",
                        "destination_baseline_sha256", "baseline_artifact_sha256", "managed_artifact_sha256",
                    ):
                        value = comparison.get(field)
                        if not isinstance(value, str) or not re.fullmatch(r"[0-9a-f]{64}", value):
                            errors.append(f"{filename}: {scenario} A/B {field} must be a SHA-256 digest")
                    baseline_run_id = comparison.get("baseline_run_id")
                    if not isinstance(baseline_run_id, str) or not baseline_run_id:
                        errors.append(f"{filename}: {scenario} A/B baseline_run_id is missing")
                    for file_field, digest_field in (
                        ("source_snapshot_file", "source_snapshot_sha256"),
                        ("destination_baseline_file", "destination_baseline_sha256"),
                        ("baseline_artifact_file", "baseline_artifact_sha256"),
                        ("managed_artifact_file", "managed_artifact_sha256"),
                    ):
                        artifact_name = comparison.get(file_field)
                        if not isinstance(artifact_name, str) or not artifact_name or Path(artifact_name).name != artifact_name:
                            errors.append(f"{filename}: {scenario} A/B {file_field} must be a basename")
                            continue
                        artifact_path = Path(filename).parent / artifact_name
                        try:
                            if artifact_path.is_symlink() or not artifact_path.is_file():
                                raise OSError("missing or unsafe artifact")
                            actual_digest = sha256_file(artifact_path)
                        except OSError:
                            errors.append(f"{filename}: {scenario} A/B artifact {artifact_name!r} is missing or unsafe")
                            continue
                        if actual_digest != comparison.get(digest_field):
                            errors.append(f"{filename}: {scenario} A/B artifact digest mismatch for {artifact_name!r}")
                    if isinstance(comparison.get("baseline_run_id"), str) and comparison["baseline_run_id"] == evidence.get("selected_run_id"):
                        errors.append(f"{filename}: {scenario} direct baseline must be a separate run")
                    if comparison.get("dataset_digest") != evidence.get("test_dataset_digest"):
                        errors.append(f"{filename}: {scenario} A/B dataset digest differs from the qualified dataset")
                    if comparison.get("engine_binary_sha256") != evidence.get("imapsync_binary_sha256"):
                        errors.append(f"{filename}: {scenario} A/B baseline does not use the qualified imapsync binary")
                    baseline = comparison.get("baseline_metrics")
                    managed = comparison.get("managed_metrics")
                    for label, metrics in (("baseline", baseline), ("managed", managed)):
                        if not isinstance(metrics, dict):
                            errors.append(f"{filename}: {scenario} A/B {label} metrics are missing")
                            continue
                        for name in ("wall_seconds", "messages", "bytes", "peak_rss_bytes", "cpu_seconds", "disk_growth_bytes", "retries", "throttled_seconds"):
                            amount = metrics.get(name)
                            if type(amount) not in (int, float) or amount < 0 or amount > (1 << 64) - 1 or (type(amount) is float and not math.isfinite(amount)) or (name == "wall_seconds" and amount <= 0):
                                errors.append(f"{filename}: {scenario} A/B {label} metric {name} is invalid")
                    if isinstance(baseline, dict) and isinstance(managed, dict):
                        if baseline.get("messages") != managed.get("messages") or baseline.get("bytes") != managed.get("bytes"):
                            errors.append(f"{filename}: {scenario} A/B runs do not cover the same message and byte totals")
                        observed_bytes = observations.get(key, {}).get("bytes")
                        if managed.get("bytes") != observed_bytes:
                            errors.append(f"{filename}: {scenario} managed A/B bytes do not match the qualified mailbox observation")
            if scenario == "large-messages" and (observations.get("large_messages", {}).get("maximum_message_bytes", 0) < requirement.get("minimum_message_bytes", 0) or (phase != "dry_pilot" and summary.get("maximum_message_bytes", 0) < requirement.get("minimum_message_bytes", 0))):
                errors.append(f"{filename}: large-messages does not contain a message at least 10 MiB")
            if scenario == "unicode-folders" and (observations.get("unicode_folders", {}).get("observed") is not True or summary.get("unicode_folders_observed") is not True):
                errors.append(f"{filename}: Unicode folder scenario was not observed")
            if scenario == "special-use-folders" and (observations.get("special_use_folders", {}).get("observed") is not True or summary.get("special_use_folders_observed") is not True):
                errors.append(f"{filename}: SPECIAL-USE folder scenario was not observed")
            scenario_observation_keys = {
                "gmail-labels": ("gmail_labels", {"mapped": True}),
                "duplicate-message-id": ("duplicate_message_id", {"planted": True, "preserved": True}),
                "source-changed-during-seed": ("source_changed_during_seed", {"source_change_injected": True, "caught_up": True}),
                "destination-active-final-delta": ("destination_active_final_delta", {"destination_change_injected": True, "preserved": True}),
                "throttling-recovery": ("throttling_recovery", {"throttling_observed": True, "recovered": True}),
                "quota-folder-edge-cases": ("quota_folder_edge_cases", {"quota_limit_classified": True, "folder_limit_classified": True}),
            }
            if scenario in scenario_observation_keys:
                observation_key, required_values = scenario_observation_keys[scenario]
                scenario_observation = observations.get(observation_key, {})
                if any(scenario_observation.get(key) is not expected for key, expected in required_values.items()):
                    errors.append(f"{filename}: {scenario} was not successfully observed")
                if scenario == "gmail-labels" and scenario_observation.get("labels_observed", 0) < requirement.get("minimum_labels", 0):
                    errors.append(f"{filename}: Gmail label scenario observed too few labels")
            if scenario == "mismatch-detection":
                mismatch = observations.get("mismatch_detection", {})
                if mismatch.get("planted") is not True or mismatch.get("detected") is not True or summary.get("mismatch_planted") is not True or summary.get("mismatch_detected") is not True:
                    errors.append(f"{filename}: planted mismatch was not demonstrably detected")
    if evidence.get("testing_phase") not in {"dry_pilot", "live_pilot", "recovery_test", "edge_case"}:
        errors.append(f"{filename}: testing_phase is not a supported evidence phase")
    if evidence.get("engine") != expected_engine:
        errors.append(f"{filename}: engine must be {expected_engine}")
    if evidence.get("engine_version") != expected_version:
        errors.append(f"{filename}: engine_version must be {expected_version}")
    if evidence.get("source_auth_method") != expected_source_auth:
        errors.append(f"{filename}: source_auth_method must be {expected_source_auth}")
    if evidence.get("destination_auth_method") != expected_destination_auth:
        errors.append(f"{filename}: destination_auth_method must be {expected_destination_auth}")
    release_commit = os.environ.get("MAILSWIFTSYNC_RELEASE_COMMIT")
    if os.environ.get("MAILSWIFTSYNC_GATE_MODE") == "release" and release_commit and evidence.get("mailswiftsync_commit") != release_commit:
        errors.append(f"{filename}: evidence commit does not match the release commit")
    for field in ("mailswiftsync_version", "mailswiftsync_commit", "mailswiftsync_binary_sha256", "imapsync_binary_sha256"):
        if not isinstance(evidence.get(field), str) or not evidence.get(field):
            errors.append(f"{filename}: {field} is missing")
    if evidence.get("mailswiftsync_commit") == "unknown":
        errors.append(f"{filename}: packaged MailSwiftSync binary has no embedded Git commit")
    for field in ("mailswiftsync_binary_sha256", "imapsync_binary_sha256"):
        value = evidence.get(field, "")
        if not isinstance(value, str) or len(value) != 64 or any(character not in "0123456789abcdefABCDEF" for character in value):
            errors.append(f"{filename}: {field} is not a SHA-256 digest")
    results = evidence.get("results")
    if not isinstance(results, dict):
        errors.append(f"{filename}: results must be an object")
        continue
    if results.get("overall_result") not in {"pass", "pass_with_exceptions", "fail"}:
        errors.append(f"{filename}: results.overall_result is invalid")
    if not isinstance(results.get("messages_covered_by_aggregate_evidence"), int) or results.get("messages_covered_by_aggregate_evidence") < 0:
        errors.append(f"{filename}: results.messages_covered_by_aggregate_evidence is invalid")
    if "messages_verified" in results and (not isinstance(results.get("messages_verified"), int) or results.get("messages_verified") < 0):
        errors.append(f"{filename}: results.messages_verified is invalid")
    if results.get("verification_confidence") not in {"high", "medium", "low", "aggregate_only", "not_applicable"}:
        errors.append(f"{filename}: results.verification_confidence is invalid")
    if evidence.get("proof_verification") != "canonical_digest_verified":
        errors.append(f"{filename}: customer-proof canonical digest was not verified")
    proof_digest = evidence.get("proof_digest", "")
    if not isinstance(proof_digest, str) or not re.fullmatch(r"[0-9a-f]{64}", proof_digest):
        errors.append(f"{filename}: proof_digest is not a canonical SHA-256 digest")
    proof_file = evidence.get("proof_file")
    proof_path = Path(filename).parent / proof_file if isinstance(proof_file, str) else None
    proof = None
    if proof_path is None or proof_path.name != proof_file:
        errors.append(f"{filename}: proof_file must be a basename in the evidence directory")
    elif proof_path.is_symlink():
        errors.append(f"{filename}: proof_file must not be a symlink")
    elif not proof_path.is_file():
        errors.append(f"{filename}: referenced customer proof is missing: {proof_file}")
    else:
        try:
            proof = load_json(proof_path, 32 * 1024 * 1024)
            unsigned = dict(proof)
            expected_proof_digest = unsigned.pop("proof_digest", None)
            unsigned.pop("proof_signature", None)
            canonical = json.dumps(
                unsigned,
                separators=(",", ":"),
                ensure_ascii=False,
                sort_keys=True,
                allow_nan=False,
            )
            calculated = hashlib.sha256(canonical.encode("utf-8")).hexdigest()
            if expected_proof_digest != calculated or expected_proof_digest != proof_digest:
                errors.append(f"{filename}: referenced customer proof digest does not match evidence")
            if os.environ.get("MAILSWIFTSYNC_GATE_MODE") == "release":
                signature = proof.get("proof_signature")
                if not isinstance(signature, dict) or signature.get("algorithm") != "Ed25519":
                    errors.append(f"{filename}: release customer proof must have an Ed25519 signature")
                else:
                    try:
                        from provider_proof_signature import verify_proof_signature
                        verify_proof_signature(proof, os.environ["MAILSWIFTSYNC_PROVIDER_EVIDENCE_PUBLIC_KEY"])
                    except (ImportError, KeyError, TypeError, ValueError) as error:
                        errors.append(f"{filename}: customer proof Ed25519 signature verification failed ({error})")
        except (OSError, ValueError, TypeError) as error:
            errors.append(f"{filename}: referenced customer proof is invalid ({error})")
    if isinstance(proof, dict):
        identity = proof.get("provider_identity")
        if not isinstance(identity, dict):
            errors.append(f"{filename}: customer proof lacks provider identity")
        else:
            for field in ("source_provider", "destination_provider", "source_auth_method", "destination_auth_method", "fixture_id"):
                if evidence.get(field) != identity.get(field):
                    errors.append(f"{filename}: {field} does not match customer proof")
        mailbox_observation_requirements = (
            ("large-mailbox-100k", "large_mailbox_100k", "messages", "source_messages", "minimum_messages"),
            ("large-mailbox-1gb", "large_mailbox_1gb", "bytes", "source_bytes", "minimum_bytes"),
            ("large-mailbox-10gb", "large_mailbox_10gb", "bytes", "source_bytes", "minimum_bytes"),
            ("large-mailbox-20gb", "large_mailbox_20gb", "bytes", "source_bytes", "minimum_bytes"),
            ("large-mailbox-50gb", "large_mailbox_50gb", "bytes", "source_bytes", "minimum_bytes"),
            ("large-mailbox-100gb", "large_mailbox_100gb", "bytes", "source_bytes", "minimum_bytes"),
        )
        proof_mailboxes = proof.get("mailboxes")
        if not isinstance(proof_mailboxes, list):
            proof_mailboxes = []
        for scenario, observation_key, observation_metric, evidence_metric, minimum_key in mailbox_observation_requirements:
            if scenario not in evidence.get("scenario_ids", []):
                continue
            observation = evidence.get("scenario_observations", {}).get(observation_key, {})
            mailbox_job_id = observation.get("mailbox_job_id")
            matching_mailboxes = [mailbox for mailbox in proof_mailboxes if isinstance(mailbox, dict) and mailbox.get("job_id") == mailbox_job_id]
            if not mailbox_job_id or len(matching_mailboxes) != 1:
                errors.append(f"{filename}: {scenario} must identify exactly one mailbox in the customer proof")
                continue
            mailbox_evidence = matching_mailboxes[0].get("evidence")
            observed = observation.get(observation_metric)
            proven = mailbox_evidence.get(evidence_metric) if isinstance(mailbox_evidence, dict) else None
            minimum = int(scenario_requirements.get(scenario, {}).get(minimum_key, 0))
            if not isinstance(observed, int) or not isinstance(proven, int) or observed != proven or proven < minimum:
                errors.append(f"{filename}: {scenario} per-mailbox observation does not match verified customer-proof evidence or its threshold")
        project_id = proof.get("project", {}).get("project_id") if isinstance(proof.get("project"), dict) else None
        project_dataset_digest = proof.get("project", {}).get("dataset_digest") if isinstance(proof.get("project"), dict) else None
        if project_dataset_digest != evidence.get("test_dataset_digest"):
            errors.append(f"{filename}: dataset digest does not match the referenced customer proof")
        runs = proof.get("runs")
        selected = [run for run in runs or [] if isinstance(run, dict) and run.get("run_id") == evidence.get("selected_run_id")]
        if not isinstance(runs, list) or len(selected) != 1:
            errors.append(f"{filename}: selected run is not uniquely present in customer proof")
        else:
            run = selected[0]
            if run.get("project_id") != project_id or run.get("status") != "completed":
                errors.append(f"{filename}: selected proof run is not a completed run for its project")
            if run.get("engine") != evidence.get("engine"):
                errors.append(f"{filename}: evidence engine does not match the selected proof run")
            if run.get("engine_version") != evidence.get("engine_version"):
                errors.append(f"{filename}: evidence engine version does not match the selected proof run")
            if run.get("started_at") != evidence.get("run_started_at") or run.get("finished_at") != evidence.get("run_finished_at"):
                errors.append(f"{filename}: selected run timestamps do not match customer proof")
            expected_type = {"dry_pilot": "preflight", "live_pilot": "live", "recovery_test": "recovery"}.get(evidence.get("testing_phase"))
            if evidence.get("run_type") != expected_type:
                errors.append(f"{filename}: evidence run_type does not match testing phase")
            if evidence.get("testing_phase") == "recovery_test":
                predecessors = [ancestor for ancestor in runs if isinstance(ancestor, dict) and ancestor.get("status") == "abandoned" and ancestor.get("project_id") == run.get("project_id") and ancestor.get("job_id") == run.get("job_id") and ancestor.get("started_at", "") < run.get("started_at", "")]
                if not predecessors:
                    errors.append(f"{filename}: recovery proof lacks an abandoned predecessor for the selected job")
    if summary.get("mailboxes_tested", 0) < int(minimum_mailboxes):
        errors.append(f"{filename}: too few mailboxes for qualification")
    expected_run_type = {"dry_pilot": "preflight", "live_pilot": "live", "recovery_test": "recovery"}.get(phase)
    if expected_run_type is None:
        errors.append(f"{filename}: unsupported phase cannot qualify")
    elif evidence.get("run_type") != expected_run_type:
        errors.append(f"{filename}: run_type must be {expected_run_type} for {phase}")
    if evidence.get("run_id") != evidence.get("selected_run_id"):
        errors.append(f"{filename}: run_id must identify the selected phase run")
    if not isinstance(evidence.get("run_started_at"), str) or not isinstance(evidence.get("run_finished_at"), str):
        errors.append(f"{filename}: phase run timestamps are required")
    if phase == "dry_pilot":
        if results.get("verification_confidence") != "not_applicable":
            errors.append(f"{filename}: dry_pilot confidence must be not_applicable")
        if any(summary.get(field) != 0 for field in ("messages_total", "bytes_total", "destination_messages_total", "destination_bytes_total")):
            errors.append(f"{filename}: dry_pilot must not report transfer totals")
    else:
        if summary.get("messages_total", 0) < int(minimum_messages):
            errors.append(f"{filename}: test dataset is too small for qualification")
        if summary.get("folders_total", 0) < int(minimum_folders):
            errors.append(f"{filename}: too few source folders for qualification")
        if summary.get("bytes_total", 0) < int(minimum_bytes):
            errors.append(f"{filename}: test dataset has too few bytes for qualification")
        if summary.get("messages_total") != summary.get("destination_messages_total"):
            errors.append(f"{filename}: source/destination message totals differ")
        if summary.get("bytes_total") != summary.get("destination_bytes_total"):
            errors.append(f"{filename}: source/destination byte totals differ")
        if summary.get("folders_total") != summary.get("destination_folders_total"):
            errors.append(f"{filename}: source/destination folder totals differ")
        if results.get("messages_verified", 0) < int(minimum_messages):
            errors.append(f"{filename}: too few verified messages for qualification")
        if results.get("verification_confidence") != "high":
            errors.append(f"{filename}: qualification requires high verification confidence")
    if not isinstance(evidence.get("proof_digest"), str) or not evidence.get("proof_digest"):
        errors.append(f"{filename}: proof_digest is missing")
    if phase in required_phases:
        seen_phases.add(phase)
        result = evidence.get("results", {}).get("overall_result")
        if result != "pass":
            errors.append(f"{filename}: {phase} overall_result must be pass, got {result!r}")
missing = sorted(required_phases - seen_phases)
if missing:
        errors.append("missing required phases: " + ", ".join(missing))

# A phase collection is one qualification bundle, not three independent
# assertions. Every required phase must identify the same build, engine,
# fixture, dataset, provider pair, authentication modes, and bundle.
phase_metadata = {}
for filename in files:
    try:
        evidence = load_json(filename, 16 * 1024 * 1024)
    except (OSError, ValueError):
        continue
    phase = evidence.get("testing_phase")
    if phase not in required_phases:
        continue
    metadata = tuple(evidence.get(field) for field in (
        "mailswiftsync_version", "mailswiftsync_commit", "mailswiftsync_binary_sha256",
        "engine", "engine_version", "fixture_id", "test_dataset_digest",
        "source_provider", "destination_provider", "source_auth_method",
        "destination_auth_method", "qualification_bundle_id",
    ))
    previous = next(iter(phase_metadata.values()), None)
    if previous is not None and metadata != previous:
        errors.append(f"{filename}: qualification phase metadata does not match the bundle")
    phase_metadata[phase] = metadata
for error in errors:
    print(error)
PY
  )
  while IFS= read -r error; do
    [[ -n "$error" ]] && FAILURES+=("$pair: $error")
  done <<< "$policy_result"

  if [[ "$release_required" == "true" ]]; then
    echo "Checked release-required provider pair: $pair"
  else
    echo "Checked non-release provider pair: $pair"
  fi
done

if [[ ${#FAILURES[@]} -gt 0 ]]; then
  echo ""
  printf '%s\n' "${FAILURES[@]}" | sed 's/^/FAIL: /'
  if [[ "$MODE" == "release" ]]; then
    echo "FAIL: release blocked by provider evidence policy" >&2
    exit 1
  fi
  echo "Preview mode: evidence policy failures are non-blocking"
else
  echo "PASS: all provider evidence policy checks passed"
fi
