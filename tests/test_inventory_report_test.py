#!/usr/bin/env python3
"""Regression tests for the CI test inventory's unavailable and partial states."""

from __future__ import annotations

import json
import importlib.util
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


def report(
    repo: Path,
    *,
    checkout: str = "success",
    rust: str = "success",
    cargo: str = "success",
    log: str = "",
    needs: dict | None = None,
) -> str:
    return inventory.make_report(
        repo=repo,
        commit="a" * 40,
        platform="Linux / Ubuntu 24.04",
        checkout_result=checkout,
        rust_setup_result=rust,
        cargo_test_result=cargo,
        needs_json=json.dumps(needs or {}),
        cargo_log=log,
    )


class InventoryReportTests(unittest.TestCase):
    def test_successful_test_discovery_reports_observed_counts(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            (repo / "Cargo.toml").touch()
            text = report(
                repo,
                log="test result: ok. 8 passed; 0 failed; 2 ignored; 1 measured; 3 filtered out; finished in 0.02s\n",
            )
        self.assertIn("Inventory result: complete", text)
        self.assertIn("Runnable tests discovered in completed suites: 14", text)
        self.assertIn("Executed: 8", text)
        self.assertIn("Ignored: 2", text)
        self.assertIn("Skipped or filtered: 3", text)

    def test_failed_checkout_reports_unavailable_and_no_zero_count(self) -> None:
        text = report(Path("/missing"), checkout="failure", cargo="skipped")
        self.assertIn("checkout did not succeed", text)
        self.assertIn("Runnable tests discovered: not available", text)
        self.assertNotIn("discovered: 0", text.lower())

    def test_missing_cargo_manifest_is_unavailable(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            text = report(Path(directory))
        self.assertIn("Cargo.toml is missing", text)
        self.assertIn("Passed: not available", text)

    def test_rust_compilation_failure_is_not_reported_as_zero_tests(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            (repo / "Cargo.toml").touch()
            text = report(repo, cargo="failure", log="error: could not compile `mailswiftsync` due to previous error\n")
        self.assertIn("failed during Rust compilation", text)
        self.assertIn("Runnable tests discovered in completed suites: not available", text)
        self.assertIn("Passed: not available", text)
        self.assertNotIn("discovered: 0", text.lower())

    def test_cancelled_prerequisite_is_visible_when_tests_do_not_run(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            (repo / "Cargo.toml").touch()
            text = report(
                repo,
                cargo="skipped",
                needs={"native-runtime-tests": {"result": "cancelled"}},
            )
        self.assertIn("native-runtime-tests: cancelled", text)
        self.assertIn("cargo test was skipped", text)
        self.assertIn("Runnable tests discovered: not available", text)

    def test_rust_setup_failure_does_not_claim_test_discovery(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            (repo / "Cargo.toml").touch()
            text = report(repo, rust="failure", cargo="skipped")
        self.assertIn("Rust toolchain setup did not succeed", text)
        self.assertIn("Runnable tests discovered: not available", text)

    def test_partial_test_failure_preserves_completed_suite_counts(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            (repo / "Cargo.toml").touch()
            text = report(
                repo,
                cargo="failure",
                log="test result: FAILED. 6 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s\n",
            )
        self.assertIn("partial; cargo test failed", text)
        self.assertIn("Executed: 7", text)
        self.assertIn("Failed: 1", text)

    def test_cli_generates_a_valid_summary_file(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            (repo / "Cargo.toml").touch()
            (repo / "cargo-test.log").write_text(
                "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
                encoding="utf-8",
            )
            output = repo / "dist" / "test-summary.md"
            completed = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPT),
                    "--repo",
                    str(repo),
                    "--output",
                    str(output),
                    "--commit",
                    "b" * 40,
                    "--platform",
                    "Linux / Ubuntu 24.04",
                    "--checkout-result",
                    "success",
                    "--rust-setup-result",
                    "success",
                    "--cargo-test-result",
                    "success",
                    "--needs-json",
                    '{"native-runtime-tests":{"result":"success"}}',
                ],
                check=False,
                capture_output=True,
                text=True,
            )
            self.assertEqual(completed.returncode, 0, completed.stderr)
            text = output.read_text(encoding="utf-8")
        self.assertIn(f"Commit: `{'b' * 40}`", text)
        self.assertIn("Platform: Linux / Ubuntu 24.04", text)
        self.assertIn("native-runtime-tests: success", text)
        self.assertIn("Runnable tests discovered in completed suites: 4", text)


if __name__ == "__main__":
    unittest.main()
