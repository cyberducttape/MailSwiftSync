.DEFAULT_GOAL := check
.SHELLFLAGS := -eu -o pipefail -c

.PHONY: check format capability-check documentation-check shell-check script-check evidence-check compatibility clippy release-check-build fuzz-check test build integration audit release-check

# Fast local formatting, documentation, script, and static-analysis checks.
# CI additionally runs platform builds, container integrations, and audits.
check: format capability-check documentation-check shell-check script-check evidence-check compatibility clippy release-check-build fuzz-check

format:
	cargo fmt --check

capability-check:
	python3 scripts/verify-capability-claims.py

documentation-check:
	python3 tests/verify_capability_claims_test.py
	python3 scripts/verify-markdown-links.py .
	python3 scripts/verify-ui-localization.py

shell-check:
	shellcheck scripts/*.sh
	bash -n scripts/*.sh

script-check:
	bash tests/release-channel.sh
	python3 tests/release_bundle_layout_test.py
	python3 tests/provider_integration_harness_test.py
	python3 tests/docker_memory_test.py
	python3 tests/process_memory_sampler_test.py
	python3 tests/check_critical_coverage_test.py
	python3 tests/scale_maildir_test.py
	python3 tests/scale_docker_wait_test.py
	python3 tests/release_download_guide_test.py
	python3 tests/archive_validation_test.py
	python3 tests/container_image_scan_test.py
	python3 tests/verification_benchmark_test.py

evidence-check:
	python3 tests/provider_evidence_generator_test.py
	python3 tests/provider_evidence_schema_test.py
	python3 tests/provider_qualification_pack_test.py
	python3 tests/provider_proof_signature_test.py
	python3 tests/verify_evidence_gate_test.py

compatibility:
	scripts/verify-compatibility-matrix.sh --release-preview docs/compatibility-matrix.md

clippy:
	cargo clippy --locked --all-targets --all-features -- -D warnings

# Release builds drop `cfg(debug_assertions)` items that debug and test
# builds keep; type-check the release configuration as CI's builds do.
release-check-build:
	cargo check --locked --release --all-features --bin mailswiftsync

# Fuzz targets include library sources by path; a renamed type breaks them
# without breaking the main crate, so compile them as CI does.
fuzz-check:
	cargo check --locked --manifest-path fuzz/Cargo.toml --bins

test:
	cargo test --locked --all-targets --all-features

build:
	cargo build --locked --release --all-features

integration:
	scripts/imap-integration-smoke.sh

audit:
	cargo audit
	cargo audit --file fuzz/Cargo.lock

# Local release-quality gate. CI additionally performs platform builds,
# signing, SBOM generation, provenance, and packaged-container checks.
release-check: check test build audit
