#!/usr/bin/env python3
"""Create an honest test inventory from the test suite's captured output."""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path
from typing import Any


ANSI_ESCAPE = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
RESULT_LINE = re.compile(
    r"^test result: (ok|FAILED)\.\s+(\d+) passed;\s+(\d+) failed;\s+"
    r"(\d+) ignored;\s+(\d+) measured;\s+(\d+) filtered out"
    r"(?:;\s+finished in [^\r\n]+)?$"
)
BEGIN_MARKER = "MAILSWIFTSYNC_CARGO_TEST_BEGIN"
END_MARKER = "MAILSWIFTSYNC_CARGO_TEST_END"


def _prerequisite_results(raw: str) -> list[str]:
    try:
        needs: dict[str, Any] = json.loads(raw or "{}")
    except json.JSONDecodeError:
        return ["prerequisite results: unavailable (invalid workflow data)"]
    return [
        f"{name}: {value.get('result', 'unknown')}"
        for name, value in sorted(needs.items())
        if isinstance(value, dict)
    ]


def summarize_test_log(log: str, cargo_result: str) -> dict[str, Any]:
    begins = [index for index, line in enumerate(log.splitlines()) if line.strip() == BEGIN_MARKER]
    ends = [index for index, line in enumerate(log.splitlines()) if line.strip() == END_MARKER]
    lines = log.splitlines()
    if not begins:
        return {
            "result": "test results unavailable (missing Cargo invocation marker)",
            "suites": 0,
            "passed": 0,
            "failed": 0,
            "ignored": 0,
            "measured": 0,
            "filtered": 0,
            "executed": None,
            "accounted": None,
        }
    if len(begins) != 1 or len(ends) > 1 or (ends and ends[0] < begins[0]):
        return {
            "result": "test results unavailable (ambiguous Cargo invocations)",
            "suites": 0,
            "passed": 0,
            "failed": 0,
            "ignored": 0,
            "measured": 0,
            "filtered": 0,
            "executed": None,
            "accounted": None,
        }
    end = ends[0] if ends else len(lines)
    log = "\n".join(lines[begins[0] + 1 : end])
    invocation_completed = bool(ends)
    totals = {"passed": 0, "failed": 0, "ignored": 0, "measured": 0, "filtered": 0}
    suites = 0
    failed_suites = 0
    for raw_line in log.splitlines():
        line = ANSI_ESCAPE.sub("", raw_line).strip()
        match = RESULT_LINE.fullmatch(line)
        if match is None:
            continue
        suites += 1
        state, passed, failed, ignored, measured, filtered = match.groups()
        failed_suites += state == "FAILED"
        for key, value in zip(
            ("passed", "failed", "ignored", "measured", "filtered"),
            (passed, failed, ignored, measured, filtered),
            strict=True,
        ):
            totals[key] += int(value)

    if suites == 0:
        if cargo_result == "failure":
            compilation_failed = "could not compile" in log.lower() or bool(
                re.search(r"error\[E\d+\]", log)
            )
            result = "failed during Rust compilation" if compilation_failed else "failed before test results"
        else:
            result = "test results unavailable"
        return {
            "result": result,
            "suites": 0,
            **totals,
            "executed": None,
            "accounted": None,
        }

    executed = totals["passed"] + totals["failed"] + totals["measured"]
    accounted = executed + totals["ignored"] + totals["filtered"]
    if failed_suites or cargo_result != "success" or not invocation_completed:
        result = "partial; cargo test failed"
    else:
        result = "complete"
    return {
        "result": result,
        "suites": suites,
        **totals,
        "executed": executed,
        "accounted": accounted,
    }


def make_report(
    *,
    repo: Path,
    commit: str,
    platform: str,
    checkout_result: str,
    rust_setup_result: str,
    cargo_test_result: str,
    needs_json: str,
    cargo_log: str,
) -> str:
    prerequisites = _prerequisite_results(needs_json)
    unavailable_reason: str | None = None
    summary: dict[str, Any] | None = None

    if checkout_result != "success":
        unavailable_reason = f"checkout did not succeed ({checkout_result})"
    elif rust_setup_result != "success":
        unavailable_reason = f"Rust toolchain setup did not succeed ({rust_setup_result})"
    elif not (repo / "Cargo.toml").is_file():
        unavailable_reason = "Cargo.toml is missing from the checked-out workspace"
    elif cargo_test_result in {"skipped", "cancelled"}:
        unavailable_reason = f"cargo test was {cargo_test_result}; the prerequisite gate or workflow stopped execution"
    elif not cargo_log:
        unavailable_reason = "the cargo test log was not produced"
    else:
        summary = summarize_test_log(cargo_log, cargo_test_result)

    lines = [
        "# MailSwiftSync test inventory",
        "",
        f"Commit: `{commit or 'unknown'}`",
        f"Platform: {platform or 'unknown'}",
        f"Checkout: {checkout_result or 'unknown'}",
        f"Rust toolchain setup: {rust_setup_result or 'unknown'}",
        f"Cargo test step: {cargo_test_result or 'not run'}",
        "",
        "## Required prerequisite results",
        "",
    ]
    lines.extend(f"- {entry}" for entry in prerequisites or ["none reported"])
    lines.extend(["", "## Test results", ""])
    if unavailable_reason is not None:
        lines.extend(
            [
                "Inventory result: unavailable",
                f"Reason: {unavailable_reason}",
                "Test cases in completed suite summaries: not available",
                "Executed: not available",
                "Passed: not available",
                "Failed: not available",
                "Ignored: not available",
                "Measured: not available",
                "Filtered: not available",
                "Accounted cases: not available",
            ]
        )
    else:
        assert summary is not None
        if summary["suites"] == 0:
            lines.extend(
                [
                    f"Inventory result: {summary['result']}",
                    "Completed test suites: 0",
                    "Test cases in completed suite summaries: not available",
                    "Executed: not available",
                    "Passed: not available",
                    "Failed: not available",
                    "Ignored: not available",
                    "Measured: not available",
                    "Filtered: not available",
                ]
            )
            lines.append("")
            return "\n".join(lines)
        lines.extend(
            [
                f"Inventory result: {summary['result']}",
                f"Completed test suites: {summary['suites']}",
                f"Executed: {summary['executed'] if summary['executed'] is not None else 'not available'}",
                f"Test cases in completed suite summaries: {summary['accounted'] if summary['accounted'] is not None else 'not available'}",
            ]
        )
        for key, label in [
            ("passed", "Passed"),
            ("failed", "Failed"),
            ("ignored", "Ignored"),
            ("measured", "Measured"),
            ("filtered", "Filtered"),
        ]:
            value = summary[key] if summary["suites"] else "not available"
            lines.append(f"{label}: {value}")
    lines.append("")
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--commit", default="")
    parser.add_argument("--platform", default="")
    parser.add_argument("--checkout-result", default="unknown")
    parser.add_argument("--rust-setup-result", default="unknown")
    parser.add_argument("--cargo-test-result", default="not run")
    parser.add_argument("--needs-json", default="{}")
    parser.add_argument("--cargo-log", type=Path, default=Path("cargo-test.log"))
    args = parser.parse_args()

    log_path = args.repo / args.cargo_log
    cargo_log = log_path.read_text(encoding="utf-8", errors="replace") if log_path.is_file() else ""
    report = make_report(
        repo=args.repo,
        commit=args.commit,
        platform=args.platform,
        checkout_result=args.checkout_result,
        rust_setup_result=args.rust_setup_result,
        cargo_test_result=args.cargo_test_result,
        needs_json=args.needs_json,
        cargo_log=cargo_log,
    )
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(report, encoding="utf-8")
    print(report, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
