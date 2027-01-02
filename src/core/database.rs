use super::*;
mod files;
mod invariants;
mod schema;
pub(super) use files::DatabaseIdentity;
use files::{
    create_private_database_file, database_identity, remove_created_database_file,
    verify_database_identity, verify_database_parent,
};

const RUN_OAUTH_INDEX_BATCH_ROWS: i64 = 256;
const RUN_OAUTH_INDEX_BATCH_BYTES: u64 = 8 * 1024 * 1024;
const RUN_OAUTH_INDEX_MAX_THREADS: usize = 4;

/// Triggers that keep the OAuth ownership index complete. Migration creates
/// them and schema validation compares the stored SQL with these definitions,
/// so a weakened trigger cannot pass as the real one.
pub(super) const RUN_OAUTH_INDEX_TRIGGERS: [(&str, &str); 2] = [
    (
        "run_oauth_snapshot_index_insert",
        "CREATE TRIGGER run_oauth_snapshot_index_insert AFTER INSERT ON runs BEGIN INSERT INTO run_oauth_snapshot_index(run_id,parse_status) VALUES(NEW.id,0); END;",
    ),
    (
        "run_oauth_snapshot_index_update",
        "CREATE TRIGGER run_oauth_snapshot_index_update AFTER UPDATE OF plan_snapshot ON runs WHEN OLD.plan_snapshot<>NEW.plan_snapshot BEGIN DELETE FROM run_oauth_credential_refs WHERE run_id=NEW.id; INSERT INTO run_oauth_snapshot_index(run_id,parse_status) VALUES(NEW.id,0) ON CONFLICT(run_id) DO UPDATE SET parse_status=0; END;",
    ),
];

type SchemaColumn = (&'static str, &'static str, bool, i64);
type SchemaTable = (&'static str, &'static [SchemaColumn]);
type ForeignKey = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);
type ForeignKeyTable = (&'static str, &'static [ForeignKey]);

/// Extract CHECK expressions from SQLite's stored table DDL. Looking for a
/// CHECK-looking substring is unsafe here: the same text can appear in a
/// default string or a comment without enforcing any constraint.
fn sqlite_check_expressions(sql: &str) -> Vec<String> {
    fn skip_quoted(bytes: &[u8], mut index: usize, quote: u8) -> usize {
        index += 1;
        while index < bytes.len() {
            if bytes[index] == quote {
                if bytes.get(index + 1) == Some(&quote) {
                    index += 2;
                    continue;
                }
                return index + 1;
            }
            index += 1;
        }
        bytes.len()
    }

    fn skip_comment(bytes: &[u8], index: usize) -> usize {
        if bytes.get(index..index + 2) == Some(b"--") {
            bytes[index + 2..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(bytes.len(), |offset| index + 2 + offset + 1)
        } else if bytes.get(index..index + 2) == Some(b"/*") {
            bytes[index + 2..]
                .windows(2)
                .position(|pair| pair == b"*/")
                .map_or(bytes.len(), |offset| index + 2 + offset + 2)
        } else {
            index
        }
    }

    let bytes = sql.as_bytes();
    let mut checks = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' | b'"' | b'`' => index = skip_quoted(bytes, index, bytes[index]),
            b'[' => {
                index = bytes[index + 1..]
                    .iter()
                    .position(|byte| *byte == b']')
                    .map_or(bytes.len(), |offset| index + offset + 2);
            }
            b'-' | b'/' => {
                let next = skip_comment(bytes, index);
                index = if next == index { index + 1 } else { next };
            }
            byte if byte.eq_ignore_ascii_case(&b'C')
                && bytes
                    .get(index..index + 5)
                    .is_some_and(|token| token.eq_ignore_ascii_case(b"check"))
                && (index == 0 || !is_sql_identifier(bytes[index - 1]))
                && bytes
                    .get(index + 5)
                    .is_none_or(|byte| !is_sql_identifier(*byte)) =>
            {
                let mut open = index + 5;
                while bytes.get(open).is_some_and(u8::is_ascii_whitespace) {
                    open += 1;
                }
                if bytes.get(open) != Some(&b'(') {
                    index += 5;
                    continue;
                }
                let mut depth = 1usize;
                let mut cursor = open + 1;
                let mut expression = Vec::new();
                while cursor < bytes.len() && depth > 0 {
                    match bytes[cursor] {
                        b'\'' | b'"' | b'`' => {
                            let end = skip_quoted(bytes, cursor, bytes[cursor]);
                            expression.extend_from_slice(&bytes[cursor..end]);
                            cursor = end;
                        }
                        b'[' => {
                            let end = bytes[cursor + 1..]
                                .iter()
                                .position(|byte| *byte == b']')
                                .map_or(bytes.len(), |offset| cursor + offset + 2);
                            expression.extend_from_slice(&bytes[cursor..end]);
                            cursor = end;
                        }
                        b'-' | b'/' => {
                            let end = skip_comment(bytes, cursor);
                            if end == cursor {
                                expression.push(bytes[cursor]);
                                cursor += 1;
                            } else {
                                cursor = end;
                            }
                        }
                        b'(' => {
                            depth += 1;
                            expression.push(b'(');
                            cursor += 1;
                        }
                        b')' => {
                            depth -= 1;
                            if depth > 0 {
                                expression.push(b')');
                            }
                            cursor += 1;
                        }
                        byte => {
                            if !byte.is_ascii_whitespace() {
                                expression.push(byte.to_ascii_lowercase());
                            }
                            cursor += 1;
                        }
                    }
                }
                if depth == 0 {
                    checks.push(String::from_utf8_lossy(&expression).into_owned());
                    index = cursor;
                } else {
                    index = bytes.len();
                }
            }
            _ => index += 1,
        }
    }
    checks
}

fn is_sql_identifier(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn should_backup_database(path: &Path, migration_or_repair: bool) -> std::io::Result<bool> {
    if !migration_or_repair {
        return Ok(false);
    }
    Ok(std::fs::metadata(path)?.len() > 0)
}

/// Triggers that keep the queue facts' run and acceptance counts current.
/// Every write path to `runs` and `verification_acceptances` goes through
/// them, so presented queue states never depend on application code paths.
pub(crate) const QUEUE_FACT_COUNT_TRIGGERS: &str = "DROP TRIGGER IF EXISTS mailbox_queue_facts_runs_insert;
     DROP TRIGGER IF EXISTS mailbox_queue_facts_runs_update;
     DROP TRIGGER IF EXISTS mailbox_queue_facts_runs_delete;
     DROP TRIGGER IF EXISTS mailbox_queue_facts_acceptances_insert;
     DROP TRIGGER IF EXISTS mailbox_queue_facts_acceptances_delete;
     CREATE TRIGGER mailbox_queue_facts_runs_insert AFTER INSERT ON runs WHEN NEW.job_id IS NOT NULL BEGIN
         UPDATE mailbox_queue_facts SET runs_total=runs_total+1, runs_queued=runs_queued+(NEW.status='queued') WHERE job_id=NEW.job_id;
     END;
     CREATE TRIGGER mailbox_queue_facts_runs_update AFTER UPDATE OF job_id,status ON runs BEGIN
         UPDATE mailbox_queue_facts SET runs_total=runs_total-1, runs_queued=runs_queued-(OLD.status='queued') WHERE OLD.job_id IS NOT NULL AND job_id=OLD.job_id;
         UPDATE mailbox_queue_facts SET runs_total=runs_total+1, runs_queued=runs_queued+(NEW.status='queued') WHERE NEW.job_id IS NOT NULL AND job_id=NEW.job_id;
     END;
     CREATE TRIGGER mailbox_queue_facts_runs_delete AFTER DELETE ON runs WHEN OLD.job_id IS NOT NULL BEGIN
         UPDATE mailbox_queue_facts SET runs_total=runs_total-1, runs_queued=runs_queued-(OLD.status='queued') WHERE job_id=OLD.job_id;
     END;
     CREATE TRIGGER mailbox_queue_facts_acceptances_insert AFTER INSERT ON verification_acceptances BEGIN
         UPDATE mailbox_queue_facts SET acceptances=acceptances+1 WHERE job_id=NEW.job_id;
     END;
     CREATE TRIGGER mailbox_queue_facts_acceptances_delete AFTER DELETE ON verification_acceptances BEGIN
         UPDATE mailbox_queue_facts SET acceptances=acceptances-1 WHERE job_id=OLD.job_id;
     END;";

impl StateStore {
    /// Check whether the path still names the file opened by this store.
    /// Read-only supervisors use this before reusing a validated connection
    /// across idle polls, so replacing/restoring the ledger forces a fresh
    /// open and validation.
    pub(crate) fn database_path_matches(&self, path: &Path) -> std::io::Result<bool> {
        let Some(expected) = self.database_identity else {
            return Ok(false);
        };
        Ok(database_identity(path)? == expected)
    }

    pub fn open(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        Self::open_with_mode(path, WorkspaceOpenMode::CreateIfMissing)
    }

    /// Open the ledger at `path`. `ExistingOnly` never creates it: SQLite
    /// is opened without `SQLITE_OPEN_CREATE`, so a ledger that disappears
    /// after any earlier check (an unmounted drive, a disconnected share)
    /// fails to open instead of being replaced by an empty one.
    pub(crate) fn open_with_mode(
        path: impl AsRef<Path>,
        mode: WorkspaceOpenMode,
    ) -> rusqlite::Result<Self> {
        let path = path.as_ref();
        verify_database_parent(path)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let flags = match mode {
            WorkspaceOpenMode::CreateIfMissing => {
                prepare_database_file(path)
                    .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
            }
            WorkspaceOpenMode::ExistingOnly => OpenFlags::SQLITE_OPEN_READ_WRITE,
        };
        let database_identity = database_identity(path)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let store = Self {
            connection: Connection::open_with_flags(path, flags)?,
            database_identity: Some(database_identity),
        };
        verify_database_identity(path, database_identity)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let stored_schema_version: i64 =
            store
                .connection
                .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let current_schema_needs_repair = stored_schema_version == CURRENT_SCHEMA_VERSION
            && !Self::current_schema_is_clean(&store.connection);
        let migration_or_repair =
            stored_schema_version < CURRENT_SCHEMA_VERSION || current_schema_needs_repair;
        let should_backup = should_backup_database(path, migration_or_repair)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        if should_backup {
            // Preserve the exact pre-migration ledger before any schema
            // rewrite. The backup is unique and non-overwriting, so a failed
            // upgrade never destroys the last recovery artifact.
            let backup_path = migration_backup_path(path, stored_schema_version);
            // This is intentionally a raw snapshot: a legacy or dirty
            // layout is exactly what the pre-repair artifact must preserve.
            store.backup_to_unchecked(&backup_path)?;
        }
        restrict_database_permissions(path)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        store.migrate()?;
        Self::validate_schema_layout(&store.connection)?;
        Self::validate_schema_constraints(&store.connection)?;
        restrict_database_sidecars(path)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        Ok(store)
    }

    /// Open an existing ledger without taking the application lock or
    /// mutating its file. Current-schema ledgers are observed directly through
    /// SQLite's WAL snapshot semantics. Older ledgers are copied into a
    /// private in-memory database and migrated there, so recovery/status tools
    /// can inspect historical state without rewriting the source file.
    pub fn open_readonly(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        let path = path.as_ref();
        verify_database_parent(path)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let database_identity = database_identity(path)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        verify_database_identity(path, database_identity)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;")?;
        let stored_schema_version: i64 =
            connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if stored_schema_version > CURRENT_SCHEMA_VERSION {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if stored_schema_version == CURRENT_SCHEMA_VERSION {
            Self::validate_schema_layout(&connection)?;
            if Self::current_schema_data_is_clean_after_layout(&connection) {
                return Ok(Self {
                    connection,
                    database_identity: Some(database_identity),
                });
            }
            let mut migrated = Connection::open_in_memory()?;
            {
                let backup = backup::Backup::new(&connection, &mut migrated)?;
                copy_all_pages(&backup)?;
            }
            let store = Self {
                connection: migrated,
                database_identity: None,
            };
            store.migrate()?;
            Self::validate_schema_layout(&store.connection)?;
            Self::validate_schema_constraints(&store.connection)?;
            return Ok(store);
        }

        let mut migrated = Connection::open_in_memory()?;
        {
            let backup = backup::Backup::new(&connection, &mut migrated)?;
            copy_all_pages(&backup)?;
        }
        let store = Self {
            connection: migrated,
            database_identity: None,
        };
        store.migrate()?;
        Self::validate_schema_layout(&store.connection)?;
        Self::validate_schema_constraints(&store.connection)?;
        Ok(store)
    }
    /// Open an existing ledger for a small control write (a project hold)
    /// that must land while another process may own the instance lock. It
    /// never migrates or repairs: a ledger that is not already a clean
    /// current-schema ledger is refused, so a second process can never be
    /// the one that rewrites the schema underneath a running controller.
    pub fn open_for_control(path: impl AsRef<Path>) -> rusqlite::Result<Self> {
        let path = path.as_ref();
        verify_database_parent(path)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let database_identity = database_identity(path)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        verify_database_identity(path, database_identity)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;")?;
        let stored_schema_version: i64 =
            connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if stored_schema_version != CURRENT_SCHEMA_VERSION {
            return Err(super::ledger_rejection(
                "the ledger uses a different schema version; open it locally once before using this control",
            ));
        }
        Self::validate_schema_layout(&connection)?;
        if !Self::current_schema_data_is_clean_after_layout(&connection) {
            return Err(super::ledger_rejection(
                "the ledger needs a local repair before this control can be used",
            ));
        }
        Ok(Self {
            connection,
            database_identity: Some(database_identity),
        })
    }

    pub fn in_memory() -> rusqlite::Result<Self> {
        let store = Self {
            connection: Connection::open_in_memory()?,
            database_identity: None,
        };
        store.migrate()?;
        Self::validate_schema_layout(&store.connection)?;
        Self::validate_schema_constraints(&store.connection)?;
        Ok(store)
    }

    /// Create a consistent SQLite backup without copying WAL/SHM files by
    /// hand. The destination must not already exist, preventing an operator
    /// typo from silently overwriting a prior recovery artifact.
    pub fn backup_to(&self, destination: &Path) -> rusqlite::Result<()> {
        Self::validate_schema_layout(&self.connection)?;
        Self::validate_schema_constraints(&self.connection)?;
        self.backup_to_unchecked(destination)
    }

    fn backup_to_unchecked(&self, destination: &Path) -> rusqlite::Result<()> {
        verify_database_parent(destination)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        if create_private_database_file(destination).is_err() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let result = (|| {
            let mut backup =
                Connection::open_with_flags(destination, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            {
                let backup_operation = backup::Backup::new(&self.connection, &mut backup)?;
                copy_all_pages(&backup_operation)?;
            }
            let integrity: String =
                backup.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
            if integrity != "ok" {
                return Err(rusqlite::Error::InvalidQuery);
            }
            drop(backup);
            restrict_database_permissions(destination)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            restrict_database_sidecars(destination)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            Ok(())
        })();
        if result.is_err() {
            remove_created_database_file(destination);
        }
        result
    }

    /// Snapshot an on-disk ledger through SQLite's backup API. Unlike a file
    /// copy, this includes committed pages currently visible through a WAL
    /// and produces a standalone database without `-wal`/`-shm` sidecars.
    pub fn snapshot_to(source: &Path, destination: &Path) -> rusqlite::Result<()> {
        verify_database_parent(source)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let source_identity = database_identity(source)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let source_connection =
            Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        verify_database_identity(source, source_identity)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        source_connection.execute_batch("PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;")?;
        let integrity: String =
            source_connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let source_schema_version: i64 =
            source_connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if source_schema_version == CURRENT_SCHEMA_VERSION {
            Self::validate_schema_layout(&source_connection)?;
        } else if source_schema_version > CURRENT_SCHEMA_VERSION
            || !Self::has_legacy_mailbox_table(&source_connection)?
        {
            return Err(rusqlite::Error::InvalidQuery);
        }

        // A read-only open may need to repair a current-version ledger in an
        // in-memory copy (for example, duplicate active runs or missing
        // counter constraints). Snapshot the validated connection rather than
        // blindly copying the original file, otherwise restore would install
        // the unrepaired source after using the copy only as a validator.
        let repaired_source = if source_schema_version == CURRENT_SCHEMA_VERSION
            && Self::current_schema_data_is_clean_after_layout(&source_connection)
        {
            None
        } else {
            Some(Self::open_readonly(source)?)
        };
        let backup_source = repaired_source
            .as_ref()
            .map_or(&source_connection, |store| &store.connection);

        verify_database_parent(destination)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        if create_private_database_file(destination).is_err() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let mut destination_connection =
            match Connection::open_with_flags(destination, OpenFlags::SQLITE_OPEN_READ_WRITE) {
                Ok(connection) => connection,
                Err(error) => {
                    remove_created_database_file(destination);
                    return Err(error);
                }
            };
        let result = (|| {
            {
                let backup = backup::Backup::new(backup_source, &mut destination_connection)?;
                copy_all_pages(&backup)?;
            }
            let integrity: String =
                destination_connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
            if integrity != "ok" {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Self::validate_schema_layout(&destination_connection)?;
            Self::validate_schema_constraints(&destination_connection)?;
            // Never install a ledger whose derived data (search index, queue
            // projections, cross-project references) is inconsistent.
            Self::validate_internal_invariants_on(&destination_connection).map_err(
                |violations| {
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
                        Some(format!("ledger invariants violated: {violations}")),
                    )
                },
            )?;
            Ok(())
        })();
        drop(destination_connection);
        if let Err(error) = result {
            remove_created_database_file(destination);
            return Err(error);
        }
        if let Err(error) = restrict_database_permissions(destination)
            .and_then(|_| restrict_database_sidecars(destination))
        {
            remove_created_database_file(destination);
            return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error)));
        }
        Ok(())
    }
    pub(crate) fn migrate(&self) -> rusqlite::Result<()> {
        // Version 2 adds the durable endpoint-qualified destination identity;
        // version 3 records lifecycle provenance for each admitted run;
        // version 4 adds a stable operator-review reason for attention rows;
        // version 5 adds durable verification-exception acceptance records;
        // version 6 records observed engine-version metadata per run; version
        // 13 establishes destination identity policy v2; version 14 binds the
        // current evidence projection directly to its run for report reads;
        // version 15 adds durable per-attempt transfer-pass provenance;
        // version 16 adds narrow per-mailbox queue presentation facts; version
        // 17 stores shared batch policies separately from mailbox deltas; 18
        // adds the credential-free webhook delivery outbox; 19 adds the
        // transaction-bound lifecycle-event outbox trigger; 20 distinguishes
        // mailbox failure events from successful completion events; version
        // 22 distinguishes failed mailbox preflights, version 23 adds
        // durable proof-ready notifications, version 24 adds leased,
        // project-scoped webhook delivery claims, version 25 adds a trigram
        // search index over queue facts, version 26 adds migration waves
        // (named, approvable mailbox subsets with schedule and concurrency),
        // version 27 adds per-run IMAP flag verification results, version 28
        // the verification_limit_exceeded attention reason, and version 29
        // project-scoped folder digests on message mismatches, version 30 adds
        // trigger-maintained run and acceptance counts on queue facts, version
        // 31 adds real/synthetic identity match counters to evidence, and
        // version 32 records UTC scan intervals for transfer-pass folders,
        // version 33 persists folder observations for standalone reverification,
        // version 34 records operator-attested source quiescence for cutover,
        // version 35 persists post-destination source cursor revalidation, and
        // version 36 separates final-delta-started from cutover-ready webhook
        // events and repairs queued legacy classifications; version 37 delays
        // cutover-ready until final Verification evidence is durable,
        // version 38 records post-scan destination cursor revalidation,
        // version 39 records operator project holds that stop new launches,
        // and version 40 stores stable terminal failure codes on runs,
        // version 41 tracks OAuth keyring references through attachment or
        // cleanup without putting credential secrets in the ledger; version
        // 42 indexes OAuth references held by immutable run snapshots, and
        // version 43 rebuilds that index with an explicit unreadable state.
        // Keep the compatibility column checks below for pre-versioned alpha
        // databases, then stamp the completed layout explicitly.
        let stored_schema_version: i64 =
            self.connection
                .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if stored_schema_version > CURRENT_SCHEMA_VERSION {
            return Err(rusqlite::Error::InvalidQuery);
        }
        // These connection-level settings must be applied outside the schema
        // transaction. Table/index creation itself is deliberately below,
        // inside that transaction, so a failed first open cannot leave a
        // partially initialized ledger behind.
        self.connection.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;",
        )?;
        if stored_schema_version == CURRENT_SCHEMA_VERSION {
            // A version number alone is not sufficient: an older alpha can
            // have stamped the version before a later repair, and tests or a
            // manually recovered ledger may contain invalid rows. Perform a
            // small invariant probe before skipping the migration transaction
            // rather than rewriting every row on every application launch.
            let current_schema_is_clean = Self::current_schema_is_clean(&self.connection);
            if current_schema_is_clean {
                // A clean current ledger needs no launch-time data rewrite. The
                // identity is calculated when a mailbox is created or its
                // configuration changes; raw output cleanup belongs to the
                // compatibility-repair path below.
                return Ok(());
            }
        }
        // Keep all compatibility repairs, constraint creation, and the
        // version stamp in one transaction. If an upgrade fails halfway
        // through, SQLite can roll back to the prior durable ledger.
        let tx = self.connection.unchecked_transaction()?;
        Self::prepare_legacy_mailbox_jobs(&tx)?;
        // The snapshot ownership tables are derived entirely from immutable
        // run snapshots. Recreate them during every migration/repair so a
        // version-42 table with its original CHECK constraint is upgraded to
        // include the fail-closed oversized/uncertain state as well.
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS run_oauth_snapshot_index_insert;
             DROP TRIGGER IF EXISTS run_oauth_snapshot_index_update;
             DROP TABLE IF EXISTS run_oauth_credential_refs;
             DROP TABLE IF EXISTS run_oauth_snapshot_index;",
        )?;
        tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, source_endpoint TEXT NOT NULL, destination_endpoint TEXT NOT NULL, phase TEXT NOT NULL, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 CREATE TABLE IF NOT EXISTS waves (id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id), name TEXT NOT NULL CHECK(length(name) BETWEEN 1 AND 120), position INTEGER NOT NULL CHECK(position >= 0), scheduled_at TEXT, maintenance_window TEXT, concurrency INTEGER CHECK(concurrency IS NULL OR concurrency >= 1), approved_by TEXT, approved_at TEXT, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, UNIQUE(project_id, name), UNIQUE(project_id, position));
                 CREATE TABLE IF NOT EXISTS wave_members (job_id TEXT PRIMARY KEY REFERENCES mailbox_jobs(id), wave_id TEXT NOT NULL REFERENCES waves(id));
                 CREATE TABLE IF NOT EXISTS project_holds (project_id TEXT PRIMARY KEY REFERENCES projects(id), held_by TEXT NOT NULL CHECK(length(held_by) BETWEEN 1 AND 256), reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 500), held_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 CREATE TABLE IF NOT EXISTS evidence_flag_verification (job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), run_id TEXT NOT NULL REFERENCES runs(id), compared_messages INTEGER NOT NULL CHECK(compared_messages >= 0), mismatched_messages INTEGER NOT NULL CHECK(mismatched_messages >= 0), excepted_messages INTEGER NOT NULL CHECK(excepted_messages >= 0), CHECK(mismatched_messages + excepted_messages <= compared_messages), PRIMARY KEY(job_id, run_id));
                 CREATE INDEX IF NOT EXISTS idx_wave_members_wave ON wave_members(wave_id);
                 CREATE TABLE IF NOT EXISTS cutover_workflows (project_id TEXT PRIMARY KEY REFERENCES projects(id), stage TEXT NOT NULL CHECK(stage IN ('seed','catch_up','final_delta','verification','completed')), scheduled_at TEXT NOT NULL, maintenance_window TEXT, approved_by TEXT, approved_at TEXT, external_confirmation TEXT, source_quiescence_operator TEXT, source_quiescence_evidence TEXT, source_quiescence_at TEXT);
                 CREATE TABLE IF NOT EXISTS batch_plans (id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id), config TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS mailbox_jobs (id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id), source_mailbox TEXT NOT NULL, destination_mailbox TEXT NOT NULL, destination_identity TEXT NOT NULL DEFAULT '', state TEXT NOT NULL, attempt INTEGER NOT NULL DEFAULT 0 CHECK(attempt >= 0), checkpoint TEXT, preflight_plan TEXT, config TEXT, attention_reason TEXT, batch_plan_id TEXT REFERENCES batch_plans(id), row_overrides TEXT);
                 CREATE TABLE IF NOT EXISTS evidence (job_id TEXT PRIMARY KEY REFERENCES mailbox_jobs(id), verification_method TEXT NOT NULL DEFAULT 'aggregate_engine', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL CHECK(source_messages >= 0), destination_messages INTEGER NOT NULL CHECK(destination_messages >= 0), source_bytes INTEGER NOT NULL CHECK(source_bytes >= 0), destination_bytes INTEGER NOT NULL CHECK(destination_bytes >= 0), unmatched_messages INTEGER CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0), failed_messages INTEGER NOT NULL CHECK(failed_messages >= 0), source_folders INTEGER NOT NULL DEFAULT 0 CHECK(source_folders >= 0), destination_folders INTEGER NOT NULL DEFAULT 0 CHECK(destination_folders >= 0), authoritative INTEGER NOT NULL DEFAULT 0 CHECK(authoritative IN (0,1)), missing_messages INTEGER NOT NULL DEFAULT 0 CHECK(missing_messages >= 0), extra_messages INTEGER NOT NULL DEFAULT 0 CHECK(extra_messages >= 0), modified_messages INTEGER NOT NULL DEFAULT 0 CHECK(modified_messages >= 0), probable_messages INTEGER NOT NULL DEFAULT 0 CHECK(probable_messages >= 0), rfc_message_id_matches INTEGER NOT NULL DEFAULT 0 CHECK(rfc_message_id_matches >= 0), synthetic_identity_matches INTEGER NOT NULL DEFAULT 0 CHECK(synthetic_identity_matches >= 0), captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 CREATE TABLE IF NOT EXISTS evidence_history (id INTEGER PRIMARY KEY, job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), run_id TEXT NOT NULL REFERENCES runs(id), verification_method TEXT NOT NULL DEFAULT 'aggregate_engine', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL CHECK(source_messages >= 0), destination_messages INTEGER NOT NULL CHECK(destination_messages >= 0), source_bytes INTEGER NOT NULL CHECK(source_bytes >= 0), destination_bytes INTEGER NOT NULL CHECK(destination_bytes >= 0), unmatched_messages INTEGER CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0), failed_messages INTEGER NOT NULL CHECK(failed_messages >= 0), source_folders INTEGER NOT NULL CHECK(source_folders >= 0), destination_folders INTEGER NOT NULL CHECK(destination_folders >= 0), authoritative INTEGER NOT NULL DEFAULT 0 CHECK(authoritative IN (0,1)), missing_messages INTEGER NOT NULL DEFAULT 0 CHECK(missing_messages >= 0), extra_messages INTEGER NOT NULL DEFAULT 0 CHECK(extra_messages >= 0), modified_messages INTEGER NOT NULL DEFAULT 0 CHECK(modified_messages >= 0), probable_messages INTEGER NOT NULL DEFAULT 0 CHECK(probable_messages >= 0), rfc_message_id_matches INTEGER NOT NULL DEFAULT 0 CHECK(rfc_message_id_matches >= 0), synthetic_identity_matches INTEGER NOT NULL DEFAULT 0 CHECK(synthetic_identity_matches >= 0), captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 CREATE TABLE IF NOT EXISTS runs (id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id), job_id TEXT REFERENCES mailbox_jobs(id), parent_run_id TEXT REFERENCES runs(id), engine TEXT NOT NULL, phase_at_start TEXT NOT NULL DEFAULT 'legacy_unknown', plan_snapshot TEXT NOT NULL DEFAULT '', status TEXT NOT NULL, started_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, finished_at TEXT, detail TEXT NOT NULL DEFAULT '', failure_code TEXT CHECK(failure_code IS NULL OR (length(failure_code) BETWEEN 1 AND 64 AND failure_code NOT GLOB '*[^a-z0-9._-]*')));
                 CREATE TABLE IF NOT EXISTS active_processes (run_id TEXT NOT NULL REFERENCES runs(id), job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), pid INTEGER NOT NULL CHECK(pid >= 0), start_ticks INTEGER CHECK(start_ticks IS NULL OR start_ticks >= 0), process_group INTEGER CHECK(process_group IS NULL OR process_group >= 0), session_id INTEGER CHECK(session_id IS NULL OR session_id >= 0), executable TEXT NOT NULL DEFAULT '', started_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, PRIMARY KEY(run_id, job_id));
                 CREATE TABLE IF NOT EXISTS events (id INTEGER PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id), run_id TEXT REFERENCES runs(id), kind TEXT NOT NULL, detail TEXT NOT NULL, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 CREATE TABLE IF NOT EXISTS oauth_credential_cleanup (credential_id TEXT PRIMARY KEY, phase TEXT NOT NULL CHECK(phase IN ('pending','stored','cleanup_required')), created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 CREATE TABLE IF NOT EXISTS webhook_deliveries (event_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, event_type TEXT NOT NULL, payload TEXT NOT NULL, endpoint_digest TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0), status TEXT NOT NULL DEFAULT 'queued' CHECK(status IN ('queued','delivering','delivered','dead_letter')), last_error TEXT, next_attempt_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, delivered_at TEXT, lease_owner TEXT, lease_until TEXT);
                 CREATE TABLE IF NOT EXISTS verification_acceptances (id INTEGER PRIMARY KEY, job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), run_id TEXT NOT NULL REFERENCES runs(id), operator TEXT NOT NULL, reason TEXT NOT NULL, accepted_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 CREATE TABLE IF NOT EXISTS engine_versions (run_id TEXT PRIMARY KEY REFERENCES runs(id), version TEXT NOT NULL, captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 CREATE TABLE IF NOT EXISTS message_mismatches (id TEXT PRIMARY KEY, job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), run_id TEXT NOT NULL REFERENCES runs(id), mismatch_type TEXT NOT NULL, source_uid TEXT, dest_uid TEXT, source_message_id TEXT, dest_message_id TEXT, source_size_bytes INTEGER CHECK(source_size_bytes IS NULL OR source_size_bytes >= 0), dest_size_bytes INTEGER CHECK(dest_size_bytes IS NULL OR dest_size_bytes >= 0), source_date TEXT, dest_date TEXT, source_folder TEXT, destination_folder TEXT, source_uidvalidity INTEGER CHECK(source_uidvalidity IS NULL OR source_uidvalidity >= 0), destination_uidvalidity INTEGER CHECK(destination_uidvalidity IS NULL OR destination_uidvalidity >= 0), source_fingerprint TEXT, destination_fingerprint TEXT, recorded_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, source_folder_digest TEXT, destination_folder_digest TEXT);
                 CREATE INDEX IF NOT EXISTS idx_mailbox_jobs_project_state ON mailbox_jobs(project_id, state);
                 CREATE INDEX IF NOT EXISTS idx_mailbox_jobs_project_rowid ON mailbox_jobs(project_id);
                 CREATE INDEX IF NOT EXISTS idx_runs_project_started ON runs(project_id, started_at DESC);
                 CREATE INDEX IF NOT EXISTS idx_runs_job_started ON runs(job_id, started_at DESC);
                 CREATE TABLE IF NOT EXISTS transfer_passes (run_id TEXT NOT NULL REFERENCES runs(id), attempt INTEGER NOT NULL CHECK(attempt > 0), project_id TEXT NOT NULL REFERENCES projects(id), mailbox_digest TEXT NOT NULL, pass_sequence INTEGER NOT NULL CHECK(pass_sequence > 0), pass_kind TEXT NOT NULL, engine TEXT NOT NULL, executable_identity TEXT NOT NULL, command_sha256 TEXT NOT NULL, command TEXT NOT NULL, folder_scope TEXT NOT NULL, source_range TEXT NOT NULL, started_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, finished_at TEXT, outcome TEXT, delta_required INTEGER CHECK(delta_required IS NULL OR delta_required IN (0,1)), completion_evidence TEXT, emitted_state_sha256 TEXT, verification_method TEXT, verification_outcome TEXT, verified_at TEXT, PRIMARY KEY(run_id, attempt));
                 CREATE INDEX IF NOT EXISTS idx_transfer_passes_mailbox ON transfer_passes(project_id, mailbox_digest, pass_sequence);
                 CREATE TABLE IF NOT EXISTS mailbox_queue_facts (job_rowid INTEGER PRIMARY KEY, job_id TEXT NOT NULL UNIQUE REFERENCES mailbox_jobs(id), project_id TEXT NOT NULL REFERENCES projects(id), label TEXT NOT NULL, source_host TEXT NOT NULL, destination_host TEXT NOT NULL, search_key TEXT NOT NULL, destructive INTEGER NOT NULL CHECK(destructive IN (0,1)), policy TEXT NOT NULL, state TEXT NOT NULL, runs_total INTEGER NOT NULL DEFAULT 0 CHECK(runs_total >= 0), runs_queued INTEGER NOT NULL DEFAULT 0 CHECK(runs_queued >= 0), acceptances INTEGER NOT NULL DEFAULT 0 CHECK(acceptances >= 0));
                 CREATE TRIGGER IF NOT EXISTS mailbox_queue_facts_state AFTER UPDATE OF state ON mailbox_jobs BEGIN UPDATE mailbox_queue_facts SET state=NEW.state WHERE job_rowid=NEW.rowid; END;
                 CREATE INDEX IF NOT EXISTS idx_mailbox_queue_facts_project ON mailbox_queue_facts(project_id, job_rowid);
                 CREATE INDEX IF NOT EXISTS idx_mailbox_jobs_project_queue ON mailbox_jobs(project_id, id, state);
                 CREATE INDEX IF NOT EXISTS idx_batch_plans_project ON batch_plans(project_id);
                 CREATE TABLE IF NOT EXISTS transfer_pass_folders (run_id TEXT NOT NULL, attempt INTEGER NOT NULL, side INTEGER NOT NULL CHECK(side IN (0,1)), folder_digest TEXT NOT NULL, uidvalidity INTEGER NOT NULL CHECK(uidvalidity >= 0), uidnext INTEGER NOT NULL CHECK(uidnext >= 0), exists_count INTEGER NOT NULL CHECK(exists_count >= 0), verified_through_uid INTEGER NOT NULL CHECK(verified_through_uid >= 0), staged_messages INTEGER NOT NULL CHECK(staged_messages >= 0), complete INTEGER NOT NULL CHECK(complete IN (0,1)), scan_started_at TEXT, scan_completed_at TEXT, source_revalidated_at TEXT, destination_revalidated_at TEXT, PRIMARY KEY(run_id, attempt, side, folder_digest), FOREIGN KEY(run_id, attempt) REFERENCES transfer_passes(run_id, attempt));
                 CREATE TABLE IF NOT EXISTS verification_run_folders (run_id TEXT NOT NULL REFERENCES runs(id), side INTEGER NOT NULL CHECK(side IN (0,1)), folder_digest TEXT NOT NULL, uidvalidity INTEGER NOT NULL CHECK(uidvalidity >= 0), uidnext INTEGER NOT NULL CHECK(uidnext >= 0), exists_count INTEGER NOT NULL CHECK(exists_count >= 0), verified_through_uid INTEGER NOT NULL CHECK(verified_through_uid >= 0), staged_messages INTEGER NOT NULL CHECK(staged_messages >= 0), complete INTEGER NOT NULL CHECK(complete IN (0,1)), scan_started_at TEXT, scan_completed_at TEXT, source_revalidated_at TEXT, destination_revalidated_at TEXT, PRIMARY KEY(run_id, side, folder_digest));
                 CREATE TABLE IF NOT EXISTS run_oauth_snapshot_index (run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE, parse_status INTEGER NOT NULL CHECK(parse_status IN (0,1,2)));
                 CREATE TABLE IF NOT EXISTS run_oauth_credential_refs (run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE, credential_id TEXT NOT NULL, PRIMARY KEY(run_id,credential_id));
                 CREATE INDEX IF NOT EXISTS idx_run_oauth_snapshot_index_status ON run_oauth_snapshot_index(parse_status,run_id);
                 CREATE INDEX IF NOT EXISTS idx_run_oauth_credential_refs_credential ON run_oauth_credential_refs(credential_id,run_id);
                 CREATE INDEX IF NOT EXISTS idx_events_project_created ON events(project_id, created_at DESC);
                 CREATE INDEX IF NOT EXISTS idx_events_project_kind_id ON events(project_id, kind, id DESC);
                 CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_due ON webhook_deliveries(endpoint_digest, status, next_attempt_at, created_at);
                 CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_project_due ON webhook_deliveries(project_id, endpoint_digest, status, next_attempt_at, created_at);
                 CREATE INDEX IF NOT EXISTS idx_evidence_history_job_captured ON evidence_history(job_id, captured_at DESC);
                 CREATE INDEX IF NOT EXISTS idx_active_processes_pid ON active_processes(pid);",
            )?;
        for (_, definition) in RUN_OAUTH_INDEX_TRIGGERS {
            tx.execute_batch(definition)?;
        }
        Self::migrate_run_oauth_snapshot_index(&tx)?;
        Self::migrate_webhook_delivery_leases(&tx)?;
        let cutover_columns = tx
            .prepare("PRAGMA table_info(cutover_workflows)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for column in [
            ("source_quiescence_operator", "TEXT"),
            ("source_quiescence_evidence", "TEXT"),
            ("source_quiescence_at", "TEXT"),
        ] {
            if !cutover_columns.iter().any(|existing| existing == column.0) {
                tx.execute(
                    &format!(
                        "ALTER TABLE cutover_workflows ADD COLUMN {} {}",
                        column.0, column.1
                    ),
                    [],
                )?;
            }
        }
        if stored_schema_version < 25 {
            Self::migrate_queue_search_index(&tx)?;
        }
        Self::migrate_queue_fact_run_counts(&tx)?;
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_verification_acceptances_job ON verification_acceptances(job_id, id DESC)",
            [],
        )?;
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_message_mismatches_job_run ON message_mismatches(job_id, run_id, recorded_at)",
            [],
        )?;
        // Keyset pages of one run's mismatches seek on (job_id, run_id, rowid);
        // without it SQLite walks every run's rows in rowid order.
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_message_mismatches_job_run_key ON message_mismatches(job_id, run_id)",
            [],
        )?;
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_engine_versions_captured ON engine_versions(captured_at DESC)",
            [],
        )?;
        // Version 20 replaces the version-19 trigger.  A failed or cancelled
        // mailbox must never be published as completed, and a project-level
        // run must not be mislabeled as a mailbox event.
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS events_webhook_outbox;
             CREATE TRIGGER events_webhook_outbox AFTER INSERT ON events
             WHEN NEW.kind IN ('run_started','run_finished','verification_exception_accepted','proof_ready','cutover_final_delta_started','cutover_verification_started','cutover_ready','cutover_readiness_invalidated')
                 OR (NEW.kind='phase_changed' AND NEW.detail='complete')
             BEGIN
                 INSERT OR IGNORE INTO webhook_deliveries(event_id,project_id,event_type,payload,endpoint_digest)
                 SELECT printf('ledger-event-%lld',NEW.id),NEW.project_id,
                     CASE
                         WHEN NEW.kind='run_started' THEN 'migration.started'
                         WHEN NEW.kind='proof_ready' THEN 'migration.proof_ready'
                         WHEN NEW.kind='cutover_final_delta_started' THEN 'migration.final_delta_started'
                         WHEN NEW.kind='cutover_verification_started' THEN 'migration.cutover_verification_started'
                         WHEN NEW.kind='cutover_ready' THEN 'migration.cutover_ready'
                         WHEN NEW.kind='cutover_readiness_invalidated' THEN 'migration.cutover_readiness_invalidated'
                         WHEN NEW.kind='run_finished' AND EXISTS(SELECT 1 FROM runs r WHERE r.id=NEW.run_id AND r.job_id IS NOT NULL AND r.phase_at_start='preflight' AND r.status='failed') THEN 'mailbox.preflight_failed'
                         WHEN NEW.kind='run_finished' AND EXISTS(SELECT 1 FROM mailbox_jobs j JOIN runs r ON r.id=NEW.run_id WHERE j.id=r.job_id AND j.state='verification_difference') THEN 'mailbox.verification_difference'
                         WHEN NEW.kind='run_finished' AND EXISTS(SELECT 1 FROM mailbox_jobs j JOIN runs r ON r.id=NEW.run_id WHERE j.id=r.job_id AND j.state IN ('failed','cancelled','attention')) THEN 'mailbox.failed'
                         WHEN NEW.kind='run_finished' AND EXISTS(SELECT 1 FROM runs r WHERE r.id=NEW.run_id AND r.job_id IS NOT NULL) THEN 'mailbox.completed'
                         WHEN NEW.kind='run_finished' THEN 'migration.completed'
                         WHEN NEW.kind='phase_changed' AND NEW.detail='complete' THEN 'migration.completed'
                         ELSE 'mailbox.verification_accepted'
                     END,
                     json_object('format','mailswiftsync-webhook-event','event_id',printf('ledger-event-%lld',NEW.id),'event_type',
                         CASE
                             WHEN NEW.kind='run_started' THEN 'migration.started'
                             WHEN NEW.kind='proof_ready' THEN 'migration.proof_ready'
                             WHEN NEW.kind='cutover_final_delta_started' THEN 'migration.final_delta_started'
                             WHEN NEW.kind='cutover_verification_started' THEN 'migration.cutover_verification_started'
                             WHEN NEW.kind='cutover_ready' THEN 'migration.cutover_ready'
                             WHEN NEW.kind='cutover_readiness_invalidated' THEN 'migration.cutover_readiness_invalidated'
                             WHEN NEW.kind='run_finished' AND EXISTS(SELECT 1 FROM runs r WHERE r.id=NEW.run_id AND r.job_id IS NOT NULL AND r.phase_at_start='preflight' AND r.status='failed') THEN 'mailbox.preflight_failed'
                             WHEN NEW.kind='run_finished' AND EXISTS(SELECT 1 FROM mailbox_jobs j JOIN runs r ON r.id=NEW.run_id WHERE j.id=r.job_id AND j.state='verification_difference') THEN 'mailbox.verification_difference'
                             WHEN NEW.kind='run_finished' AND EXISTS(SELECT 1 FROM mailbox_jobs j JOIN runs r ON r.id=NEW.run_id WHERE j.id=r.job_id AND j.state IN ('failed','cancelled','attention')) THEN 'mailbox.failed'
                             WHEN NEW.kind='run_finished' AND EXISTS(SELECT 1 FROM runs r WHERE r.id=NEW.run_id AND r.job_id IS NOT NULL) THEN 'mailbox.completed'
                             WHEN NEW.kind='run_finished' THEN 'migration.completed'
                             WHEN NEW.kind='phase_changed' AND NEW.detail='complete' THEN 'migration.completed'
                             ELSE 'mailbox.verification_accepted'
                         END,'project_id',NEW.project_id,'run_id',NEW.run_id,'detail',NEW.detail),'';
             END;",
        )?;
        // Older versions called entry into Final Delta `cutover_ready`, before
        // the final pass had run. Repair queued events transactionally so an
        // upgrade cannot deliver that stale, premature signal. Managed
        // cutovers receive the truthful started event; generic projects have
        // no equivalent approval workflow, so their false event is retained
        // only as a dead-letter audit record.
        tx.execute(
            "UPDATE webhook_deliveries
             SET event_type='migration.final_delta_started',
                 payload=json_set(payload,'$.event_type','migration.final_delta_started','$.detail','legacy notification: final delta began; completion was not established')
             WHERE status='queued' AND event_type='migration.cutover_ready'
               AND event_id IN (
                   SELECT printf('ledger-event-%lld',id) FROM events
                   WHERE kind='phase_changed' AND detail='final_delta'
               )
               AND EXISTS(SELECT 1 FROM cutover_workflows WHERE project_id=webhook_deliveries.project_id)",
            [],
        )?;
        tx.execute(
            "UPDATE webhook_deliveries
             SET event_type='migration.cutover_verification_started',
                 payload=json_set(payload,'$.event_type','migration.cutover_verification_started','$.detail','legacy notification: final verification began; completion was not established')
             WHERE status='queued' AND event_type='migration.cutover_ready'
               AND event_id IN (
                   SELECT printf('ledger-event-%lld',id) FROM events
                   WHERE kind='phase_changed' AND detail='verification'
               )
               AND EXISTS(SELECT 1 FROM cutover_workflows WHERE project_id=webhook_deliveries.project_id)",
            [],
        )?;
        tx.execute(
            "UPDATE webhook_deliveries
             SET status='dead_letter',
                 last_error='Superseded legacy cutover-ready notification: no managed cutover workflow exists',
                 lease_owner=NULL,lease_until=NULL
             WHERE status='queued' AND event_type='migration.cutover_ready'
               AND event_id IN (
                   SELECT printf('ledger-event-%lld',id) FROM events
                   WHERE kind='phase_changed' AND detail='final_delta'
               )
               AND NOT EXISTS(SELECT 1 FROM cutover_workflows WHERE project_id=webhook_deliveries.project_id)",
            [],
        )?;
        // Existing pre-0.1 databases need the new verification dimensions too.
        let columns = tx
            .prepare("PRAGMA table_info(evidence)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !columns.iter().any(|column| column == "source_folders") {
            tx.execute(
                "ALTER TABLE evidence ADD COLUMN source_folders INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !columns.iter().any(|column| column == "destination_folders") {
            tx.execute(
                "ALTER TABLE evidence ADD COLUMN destination_folders INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !columns.iter().any(|column| column == "authoritative") {
            tx.execute(
                "ALTER TABLE evidence ADD COLUMN authoritative INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !columns.iter().any(|column| column == "verification_method") {
            tx.execute(
                "ALTER TABLE evidence ADD COLUMN verification_method TEXT NOT NULL DEFAULT 'aggregate_engine'",
                [],
            )?;
        }
        if !columns
            .iter()
            .any(|column| column == "verification_outcome")
        {
            tx.execute("ALTER TABLE evidence ADD COLUMN verification_outcome TEXT NOT NULL DEFAULT 'incomplete'", [])?;
        }
        if !columns.iter().any(|column| column == "probable_messages") {
            tx.execute(
                "ALTER TABLE evidence ADD COLUMN probable_messages INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        for column in ["rfc_message_id_matches", "synthetic_identity_matches"] {
            if !columns.iter().any(|existing| existing == column) {
                tx.execute(
                    &format!("ALTER TABLE evidence ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0 CHECK({column} >= 0)"),
                    [],
                )?;
            }
        }
        let job_columns = tx
            .prepare("PRAGMA table_info(mailbox_jobs)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !job_columns.iter().any(|column| column == "preflight_plan") {
            tx.execute(
                "ALTER TABLE mailbox_jobs ADD COLUMN preflight_plan TEXT",
                [],
            )?;
        }
        if !job_columns.iter().any(|column| column == "config") {
            tx.execute("ALTER TABLE mailbox_jobs ADD COLUMN config TEXT", [])?;
        }
        if !job_columns
            .iter()
            .any(|column| column == "attention_reason")
        {
            tx.execute(
                "ALTER TABLE mailbox_jobs ADD COLUMN attention_reason TEXT",
                [],
            )?;
        }
        if !job_columns
            .iter()
            .any(|column| column == "destination_identity")
        {
            tx.execute(
                "ALTER TABLE mailbox_jobs ADD COLUMN destination_identity TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        if !job_columns.iter().any(|column| column == "batch_plan_id") {
            tx.execute(
                "ALTER TABLE mailbox_jobs ADD COLUMN batch_plan_id TEXT REFERENCES batch_plans(id)",
                [],
            )?;
        }
        if !job_columns.iter().any(|column| column == "row_overrides") {
            tx.execute("ALTER TABLE mailbox_jobs ADD COLUMN row_overrides TEXT", [])?;
        }
        // Older releases stored the generated preflight plan itself. Do not
        // carry that potentially sensitive configuration into the hardened
        // schema; an invalidated row must be preflighted again before live
        // admission.
        tx.execute(
                "UPDATE mailbox_jobs SET preflight_plan=NULL WHERE preflight_plan IS NOT NULL AND (length(preflight_plan) <> 64 OR preflight_plan GLOB '*[^0-9A-Fa-f]*')",
                [],
            )?;
        let run_columns = tx
            .prepare("PRAGMA table_info(runs)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !run_columns.iter().any(|column| column == "plan_snapshot") {
            tx.execute(
                "ALTER TABLE runs ADD COLUMN plan_snapshot TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        if !run_columns.iter().any(|column| column == "parent_run_id") {
            tx.execute(
                "ALTER TABLE runs ADD COLUMN parent_run_id TEXT REFERENCES runs(id)",
                [],
            )?;
        }
        if !run_columns.iter().any(|column| column == "phase_at_start") {
            tx.execute(
                "ALTER TABLE runs ADD COLUMN phase_at_start TEXT NOT NULL DEFAULT 'legacy_unknown'",
                [],
            )?;
        }
        let added_failure_code = !run_columns.iter().any(|column| column == "failure_code");
        if added_failure_code {
            tx.execute(
                "ALTER TABLE runs ADD COLUMN failure_code TEXT CHECK(failure_code IS NULL OR (length(failure_code) BETWEEN 1 AND 64 AND failure_code NOT GLOB '*[^a-z0-9._-]*'))",
                [],
            )?;
        }
        // Older runs already carry the same stable value as a tagged detail
        // marker. Promote only that bounded, validated token into its own
        // column; diagnostic prose remains untouched.
        if added_failure_code {
            tx.execute(
                "UPDATE runs SET failure_code=substr(detail,instr(detail,'[failure_code=')+length('[failure_code='),instr(substr(detail,instr(detail,'[failure_code=')+length('[failure_code=')),']')-1) WHERE failure_code IS NULL AND instr(detail,'[failure_code=')>0 AND instr(substr(detail,instr(detail,'[failure_code=')+length('[failure_code=')),']') BETWEEN 2 AND 65 AND substr(detail,instr(detail,'[failure_code=')+length('[failure_code='),instr(substr(detail,instr(detail,'[failure_code=')+length('[failure_code=')),']')-1) NOT GLOB '*[^a-z0-9._-]*'",
                [],
            )?;
        }
        let event_columns = tx
            .prepare("PRAGMA table_info(events)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !event_columns.iter().any(|column| column == "run_id") {
            tx.execute(
                "ALTER TABLE events ADD COLUMN run_id TEXT REFERENCES runs(id)",
                [],
            )?;
        }
        tx.execute(
            "CREATE INDEX IF NOT EXISTS idx_events_run_created ON events(run_id, created_at DESC)",
            [],
        )?;
        tx.execute(
                "CREATE INDEX IF NOT EXISTS idx_events_project_kind_id ON events(project_id, kind, id DESC)",
                [],
            )?;
        let process_columns = tx
            .prepare("PRAGMA table_info(active_processes)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !process_columns.iter().any(|column| column == "start_ticks") {
            tx.execute(
                "ALTER TABLE active_processes ADD COLUMN start_ticks INTEGER",
                [],
            )?;
        }
        if !process_columns
            .iter()
            .any(|column| column == "process_group")
        {
            tx.execute(
                "ALTER TABLE active_processes ADD COLUMN process_group INTEGER",
                [],
            )?;
        }
        if !process_columns.iter().any(|column| column == "session_id") {
            tx.execute(
                "ALTER TABLE active_processes ADD COLUMN session_id INTEGER",
                [],
            )?;
        }
        if !process_columns.iter().any(|column| column == "executable") {
            tx.execute(
                "ALTER TABLE active_processes ADD COLUMN executable TEXT NOT NULL DEFAULT ''",
                [],
            )?;
        }
        let history_columns = tx
            .prepare("PRAGMA table_info(evidence_history)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !history_columns
            .iter()
            .any(|column| column == "verification_method")
        {
            tx.execute(
                "ALTER TABLE evidence_history ADD COLUMN verification_method TEXT NOT NULL DEFAULT 'aggregate_engine'",
                [],
            )?;
        }
        if !history_columns
            .iter()
            .any(|column| column == "verification_outcome")
        {
            tx.execute("ALTER TABLE evidence_history ADD COLUMN verification_outcome TEXT NOT NULL DEFAULT 'incomplete'", [])?;
        }
        if !history_columns
            .iter()
            .any(|column| column == "probable_messages")
        {
            tx.execute("ALTER TABLE evidence_history ADD COLUMN probable_messages INTEGER NOT NULL DEFAULT 0", [])?;
        }
        for column in ["rfc_message_id_matches", "synthetic_identity_matches"] {
            if !history_columns.iter().any(|existing| existing == column) {
                tx.execute(
                    &format!("ALTER TABLE evidence_history ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0 CHECK({column} >= 0)"),
                    [],
                )?;
            }
        }
        if !history_columns
            .iter()
            .any(|column| column == "authoritative")
        {
            tx.execute(
                "ALTER TABLE evidence_history ADD COLUMN authoritative INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // Message-level verification columns (schema v8)
        if !columns.iter().any(|column| column == "extra_messages") {
            tx.execute(
                "ALTER TABLE evidence ADD COLUMN extra_messages INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !columns.iter().any(|column| column == "modified_messages") {
            tx.execute(
                "ALTER TABLE evidence ADD COLUMN modified_messages INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !columns.iter().any(|column| column == "missing_messages") {
            tx.execute(
                "ALTER TABLE evidence ADD COLUMN missing_messages INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !history_columns
            .iter()
            .any(|column| column == "extra_messages")
        {
            tx.execute(
                "ALTER TABLE evidence_history ADD COLUMN extra_messages INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !history_columns
            .iter()
            .any(|column| column == "modified_messages")
        {
            tx.execute(
                "ALTER TABLE evidence_history ADD COLUMN modified_messages INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        if !history_columns
            .iter()
            .any(|column| column == "missing_messages")
        {
            tx.execute(
                "ALTER TABLE evidence_history ADD COLUMN missing_messages INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }

        // Schema v10 makes an unknown imapsync unmatched count durable as
        // SQL NULL. Older schemas used NOT NULL and encoded missing proof as
        // the misleading value 1, so rebuild both tables transactionally.
        let evidence_unmatched_not_null: bool = tx.query_row(
            "SELECT \"notnull\" != 0 FROM pragma_table_info('evidence') WHERE name='unmatched_messages'",
            [],
            |row| row.get(0),
        )?;
        if evidence_unmatched_not_null {
            tx.execute_batch(
                "ALTER TABLE evidence RENAME TO evidence_legacy;
                 CREATE TABLE evidence (job_id TEXT PRIMARY KEY REFERENCES mailbox_jobs(id), verification_method TEXT NOT NULL DEFAULT 'aggregate_engine', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL CHECK(source_messages >= 0), destination_messages INTEGER NOT NULL CHECK(destination_messages >= 0), source_bytes INTEGER NOT NULL CHECK(source_bytes >= 0), destination_bytes INTEGER NOT NULL CHECK(destination_bytes >= 0), unmatched_messages INTEGER CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0), failed_messages INTEGER NOT NULL CHECK(failed_messages >= 0), source_folders INTEGER NOT NULL DEFAULT 0 CHECK(source_folders >= 0), destination_folders INTEGER NOT NULL DEFAULT 0 CHECK(destination_folders >= 0), authoritative INTEGER NOT NULL DEFAULT 0 CHECK(authoritative IN (0,1)), missing_messages INTEGER NOT NULL DEFAULT 0 CHECK(missing_messages >= 0), extra_messages INTEGER NOT NULL DEFAULT 0 CHECK(extra_messages >= 0), modified_messages INTEGER NOT NULL DEFAULT 0 CHECK(modified_messages >= 0), probable_messages INTEGER NOT NULL DEFAULT 0 CHECK(probable_messages >= 0), rfc_message_id_matches INTEGER NOT NULL DEFAULT 0 CHECK(rfc_message_id_matches >= 0), synthetic_identity_matches INTEGER NOT NULL DEFAULT 0 CHECK(synthetic_identity_matches >= 0), captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 INSERT INTO evidence SELECT job_id,'aggregate_engine','incomplete',source_messages,destination_messages,source_bytes,destination_bytes,CASE WHEN authoritative=0 AND unmatched_messages=1 THEN NULL ELSE unmatched_messages END,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,0,0,0,captured_at FROM evidence_legacy;
                 DROP TABLE evidence_legacy;
                 ALTER TABLE evidence_history RENAME TO evidence_history_legacy;
                 CREATE TABLE evidence_history (id INTEGER PRIMARY KEY, job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), run_id TEXT NOT NULL REFERENCES runs(id), verification_method TEXT NOT NULL DEFAULT 'aggregate_engine', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL CHECK(source_messages >= 0), destination_messages INTEGER NOT NULL CHECK(destination_messages >= 0), source_bytes INTEGER NOT NULL CHECK(source_bytes >= 0), destination_bytes INTEGER NOT NULL CHECK(destination_bytes >= 0), unmatched_messages INTEGER CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0), failed_messages INTEGER NOT NULL CHECK(failed_messages >= 0), source_folders INTEGER NOT NULL CHECK(source_folders >= 0), destination_folders INTEGER NOT NULL CHECK(destination_folders >= 0), authoritative INTEGER NOT NULL DEFAULT 0 CHECK(authoritative IN (0,1)), missing_messages INTEGER NOT NULL DEFAULT 0 CHECK(missing_messages >= 0), extra_messages INTEGER NOT NULL DEFAULT 0 CHECK(extra_messages >= 0), modified_messages INTEGER NOT NULL DEFAULT 0 CHECK(modified_messages >= 0), probable_messages INTEGER NOT NULL DEFAULT 0 CHECK(probable_messages >= 0), rfc_message_id_matches INTEGER NOT NULL DEFAULT 0 CHECK(rfc_message_id_matches >= 0), synthetic_identity_matches INTEGER NOT NULL DEFAULT 0 CHECK(synthetic_identity_matches >= 0), captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 INSERT INTO evidence_history SELECT id,job_id,run_id,'aggregate_engine','incomplete',source_messages,destination_messages,source_bytes,destination_bytes,CASE WHEN authoritative=0 AND unmatched_messages=1 THEN NULL ELSE unmatched_messages END,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,0,0,0,captured_at FROM evidence_history_legacy;
                 DROP TABLE evidence_history_legacy;",
            )?;
        }
        Self::ensure_evidence_counter_constraints(&tx)?;
        Self::ensure_evidence_history_run_foreign_key(&tx)?;

        // Schema v14 turns the one-row-per-mailbox evidence projection into
        // the fast-path source for current reports. Preserve the immutable
        // evidence_history ledger and bind this projection to its owning run.
        let evidence_columns = tx
            .prepare("PRAGMA table_info(evidence)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !evidence_columns.iter().any(|column| column == "run_id") {
            tx.execute(
                "ALTER TABLE evidence ADD COLUMN run_id TEXT REFERENCES runs(id)",
                [],
            )?;
        }
        tx.execute(
            "UPDATE evidence SET run_id=(SELECT latest.run_id FROM evidence_history latest WHERE latest.job_id=evidence.job_id ORDER BY latest.captured_at DESC,latest.id DESC LIMIT 1) WHERE run_id IS NULL",
            [],
        )?;

        let mismatch_columns = tx
            .prepare("PRAGMA table_info(message_mismatches)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if mismatch_columns.iter().any(|column| column == "subject") {
            tx.execute("ALTER TABLE message_mismatches DROP COLUMN subject", [])?;
        }
        for (column, definition) in [
            ("source_folder", "TEXT"),
            ("destination_folder", "TEXT"),
            ("source_uidvalidity", "INTEGER"),
            ("destination_uidvalidity", "INTEGER"),
            ("source_fingerprint", "TEXT"),
            ("destination_fingerprint", "TEXT"),
            ("source_folder_digest", "TEXT"),
            ("destination_folder_digest", "TEXT"),
        ] {
            if !mismatch_columns.iter().any(|existing| existing == column) {
                tx.execute(
                    &format!("ALTER TABLE message_mismatches ADD COLUMN {column} {definition}"),
                    [],
                )?;
            }
        }
        let pass_folder_columns = tx
            .prepare("PRAGMA table_info(transfer_pass_folders)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for column in ["scan_started_at", "scan_completed_at"] {
            if !pass_folder_columns
                .iter()
                .any(|existing| existing == column)
            {
                tx.execute(
                    &format!("ALTER TABLE transfer_pass_folders ADD COLUMN {column} TEXT"),
                    [],
                )?;
            }
        }
        for table in ["transfer_pass_folders", "verification_run_folders"] {
            let columns = tx
                .prepare(&format!("PRAGMA table_info({table})"))?
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for column in ["source_revalidated_at", "destination_revalidated_at"] {
                if !columns.iter().any(|existing| existing == column) {
                    tx.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"), [])?;
                }
            }
        }
        Self::ensure_runtime_numeric_constraints(&tx)?;
        // Older alpha versions did not enforce one active run per mailbox.
        // Reconcile those ledgers before creating the partial unique indexes;
        // otherwise an otherwise recoverable database would fail to open.
        Self::reconcile_duplicate_active_runs(&tx)?;
        Self::refresh_destination_identities(&tx)?;
        Self::purge_raw_output_events(&tx)?;
        tx.execute_batch(
                "DROP INDEX IF EXISTS one_running_run_per_job;
                 DROP INDEX IF EXISTS one_active_run_per_job;
                 CREATE UNIQUE INDEX one_running_run_per_job ON runs(job_id) WHERE job_id IS NOT NULL AND status='running';
                 CREATE UNIQUE INDEX one_active_run_per_job ON runs(job_id) WHERE job_id IS NOT NULL AND status IN ('queued','running');",
            )?;
        tx.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)?;
        tx.commit()?;
        Ok(())
    }

    fn oauth_credential_ids_from_run_snapshot(snapshot: &str) -> Result<Vec<String>, ()> {
        if snapshot.trim().is_empty() {
            return Ok(Vec::new());
        }
        let document = toml::from_str::<toml::Value>(snapshot).map_err(|_| ())?;
        let profile = document
            .get("profile")
            .and_then(toml::Value::as_table)
            .ok_or(())?;
        let mut ids = BTreeSet::new();
        for (field, required) in [
            ("source_credential_id", true),
            ("source_oauth_refresh_credential_id", false),
            ("destination_credential_id", true),
            ("destination_oauth_refresh_credential_id", false),
        ] {
            let value = match profile.get(field) {
                Some(value) => value,
                None if required => return Err(()),
                None => continue,
            };
            let id = value.as_str().ok_or(())?.trim();
            if super::valid_generated_oauth_keyring_id(id) {
                ids.insert(id.to_owned());
            }
        }
        Ok(ids.into_iter().collect())
    }

    /// Index one run's snapshot. Batch admission calls this once per mailbox,
    /// so its statements are cached on the connection.
    pub(super) fn index_run_oauth_snapshot_in_tx(
        tx: &rusqlite::Transaction<'_>,
        run_id: &str,
        snapshot: &str,
    ) -> rusqlite::Result<()> {
        let ids = Self::oauth_credential_ids_from_run_snapshot(snapshot);
        Self::set_run_oauth_references(tx, run_id, ids)
    }

    /// Replace a run's credential references; `Err` marks them uncertain.
    fn set_run_oauth_references(
        tx: &rusqlite::Transaction<'_>,
        run_id: &str,
        ids: Result<Vec<String>, ()>,
    ) -> rusqlite::Result<()> {
        tx.prepare_cached("DELETE FROM run_oauth_credential_refs WHERE run_id=?1")?
            .execute([run_id])?;
        let Ok(ids) = ids else {
            return Self::set_run_oauth_snapshot_status(tx, run_id, 2);
        };
        for credential_id in ids {
            tx.prepare_cached(
                "INSERT INTO run_oauth_credential_refs(run_id,credential_id) VALUES(?1,?2)",
            )?
            .execute(rusqlite::params![run_id, credential_id])?;
        }
        Self::set_run_oauth_snapshot_status(tx, run_id, 1)
    }

    /// Parse a batch of snapshots on a few threads. Parsing TOML is most of
    /// the work of indexing a large ledger, and other writers wait for it.
    /// An oversized, damaged or unparsable snapshot yields `Err`.
    fn parse_run_oauth_snapshots(
        batch: &[(String, Option<Vec<u8>>)],
    ) -> Vec<Result<Vec<String>, ()>> {
        const MIN_ROWS_PER_THREAD: usize = 16;
        let parse = |(_, snapshot): &(String, Option<Vec<u8>>)| {
            let snapshot = snapshot.as_deref().ok_or(())?;
            let snapshot = std::str::from_utf8(snapshot).map_err(|_| ())?;
            Self::oauth_credential_ids_from_run_snapshot(snapshot)
        };
        let threads = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(RUN_OAUTH_INDEX_MAX_THREADS)
            .min(batch.len() / MIN_ROWS_PER_THREAD);
        if threads < 2 {
            return batch.iter().map(parse).collect();
        }
        std::thread::scope(|scope| {
            let workers = batch
                .chunks(batch.len().div_ceil(threads))
                .map(|rows| scope.spawn(move || rows.iter().map(parse).collect::<Vec<_>>()))
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .flat_map(|worker| {
                    worker
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect()
        })
    }

    /// Record whether a run's snapshot was parsed (1) or is uncertain (2).
    fn set_run_oauth_snapshot_status(
        tx: &rusqlite::Transaction<'_>,
        run_id: &str,
        status: i64,
    ) -> rusqlite::Result<()> {
        tx.prepare_cached(
            "INSERT INTO run_oauth_snapshot_index(run_id,parse_status) VALUES(?1,?2) ON CONFLICT(run_id) DO UPDATE SET parse_status=excluded.parse_status",
        )?
        .execute(rusqlite::params![run_id, status])?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn refresh_pending_run_oauth_snapshot_references(&self) -> rusqlite::Result<()> {
        let tx = self.connection.unchecked_transaction()?;
        Self::index_pending_run_oauth_snapshots(&tx)?;
        tx.commit()
    }

    fn migrate_run_oauth_snapshot_index(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        // Rebuild the derived index from canonical immutable snapshots so a
        // dropped/incorrect update trigger cannot leave stale credential
        // references that appear complete.
        tx.execute("DELETE FROM run_oauth_credential_refs", [])?;
        tx.execute("DELETE FROM run_oauth_snapshot_index", [])?;
        tx.execute(
            "INSERT INTO run_oauth_snapshot_index(run_id,parse_status) SELECT id,0 FROM runs ORDER BY id",
            [],
        )?;
        Self::index_pending_run_oauth_snapshots(tx)
    }

    pub(super) fn index_pending_run_oauth_snapshots(
        tx: &rusqlite::Transaction<'_>,
    ) -> rusqlite::Result<()> {
        // Backfill only bounded identifiers and byte lengths first. Snapshot
        // text is fetched one row at a time and never exceeds either the
        // admission limit or this transaction's aggregate batch budget.
        tx.execute(
            "INSERT OR IGNORE INTO run_oauth_snapshot_index(run_id,parse_status)
             SELECT r.id,0 FROM runs r
             LEFT JOIN run_oauth_snapshot_index i ON i.run_id=r.id
             WHERE i.run_id IS NULL",
            [],
        )?;
        loop {
            let pending = tx
                .prepare(
                    "SELECT r.id,octet_length(r.plan_snapshot)
                     FROM run_oauth_snapshot_index i JOIN runs r ON r.id=i.run_id
                     WHERE i.parse_status=0 ORDER BY i.run_id LIMIT ?1",
                )?
                .query_map([RUN_OAUTH_INDEX_BATCH_ROWS], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if pending.is_empty() {
                break;
            }

            let mut batch_bytes = 0_u64;
            let mut batch = Vec::with_capacity(pending.len());
            for (run_id, snapshot_bytes) in pending {
                if snapshot_bytes > MAX_PERSISTED_PROFILE_BYTES as u64 {
                    batch.push((run_id, None));
                    continue;
                }
                if batch_bytes > 0
                    && batch_bytes.saturating_add(snapshot_bytes) > RUN_OAUTH_INDEX_BATCH_BYTES
                {
                    break;
                }
                // Read raw bytes: a snapshot with damaged encoding must leave
                // its ownership uncertain, not abort the whole migration.
                let snapshot: Vec<u8> = tx
                    .prepare_cached("SELECT CAST(plan_snapshot AS BLOB) FROM runs WHERE id=?1")?
                    .query_row([&run_id], |row| row.get(0))?;
                batch_bytes = batch_bytes.saturating_add(snapshot_bytes);
                batch.push((run_id, Some(snapshot)));
            }
            let parsed = Self::parse_run_oauth_snapshots(&batch);
            for ((run_id, _), ids) in batch.iter().zip(parsed) {
                Self::set_run_oauth_references(tx, run_id, ids)?;
            }
        }
        Ok(())
    }

    fn migrate_queue_search_index(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        tx.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS mailbox_queue_facts_search
                 USING fts5(search_key, tokenize='trigram');
             DROP TRIGGER IF EXISTS mailbox_queue_facts_search_insert;
             DROP TRIGGER IF EXISTS mailbox_queue_facts_search_update;
             DROP TRIGGER IF EXISTS mailbox_queue_facts_search_delete;
             CREATE TRIGGER mailbox_queue_facts_search_insert
             AFTER INSERT ON mailbox_queue_facts BEGIN
                 INSERT INTO mailbox_queue_facts_search(rowid,search_key)
                 VALUES(NEW.job_rowid,NEW.search_key);
             END;
             CREATE TRIGGER mailbox_queue_facts_search_update
             AFTER UPDATE OF job_rowid,project_id,search_key ON mailbox_queue_facts BEGIN
                 DELETE FROM mailbox_queue_facts_search WHERE rowid=OLD.job_rowid;
                 INSERT INTO mailbox_queue_facts_search(rowid,search_key)
                 VALUES(NEW.job_rowid,NEW.search_key);
             END;
             CREATE TRIGGER mailbox_queue_facts_search_delete
             AFTER DELETE ON mailbox_queue_facts BEGIN
                 DELETE FROM mailbox_queue_facts_search WHERE rowid=OLD.job_rowid;
             END;",
        )?;
        tx.execute("DELETE FROM mailbox_queue_facts_search", [])?;
        tx.execute(
            "INSERT INTO mailbox_queue_facts_search(rowid,search_key)
             SELECT job_rowid,search_key
             FROM mailbox_queue_facts",
            [],
        )?;
        Ok(())
    }

    /// Version 30: per-mailbox run and acceptance counts on the queue facts,
    /// kept current by triggers, so the presented state of every queue row is
    /// derived from one narrow index instead of probing `runs` per row. The
    /// counts are recomputed whenever the migration transaction runs, which
    /// also repairs a ledger whose triggers were missing.
    fn migrate_queue_fact_run_counts(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        let columns = tx
            .prepare("PRAGMA table_info(mailbox_queue_facts)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        for (column, definition) in [
            (
                "runs_total",
                "runs_total INTEGER NOT NULL DEFAULT 0 CHECK(runs_total >= 0)",
            ),
            (
                "runs_queued",
                "runs_queued INTEGER NOT NULL DEFAULT 0 CHECK(runs_queued >= 0)",
            ),
            (
                "acceptances",
                "acceptances INTEGER NOT NULL DEFAULT 0 CHECK(acceptances >= 0)",
            ),
        ] {
            if !columns.contains(column) {
                tx.execute(
                    &format!("ALTER TABLE mailbox_queue_facts ADD COLUMN {definition}"),
                    [],
                )?;
            }
        }
        tx.execute_batch(QUEUE_FACT_COUNT_TRIGGERS)?;
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_mailbox_queue_facts_presented ON mailbox_queue_facts(project_id, state, runs_queued, runs_total, acceptances);
             UPDATE mailbox_queue_facts SET
                 runs_total=(SELECT COUNT(*) FROM runs r WHERE r.job_id=mailbox_queue_facts.job_id),
                 runs_queued=(SELECT COUNT(*) FROM runs r WHERE r.job_id=mailbox_queue_facts.job_id AND r.status='queued'),
                 acceptances=(SELECT COUNT(*) FROM verification_acceptances a WHERE a.job_id=mailbox_queue_facts.job_id);",
        )?;
        Ok(())
    }

    fn migrate_webhook_delivery_leases(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        let table_sql: String = tx.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='webhook_deliveries'",
            [],
            |row| row.get(0),
        )?;
        if !table_sql.contains("'delivering'") {
            tx.execute_batch("DROP TRIGGER IF EXISTS events_webhook_outbox;")?;
            tx.execute_batch(
                "CREATE TABLE webhook_deliveries_v24 (
                    event_id TEXT PRIMARY KEY,
                    project_id TEXT NOT NULL,
                    event_type TEXT NOT NULL,
                    payload TEXT NOT NULL,
                    endpoint_digest TEXT NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
                    status TEXT NOT NULL DEFAULT 'queued' CHECK(status IN ('queued','delivering','delivered','dead_letter')),
                    last_error TEXT,
                    next_attempt_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    delivered_at TEXT,
                    lease_owner TEXT,
                    lease_until TEXT
                 );
                 INSERT INTO webhook_deliveries_v24(event_id,project_id,event_type,payload,endpoint_digest,attempts,status,last_error,next_attempt_at,created_at,delivered_at)
                 SELECT event_id,project_id,event_type,payload,
                        CASE WHEN event_type='migration.status_snapshot' OR status!='queued' THEN endpoint_digest ELSE '' END,
                        attempts,status,last_error,next_attempt_at,created_at,delivered_at
                 FROM webhook_deliveries;
                 DROP TABLE webhook_deliveries;
                 ALTER TABLE webhook_deliveries_v24 RENAME TO webhook_deliveries;",
            )?;
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_due ON webhook_deliveries(endpoint_digest, status, next_attempt_at, created_at);
             CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_project_due ON webhook_deliveries(project_id, endpoint_digest, status, next_attempt_at, created_at);",
        )?;
        Ok(())
    }

    fn ensure_evidence_counter_constraints(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        let has_constraints = |table: &str| -> rusqlite::Result<bool> {
            let sql: String = tx.query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| row.get(0),
            )?;
            let checks = sqlite_check_expressions(&sql);
            let required = [
                "source_messages>=0",
                "destination_messages>=0",
                "source_bytes>=0",
                "destination_bytes>=0",
                "unmatched_messagesisnullorunmatched_messages>=0",
                "failed_messages>=0",
                "source_folders>=0",
                "destination_folders>=0",
                "authoritativein(0,1)",
                "missing_messages>=0",
                "extra_messages>=0",
                "modified_messages>=0",
                "probable_messages>=0",
                "rfc_message_id_matches>=0",
                "synthetic_identity_matches>=0",
            ];
            Ok(required
                .iter()
                .all(|required| checks.iter().any(|check| check == required)))
        };
        if has_constraints("evidence")? && has_constraints("evidence_history")? {
            return Ok(());
        }
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_evidence_history_job_captured;
             ALTER TABLE evidence RENAME TO evidence_unconstrained;
             CREATE TABLE evidence (job_id TEXT PRIMARY KEY REFERENCES mailbox_jobs(id), verification_method TEXT NOT NULL DEFAULT 'aggregate_engine', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL CHECK(source_messages >= 0), destination_messages INTEGER NOT NULL CHECK(destination_messages >= 0), source_bytes INTEGER NOT NULL CHECK(source_bytes >= 0), destination_bytes INTEGER NOT NULL CHECK(destination_bytes >= 0), unmatched_messages INTEGER CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0), failed_messages INTEGER NOT NULL CHECK(failed_messages >= 0), source_folders INTEGER NOT NULL DEFAULT 0 CHECK(source_folders >= 0), destination_folders INTEGER NOT NULL DEFAULT 0 CHECK(destination_folders >= 0), authoritative INTEGER NOT NULL DEFAULT 0 CHECK(authoritative IN (0,1)), missing_messages INTEGER NOT NULL DEFAULT 0 CHECK(missing_messages >= 0), extra_messages INTEGER NOT NULL DEFAULT 0 CHECK(extra_messages >= 0), modified_messages INTEGER NOT NULL DEFAULT 0 CHECK(modified_messages >= 0), probable_messages INTEGER NOT NULL DEFAULT 0 CHECK(probable_messages >= 0), rfc_message_id_matches INTEGER NOT NULL DEFAULT 0 CHECK(rfc_message_id_matches >= 0), synthetic_identity_matches INTEGER NOT NULL DEFAULT 0 CHECK(synthetic_identity_matches >= 0), captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
             INSERT INTO evidence SELECT job_id,verification_method,verification_outcome,source_messages,destination_messages,source_bytes,destination_bytes,unmatched_messages,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,probable_messages,rfc_message_id_matches,synthetic_identity_matches,captured_at FROM evidence_unconstrained;
             DROP TABLE evidence_unconstrained;
             ALTER TABLE evidence_history RENAME TO evidence_history_unconstrained;
             CREATE TABLE evidence_history (id INTEGER PRIMARY KEY, job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), run_id TEXT NOT NULL REFERENCES runs(id), verification_method TEXT NOT NULL DEFAULT 'aggregate_engine', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL CHECK(source_messages >= 0), destination_messages INTEGER NOT NULL CHECK(destination_messages >= 0), source_bytes INTEGER NOT NULL CHECK(source_bytes >= 0), destination_bytes INTEGER NOT NULL CHECK(destination_bytes >= 0), unmatched_messages INTEGER CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0), failed_messages INTEGER NOT NULL CHECK(failed_messages >= 0), source_folders INTEGER NOT NULL CHECK(source_folders >= 0), destination_folders INTEGER NOT NULL CHECK(destination_folders >= 0), authoritative INTEGER NOT NULL DEFAULT 0 CHECK(authoritative IN (0,1)), missing_messages INTEGER NOT NULL DEFAULT 0 CHECK(missing_messages >= 0), extra_messages INTEGER NOT NULL DEFAULT 0 CHECK(extra_messages >= 0), modified_messages INTEGER NOT NULL DEFAULT 0 CHECK(modified_messages >= 0), probable_messages INTEGER NOT NULL DEFAULT 0 CHECK(probable_messages >= 0), rfc_message_id_matches INTEGER NOT NULL DEFAULT 0 CHECK(rfc_message_id_matches >= 0), synthetic_identity_matches INTEGER NOT NULL DEFAULT 0 CHECK(synthetic_identity_matches >= 0), captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
             INSERT INTO evidence_history SELECT id,job_id,run_id,verification_method,verification_outcome,source_messages,destination_messages,source_bytes,destination_bytes,unmatched_messages,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,probable_messages,rfc_message_id_matches,synthetic_identity_matches,captured_at FROM evidence_history_unconstrained;
             DROP TABLE evidence_history_unconstrained;
             CREATE INDEX IF NOT EXISTS idx_evidence_history_job_captured ON evidence_history(job_id, captured_at DESC);",
        )?;
        Ok(())
    }

    fn ensure_evidence_history_run_foreign_key(
        tx: &rusqlite::Transaction<'_>,
    ) -> rusqlite::Result<()> {
        let has_run_foreign_key: bool = tx
            .prepare("PRAGMA foreign_key_list(evidence_history)")?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .any(|(table, from, to, on_update, on_delete, match_type)| {
                table == "runs"
                    && from == "run_id"
                    && to == "id"
                    && on_update == "NO ACTION"
                    && on_delete == "NO ACTION"
                    && match_type == "NONE"
            });
        if has_run_foreign_key {
            return Ok(());
        }
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_evidence_history_job_captured;
             ALTER TABLE evidence_history RENAME TO evidence_history_legacy;
             CREATE TABLE evidence_history (id INTEGER PRIMARY KEY, job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), run_id TEXT NOT NULL REFERENCES runs(id), verification_method TEXT NOT NULL DEFAULT 'aggregate_engine', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL CHECK(source_messages >= 0), destination_messages INTEGER NOT NULL CHECK(destination_messages >= 0), source_bytes INTEGER NOT NULL CHECK(source_bytes >= 0), destination_bytes INTEGER NOT NULL CHECK(destination_bytes >= 0), unmatched_messages INTEGER CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0), failed_messages INTEGER NOT NULL CHECK(failed_messages >= 0), source_folders INTEGER NOT NULL CHECK(source_folders >= 0), destination_folders INTEGER NOT NULL CHECK(destination_folders >= 0), authoritative INTEGER NOT NULL DEFAULT 0 CHECK(authoritative IN (0,1)), missing_messages INTEGER NOT NULL DEFAULT 0 CHECK(missing_messages >= 0), extra_messages INTEGER NOT NULL DEFAULT 0 CHECK(extra_messages >= 0), modified_messages INTEGER NOT NULL DEFAULT 0 CHECK(modified_messages >= 0), probable_messages INTEGER NOT NULL DEFAULT 0 CHECK(probable_messages >= 0), rfc_message_id_matches INTEGER NOT NULL DEFAULT 0 CHECK(rfc_message_id_matches >= 0), synthetic_identity_matches INTEGER NOT NULL DEFAULT 0 CHECK(synthetic_identity_matches >= 0), captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
             INSERT INTO evidence_history SELECT id,job_id,run_id,verification_method,verification_outcome,source_messages,destination_messages,source_bytes,destination_bytes,unmatched_messages,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,probable_messages,rfc_message_id_matches,synthetic_identity_matches,captured_at FROM evidence_history_legacy;
             DROP TABLE evidence_history_legacy;
             CREATE INDEX idx_evidence_history_job_captured ON evidence_history(job_id, captured_at DESC);",
        )
    }

    fn ensure_runtime_numeric_constraints(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        let has_checks = |table: &str, required: &[&str]| -> rusqlite::Result<bool> {
            let sql: String = tx.query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| row.get(0),
            )?;
            let checks = sqlite_check_expressions(&sql);
            Ok(required
                .iter()
                .all(|required| checks.iter().any(|check| check == required)))
        };
        let process_checks = [
            "pid>=0",
            "start_ticksisnullorstart_ticks>=0",
            "process_groupisnullorprocess_group>=0",
            "session_idisnullorsession_id>=0",
        ];
        if !has_checks("active_processes", &process_checks)? {
            tx.execute_batch(
                "ALTER TABLE active_processes RENAME TO active_processes_legacy;
                 CREATE TABLE active_processes (run_id TEXT NOT NULL REFERENCES runs(id), job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), pid INTEGER NOT NULL CHECK(pid >= 0), start_ticks INTEGER CHECK(start_ticks IS NULL OR start_ticks >= 0), process_group INTEGER CHECK(process_group IS NULL OR process_group >= 0), session_id INTEGER CHECK(session_id IS NULL OR session_id >= 0), executable TEXT NOT NULL DEFAULT '', started_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, PRIMARY KEY(run_id, job_id));
                 INSERT INTO active_processes(run_id,job_id,pid,start_ticks,process_group,session_id,executable,started_at) SELECT run_id,job_id,pid,start_ticks,process_group,session_id,executable,started_at FROM active_processes_legacy;
                 DROP TABLE active_processes_legacy;
                 CREATE INDEX IF NOT EXISTS idx_active_processes_pid ON active_processes(pid);",
            )?;
        }
        let mismatch_checks = [
            "source_size_bytesisnullorsource_size_bytes>=0",
            "dest_size_bytesisnullordest_size_bytes>=0",
            "source_uidvalidityisnullorsource_uidvalidity>=0",
            "destination_uidvalidityisnullordestination_uidvalidity>=0",
        ];
        if !has_checks("message_mismatches", &mismatch_checks)? {
            tx.execute_batch(
                "DROP INDEX IF EXISTS idx_message_mismatches_job_run;
                 DROP INDEX IF EXISTS idx_message_mismatches_job_run_key;
                 ALTER TABLE message_mismatches RENAME TO message_mismatches_legacy;
                 CREATE TABLE message_mismatches (id TEXT PRIMARY KEY, job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), run_id TEXT NOT NULL REFERENCES runs(id), mismatch_type TEXT NOT NULL, source_uid TEXT, dest_uid TEXT, source_message_id TEXT, dest_message_id TEXT, source_size_bytes INTEGER CHECK(source_size_bytes IS NULL OR source_size_bytes >= 0), dest_size_bytes INTEGER CHECK(dest_size_bytes IS NULL OR dest_size_bytes >= 0), source_date TEXT, dest_date TEXT, source_folder TEXT, destination_folder TEXT, source_uidvalidity INTEGER CHECK(source_uidvalidity IS NULL OR source_uidvalidity >= 0), destination_uidvalidity INTEGER CHECK(destination_uidvalidity IS NULL OR destination_uidvalidity >= 0), source_fingerprint TEXT, destination_fingerprint TEXT, recorded_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, source_folder_digest TEXT, destination_folder_digest TEXT);
                 INSERT INTO message_mismatches(id,job_id,run_id,mismatch_type,source_uid,dest_uid,source_message_id,dest_message_id,source_size_bytes,dest_size_bytes,source_date,dest_date,source_folder,destination_folder,source_uidvalidity,destination_uidvalidity,source_fingerprint,destination_fingerprint,recorded_at,source_folder_digest,destination_folder_digest) SELECT id,job_id,run_id,mismatch_type,source_uid,dest_uid,source_message_id,dest_message_id,source_size_bytes,dest_size_bytes,source_date,dest_date,source_folder,destination_folder,source_uidvalidity,destination_uidvalidity,source_fingerprint,destination_fingerprint,recorded_at,source_folder_digest,destination_folder_digest FROM message_mismatches_legacy;
                 DROP TABLE message_mismatches_legacy;
                 CREATE INDEX IF NOT EXISTS idx_message_mismatches_job_run ON message_mismatches(job_id, run_id, recorded_at);
                 CREATE INDEX IF NOT EXISTS idx_message_mismatches_job_run_key ON message_mismatches(job_id, run_id);",
            )?;
        }
        Ok(())
    }

    fn refresh_destination_identities(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        let rows = tx
            .prepare("SELECT id,destination_mailbox,config FROM mailbox_jobs")?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (job_id, destination, config) in rows {
            let identity = normalized_destination_identity(&destination, config.as_deref());
            tx.execute(
                "UPDATE mailbox_jobs SET destination_identity=?1 WHERE id=?2 AND destination_identity<>?1",
                params![identity, job_id],
            )?;
        }
        Ok(())
    }

    fn rebuild_mailbox_jobs_with_foreign_key(
        tx: &rusqlite::Transaction<'_>,
    ) -> rusqlite::Result<()> {
        let has_project_foreign_key: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_list('mailbox_jobs') WHERE \"from\"='project_id' AND \"table\"='projects' AND \"to\"='id')",
            [],
            |row| row.get(0),
        )?;
        if has_project_foreign_key {
            return Ok(());
        }
        // SQLite cannot add a foreign key to an existing table. Rebuild only
        // legacy layouts that predate the constraint, retaining all data.
        // Placeholder projects keep old orphaned job rows recoverable while
        // making the repaired relationship explicit.
        tx.execute_batch(
            "DROP INDEX IF EXISTS idx_mailbox_jobs_project_state;
             INSERT OR IGNORE INTO projects(id,name,source_endpoint,destination_endpoint,phase)
             SELECT DISTINCT project_id, 'Legacy project', '', '', 'planning'
             FROM mailbox_jobs WHERE project_id IS NOT NULL;
             ALTER TABLE mailbox_jobs RENAME TO mailbox_jobs_legacy;
             CREATE TABLE mailbox_jobs (
                 id TEXT PRIMARY KEY,
                 project_id TEXT NOT NULL REFERENCES projects(id),
                 source_mailbox TEXT NOT NULL,
                 destination_mailbox TEXT NOT NULL,
                 destination_identity TEXT NOT NULL DEFAULT '',
                 state TEXT NOT NULL,
                 attempt INTEGER NOT NULL DEFAULT 0 CHECK(attempt >= 0),
                 checkpoint TEXT,
                 preflight_plan TEXT,
                 config TEXT,
                 attention_reason TEXT
             );
             INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,destination_identity,state,attempt,checkpoint,preflight_plan,config,attention_reason)
             SELECT id,project_id,source_mailbox,destination_mailbox,destination_identity,state,attempt,checkpoint,preflight_plan,config,attention_reason
             FROM mailbox_jobs_legacy;
             DROP TABLE mailbox_jobs_legacy;",
        )?;
        Ok(())
    }

    fn prepare_legacy_mailbox_jobs(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='mailbox_jobs')",
            [],
            |row| row.get(0),
        )?;
        if !exists {
            return Ok(());
        }
        let has_project_foreign_key: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_foreign_key_list('mailbox_jobs') WHERE \"from\"='project_id' AND \"table\"='projects' AND \"to\"='id')",
            [],
            |row| row.get(0),
        )?;
        if has_project_foreign_key {
            return Ok(());
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, source_endpoint TEXT NOT NULL, destination_endpoint TEXT NOT NULL, phase TEXT NOT NULL, created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);",
        )?;
        let columns = tx
            .prepare("PRAGMA table_info(mailbox_jobs)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (column, definition) in [
            ("destination_identity", "TEXT NOT NULL DEFAULT ''"),
            ("preflight_plan", "TEXT"),
            ("config", "TEXT"),
            ("attention_reason", "TEXT"),
            ("batch_plan_id", "TEXT"),
            ("row_overrides", "TEXT"),
        ] {
            if !columns.iter().any(|existing| existing == column) {
                tx.execute(
                    &format!("ALTER TABLE mailbox_jobs ADD COLUMN {column} {definition}"),
                    [],
                )?;
            }
        }
        Self::rebuild_mailbox_jobs_with_foreign_key(tx)
    }

    fn purge_raw_output_events(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        tx.execute("DELETE FROM events WHERE kind='run_output'", [])?;
        Ok(())
    }

    fn reconcile_duplicate_active_runs(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
        let duplicate_jobs = tx
                .prepare(
                    "SELECT job_id FROM runs WHERE job_id IS NOT NULL AND status IN ('queued','running') GROUP BY job_id HAVING COUNT(*) > 1",
                )?
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        if duplicate_jobs.is_empty() {
            return Ok(());
        }
        for job_id in duplicate_jobs {
            let run_ids = tx
                    .prepare(
                        "SELECT id FROM runs WHERE job_id=?1 AND status IN ('queued','running') ORDER BY started_at DESC, rowid DESC",
                    )?
                    .query_map([&job_id], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
            for run_id in run_ids.into_iter().skip(1) {
                let project_id: String = tx.query_row(
                    "SELECT project_id FROM runs WHERE id=?1",
                    [&run_id],
                    |row| row.get(0),
                )?;
                tx.execute(
                        "UPDATE runs SET status='abandoned',finished_at=CURRENT_TIMESTAMP,detail='Superseded duplicate active run repaired during schema migration' WHERE id=?1 AND status IN ('queued','running')",
                        [&run_id],
                    )?;
                tx.execute(
                        "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,?2,'schema_repaired_duplicate_run',?3)",
                        params![project_id, run_id, format!("repaired duplicate active run for mailbox {job_id}")],
                    )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod schema_check_expression_tests {
    use super::sqlite_check_expressions;

    #[test]
    fn extracts_real_nested_checks_but_ignores_literals_and_comments() {
        let ddl = r#"CREATE TABLE evidence (
            note TEXT DEFAULT 'CHECK(source_messages >= 0)',
            other TEXT DEFAULT "CHECK(destination_messages >= 0)",
            /* CHECK(source_bytes >= 0) */
            source_messages INTEGER CHECK (source_messages >= 0),
            CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0),
            CHECK(length(')') > 0)
        )"#;
        let checks = sqlite_check_expressions(ddl);
        assert!(checks.contains(&"source_messages>=0".to_owned()));
        assert!(checks.contains(&"unmatched_messagesisnullorunmatched_messages>=0".to_owned()));
        assert!(checks.contains(&"length(')')>0".to_owned()));
        assert!(!checks.contains(&"destination_messages>=0".to_owned()));
        assert!(!checks.contains(&"source_bytes>=0".to_owned()));
    }

    #[test]
    fn ignores_check_text_in_identifier_names_and_line_comments() {
        let ddl =
            "CREATE TABLE t ([CHECK(source_messages >= 0)] TEXT) -- CHECK(source_messages >= 0)\n";
        assert!(sqlite_check_expressions(ddl).is_empty());
    }
}

#[cfg(test)]
mod database_identity_tests {
    use super::{StateStore, database_identity, verify_database_identity};

    #[test]
    fn readonly_store_is_reusable_only_for_its_original_file_path() {
        let directory = crate::credentials::create_secret_directory().unwrap();
        let path = directory.join("state.db");
        drop(StateStore::open(&path).unwrap());

        let store = StateStore::open_readonly(&path).unwrap();
        assert!(store.database_path_matches(&path).unwrap());

        let memory_store = StateStore::in_memory().unwrap();
        assert!(!memory_store.database_path_matches(&path).unwrap());
        drop((store, memory_store));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replaced_database_path_is_detected() {
        let directory = crate::credentials::create_secret_directory().unwrap();
        let path = directory.join("state.db");
        let replacement = directory.join("replacement.db");
        std::fs::write(&path, b"original").unwrap();
        std::fs::write(&replacement, b"replacement").unwrap();
        let identity = database_identity(&path).unwrap();
        verify_database_identity(&path, identity).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        let error = verify_database_identity(&path, identity).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
mod migration_backup_tests {
    use super::should_backup_database;
    use std::io::ErrorKind;

    #[test]
    fn backup_decision_propagates_metadata_errors_instead_of_treating_them_as_empty() {
        let missing = std::env::temp_dir().join(format!(
            "mailswiftsync-missing-upgrade-ledger-{}",
            uuid::Uuid::new_v4()
        ));
        let error = should_backup_database(&missing, true).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound);
        assert!(!should_backup_database(&missing, false).unwrap());
    }

    #[test]
    fn backup_decision_skips_empty_files_and_preserves_nonempty_files() {
        let directory = crate::credentials::create_secret_directory().unwrap();
        let empty = directory.join("empty.db");
        let populated = directory.join("populated.db");
        std::fs::write(&empty, []).unwrap();
        std::fs::write(&populated, b"ledger").unwrap();
        assert!(!should_backup_database(&empty, true).unwrap());
        assert!(should_backup_database(&populated, true).unwrap());
        std::fs::remove_dir_all(directory).unwrap();
    }
}

/// Copy every page in one backup step. SQLite restarts a stepped backup
/// whenever another connection writes to the source between steps, so a
/// ledger backup taken while a migration is writing could restart until the
/// writer paused, possibly for hours. One step reads a single consistent WAL
/// snapshot without blocking the writer.
fn copy_all_pages(backup: &backup::Backup<'_, '_>) -> rusqlite::Result<()> {
    // A busy or locked step copies nothing; retry within the same bound as
    // the connections' busy_timeout.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match backup.step(-1)? {
            backup::StepResult::Done => return Ok(()),
            backup::StepResult::More => {}
            _ => {
                if std::time::Instant::now() >= deadline {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                        Some("ledger backup source stayed busy".into()),
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}
