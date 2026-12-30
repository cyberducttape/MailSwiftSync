#!/usr/bin/env python3
"""Create an honest test inventory from the test suite's captured output."""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path
from typing import Any


RESULT_LINE = re.compile(
    r"test result: (?:ok|FAILED)\.\s+(\d+) passed;\s+(\d+) failed;\s+"
    r"(\d+) ignored;\s+(\d+) measured;\s+(\d+) filtered out"
)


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
    totals = {"passed": 0, "failed": 0, "ignored": 0, "measured": 0, "skipped": 0}
    suites = 0
    for line in log.splitlines():
        match = RESULT_LINE.search(line)
        if match is None:
            continue
        suites += 1
        for key, value in zip(totals, match.groups(), strict=True):
            totals[key] += int(value)

    if suites == 0:
        if cargo_result == "failure":
            compilation_failed = "could not compile" in log.lower() or bool(
                re.search(r"error\[E\d+\]", log)
            )
            result = "failed during Rust compilation" if compilation_failed else "failed before test results"
        else:
            result = "test results unavailable"
        return {"result": result, "suites": 0, **totals, "discovered": None, "executed": None}

    discovered = sum(totals.values())
    executed = totals["passed"] + totals["failed"]
    result = "complete" if cargo_result == "success" else "partial; cargo test failed"
    return {
        "result": result,
        "suites": suites,
        **totals,
        "discovered": discovered,
        "executed": executed,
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
    lines.extend(f"- {entry}" for entry in prerequisites or ["- none reported"])
    lines.extend(["", "## Test results", ""])
    if unavailable_reason is not None:
        lines.extend(
            [
                "Inventory result: unavailable",
                f"Reason: {unavailable_reason}",
                "Runnable tests discovered: not available",
                "Executed: not available",
                "Passed: not available",
                "Failed: not available",
                "Ignored: not available",
                "Skipped or filtered: not available",
            ]
        )
    else:
        assert summary is not None
        lines.extend(
            [
                f"Inventory result: {summary['result']}",
                f"Completed test suites: {summary['suites']}",
                f"Runnable tests discovered in completed suites: {summary['discovered'] if summary['discovered'] is not None else 'not available'}",
                f"Executed: {summary['executed'] if summary['executed'] is not None else 'not available'}",
            ]
        )
        for key, label in [
            ("passed", "Passed"),
            ("failed", "Failed"),
            ("ignored", "Ignored"),
            ("measured", "Measured"),
            ("skipped", "Skipped or filtered"),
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
