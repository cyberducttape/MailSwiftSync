//! Durable migration-control-plane primitives.
//!
//! The GUI may be replaced, but project state and verification evidence remain
//! portable SQLite data. No credentials or message content belong in this store.

use crate::storage::bounded_event_detail;
#[cfg(test)]
use crate::storage::{
    EVENT_DETAIL_TRUNCATION_SUFFIX as DURABLE_EVENT_TRUNCATION_SUFFIX,
    MAX_EVENT_DETAIL_BYTES as MAX_DURABLE_EVENT_DETAIL_BYTES,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use crc32fast::Hasher as Crc32Hasher;
use rusqlite::{Connection, OpenFlags, OptionalExtension, backup, params};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
};
use uuid::Uuid;

mod capabilities;
mod cutover;
mod database;
mod engine;
mod events;
mod evidence;
mod evidence_ops;
mod holds;
pub(crate) use evidence_ops::VerificationOnlyRun;
pub use evidence_ops::{MismatchFilter, MismatchFolderSummary, StoredMismatch};
mod mailboxes;
mod message_extraction;
mod message_staging;
mod message_verification;
mod models;
mod phases;
mod policy;
pub(crate) mod post_migration_report;
pub(crate) mod pre_migration_report;
mod projects;
pub(crate) mod provider_intelligence;
pub(crate) mod provider_runbooks;
mod queries;
mod queue;
mod recovery;
pub(crate) mod recovery_dashboard;
mod recovery_queue;
mod report_export;
pub use report_export::ProjectExportReader;
mod reports;
mod run_queries;
mod runs;
mod stage_sql;
mod state;
mod transfer_passes;
mod verification_limit;
mod waves;
mod webhook_outbox;
pub use capabilities::{
    InboxIdentity, MessageCensus, NamespaceEntry, NamespaceInfo, OversizedCount, ServerCapabilities,
};
pub(crate) use cutover::{CutoverStage, CutoverWorkflow, validate_cutover_run_stage};
pub use engine::Engine;
#[allow(unused_imports)]
pub use evidence::{
    AssuranceLevel, EvidenceDimensionStatus, EvidenceScope, FlagVerification, MailboxAssurance,
    MailboxEvidence, ProjectReportSnapshot, ReportMailboxPage, ReportMailboxSnapshot,
    ReportRunSnapshot, VerificationAcceptance, VerificationDimensions, VerificationEvidence,
    VerificationMethod, VerificationOutcome, coverage_percent,
};
pub use holds::ProjectHold;
pub(crate) use holds::is_project_held;
pub(crate) use message_extraction::{
    ExtractedMessage, ExtractedMessages, MailboxMessageKey, MessageIdentityProvenance,
};
pub(crate) use message_staging::{
    FolderCursor, FolderSnapshot, MessageMetadataStage, MessageStageError, StagedMessageSide,
    durable_stage_path,
};
pub(crate) use message_verification::{
    MessageMismatch, MessageVerification, MismatchSet, MismatchSource, MismatchType,
};
pub use models::{
    ActiveProcess, BatchAdmissionState, BatchChildPlan, MailboxJob, MailboxPage,
    MailboxStateCounts, MailboxStatusPage, Project, ProjectListItem, RunListItem, RunSummary,
};
pub use policy::destination_identity_from_parts;
pub use queue::{
    QueueInsert, QueuePlanRow, QueueRow, QueueRowFacts, QueueSelectionSummary, state_filter_members,
};
pub use recovery_queue::{RecoveryGroup, RecoveryRow};
pub(crate) use runs::{
    RETRY_SCHEDULED_EVENT, VERIFICATION_CAPACITY_EVENT, retry_scheduled_detail,
    verification_capacity_detail,
};
pub(crate) use state::valid_mailbox_transition;
pub use state::{AttentionReason, MailboxState, OperationalState, Phase};
#[allow(unused_imports)]
pub use transfer_passes::{
    EngineCompletionCounters, PassSide, ProjectOperationMetrics, TransferPassCompletion,
    TransferPassFolder, TransferPassIntent, TransferPassRecord, TransferProgressSnapshot,
    folder_digest, sha256_hex,
};
pub use verification_limit::VerificationLimit;
pub use waves::{Wave, WaveSettings, WaveStatus, WaveSummary};
pub const CURRENT_SCHEMA_VERSION: i64 = 43;
pub(crate) const DESTINATION_IDENTITY_SCHEMA_VERSION: i64 = 13;
pub(crate) const MAX_DURABLE_MAILBOX_ROWS: usize = 100_000;

pub(crate) use policy::{
    MAX_PERSISTED_PROFILE_BYTES, MAX_TOTAL_PERSISTED_PROFILE_BYTES, attention_reason_for,
    dovecot_checkpoint_context, dovecot_checkpoint_state, encode_dovecot_checkpoint,
    normalized_destination_identity, normalized_destination_lock_identity,
    valid_dovecot_checkpoint,
};

pub(crate) fn sqlite_i64(value: u64) -> rusqlite::Result<i64> {
    i64::try_from(value).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn valid_generated_oauth_keyring_id(id: &str) -> bool {
    crate::oauth_authorize::is_generated_refresh_credential_id(id)
}

pub(crate) fn sqlite_u64(value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| rusqlite::Error::InvalidQuery)
}

pub(crate) fn sqlite_usize(value: i64) -> rusqlite::Result<usize> {
    usize::try_from(value).map_err(|_| rusqlite::Error::InvalidQuery)
}

pub(crate) fn sqlite_optional_i64(value: Option<u64>) -> rusqlite::Result<Option<i64>> {
    value.map(sqlite_i64).transpose()
}

pub(crate) fn sqlite_optional_u64(value: Option<i64>) -> rusqlite::Result<Option<u64>> {
    value.map(sqlite_u64).transpose()
}

/// A write the ledger refused because it would violate a durable invariant.
/// Unlike storage failures, retrying the same write can never succeed, and
/// the reason is part of the operator-visible error.
#[derive(Debug)]
pub(crate) struct LedgerRejection(pub(crate) std::borrow::Cow<'static, str>);

impl std::fmt::Display for LedgerRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "ledger rejected the write: {}", self.0)
    }
}

impl std::error::Error for LedgerRejection {}

pub(crate) fn ledger_rejection(reason: &'static str) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(LedgerRejection(reason.into())))
}

/// A ledger rejection whose reason is built at runtime, such as a policy
/// check that explains which condition failed.
pub(crate) fn ledger_rejection_owned(reason: String) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(LedgerRejection(reason.into())))
}

/// Whether an error is a deterministic invariant rejection rather than a
/// possibly transient storage failure.
pub(crate) fn is_ledger_rejection(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::ToSqlConversionFailure(inner)
        if inner.is::<LedgerRejection>() || inner.is::<holds::ProjectHeld>())
}

/// Whether opening a ledger may create it. A workspace used before is
/// only ever reopened; creating is reserved for a new workspace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceOpenMode {
    /// Reopen an existing ledger; fail when it is not there.
    ExistingOnly,
    /// Open the ledger, creating an empty one when none exists.
    CreateIfMissing,
}

pub struct StateStore {
    connection: Connection,
    database_identity: Option<database::DatabaseIdentity>,
}

impl StateStore {
    /// Begin a read transaction so a multi-query status projection observes
    /// one committed ledger snapshot even while a controller is writing.
    pub(crate) fn begin_read_snapshot(&self) -> rusqlite::Result<rusqlite::Transaction<'_>> {
        self.connection.unchecked_transaction()
    }

    /// Record an OAuth keyring reference whose ownership has not yet been
    /// attached to the saved profile. The row contains no credential secret.
    pub(crate) fn set_oauth_cleanup_phase(
        &self,
        credential_id: &str,
        phase: &str,
    ) -> rusqlite::Result<()> {
        if !valid_generated_oauth_keyring_id(credential_id)
            || !matches!(phase, "pending" | "stored" | "cleanup_required")
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.connection.execute(
            "INSERT INTO oauth_credential_cleanup(credential_id, phase) VALUES(?1, ?2) ON CONFLICT(credential_id) DO UPDATE SET phase=excluded.phase",
            rusqlite::params![credential_id, phase],
        )?;
        Ok(())
    }

    /// Pending keyring references are retried during the next workspace open.
    pub(crate) fn pending_oauth_cleanup(&self) -> rusqlite::Result<Vec<(String, String)>> {
        let mut statement = self.connection.prepare(
            "SELECT credential_id, phase FROM oauth_credential_cleanup ORDER BY created_at, credential_id",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    pub(crate) fn oauth_cleanup_phase(
        &self,
        credential_id: &str,
    ) -> rusqlite::Result<Option<String>> {
        if !valid_generated_oauth_keyring_id(credential_id) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.connection
            .query_row(
                "SELECT phase FROM oauth_credential_cleanup WHERE credential_id=?1",
                [credential_id],
                |row| row.get(0),
            )
            .optional()
    }

    /// Advance an existing record to explicit review. Unlike the persistence
    /// upsert, this must never resurrect a row cleared by profile attachment.
    pub(crate) fn mark_oauth_cleanup_required(
        &self,
        credential_id: &str,
    ) -> rusqlite::Result<bool> {
        if !valid_generated_oauth_keyring_id(credential_id) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let changed = self.connection.execute(
            "UPDATE oauth_credential_cleanup SET phase='cleanup_required' WHERE credential_id=?1",
            [credential_id],
        )?;
        Ok(changed != 0)
    }

    pub(crate) fn clear_oauth_cleanup_record(&self, credential_id: &str) -> rusqlite::Result<()> {
        if !valid_generated_oauth_keyring_id(credential_id) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.connection.execute(
            "DELETE FROM oauth_credential_cleanup WHERE credential_id=?1",
            [credential_id],
        )?;
        Ok(())
    }

    /// Durable mailbox plans may own OAuth IDs independently of the currently
    /// loaded profile. Their TOML row overrides can escape characters from
    /// the mailbox name, so search for the generated UUID suffix, which is
    /// always preserved literally and uniquely identifies this credential.
    pub(crate) fn oauth_credential_is_referenced_by_queue(
        &self,
        credential_id: &str,
    ) -> rusqlite::Result<bool> {
        if !valid_generated_oauth_keyring_id(credential_id) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let uuid_start = credential_id
            .len()
            .checked_sub(36)
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let uuid_suffix = credential_id
            .get(uuid_start..)
            .ok_or(rusqlite::Error::InvalidQuery)?;
        // Take the write lock up front: upgrading a read transaction after
        // another connection commits fails at once instead of waiting.
        let tx = rusqlite::Transaction::new_unchecked(
            &self.connection,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let queued_reference: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM mailbox_jobs m LEFT JOIN batch_plans p ON p.id=m.batch_plan_id WHERE instr(COALESCE(m.row_overrides,''),?1)>0 OR instr(COALESCE(m.config,p.config,''),?1)>0)",
            [uuid_suffix],
            |row| row.get(0),
        )?;
        if queued_reference {
            tx.commit()?;
            return Ok(true);
        }
        Self::index_pending_run_oauth_snapshots(&tx)?;
        let has_unreadable_snapshot: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM run_oauth_snapshot_index WHERE parse_status IN (0,2))
             OR EXISTS(
                 SELECT 1 FROM runs r LEFT JOIN run_oauth_snapshot_index i ON i.run_id=r.id
                 WHERE i.run_id IS NULL
             )",
            [],
            |row| row.get(0),
        )?;
        if has_unreadable_snapshot {
            // Persist the parsed/uncertain state so future cleanup attempts
            // fail quickly and show the same recoverable ledger condition.
            tx.commit()?;
            return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(
                std::io::Error::other(
                    "OAuth credential ownership is uncertain because a historical run snapshot is unreadable, oversized, or not indexed; review or restore the workspace before cleanup",
                ),
            )));
        }
        let referenced = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM run_oauth_credential_refs WHERE credential_id=?1)",
            [credential_id],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(referenced)
    }

    /// Give every mailbox of a project one completed child run, as a
    /// 100k-row batch has after a pass. Scale benchmarks
    /// need this: presented queue states depend on each row's runs.
    #[cfg(test)]
    pub(crate) fn insert_benchmark_runs_for_test(&self, project_id: &str) -> rusqlite::Result<()> {
        self.connection.execute(
            "INSERT INTO runs(id,project_id,job_id,engine,status) SELECT 'benchmark-'||id, project_id, id, 'imapsync', 'completed' FROM mailbox_jobs WHERE project_id=?1",
            [project_id],
        )?;
        Ok(())
    }
    /// Bulk-load a completed, verified project for export benchmarks: each
    /// mailbox gets `runs_per_mailbox` completed runs carrying a distinct
    /// plan snapshot of realistic size, and exact metadata evidence on the
    /// last one. Plain SQL keeps a 100,000-mailbox fixture to seconds.
    #[cfg(test)]
    pub(crate) fn insert_export_benchmark_fixture_for_test(
        &self,
        project_id: &str,
        mailboxes: usize,
        runs_per_mailbox: usize,
    ) -> rusqlite::Result<()> {
        let tx = self.connection.unchecked_transaction()?;
        {
            let mut job = tx.prepare(
                "INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,destination_identity,state) VALUES(?1,?2,?3,?4,?4,'verified')",
            )?;
            let mut run = tx.prepare(
                "INSERT INTO runs(id,project_id,job_id,engine,phase_at_start,plan_snapshot,status,started_at,finished_at) VALUES(?1,?2,?3,'imapsync','migration',?4,'completed',?5,?5)",
            )?;
            let mut evidence = tx.prepare(
                "INSERT INTO evidence(job_id,verification_method,verification_outcome,source_messages,destination_messages,source_bytes,destination_bytes,unmatched_messages,failed_messages,source_folders,destination_folders,authoritative,run_id) VALUES(?1,'metadata_reconciliation','exact_metadata_match',1000,1000,100000,100000,0,0,5,5,0,?2)",
            )?;
            let padding = "x".repeat(1_800);
            for index in 0..mailboxes {
                let job_id = format!("job-{index}");
                let source = format!("user{index}@source.example");
                let destination = format!("user{index}@destination.example");
                job.execute(params![job_id, project_id, source, destination])?;
                let snapshot = format!(
                    "dry_run = false\n\n[profile]\nname = \"benchmark\"\nsource_user = \"{source}\"\n# {padding}\n"
                );
                let mut last_run = String::new();
                for pass in 0..runs_per_mailbox {
                    last_run = format!("run-{index}-{pass}");
                    let started = format!("2026-10-01 00:{:02}:{:02}", pass % 60, index % 60);
                    run.execute(params![last_run, project_id, job_id, snapshot, started])?;
                }
                evidence.execute(params![job_id, last_run])?;
            }
        }
        tx.commit()
    }
    #[cfg(test)]
    pub(crate) fn insert_run_for_test(
        &self,
        project_id: &str,
        job_id: Option<&str>,
        run_id: &str,
        engine: &str,
    ) -> rusqlite::Result<()> {
        self.connection.execute(
            "INSERT INTO runs(id,project_id,job_id,engine,phase_at_start,plan_snapshot,status) VALUES(?1,?2,?3,?4,'discovery','','running')",
            params![run_id, project_id, job_id, engine],
        )?;
        Ok(())
    }
    #[cfg(test)]
    pub(crate) fn finish_test_run_with_snapshot(
        &self,
        run_id: &str,
        plan_snapshot: &str,
    ) -> rusqlite::Result<()> {
        self.connection.execute(
            "UPDATE runs SET status='completed',finished_at=CURRENT_TIMESTAMP,plan_snapshot=?2 WHERE id=?1",
            params![run_id, plan_snapshot],
        )?;
        Ok(())
    }
    #[cfg(test)]
    fn set_mailbox_state_for_test(&self, job_id: &str, state: &str) -> rusqlite::Result<()> {
        self.connection.execute(
            "UPDATE mailbox_jobs SET state=?1 WHERE id=?2",
            params![state, job_id],
        )?;
        Ok(())
    }
}

fn migration_backup_path(path: &Path, schema_version: i64) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("state.db");
    path.with_file_name(format!(
        "{file_name}.pre-migrate-v{schema_version}.{}.db",
        Uuid::new_v4()
    ))
}

/// Ensure SQLite's first file creation happens with owner-only permissions.
/// The later chmod calls still repair existing databases and sidecars, but
/// this removes the initial permissive-umask window for a new ledger.
fn prepare_database_file(path: &Path) -> std::io::Result<()> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "state database path is a symbolic link",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if path.exists() {
        if !path.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "state database path is not a regular file",
            ));
        }
        return Ok(());
    }
    let result = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
                .map(drop)
        }
        #[cfg(not(unix))]
        {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(drop)
        }
    };
    match result {
        Ok(()) => crate::credentials::restrict_file_permissions(path),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn restrict_database_permissions(path: &Path) -> std::io::Result<()> {
    crate::credentials::restrict_file_permissions(path)
}

fn restrict_database_sidecars(path: &Path) -> std::io::Result<()> {
    for suffix in ["-wal", "-shm"] {
        let sidecar = Path::new(&format!("{}{}", path.display(), suffix)).to_owned();
        if sidecar.exists() {
            restrict_database_permissions(&sidecar)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "core/tests.rs"]
mod tests;
