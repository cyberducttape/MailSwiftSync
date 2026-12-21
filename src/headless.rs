use crate::atomic_artifact::write_private_atomic;
use crate::credentials::SecretString;
use crate::maintenance_window::MaintenanceWindow;
use crate::{
    App, BatchExecutionMode, BulkRetryScope, cleanup_stale_secret_directories, core,
    plan_fingerprint_digest, recorded_process_is_gone, recorded_process_matches,
    secret_runtime_base, terminate_recorded_process_group,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

const SUPPORT_MAILBOX_SAMPLE_LIMIT: u32 = 1_000;
const MAX_SUPPORT_MAILBOX_ROWS_TOTAL: usize = 100_000;
const MAX_HEADLESS_DETAIL_MAILBOXES: u32 = 10_000;
const MAX_HEADLESS_DETAIL_MAILBOXES_TOTAL: usize = 100_000;
const MAX_HEADLESS_ACTIVE_PROCESSES: u32 = 1_000;
const MAX_HEADLESS_RUN_DETAIL_BYTES: usize = 4_096;
const HEADLESS_RUN_DETAIL_LOOKUP_FAILURE_PREFIX: &str =
    "; latest run detail unavailable because the ledger lookup failed: ";

fn latest_run_detail_suffix(result: rusqlite::Result<Option<String>>) -> String {
    match result {
        Ok(Some(detail)) if !detail.trim().is_empty() => format!(
            "; run detail: {}",
            crate::ui::truncate_utf8(&detail, MAX_HEADLESS_RUN_DETAIL_BYTES)
        ),
        Ok(Some(_)) | Ok(None) => String::new(),
        Err(error) => {
            let detail = error.to_string();
            format!(
                "{HEADLESS_RUN_DETAIL_LOOKUP_FAILURE_PREFIX}{}",
                crate::ui::truncate_utf8(&detail, MAX_HEADLESS_RUN_DETAIL_BYTES)
            )
        }
    }
}

/// Preserve joins inside a support artifact without exposing ledger IDs or
/// making raw identifiers correlate across export namespaces.
pub(crate) fn support_reference(salt: &[u8; 16], kind: &str, value: &str) -> String {
    use std::fmt::Write as _;

    let mut hasher = Sha256::new();
    hasher.update(b"mailswiftsync-support-v2\0");
    hasher.update(salt);
    hasher.update([0]);
    hasher.update(kind.as_bytes());
    hasher.update([0]);
    hasher.update(value.as_bytes());
    let digest = hasher.finalize();
    let mut reference = String::with_capacity(kind.len() + 1 + digest.len() * 2);
    let _ = write!(reference, "{kind}:");
    for byte in digest {
        let _ = write!(reference, "{byte:02x}");
    }
    reference
}

/// Versioned automation output contracts. `format_version` changes only for
/// breaking changes (removed, renamed, or retyped fields); additive fields keep
/// the version. `schema_version` remains the SQLite ledger schema and is not a
/// compatibility signal for callers. See docs/automation-contract.md.
pub(crate) const STATUS_FORMAT: &str = "mailswiftsync-status";
pub(crate) const STATUS_SUMMARY_FORMAT: &str = "mailswiftsync-status-summary";
pub(crate) const FLEET_STATUS_FORMAT: &str = "mailswiftsync-fleet-status";
pub(crate) const AUTOMATION_FORMAT_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
pub(crate) struct HeadlessStatus {
    pub(crate) format: &'static str,
    pub(crate) format_version: u32,
    pub(crate) schema_version: i64,
    pub(crate) active_processes: Vec<core::ActiveProcess>,
    pub(crate) active_processes_truncated: bool,
    pub(crate) returned_projects: usize,
    pub(crate) total_projects: usize,
    pub(crate) projects_truncated: bool,
    pub(crate) projects: Vec<HeadlessProjectStatus>,
}

#[derive(Debug, Serialize)]
pub(crate) struct HeadlessProjectStatus {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) batch: bool,
    pub(crate) source_endpoint: String,
    pub(crate) destination_endpoint: String,
    pub(crate) phase: String,
    pub(crate) mailboxes_truncated: bool,
    pub(crate) mailboxes: Vec<HeadlessMailboxStatus>,
}

#[derive(Debug, Serialize)]
pub(crate) struct HeadlessMailboxStatus {
    pub(crate) id: String,
    pub(crate) source_mailbox: String,
    pub(crate) destination_mailbox: String,
    pub(crate) state: String,
    pub(crate) attention_reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct HeadlessStatusSummary {
    pub(crate) format: &'static str,
    pub(crate) format_version: u32,
    pub(crate) schema_version: i64,
    pub(crate) active_processes: Vec<core::ActiveProcess>,
    pub(crate) active_processes_truncated: bool,
    pub(crate) returned_projects: usize,
    pub(crate) total_projects: usize,
    pub(crate) projects_truncated: bool,
    pub(crate) aggregate_mailbox_state_counts: core::MailboxStateCounts,
    pub(crate) projects: Vec<HeadlessProjectSummary>,
}

#[derive(Debug, Serialize)]
pub(crate) struct HeadlessProjectSummary {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) batch: bool,
    pub(crate) source_endpoint: String,
    pub(crate) destination_endpoint: String,
    pub(crate) phase: String,
    pub(crate) mailbox_state_counts: core::MailboxStateCounts,
    pub(crate) attention_reason_counts: std::collections::BTreeMap<String, usize>,
    pub(crate) operations: core::ProjectOperationMetrics,
    /// Present while an operator hold stops new mailbox launches.
    pub(crate) hold: Option<core::ProjectHold>,
}

pub(crate) struct HeadlessCredentials {
    pub(crate) source: SecretString,
    pub(crate) destination: SecretString,
}

/// Build a support artifact from durable state without including anything
/// that could disclose credentials, mailbox content, or internal topology.
pub(crate) fn export_support_bundle(
    state_path: &std::path::Path,
    output_path: &std::path::Path,
) -> Result<(), String> {
    export_support_bundle_with_sample_limit(state_path, output_path, SUPPORT_MAILBOX_SAMPLE_LIMIT)
}

pub(crate) fn export_support_bundle_with_sample_limit(
    state_path: &std::path::Path,
    output_path: &std::path::Path,
    sample_limit: u32,
) -> Result<(), String> {
    let store = core::StateStore::open_readonly(state_path).map_err(|error| error.to_string())?;
    let identifier_salt = *uuid::Uuid::new_v4().as_bytes();
    let sample_limit = sample_limit.min(SUPPORT_MAILBOX_SAMPLE_LIMIT);
    let projects = store
        .recent_projects(1_000)
        .map_err(|error| error.to_string())?;
    let mut project_values = Vec::with_capacity(projects.len());
    let mut remaining_mailbox_rows = MAX_SUPPORT_MAILBOX_ROWS_TOTAL;
    for project in projects {
        let counts = store
            .mailbox_state_counts(&project.id)
            .map_err(|error| error.to_string())?;
        let jobs = store
            .mailbox_status_page(
                &project.id,
                None,
                sample_limit.min(remaining_mailbox_rows.try_into().unwrap_or(u32::MAX)),
            )
            .map_err(|error| error.to_string())?;
        remaining_mailbox_rows = remaining_mailbox_rows.saturating_sub(jobs.rows.len());
        let sampled_mailbox_count = jobs.rows.len();
        let mailbox_values = jobs
            .rows
            .iter()
            .map(|(job, attention_reason)| {
                Ok(serde_json::json!({
                    "id": support_reference(&identifier_salt, "mailbox", &job.id),
                    "state": job.state,
                    "attention_reason": attention_reason.as_ref().map(|reason| reason.as_str()),
                }))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let runs = store
            .recent_run_list(&project.id, 100)
            .map_err(|error| error.to_string())?;
        let run_values = runs
            .into_iter()
            .map(|run| {
                Ok(serde_json::json!({
                    "run_id": support_reference(&identifier_salt, "run", &run.id),
                    "job_id": run.job_id.as_deref().map(|id| support_reference(&identifier_salt, "mailbox", id)),
                    "parent_run_id": run.parent_run_id.as_deref().map(|id| support_reference(&identifier_salt, "run", id)),
                    "engine": run.engine,
                    "engine_version": store.engine_version(&run.id)
                        .map_err(|error| error.to_string())?,
                    "phase_at_start": run.phase_at_start,
                    "status": run.status,
                    "failure_code": run.failure_code,
                    "started_at": run.started_at,
                    "finished_at": run.finished_at,
                    "has_detail": !run.detail.is_empty(),
                    // Digests and classifications only: the launched
                    // command names endpoints and users, so it stays out.
                    "transfer_passes": store
                        .transfer_passes(&run.id)
                        .map_err(|error| error.to_string())?
                        .into_iter()
                        .map(|pass| serde_json::json!({
                            "attempt": pass.attempt,
                            "pass_sequence": pass.pass_sequence,
                            "pass_kind": pass.pass_kind,
                            "command_sha256": pass.command_sha256,
                            "folder_scope": pass.folder_scope,
                            "source_range": pass.source_range,
                            "outcome": pass.outcome,
                            "delta_required": pass.delta_required,
                            "verification_method": pass.verification_method,
                            "verification_outcome": pass.verification_outcome,
                            "verified_folders": pass.folders.len(),
                            "incomplete_folders": pass.folders.iter().filter(|folder| !folder.complete).count(),
                        }))
                        .collect::<Vec<_>>(),
                }))
            })
            .collect::<Result<Vec<_>, String>>()?;
        project_values.push(serde_json::json!({
            "project_id": support_reference(&identifier_salt, "project", &project.id),
            "phase": project.phase.as_str(),
            "mailbox_count": counts.total,
            "mailbox_sample_limit": sample_limit,
            "mailboxes_truncated": counts.total > sampled_mailbox_count,
            "mailbox_state_counts": {
                "ready": counts.ready,
                "running": counts.running,
                "verified": counts.verified,
                "needs_review": counts.needs_review,
            },
            "mailboxes": mailbox_values,
            "recent_runs": run_values,
        }));
    }
    let (processes, active_processes_truncated) = store
        .active_processes_page(MAX_HEADLESS_ACTIVE_PROCESSES)
        .map_err(|error| error.to_string())?;
    let active_processes = processes
        .into_iter()
        .map(|process| {
            serde_json::json!({
                "run_id": support_reference(&identifier_salt, "run", &process.run_id),
                "job_id": support_reference(&identifier_salt, "mailbox", &process.job_id),
                "pid": process.pid,
            })
        })
        .collect::<Vec<_>>();
    let value = serde_json::json!({
        "format": "mailswiftsync-support-bundle",
        "format_version": 2,
        "application_version": env!("CARGO_PKG_VERSION"),
        "schema_version": core::CURRENT_SCHEMA_VERSION,
        "platform": {
            "os": std::env::consts::OS,
            "architecture": std::env::consts::ARCH,
        },
        "active_processes": active_processes,
        "active_processes_truncated": active_processes_truncated,
        "projects": project_values,
        "redaction": {
            "endpoints": "excluded",
            "credentials": "excluded",
            "project_names": "excluded",
            "record_identifiers": "per_bundle_salted_sha256_pseudonyms",
            "plan_snapshots": "excluded",
            "command_paths": "excluded",
            "transfer_commands": "digest_only",
            "mail_content": "excluded",
            "diagnostic_text": "excluded",
        },
        "note": "This bundle is intended for support and incident triage. It contains durable state classifications and run metadata, not a forensic log or migration proof."
    });
    let report = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())?;
    write_private_atomic(output_path, &report).map_err(|error| error.to_string())
}

#[derive(Debug, Serialize)]
pub(crate) struct HeadlessRecoveryResult {
    pub(crate) recovered_jobs: usize,
    pub(crate) preserved_processes: usize,
}

pub(crate) fn headless_status(
    state_path: &std::path::Path,
    selected_project_id: Option<&str>,
) -> Result<HeadlessStatus, String> {
    let store = core::StateStore::open_readonly(state_path).map_err(|error| error.to_string())?;
    let snapshot = store
        .begin_read_snapshot()
        .map_err(|error| error.to_string())?;
    let total_projects = if let Some(project_id) = selected_project_id {
        usize::from(
            store
                .project(project_id)
                .map_err(|error| error.to_string())?
                .is_some(),
        )
    } else {
        store.project_count().map_err(|error| error.to_string())?
    };
    let projects = if let Some(project_id) = selected_project_id {
        store
            .project(project_id)
            .map_err(|error| error.to_string())?
            .into_iter()
            .collect::<Vec<_>>()
    } else {
        store
            .recent_projects(1_000)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|project| core::Project {
                id: project.id,
                name: project.name,
                source_endpoint: project.source_endpoint,
                destination_endpoint: project.destination_endpoint,
                phase: project.phase,
            })
            .collect::<Vec<_>>()
    };
    let mut result = Vec::with_capacity(projects.len());
    let mut remaining_mailbox_rows = MAX_HEADLESS_DETAIL_MAILBOXES_TOTAL;
    for project in projects {
        let mailbox_count = store
            .mailbox_state_counts(&project.id)
            .map_err(|error| error.to_string())?
            .total;
        let batch = store
            .project_has_mailbox_configs(&project.id)
            .map_err(|error| error.to_string())?;
        let mut mailboxes = Vec::new();
        let mailbox_limit = remaining_mailbox_rows
            .min(MAX_HEADLESS_DETAIL_MAILBOXES as usize)
            .try_into()
            .unwrap_or(0);
        for (mailbox, attention_reason) in store
            .mailbox_status_page(&project.id, None, mailbox_limit)
            .map_err(|error| error.to_string())?
            .rows
        {
            mailboxes.push(HeadlessMailboxStatus {
                attention_reason: attention_reason.map(|reason| reason.as_str().to_owned()),
                id: mailbox.id,
                source_mailbox: mailbox.source_mailbox,
                destination_mailbox: mailbox.destination_mailbox,
                state: mailbox.state,
            });
        }
        remaining_mailbox_rows = remaining_mailbox_rows.saturating_sub(mailboxes.len());
        result.push(HeadlessProjectStatus {
            id: project.id,
            name: project.name,
            batch,
            source_endpoint: project.source_endpoint,
            destination_endpoint: project.destination_endpoint,
            phase: project.phase.as_str().to_owned(),
            mailboxes_truncated: mailbox_count > mailbox_limit as usize,
            mailboxes,
        });
    }
    let (active_processes, active_processes_truncated) = store
        .active_processes_page(MAX_HEADLESS_ACTIVE_PROCESSES)
        .map_err(|error| error.to_string())?;
    let status = HeadlessStatus {
        format: STATUS_FORMAT,
        format_version: AUTOMATION_FORMAT_VERSION,
        schema_version: core::CURRENT_SCHEMA_VERSION,
        active_processes,
        active_processes_truncated,
        returned_projects: result.len(),
        total_projects,
        projects_truncated: result.len() < total_projects,
        projects: result,
    };
    snapshot.commit().map_err(|error| error.to_string())?;
    Ok(status)
}

/// Emit a bounded status projection for large ledgers. Unlike detailed
/// `status`, this path never loads individual mailbox rows; state counts are
/// computed by SQLite and remain exact.
pub(crate) fn headless_status_summary(
    state_path: &std::path::Path,
    selected_project_id: Option<&str>,
) -> Result<HeadlessStatusSummary, String> {
    let store = core::StateStore::open_readonly(state_path).map_err(|error| error.to_string())?;
    let snapshot = store
        .begin_read_snapshot()
        .map_err(|error| error.to_string())?;
    let total_projects = if let Some(project_id) = selected_project_id {
        usize::from(
            store
                .project(project_id)
                .map_err(|error| error.to_string())?
                .is_some(),
        )
    } else {
        store.project_count().map_err(|error| error.to_string())?
    };
    let aggregate_mailbox_state_counts = if let Some(project_id) = selected_project_id {
        store.mailbox_state_counts(project_id)
    } else {
        store.all_mailbox_state_counts()
    }
    .map_err(|error| error.to_string())?;
    let projects = if let Some(project_id) = selected_project_id {
        store
            .project(project_id)
            .map_err(|error| error.to_string())?
            .into_iter()
            .collect::<Vec<_>>()
    } else {
        store
            .recent_projects(1_000)
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|project| core::Project {
                id: project.id,
                name: project.name,
                source_endpoint: project.source_endpoint,
                destination_endpoint: project.destination_endpoint,
                phase: project.phase,
            })
            .collect::<Vec<_>>()
    };
    let mut summaries = Vec::with_capacity(projects.len());
    for project in projects {
        let batch = store
            .project_has_mailbox_configs(&project.id)
            .map_err(|error| error.to_string())?;
        let mailbox_state_counts = store
            .mailbox_state_counts(&project.id)
            .map_err(|error| error.to_string())?;
        let attention_reason_counts = store
            .mailbox_attention_reason_counts(&project.id)
            .map_err(|error| error.to_string())?;
        let operations = store
            .project_operation_metrics(&project.id)
            .map_err(|error| error.to_string())?;
        let hold = store
            .project_hold(&project.id)
            .map_err(|error| error.to_string())?;
        summaries.push(HeadlessProjectSummary {
            id: project.id,
            name: project.name,
            batch,
            source_endpoint: project.source_endpoint,
            destination_endpoint: project.destination_endpoint,
            phase: project.phase.as_str().to_owned(),
            mailbox_state_counts,
            attention_reason_counts,
            operations,
            hold,
        });
    }
    let (active_processes, active_processes_truncated) = store
        .active_processes_page(MAX_HEADLESS_ACTIVE_PROCESSES)
        .map_err(|error| error.to_string())?;
    let summary = HeadlessStatusSummary {
        format: STATUS_SUMMARY_FORMAT,
        format_version: AUTOMATION_FORMAT_VERSION,
        schema_version: core::CURRENT_SCHEMA_VERSION,
        active_processes,
        active_processes_truncated,
        returned_projects: summaries.len(),
        total_projects,
        projects_truncated: summaries.len() < total_projects,
        aggregate_mailbox_state_counts,
        projects: summaries,
    };
    snapshot.commit().map_err(|error| error.to_string())?;
    Ok(summary)
}

const FLEET_MAX_LEDGER_CANDIDATES: usize = 10_000;
const FLEET_MAX_SCAN_DEPTH: usize = 8;

#[derive(Debug, Serialize)]
pub(crate) struct FleetStatus {
    pub(crate) format: &'static str,
    pub(crate) format_version: u32,
    pub(crate) root: String,
    pub(crate) ledger_count: usize,
    pub(crate) totals: core::MailboxStateCounts,
    pub(crate) ledgers: Vec<FleetLedgerSummary>,
    pub(crate) unreadable: Vec<FleetUnreadableLedger>,
}

#[derive(Debug, Serialize)]
pub(crate) struct FleetLedgerSummary {
    pub(crate) path: String,
    pub(crate) summary: HeadlessStatusSummary,
}

#[derive(Debug, Serialize)]
pub(crate) struct FleetUnreadableLedger {
    pub(crate) path: String,
    pub(crate) error: String,
}

/// Find candidate MailSwiftSync ledger files under `root`. A file only
/// qualifies by its `.db` extension; anything that is not actually a
/// MailSwiftSync ledger (an unrelated SQLite file, a stray backup with a
/// different extension) fails to summarize later and is reported in
/// `unreadable` rather than silently skipped, so a misconfigured scan root
/// is visible instead of quietly under-counting. Symlinks are not followed
/// (avoids directory-cycle loops); depth and candidate count are bounded so
/// an unexpectedly large or cyclical tree fails closed instead of running
/// unbounded.
pub(crate) fn discover_ledger_candidates(
    root: &std::path::Path,
) -> Result<Vec<std::path::PathBuf>, String> {
    let mut found = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0_usize)];
    while let Some((dir, depth)) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .map_err(|error| format!("could not read {}: {error}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!("could not read an entry under {}: {error}", dir.display())
            })?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
            if file_type.is_dir() {
                if depth < FLEET_MAX_SCAN_DEPTH {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            if path.extension().is_some_and(|extension| extension == "db") {
                found.push(path);
                if found.len() > FLEET_MAX_LEDGER_CANDIDATES {
                    return Err(format!(
                        "more than {FLEET_MAX_LEDGER_CANDIDATES} candidate ledger files found under {}; narrow the scan directory",
                        root.display()
                    ));
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Aggregate secret-free status across every MailSwiftSync ledger found
/// under `root`, for operators sharding a large migration across multiple
/// instances (see the "Scaling large migrations" wiki page). This is
/// read-only and never takes an instance lock, so it is safe to run
/// alongside live shards; it reuses the exact same summary `status
/// --summary` produces for each ledger it finds.
pub(crate) fn fleet_status(root: &std::path::Path) -> Result<FleetStatus, String> {
    let candidates = discover_ledger_candidates(root)?;
    let mut ledgers = Vec::new();
    let mut unreadable = Vec::new();
    let mut totals = core::MailboxStateCounts::default();
    for path in candidates {
        match headless_status_summary(&path, None) {
            Ok(summary) => {
                let aggregate = summary.aggregate_mailbox_state_counts;
                totals.total += aggregate.total;
                totals.ready += aggregate.ready;
                totals.running += aggregate.running;
                totals.verified += aggregate.verified;
                totals.needs_review += aggregate.needs_review;
                ledgers.push(FleetLedgerSummary {
                    path: path.display().to_string(),
                    summary,
                });
            }
            Err(error) => unreadable.push(FleetUnreadableLedger {
                path: path.display().to_string(),
                error,
            }),
        }
    }
    Ok(FleetStatus {
        format: FLEET_STATUS_FORMAT,
        format_version: AUTOMATION_FORMAT_VERSION,
        root: root.display().to_string(),
        ledger_count: ledgers.len(),
        totals,
        ledgers,
        unreadable,
    })
}

pub(crate) fn headless_recover(
    state_path: &std::path::Path,
) -> Result<HeadlessRecoveryResult, String> {
    let store = core::StateStore::open(state_path).map_err(|error| error.to_string())?;
    let processes = store
        .active_processes()
        .map_err(|error| error.to_string())?;
    let mut unverified = Vec::new();
    for process in &processes {
        if process.pid > 0 && recorded_process_matches(process) {
            terminate_recorded_process_group(process);
            if recorded_process_matches(process) {
                unverified.push(process.clone());
            }
        } else if recorded_process_is_gone(process) {
            // The owned process already exited (for example after the
            // Linux parent-death signal). There is nothing left to signal,
            // and retaining the stale PID would wedge recovery forever.
        } else {
            unverified.push(process.clone());
        }
    }
    let recovered_jobs = store
        .recover_abandoned_jobs_preserving(&unverified)
        .map_err(|error| error.to_string())?;
    if unverified.is_empty() {
        crate::cleanup_reconciled_secret_directories(&secret_runtime_base()).map_err(|error| {
            format!(
                "jobs were recovered, but residual credential cleanup failed; sensitive temporary files may remain: {error}"
            )
        })?;
    } else {
        cleanup_stale_secret_directories(&secret_runtime_base()).map_err(|error| {
            format!(
                "jobs were recovered, but stale credential cleanup failed; sensitive temporary files may remain: {error}"
            )
        })?;
    }
    Ok(HeadlessRecoveryResult {
        recovered_jobs,
        preserved_processes: unverified.len(),
    })
}

/// A failed headless run and the process exit status that reports it.
/// Automation distinguishes a pass that needs another delta (3), a
/// verification difference (4), and operator attention (5) from other
/// failures (1).
#[derive(Debug)]
pub(crate) struct HeadlessFailure {
    pub(crate) code: i32,
    pub(crate) message: String,
}

impl From<String> for HeadlessFailure {
    fn from(message: String) -> Self {
        Self { code: 1, message }
    }
}

impl From<&str> for HeadlessFailure {
    fn from(message: &str) -> Self {
        Self::from(message.to_owned())
    }
}

/// Exit status and description for a live run that ended unverified.
fn unverified_exit_status(state: Option<&str>) -> (i32, &'static str) {
    match state {
        Some("delta_required") => (3, "delta required (exit status 3)"),
        Some("verification_difference") => (4, "verification difference (exit status 4)"),
        Some("attention") => (5, "operator attention (exit status 5)"),
        _ => (1, "unresolved (exit status 1)"),
    }
}

/// Run the existing durable controller without constructing an egui window.
/// A live invocation always performs a fresh dry preflight first, so this
/// path cannot promote credentials or a plan left over from another process.
pub(crate) fn headless_execute_with_credentials(
    state_path: &std::path::Path,
    live: bool,
    credentials: Option<HeadlessCredentials>,
    diagnostic_log: Option<&std::path::Path>,
    reopen_reason: Option<&str>,
    acknowledge_destination_loss: bool,
    acknowledge_ambiguous_mailbox_identity: bool,
) -> Result<String, HeadlessFailure> {
    // Use the same startup recovery as the GUI, but pass the ledger path as
    // data instead of mutating process-global environment state.
    let mut app =
        App::try_from_state_path(Some(state_path)).map_err(|failure| failure.to_string())?;
    if let Some(directory) = diagnostic_log {
        app.diagnostic_logger = Some(std::sync::Arc::new(crate::DiagnosticLogger::create(
            directory,
        )?));
        eprintln!(
            "WARNING: opt-in diagnostic logs are owner-only and bounded, but are plaintext and may retain provider, mailbox, and folder metadata. Review and securely remove them after troubleshooting."
        );
    }
    if let Some(credentials) = credentials {
        app.form.source_password = credentials.source;
        app.form.destination_password = credentials.destination;
    }
    if !app.persistence_available {
        return Err("durable SQLite state is unavailable; execution is blocked".into());
    }
    if !app.profile_available {
        return Err("saved migration profile is unavailable; repair it before execution".into());
    }
    if app.process_review_required {
        return Err(
            "recorded process ownership could not be verified; run `recover` and review the host before retrying"
                .into(),
        );
    }
    if !app.queue.is_empty() {
        return Err(
            "headless single-mailbox execution refuses a restored batch queue; use the GUI for batch admission or an explicit batch supervisor"
                .into(),
        );
    }

    if live {
        let identity_ack_required = crate::controller::mailbox_identity_acknowledgement_required(
            &app.form.profile.source_host,
            &app.form.profile.source_user,
            &app.form.profile.destination_host,
            &app.form.profile.destination_user,
            app.source_capabilities
                .as_ref()
                .zip(app.destination_capabilities.as_ref()),
        );
        if identity_ack_required && !acknowledge_ambiguous_mailbox_identity {
            return Err(HeadlessFailure::from(
                "live run refused: account identity evidence is ambiguous; review the source and destination mailboxes and rerun with --acknowledge-ambiguous-mailbox-identity",
            ));
        }
        // The command line is the confirmation for unattended runs; a plan
        // that may remove destination state needs its own explicit flag,
        // checked before any preflight work.
        let policy = app.form.profile.destination_mutation_policy();
        eprintln!("Destination mutation policy: {}", policy.warning());
        if policy.may_remove_destination_state() && !acknowledge_destination_loss {
            return Err(HeadlessFailure::from(format!(
                "live run refused: {} Re-run with --acknowledge-destination-loss to proceed.",
                policy.warning()
            )));
        }
    }
    if live && crate::runner::automap_blocks_live_certification(&app.form) {
        return Err("headless live requires independent message-verification evidence; imapsync automapping is not replayable from an immutable mapping snapshot. Disable automap and retry".into());
    }

    if let Some(project_id) = app.project_id.clone() {
        let project = app
            .store
            .project(&project_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "headless execution project no longer exists".to_owned())?;
        if project.phase == core::Phase::Complete {
            if !live {
                return Err(
                    "completed projects are immutable; request an explicit live reopen with --reopen-reason"
                        .into(),
                );
            }
            let mailbox_count = app
                .store
                .mailbox_state_counts(&project_id)
                .map_err(|error| error.to_string())?
                .total;
            if mailbox_count != 1 {
                return Err(HeadlessFailure::from(format!(
                    "headless incremental reopen requires exactly one mailbox; durable project contains {mailbox_count}"
                )));
            }
            let reason = reopen_reason.ok_or_else(|| {
                "completed projects require --reopen-reason before another headless live pass"
                    .to_owned()
            })?;
            app.store
                .reopen_project(&project_id, reason)
                .map_err(|error| {
                    format!("could not reopen completed project for incremental sync: {error}")
                })?;
            app.refresh_ui_snapshot_now();
        } else if reopen_reason.is_some() {
            return Err("--reopen-reason is only valid when reopening a completed project".into());
        }
    } else if reopen_reason.is_some() {
        return Err("--reopen-reason requires an existing completed project".into());
    }

    app.form.dry_run = true;
    app.start();
    wait_for_headless_controller(&mut app)?;
    let project_id = app
        .project_id
        .as_deref()
        .ok_or_else(|| {
            format!(
                "preflight did not create a durable mailbox: {}",
                app.status.text
            )
        })?
        .to_owned();
    let job_id = app
        .job_id
        .as_deref()
        .ok_or_else(|| {
            format!(
                "preflight did not create a durable mailbox: {}",
                app.status.text
            )
        })?
        .to_owned();
    let mailbox_count = app
        .store
        .mailbox_state_counts(&project_id)
        .map_err(|error| error.to_string())?
        .total;
    if mailbox_count != 1 {
        return Err(HeadlessFailure::from(format!(
            "headless execution requires exactly one mailbox; durable project contains {mailbox_count}"
        )));
    }
    let preflight_state = app
        .store
        .mailbox_state(&job_id)
        .map_err(|error| error.to_string())?;
    if preflight_state.as_deref() != Some("ready") {
        return Err(HeadlessFailure::from(format!(
            "preflight did not produce a runnable mailbox (state={:?}, status={})",
            preflight_state, app.status.text
        )));
    }
    if !live {
        return Ok(format!(
            "Headless preflight completed for project {project_id}, mailbox {job_id}."
        ));
    }

    // This is the explicit command-line live confirmation. The plan and
    // credential fingerprint were captured by the just-completed preflight;
    // start() still revalidates both before launching an engine.
    app.form.dry_run = false;
    app.live_confirmed = true;
    app.mailbox_identity_acknowledged = acknowledge_ambiguous_mailbox_identity;
    app.live_confirmation_plan = Some(plan_fingerprint_digest(&app.form.plan_fingerprint()));
    app.start();
    wait_for_headless_controller(&mut app)?;
    let final_state = app
        .store
        .mailbox_state(&job_id)
        .map_err(|error| error.to_string())?;
    if !matches!(
        final_state.as_deref(),
        Some("verified") | Some("verified_with_exceptions")
    ) {
        let (code, exit_hint) = unverified_exit_status(final_state.as_deref());
        // The durable run detail carries the reason an operator needs (for
        // example a ledger rejection or verifier limit); the status line alone
        // only says that review is required.
        let run_detail = latest_run_detail_suffix(
            app.store
                .latest_run(&job_id)
                .map(|run| run.map(|run| run.detail)),
        );
        return Err(HeadlessFailure {
            code,
            message: format!(
                "live migration did not reach a verified terminal state: {exit_hint}; state={:?}, status={}{run_detail}",
                final_state, app.status.text
            ),
        });
    }
    Ok(format!(
        "Headless live migration completed for project {project_id}, mailbox {job_id}; state={}.",
        final_state.unwrap_or_default()
    ))
}

/// Execute only the requested durable batch jobs. This is the automation
/// boundary for selective remediation: unknown IDs are rejected rather than
/// silently broadening a repair run to the whole queue.
pub(crate) fn headless_batch_execute_selected(
    state_path: &std::path::Path,
    live: bool,
    requested_ids: Option<&HashSet<String>>,
    acknowledge_destination_loss: bool,
    acknowledge_ambiguous_mailbox_identity: bool,
    acknowledge_ambiguous_destination_case: bool,
    diagnostic_log: Option<&std::path::Path>,
) -> Result<String, String> {
    headless_batch_execute_selected_inner(
        state_path,
        live,
        requested_ids,
        acknowledge_destination_loss,
        acknowledge_ambiguous_mailbox_identity,
        acknowledge_ambiguous_destination_case,
        diagnostic_log,
        None,
        None,
        None,
        None,
        None,
        None,
    )
}

/// Run one durable batch mailbox of `project_id` for the control-plane
/// worker agent. Raising `stop` (the agent lost its lease) cancels the run;
/// the call then drains the controller and returns an error.
// Keep the independent, plan-bound operator acknowledgements explicit at this
// execution boundary; combining them would allow one risk decision to satisfy another.
#[allow(clippy::too_many_arguments)]
pub(crate) fn headless_worker_execute(
    state_path: &std::path::Path,
    project_id: &str,
    job_id: &str,
    expected_plan_sha256: &str,
    safe_deadline: std::time::Instant,
    acknowledge_destination_loss: bool,
    acknowledge_ambiguous_mailbox_identity: bool,
    acknowledge_ambiguous_destination_case: bool,
    stop: &AtomicBool,
) -> Result<String, String> {
    let requested = HashSet::from([job_id.to_owned()]);
    headless_batch_execute_selected_inner(
        state_path,
        true,
        Some(&requested),
        acknowledge_destination_loss,
        acknowledge_ambiguous_mailbox_identity,
        acknowledge_ambiguous_destination_case,
        None,
        Some(project_id),
        None,
        None,
        Some(stop),
        Some(expected_plan_sha256),
        Some(safe_deadline),
    )
}

fn headless_batch_execute_project(
    state_path: &std::path::Path,
    project_id: &str,
    acknowledge_destination_loss: bool,
    acknowledge_ambiguous_mailbox_identity: bool,
    acknowledge_ambiguous_destination_case: bool,
) -> Result<String, HeadlessBatchError> {
    let mut instance_owned = false;
    match headless_batch_execute_selected_inner(
        state_path,
        true,
        None,
        acknowledge_destination_loss,
        acknowledge_ambiguous_mailbox_identity,
        acknowledge_ambiguous_destination_case,
        None,
        Some(project_id),
        None,
        Some(&mut instance_owned),
        None,
        None,
        None,
    ) {
        Err(_message) if instance_owned => Err(HeadlessBatchError::InstanceOwned),
        Err(message) => Err(HeadlessBatchError::Message(message)),
        Ok(message) => Ok(message),
    }
}

#[derive(Debug)]
enum HeadlessBatchError {
    InstanceOwned,
    Message(String),
}

impl std::fmt::Display for HeadlessBatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InstanceOwned => {
                formatter.write_str("another MailSwiftSync controller owns the ledger")
            }
            Self::Message(message) => formatter.write_str(message),
        }
    }
}

/// Run the approved cutover stage only if it is still the same stage after
/// acquiring the App's exclusive ledger lock. The CLI's earlier read is for
/// actionable diagnostics; this locked recheck closes the intervening race.
pub(crate) fn headless_cutover_batch_execute(
    state_path: &std::path::Path,
    acknowledge_destination_loss: bool,
    acknowledge_ambiguous_mailbox_identity: bool,
    acknowledge_ambiguous_destination_case: bool,
    project_id: &str,
    expected_stage: core::CutoverStage,
) -> Result<String, String> {
    headless_batch_execute_selected_inner(
        state_path,
        true,
        None,
        acknowledge_destination_loss,
        acknowledge_ambiguous_mailbox_identity,
        acknowledge_ambiguous_destination_case,
        None,
        None,
        Some((project_id, expected_stage)),
        None,
        None,
        None,
        None,
    )
}

/// Validate the durable cutover conditions required before launching a
/// mailbox pass. Both the CLI's diagnostic check and the worker's
/// lock-held admission check use this function so their safety rules cannot
/// drift apart.
pub(crate) fn validate_cutover_run_admission(
    workflow: &core::CutoverWorkflow,
    expected_stage: core::CutoverStage,
) -> Result<(), String> {
    if workflow.stage != expected_stage {
        return Err("workflow stage changed since cutover admission".into());
    }
    if workflow.approved_by.is_none() {
        return Err("explicit operator approval is required".into());
    }
    if workflow.stage == core::CutoverStage::Completed {
        return Err("workflow is already complete".into());
    }
    crate::core::validate_cutover_run_stage(
        workflow.stage.as_str(),
        workflow.stage.as_str(),
        workflow.source_quiescence_at.as_deref(),
    )
    .map_err(|error| match workflow.stage {
        core::CutoverStage::FinalDelta => format!(
            "{error}; confirm delivery and mailbox edits are paused, then record a fresh attestation before Final Delta"
        ),
        _ => error,
    })?;
    let scheduled_at = workflow
        .scheduled_at
        .parse::<jiff::Timestamp>()
        .map_err(|_| "scheduled_at is not RFC 3339".to_owned())?;
    if scheduled_at > jiff::Timestamp::now() {
        return Err("scheduled time has not arrived".into());
    }
    if let Some(window) = workflow.maintenance_window.as_deref() {
        let window = MaintenanceWindow::parse(window)
            .map_err(|_| "durable maintenance window is invalid".to_owned())?;
        if !window.contains_now() {
            return Err("current time is outside the approved maintenance window".into());
        }
    }
    Ok(())
}

fn ensure_worker_execution_window(
    stop: Option<&AtomicBool>,
    deadline: Option<std::time::Instant>,
) -> Result<(), String> {
    if stop.is_some_and(|stop| stop.load(Ordering::Acquire)) {
        return Err(STOPPED_BEFORE_COMPLETION.into());
    }
    if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
        return Err("the worker lease safe execution window expired before engine startup".into());
    }
    Ok(())
}

/// Verify the approved digest against the durable row while the caller owns
/// the ledger's exclusive instance lock.
pub(crate) fn verify_worker_plan_digest(
    store: &core::StateStore,
    project_id: &str,
    job_id: &str,
    expected_digest: &str,
) -> Result<(), String> {
    let rows = store
        .queue_plans(project_id, &[job_id.to_owned()])
        .map_err(|error| {
            format!("could not re-read the worker plan under the ledger lock: {error}")
        })?;
    let row = rows.first().ok_or_else(|| {
        format!("the worker ledger has no mailbox {job_id} in project {project_id}")
    })?;
    let actual_digest = crate::controller::batch_admission::row_plan_sha256(
        row.config.as_deref(),
        row.row_overrides.as_deref(),
    );
    if actual_digest != expected_digest {
        return Err(
            "the local plan for this mailbox differs from the approved plan; no migration was started"
                .into(),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // Keeps the supervisor's typed ownership signal local.
fn headless_batch_execute_selected_inner(
    state_path: &std::path::Path,
    live: bool,
    requested_ids: Option<&HashSet<String>>,
    acknowledge_destination_loss: bool,
    acknowledge_ambiguous_mailbox_identity: bool,
    acknowledge_ambiguous_destination_case: bool,
    diagnostic_log: Option<&std::path::Path>,
    queue_project_override: Option<&str>,
    cutover_guard: Option<(&str, core::CutoverStage)>,
    instance_owned: Option<&mut bool>,
    stop: Option<&AtomicBool>,
    expected_plan_sha256: Option<&str>,
    execution_deadline: Option<std::time::Instant>,
) -> Result<String, String> {
    let mut app = App::try_from_state_path_for_project(Some(state_path), queue_project_override)
        .map_err(|failure| failure.to_string())?;
    app.bulk_destination_case_acknowledged = acknowledge_ambiguous_destination_case;
    app.bulk_mailbox_identity_acknowledged = acknowledge_ambiguous_mailbox_identity;
    if app.instance_lock_busy {
        if let Some(instance_owned) = instance_owned {
            *instance_owned = true;
        }
        return Err(
            "durable state is unavailable because another controller owns the ledger".into(),
        );
    }
    if let Some(directory) = diagnostic_log {
        app.diagnostic_logger = Some(std::sync::Arc::new(crate::DiagnosticLogger::create(
            directory,
        )?));
        eprintln!(
            "WARNING: opt-in batch diagnostic logs are owner-only and bounded, but are plaintext and may retain provider, mailbox, and folder metadata. Review and securely remove them after troubleshooting."
        );
    }
    if !app.persistence_available {
        return Err("durable SQLite state is unavailable; batch execution is blocked".into());
    }
    if app.process_review_required {
        return Err(
            "recorded process ownership could not be verified; run `recover` and review the host before retrying"
                .into(),
        );
    }
    let Some(project_id) = app.queue.project_id().map(str::to_owned) else {
        return Err(
            "no durable batch queue was restored; import and validate the batch in the GUI before using headless batch execution"
                .into(),
        );
    };
    if let Some((expected_project_id, expected_stage)) = cutover_guard {
        if project_id != expected_project_id {
            return Err(
                "cutover run refused: the locked durable queue belongs to a different project"
                    .into(),
            );
        }
        let workflow = app
            .store
            .cutover_workflow(&project_id)
            .map_err(|error| {
                format!(
                    "cutover run refused: could not re-read workflow under the ledger lock: {error}"
                )
            })?
            .ok_or_else(|| {
                "cutover run refused: workflow disappeared before locked admission".to_owned()
            })?;
        validate_cutover_run_admission(&workflow, expected_stage)
            .map_err(|error| format!("cutover run refused: {error}"))?;
    }
    if requested_ids.is_some_and(HashSet::is_empty) {
        return Err("selective remediation requested zero mailbox IDs; refusing success".into());
    }
    let mut queue_rows = Vec::new();
    app.store
        .queue_durable_scan(&project_id, |row| queue_rows.push(row))
        .map_err(|error| error.to_string())?;
    if let Some(expected_digest) = expected_plan_sha256 {
        ensure_worker_execution_window(stop, execution_deadline)?;
        let requested_ids =
            requested_ids.ok_or("worker execution requires exactly one leased mailbox")?;
        if requested_ids.len() != 1 {
            return Err("worker execution requires exactly one leased mailbox".into());
        }
        let job_id = requested_ids.iter().next().expect("one requested mailbox");
        verify_worker_plan_digest(&app.store, &project_id, job_id, expected_digest)?;
    }
    if let Some(requested_ids) = requested_ids {
        let known = queue_rows
            .iter()
            .map(|row| row.id.as_str())
            .collect::<HashSet<_>>();
        let unknown = requested_ids
            .iter()
            .filter(|job_id| !known.contains(job_id.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            return Err(format!(
                "selective remediation includes mailbox ID(s) outside the durable batch: {}",
                unknown.join(", ")
            ));
        }
    }
    app.bulk_retry_scope = BulkRetryScope::Automation;
    let attention_reasons = app
        .store
        .mailbox_attention_reasons(&project_id)
        .map_err(|error| error.to_string())?;
    let eligible_ids: HashSet<String> = queue_rows
        .iter()
        .filter_map(|row| {
            if requested_ids.is_some_and(|ids| !ids.contains(&row.id)) {
                return None;
            }
            let reason = attention_reasons.get(&row.id).copied();
            app.bulk_retry_scope
                .includes_automation(&row.durable_state, reason)
                .then_some(row.id.clone())
        })
        .collect();
    if let Some(requested_ids) = requested_ids {
        let ineligible = requested_ids
            .iter()
            .filter(|job_id| !eligible_ids.contains(*job_id))
            .cloned()
            .collect::<Vec<_>>();
        if !ineligible.is_empty() {
            return Err(format!(
                "selective remediation includes mailbox ID(s) that are not automation-safe in the current retry scope: {}",
                ineligible.join(", ")
            ));
        }
    }
    app.bulk_selected_ids = eligible_ids;
    if live {
        let removing = queue_rows
            .iter()
            .filter(|row| app.bulk_selected_ids.contains(&row.id) && row.destructive)
            .count();
        if removing > 0 {
            eprintln!(
                "Destination mutation policy: {removing} selected mailbox(es) use destination mirror or --delete2; destination-only messages/mailboxes may be removed or replaced."
            );
            if !acknowledge_destination_loss {
                return Err(format!(
                    "batch live run refused: {removing} selected mailbox(es) may remove destination-only mail. Re-run with --acknowledge-destination-loss to proceed."
                ));
            }
        }
    }
    if app.bulk_selected_ids.is_empty() {
        return Err(
            "no automation-safe batch work is queued; operator-review and verification-difference rows were not retried"
                .into(),
        );
    }
    ensure_worker_execution_window(stop, execution_deadline)?;
    app.form.dry_run = true;
    app.bulk_mode = BatchExecutionMode::Preflight;
    app.start_bulk();
    wait_for_batch_admission_until(&mut app, stop)?;
    if app.receiver.is_none() {
        return Err(format!(
            "batch preflight was not admitted; refusing success: {}",
            app.bulk_message
        ));
    }
    wait_for_headless_controller_until(&mut app, stop)?;
    if app.queue.project_id() != Some(project_id.as_str()) {
        return Err(format!(
            "batch preflight lost its durable project: {}",
            app.bulk_message
        ));
    }
    let job_ids = queue_rows
        .iter()
        .filter(|row| app.bulk_selected_ids.contains(&row.id))
        .map(|row| row.id.clone())
        .collect::<Vec<_>>();
    if job_ids.is_empty() {
        return Err(
            "batch preflight resolved zero selected durable mailbox IDs; refusing success".into(),
        );
    }
    let states = app
        .store
        .batch_admission_states(&project_id, &job_ids)
        .map_err(|error| error.to_string())?;
    if states.iter().any(|state| state.state != "ready") {
        return Err(format!(
            "batch preflight did not make every mailbox runnable (states: {})",
            states
                .iter()
                .map(|state| format!("{}={}", state.job_id, state.state))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !live {
        return Ok(format!(
            "Headless batch preflight completed for project {project_id}; {} mailbox(es) are ready.",
            job_ids.len()
        ));
    }

    if stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
        return Err(STOPPED_BEFORE_COMPLETION.into());
    }
    ensure_worker_execution_window(stop, execution_deadline)?;
    app.form.dry_run = false;
    app.bulk_mode = BatchExecutionMode::Live;
    app.bulk_live_confirmed = true;
    app.start_bulk();
    wait_for_batch_admission_until(&mut app, stop)?;
    if app.receiver.is_none() {
        return Err(format!(
            "batch live execution was not admitted; refusing success: {}",
            app.bulk_message
        ));
    }
    let live_project_id = app.queue.project_id().ok_or_else(|| {
        "batch live execution lost its durable project; refusing success".to_owned()
    })?;
    if live_project_id != project_id {
        return Err(
            "batch live promotion changed the durable project identity; refusing success".into(),
        );
    }
    wait_for_headless_controller_until(&mut app, stop)?;
    let final_selected = app
        .store
        .batch_admission_states(&project_id, &job_ids)
        .map_err(|error| error.to_string())?;
    if final_selected.is_empty() {
        return Err(
            "headless batch live run resolved zero selected durable mailbox states; refusing success"
                .into(),
        );
    }
    if final_selected.len() != job_ids.len() {
        return Err(format!(
            "headless batch live run returned {} mailbox state(s) for {} selected mailbox(es); refusing success",
            final_selected.len(),
            job_ids.len()
        ));
    }
    let unresolved = final_selected
        .iter()
        .filter(|mailbox| !mailbox.verified_terminal)
        .map(|mailbox| format!("{}={}", mailbox.job_id, mailbox.state))
        .collect::<Vec<_>>();
    if !unresolved.is_empty() {
        return Err(format!(
            "headless batch live run left unresolved mailbox(es): {}",
            unresolved.join(", ")
        ));
    }
    Ok(format!(
        "Headless batch live migration completed for project {project_id}; {} mailbox(es) reached verified terminal states.",
        job_ids.len()
    ))
}

/// Foreground supervisor for an already admitted durable batch. The loop is
/// intentionally conservative: it only selects automation-safe rows and
/// leaves Attention/verification-difference rows for an operator. A zero
/// idle-poll limit keeps watching for work; a non-zero limit makes a one-shot
/// invocation terminate after the requested quiet period. An optional
/// `maintenance_window` additionally confines new batch passes to a
/// time-of-day (and optionally day-of-week) range: outside the window the
/// loop only waits and re-checks the clock rather than admitting new work, so
/// a batch already admitted before the window closes is not abandoned
/// mid-run. Being outside the window counts toward the same idle-poll limit
/// as having no actionable work, so a `max_idle_polls`-bounded invocation
/// (for example one launched by an external scheduler at the start of each
/// window) still terminates instead of running through every future window;
/// a continuous (`max_idle_polls == 0`) invocation instead just waits for the
/// window to reopen.
/// Longest wait before retrying a project whose pass keeps failing.
const SUPERVISOR_MAX_PROJECT_BACKOFF: Duration = Duration::from_secs(60 * 60);

/// Retry state for a project whose last batch pass failed.
#[derive(Clone, Copy, Debug)]
struct ProjectBackoff {
    failures: u32,
    retry_at: std::time::Instant,
}

/// Exponential, capped delay before a failing project is tried again.
fn supervisor_backoff_delay(poll_interval: Duration, failures: u32) -> Duration {
    let base = poll_interval.max(Duration::from_secs(1));
    let doublings = failures.saturating_sub(1).min(16);
    base.saturating_mul(1 << doublings)
        .min(SUPERVISOR_MAX_PROJECT_BACKOFF)
}

/// The next actionable project in a round-robin order, skipping projects that
/// are waiting out a failure backoff. Completed mailboxes remain actionable
/// for recurring delta passes, so always starting at the oldest project would
/// let a healthy project starve every later project indefinitely.
fn next_supervised_project<'a>(
    candidates: &'a [String],
    backoff: &std::collections::HashMap<String, ProjectBackoff>,
    now: std::time::Instant,
    last_served: Option<&str>,
) -> Option<&'a str> {
    if candidates.is_empty() {
        return None;
    }
    let start = last_served
        .and_then(|last| candidates.iter().position(|project| project == last))
        .map_or(0, |index| (index + 1) % candidates.len());
    (0..candidates.len()).find_map(|offset| {
        let project = &candidates[(start + offset) % candidates.len()];
        if backoff
            .get(project)
            .is_none_or(|entry| entry.retry_at <= now)
        {
            Some(project.as_str())
        } else {
            None
        }
    })
}

pub(crate) fn headless_supervise(
    state_path: &std::path::Path,
    poll_interval: Duration,
    max_idle_polls: usize,
    maintenance_window: Option<MaintenanceWindow>,
    acknowledge_destination_loss: bool,
    acknowledge_ambiguous_mailbox_identity: bool,
    acknowledge_ambiguous_destination_case: bool,
) -> Result<String, String> {
    let mut idle_polls = 0_usize;
    let mut completed_passes = 0_usize;
    let mut failed_passes = 0_usize;
    let mut last_failure: Option<String> = None;
    // A project whose pass fails (for example an unreachable source server)
    // must not monopolize the supervisor: back it off and serve the next
    // actionable project instead of exiting or retrying it in a tight loop.
    let mut backoff = std::collections::HashMap::<String, ProjectBackoff>::new();
    let mut last_served_project: Option<String> = None;
    // Full ledger validation is expensive at fleet scale. Reuse the validated
    // read-only connection during idle polls, but invalidate it if the ledger
    // path is replaced/restored. It is dropped before each migration pass and
    // reopened (with full validation) afterward.
    let mut poll_store: Option<core::StateStore> = None;
    let stopped = |reason: String, completed: usize, failed: usize, last: &Option<String>| {
        if failed == 0 {
            Ok(format!(
                "{reason}; completed {completed} batch pass(es). Operator-review rows were left untouched."
            ))
        } else {
            Err(format!(
                "{reason}; completed {completed} batch pass(es) and {failed} failed; last failure: {}",
                last.as_deref().unwrap_or("unknown")
            ))
        }
    };
    loop {
        // Checked before `headless_status` so a closed window costs nothing
        // beyond the wall-clock check itself.
        if let Some(window) = &maintenance_window
            && !window.contains_now()
        {
            idle_polls = idle_polls.saturating_add(1);
            if max_idle_polls != 0 && idle_polls >= max_idle_polls {
                return stopped(
                    format!(
                        "Migration supervisor stopped after {idle_polls} poll(s) outside the configured maintenance window"
                    ),
                    completed_passes,
                    failed_passes,
                    &last_failure,
                );
            }
            thread::sleep(poll_interval);
            continue;
        }
        if let Some(store) = poll_store.as_ref() {
            match store.database_path_matches(state_path) {
                Ok(true) => {}
                Ok(false) => poll_store = None,
                Err(error) => return Err(error.to_string()),
            }
        }
        if poll_store.is_none() {
            match core::StateStore::open_readonly(state_path) {
                Ok(store) => poll_store = Some(store),
                Err(error) if supervisor_should_retry_storage_error(&error) => {
                    eprintln!(
                        "Migration supervisor waiting for transient SQLite contention: {error}"
                    );
                    thread::sleep(poll_interval);
                    continue;
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        let Some(store) = poll_store.as_ref() else {
            return Err("migration supervisor could not retain its validated ledger reader".into());
        };
        let candidates = match store.projects_with_automation_safe_batch_work() {
            Ok(projects) => projects,
            Err(error) if supervisor_should_retry_storage_error(&error) => {
                poll_store = None;
                eprintln!("Migration supervisor waiting for transient SQLite contention: {error}");
                thread::sleep(poll_interval);
                continue;
            }
            Err(error) => return Err(error.to_string()),
        };
        // Forget backoff for projects that no longer have actionable work.
        // A set keeps this linear in the number of projects.
        let actionable = candidates
            .iter()
            .map(String::as_str)
            .collect::<std::collections::HashSet<_>>();
        backoff.retain(|project, _| actionable.contains(project.as_str()));
        let now = std::time::Instant::now();
        let Some(project_id) =
            next_supervised_project(&candidates, &backoff, now, last_served_project.as_deref())
        else {
            idle_polls = idle_polls.saturating_add(1);
            if max_idle_polls != 0 && idle_polls >= max_idle_polls {
                let reason = if candidates.is_empty() {
                    format!("Migration supervisor stopped after {idle_polls} idle poll(s)")
                } else {
                    format!(
                        "Migration supervisor stopped after {idle_polls} poll(s) with every actionable project backing off after failed passes"
                    )
                };
                return stopped(reason, completed_passes, failed_passes, &last_failure);
            }
            let until_retry = backoff
                .values()
                .map(|entry| entry.retry_at.saturating_duration_since(now))
                .min()
                .unwrap_or(poll_interval);
            thread::sleep(
                poll_interval
                    .min(until_retry)
                    .max(Duration::from_millis(100)),
            );
            continue;
        };
        let project_id = project_id.to_owned();
        last_served_project = Some(project_id.clone());
        idle_polls = 0;
        drop(poll_store.take());
        match headless_batch_execute_project(
            state_path,
            &project_id,
            acknowledge_destination_loss,
            acknowledge_ambiguous_mailbox_identity,
            acknowledge_ambiguous_destination_case,
        ) {
            Ok(message) => {
                completed_passes = completed_passes.saturating_add(1);
                backoff.remove(&project_id);
                eprintln!("{message}");
            }
            Err(HeadlessBatchError::InstanceOwned) => {
                eprintln!("Migration supervisor waiting for durable controller ownership");
                thread::sleep(poll_interval);
            }
            Err(HeadlessBatchError::Message(error)) => {
                failed_passes = failed_passes.saturating_add(1);
                let entry = backoff.entry(project_id.clone()).or_insert(ProjectBackoff {
                    failures: 0,
                    retry_at: now,
                });
                entry.failures = entry.failures.saturating_add(1);
                let delay = supervisor_backoff_delay(poll_interval, entry.failures);
                entry.retry_at = std::time::Instant::now() + delay;
                eprintln!(
                    "Migration supervisor pass for project {project_id} failed (attempt {}); retrying it in {}s while other projects continue: {error}",
                    entry.failures,
                    delay.as_secs()
                );
                last_failure = Some(format!("project {project_id}: {error}"));
            }
        }
    }
}

fn supervisor_should_retry_storage_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                rusqlite::ffi::ErrorCode::DatabaseBusy
                    | rusqlite::ffi::ErrorCode::DatabaseLocked
            )
    )
}

pub(crate) fn wait_for_headless_controller(app: &mut App) -> Result<(), String> {
    wait_for_headless_controller_until(app, None)
}

fn wait_for_batch_admission_until(app: &mut App, stop: Option<&AtomicBool>) -> Result<(), String> {
    while app.batch_admission_receiver.is_some() {
        app.poll();
        if stop.is_some_and(|stop| stop.load(Ordering::Acquire))
            && let Some(cancel) = &app.batch_admission_cancel
        {
            cancel.store(true, Ordering::Release);
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Why a run ended early when its caller raised the stop flag.
pub(crate) const STOPPED_BEFORE_COMPLETION: &str =
    "the run was cancelled before completion because its caller asked it to stop";

/// Wait for the controller, cancelling the run once `stop` is raised. The
/// controller is still drained after cancelling, so no engine process
/// outlives the call; the result is then an error, never success.
fn wait_for_headless_controller_until(
    app: &mut App,
    stop: Option<&AtomicBool>,
) -> Result<(), String> {
    let mut stopped = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(7 * 24 * 60 * 60);
    let mut last_debug = std::time::Instant::now();
    // Include every background channel, notably asynchronous keyring
    // loading: `start()` returns while credentials load, and exiting then
    // would report a failed preflight that never ran.
    while app.background_work_pending() {
        app.poll();
        if stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
            // Repeated on every poll: the cancel flag only exists once the
            // batch has started, which can be after the stop was raised.
            stopped = true;
            if let Some(cancel) = &app.cancel_requested {
                cancel.store(true, Ordering::Relaxed);
            }
        }
        if crate::runner::process_supervision_debug_enabled()
            && last_debug.elapsed() >= Duration::from_secs(15)
        {
            eprintln!(
                "[process-debug] headless poll still waiting (running={}, output_lines={}, status={})",
                app.running(),
                app.output.len(),
                app.status.text
            );
            last_debug = std::time::Instant::now();
        }
        if std::time::Instant::now() >= deadline {
            if let Some(cancel) = &app.cancel_requested {
                cancel.store(true, Ordering::Relaxed);
            }
            return Err("headless controller wait exceeded seven days".into());
        }
        thread::sleep(Duration::from_millis(100));
    }
    if app.durability_error || app.durability_recovery_pending {
        let verification_detail = last_verification_detail(&app.output)
            .map(|detail| {
                format!(
                    "; verification detail: {}",
                    crate::truncate_utf8(detail, 2048)
                )
            })
            .unwrap_or_default();
        let durability_detail = last_durability_detail(&app.output)
            .map(|detail| {
                format!(
                    "; durability detail: {}",
                    crate::truncate_utf8(detail, 2048)
                )
            })
            .unwrap_or_default();
        return Err(format!(
            "durable terminal state was not confirmed: {}{verification_detail}{durability_detail}",
            app.status.text
        ));
    }
    if stopped {
        return Err(STOPPED_BEFORE_COMPLETION.into());
    }
    Ok(())
}

fn last_verification_detail(output: &crate::BoundedLineBuffer) -> Option<&str> {
    output
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix("[verification] "))
}

fn last_durability_detail(output: &crate::BoundedLineBuffer) -> Option<&str> {
    output
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix("[durability] "))
}

#[cfg(test)]
mod tests {
    use super::{
        HEADLESS_RUN_DETAIL_LOOKUP_FAILURE_PREFIX, MAX_HEADLESS_RUN_DETAIL_BYTES,
        last_durability_detail, last_verification_detail, latest_run_detail_suffix,
        validate_cutover_run_admission, verify_worker_plan_digest,
    };
    use crate::BoundedLineBuffer;

    fn approved_cutover(stage: crate::core::CutoverStage) -> crate::core::CutoverWorkflow {
        crate::core::CutoverWorkflow {
            project_id: "project".into(),
            stage,
            scheduled_at: jiff::Timestamp::now()
                .checked_add(jiff::SignedDuration::from_mins(-1))
                .unwrap()
                .to_string(),
            maintenance_window: None,
            approved_by: Some("operator".into()),
            approved_at: Some(jiff::Timestamp::now().to_string()),
            external_confirmation: None,
            source_quiescence_operator: Some("operator".into()),
            source_quiescence_evidence: Some("source delivery paused".into()),
            source_quiescence_at: Some(
                jiff::Timestamp::now()
                    .to_zoned_datetime(jiff::tz::TimeZone::UTC)
                    .strftime("%Y-%m-%d %H:%M:%S")
                    .to_string(),
            ),
        }
    }

    #[test]
    fn locked_cutover_admission_rejects_a_stage_changed_after_the_cli_read() {
        let workflow = approved_cutover(crate::core::CutoverStage::FinalDelta);
        let error = validate_cutover_run_admission(&workflow, crate::core::CutoverStage::CatchUp)
            .expect_err("a stale pre-lock stage must not authorize execution");
        assert!(error.contains("workflow stage"));
    }

    #[test]
    fn final_delta_admission_requires_source_quiescence_evidence() {
        let mut workflow = approved_cutover(crate::core::CutoverStage::FinalDelta);
        workflow.source_quiescence_at = None;
        let error =
            validate_cutover_run_admission(&workflow, crate::core::CutoverStage::FinalDelta)
                .expect_err("final delta must not run without a quiescence attestation");
        assert!(error.contains("source-quiescence"));
    }

    #[test]
    fn final_delta_admission_rejects_stale_source_quiescence_attestation() {
        let mut workflow = approved_cutover(crate::core::CutoverStage::FinalDelta);
        workflow.source_quiescence_at = Some(
            jiff::Timestamp::now()
                .checked_add(jiff::SignedDuration::from_mins(-16))
                .unwrap()
                .to_zoned_datetime(jiff::tz::TimeZone::UTC)
                .strftime("%Y-%m-%d %H:%M:%S")
                .to_string(),
        );
        let error =
            validate_cutover_run_admission(&workflow, crate::core::CutoverStage::FinalDelta)
                .expect_err("a stale source-quiescence assertion must not authorize final delta");
        assert!(error.contains("older than 15 minutes"));
    }

    #[test]
    fn final_delta_admission_rejects_future_or_malformed_quiescence_timestamp() {
        let mut workflow = approved_cutover(crate::core::CutoverStage::FinalDelta);
        workflow.source_quiescence_at = Some("not-a-timestamp".into());
        assert!(
            validate_cutover_run_admission(&workflow, crate::core::CutoverStage::FinalDelta)
                .unwrap_err()
                .contains("timestamp is invalid")
        );

        workflow.source_quiescence_at = Some(
            jiff::Timestamp::now()
                .checked_add(jiff::SignedDuration::from_mins(1))
                .unwrap()
                .to_zoned_datetime(jiff::tz::TimeZone::UTC)
                .strftime("%Y-%m-%d %H:%M:%S")
                .to_string(),
        );
        assert!(
            validate_cutover_run_admission(&workflow, crate::core::CutoverStage::FinalDelta)
                .unwrap_err()
                .contains("in the future")
        );
    }

    #[test]
    fn worker_plan_changed_after_approval_read_is_rejected_by_locked_recheck() {
        let directory =
            std::env::temp_dir().join(format!("mss-worker-plan-race-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = directory.join("state.db");
        let store = crate::core::StateStore::open(&path).unwrap();
        let user = "person@example.test";
        let config = format!(
            r#"source_host = "source.example"
destination_host = "destination.example"
destination_user = "{user}"
"#
        );
        let row = crate::core::QueueInsert {
            source_mailbox: user.into(),
            destination_mailbox: user.into(),
            destination_identity: crate::core::destination_identity_from_parts(
                user,
                user,
                "destination.example",
                "",
                "",
            ),
            config: config.clone(),
            batch_plan_config: None,
            row_overrides: None,
            facts: crate::core::QueueRowFacts::default(),
        };
        let (project, ids) = store
            .create_batch_queue(
                "worker race",
                "source.example",
                "destination.example",
                &[row],
            )
            .unwrap();
        let approved = crate::controller::batch_admission::row_plan_sha256(Some(&config), None);

        // Model a second controller changing the row after the approved
        // digest was read but before this worker acquires its exclusive lock.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                r#"UPDATE mailbox_jobs SET row_overrides='destination_user = "changed@example.test"
' WHERE id=?1"#,
                [&ids[0]],
            )
            .unwrap();
        let _exclusive = crate::process::acquire_instance_lock(&path).unwrap();
        let error = verify_worker_plan_digest(&store, &project.id, &ids[0], &approved)
            .expect_err("the lock-held recheck must refuse the changed plan");
        assert!(error.contains("differs from the approved plan"), "{error}");
        assert!(crate::process::acquire_instance_lock_classified(&path).is_err());
        drop(store);
        drop(_exclusive);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn cutover_admission_rejects_a_future_schedule() {
        let mut workflow = approved_cutover(crate::core::CutoverStage::Seed);
        workflow.scheduled_at = jiff::Timestamp::now()
            .checked_add(jiff::SignedDuration::from_hours(1))
            .unwrap()
            .to_string();
        assert!(
            validate_cutover_run_admission(&workflow, crate::core::CutoverStage::Seed)
                .expect_err("future cutover must be refused")
                .contains("scheduled time")
        );
    }

    #[test]
    fn support_references_are_stable_and_namespace_separated() {
        let salt = uuid::Uuid::new_v4().into_bytes();
        let project = super::support_reference(&salt, "project", "same-ledger-id");
        assert_eq!(
            project,
            super::support_reference(&salt, "project", "same-ledger-id")
        );
        assert_ne!(
            project,
            super::support_reference(&salt, "run", "same-ledger-id")
        );
        assert_ne!(
            project,
            super::support_reference(
                &uuid::Uuid::new_v4().into_bytes(),
                "project",
                "same-ledger-id"
            )
        );
        assert!(project.starts_with("project:"));
        assert_eq!(project.len(), "project:".len() + 64);
    }

    #[test]
    fn unverified_live_states_map_to_documented_exit_codes() {
        for (state, code) in [
            (Some("delta_required"), 3),
            (Some("verification_difference"), 4),
            (Some("attention"), 5),
            (Some("failed"), 1),
            (None, 1),
        ] {
            let (actual, hint) = super::unverified_exit_status(state);
            assert_eq!(actual, code);
            assert!(hint.contains(&format!("exit status {code}")));
        }
        let failure = super::HeadlessFailure::from("plain error");
        assert_eq!(failure.code, 1);
    }

    /// `start()` returns while keyring credentials load on another thread.
    /// The headless wait must keep polling until that result is applied.
    #[test]
    fn headless_wait_covers_asynchronous_credential_loading() {
        let state_path = std::env::temp_dir().join(format!(
            "mailswiftsync-headless-wait-{}.db",
            uuid::Uuid::new_v4()
        ));
        let mut app = crate::App::from_state_path(Some(&state_path));
        let (sender, receiver) = std::sync::mpsc::channel();
        app.start_credentials_receiver = Some(receiver);
        let loader = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let _ = sender.send(Err("keyring unavailable".to_owned()));
        });
        let _ = super::wait_for_headless_controller(&mut app);
        loader.join().unwrap();
        assert!(
            app.start_credentials_receiver.is_none(),
            "the wait returned before the credential result was applied"
        );
        assert_eq!(app.status.text, "keyring unavailable");
        drop(app);
        let _ = std::fs::remove_file(&state_path);
        let _ = std::fs::remove_file(state_path.with_extension("lock"));
    }

    #[test]
    fn headless_failure_keeps_the_latest_verification_detail() {
        let mut output = BoundedLineBuffer::new();
        output.push_bounded("[verification] earlier issue".into(), 10, 1024);
        output.push_bounded("engine output".into(), 10, 1024);
        output.push_bounded("[verification] latest issue".into(), 10, 1024);
        assert_eq!(last_verification_detail(&output), Some("latest issue"));
    }

    #[test]
    fn headless_failure_keeps_the_latest_durability_detail() {
        let mut output = BoundedLineBuffer::new();
        output.push_bounded("[durability] earlier issue".into(), 10, 1024);
        output.push_bounded("engine output".into(), 10, 1024);
        output.push_bounded("[durability] latest issue".into(), 10, 1024);

        assert_eq!(last_durability_detail(&output), Some("latest issue"));
    }

    #[test]
    fn headless_failure_reports_run_detail_lookup_errors() {
        let error = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("busy detail".into()),
        );
        let suffix = latest_run_detail_suffix(Err(error));
        assert!(suffix.contains("ledger lookup failed"));
        assert!(suffix.contains("busy detail"));
        assert_eq!(latest_run_detail_suffix(Ok(None)), "");
        assert_eq!(latest_run_detail_suffix(Ok(Some("  ".into()))), "");
        assert_eq!(
            latest_run_detail_suffix(Ok(Some("quota exceeded".into()))),
            "; run detail: quota exceeded"
        );

        let oversized = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("x".repeat(MAX_HEADLESS_RUN_DETAIL_BYTES * 2)),
        );
        let suffix = latest_run_detail_suffix(Err(oversized));
        assert!(
            suffix.len()
                <= HEADLESS_RUN_DETAIL_LOOKUP_FAILURE_PREFIX.len() + MAX_HEADLESS_RUN_DETAIL_BYTES
        );
    }

    #[test]
    fn supervisor_backs_off_a_failing_project_and_serves_the_next() {
        use super::{ProjectBackoff, next_supervised_project, supervisor_backoff_delay};
        use std::time::Duration;
        let candidates = vec!["older".to_owned(), "newer".to_owned()];
        let now = std::time::Instant::now();
        let mut backoff = std::collections::HashMap::new();
        assert_eq!(
            next_supervised_project(&candidates, &backoff, now, None),
            Some("older")
        );
        assert_eq!(
            next_supervised_project(&candidates, &backoff, now, Some("older")),
            Some("newer"),
            "a successful older project must yield to the next eligible project"
        );
        assert_eq!(
            next_supervised_project(&candidates, &backoff, now, Some("newer")),
            Some("older"),
            "round-robin order must wrap after the final candidate"
        );

        backoff.insert(
            "older".to_owned(),
            ProjectBackoff {
                failures: 1,
                retry_at: now + Duration::from_secs(30),
            },
        );
        assert_eq!(
            next_supervised_project(&candidates, &backoff, now, Some("older")),
            Some("newer"),
            "a failing older project must not starve newer work"
        );
        backoff.insert(
            "newer".to_owned(),
            ProjectBackoff {
                failures: 1,
                retry_at: now + Duration::from_secs(30),
            },
        );
        assert_eq!(
            next_supervised_project(&candidates, &backoff, now, Some("newer")),
            None
        );
        assert_eq!(
            next_supervised_project(
                &candidates,
                &backoff,
                now + Duration::from_secs(31),
                Some("newer")
            ),
            Some("older")
        );

        let many_candidates = (0..257)
            .map(|index| format!("project-{index:03}"))
            .collect::<Vec<_>>();
        let many_backoffs = many_candidates
            .iter()
            .take(256)
            .map(|project| {
                (
                    project.clone(),
                    ProjectBackoff {
                        failures: 1,
                        retry_at: now + Duration::from_secs(30),
                    },
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            next_supervised_project(&many_candidates, &many_backoffs, now, None),
            Some("project-256"),
            "a fixed-size candidate prefix must not hide later eligible work"
        );

        let poll = Duration::from_secs(30);
        assert_eq!(supervisor_backoff_delay(poll, 1), Duration::from_secs(30));
        assert_eq!(supervisor_backoff_delay(poll, 3), Duration::from_secs(120));
        assert_eq!(
            supervisor_backoff_delay(poll, 30),
            Duration::from_secs(3600)
        );
        assert_eq!(
            supervisor_backoff_delay(Duration::ZERO, 1),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn supervisor_retries_transient_storage_contention_but_not_corruption() {
        assert!(super::supervisor_should_retry_storage_error(
            &rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("vendor-specific wording".into()),
            )
        ));
        assert!(super::supervisor_should_retry_storage_error(
            &rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_LOCKED),
                None,
            )
        ));
        assert!(!super::supervisor_should_retry_storage_error(
            &rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                Some("database is locked".into()),
            )
        ));
        assert!(!super::supervisor_should_retry_storage_error(
            &rusqlite::Error::InvalidQuery
        ));
    }
}
