//! Central control-plane state: tenants, users, grants, sessions, API keys,
//! projects, and the audit log, in one SQLite file owned by the service.
//!
//! Tenant isolation is enforced here as well as in the API: every query for
//! a tenant-owned row names the tenant, so an identifier from another tenant
//! simply matches nothing. Mailbox credentials are never stored; project
//! plans are refused when they carry credential-like fields.

use super::audit::{AuditEntry, chain_hash};
use super::authn::{self, TokenKind};
use super::authz::{Credential, Grant, Permission, Principal, Role};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;
use zeroize::Zeroizing;

const SCHEMA_VERSION: i64 = 7;
/// Expired sessions and enrollment tokens are kept this long (the audit log
/// keeps the history), so those tables stay proportional to current use.
pub(super) const EXPIRED_CREDENTIAL_KEEP_SECONDS: i64 = 7 * 24 * 60 * 60;
pub(super) const SESSION_SECONDS: i64 = 12 * 60 * 60;
pub(super) const MAX_API_KEY_DAYS: i64 = 365;
/// Wrong passwords from one client (address or IPv6 /64) before that
/// client is locked out of the account.
pub(super) const LOCKOUT_FAILURES: i64 = 5;
/// Wrong passwords from all clients together before the account itself is
/// locked: a guard against guessing spread over many networks, set high so
/// that one attacker cannot lock a known account out from a single place.
pub(super) const ACCOUNT_LOCKOUT_FAILURES: i64 = 50;
/// How long a lock lasts, and how long a failure is remembered.
const LOCKOUT_SECONDS: i64 = 15 * 60;

/// Control-plane database version 5: per-client login failures.
const SCHEMA_V5_LOGIN: &str = "
CREATE TABLE login_failures(
    user_id TEXT NOT NULL REFERENCES users(id),
    client TEXT NOT NULL,
    failures INTEGER NOT NULL CHECK(failures >= 0),
    last_failure_at INTEGER NOT NULL,
    locked_until INTEGER,
    PRIMARY KEY(user_id, client)
) STRICT;
";
pub(super) const MAX_PLAN_BYTES: usize = 256 * 1024;
const MAX_NAME_CHARS: usize = 200;

const SCHEMA: &str = "
CREATE TABLE tenants(
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
) STRICT;
CREATE TABLE users(
    id TEXT PRIMARY KEY,
    email TEXT NOT NULL UNIQUE COLLATE NOCASE,
    display_name TEXT NOT NULL,
    password_hash TEXT,
    failed_logins INTEGER NOT NULL DEFAULT 0 CHECK(failed_logins >= 0),
    locked_until INTEGER,
    disabled_at INTEGER,
    created_at INTEGER NOT NULL
) STRICT;
CREATE TABLE role_grants(
    user_id TEXT NOT NULL REFERENCES users(id),
    role TEXT NOT NULL CHECK(role IN ('administrator','manager','engineer','technician','auditor','customer')),
    tenant_id TEXT REFERENCES tenants(id),
    granted_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    CHECK((role = 'administrator') = (tenant_id IS NULL))
) STRICT;
CREATE UNIQUE INDEX role_grants_unique ON role_grants(user_id, role, COALESCE(tenant_id, ''));
CREATE TABLE sessions(
    token_hash BLOB PRIMARY KEY CHECK(length(token_hash) = 32),
    user_id TEXT NOT NULL REFERENCES users(id),
    method TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    revoked_at INTEGER
) STRICT;
CREATE INDEX sessions_user ON sessions(user_id);
CREATE TABLE api_keys(
    id TEXT PRIMARY KEY,
    key_hash BLOB NOT NULL UNIQUE CHECK(length(key_hash) = 32),
    owner_user_id TEXT NOT NULL REFERENCES users(id),
    tenant_id TEXT NOT NULL REFERENCES tenants(id),
    name TEXT NOT NULL,
    scopes TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    revoked_at INTEGER,
    last_used_at INTEGER
) STRICT;
CREATE INDEX api_keys_owner ON api_keys(owner_user_id);
CREATE TABLE projects(
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL REFERENCES tenants(id),
    name TEXT NOT NULL,
    plan TEXT NOT NULL,
    plan_revision INTEGER NOT NULL CHECK(plan_revision >= 1),
    plan_changed_by TEXT NOT NULL,
    approved_revision INTEGER,
    approved_by TEXT,
    created_at INTEGER NOT NULL,
    UNIQUE(tenant_id, name)
) STRICT;
CREATE TABLE audit_log(
    seq INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    request_id TEXT NOT NULL,
    actor TEXT NOT NULL,
    tenant_id TEXT,
    action TEXT NOT NULL,
    resource TEXT NOT NULL,
    decision TEXT NOT NULL CHECK(decision IN ('allow','deny')),
    detail TEXT NOT NULL,
    prev_hash BLOB NOT NULL CHECK(length(prev_hash) = 32),
    hash BLOB NOT NULL CHECK(length(hash) = 32)
) STRICT;
CREATE INDEX audit_log_tenant ON audit_log(tenant_id, seq);
CREATE TRIGGER audit_log_no_update BEFORE UPDATE ON audit_log
    BEGIN SELECT RAISE(ABORT, 'the audit log is append-only'); END;
CREATE TRIGGER audit_log_no_delete BEFORE DELETE ON audit_log
    BEGIN SELECT RAISE(ABORT, 'the audit log is append-only'); END;
";

pub(super) fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// Who is acting, for audit entries written alongside a mutation.
#[derive(Clone, Debug)]
pub(super) struct Actor<'a> {
    pub(super) request_id: &'a str,
    pub(super) label: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum StoreError {
    /// The request conflicts with current state (duplicate name, stale
    /// approval, separation of duties).
    Conflict(String),
    /// The request is malformed.
    Invalid(String),
    /// The named resource does not exist in the caller's scope.
    NotFound,
    Internal(String),
}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        match &error {
            rusqlite::Error::SqliteFailure(failure, _)
                if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                StoreError::Conflict("the change conflicts with an existing record".into())
            }
            _ => StoreError::Internal(error.to_string()),
        }
    }
}

pub(super) type StoreResult<T> = Result<T, StoreError>;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LoginError {
    /// Unknown user, wrong password, disabled account, or no password: one
    /// answer for all, so accounts cannot be enumerated.
    Rejected,
    Locked,
    Throttled,
    Busy,
    Internal(String),
}

fn map_password_admission(error: authn::PasswordAdmissionError) -> LoginError {
    match error {
        authn::PasswordAdmissionError::Throttled => LoginError::Throttled,
        authn::PasswordAdmissionError::Busy => LoginError::Busy,
        authn::PasswordAdmissionError::Internal(message) => LoginError::Internal(message),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct Tenant {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct User {
    pub(super) id: String,
    pub(super) email: String,
    pub(super) display_name: String,
    pub(super) has_password: bool,
    pub(super) disabled: bool,
    pub(super) grants: Vec<GrantView>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct GrantView {
    pub(super) role: &'static str,
    pub(super) tenant_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct ApiKeyView {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) tenant_id: String,
    pub(super) scopes: Vec<String>,
    pub(super) created_at: i64,
    pub(super) expires_at: i64,
    pub(super) revoked: bool,
    pub(super) last_used_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct Project {
    pub(super) id: String,
    pub(super) tenant_id: String,
    pub(super) name: String,
    /// The plan header; its mailboxes are paged from
    /// `GET …/plan/mailboxes`.
    pub(super) plan: serde_json::Value,
    pub(super) plan_mailboxes: i64,
    pub(super) plan_revision: i64,
    pub(super) plan_changed_by: String,
    pub(super) approved: bool,
    pub(super) approved_revision: Option<i64>,
    pub(super) approved_by: Option<String>,
    pub(super) created_at: i64,
}

pub(super) struct Store {
    connection: Mutex<Connection>,
}

impl Store {
    /// Open (creating if needed) the control-plane database at `path`. A new
    /// file is created owner-only; an existing file must already be.
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        let existed = path.exists();
        if !existed {
            crate::credentials::open_secret_file(path)
                .map_err(|error| format!("could not create {}: {error}", path.display()))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
            if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
                return Err(format!(
                    "{} must be a regular file readable only by its owner (0600)",
                    path.display()
                ));
            }
            if metadata.uid() != unsafe { libc::geteuid() } {
                return Err(format!(
                    "{} must be owned by the user running the control plane",
                    path.display()
                ));
            }
        }
        let connection = Connection::open(path)
            .map_err(|error| format!("could not open {}: {error}", path.display()))?;
        Self::from_connection(connection)
    }

    #[cfg(test)]
    pub(super) fn in_memory() -> Self {
        Self::from_connection(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn from_connection(connection: Connection) -> Result<Self, String> {
        authn::initialize_password_timing_equalizer()?;
        connection
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000; PRAGMA secure_delete=ON;",
            )
            .map_err(|error| format!("could not configure the database: {error}"))?;
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        match version {
            0..=6 => {
                let base = if version == 0 { SCHEMA } else { "" };
                let workers = if version <= 1 {
                    super::workers::SCHEMA_V2
                } else {
                    ""
                };
                let oidc = if version <= 2 {
                    super::oidc::SCHEMA_V3
                } else {
                    ""
                };
                let assignments = if version <= 3 {
                    super::workers::SCHEMA_V4
                } else {
                    ""
                };
                let (oidc_v5, login_v5) = if version <= 4 {
                    (super::oidc::SCHEMA_V5, SCHEMA_V5_LOGIN)
                } else {
                    ("", "")
                };
                let plans_v6 = if version <= 5 {
                    super::plans::SCHEMA_V6
                } else {
                    ""
                };
                connection
                    .execute_batch(&format!(
                        "BEGIN IMMEDIATE; {base} {workers} {oidc} {assignments} {oidc_v5} {login_v5} {plans_v6} {} PRAGMA user_version={SCHEMA_VERSION}; COMMIT;",
                        super::workers::SCHEMA_V7
                    ))
                    .map_err(|error| format!("could not create or upgrade the schema: {error}"))?;
            }
            SCHEMA_VERSION => {}
            other => {
                return Err(format!(
                    "the control-plane database has schema version {other}; this build supports {SCHEMA_VERSION}"
                ));
            }
        }
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    /// Copy the database at `source` to a new file at `output` while the
    /// service keeps running, and prove the copy before keeping it: SQLite's
    /// integrity check and the whole audit hash chain. Returns the number
    /// of audit entries verified. An existing `output` is never overwritten.
    pub(super) fn backup(source: &Path, output: &Path) -> Result<u64, String> {
        let source_connection = Connection::open_with_flags(
            source,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| format!("could not open {}: {error}", source.display()))?;
        let version: i64 = source_connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| format!("could not read {}: {error}", source.display()))?;
        if version != SCHEMA_VERSION {
            return Err(format!(
                "{} has schema version {version}; this build backs up version {SCHEMA_VERSION}",
                source.display()
            ));
        }
        if output.exists() {
            return Err(format!("{} already exists", output.display()));
        }
        crate::credentials::open_secret_file(output)
            .map_err(|error| format!("could not create {}: {error}", output.display()))?;
        let copied = (|| {
            let mut copy = Connection::open(output).map_err(|error| error.to_string())?;
            {
                let backup = rusqlite::backup::Backup::new(&source_connection, &mut copy)
                    .map_err(|error| error.to_string())?;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                loop {
                    match backup.step(-1).map_err(|error| error.to_string())? {
                        rusqlite::backup::StepResult::Done => break,
                        rusqlite::backup::StepResult::More => {}
                        _ if std::time::Instant::now() >= deadline => {
                            return Err("the database stayed busy for 30 seconds".to_owned());
                        }
                        _ => std::thread::sleep(std::time::Duration::from_millis(25)),
                    }
                }
            }
            let integrity: String = copy
                .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                .map_err(|error| error.to_string())?;
            if integrity != "ok" {
                return Err(format!("the copy failed its integrity check: {integrity}"));
            }
            Self {
                connection: Mutex::new(copy),
            }
            .verify_audit_chain()
        })();
        if copied.is_err() {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let mut path = output.as_os_str().to_owned();
                path.push(suffix);
                let _ = std::fs::remove_file(path);
            }
        }
        copied.map_err(|error| format!("the backup was not kept: {error}"))
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    // ----- audit ---------------------------------------------------------

    /// Append one entry. Used for reads and refusals; mutations write their
    /// entry inside their own transaction with [`append_audit`].
    pub(super) fn audit(&self, entry: &AuditEntry<'_>) -> StoreResult<()> {
        let mut connection = self.lock();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        append_audit(&tx, entry)?;
        tx.commit()?;
        Ok(())
    }

    /// Audit entries, newest first, optionally limited to one tenant.
    pub(super) fn audit_entries(
        &self,
        tenant: Option<&str>,
        before: Option<i64>,
        limit: i64,
    ) -> StoreResult<Vec<serde_json::Value>> {
        let connection = self.lock();
        let mut statement = connection.prepare(
            "SELECT seq,at,request_id,actor,tenant_id,action,resource,decision,detail,hash FROM audit_log
             WHERE (?1 IS NULL OR tenant_id=?1) AND (?2 IS NULL OR seq<?2)
             ORDER BY seq DESC LIMIT ?3",
        )?;
        let rows = statement
            .query_map(params![tenant, before, limit.clamp(1, 1000)], |row| {
                Ok(serde_json::json!({
                    "seq": row.get::<_, i64>(0)?,
                    "at": row.get::<_, i64>(1)?,
                    "request_id": row.get::<_, String>(2)?,
                    "actor": row.get::<_, String>(3)?,
                    "tenant_id": row.get::<_, Option<String>>(4)?,
                    "action": row.get::<_, String>(5)?,
                    "resource": row.get::<_, String>(6)?,
                    "decision": row.get::<_, String>(7)?,
                    "detail": row.get::<_, String>(8)?,
                    "hash": hex(&row.get::<_, Vec<u8>>(9)?),
                }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Recompute the hash chain. Returns the number of entries verified, or
    /// the sequence number of the first entry that does not match.
    /// Whether the service can do its work now: the database answers at
    /// the expected schema, its write lock can be taken, and the audit
    /// chain head is readable, so a request would not fail on storage or on
    /// its audit entry. Nothing is written.
    pub(super) fn readiness(&self) -> StoreResult<()> {
        let mut connection = self.lock();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version != SCHEMA_VERSION {
            return Err(StoreError::Internal(format!(
                "schema version {version}, expected {SCHEMA_VERSION}"
            )));
        }
        let head: Option<Vec<u8>> = tx
            .query_row(
                "SELECT hash FROM audit_log ORDER BY seq DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if head.is_some_and(|hash| hash.len() != 32) {
            return Err(StoreError::Internal(
                "the audit log hash chain is corrupt".into(),
            ));
        }
        tx.rollback()?;
        Ok(())
    }

    pub(super) fn verify_audit_chain(&self) -> Result<u64, String> {
        self.verify_audit_chain_head().map(|(count, _)| count)
    }

    /// Verify the whole chain and return the entry count and the last
    /// entry's sequence number and hash, read in one statement so they
    /// describe the chain that was verified.
    pub(super) fn verify_audit_chain_head(
        &self,
    ) -> Result<(u64, Option<super::audit::ChainHead>), String> {
        let connection = self.lock();
        let mut statement = connection
            .prepare(
                "SELECT seq,at,request_id,actor,tenant_id,action,resource,decision,detail,prev_hash,hash FROM audit_log ORDER BY seq",
            )
            .map_err(|error| error.to_string())?;
        let mut rows = statement.query([]).map_err(|error| error.to_string())?;
        let mut previous = [0_u8; 32];
        let mut count = 0_u64;
        let mut head = None;
        while let Some(row) = rows.next().map_err(|error| error.to_string())? {
            let read = |index| {
                row.get::<_, String>(index)
                    .map_err(|error| error.to_string())
            };
            let seq: i64 = row.get(0).map_err(|error| error.to_string())?;
            let tenant = row
                .get::<_, Option<String>>(4)
                .map_err(|error| error.to_string())?;
            let entry = AuditEntry {
                at: row.get(1).map_err(|error| error.to_string())?,
                request_id: &read(2)?,
                actor: &read(3)?,
                tenant: tenant.as_deref(),
                action: &read(5)?,
                resource: &read(6)?,
                allowed: read(7)? == "allow",
                detail: &read(8)?,
            };
            let prev_hash: Vec<u8> = row.get(9).map_err(|error| error.to_string())?;
            let hash: Vec<u8> = row.get(10).map_err(|error| error.to_string())?;
            if prev_hash != previous || hash != chain_hash(&previous, &entry) {
                return Err(format!(
                    "audit log entry {seq} does not match the hash chain"
                ));
            }
            previous.copy_from_slice(&hash);
            count += 1;
            head = Some((seq, previous));
        }
        Ok((count, head))
    }

    /// The stored hash of one audit entry, if it exists.
    pub(super) fn audit_hash_at(&self, seq: i64) -> Result<Option<Vec<u8>>, String> {
        self.lock()
            .query_row("SELECT hash FROM audit_log WHERE seq=?1", [seq], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|error| error.to_string())
    }

    // ----- users, sessions, and login ------------------------------------

    /// Create the first administrator. Refused once any user exists, so the
    /// bootstrap command cannot be used to add a second, unaudited admin.
    pub(super) fn bootstrap_administrator(
        &self,
        email: &str,
        display_name: &str,
        password: &str,
    ) -> StoreResult<String> {
        let email = validate_email(email)?;
        let display_name = validate_name(display_name, "display name")?;
        let hash = authn::hash_password(password).map_err(StoreError::Invalid)?;
        let id = new_id("usr")?;
        let mut connection = self.lock();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let users: i64 = tx.query_row("SELECT COUNT(*) FROM users", [], |row| row.get(0))?;
        if users > 0 {
            return Err(StoreError::Conflict(
                "the control plane already has users; add administrators through the API".into(),
            ));
        }
        let at = now();
        tx.execute(
            "INSERT INTO users(id,email,display_name,password_hash,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![id, email, display_name, hash, at],
        )?;
        tx.execute(
            "INSERT INTO role_grants(user_id,role,tenant_id,granted_by,created_at) VALUES(?1,'administrator',NULL,'bootstrap',?2)",
            params![id, at],
        )?;
        append_audit(
            &tx,
            &AuditEntry {
                at,
                request_id: "bootstrap",
                actor: "bootstrap",
                tenant: None,
                action: "user.bootstrap_administrator",
                resource: &format!("user:{id}"),
                allowed: true,
                detail: &email,
            },
        )?;
        tx.commit()?;
        Ok(id)
    }

    /// Verify a password and open a session; every attempt costs the same
    /// hashing work.
    ///
    /// Failures lock out the client that made them (`client`, from
    /// [`super::oidc::client_key`]; `None` for proxied or loopback requests)
    /// after [`LOCKOUT_FAILURES`], and the whole account only after
    /// [`ACCOUNT_LOCKOUT_FAILURES`], so a stranger cannot lock someone out
    /// from one place. With `idp_first`, accounts linked to an identity
    /// provider cannot sign in with a password at all, and so cannot be
    /// locked out by password guessing either.
    pub(super) fn login(
        &self,
        email: &str,
        password: &str,
        request_id: &str,
        client: Option<&str>,
        idp_first: bool,
    ) -> Result<(Zeroizing<String>, i64), LoginError> {
        let internal = |error: rusqlite::Error| LoginError::Internal(error.to_string());
        let at = now();
        let client_id = client.unwrap_or("");
        type Account = (String, Option<String>, Option<i64>, bool, bool, Option<i64>);
        let account: Option<Account> = self
            .lock()
            .query_row(
                "SELECT u.id,u.password_hash,u.locked_until,u.disabled_at IS NOT NULL,
                        EXISTS(SELECT 1 FROM oidc_identities i WHERE i.user_id=u.id),
                        (SELECT f.locked_until FROM login_failures f WHERE f.user_id=u.id AND f.client=?2)
                 FROM users u WHERE u.email=?1",
                params![email.trim(), client_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(internal)?;
        let Some((user_id, Some(stored), account_locked, disabled, linked, client_locked)) =
            account
        else {
            authn::equalize_password_timing_admitted(password, client)
                .map_err(map_password_admission)?;
            return Err(LoginError::Rejected);
        };
        if account_locked.is_some_and(|until| until > at)
            || client_locked.is_some_and(|until| until > at)
        {
            authn::equalize_password_timing_admitted(password, client)
                .map_err(map_password_admission)?;
            return Err(LoginError::Locked);
        }
        let password_refused = idp_first && linked;
        let verified = if password_refused {
            authn::equalize_password_timing_admitted(password, client)
                .map_err(map_password_admission)?;
            false
        } else {
            authn::verify_password_admitted(password, &stored, client)
                .map_err(map_password_admission)?
        };
        let mut connection = self.lock();
        let tx = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(internal)?;
        if !verified || disabled {
            if !disabled && !password_refused {
                record_login_failure(&tx, &user_id, client_id, at).map_err(internal)?;
            }
            append_audit(
                &tx,
                &AuditEntry {
                    at,
                    request_id,
                    actor: &format!("user:{user_id}"),
                    tenant: None,
                    action: "session.login",
                    resource: &format!("user:{user_id}"),
                    allowed: false,
                    detail: if disabled {
                        "account disabled"
                    } else if password_refused {
                        "password sign-in is disabled for accounts linked to an identity provider"
                    } else {
                        "wrong password"
                    },
                },
            )
            .map_err(|error| LoginError::Internal(format!("{error:?}")))?;
            tx.commit().map_err(internal)?;
            return Err(LoginError::Rejected);
        }
        tx.execute(
            "UPDATE users SET failed_logins=0,locked_until=NULL WHERE id=?1",
            [&user_id],
        )
        .map_err(internal)?;
        tx.execute(
            "DELETE FROM login_failures WHERE user_id=?1 AND client=?2",
            params![user_id, client_id],
        )
        .map_err(internal)?;
        let session = insert_session(&tx, &user_id, "password", at)
            .map_err(|error| LoginError::Internal(format!("{error:?}")))?;
        append_audit(
            &tx,
            &AuditEntry {
                at,
                request_id,
                actor: &format!("user:{user_id}"),
                tenant: None,
                action: "session.login",
                resource: &format!("user:{user_id}"),
                allowed: true,
                detail: "password",
            },
        )
        .map_err(|error| LoginError::Internal(format!("{error:?}")))?;
        tx.commit().map_err(internal)?;
        Ok(session)
    }

    /// Open a session for a user already authenticated another way (OIDC).
    pub(super) fn open_session(
        &self,
        user_id: &str,
        method: &str,
        actor: &Actor<'_>,
    ) -> StoreResult<(Zeroizing<String>, i64)> {
        let mut connection = self.lock();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let at = now();
        let session = insert_session(&tx, user_id, method, at)?;
        append_audit(
            &tx,
            &AuditEntry {
                at,
                request_id: actor.request_id,
                actor: &actor.label,
                tenant: None,
                action: "session.login",
                resource: &format!("user:{user_id}"),
                allowed: true,
                detail: method,
            },
        )?;
        tx.commit()?;
        Ok(session)
    }

    pub(super) fn logout(&self, token: &str, actor: &Actor<'_>) -> StoreResult<()> {
        let mut connection = self.lock();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let at = now();
        tx.execute(
            "UPDATE sessions SET revoked_at=?2 WHERE token_hash=?1 AND revoked_at IS NULL",
            params![authn::token_hash(token).as_slice(), at],
        )?;
        append_audit(
            &tx,
            &AuditEntry {
                at,
                request_id: actor.request_id,
                actor: &actor.label,
                tenant: None,
                action: "session.logout",
                resource: "session",
                allowed: true,
                detail: "",
            },
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Resolve a bearer token to the caller it authenticates, or `None` for
    /// an unknown, expired, revoked, or disabled-owner credential.
    pub(super) fn principal(&self, token: &str) -> StoreResult<Option<Principal>> {
        let at = now();
        let hash = authn::token_hash(token);
        let connection = self.lock();
        let (user_id, via) = match TokenKind::of(token) {
            Some(TokenKind::Session) => {
                let Some(user_id) = connection
                    .query_row(
                        "SELECT s.user_id FROM sessions s JOIN users u ON u.id=s.user_id
                         WHERE s.token_hash=?1 AND s.revoked_at IS NULL AND s.expires_at>?2 AND u.disabled_at IS NULL",
                        params![hash.as_slice(), at],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?
                else {
                    return Ok(None);
                };
                (user_id, Credential::Session)
            }
            Some(TokenKind::ApiKey) => {
                let Some((key_id, user_id, tenant, scopes, last_used)) = connection
                    .query_row(
                        "SELECT k.id,k.owner_user_id,k.tenant_id,k.scopes,k.last_used_at FROM api_keys k JOIN users u ON u.id=k.owner_user_id
                         WHERE k.key_hash=?1 AND k.revoked_at IS NULL AND k.expires_at>?2 AND u.disabled_at IS NULL",
                        params![hash.as_slice(), at],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                                row.get::<_, Option<i64>>(4)?,
                            ))
                        },
                    )
                    .optional()?
                else {
                    return Ok(None);
                };
                // Record use at most once a minute; it is operational
                // metadata, not an audit record.
                if last_used.is_none_or(|last| at - last >= 60) {
                    connection.execute(
                        "UPDATE api_keys SET last_used_at=?2 WHERE id=?1",
                        params![key_id, at],
                    )?;
                }
                let scopes = scopes
                    .split(',')
                    .filter_map(Permission::parse)
                    .collect::<BTreeSet<_>>();
                (
                    user_id,
                    Credential::ApiKey {
                        key_id,
                        tenant,
                        scopes,
                    },
                )
            }
            _ => return Ok(None),
        };
        let grants = grants_of(&connection, &user_id)?;
        Ok(Some(Principal {
            user_id,
            grants,
            via,
        }))
    }

    pub(super) fn user(&self, user_id: &str) -> StoreResult<User> {
        let connection = self.lock();
        let (email, display_name, has_password, disabled) = connection
            .query_row(
                "SELECT email,display_name,password_hash IS NOT NULL,disabled_at IS NOT NULL FROM users WHERE id=?1",
                [user_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?
            .ok_or(StoreError::NotFound)?;
        let grants = grants_of(&connection, user_id)?
            .into_iter()
            .map(|grant| GrantView {
                role: grant.role.as_str(),
                tenant_id: grant.tenant,
            })
            .collect();
        Ok(User {
            id: user_id.to_owned(),
            email,
            display_name,
            has_password,
            disabled,
            grants,
        })
    }

    pub(super) fn users(&self) -> StoreResult<Vec<User>> {
        let ids = {
            let connection = self.lock();
            let mut statement = connection.prepare("SELECT id FROM users ORDER BY email")?;
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        ids.iter().map(|id| self.user(id)).collect()
    }

    /// Create a user. Without a password the account can sign in only
    /// through a linked OIDC identity.
    pub(super) fn create_user(
        &self,
        email: &str,
        display_name: &str,
        password: Option<&str>,
        actor: &Actor<'_>,
    ) -> StoreResult<String> {
        let email = validate_email(email)?;
        let display_name = validate_name(display_name, "display name")?;
        let hash = password
            .map(authn::hash_password)
            .transpose()
            .map_err(StoreError::Invalid)?;
        let id = new_id("usr")?;
        self.mutate(actor, None, "user.create", &format!("user:{id}"), &email, |tx| {
            tx.execute(
                "INSERT INTO users(id,email,display_name,password_hash,created_at) VALUES(?1,?2,?3,?4,?5)",
                params![id, email, display_name, hash, now()],
            )?;
            Ok(())
        })?;
        Ok(id)
    }

    /// Disable a user and revoke every session and API key they hold.
    pub(super) fn disable_user(&self, user_id: &str, actor: &Actor<'_>) -> StoreResult<()> {
        self.mutate(
            actor,
            None,
            "user.disable",
            &format!("user:{user_id}"),
            "",
            |tx| {
                let at = now();
                let changed = tx.execute(
                    "UPDATE users SET disabled_at=?2 WHERE id=?1 AND disabled_at IS NULL",
                    params![user_id, at],
                )?;
                if changed == 0 {
                    return Err(StoreError::NotFound);
                }
                tx.execute(
                    "UPDATE sessions SET revoked_at=?2 WHERE user_id=?1 AND revoked_at IS NULL",
                    params![user_id, at],
                )?;
                tx.execute(
                "UPDATE api_keys SET revoked_at=?2 WHERE owner_user_id=?1 AND revoked_at IS NULL",
                params![user_id, at],
            )?;
                Ok(())
            },
        )
    }

    pub(super) fn add_grant(
        &self,
        user_id: &str,
        role: Role,
        tenant: Option<&str>,
        actor: &Actor<'_>,
    ) -> StoreResult<()> {
        if role.is_global() != tenant.is_none() {
            return Err(StoreError::Invalid(if role.is_global() {
                "the administrator role is service-wide and takes no tenant".into()
            } else {
                format!("the {} role needs a tenant", role.as_str())
            }));
        }
        self.mutate(
            actor,
            tenant,
            "grant.add",
            &format!("user:{user_id}"),
            role.as_str(),
            |tx| {
                let user_exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM users WHERE id=?1)",
                    [user_id],
                    |row| row.get(0),
                )?;
                let tenant_exists = match tenant {
                    None => true,
                    Some(tenant) => tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM tenants WHERE id=?1)",
                        [tenant],
                        |row| row.get(0),
                    )?,
                };
                if !user_exists || !tenant_exists {
                    return Err(StoreError::NotFound);
                }
                tx.execute(
                    "INSERT INTO role_grants(user_id,role,tenant_id,granted_by,created_at) VALUES(?1,?2,?3,?4,?5)",
                    params![user_id, role.as_str(), tenant, actor.label, now()],
                )?;
                Ok(())
            },
        )
    }

    pub(super) fn remove_grant(
        &self,
        user_id: &str,
        role: Role,
        tenant: Option<&str>,
        actor: &Actor<'_>,
    ) -> StoreResult<()> {
        self.mutate(
            actor,
            tenant,
            "grant.remove",
            &format!("user:{user_id}"),
            role.as_str(),
            |tx| {
                let removed = tx.execute(
                    "DELETE FROM role_grants WHERE user_id=?1 AND role=?2 AND COALESCE(tenant_id,'')=COALESCE(?3,'')",
                    params![user_id, role.as_str(), tenant],
                )?;
                if removed == 0 {
                    return Err(StoreError::NotFound);
                }
                if role == Role::Administrator {
                    let remaining: i64 = tx.query_row(
                        "SELECT COUNT(*) FROM role_grants g JOIN users u ON u.id=g.user_id WHERE g.role='administrator' AND u.disabled_at IS NULL",
                        [],
                        |row| row.get(0),
                    )?;
                    if remaining == 0 {
                        return Err(StoreError::Conflict(
                            "the last active administrator cannot be removed".into(),
                        ));
                    }
                }
                Ok(())
            },
        )
    }

    // ----- tenants --------------------------------------------------------

    pub(super) fn create_tenant(&self, name: &str, actor: &Actor<'_>) -> StoreResult<Tenant> {
        let name = validate_name(name, "tenant name")?;
        let id = new_id("ten")?;
        let created_at = now();
        self.mutate(
            actor,
            Some(&id),
            "tenant.create",
            &format!("tenant:{id}"),
            &name,
            |tx| {
                tx.execute(
                    "INSERT INTO tenants(id,name,created_at) VALUES(?1,?2,?3)",
                    params![id, name, created_at],
                )?;
                Ok(())
            },
        )?;
        Ok(Tenant {
            id,
            name,
            created_at,
        })
    }

    /// Tenants, limited to `visible` when given.
    pub(super) fn tenants(&self, visible: Option<&BTreeSet<String>>) -> StoreResult<Vec<Tenant>> {
        let connection = self.lock();
        let mut statement =
            connection.prepare("SELECT id,name,created_at FROM tenants ORDER BY name")?;
        let tenants = statement
            .query_map([], |row| {
                Ok(Tenant {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    created_at: row.get(2)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(tenants
            .into_iter()
            .filter(|tenant| visible.is_none_or(|visible| visible.contains(&tenant.id)))
            .collect())
    }

    pub(super) fn tenant_exists(&self, tenant: &str) -> StoreResult<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM tenants WHERE id=?1)",
            [tenant],
            |row| row.get(0),
        )?)
    }

    // ----- API keys -------------------------------------------------------

    /// Issue a key for `principal`'s user in `tenant`. Every requested scope
    /// must be one the user currently holds there; the secret is returned
    /// once and only its digest is stored.
    pub(super) fn create_api_key(
        &self,
        principal: &Principal,
        tenant: &str,
        name: &str,
        scopes: &BTreeSet<Permission>,
        lifetime_days: i64,
        actor: &Actor<'_>,
    ) -> StoreResult<(ApiKeyView, Zeroizing<String>)> {
        let name = validate_name(name, "key name")?;
        if scopes.is_empty() {
            return Err(StoreError::Invalid(
                "an API key needs at least one scope".into(),
            ));
        }
        if !(1..=MAX_API_KEY_DAYS).contains(&lifetime_days) {
            return Err(StoreError::Invalid(format!(
                "API keys expire after 1 to {MAX_API_KEY_DAYS} days"
            )));
        }
        for scope in scopes {
            if !scope.grantable_to_api_key() || !principal.allows(*scope, Some(tenant)) {
                return Err(StoreError::Invalid(format!(
                    "you cannot issue a key with the {} scope in this tenant",
                    scope.as_str()
                )));
            }
        }
        let id = new_id("key")?;
        let token = authn::new_token(TokenKind::ApiKey).map_err(StoreError::Internal)?;
        let created_at = now();
        let expires_at = created_at + lifetime_days * 86_400;
        let scope_list = scopes
            .iter()
            .map(|scope| scope.as_str())
            .collect::<Vec<_>>();
        self.mutate(
            actor,
            Some(tenant),
            "api_key.create",
            &format!("api_key:{id}"),
            &scope_list.join(","),
            |tx| {
                tx.execute(
                    "INSERT INTO api_keys(id,key_hash,owner_user_id,tenant_id,name,scopes,created_at,expires_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                    params![
                        id,
                        authn::token_hash(&token).as_slice(),
                        principal.user_id,
                        tenant,
                        name,
                        scope_list.join(","),
                        created_at,
                        expires_at
                    ],
                )?;
                Ok(())
            },
        )?;
        Ok((
            ApiKeyView {
                id,
                name,
                tenant_id: tenant.to_owned(),
                scopes: scope_list.into_iter().map(str::to_owned).collect(),
                created_at,
                expires_at,
                revoked: false,
                last_used_at: None,
            },
            token,
        ))
    }

    /// Keys owned by `owner`, or every key when `owner` is `None`.
    pub(super) fn api_keys(&self, owner: Option<&str>) -> StoreResult<Vec<ApiKeyView>> {
        let connection = self.lock();
        let mut statement = connection.prepare(
            "SELECT id,name,tenant_id,scopes,created_at,expires_at,revoked_at IS NOT NULL,last_used_at FROM api_keys WHERE ?1 IS NULL OR owner_user_id=?1 ORDER BY created_at DESC",
        )?;
        let keys = statement
            .query_map([owner], |row| {
                Ok(ApiKeyView {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    tenant_id: row.get(2)?,
                    scopes: row
                        .get::<_, String>(3)?
                        .split(',')
                        .map(str::to_owned)
                        .collect(),
                    created_at: row.get(4)?,
                    expires_at: row.get(5)?,
                    revoked: row.get(6)?,
                    last_used_at: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(keys)
    }

    /// Revoke a key. `owner` limits it to the caller's own keys; an
    /// administrator passes `None`.
    pub(super) fn revoke_api_key(
        &self,
        key_id: &str,
        owner: Option<&str>,
        actor: &Actor<'_>,
    ) -> StoreResult<()> {
        self.mutate(actor, None, "api_key.revoke", &format!("api_key:{key_id}"), "", |tx| {
            let changed = tx.execute(
                "UPDATE api_keys SET revoked_at=?3 WHERE id=?1 AND (?2 IS NULL OR owner_user_id=?2) AND revoked_at IS NULL",
                params![key_id, owner, now()],
            )?;
            if changed == 0 {
                return Err(StoreError::NotFound);
            }
            Ok(())
        })
    }

    // ----- projects -------------------------------------------------------

    pub(super) fn create_project(
        &self,
        tenant: &str,
        name: &str,
        plan: &serde_json::Value,
        actor: &Actor<'_>,
    ) -> StoreResult<Project> {
        let name = validate_name(name, "project name")?;
        let plan = validate_plan(plan)?;
        let id = new_id("prj")?;
        self.mutate(actor, Some(tenant), "project.create", &format!("project:{id}"), &name, |tx| {
            tx.execute(
                "INSERT INTO projects(id,tenant_id,name,plan,plan_revision,plan_changed_by,created_at) VALUES(?1,?2,?3,?4,1,?5,?6)",
                params![id, tenant, name, plan.header, actor.label, now()],
            )?;
            super::plans::replace_mailboxes(tx, &id, &plan.mailboxes)
        })?;
        self.project(tenant, &id)
    }

    pub(super) fn projects(&self, tenant: &str) -> StoreResult<Vec<Project>> {
        let connection = self.lock();
        let mut statement = connection.prepare(&format!(
            "SELECT {PROJECT_COLUMNS} FROM projects WHERE tenant_id=?1 ORDER BY name"
        ))?;
        let projects = statement
            .query_map([tenant], project_from_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(projects)
    }

    pub(super) fn project(&self, tenant: &str, id: &str) -> StoreResult<Project> {
        self.lock()
            .query_row(
                &format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE tenant_id=?1 AND id=?2"),
                params![tenant, id],
                project_from_row,
            )
            .optional()?
            .ok_or(StoreError::NotFound)
    }

    /// Replace a project's plan. Any change withdraws a prior approval.
    pub(super) fn update_plan(
        &self,
        tenant: &str,
        id: &str,
        plan: &serde_json::Value,
        expected_revision: i64,
        actor: &Actor<'_>,
    ) -> StoreResult<Project> {
        let plan = validate_plan(plan)?;
        self.mutate(actor, Some(tenant), "project.update_plan", &format!("project:{id}"), "", |tx| {
            let changed = tx.execute(
                "UPDATE projects SET plan=?3,plan_revision=plan_revision+1,plan_changed_by=?4,approved_revision=NULL,approved_by=NULL
                 WHERE tenant_id=?1 AND id=?2 AND plan_revision=?5",
                params![tenant, id, plan.header, actor.label, expected_revision],
            )?;
            if changed == 0 {
                return Err(revision_conflict_or_missing(tx, tenant, id)?);
            }
            super::plans::replace_mailboxes(tx, id, &plan.mailboxes)
        })?;
        self.project(tenant, id)
    }

    /// Approve the current plan revision. The person who last changed the
    /// plan cannot approve it (separation of duties), and approving a
    /// revision other than the current one is refused.
    pub(super) fn approve_project(
        &self,
        tenant: &str,
        id: &str,
        revision: i64,
        approver_user_id: &str,
        actor: &Actor<'_>,
    ) -> StoreResult<Project> {
        self.mutate(
            actor,
            Some(tenant),
            "project.approve",
            &format!("project:{id}"),
            &format!("revision {revision}"),
            |tx| {
                let current: Option<(i64, String)> = tx
                    .query_row(
                        "SELECT plan_revision,plan_changed_by FROM projects WHERE tenant_id=?1 AND id=?2",
                        params![tenant, id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let Some((current_revision, changed_by)) = current else {
                    return Err(StoreError::NotFound);
                };
                if current_revision != revision {
                    return Err(StoreError::Conflict(format!(
                        "the plan is at revision {current_revision}; review it and approve that revision"
                    )));
                }
                if changed_by == format!("user:{approver_user_id}")
                    || changed_by.starts_with(&format!("user:{approver_user_id} "))
                {
                    return Err(StoreError::Conflict(
                        "the person who last changed the plan cannot approve it".into(),
                    ));
                }
                tx.execute(
                    "UPDATE projects SET approved_revision=?3,approved_by=?4 WHERE tenant_id=?1 AND id=?2",
                    params![tenant, id, revision, actor.label],
                )?;
                Ok(())
            },
        )?;
        self.project(tenant, id)
    }

    /// Run `change` and its audit entry in one transaction; a failed change
    /// is audited as a refusal instead.
    pub(super) fn mutate<T>(
        &self,
        actor: &Actor<'_>,
        tenant: Option<&str>,
        action: &str,
        resource: &str,
        detail: &str,
        change: impl FnOnce(&Transaction<'_>) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let result = {
            let mut connection = self.lock();
            let tx =
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            match change(&tx) {
                Ok(value) => {
                    append_audit(
                        &tx,
                        &AuditEntry {
                            at: now(),
                            request_id: actor.request_id,
                            actor: &actor.label,
                            tenant,
                            action,
                            resource,
                            allowed: true,
                            detail,
                        },
                    )?;
                    tx.commit()?;
                    Ok(value)
                }
                Err(error) => Err(error),
            }
        };
        if let Err(error) = &result {
            let reason = match error {
                StoreError::Conflict(reason) | StoreError::Invalid(reason) => reason.as_str(),
                StoreError::NotFound => "not found",
                StoreError::Internal(_) => "internal error",
            };
            let _ = self.audit(&AuditEntry {
                at: now(),
                request_id: actor.request_id,
                actor: &actor.label,
                tenant,
                action,
                resource,
                allowed: false,
                detail: reason,
            });
        }
        result
    }
}

const PROJECT_COLUMNS: &str =
    "id,tenant_id,name,plan,plan_revision,plan_changed_by,approved_revision,approved_by,created_at,
    (SELECT COUNT(*) FROM plan_mailboxes m WHERE m.project_id=projects.id)";

fn project_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    let plan_revision: i64 = row.get(4)?;
    let approved_revision: Option<i64> = row.get(6)?;
    let plan_json: String = row.get(3)?;
    let plan = serde_json::from_str(&plan_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(Project {
        id: row.get(0)?,
        tenant_id: row.get(1)?,
        name: row.get(2)?,
        plan,
        plan_mailboxes: row.get(9)?,
        plan_revision,
        plan_changed_by: row.get(5)?,
        approved: approved_revision == Some(plan_revision),
        approved_revision,
        approved_by: row.get(7)?,
        created_at: row.get(8)?,
    })
}

pub(super) fn revision_conflict_or_missing(
    tx: &Transaction<'_>,
    tenant: &str,
    id: &str,
) -> StoreResult<StoreError> {
    let current: Option<i64> = tx
        .query_row(
            "SELECT plan_revision FROM projects WHERE tenant_id=?1 AND id=?2",
            params![tenant, id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match current {
        None => StoreError::NotFound,
        Some(revision) => StoreError::Conflict(format!(
            "the plan changed concurrently and is now at revision {revision}"
        )),
    })
}

fn grants_of(connection: &Connection, user_id: &str) -> rusqlite::Result<Vec<Grant>> {
    let mut statement = connection.prepare(
        "SELECT role,tenant_id FROM role_grants WHERE user_id=?1 ORDER BY role,tenant_id",
    )?;
    let grants = statement
        .query_map([user_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })?
        .filter_map(|row| {
            row.map(|(role, tenant)| Role::parse(&role).map(|role| Grant { role, tenant }))
                .transpose()
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(grants)
}

fn insert_session(
    tx: &Transaction<'_>,
    user_id: &str,
    method: &str,
    at: i64,
) -> StoreResult<(Zeroizing<String>, i64)> {
    let token = authn::new_token(TokenKind::Session).map_err(StoreError::Internal)?;
    let expires_at = at + SESSION_SECONDS;
    tx.execute(
        "DELETE FROM sessions WHERE expires_at<=?1",
        [at - EXPIRED_CREDENTIAL_KEEP_SECONDS],
    )?;
    tx.execute(
        "INSERT INTO sessions(token_hash,user_id,method,created_at,expires_at) VALUES(?1,?2,?3,?4,?5)",
        params![authn::token_hash(&token).as_slice(), user_id, method, at, expires_at],
    )?;
    Ok((token, expires_at))
}

/// Count one wrong password against the client and the account, locking
/// either at its threshold. Failures older than the lock period are
/// forgotten, and stale rows are pruned so the table stays small.
fn record_login_failure(
    tx: &Transaction<'_>,
    user_id: &str,
    client: &str,
    at: i64,
) -> rusqlite::Result<()> {
    let forget_before = at - LOCKOUT_SECONDS;
    tx.execute(
        "DELETE FROM login_failures WHERE last_failure_at<?1 AND (locked_until IS NULL OR locked_until<=?2)",
        params![forget_before, at],
    )?;
    tx.execute(
        "INSERT INTO login_failures(user_id,client,failures,last_failure_at) VALUES(?1,?2,1,?3)
         ON CONFLICT(user_id,client) DO UPDATE SET
            failures=CASE WHEN locked_until IS NOT NULL AND locked_until<=?3 THEN 1 ELSE failures+1 END,
            locked_until=CASE WHEN locked_until IS NOT NULL AND locked_until<=?3 THEN NULL ELSE locked_until END,
            last_failure_at=?3",
        params![user_id, client, at],
    )?;
    tx.execute(
        "UPDATE login_failures SET locked_until=?4,failures=0
         WHERE user_id=?1 AND client=?2 AND failures>=?3",
        params![user_id, client, LOCKOUT_FAILURES, at + LOCKOUT_SECONDS],
    )?;
    tx.execute(
        "UPDATE users SET locked_until=CASE WHEN failed_logins+1>=?2 THEN ?3 ELSE locked_until END,
            failed_logins=CASE WHEN failed_logins+1>=?2 THEN 0 ELSE failed_logins+1 END
         WHERE id=?1",
        params![user_id, ACCOUNT_LOCKOUT_FAILURES, at + LOCKOUT_SECONDS],
    )?;
    Ok(())
}

pub(super) fn append_audit(tx: &Transaction<'_>, entry: &AuditEntry<'_>) -> StoreResult<()> {
    let previous: Option<Vec<u8>> = tx
        .query_row(
            "SELECT hash FROM audit_log ORDER BY seq DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let mut prev_hash = [0_u8; 32];
    if let Some(previous) = previous {
        if previous.len() != 32 {
            return Err(StoreError::Internal(
                "the audit log hash chain is corrupt".into(),
            ));
        }
        prev_hash.copy_from_slice(&previous);
    }
    let hash = chain_hash(&prev_hash, entry);
    tx.execute(
        "INSERT INTO audit_log(at,request_id,actor,tenant_id,action,resource,decision,detail,prev_hash,hash) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            entry.at,
            entry.request_id,
            entry.actor,
            entry.tenant,
            entry.action,
            entry.resource,
            if entry.allowed { "allow" } else { "deny" },
            entry.detail,
            prev_hash.as_slice(),
            hash.as_slice()
        ],
    )?;
    Ok(())
}

pub(super) fn new_id(prefix: &str) -> StoreResult<String> {
    authn::new_id(prefix).map_err(StoreError::Internal)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(super) fn validate_name(value: &str, what: &str) -> StoreResult<String> {
    let value = value.trim();
    if value.is_empty()
        || value.chars().count() > MAX_NAME_CHARS
        || value.chars().any(char::is_control)
    {
        return Err(StoreError::Invalid(format!(
            "the {what} must be 1 to {MAX_NAME_CHARS} characters without control characters"
        )));
    }
    Ok(value.to_owned())
}

fn validate_email(value: &str) -> StoreResult<String> {
    let value = validate_name(value, "email address")?;
    let valid = value.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && domain.contains('.') && !domain.contains('@')
    }) && !value.chars().any(char::is_whitespace);
    if !valid {
        return Err(StoreError::Invalid("the email address is not valid".into()));
    }
    Ok(value)
}

/// A project plan is the `control worker plan` document, and nothing else:
/// only its known fields, each with its expected type. An allowlist, not a
/// scan for credential-sounding names, so a secret cannot reach central
/// storage under a key nobody anticipated; workers keep credentials locally.
/// One request carries at most [`MAX_PLAN_BYTES`]; larger plans are
/// uploaded in pages (see `plans`).
pub(super) fn validate_plan(plan: &serde_json::Value) -> StoreResult<super::plans::ValidPlan> {
    super::plans::validate_plan_document(plan, MAX_PLAN_BYTES)
}

/// The fields a worker reports for an assignment, and nothing else.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerResult {
    job_id: String,
    plan_revision: i64,
    /// Free text, bounded by the whole result's size.
    #[allow(dead_code)]
    detail: String,
}

pub(super) fn validate_result(
    result: &serde_json::Value,
    max_bytes: usize,
    expected_job_id: &str,
    expected_revision: i64,
) -> StoreResult<String> {
    let document = WorkerResult::deserialize(result).map_err(|error| {
        StoreError::Invalid(format!(
            "the result must hold only job_id, plan_revision, and detail ({error})"
        ))
    })?;
    validate_name(&document.job_id, "result job ID")?;
    if document.plan_revision < 1 {
        return Err(StoreError::Invalid(
            "the result plan revision must be positive".into(),
        ));
    }
    if document.job_id != expected_job_id || document.plan_revision != expected_revision {
        return Err(StoreError::Invalid(
            "the result identity does not match the leased assignment".into(),
        ));
    }
    // Serialize a canonical identity using values read from the assignment row.
    let canonical = serde_json::json!({
        "job_id": expected_job_id,
        "plan_revision": expected_revision,
        "detail": document.detail,
    });
    let text = serde_json::to_string(&canonical)
        .map_err(|error| StoreError::Invalid(error.to_string()))?;
    if text.len() > max_bytes {
        return Err(StoreError::Invalid(format!(
            "the result exceeds {max_bytes} bytes"
        )));
    }
    Ok(text)
}

/// A minimal valid worker result for tests.
#[cfg(test)]
pub(super) fn test_result() -> serde_json::Value {
    serde_json::json!({ "job_id": "job-1", "plan_revision": 1, "detail": "done" })
}

/// A minimal valid plan document for tests.
#[cfg(test)]
pub(super) fn test_plan(project: &str) -> serde_json::Value {
    serde_json::json!({
        "format": super::agent::PLAN_FORMAT,
        "format_version": super::agent::PLAN_FORMAT_VERSION,
        "ledger_project_id": project,
        "ledger_project_name": "Move",
        "mailboxes": {
            "job-1": { "label": "Mailbox 1", "plan_sha256": "0".repeat(64) },
            "a@acme.example": { "label": "A", "plan_sha256": "a".repeat(64) },
            "b@acme.example": { "label": "B", "plan_sha256": "b".repeat(64) },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actor(label: &str) -> Actor<'static> {
        Actor {
            request_id: "test",
            label: label.to_owned(),
        }
    }

    fn bootstrapped() -> (Store, String, String) {
        let store = Store::in_memory();
        let password = authn::test_secret();
        let admin = store
            .bootstrap_administrator("admin@msp.example", "Admin", &password)
            .unwrap();
        (store, admin, password)
    }

    #[test]
    fn bootstrap_is_one_time_and_login_issues_a_session() {
        let (store, admin, password) = bootstrapped();
        let second_password = authn::test_secret();
        assert!(matches!(
            store.bootstrap_administrator("second@msp.example", "Second", &second_password),
            Err(StoreError::Conflict(_))
        ));
        let (token, expires) = store
            .login("ADMIN@msp.example", &password, "r1", None, false)
            .unwrap();
        assert!(expires > now());
        let principal = store.principal(&token).unwrap().unwrap();
        assert_eq!(principal.user_id, admin);
        assert!(principal.allows(Permission::ServiceAdmin, None));

        store.logout(&token, &actor("user:x")).unwrap();
        assert!(store.principal(&token).unwrap().is_none());
    }

    #[test]
    fn failed_logins_lock_out_the_client_without_revealing_which_accounts_exist() {
        let (store, _, password) = bootstrapped();
        let wrong_password = authn::test_secret();
        let attacker = Some("203.0.113.7");
        assert_eq!(
            store.login("nobody@msp.example", &wrong_password, "r", attacker, false),
            Err(LoginError::Rejected)
        );
        for _ in 0..LOCKOUT_FAILURES {
            assert_eq!(
                store.login("admin@msp.example", &wrong_password, "r", attacker, false),
                Err(LoginError::Rejected)
            );
        }
        assert_eq!(
            store.login("admin@msp.example", &password, "r", attacker, false),
            Err(LoginError::Locked),
            "the guessing client is locked out, even with the right password"
        );
        // The account's owner, elsewhere, is not.
        store
            .login(
                "admin@msp.example",
                &password,
                "r",
                Some("198.51.100.4"),
                false,
            )
            .unwrap();
    }

    #[test]
    fn guessing_spread_over_many_clients_locks_the_account() {
        let (store, _, password) = bootstrapped();
        let wrong_password = authn::test_secret();
        for index in 0..ACCOUNT_LOCKOUT_FAILURES {
            let client = format!("203.0.113.{}", index % 250);
            assert_eq!(
                store.login(
                    "admin@msp.example",
                    &wrong_password,
                    "r",
                    Some(&client),
                    false
                ),
                Err(LoginError::Rejected)
            );
        }
        assert_eq!(
            store.login(
                "admin@msp.example",
                &password,
                "r",
                Some("198.51.100.4"),
                false
            ),
            Err(LoginError::Locked)
        );
    }

    #[test]
    fn idp_first_refuses_passwords_for_linked_accounts_without_counting_them() {
        let (store, admin, password) = bootstrapped();
        store
            .lock()
            .execute(
                "INSERT INTO oidc_identities(issuer,subject,user_id,linked_at) VALUES('https://idp.example','sub-1',?1,0)",
                [&admin],
            )
            .unwrap();
        let wrong_password = authn::test_secret();
        for _ in 0..LOCKOUT_FAILURES + 1 {
            assert_eq!(
                store.login("admin@msp.example", &wrong_password, "r", None, true),
                Err(LoginError::Rejected)
            );
        }
        assert_eq!(
            store.login("admin@msp.example", &password, "r", None, true),
            Err(LoginError::Rejected),
            "the right password does not work either"
        );
        // Nothing was counted, so turning IdP-first off finds no lock.
        store
            .login("admin@msp.example", &password, "r", None, false)
            .unwrap();
    }

    #[test]
    fn disabling_a_user_revokes_sessions_and_keys() {
        let (store, admin, _) = bootstrapped();
        let engineer_password = authn::test_secret();
        let admin_actor = actor(&format!("user:{admin}"));
        let tenant = store.create_tenant("Acme", &admin_actor).unwrap();
        let user = store
            .create_user(
                "eng@msp.example",
                "Eng",
                Some(&engineer_password),
                &admin_actor,
            )
            .unwrap();
        store
            .add_grant(&user, Role::Engineer, Some(&tenant.id), &admin_actor)
            .unwrap();
        let (session, _) = store
            .login("eng@msp.example", &engineer_password, "r", None, false)
            .unwrap();
        let principal = store.principal(&session).unwrap().unwrap();
        let (_, key) = store
            .create_api_key(
                &principal,
                &tenant.id,
                "ci",
                &BTreeSet::from([Permission::ProjectRead]),
                30,
                &admin_actor,
            )
            .unwrap();
        assert!(store.principal(&key).unwrap().is_some());

        store.disable_user(&user, &admin_actor).unwrap();
        assert!(store.principal(&session).unwrap().is_none());
        assert!(store.principal(&key).unwrap().is_none());
        assert_eq!(
            store.login("eng@msp.example", &engineer_password, "r", None, false),
            Err(LoginError::Rejected)
        );
    }

    #[test]
    fn api_keys_cannot_exceed_the_owner_grants() {
        let (store, admin, _) = bootstrapped();
        let admin_actor = actor(&format!("user:{admin}"));
        let tenant = store.create_tenant("Acme", &admin_actor).unwrap();
        let technician_password = authn::test_secret();
        let user = store
            .create_user(
                "tech@msp.example",
                "Tech",
                Some(&technician_password),
                &admin_actor,
            )
            .unwrap();
        store
            .add_grant(&user, Role::Technician, Some(&tenant.id), &admin_actor)
            .unwrap();
        let (session, _) = store
            .login("tech@msp.example", &technician_password, "r", None, false)
            .unwrap();
        let principal = store.principal(&session).unwrap().unwrap();
        assert!(matches!(
            store.create_api_key(
                &principal,
                &tenant.id,
                "too broad",
                &BTreeSet::from([Permission::ProjectWrite]),
                30,
                &admin_actor
            ),
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            store.create_api_key(
                &principal,
                &tenant.id,
                "too long",
                &BTreeSet::from([Permission::ProjectRead]),
                MAX_API_KEY_DAYS + 1,
                &admin_actor
            ),
            Err(StoreError::Invalid(_))
        ));
    }

    #[test]
    fn projects_are_tenant_scoped_and_approval_separates_duties() {
        let (store, admin, _) = bootstrapped();
        let admin_actor = actor(&format!("user:{admin}"));
        let acme = store.create_tenant("Acme", &admin_actor).unwrap();
        let globex = store.create_tenant("Globex", &admin_actor).unwrap();
        let editor_actor = actor("user:usr_editor");
        let project = store
            .create_project(&acme.id, "Mail move", &test_plan("ledger-a"), &editor_actor)
            .unwrap();
        assert_eq!(
            store.project(&globex.id, &project.id),
            Err(StoreError::NotFound)
        );
        assert!(store.projects(&globex.id).unwrap().is_empty());

        assert!(matches!(
            store.approve_project(&acme.id, &project.id, 1, "usr_editor", &editor_actor),
            Err(StoreError::Conflict(_))
        ));
        let approved = store
            .approve_project(&acme.id, &project.id, 1, &admin, &admin_actor)
            .unwrap();
        assert!(approved.approved);

        let changed = store
            .update_plan(
                &acme.id,
                &project.id,
                &test_plan("ledger-b"),
                1,
                &editor_actor,
            )
            .unwrap();
        assert!(!changed.approved, "a plan change withdraws approval");
        assert!(matches!(
            store.update_plan(
                &acme.id,
                &project.id,
                &test_plan("ledger-c"),
                1,
                &editor_actor
            ),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            store.approve_project(&acme.id, &project.id, 1, &admin, &admin_actor),
            Err(StoreError::Conflict(_))
        ));
    }

    #[test]
    fn only_worker_plan_documents_are_accepted() {
        let (store, admin, _) = bootstrapped();
        let admin_actor = actor(&format!("user:{admin}"));
        let acme = store.create_tenant("Acme", &admin_actor).unwrap();
        store
            .create_project(&acme.id, "ok", &test_plan("ledger"), &admin_actor)
            .unwrap();
        // A secret is refused whatever its key is called: the plan is an
        // allowlist, not a scan for credential-sounding names.
        let mut top_level = test_plan("ledger");
        top_level["pw"] = "hunter2".into();
        let mut in_mailbox = test_plan("ledger");
        in_mailbox["mailboxes"]["job-1"]["auth"] = "Bearer abc".into();
        let mut bad_digest = test_plan("ledger");
        bad_digest["mailboxes"]["job-1"]["plan_sha256"] = "hunter2".into();
        let mut wrong_format = test_plan("ledger");
        wrong_format["format_version"] = 2.into();
        let mut no_mailboxes = test_plan("ledger");
        no_mailboxes["mailboxes"] = serde_json::json!({});
        for plan in [
            top_level,
            in_mailbox,
            bad_digest,
            wrong_format,
            no_mailboxes,
            serde_json::json!({"source_host": "imap.acme.example"}),
            serde_json::json!({"source_password": "x"}),
            serde_json::json!(["not", "an", "object"]),
        ] {
            assert!(matches!(
                store.create_project(&acme.id, "p", &plan, &admin_actor),
                Err(StoreError::Invalid(_))
            ));
        }
    }

    #[test]
    fn the_audit_log_is_append_only_and_hash_chained() {
        let (store, admin, _) = bootstrapped();
        let admin_actor = actor(&format!("user:{admin}"));
        store.create_tenant("Acme", &admin_actor).unwrap();
        assert!(store.create_tenant("Acme", &admin_actor).is_err());
        let entries = store.audit_entries(None, None, 10).unwrap();
        assert_eq!(
            entries[0]["decision"], "deny",
            "a refused change is audited"
        );
        assert_eq!(store.verify_audit_chain().unwrap(), 3);

        let connection = store.lock();
        assert!(connection.execute("DELETE FROM audit_log", []).is_err());
        assert!(
            connection
                .execute("UPDATE audit_log SET detail='edited' WHERE seq=1", [])
                .is_err()
        );
        // Bypass the triggers to simulate tampering with the file itself.
        connection
            .execute_batch(
                "DROP TRIGGER audit_log_no_update; UPDATE audit_log SET detail='edited' WHERE seq=2;",
            )
            .unwrap();
        drop(connection);
        assert!(store.verify_audit_chain().unwrap_err().contains("entry 2"));
    }

    #[test]
    fn a_version_one_database_upgrades_in_place() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!("{SCHEMA} PRAGMA user_version=1;"))
            .unwrap();
        connection
            .execute(
                "INSERT INTO tenants(id,name,created_at) VALUES('ten_old','Old',1)",
                [],
            )
            .unwrap();
        let store = Store::from_connection(connection).unwrap();
        let version: i64 = store
            .lock()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(store.tenant_exists("ten_old").unwrap());
        assert!(store.workers("ten_old").unwrap().is_empty());

        let newer = Connection::open_in_memory().unwrap();
        newer.execute_batch("PRAGMA user_version=99;").unwrap();
        assert!(Store::from_connection(newer).is_err());
    }

    #[test]
    fn a_version_five_database_moves_plan_mailboxes_into_rows() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "{SCHEMA} {} {} {} {} {SCHEMA_V5_LOGIN} PRAGMA user_version=5;",
                super::super::workers::SCHEMA_V2,
                super::super::oidc::SCHEMA_V3,
                super::super::workers::SCHEMA_V4,
                super::super::oidc::SCHEMA_V5,
            ))
            .unwrap();
        connection
            .execute(
                "INSERT INTO tenants(id,name,created_at) VALUES('ten_old','Old',1)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO projects(id,tenant_id,name,plan,plan_revision,plan_changed_by,approved_revision,approved_by,created_at)
                 VALUES('prj_old','ten_old','Move',?1,3,'user:a',3,'user:b',1)",
                [test_plan("ledger").to_string()],
            )
            .unwrap();
        let store = Store::from_connection(connection).unwrap();
        let project = store.project("ten_old", "prj_old").unwrap();
        assert_eq!(project.plan_mailboxes, 3);
        assert!(project.plan.get("mailboxes").is_none(), "{}", project.plan);
        assert_eq!(project.plan["ledger_project_id"], "ledger");
        assert!(project.approved, "the migration keeps the approval");
        let rows = store
            .plan_mailboxes("ten_old", "prj_old", None, 10)
            .unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row.job_id.as_str())
                .collect::<Vec<_>>(),
            ["a@acme.example", "b@acme.example", "job-1"]
        );
        assert_eq!(rows[2].label, "Mailbox 1");
        assert_eq!(rows[2].plan_sha256, "0".repeat(64));
    }

    #[test]
    fn a_backup_is_a_verified_independent_copy_and_never_overwrites() {
        let directory = std::env::temp_dir().join(format!("mss-backup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let source = directory.join("control.db");
        let store = Store::open(&source).unwrap();
        let password = authn::test_secret();
        store
            .bootstrap_administrator("admin@msp.example", "Admin", &password)
            .unwrap();
        let output = directory.join("backup.db");
        // The service keeps its connection open during the backup.
        assert_eq!(Store::backup(&source, &output).unwrap(), 1);
        store
            .login("admin@msp.example", &password, "after", None, false)
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&output).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{mode:o}");
        }
        let restored = Store::open(&output).unwrap();
        assert_eq!(restored.verify_audit_chain().unwrap(), 1);
        restored
            .login("admin@msp.example", &password, "restored", None, false)
            .unwrap();
        drop(restored);
        let before = std::fs::read(&output).unwrap();
        assert!(Store::backup(&source, &output).is_err());
        assert_eq!(std::fs::read(&output).unwrap(), before);

        // A tampered source is not kept as a good backup.
        let tampered = directory.join("tampered.db");
        let copy = directory.join("copy-of-tampered.db");
        Store::backup(&source, &tampered).unwrap();
        {
            let connection = Connection::open(&tampered).unwrap();
            connection
                .execute_batch(
                    "DROP TRIGGER IF EXISTS audit_log_no_update; UPDATE audit_log SET detail='edited';",
                )
                .unwrap();
        }
        assert!(Store::backup(&tampered, &copy).is_err());
        assert!(!copy.exists());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn a_version_six_database_gains_the_assignment_indexes() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "{SCHEMA} {} {} {} {} {SCHEMA_V5_LOGIN} {} PRAGMA user_version=6;",
                super::super::workers::SCHEMA_V2,
                super::super::oidc::SCHEMA_V3,
                super::super::workers::SCHEMA_V4,
                super::super::oidc::SCHEMA_V5,
                super::super::plans::SCHEMA_V6,
            ))
            .unwrap();
        let store = Store::from_connection(connection).unwrap();
        let connection = store.lock();
        let indexes: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN ('assignments_project_mailbox','assignments_project_order')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 2);
    }

    #[test]
    fn long_expired_sessions_are_removed_at_the_next_login() {
        let store = Store::in_memory();
        let password = authn::test_secret();
        let id = store
            .bootstrap_administrator("admin@msp.example", "Admin", &password)
            .unwrap();
        store
            .lock()
            .execute(
                "INSERT INTO sessions(token_hash,user_id,method,created_at,expires_at) VALUES(zeroblob(32),?1,'password',1,2)",
                [&id],
            )
            .unwrap();
        store
            .login("admin@msp.example", &password, "r", None, false)
            .unwrap();
        let remaining: i64 = store
            .lock()
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 1);
    }

    #[test]
    fn a_version_three_database_gains_the_reconciliation_state() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "{SCHEMA} {} {} PRAGMA user_version=3;",
                super::super::workers::SCHEMA_V2,
                super::super::oidc::SCHEMA_V3
            ))
            .unwrap();
        connection
            .execute(
                "INSERT INTO tenants(id,name,created_at) VALUES('ten_old','Old',1)",
                [],
            )
            .unwrap();
        let store = Store::from_connection(connection).unwrap();
        let connection = store.lock();
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let table: String = connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='assignments'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(table.contains("'needs_reconciliation'"), "{table}");
        let indexes: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name IN ('assignments_lease','assignments_project')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(indexes, 2);
        drop(connection);
        assert!(store.tenant_exists("ten_old").unwrap());
    }

    #[test]
    fn the_last_administrator_cannot_be_removed() {
        let (store, admin, _) = bootstrapped();
        let admin_actor = actor(&format!("user:{admin}"));
        assert!(matches!(
            store.remove_grant(&admin, Role::Administrator, None, &admin_actor),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            store.add_grant(&admin, Role::Engineer, None, &admin_actor),
            Err(StoreError::Invalid(_))
        ));
    }
}
