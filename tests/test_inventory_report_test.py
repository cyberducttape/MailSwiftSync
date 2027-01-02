#!/usr/bin/env python3
"""Regression tests for honest CI test inventory reporting."""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "test-inventory.py"
SPEC = importlib.util.spec_from_file_location("test_inventory_report", SCRIPT)
assert SPEC is not None and SPEC.loader is not None
inventory = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(inventory)


def report(repo: Path, *, checkout: str = "success", rust: str = "success",
           cargo: str = "success", log: str = "", needs: dict | None = None) -> str:
    return inventory.make_report(
        repo=repo, commit="a" * 40, platform="Linux / Ubuntu 24.04",
        checkout_result=checkout, rust_setup_result=rust,
        cargo_test_result=cargo, needs_json=json.dumps(needs or {}), cargo_log=log,
    )


def cargo_log(*summaries: str, end: bool = True) -> str:
    lines = [inventory.BEGIN_MARKER, *summaries]
    if end:
        lines.append(inventory.END_MARKER)
    return "\n".join(lines) + "\n"


class InventoryReportTests(unittest.TestCase):
    def repo(self) -> tempfile.TemporaryDirectory:
        tmp = tempfile.TemporaryDirectory()
        Path(tmp.name, "Cargo.toml").touch()
        return tmp

    def test_success_counts_measured_as_executed(self) -> None:
        with self.repo() as directory:
            text = report(Path(directory), log=cargo_log(
                "test result: ok. 8 passed; 0 failed; 2 ignored; 1 measured; 3 filtered out; finished in 0.02s"
            ))
        self.assertIn("Inventory result: complete", text)
        self.assertIn("Test cases in completed suite summaries: 14", text)
        self.assertIn("Executed: 9", text)
        self.assertIn("Ignored: 2", text)
        self.assertIn("Measured: 1", text)
        self.assertIn("Filtered: 3", text)
        self.assertNotIn("Runnable tests discovered", text)

    def test_failed_checkout_is_unavailable_not_zero(self) -> None:
        text = report(Path("/missing"), checkout="failure", cargo="skipped")
        self.assertIn("checkout did not succeed", text)
        self.assertIn("Test cases in completed suite summaries: not available", text)
        self.assertNotIn("Passed: 0", text)

    def test_missing_manifest_is_unavailable(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            text = report(Path(directory))
        self.assertIn("Cargo.toml is missing", text)
        self.assertIn("Passed: not available", text)

    def test_compile_failure_is_not_zero(self) -> None:
        with self.repo() as directory:
            text = report(Path(directory), cargo="failure", log=cargo_log(
                "error: could not compile `mailswiftsync` due to previous error", end=False
            ))
        self.assertIn("failed during Rust compilation", text)
        self.assertIn("Passed: not available", text)

    def test_cancelled_prerequisite_is_visible(self) -> None:
        with self.repo() as directory:
            text = report(Path(directory), cargo="skipped",
                          needs={"native-runtime-tests": {"result": "cancelled"}})
        self.assertIn("native-runtime-tests: cancelled", text)
        self.assertIn("cargo test was skipped", text)
        self.assertIn("Executed: not available", text)

    def test_toolchain_failure_is_unavailable(self) -> None:
        with self.repo() as directory:
            text = report(Path(directory), rust="failure", cargo="skipped")
        self.assertIn("Rust toolchain setup did not succeed", text)
        self.assertIn("Passed: not available", text)

    def test_failed_suite_and_partial_run_keep_actual_counts(self) -> None:
        with self.repo() as directory:
            text = report(Path(directory), cargo="failure", log=cargo_log(
                "test result: FAILED. 6 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s"
            ))
        self.assertIn("partial; cargo test failed", text)
        self.assertIn("Executed: 7", text)
        self.assertIn("Failed: 1", text)

    def test_multiple_suites_sum_measured_filtered_and_ignored(self) -> None:
        with self.repo() as directory:
            text = report(Path(directory), log=cargo_log(
                "test result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s",
                "test result: ok. 3 passed; 0 failed; 0 ignored; 1 measured; 2 filtered out; finished in 0.01s",
            ))
        self.assertIn("Completed test suites: 2", text)
        self.assertIn("Executed: 6", text)
        self.assertIn("Test cases in completed suite summaries: 9", text)

    def test_repeated_invocations_are_ambiguous_not_double_counted(self) -> None:
        summary = "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s"
        with self.repo() as directory:
            text = report(Path(directory), log=cargo_log(summary) + cargo_log(summary))
        self.assertIn("ambiguous Cargo invocations", text)
        self.assertIn("Executed: not available", text)

    def test_failure_after_suite_summary_is_partial(self) -> None:
        with self.repo() as directory:
            text = report(Path(directory), cargo="failure", log=cargo_log(
                "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s",
                end=False,
            ))
        self.assertIn("partial; cargo test failed", text)
        self.assertIn("Executed: 4", text)

    def test_unmarked_or_arbitrary_stdout_cannot_form_inventory(self) -> None:
        with self.repo() as directory:
            text = report(Path(directory), log=(
                "noise test result: ok. 999 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0s\n"
            ))
        self.assertIn("missing Cargo invocation marker", text)
        self.assertIn("Passed: not available", text)

    def test_malformed_prerequisite_data_is_reported_unavailable(self) -> None:
        text = inventory.make_report(
            repo=Path("/missing"), commit="c" * 40, platform="Linux",
            checkout_result="failure", rust_setup_result="skipped",
            cargo_test_result="skipped", needs_json="{bad", cargo_log="",
        )
        self.assertIn("prerequisite results: unavailable (invalid workflow data)", text)

    def test_cli_writes_commit_platform_and_valid_summary(self) -> None:
        with self.repo() as directory:
            repo = Path(directory)
            (repo / "cargo-test.log").write_text(cargo_log(
                "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s"
            ), encoding="utf-8")
            output = repo / "dist" / "test-summary.md"
            completed = subprocess.run([
                sys.executable, str(SCRIPT), "--repo", str(repo), "--output", str(output),
                "--commit", "b" * 40, "--platform", "Linux / Ubuntu 24.04",
                "--checkout-result", "success", "--rust-setup-result", "success",
                "--cargo-test-result", "success", "--needs-json",
                '{"native-runtime-tests":{"result":"success"}}',
            ], check=False, capture_output=True, text=True)
            self.assertEqual(completed.returncode, 0, completed.stderr)
            text = output.read_text(encoding="utf-8")
        self.assertIn(f"Commit: `{'b' * 40}`", text)
        self.assertIn("Platform: Linux / Ubuntu 24.04", text)
        self.assertIn("native-runtime-tests: success", text)
        self.assertIn("Test cases in completed suite summaries: 4", text)


if __name__ == "__main__":
    unittest.main()
