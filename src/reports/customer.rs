use crate::branding::OperatorBranding;
use crate::{
    core,
    reports::integrity::{evidence_coverage_fields, evidence_digest, write_streamed_proof},
};
use std::collections::BTreeSet;
use std::path::Path;

fn verification_consistency(folders: &[core::TransferPassFolder]) -> serde_json::Value {
    let side_interval = |side| {
        let side_folders = folders
            .iter()
            .filter(|folder| folder.side == side)
            .collect::<Vec<_>>();
        if side_folders.is_empty()
            || side_folders.iter().any(|folder| {
                !folder.complete
                    || folder.scan_started_at.is_none()
                    || folder.scan_completed_at.is_none()
            })
        {
            return serde_json::Value::Null;
        }
        let start = side_folders
            .iter()
            .filter_map(|folder| folder.scan_started_at.as_deref())
            .min();
        let end = side_folders
            .iter()
            .filter_map(|folder| folder.scan_completed_at.as_deref())
            .max();
        serde_json::json!({"started_at": start, "completed_at": end})
    };
    let source = side_interval(core::PassSide::Source);
    let destination = side_interval(core::PassSide::Destination);
    let both_complete = !source.is_null() && !destination.is_null();
    let source_folders = folders
        .iter()
        .filter(|folder| folder.side == core::PassSide::Source)
        .collect::<Vec<_>>();
    let source_revalidation_complete = !source_folders.is_empty()
        && source_folders.iter().all(|folder| {
            folder.complete
                && folder
                    .source_revalidated_at
                    .as_deref()
                    .is_some_and(|timestamp| !timestamp.is_empty())
        });
    let revalidation_started = source_folders
        .iter()
        .filter_map(|folder| folder.source_revalidated_at.as_deref())
        .min();
    let revalidation_completed = source_folders
        .iter()
        .filter_map(|folder| folder.source_revalidated_at.as_deref())
        .max();
    let destination_folders = folders
        .iter()
        .filter(|folder| folder.side == core::PassSide::Destination)
        .collect::<Vec<_>>();
    let destination_revalidation_complete = !destination_folders.is_empty()
        && destination_folders.iter().all(|folder| {
            folder.complete
                && folder
                    .destination_revalidated_at
                    .as_deref()
                    .is_some_and(|timestamp| !timestamp.is_empty())
        });
    let destination_revalidation_started = destination_folders
        .iter()
        .filter_map(|folder| folder.destination_revalidated_at.as_deref())
        .min();
    let destination_revalidation_completed = destination_folders
        .iter()
        .filter_map(|folder| folder.destination_revalidated_at.as_deref())
        .max();
    serde_json::json!({
        "snapshot_model": "independent_endpoint_scans_with_sequential_post_scan_cursor_revalidation_not_atomic",
        "source_scan": source,
        "destination_scan": destination,
        "source_revalidation_after_destination": if source_revalidation_complete {
            serde_json::json!({"status": "completed_unchanged", "started_at": revalidation_started, "completed_at": revalidation_completed})
        } else {
            serde_json::json!({"status": "not_performed", "started_at": serde_json::Value::Null, "completed_at": serde_json::Value::Null})
        },
        "destination_revalidation_after_source": if destination_revalidation_complete {
            serde_json::json!({"status": "completed_unchanged", "started_at": destination_revalidation_started, "completed_at": destination_revalidation_completed})
        } else {
            serde_json::json!({"status": "not_performed", "started_at": serde_json::Value::Null, "completed_at": serde_json::Value::Null})
        },
        "source_change_status": if !both_complete { "unknown_incomplete_scan" } else if source_revalidation_complete { "unchanged_at_revalidation" } else { "not_revalidated" },
        "destination_change_status": if !both_complete { "unknown_incomplete_scan" } else if destination_revalidation_complete { "unchanged_at_revalidation" } else { "not_revalidated" },
        "limitation": "Sequential post-scan endpoint checks are not a synchronized or atomic cross-server snapshot and do not prove continued quiescence."
    })
}

fn run_verification_consistency(
    run: &core::ReportRunSnapshot,
) -> (serde_json::Value, serde_json::Value) {
    if !run.verification_folders.is_empty() {
        return (
            verification_consistency(&run.verification_folders),
            serde_json::json!({"kind": "standalone_verification_run"}),
        );
    }
    if let Some(pass) = run
        .transfer_passes
        .iter()
        .rev()
        .find(|pass| pass.verified_at.is_some() && !pass.folders.is_empty())
    {
        return (
            verification_consistency(&pass.folders),
            serde_json::json!({
                "kind": "transfer_attempt",
                "attempt": pass.attempt,
                "verified_at": pass.verified_at,
            }),
        );
    }
    (
        verification_consistency(&[]),
        serde_json::json!({"kind": "not_recorded"}),
    )
}

fn proof_tier(evidence: &core::MailboxEvidence) -> &'static str {
    match evidence.verification_method() {
        core::VerificationMethod::AggregateEngine | core::VerificationMethod::NativeDovecot => {
            "aggregate"
        }
        core::VerificationMethod::MetadataReconciliation => "metadata",
        core::VerificationMethod::BodyHash => "content_within_configured_bounds",
    }
}

fn assurance_steps(
    transfer_completed: bool,
    evidence: Option<&core::MailboxEvidence>,
) -> serde_json::Value {
    let metadata_verified = evidence.is_some_and(|value| {
        matches!(
            value.verification_method(),
            core::VerificationMethod::MetadataReconciliation | core::VerificationMethod::BodyHash
        ) && value.is_exact_match()
    });
    let content_verified = evidence.is_some_and(|value| {
        value.verification_method() == core::VerificationMethod::BodyHash
            && value.verification_outcome() == core::VerificationOutcome::ExactBodyMatch
            && value.is_exact_match()
    });
    serde_json::json!({
        "transfer": if transfer_completed { "completed" } else { "not_complete" },
        "metadata": if metadata_verified { "verified" } else { "not_verified" },
        "content": if content_verified { "verified_within_configured_bounds" } else { "not_verified" },
        "cutover_acceptance": "not_established",
        "cutover_acceptance_reason": "requires_project_cutover_workflow_and_explicit_operator_or_customer_approval"
    })
}

fn execution_executable_sha256(plan_snapshot: &str) -> Option<String> {
    let snapshot: toml::Value = toml::from_str(plan_snapshot).ok()?;
    let identity = snapshot
        .get("profile")?
        .get("execution_executable_sha256")?
        .as_str()?;
    let digest = identity.strip_prefix("sha256:")?;
    (digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| digest.to_ascii_lowercase())
}

fn execution_profile(plan_snapshot: &str) -> &'static str {
    let value = toml::from_str::<toml::Value>(plan_snapshot)
        .ok()
        .and_then(|snapshot| {
            snapshot
                .get("profile")?
                .get("execution_profile")?
                .as_str()
                .map(str::to_owned)
        });
    match value.as_deref() {
        Some(value) if value.eq_ignore_ascii_case("hardened") => "hardened",
        Some(value) if value.eq_ignore_ascii_case("compatibility") => "compatibility",
        _ => "unknown",
    }
}

fn engine_identity(engine: &str, version: Option<&str>) -> String {
    let engine = engine.trim();
    let engine_name = if engine.to_ascii_lowercase().starts_with("imapsync") {
        "imapsync"
    } else if engine.to_ascii_lowercase().starts_with("dovecot") {
        "Dovecot native"
    } else if engine.is_empty() {
        "unknown engine"
    } else {
        engine
    };
    let version = version
        .map(str::trim)
        .filter(|version| !version.is_empty() && !version.eq_ignore_ascii_case("unknown"));
    match version {
        Some(version)
            if version
                .to_ascii_lowercase()
                .starts_with(&engine_name.to_ascii_lowercase()) =>
        {
            version.to_owned()
        }
        Some(version) => format!("{engine_name} {version}"),
        None => engine_name.to_owned(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderIdentity {
    pub(crate) source_provider: String,
    pub(crate) destination_provider: String,
    pub(crate) source_auth_method: String,
    pub(crate) destination_auth_method: String,
    pub(crate) fixture_id: String,
    pub(crate) scenario_ids: Vec<String>,
}

/// Write customer-safe evidence for one durable project. This function has no
/// application/controller state and performs only the read needed to build
/// the artifact plus the atomic output write.
pub(crate) fn export_from_store(
    store: &core::StateStore,
    project_id: &str,
    path: &Path,
    branding: &OperatorBranding,
) -> Result<(), String> {
    export_from_store_with_options_and_identity(store, project_id, path, false, branding, None)
}

#[cfg(test)]
pub(crate) fn export_from_store_with_options(
    store: &core::StateStore,
    project_id: &str,
    path: &Path,
    allow_incomplete: bool,
    branding: &OperatorBranding,
) -> Result<(), String> {
    export_from_store_with_options_and_identity(
        store,
        project_id,
        path,
        allow_incomplete,
        branding,
        None,
    )
}

pub(crate) fn export_from_store_with_options_and_identity(
    store: &core::StateStore,
    project_id: &str,
    path: &Path,
    allow_incomplete: bool,
    branding: &OperatorBranding,
    provider_identity: Option<&ProviderIdentity>,
) -> Result<(), String> {
    let reader = store
        .project_export_reader(project_id)
        .map_err(|e| e.to_string())?
        .ok_or("The durable migration project no longer exists.")?;
    // One aggregate pass; the proof's mailbox and run arrays are then
    // streamed again from the same pinned snapshot.
    let summary = ExportSummary::collect(&reader)?;
    if !allow_incomplete {
        summary.ensure_exportable(reader.project().phase, reader.has_active_runs())?;
    } else if summary.total_mailboxes == 0 {
        return Err("The project has no mailbox jobs to report.".into());
    }
    let durably_complete = summary.is_durably_complete(&reader);
    let total_mailboxes = summary.total_mailboxes;
    let mut message_counts = serde_json::json!({
        "source": summary.messages.source,
        "destination": summary.messages.destination,
        "missing": summary.messages.missing,
        "extra": summary.messages.extra,
        "modified": summary.messages.modified,
        "unmatched": summary.messages.unmatched,
        "failed": summary.messages.failed,
    });
    if summary.unmatched_count_unknown {
        message_counts["unmatched"] = serde_json::Value::Null;
    }
    let only = |set: BTreeSet<String>| (set.len() == 1).then(|| set.into_iter().next().unwrap());
    let plan_sha256 = only(summary.plan_hashes);
    let engine = only(summary.engine_identities);
    let engine_sha256 = only(summary.engine_hashes);
    let verification_level = (summary.verification_levels.len() == 1)
        .then(|| summary.verification_levels.into_iter().next().unwrap());
    let mailboxes_transferred = summary.mailboxes_transferred;
    let mailboxes_with_durable_accepted_result = summary.mailboxes_with_durable_accepted_result;
    let project = reader.project().clone();
    // Each mailbox and run entry is generated on demand and serialized
    // immediately; the proof is never materialized as one JSON tree.
    let mailbox_entry =
        |mailbox: &core::ReportMailboxSnapshot| -> Result<serde_json::Value, String> {
            let job = &mailbox.job;
            let evidence = match &mailbox.evidence {
                Some((run_id, value, plan_snapshot)) => {
                    let plan_snapshot = plan_snapshot
                        .as_deref()
                        .ok_or("The customer proof refers to a missing evidence run.")?;
                    let mut evidence = serde_json::json!({
                        "run_id": run_id,
                        "migration_plan_sha256": crate::plan_identity::snapshot_sha256(plan_snapshot),
                        "engine_binary_sha256": execution_executable_sha256(plan_snapshot),
                        "execution_profile": execution_profile(plan_snapshot),
                        "scope": value.evidence_scope().label(),
                        "verification_method": value.verification_method().as_str(),
                        "verification_outcome": value.verification_outcome().as_str(),
                        "verification_outcome_label": value.verification_outcome_label(),
                        "assurance_status": assurance_status(value),
                        "proof_tier": proof_tier(value),
                        "proof_result": assurance_status(value),
                        "cutover_readiness": "not_established",
                        "cutover_readiness_reason": "source_quiescence_is_operator_attested_and_not_machine_verified",
                        "verification_level": value.verification_level(),
                        "evidence_level": value.evidence_level(),
                        "reason": value.verification_reason(),
                        "evidence_digest": evidence_digest(run_id, plan_snapshot, value),
                        "source_folders": value.source_folders,
                        "destination_folders": value.destination_folders,
                        "source_messages": value.source_messages,
                        "destination_messages": value.destination_messages,
                        "source_bytes": value.source_bytes,
                        "destination_bytes": value.destination_bytes,
                        "unmatched_messages": value.unresolved_count(),
                        "unresolved_count": value.unresolved_count(),
                        "missing_count": value.missing_count(),
                        "extra_count": value.extra_count(),
                        "modified_count": value.modified_count(),
                        "probable_count": value.probable_count(),
                        "metadata_matched_count": value.metadata_matched_count(),
                        "failed_messages": value.failed_messages,
                        "missing_messages": value.missing_messages,
                        "extra_messages": value.extra_messages,
                        "modified_messages": value.modified_messages,
                    });
                    let coverage = evidence_coverage_fields(value);
                    let fields = evidence.as_object_mut().expect("evidence is a JSON object");
                    fields.extend(coverage);
                    // Version 3 uses the scope-qualified `assurance_status`;
                    // the generic workflow label is ambiguous in this artifact.
                    fields.remove("verification_status");
                    Some(evidence)
                }
                None => None,
            };
            Ok(serde_json::json!({
                "job_id": job.id,
                "source_mailbox": job.source_mailbox,
                "destination_mailbox": job.destination_mailbox,
                "state": job.state,
                "assurance_steps": assurance_steps(
                    matches!(job.state.as_str(), "completed" | "verified" | "verified_with_exceptions" | "delta_required" | "verification_difference"),
                    mailbox.evidence.as_ref().map(|(_, value, _)| value),
                ),
                "verification_acceptance": mailbox.acceptance.as_ref().map(|value| serde_json::json!({
                    "run_id": value.run_id,
                    "operator": value.operator,
                    "reason": value.reason,
                    "accepted_at": value.accepted_at,
                })),
                "evidence": evidence,
            }))
        };
    let run_entry = |run: &core::ReportRunSnapshot| -> serde_json::Value {
        let value = &run.run;
        let (consistency, observation_source) = run_verification_consistency(run);
        serde_json::json!({
            "run_id": value.id,
            "project_id": project.id.clone(),
            "job_id": value.job_id,
            "engine": value.engine,
            "execution_profile": execution_profile(&value.plan_snapshot),
            "engine_version": run.engine_version,
            "phase_at_start": value.phase_at_start,
            "status": value.status,
            "failure_code": value.failure_code,
            "started_at": value.started_at,
            "finished_at": value.finished_at,
            "diagnostic_stream_complete": run.diagnostic_lines_dropped.map(|count| count == 0),
            "dropped_presentation_lines": run.diagnostic_lines_dropped,
            "transfer_attempt_count": run.transfer_attempt_count,
            "unfinished_transfer_attempt_count": run.unfinished_transfer_attempt_count,
            "verification_consistency": consistency,
            "verification_observation_source": observation_source,
        })
    };
    let serde_json::Value::Object(fields) = serde_json::json!({
        "format": "mailswiftsync-customer-proof",
        "format_version": 8,
        "application_version": env!("CARGO_PKG_VERSION"),
        "artifact_role": "customer_evidence",
        "migration_id": project.id.clone(),
        "customer": project.name.clone(),
        "engine": engine,
        "engine_sha256": engine_sha256,
        "plan_sha256": plan_sha256,
        "source_provider": provider_identity.map(|identity| identity.source_provider.clone()),
        "destination_provider": provider_identity
            .map(|identity| identity.destination_provider.clone()),
        "certificate_summary": {
            "mailboxes_planned": total_mailboxes,
            "mailboxes_transferred": mailboxes_transferred,
            "mailboxes_with_durable_accepted_result": mailboxes_with_durable_accepted_result,
            "source_messages": message_counts["source"],
            "destination_messages": message_counts["destination"],
            "missing": message_counts["missing"],
            "extra": message_counts["extra"],
            "modified": message_counts["modified"],
            "verification_level": verification_level,
        },
        "completion_claim": {
            "status": if durably_complete { "durably_complete" } else { "incomplete" },
            "durable_project_phase": format!("{:?}", project.phase),
            "independent_certificate": false,
            "note": if durably_complete {
                "This artifact records the completed state of the MailSwiftSync durable ledger at export time. Digest or signature validation proves artifact integrity or signer authenticity; it does not independently certify message-level completion."
            } else {
                "This is an explicitly requested incomplete progress artifact. It is not a completion certificate; digest or signature validation proves artifact integrity or signer authenticity only."
            }
        },
        "cutover_readiness": {
            "status": "not_established",
            "reason": "Source and destination folder cursors are revalidated sequentially after their scans, but source quiescence remains an operator attestation and the endpoint observations are not an atomic global snapshot.",
            "requirement": "Maintain the approved source-quiescence barrier through final delta and verification; automated cross-provider atomic snapshot semantics remain unsupported."
        },
        "verification_summary": {
            "mailboxes_total": total_mailboxes,
            "mailboxes_by_assurance": {
                "aggregate_match": summary.assurance.aggregate_match,
                "metadata_match": summary.assurance.metadata_match,
                "bounded_content_match": summary.assurance.bounded_content_match,
                "engine_confirmed": summary.assurance.engine_confirmed,
                "with_exceptions": summary.assurance.with_exceptions,
                "incomplete": summary.assurance.incomplete,
                "not_checked": summary.assurance.not_checked,
            },
            "messages": message_counts,
        },
        "project": {
            "project_id": project.id,
            "name": project.name,
            "phase": format!("{:?}", project.phase),
        },
        "provider_identity": provider_identity.map(|identity| serde_json::json!({
            "source_provider": identity.source_provider.clone(),
            "destination_provider": identity.destination_provider.clone(),
            "source_auth_method": identity.source_auth_method.clone(),
            "destination_auth_method": identity.destination_auth_method.clone(),
            "fixture_id": identity.fixture_id.clone(),
            "scenario_ids": identity.scenario_ids.clone(),
        })),
        "issued_by": if branding.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::json!({
                "name": branding.name.trim(),
                "contact": branding.contact.trim(),
            })
        },
        "note": "This customer proof contains no passwords, credential references, endpoints, plan snapshots, executable paths, or diagnostic details. Aggregate and engine-confirmed evidence are not independent message-level reconciliation. Verify the proof digest, and add an Ed25519 signature before treating it as an authenticated artifact."
    }) else {
        unreachable!("a JSON object literal is an object")
    };
    write_streamed_proof(
        path,
        fields,
        &[
            ("mailboxes", &|emit| {
                reader.for_each_mailbox(|mailbox| emit(mailbox_entry(&mailbox)?))
            }),
            ("runs", &|emit| {
                reader.for_each_run(|run| emit(run_entry(&run)))
            }),
        ],
    )
}

#[derive(Default)]
struct MessageTotals {
    source: u64,
    destination: u64,
    missing: u64,
    extra: u64,
    modified: u64,
    unmatched: u64,
    failed: u64,
}

/// Everything the proof header needs, accumulated in one streamed pass.
#[derive(Default)]
struct ExportSummary {
    total_mailboxes: usize,
    mailboxes_transferred: usize,
    mailboxes_with_durable_accepted_result: usize,
    assurance: AssuranceCounts,
    messages: MessageTotals,
    unmatched_count_unknown: bool,
    plan_hashes: BTreeSet<String>,
    engine_hashes: BTreeSet<String>,
    engine_identities: BTreeSet<String>,
    verification_levels: BTreeSet<&'static str>,
    /// The first mailbox that blocks a completion claim, with the reason.
    first_blocker: Option<(String, &'static str)>,
}

#[derive(Default)]
struct AssuranceCounts {
    aggregate_match: usize,
    metadata_match: usize,
    bounded_content_match: usize,
    engine_confirmed: usize,
    with_exceptions: usize,
    incomplete: usize,
    not_checked: usize,
}

impl AssuranceCounts {
    fn record(&mut self, evidence: Option<&core::MailboxEvidence>) {
        let Some(evidence) = evidence else {
            self.not_checked += 1;
            return;
        };
        if !evidence.is_exact_match() {
            match evidence.verification_outcome() {
                core::VerificationOutcome::ExactBodyMatch
                | core::VerificationOutcome::ExactMetadataMatch
                | core::VerificationOutcome::Missing
                | core::VerificationOutcome::Changed
                | core::VerificationOutcome::Unexpected
                | core::VerificationOutcome::FlagsChanged => self.with_exceptions += 1,
                core::VerificationOutcome::ProbableMatch
                | core::VerificationOutcome::Ambiguous
                | core::VerificationOutcome::Incomplete
                | core::VerificationOutcome::Failed => self.incomplete += 1,
            }
            return;
        }
        match evidence.verification_method() {
            core::VerificationMethod::MetadataReconciliation => self.metadata_match += 1,
            core::VerificationMethod::BodyHash => self.bounded_content_match += 1,
            core::VerificationMethod::AggregateEngine | core::VerificationMethod::NativeDovecot
                if evidence.authoritative =>
            {
                self.engine_confirmed += 1
            }
            core::VerificationMethod::AggregateEngine | core::VerificationMethod::NativeDovecot => {
                self.aggregate_match += 1
            }
        }
    }
}

fn assurance_status(evidence: &core::MailboxEvidence) -> &'static str {
    if !evidence.is_exact_match() {
        return match evidence.verification_outcome() {
            core::VerificationOutcome::ExactBodyMatch
            | core::VerificationOutcome::ExactMetadataMatch
            | core::VerificationOutcome::Missing
            | core::VerificationOutcome::Changed
            | core::VerificationOutcome::Unexpected
            | core::VerificationOutcome::FlagsChanged => "with_exceptions",
            core::VerificationOutcome::ProbableMatch
            | core::VerificationOutcome::Ambiguous
            | core::VerificationOutcome::Incomplete
            | core::VerificationOutcome::Failed => "incomplete",
        };
    }
    match evidence.verification_method() {
        core::VerificationMethod::MetadataReconciliation => "metadata_match",
        core::VerificationMethod::BodyHash => "bounded_content_match",
        core::VerificationMethod::AggregateEngine | core::VerificationMethod::NativeDovecot
            if evidence.authoritative =>
        {
            "engine_confirmed"
        }
        core::VerificationMethod::AggregateEngine | core::VerificationMethod::NativeDovecot => {
            "aggregate_match"
        }
    }
}

impl ExportSummary {
    fn collect(reader: &core::ProjectExportReader<'_>) -> Result<Self, String> {
        let mut summary = Self::default();
        reader.for_each_mailbox(|mailbox| {
            summary.add_mailbox(&mailbox);
            Ok(())
        })?;
        reader.for_each_run(|run| {
            // Independent reverification is a Rust-side audit, not another
            // transfer engine. Keep it in the run history, but don't let it
            // erase the top-level identity of the engine that moved mail.
            if run.run.engine == "imap-verification" {
                return Ok(());
            }
            summary.engine_identities.insert(engine_identity(
                &run.run.engine,
                run.engine_version.as_deref(),
            ));
            Ok(())
        })?;
        Ok(summary)
    }

    fn add_mailbox(&mut self, mailbox: &core::ReportMailboxSnapshot) {
        self.total_mailboxes += 1;
        let state = mailbox.job.state.as_str();
        if matches!(
            state,
            "completed"
                | "verified"
                | "verified_with_exceptions"
                | "delta_required"
                | "verification_difference"
        ) {
            self.mailboxes_transferred += 1;
        }
        let accepted_exception =
            state == "verified_with_exceptions" && mailbox.acceptance.is_some();
        if state == "verified" || accepted_exception {
            self.mailboxes_with_durable_accepted_result += 1;
        }
        if self.first_blocker.is_none() {
            if state == "verified_with_exceptions" && mailbox.acceptance.is_none() {
                self.first_blocker = Some((
                    mailbox.job.id.clone(),
                    "does not have a durable operator acceptance for its verification exceptions",
                ));
            } else if !matches!(state, "verified" | "verified_with_exceptions")
                || mailbox.evidence.is_none()
            {
                self.first_blocker = Some((
                    mailbox.job.id.clone(),
                    "does not have a verified durable result",
                ));
            }
        }
        let Some((_, value, plan)) = &mailbox.evidence else {
            self.assurance.record(None);
            return;
        };
        self.assurance.record(Some(value));
        match value.unresolved_count() {
            Some(count) => self.messages.unmatched = self.messages.unmatched.saturating_add(count),
            None => self.unmatched_count_unknown = true,
        }
        let totals = &mut self.messages;
        totals.source = totals.source.saturating_add(value.source_messages);
        totals.destination = totals
            .destination
            .saturating_add(value.destination_messages);
        totals.missing = totals.missing.saturating_add(value.missing_messages);
        totals.extra = totals.extra.saturating_add(value.extra_messages);
        totals.modified = totals.modified.saturating_add(value.modified_messages);
        totals.failed = totals.failed.saturating_add(value.failed_messages);
        self.verification_levels
            .insert(match value.verification_method {
                core::VerificationMethod::MetadataReconciliation => {
                    "Level 2 — Per-message metadata reconciliation"
                }
                core::VerificationMethod::BodyHash => "Level 3 — Bounded content fingerprints",
                core::VerificationMethod::AggregateEngine
                | core::VerificationMethod::NativeDovecot => "Level 1 — Aggregate evidence",
            });
        if let Some(plan) = plan.as_deref() {
            self.plan_hashes
                .insert(crate::plan_identity::snapshot_sha256(plan));
            if let Some(hash) = execution_executable_sha256(plan) {
                self.engine_hashes.insert(hash);
            }
        }
    }

    /// Customer proof is a deliverable for a durably completed migration, not
    /// a progress snapshot. Keep this gate next to the report builder so both
    /// the GUI and the read-only CLI enforce the same completion contract.
    fn ensure_exportable(&self, phase: core::Phase, has_active_runs: bool) -> Result<(), String> {
        if phase != core::Phase::Complete {
            return Err(
                "Customer proof is available only after the project reaches durable Complete state; use the CLI --allow-incomplete flag only for an explicitly labeled progress artifact."
                    .into(),
            );
        }
        if self.total_mailboxes == 0 {
            return Err("Customer proof is blocked: the project has no mailbox results.".into());
        }
        if let Some((job_id, reason)) = &self.first_blocker {
            return Err(format!(
                "Customer proof is blocked: mailbox {job_id} {reason}."
            ));
        }
        if has_active_runs {
            return Err("Customer proof is blocked while migration work is still running.".into());
        }
        Ok(())
    }

    fn is_durably_complete(&self, reader: &core::ProjectExportReader<'_>) -> bool {
        reader.project().phase == core::Phase::Complete
            && self.total_mailboxes > 0
            && self.first_blocker.is_none()
            && !reader.has_active_runs()
    }
}

/// The completion gate applied to an in-memory snapshot, for tests that build
/// one directly.
#[cfg(test)]
fn ensure_exportable(snapshot: &core::ProjectReportSnapshot) -> Result<(), String> {
    let mut summary = ExportSummary::default();
    for mailbox in &snapshot.mailboxes {
        summary.add_mailbox(mailbox);
    }
    summary.ensure_exportable(snapshot.project.phase, snapshot.has_active_runs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::KeyPair;

    #[test]
    fn customer_proof_consistency_reports_scan_intervals_without_claiming_snapshot() {
        let folder = |side, start: &str, end: &str| core::TransferPassFolder {
            side,
            folder_digest: "a".repeat(64),
            uidvalidity: 1,
            uidnext: 2,
            exists: 1,
            verified_through_uid: 1,
            staged_messages: 1,
            complete: true,
            scan_started_at: Some(start.to_owned()),
            scan_completed_at: Some(end.to_owned()),
            source_revalidated_at: None,
            destination_revalidated_at: None,
        };
        let consistency = verification_consistency(&[
            folder(
                core::PassSide::Source,
                "2026-10-14T10:00:00.000Z",
                "2026-10-14T10:01:00.000Z",
            ),
            folder(
                core::PassSide::Destination,
                "2026-10-14T10:02:00.000Z",
                "2026-10-14T10:03:00.000Z",
            ),
        ]);
        assert_eq!(
            consistency["snapshot_model"],
            "independent_endpoint_scans_with_sequential_post_scan_cursor_revalidation_not_atomic"
        );
        assert_eq!(
            consistency["source_scan"]["started_at"],
            "2026-10-14T10:00:00.000Z"
        );
        assert_eq!(
            consistency["destination_scan"]["completed_at"],
            "2026-10-14T10:03:00.000Z"
        );
        assert_eq!(
            consistency["source_revalidation_after_destination"]["status"],
            "not_performed"
        );
        assert_eq!(consistency["source_change_status"], "not_revalidated");
        assert_eq!(consistency["destination_change_status"], "not_revalidated");

        let mut revalidated_source = folder(
            core::PassSide::Source,
            "2026-10-14T10:00:00.000Z",
            "2026-10-14T10:01:00.000Z",
        );
        revalidated_source.source_revalidated_at = Some("2026-10-14T10:04:00.000Z".to_owned());
        let revalidated = verification_consistency(&[
            revalidated_source.clone(),
            folder(
                core::PassSide::Destination,
                "2026-10-14T10:02:00.000Z",
                "2026-10-14T10:03:00.000Z",
            ),
        ]);
        assert_eq!(
            revalidated["source_revalidation_after_destination"]["status"],
            "completed_unchanged"
        );
        assert_eq!(
            revalidated["source_revalidation_after_destination"]["completed_at"],
            "2026-10-14T10:04:00.000Z"
        );
        assert_eq!(
            revalidated["source_change_status"],
            "unchanged_at_revalidation"
        );
        assert_eq!(revalidated["destination_change_status"], "not_revalidated");

        let mut revalidated_destination = folder(
            core::PassSide::Destination,
            "2026-10-14T10:02:00.000Z",
            "2026-10-14T10:03:00.000Z",
        );
        revalidated_destination.destination_revalidated_at =
            Some("2026-10-14T10:05:00.000Z".to_owned());
        let both_revalidated =
            verification_consistency(&[revalidated_source, revalidated_destination]);
        assert_eq!(
            both_revalidated["destination_revalidation_after_source"]["status"],
            "completed_unchanged"
        );
        assert_eq!(
            both_revalidated["destination_change_status"],
            "unchanged_at_revalidation"
        );

        let mut incomplete_source = folder(
            core::PassSide::Source,
            "2026-10-14T10:00:00.000Z",
            "2026-10-14T10:01:00.000Z",
        );
        incomplete_source.complete = false;
        let partial = verification_consistency(&[
            incomplete_source,
            folder(
                core::PassSide::Destination,
                "2026-10-14T10:02:00.000Z",
                "2026-10-14T10:03:00.000Z",
            ),
        ]);
        assert_eq!(partial["source_scan"], serde_json::Value::Null);
        assert_eq!(partial["source_change_status"], "unknown_incomplete_scan");
    }

    #[test]
    fn customer_proof_uses_transfer_verification_cursors_for_live_run_consistency() {
        let mut source = core::TransferPassFolder {
            side: core::PassSide::Source,
            folder_digest: "a".repeat(64),
            uidvalidity: 7,
            uidnext: 18,
            exists: 17,
            verified_through_uid: 17,
            staged_messages: 17,
            complete: true,
            scan_started_at: Some("2026-10-17T01:00:00.000Z".into()),
            scan_completed_at: Some("2026-10-17T01:01:00.000Z".into()),
            source_revalidated_at: Some("2026-10-17T01:04:00.000Z".into()),
            destination_revalidated_at: None,
        };
        let mut destination = source.clone();
        destination.side = core::PassSide::Destination;
        destination.scan_started_at = Some("2026-10-17T01:02:00.000Z".into());
        destination.scan_completed_at = Some("2026-10-17T01:03:00.000Z".into());
        destination.source_revalidated_at = None;
        destination.destination_revalidated_at = Some("2026-10-17T01:03:30.000Z".into());

        let run = core::ReportRunSnapshot {
            run: core::RunSummary {
                id: "live-run".into(),
                job_id: Some("job".into()),
                parent_run_id: None,
                engine: "imapsync".into(),
                phase_at_start: "final_delta".into(),
                plan_snapshot: String::new(),
                status: "completed".into(),
                started_at: "2026-10-17T00:59:00Z".into(),
                finished_at: Some("2026-10-17T01:05:00Z".into()),
                detail: String::new(),
                failure_code: None,
            },
            engine_version: Some("2.314".into()),
            diagnostic_lines_dropped: Some(0),
            transfer_attempt_count: Some(1),
            unfinished_transfer_attempt_count: 0,
            transfer_passes: vec![core::TransferPassRecord {
                run_id: "live-run".into(),
                attempt: 1,
                pass_sequence: 1,
                pass_kind: "imapsync_sync".into(),
                engine: "imapsync".into(),
                executable_identity: "sha256:binary".into(),
                command_sha256: "command".into(),
                command: Vec::new(),
                folder_scope: "all_selectable_folders".into(),
                source_range: "full_mailbox".into(),
                started_at: "2026-10-17T00:59:30Z".into(),
                finished_at: Some("2026-10-17T01:00:00Z".into()),
                outcome: Some("completed".into()),
                delta_required: Some(false),
                engine_counters: None,
                emitted_state_sha256: None,
                verification_method: Some("metadata_reconciliation".into()),
                verification_outcome: Some("exact_metadata_match".into()),
                verified_at: Some("2026-10-17T01:04:00Z".into()),
                folders: vec![source.clone(), destination],
                progress: None,
            }],
            verification_folders: Vec::new(),
        };

        let (consistency, observation_source) = run_verification_consistency(&run);
        assert_eq!(observation_source["kind"], "transfer_attempt");
        assert_eq!(observation_source["attempt"], 1);
        assert_eq!(
            consistency["source_scan"]["started_at"],
            "2026-10-17T01:00:00.000Z"
        );
        assert_eq!(
            consistency["destination_scan"]["started_at"],
            "2026-10-17T01:02:00.000Z"
        );
        assert_eq!(
            consistency["source_change_status"],
            "unchanged_at_revalidation"
        );
        assert_eq!(
            consistency["destination_change_status"],
            "unchanged_at_revalidation"
        );

        // A standalone verification run has more specific observations and
        // must take precedence over transfer-attempt data if both exist.
        source.scan_started_at = Some("2026-10-17T02:00:00.000Z".into());
        let standalone = core::ReportRunSnapshot {
            verification_folders: vec![source],
            ..run
        };
        let (_, source) = run_verification_consistency(&standalone);
        assert_eq!(source["kind"], "standalone_verification_run");
    }

    #[test]
    fn proof_tiers_separate_metadata_content_and_cutover_readiness() {
        let evidence = core::MailboxEvidence {
            verification_method: core::VerificationMethod::MetadataReconciliation,
            verification_outcome: Some(core::VerificationOutcome::ExactMetadataMatch),
            source_messages: 1,
            destination_messages: 1,
            source_bytes: 100,
            destination_bytes: 100,
            unmatched_messages: Some(0),
            failed_messages: 0,
            source_folders: 1,
            destination_folders: 1,
            authoritative: true,
            missing_messages: 0,
            extra_messages: 0,
            modified_messages: 0,
            probable_messages: 0,
            rfc_message_id_matches: 1,
            synthetic_identity_matches: 0,
            flag_verification: Some(core::FlagVerification {
                compared_messages: 1,
                mismatched_messages: 0,
                excepted_messages: 0,
            }),
        };
        assert_eq!(proof_tier(&evidence), "metadata");
        assert_eq!(
            evidence.evidence_level(),
            "Metadata match — message bodies not compared"
        );
        let mut content = evidence.clone();
        content.verification_method = core::VerificationMethod::BodyHash;
        content.verification_outcome = Some(core::VerificationOutcome::ExactBodyMatch);
        assert_eq!(proof_tier(&content), "content_within_configured_bounds");
        content.verification_outcome = Some(core::VerificationOutcome::Incomplete);
        assert_eq!(proof_tier(&content), "content_within_configured_bounds");
        assert_eq!(assurance_status(&content), "incomplete");
    }

    #[test]
    fn customer_assurance_status_names_the_evidence_level() {
        let mut evidence = core::MailboxEvidence {
            verification_method: core::VerificationMethod::AggregateEngine,
            verification_outcome: None,
            source_messages: 1,
            destination_messages: 1,
            source_bytes: 100,
            destination_bytes: 100,
            unmatched_messages: Some(0),
            failed_messages: 0,
            source_folders: 1,
            destination_folders: 1,
            authoritative: false,
            missing_messages: 0,
            extra_messages: 0,
            modified_messages: 0,
            probable_messages: 0,
            rfc_message_id_matches: 0,
            synthetic_identity_matches: 0,
            flag_verification: None,
        };
        assert_eq!(assurance_status(&evidence), "aggregate_match");
        let steps = assurance_steps(true, Some(&evidence));
        assert_eq!(steps["transfer"], "completed");
        assert_eq!(steps["metadata"], "not_verified");
        assert_eq!(steps["content"], "not_verified");
        assert_eq!(steps["cutover_acceptance"], "not_established");

        evidence.authoritative = true;
        assert_eq!(assurance_status(&evidence), "engine_confirmed");

        evidence.authoritative = false;
        evidence.verification_method = core::VerificationMethod::MetadataReconciliation;
        evidence.flag_verification = Some(core::FlagVerification {
            compared_messages: 1,
            mismatched_messages: 0,
            excepted_messages: 0,
        });
        assert_eq!(assurance_status(&evidence), "metadata_match");
        assert_eq!(
            assurance_steps(true, Some(&evidence))["metadata"],
            "verified"
        );

        evidence.verification_method = core::VerificationMethod::BodyHash;
        assert_eq!(assurance_status(&evidence), "bounded_content_match");
        evidence.verification_outcome = Some(core::VerificationOutcome::ExactBodyMatch);
        assert_eq!(
            assurance_steps(true, Some(&evidence))["content"],
            "verified_within_configured_bounds"
        );

        evidence.missing_messages = 1;
        evidence.verification_outcome = Some(core::VerificationOutcome::Missing);
        assert_eq!(assurance_status(&evidence), "with_exceptions");
    }

    fn test_directory(prefix: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("mailswiftsync-{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&directory).unwrap().permissions();
            permissions.set_mode(0o700);
            std::fs::set_permissions(&directory, permissions).unwrap();
        }
        directory
    }

    #[test]
    fn execution_binary_hash_is_extracted_only_from_a_valid_run_snapshot() {
        let directory = test_directory("customer-proof-hash");
        let cleanup = crate::credentials::CleanupGuard::new(vec![directory.clone()]);
        let executable = directory.join("mock-engine");
        std::fs::write(&executable, b"mock engine binary").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&executable).unwrap().permissions();
            permissions.set_mode(0o700);
            std::fs::set_permissions(&executable, permissions).unwrap();
        }
        let mut form = crate::Form::default();
        form.profile.imapsync_path = executable.to_string_lossy().into_owned();
        let snapshot = form.plan_snapshot();
        let expected =
            crate::plan_identity::executable_content_identity(&executable.to_string_lossy());
        assert_eq!(
            execution_executable_sha256(&snapshot),
            expected.strip_prefix("sha256:").map(str::to_owned)
        );
        drop(cleanup);
        assert_eq!(execution_executable_sha256("not a run snapshot"), None);
        assert_eq!(
            execution_executable_sha256(
                "dry_run = false\n\n[profile]\nexecution_executable_sha256 = \"unresolved\"\n"
            ),
            None
        );
        assert_eq!(
            execution_executable_sha256(
                "dry_run = false\n\n[profile]\nexecution_executable_sha256 = \"sha256:abcd\"\n"
            ),
            None
        );
    }

    #[test]
    fn customer_proof_exposes_plan_and_engine_hashes_without_exporting_plan() {
        let directory = test_directory("customer-proof");
        let cleanup = crate::credentials::CleanupGuard::new(vec![directory.clone()]);
        let executable = directory.join("mock-engine");
        std::fs::write(&executable, b"mock engine binary").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&executable).unwrap().permissions();
            permissions.set_mode(0o700);
            std::fs::set_permissions(&executable, permissions).unwrap();
        }
        let mut form = crate::Form::default();
        form.profile.imapsync_path = executable.to_string_lossy().into_owned();
        let plan_snapshot = form.plan_snapshot();

        let store = core::StateStore::in_memory().unwrap();
        let project = store
            .create_project("proof", "source", "destination")
            .unwrap();
        let job = store
            .add_mailbox(&project.id, "source@example.com", "destination@example.com")
            .unwrap();
        store
            .begin_run_with_snapshot(
                &project.id,
                &job,
                "run-proof",
                "imapsync fallback",
                &plan_snapshot,
            )
            .unwrap();
        store.record_engine_version("run-proof", "2.314").unwrap();
        store
            .finish_run_for_mailbox_with_evidence(
                &project.id,
                &job,
                "run-proof",
                "completed",
                "verified",
                "verified",
                &core::MailboxEvidence {
                    verification_method: core::VerificationMethod::AggregateEngine,
                    verification_outcome: None,
                    source_messages: 1,
                    destination_messages: 1,
                    source_bytes: 100,
                    destination_bytes: 100,
                    unmatched_messages: Some(0),
                    failed_messages: 0,
                    source_folders: 1,
                    destination_folders: 1,
                    authoritative: true,
                    missing_messages: 0,
                    extra_messages: 0,
                    modified_messages: 0,
                    probable_messages: 0,
                    rfc_message_id_matches: 0,
                    synthetic_identity_matches: 0,
                    flag_verification: None,
                },
            )
            .unwrap();
        store
            .transition(&project.id, core::Phase::Preflight)
            .unwrap();
        store
            .transition(&project.id, core::Phase::Verification)
            .unwrap();
        store
            .transition(&project.id, core::Phase::Complete)
            .unwrap();

        let output = directory.join("customer-proof.json");
        export_from_store(&store, &project.id, &output, &OperatorBranding::default()).unwrap();
        let signing_key =
            ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .unwrap();
        let signing_key_path = directory.join("signing-key.pk8");
        let mut key_file = crate::credentials::open_secret_file(&signing_key_path).unwrap();
        std::io::Write::write_all(&mut key_file, signing_key.as_ref()).unwrap();
        drop(key_file);
        let signed_output = directory.join("certificate.json");
        crate::reports::signing::sign_file_to(
            &output,
            &signed_output,
            &signing_key_path,
            "test-key",
            true,
        )
        .unwrap();
        let signing_key_pair =
            ring::signature::Ed25519KeyPair::from_pkcs8(signing_key.as_ref()).unwrap();
        let trusted_public_key =
            crate::reports::integrity::hex_encode(signing_key_pair.public_key().as_ref());
        crate::reports::signing::verify_file(&signed_output, Some(&trusted_public_key)).unwrap();
        let certificate: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&signed_output).unwrap()).unwrap();
        assert_eq!(certificate["engine"], "imapsync 2.314");
        assert_eq!(certificate["artifact_role"], "signed_migration_certificate");
        assert_eq!(certificate["format_version"], 8);
        assert_eq!(
            certificate["cutover_readiness"]["status"],
            "not_established"
        );
        assert!(
            certificate["cutover_readiness"]["requirement"]
                .as_str()
                .unwrap()
                .contains("source-quiescence barrier through final delta and verification")
        );
        assert_eq!(certificate["proof_signature"]["algorithm"], "Ed25519");
        let evidence = &certificate["mailboxes"][0]["evidence"];
        assert_eq!(evidence["proof_tier"], "aggregate");
        assert_eq!(evidence["proof_result"], "engine_confirmed");
        assert_eq!(evidence["cutover_readiness"], "not_established");
        let steps = &certificate["mailboxes"][0]["assurance_steps"];
        assert_eq!(steps["transfer"], "completed");
        assert_eq!(steps["metadata"], "not_verified");
        assert_eq!(steps["content"], "not_verified");
        assert_eq!(steps["cutover_acceptance"], "not_established");
        assert_eq!(
            evidence["migration_plan_sha256"],
            crate::plan_identity::snapshot_sha256(&plan_snapshot)
        );
        let binary_identity =
            crate::plan_identity::executable_content_identity(&executable.to_string_lossy());
        assert_eq!(
            evidence["engine_binary_sha256"],
            binary_identity.strip_prefix("sha256:").unwrap()
        );
        // Aggregate evidence names its tier, checks no individual message,
        // and reports flags as unverified rather than omitting them.
        assert_eq!(
            evidence["verification_tier"],
            "Level 1 — Aggregate evidence — individual messages not compared"
        );
        assert_eq!(
            evidence["verification_level"],
            "Level 1 — Aggregate evidence — individual messages not compared"
        );
        assert_eq!(
            evidence["verification_outcome_label"],
            "Aggregate totals match — individual messages not compared"
        );
        assert_eq!(evidence["assurance_status"], "engine_confirmed");
        assert!(evidence.get("certificate_status").is_none());
        assert!(evidence.get("verification_status").is_none());
        assert_eq!(
            evidence["evidence_level"],
            "Engine-confirmed exact match — not message-body proof"
        );
        assert_eq!(evidence["message_coverage"]["checked_messages"], 0);
        assert_eq!(evidence["message_coverage"]["complete"], false);
        assert_eq!(
            certificate["verification_summary"]["mailboxes_by_assurance"]["engine_confirmed"],
            1
        );
        assert_eq!(
            certificate["verification_summary"]["mailboxes_by_assurance"]["metadata_match"],
            0
        );
        assert!(
            certificate["verification_summary"]
                .get("mailboxes_exact")
                .is_none()
        );
        assert_eq!(
            certificate["certificate_summary"]["mailboxes_with_durable_accepted_result"],
            1
        );
        assert!(
            certificate["certificate_summary"]
                .get("mailboxes_verified")
                .is_none()
        );
        assert!(
            certificate["verification_summary"]
                .get("mailboxes_not_exact")
                .is_none()
        );
        assert!(
            certificate["certificate_summary"]
                .get("mailboxes_not_exact")
                .is_none()
        );
        assert_eq!(
            evidence["identity_match_counts"]["rfc_message_id_matches"],
            0
        );
        assert_eq!(
            evidence["identity_match_counts"]["synthetic_identity_matches"],
            0
        );
        assert!(evidence["flag_verification"].is_null());
        assert!(!certificate.to_string().contains(&plan_snapshot));
        assert!(
            !certificate
                .to_string()
                .contains(&executable.to_string_lossy().to_string())
        );
        drop(cleanup);
    }

    #[test]
    fn engine_identity_falls_back_when_version_is_unknown_or_blank() {
        assert_eq!(
            engine_identity("Dovecot native", Some("unknown")),
            "Dovecot native"
        );
        assert_eq!(engine_identity("imapsync", None), "imapsync");
        assert_eq!(engine_identity("imapsync", Some("  ")), "imapsync");
        assert_eq!(
            engine_identity("imapsync fallback", Some("2.314")),
            "imapsync 2.314"
        );
        assert_eq!(
            engine_identity("Dovecot native", Some("2.3.19.1")),
            "Dovecot native 2.3.19.1"
        );
        assert_eq!(
            engine_identity("imapsync fallback", Some("imapsync 2.314")),
            "imapsync 2.314"
        );
    }

    #[test]
    fn export_summary_uses_native_engine_label_when_durable_version_is_unknown() {
        let store = core::StateStore::in_memory().unwrap();
        let project = store
            .create_project("native-proof", "source", "destination")
            .unwrap();
        let job = store
            .add_mailbox(&project.id, "source@example.com", "destination@example.com")
            .unwrap();
        let mut form = crate::Form::default();
        form.profile.engine = core::Engine::Dovecot;
        let plan_snapshot = form.plan_snapshot();
        store
            .begin_run_with_snapshot(
                &project.id,
                &job,
                "native-run",
                "Dovecot native",
                &plan_snapshot,
            )
            .unwrap();
        store
            .record_engine_version("native-run", "unknown")
            .unwrap();
        store
            .finish_run("native-run", "completed", "transfer complete")
            .unwrap();
        store
            .begin_verification_run_from_transfer(
                &project.id,
                &job,
                "verification-run",
                "native-run",
                &plan_snapshot,
            )
            .unwrap();

        let reader = store.project_export_reader(&project.id).unwrap().unwrap();
        let summary = ExportSummary::collect(&reader).unwrap();
        assert_eq!(
            summary.engine_identities,
            BTreeSet::from(["Dovecot native".into()])
        );
    }

    fn snapshot(phase: core::Phase, state: &str, evidence: bool) -> core::ProjectReportSnapshot {
        core::ProjectReportSnapshot {
            project: core::Project {
                id: "project".into(),
                name: "Project".into(),
                source_endpoint: "source".into(),
                destination_endpoint: "destination".into(),
                phase,
            },
            mailboxes: vec![core::ReportMailboxSnapshot {
                job: core::MailboxJob {
                    id: "job".into(),
                    source_mailbox: "source@example.com".into(),
                    destination_mailbox: "destination@example.com".into(),
                    state: state.into(),
                    config: None,
                },
                attention_reason: None,
                acceptance: None,
                evidence: evidence.then(|| {
                    (
                        "run".into(),
                        core::MailboxEvidence {
                            verification_method: core::VerificationMethod::AggregateEngine,
                            verification_outcome: None,
                            source_messages: 1,
                            destination_messages: 1,
                            source_bytes: 1,
                            destination_bytes: 1,
                            unmatched_messages: Some(0),
                            failed_messages: 0,
                            source_folders: 1,
                            destination_folders: 1,
                            authoritative: true,
                            missing_messages: 0,
                            extra_messages: 0,
                            modified_messages: 0,
                            probable_messages: 0,
                            rfc_message_id_matches: 0,
                            synthetic_identity_matches: 0,
                            flag_verification: None,
                        },
                        Some("plan".into()),
                    )
                }),
            }],
            runs: Vec::new(),
            has_active_runs: false,
        }
    }

    #[test]
    fn customer_proof_requires_durable_completion_and_evidence() {
        assert!(ensure_exportable(&snapshot(core::Phase::Verification, "verified", true)).is_err());
        assert!(ensure_exportable(&snapshot(core::Phase::Complete, "verified", false)).is_err());
        assert!(ensure_exportable(&snapshot(core::Phase::Complete, "verified", true)).is_ok());
        let mut active = snapshot(core::Phase::Complete, "verified", true);
        active.has_active_runs = true;
        assert!(ensure_exportable(&active).is_err());
        let mut empty = snapshot(core::Phase::Complete, "verified", true);
        empty.mailboxes.clear();
        assert!(ensure_exportable(&empty).is_err());
    }

    #[test]
    fn customer_proof_rejects_unverified_mailboxes() {
        assert!(ensure_exportable(&snapshot(core::Phase::Complete, "ready", true)).is_err());
        assert!(
            ensure_exportable(&snapshot(
                core::Phase::Complete,
                "verified_with_exceptions",
                true
            ))
            .is_err()
        );
        let mut accepted = snapshot(core::Phase::Complete, "verified_with_exceptions", true);
        accepted.mailboxes[0].acceptance = Some(core::VerificationAcceptance {
            job_id: "job".into(),
            run_id: "run".into(),
            operator: "operator".into(),
            reason: "Reviewed bounded flag coverage".into(),
            accepted_at: "now".into(),
        });
        assert!(ensure_exportable(&accepted).is_ok());
    }

    #[test]
    fn incomplete_customer_proof_requires_explicit_opt_in_and_is_labeled() {
        let store = core::StateStore::in_memory().unwrap();
        let project = store
            .create_project("progress", "source", "destination")
            .unwrap();
        store
            .add_mailbox(&project.id, "source@example.com", "destination@example.com")
            .unwrap();
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "mailswiftsync-incomplete-proof-{}",
                uuid::Uuid::new_v4()
            ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("proof.json");

        let branding = OperatorBranding::default();
        assert!(export_from_store(&store, &project.id, &path, &branding).is_err());
        export_from_store_with_options(&store, &project.id, &path, true, &branding).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["completion_claim"]["status"], "incomplete");
        assert_eq!(value["completion_claim"]["independent_certificate"], false);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn customer_proof_reports_durable_diagnostic_drop_count_without_content() {
        let store = core::StateStore::in_memory().unwrap();
        let project = store
            .create_project("diagnostics", "source", "destination")
            .unwrap();
        let job = store
            .add_mailbox(&project.id, "source@example.com", "destination@example.com")
            .unwrap();
        store
            .insert_run_for_test(&project.id, Some(&job), "diagnostic-run", "imapsync")
            .unwrap();
        store
            .record_events_for_runs_batch(&[("diagnostic-run", "diagnostic_lines_dropped", "3284")])
            .unwrap();
        store
            .record_transfer_attempt_started(
                "diagnostic-run",
                1,
                &crate::core::TransferPassIntent::for_test(),
            )
            .unwrap();
        store
            .record_transfer_attempt_finished(
                "diagnostic-run",
                1,
                "completed",
                &crate::core::TransferPassCompletion::default(),
            )
            .unwrap();
        let folder = |side, start: &str, end: &str, source_check, destination_check| {
            crate::core::TransferPassFolder {
                side,
                folder_digest: "b".repeat(64),
                uidvalidity: 1,
                uidnext: 2,
                exists: 1,
                verified_through_uid: 1,
                staged_messages: 1,
                complete: true,
                scan_started_at: Some(start.to_owned()),
                scan_completed_at: Some(end.to_owned()),
                source_revalidated_at: source_check,
                destination_revalidated_at: destination_check,
            }
        };
        store
            .record_transfer_pass_verified(
                "diagnostic-run",
                1,
                "metadata_reconciliation",
                "exact_metadata_match",
                &[
                    folder(
                        core::PassSide::Source,
                        "2026-10-17T01:00:00.000Z",
                        "2026-10-17T01:01:00.000Z",
                        Some("2026-10-17T01:04:00.000Z".into()),
                        None,
                    ),
                    folder(
                        core::PassSide::Destination,
                        "2026-10-17T01:02:00.000Z",
                        "2026-10-17T01:03:00.000Z",
                        None,
                        Some("2026-10-17T01:03:30.000Z".into()),
                    ),
                ],
            )
            .unwrap();
        store
            .finish_run("diagnostic-run", "completed", "ok")
            .unwrap();

        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "mailswiftsync-diagnostic-proof-{}",
                uuid::Uuid::new_v4()
            ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("proof.json");
        export_from_store_with_options(
            &store,
            &project.id,
            &path,
            true,
            &OperatorBranding::default(),
        )
        .unwrap();
        let proof: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(proof["runs"][0]["diagnostic_stream_complete"], false);
        assert_eq!(proof["runs"][0]["dropped_presentation_lines"], 3284);
        assert_eq!(proof["runs"][0]["transfer_attempt_count"], 1);
        assert_eq!(proof["runs"][0]["unfinished_transfer_attempt_count"], 0);
        assert_eq!(
            proof["runs"][0]["verification_observation_source"]["kind"],
            "transfer_attempt"
        );
        assert_eq!(
            proof["runs"][0]["verification_consistency"]["source_scan"]["started_at"],
            "2026-10-17T01:00:00.000Z"
        );
        assert_eq!(
            proof["runs"][0]["verification_consistency"]["source_change_status"],
            "unchanged_at_revalidation"
        );
        assert_eq!(
            proof["runs"][0]["verification_consistency"]["destination_change_status"],
            "unchanged_at_revalidation"
        );
        assert!(!proof.to_string().contains("raw engine output"));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn customer_proof_omits_issued_by_without_branding() {
        let store = core::StateStore::in_memory().unwrap();
        let project = store
            .create_project("unbranded", "source", "destination")
            .unwrap();
        store
            .add_mailbox(&project.id, "source@example.com", "destination@example.com")
            .unwrap();
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "mailswiftsync-unbranded-proof-{}",
                uuid::Uuid::new_v4()
            ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("proof.json");

        export_from_store_with_options(
            &store,
            &project.id,
            &path,
            true,
            &OperatorBranding::default(),
        )
        .unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(value["issued_by"].is_null());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn customer_proof_includes_trimmed_issued_by_with_branding() {
        let store = core::StateStore::in_memory().unwrap();
        let project = store
            .create_project("branded", "source", "destination")
            .unwrap();
        store
            .add_mailbox(&project.id, "source@example.com", "destination@example.com")
            .unwrap();
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "mailswiftsync-branded-proof-{}",
                uuid::Uuid::new_v4()
            ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("proof.json");
        let branding = OperatorBranding {
            name: "  Acme Managed Services  ".into(),
            contact: "  support@acme.example  ".into(),
        };

        export_from_store_with_options(&store, &project.id, &path, true, &branding).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["issued_by"]["name"], "Acme Managed Services");
        assert_eq!(value["issued_by"]["contact"], "support@acme.example");
        let _ = std::fs::remove_dir_all(directory);
    }

    /// Peak memory of a customer-proof export over 100,000 verified mailboxes,
    /// each with a run carrying a realistic ~2 KB plan snapshot. Run with
    /// `cargo test --release customer_proof_export_memory_benchmark -- --ignored --nocapture`.
    #[test]
    #[ignore = "opt-in release memory benchmark"]
    fn customer_proof_export_memory_benchmark() {
        // Building the fixture dominates the runtime (about 28 minutes for
        // 100,000 mailboxes); set MAILSWIFTSYNC_EXPORT_BENCH_MAILBOXES lower
        // for a quicker, proportionally scaled measurement.
        let mailboxes: usize = std::env::var("MAILSWIFTSYNC_EXPORT_BENCH_MAILBOXES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(100_000);
        fn rss_kib(field: &str) -> u64 {
            std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|status| {
                    status
                        .lines()
                        .find(|line| line.starts_with(field))?
                        .split_whitespace()
                        .nth(1)?
                        .parse()
                        .ok()
                })
                .unwrap_or(0)
        }
        let runs_per_mailbox: usize = std::env::var("MAILSWIFTSYNC_EXPORT_BENCH_RUNS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(3);
        let directory = test_directory("customer-proof-scale");
        // A file-backed ledger, as in production; an in-memory one would
        // count the whole database toward the export's resident memory.
        let store = core::StateStore::open(directory.join("state.db")).unwrap();
        let project = store
            .create_project("export-benchmark", "source.example", "destination.example")
            .unwrap();
        let fixture_started = std::time::Instant::now();
        store
            .insert_export_benchmark_fixture_for_test(&project.id, mailboxes, runs_per_mailbox)
            .unwrap();
        eprintln!(
            "customer-proof-export fixture mailboxes={mailboxes} runs={} elapsed_ms={}",
            mailboxes * runs_per_mailbox,
            fixture_started.elapsed().as_millis()
        );
        let path = directory.join("customer-proof.json");
        let _ = std::fs::write("/proc/self/clear_refs", "5");
        let before = rss_kib("VmRSS:");
        let started = std::time::Instant::now();
        export_from_store_with_options(
            &store,
            &project.id,
            &path,
            true,
            &OperatorBranding::default(),
        )
        .unwrap();
        let elapsed = started.elapsed().as_millis();
        let peak = rss_kib("VmHWM:");
        let bytes = std::fs::metadata(&path).unwrap().len();
        eprintln!(
            "customer-proof-export mailboxes={mailboxes} file_mib={} elapsed_ms={elapsed} rss_before_mib={} peak_mib={} growth_mib={}",
            bytes / (1024 * 1024),
            before / 1024,
            peak / 1024,
            peak.saturating_sub(before) / 1024
        );
        let export_growth = peak.saturating_sub(before) / 1024;

        let _ = std::fs::write("/proc/self/clear_refs", "5");
        let before = rss_kib("VmRSS:");
        let started = std::time::Instant::now();
        crate::reports::signing::verify_file(&path, None).unwrap();
        let elapsed = started.elapsed().as_millis();
        let peak = rss_kib("VmHWM:");
        let verify_growth = peak.saturating_sub(before) / 1024;
        eprintln!(
            "customer-proof-verify mailboxes={mailboxes} elapsed_ms={elapsed} peak_mib={} growth_mib={verify_growth}",
            peak / 1024,
        );
        let _ = std::fs::remove_dir_all(directory);
        // Both passes stream; memory must not grow with the project.
        assert!(export_growth < 256, "export grew {export_growth} MiB");
        assert!(verify_growth < 256, "verify grew {verify_growth} MiB");
    }
}
