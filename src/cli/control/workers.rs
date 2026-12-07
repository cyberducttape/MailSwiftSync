//! Worker enrollment and fenced assignment leases.
//!
//! A worker is bound to exactly one tenant. It enrolls once with a
//! short-lived, single-use enrollment token minted by a tenant manager, and
//! receives a worker credential that can only call the worker endpoints.
//!
//! Work is handed out as leases. Every lease increments the assignment's
//! fencing token; heartbeats and completions must present the current token
//! on an unexpired lease held by the same worker. A worker whose lease
//! expired, was revoked, or was re-leased to another worker is refused, so
//! a stale worker cannot overwrite the result of the worker that replaced
//! it. A lease is handed to another worker only `REASSIGN_GRACE_SECONDS`
//! after it expired, including after a revocation, so the old worker has
//! stopped its engine before a new one can start on the mailbox. Assignments are created only for plans approved at their current
//! revision, and a plan change stops further lease renewals.

use super::audit::AuditEntry;
use super::authn::{self, TokenKind};
use super::store::{self, Actor, Store, StoreError, StoreResult, append_audit, now};
use rusqlite::{OptionalExtension, params};
use zeroize::Zeroizing;

pub(super) const SCHEMA_V2: &str = "
CREATE TABLE worker_enrollments(
    token_hash BLOB PRIMARY KEY CHECK(length(token_hash) = 32),
    tenant_id TEXT NOT NULL REFERENCES tenants(id),
    name TEXT NOT NULL,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    used_at INTEGER
) STRICT;
CREATE TABLE workers(
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL REFERENCES tenants(id),
    name TEXT NOT NULL,
    credential_hash BLOB NOT NULL UNIQUE CHECK(length(credential_hash) = 32),
    capabilities TEXT NOT NULL,
    enrolled_at INTEGER NOT NULL,
    last_seen_at INTEGER,
    revoked_at INTEGER,
    UNIQUE(tenant_id, name)
) STRICT;
CREATE TABLE assignments(
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL REFERENCES tenants(id),
    project_id TEXT NOT NULL REFERENCES projects(id),
    plan_revision INTEGER NOT NULL,
    mailbox TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('queued','leased','completed','failed','cancelled')),
    fencing_token INTEGER NOT NULL DEFAULT 0 CHECK(fencing_token >= 0),
    lease_worker_id TEXT REFERENCES workers(id),
    lease_expires_at INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
    result TEXT,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK((state = 'leased') = (lease_worker_id IS NOT NULL AND lease_expires_at IS NOT NULL))
) STRICT;
CREATE INDEX assignments_lease ON assignments(tenant_id, state, created_at);
CREATE INDEX assignments_project ON assignments(tenant_id, project_id);
";

/// Schema v4 adds `needs_reconciliation`: a lease that expired without a
/// result is never handed out again automatically, because the old
/// worker's engine may still have written to the mailbox. SQLite cannot
/// alter a CHECK constraint, so the table is rebuilt.
pub(super) const SCHEMA_V4: &str = "
CREATE TABLE assignments_v4(
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL REFERENCES tenants(id),
    project_id TEXT NOT NULL REFERENCES projects(id),
    plan_revision INTEGER NOT NULL,
    mailbox TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('queued','leased','needs_reconciliation','completed','failed','cancelled')),
    fencing_token INTEGER NOT NULL DEFAULT 0 CHECK(fencing_token >= 0),
    lease_worker_id TEXT REFERENCES workers(id),
    lease_expires_at INTEGER,
    attempts INTEGER NOT NULL DEFAULT 0 CHECK(attempts >= 0),
    result TEXT,
    created_by TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK((state = 'leased') = (lease_worker_id IS NOT NULL AND lease_expires_at IS NOT NULL))
) STRICT;
INSERT INTO assignments_v4 SELECT id,tenant_id,project_id,plan_revision,mailbox,state,fencing_token,lease_worker_id,lease_expires_at,attempts,result,created_by,created_at,updated_at FROM assignments;
DROP TABLE assignments;
ALTER TABLE assignments_v4 RENAME TO assignments;
CREATE INDEX assignments_lease ON assignments(tenant_id, state, created_at);
CREATE INDEX assignments_project ON assignments(tenant_id, project_id);
";

/// Control-plane database version 7: find a mailbox's assignments and page
/// a project's assignments without scanning or sorting them all.
pub(super) const SCHEMA_V7: &str = "
CREATE INDEX assignments_project_mailbox ON assignments(project_id, mailbox, state);
CREATE INDEX assignments_project_order ON assignments(tenant_id, project_id, created_at, id);
";

/// Assignments in one listing page.
pub(super) const MAX_ASSIGNMENT_PAGE: usize = 1_000;

pub(super) const MAX_ENROLLMENT_MINUTES: i64 = 60;
pub(super) const DEFAULT_LEASE_SECONDS: i64 = 300;
pub(super) const MAX_LEASE_SECONDS: i64 = 900;
/// How long after expiry a lease that never reported moves to
/// `needs_reconciliation`, where an operator can requeue it. The control
/// plane cannot stop the old worker's engine: IMAP servers do not check
/// fencing tokens. The old worker stops itself before its local lease
/// expires, and this margin covers its engine shutdown (SIGTERM, then
/// SIGKILL after five seconds) and controller drain.
pub(super) const REASSIGN_GRACE_SECONDS: i64 = 60;
const MAX_REQUEUE_REASON_BYTES: usize = 500;
const RECONCILIATION_RESULT: &str = "{\"error\":\"the lease expired without a result; the worker's engine may have written to the mailbox, so reconcile it before requeueing\"}";

/// Move every lease in `tenant` that expired more than the grace ago, and
/// never reported, to `needs_reconciliation`, auditing each one.
fn reconcile_expired_leases(
    tx: &rusqlite::Transaction<'_>,
    tenant: &str,
    at: i64,
    request_id: &str,
) -> StoreResult<()> {
    let expired = tx
        .prepare(
            "SELECT id,lease_worker_id,fencing_token FROM assignments WHERE tenant_id=?1 AND state='leased' AND lease_expires_at+?2<=?3",
        )?
        .query_map(params![tenant, REASSIGN_GRACE_SECONDS, at], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (id, worker, token) in expired {
        tx.execute(
            "UPDATE assignments SET state='needs_reconciliation',lease_worker_id=NULL,lease_expires_at=NULL,result=?3,updated_at=?2 WHERE id=?1",
            params![id, at, RECONCILIATION_RESULT],
        )?;
        append_audit(
            tx,
            &AuditEntry {
                at,
                request_id,
                actor: "control-plane",
                tenant: Some(tenant),
                action: "assignment.needs_reconciliation",
                resource: &format!("assignment:{id}"),
                allowed: true,
                detail: &format!(
                    "lease of worker:{worker} (fencing token {token}) expired without a result"
                ),
            },
        )?;
    }
    Ok(())
}
const MAX_ASSIGNMENTS_PER_REQUEST: usize = 1_000;
const MAX_RESULT_BYTES: usize = 64 * 1024;
const MAX_CAPABILITIES: usize = 32;

/// The worker a credential authenticates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WorkerIdentity {
    pub(super) id: String,
    pub(super) tenant: String,
}

impl WorkerIdentity {
    pub(super) fn actor(&self) -> String {
        format!("worker:{}", self.id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct WorkerView {
    pub(super) id: String,
    pub(super) tenant_id: String,
    pub(super) name: String,
    pub(super) capabilities: Vec<String>,
    pub(super) enrolled_at: i64,
    pub(super) last_seen_at: Option<i64>,
    pub(super) revoked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct AssignmentView {
    pub(super) id: String,
    pub(super) project_id: String,
    pub(super) plan_revision: i64,
    pub(super) mailbox: String,
    pub(super) state: String,
    pub(super) fencing_token: i64,
    pub(super) lease_worker_id: Option<String>,
    pub(super) lease_expires_at: Option<i64>,
    pub(super) attempts: i64,
    pub(super) result: Option<serde_json::Value>,
}

/// What a worker receives with a lease: the non-secret plan and the
/// mailbox label. Credentials for that mailbox are already on the worker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct Lease {
    pub(super) assignment_id: String,
    pub(super) fencing_token: i64,
    pub(super) lease_expires_at: i64,
    pub(super) project_id: String,
    pub(super) plan_revision: i64,
    pub(super) plan: serde_json::Value,
    pub(super) mailbox: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Completed,
    Failed,
}

impl Outcome {
    pub(super) fn parse(value: &str) -> Option<Self> {
        match value {
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

const ASSIGNMENT_COLUMNS: &str = "id,project_id,plan_revision,mailbox,state,fencing_token,lease_worker_id,lease_expires_at,attempts,result";

fn assignment_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AssignmentView> {
    let result_json: Option<String> = row.get(9)?;
    let result = result_json
        .map(|text| {
            serde_json::from_str(&text).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    9,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()?;
    Ok(AssignmentView {
        id: row.get(0)?,
        project_id: row.get(1)?,
        plan_revision: row.get(2)?,
        mailbox: row.get(3)?,
        state: row.get(4)?,
        fencing_token: row.get(5)?,
        lease_worker_id: row.get(6)?,
        lease_expires_at: row.get(7)?,
        attempts: row.get(8)?,
        result,
    })
}

fn lease_lost() -> StoreError {
    StoreError::Conflict(
        "this worker no longer holds the lease (it expired, was revoked, was reassigned, or the plan approval changed); stop work on this assignment".into(),
    )
}

/// An approved, unchanged plan for the assignment's project.
/// The leasing worker still exists and is not revoked. A revoked worker's
/// leases stay assigned until they expire, so every fenced write checks this.
const WORKER_NOT_REVOKED: &str = "EXISTS(SELECT 1 FROM workers w WHERE w.id=assignments.lease_worker_id AND w.tenant_id=assignments.tenant_id AND w.revoked_at IS NULL)";

const PLAN_STILL_APPROVED: &str = "EXISTS(SELECT 1 FROM projects p WHERE p.id=assignments.project_id AND p.tenant_id=assignments.tenant_id AND p.approved_revision=p.plan_revision AND p.plan_revision=assignments.plan_revision)";

impl Store {
    /// Mint a single-use enrollment token for a new worker in `tenant`.
    pub(super) fn create_enrollment(
        &self,
        tenant: &str,
        name: &str,
        minutes: i64,
        actor: &Actor<'_>,
    ) -> StoreResult<(Zeroizing<String>, i64)> {
        let name = store::validate_name(name, "worker name")?;
        if !(1..=MAX_ENROLLMENT_MINUTES).contains(&minutes) {
            return Err(StoreError::Invalid(format!(
                "enrollment tokens expire after 1 to {MAX_ENROLLMENT_MINUTES} minutes"
            )));
        }
        let token = authn::new_token(TokenKind::Enrollment).map_err(StoreError::Internal)?;
        let created_at = now();
        let expires_at = created_at + minutes * 60;
        self.mutate(actor, Some(tenant), "worker.enrollment_create", &format!("worker_name:{name}"), "", |tx| {
            tx.execute(
                "DELETE FROM worker_enrollments WHERE expires_at<=?1",
                [created_at - store::EXPIRED_CREDENTIAL_KEEP_SECONDS],
            )?;
            let taken: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM workers WHERE tenant_id=?1 AND name=?2)",
                params![tenant, name],
                |row| row.get(0),
            )?;
            if taken {
                return Err(StoreError::Conflict("a worker with that name is already enrolled in this tenant".into()));
            }
            tx.execute(
                "INSERT INTO worker_enrollments(token_hash,tenant_id,name,created_by,created_at,expires_at) VALUES(?1,?2,?3,?4,?5,?6)",
                params![authn::token_hash(&token).as_slice(), tenant, name, actor.label, created_at, expires_at],
            )?;
            Ok(())
        })?;
        Ok((token, expires_at))
    }

    /// Exchange an enrollment token for a worker credential. The token is
    /// consumed even if the worker never uses the credential.
    pub(super) fn enroll_worker(
        &self,
        enrollment_token: &str,
        capabilities: &[String],
        request_id: &str,
    ) -> StoreResult<(WorkerView, Zeroizing<String>)> {
        if TokenKind::of(enrollment_token) != Some(TokenKind::Enrollment) {
            return Err(StoreError::NotFound);
        }
        if capabilities.len() > MAX_CAPABILITIES
            || capabilities.iter().any(|capability| {
                capability.is_empty()
                    || capability.len() > 64
                    || !capability
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
            })
        {
            return Err(StoreError::Invalid(format!(
                "declare at most {MAX_CAPABILITIES} capabilities of letters, digits, and - _ . :"
            )));
        }
        let credential = authn::new_token(TokenKind::Worker).map_err(StoreError::Internal)?;
        let id = store::new_id("wrk")?;
        let at = now();
        let mut connection = self.lock();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let enrollment: Option<(String, String)> = tx
            .query_row(
                "SELECT tenant_id,name FROM worker_enrollments WHERE token_hash=?1 AND used_at IS NULL AND expires_at>?2",
                params![authn::token_hash(enrollment_token).as_slice(), at],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((tenant, name)) = enrollment else {
            return Err(StoreError::NotFound);
        };
        tx.execute(
            "UPDATE worker_enrollments SET used_at=?2 WHERE token_hash=?1",
            params![authn::token_hash(enrollment_token).as_slice(), at],
        )?;
        tx.execute(
            "INSERT INTO workers(id,tenant_id,name,credential_hash,capabilities,enrolled_at) VALUES(?1,?2,?3,?4,?5,?6)",
            params![id, tenant, name, authn::token_hash(&credential).as_slice(), capabilities.join(","), at],
        )?;
        append_audit(
            &tx,
            &AuditEntry {
                at,
                request_id,
                actor: &format!("worker:{id}"),
                tenant: Some(&tenant),
                action: "worker.enroll",
                resource: &format!("worker:{id}"),
                allowed: true,
                detail: &name,
            },
        )?;
        tx.commit()?;
        Ok((
            WorkerView {
                id,
                tenant_id: tenant,
                name,
                capabilities: capabilities.to_vec(),
                enrolled_at: at,
                last_seen_at: None,
                revoked: false,
            },
            credential,
        ))
    }

    /// The enrolled, unrevoked worker a credential authenticates.
    pub(super) fn worker_identity(&self, credential: &str) -> StoreResult<Option<WorkerIdentity>> {
        if TokenKind::of(credential) != Some(TokenKind::Worker) {
            return Ok(None);
        }
        let connection = self.lock();
        let at = now();
        let identity: Option<(String, String, Option<i64>)> = connection
            .query_row(
                "SELECT id,tenant_id,last_seen_at FROM workers WHERE credential_hash=?1 AND revoked_at IS NULL",
                [authn::token_hash(credential).as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((id, tenant, last_seen)) = identity else {
            return Ok(None);
        };
        if last_seen.is_none_or(|last| at - last >= 30) {
            connection.execute(
                "UPDATE workers SET last_seen_at=?2 WHERE id=?1",
                params![id, at],
            )?;
        }
        Ok(Some(WorkerIdentity { id, tenant }))
    }

    pub(super) fn workers(&self, tenant: &str) -> StoreResult<Vec<WorkerView>> {
        let connection = self.lock();
        let mut statement = connection.prepare(
            "SELECT id,tenant_id,name,capabilities,enrolled_at,last_seen_at,revoked_at IS NOT NULL FROM workers WHERE tenant_id=?1 ORDER BY name",
        )?;
        let workers = statement
            .query_map([tenant], |row| {
                Ok(WorkerView {
                    id: row.get(0)?,
                    tenant_id: row.get(1)?,
                    name: row.get(2)?,
                    capabilities: row
                        .get::<_, String>(3)?
                        .split(',')
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .collect(),
                    enrolled_at: row.get(4)?,
                    last_seen_at: row.get(5)?,
                    revoked: row.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(workers)
    }

    /// Revoke a worker. Its credential stops working at once and every
    /// lease it holds returns to the queue; the next lease of each carries a
    /// higher fencing token, so the revoked worker cannot report on it.
    pub(super) fn revoke_worker(
        &self,
        tenant: &str,
        worker: &str,
        actor: &Actor<'_>,
    ) -> StoreResult<usize> {
        self.mutate(actor, Some(tenant), "worker.revoke", &format!("worker:{worker}"), "", |tx| {
            let at = now();
            let changed = tx.execute(
                "UPDATE workers SET revoked_at=?3 WHERE tenant_id=?1 AND id=?2 AND revoked_at IS NULL",
                params![tenant, worker, at],
            )?;
            if changed == 0 {
                return Err(StoreError::NotFound);
            }
            // The revoked worker may still be running an engine. Its leases
            // stay put: it can no longer renew, so it stops itself before
            // they expire, and they become available again after the grace.
            Ok(tx.query_row(
                "SELECT COUNT(*) FROM assignments WHERE tenant_id=?1 AND lease_worker_id=?2 AND state='leased'",
                params![tenant, worker],
                |row| row.get::<_, i64>(0),
            )? as usize)
        })
    }

    /// Queue one assignment per mailbox job ID. The project's plan must be
    /// approved at its current revision and list every one of them. A
    /// mailbox with unfinished work is refused: two workers running the same
    /// mailbox could copy a message twice, and a client retrying a request
    /// whose answer it lost must not queue the work again.
    pub(super) fn create_assignments(
        &self,
        tenant: &str,
        project: &str,
        mailboxes: &[String],
        actor: &Actor<'_>,
    ) -> StoreResult<Vec<AssignmentView>> {
        if mailboxes.is_empty() || mailboxes.len() > MAX_ASSIGNMENTS_PER_REQUEST {
            return Err(StoreError::Invalid(format!(
                "send 1 to {MAX_ASSIGNMENTS_PER_REQUEST} mailboxes"
            )));
        }
        let labels = mailboxes
            .iter()
            .map(|mailbox| store::validate_name(mailbox, "mailbox label"))
            .collect::<StoreResult<Vec<_>>>()?;
        let ids = labels
            .iter()
            .map(|_| store::new_id("asg"))
            .collect::<StoreResult<Vec<_>>>()?;
        self.mutate(
            actor,
            Some(tenant),
            "assignment.create",
            &format!("project:{project}"),
            &format!("{} mailbox(es)", labels.len()),
            |tx| {
                let approved: Option<(i64, Option<i64>)> = tx
                    .query_row(
                        "SELECT plan_revision,approved_revision FROM projects WHERE tenant_id=?1 AND id=?2",
                        params![tenant, project],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let Some((revision, approved_revision)) = approved else {
                    return Err(StoreError::NotFound);
                };
                if approved_revision != Some(revision) {
                    return Err(StoreError::Conflict(
                        "the project's current plan is not approved; approve it before queuing work".into(),
                    ));
                }
                let mut listed = tx.prepare(
                    "SELECT 1 FROM plan_mailboxes WHERE project_id=?1 AND job_id=?2",
                )?;
                for mailbox in &labels {
                    if !listed.exists(params![project, mailbox])? {
                        return Err(StoreError::Invalid(format!(
                            "the approved plan does not list mailbox {mailbox:?}"
                        )));
                    }
                }
                drop(listed);
                let mut seen = std::collections::BTreeSet::new();
                let mut unfinished = tx.prepare(
                    "SELECT 1 FROM assignments WHERE project_id=?1 AND mailbox=?2 AND state IN ('queued','leased','needs_reconciliation')",
                )?;
                for mailbox in &labels {
                    if !seen.insert(mailbox) || unfinished.exists(params![project, mailbox])? {
                        return Err(StoreError::Conflict(format!(
                            "mailbox {mailbox:?} already has unfinished work in this project"
                        )));
                    }
                }
                drop(unfinished);
                let at = now();
                for (id, mailbox) in ids.iter().zip(&labels) {
                    tx.execute(
                        "INSERT INTO assignments(id,tenant_id,project_id,plan_revision,mailbox,state,created_by,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,'queued',?6,?7,?7)",
                        params![id, tenant, project, revision, mailbox, actor.label, at],
                    )?;
                }
                Ok(())
            },
        )?;
        let connection = self.lock();
        ids.iter()
            .map(|id| {
                connection
                    .query_row(
                        &format!("SELECT {ASSIGNMENT_COLUMNS} FROM assignments WHERE tenant_id=?1 AND id=?2"),
                        params![tenant, id],
                        assignment_from_row,
                    )
                    .map_err(StoreError::from)
            })
            .collect()
    }

    /// A page of a project's assignments in creation order, after the
    /// assignment `after`.
    pub(super) fn assignments(
        &self,
        tenant: &str,
        project: &str,
        after: Option<&str>,
        limit: usize,
    ) -> StoreResult<Vec<AssignmentView>> {
        let connection = self.lock();
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM projects WHERE tenant_id=?1 AND id=?2)",
            params![tenant, project],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(StoreError::NotFound);
        }
        let position = after
            .map(|id| {
                connection
                    .query_row(
                        "SELECT created_at FROM assignments WHERE tenant_id=?1 AND project_id=?2 AND id=?3",
                        params![tenant, project, id],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()?
                    .ok_or_else(|| StoreError::Invalid("after names no assignment here".into()))
            })
            .transpose()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {ASSIGNMENT_COLUMNS} FROM assignments
             WHERE tenant_id=?1 AND project_id=?2 AND (?3 IS NULL OR (created_at,id)>(?3,?4))
             ORDER BY created_at,id LIMIT ?5"
        ))?;
        let assignments = statement
            .query_map(
                params![
                    tenant,
                    project,
                    position,
                    after,
                    limit.clamp(1, MAX_ASSIGNMENT_PAGE) as i64
                ],
                assignment_from_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(assignments)
    }

    /// Return an assignment that needs reconciliation to the queue. The
    /// operator states why it is safe, for example that the old worker's host
    /// was checked and the mailbox verified; the reason is audited.
    pub(super) fn requeue_assignment(
        &self,
        tenant: &str,
        project: &str,
        assignment: &str,
        reason: &str,
        actor: &Actor<'_>,
    ) -> StoreResult<AssignmentView> {
        let reason = reason.trim();
        if reason.is_empty() || reason.len() > MAX_REQUEUE_REASON_BYTES {
            return Err(StoreError::Invalid(format!(
                "a requeue needs a reason of 1 to {MAX_REQUEUE_REASON_BYTES} bytes"
            )));
        }
        self.mutate(
            actor,
            Some(tenant),
            "assignment.requeue",
            &format!("assignment:{assignment}"),
            reason,
            |tx| {
                let at = now();
                reconcile_expired_leases(tx, tenant, at, actor.request_id)?;
                let state: Option<String> = tx
                    .query_row(
                        "SELECT state FROM assignments WHERE tenant_id=?1 AND project_id=?2 AND id=?3",
                        params![tenant, project, assignment],
                        |row| row.get(0),
                    )
                    .optional()?;
                match state.as_deref() {
                    None => return Err(StoreError::NotFound),
                    Some("needs_reconciliation") => {}
                    Some(other) => {
                        return Err(StoreError::Conflict(format!(
                            "only an assignment that needs reconciliation can be requeued; this one is {other}"
                        )));
                    }
                }
                tx.execute(
                    "UPDATE assignments SET state='queued',result=NULL,updated_at=?4 WHERE tenant_id=?1 AND project_id=?2 AND id=?3",
                    params![tenant, project, assignment, at],
                )?;
                Ok(tx.query_row(
                    &format!(
                        "SELECT {ASSIGNMENT_COLUMNS} FROM assignments WHERE tenant_id=?1 AND id=?2"
                    ),
                    params![tenant, assignment],
                    assignment_from_row,
                )?)
            },
        )
    }

    /// Lease the oldest queued assignment in the worker's tenant. Each lease
    /// raises the fencing token. A lease that expired without a result is
    /// never handed out again: it moves to `needs_reconciliation` first.
    pub(super) fn lease(
        &self,
        worker: &WorkerIdentity,
        seconds: i64,
        request_id: &str,
    ) -> StoreResult<Option<Lease>> {
        if !(30..=MAX_LEASE_SECONDS).contains(&seconds) {
            return Err(StoreError::Invalid(format!(
                "leases last 30 to {MAX_LEASE_SECONDS} seconds"
            )));
        }
        let at = now();
        let mut connection = self.lock();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let worker_is_active: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workers WHERE id=?1 AND tenant_id=?2 AND revoked_at IS NULL)",
            params![worker.id, worker.tenant],
            |row| row.get(0),
        )?;
        if !worker_is_active {
            append_audit(
                &tx,
                &AuditEntry {
                    at,
                    request_id,
                    actor: &worker.actor(),
                    tenant: Some(&worker.tenant),
                    action: "assignment.lease",
                    resource: "assignment:queue",
                    allowed: false,
                    detail: "worker is revoked or no longer exists",
                },
            )?;
            tx.commit()?;
            return Err(StoreError::NotFound);
        }
        reconcile_expired_leases(&tx, &worker.tenant, at, request_id)?;
        let candidate: Option<String> = tx
            .query_row(
                &format!(
                    "SELECT id FROM assignments WHERE tenant_id=?1 AND state='queued' AND {PLAN_STILL_APPROVED} ORDER BY created_at,id LIMIT 1"
                ),
                params![worker.tenant],
                |row| row.get(0),
            )
            .optional()?;
        let Some(id) = candidate else {
            tx.commit()?;
            return Ok(None);
        };
        let expires_at = at + seconds;
        tx.execute(
            "UPDATE assignments SET state='leased',fencing_token=fencing_token+1,lease_worker_id=?3,lease_expires_at=?4,attempts=attempts+1,updated_at=?5
             WHERE tenant_id=?1 AND id=?2",
            params![worker.tenant, id, worker.id, expires_at, at],
        )?;
        let (fencing_token, project_id, plan_revision, header, mailbox): (
            i64,
            String,
            i64,
            String,
            String,
        ) = tx.query_row(
            "SELECT a.fencing_token,a.project_id,a.plan_revision,p.plan,a.mailbox FROM assignments a JOIN projects p ON p.id=a.project_id AND p.tenant_id=a.tenant_id WHERE a.tenant_id=?1 AND a.id=?2",
            params![worker.tenant, id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )?;
        // Only the leased mailbox's entry: a plan may list a million.
        let plan = super::plans::leased_plan(&tx, &project_id, &header, &mailbox)?;
        let lease = Lease {
            assignment_id: id.clone(),
            fencing_token,
            lease_expires_at: expires_at,
            project_id,
            plan_revision,
            plan,
            mailbox,
        };
        append_audit(
            &tx,
            &AuditEntry {
                at,
                request_id,
                actor: &worker.actor(),
                tenant: Some(&worker.tenant),
                action: "assignment.lease",
                resource: &format!("assignment:{id}"),
                allowed: true,
                detail: &format!("fencing token {}", lease.fencing_token),
            },
        )?;
        tx.commit()?;
        Ok(Some(lease))
    }

    /// Extend a lease the worker still holds. Refused once the lease has
    /// expired, moved, or the plan approval behind it changed.
    pub(super) fn renew_lease(
        &self,
        worker: &WorkerIdentity,
        assignment: &str,
        fencing_token: i64,
        seconds: i64,
        request_id: &str,
    ) -> StoreResult<i64> {
        if !(30..=MAX_LEASE_SECONDS).contains(&seconds) {
            return Err(StoreError::Invalid(format!(
                "leases last 30 to {MAX_LEASE_SECONDS} seconds"
            )));
        }
        self.fenced(worker, assignment, fencing_token, "assignment.renew", request_id, |tx| {
            // `fenced` owns the store mutex and has started the immediate
            // transaction before invoking this closure, so contention cannot
            // make the lease check use a timestamp captured while waiting.
            let at = now();
            let expires_at = at + seconds;
            let changed = tx.execute(
                &format!(
                    "UPDATE assignments SET lease_expires_at=?6,updated_at=?5 WHERE tenant_id=?1 AND id=?2 AND state='leased' AND lease_worker_id=?3 AND fencing_token=?4 AND lease_expires_at>?5 AND {WORKER_NOT_REVOKED} AND {PLAN_STILL_APPROVED}"
                ),
                params![worker.tenant, assignment, worker.id, fencing_token, at, expires_at],
            )?;
            if changed == 0 {
                return Err(lease_lost());
            }
            Ok(expires_at)
        })
    }

    /// Record the outcome of a leased assignment. Only the current lease
    /// holder, with the current fencing token, before the lease expires, may
    /// report; the result describes work done under the approved plan.
    pub(super) fn complete(
        &self,
        worker: &WorkerIdentity,
        assignment: &str,
        fencing_token: i64,
        outcome: Outcome,
        result: &serde_json::Value,
        request_id: &str,
    ) -> StoreResult<()> {
        self.fenced(worker, assignment, fencing_token, "assignment.complete", request_id, |tx| {
            let at = now();
            let identity: (String, i64) = tx.query_row(
                "SELECT mailbox,plan_revision FROM assignments WHERE tenant_id=?1 AND id=?2 AND state='leased' AND lease_worker_id=?3 AND fencing_token=?4 AND lease_expires_at>?5",
                params![worker.tenant, assignment, worker.id, fencing_token, at],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?.ok_or_else(lease_lost)?;
            let (expected_job_id, expected_revision) = identity;
            let text = store::validate_result(
                result,
                MAX_RESULT_BYTES,
                &expected_job_id,
                expected_revision,
            )?;
            let changed = tx.execute(
                &format!("UPDATE assignments SET state=?6,result=?7,lease_worker_id=NULL,lease_expires_at=NULL,updated_at=?5
                 WHERE tenant_id=?1 AND id=?2 AND state='leased' AND lease_worker_id=?3 AND fencing_token=?4 AND lease_expires_at>?5 AND {WORKER_NOT_REVOKED}"),
                params![worker.tenant, assignment, worker.id, fencing_token, at, outcome.as_str(), text],
            )?;
            if changed == 0 {
                return Err(lease_lost());
            }
            Ok(())
        })
    }

    /// Run a fenced worker change with its audit entry; refusals are
    /// audited as denials so stale-worker activity is visible.
    fn fenced<T>(
        &self,
        worker: &WorkerIdentity,
        assignment: &str,
        fencing_token: i64,
        action: &str,
        request_id: &str,
        change: impl FnOnce(&rusqlite::Transaction<'_>) -> StoreResult<T>,
    ) -> StoreResult<T> {
        let actor = Actor {
            request_id,
            label: worker.actor(),
        };
        let resource = format!("assignment:{assignment}");
        let detail = format!("fencing token {fencing_token}");
        let mut connection = self.lock();
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let outcome = change(&tx);
        append_audit(
            &tx,
            &AuditEntry {
                at: now(),
                request_id: actor.request_id,
                actor: &actor.label,
                tenant: Some(&worker.tenant),
                action,
                resource: &resource,
                allowed: outcome.is_ok(),
                detail: &detail,
            },
        )?;
        tx.commit()?;
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        store: Store,
        tenant: String,
        other_tenant: String,
        project: String,
        admin: Actor<'static>,
    }

    fn fixture() -> Fixture {
        let store = Store::in_memory();
        let password = authn::test_secret();
        let admin_id = store
            .bootstrap_administrator("admin@msp.example", "Admin", &password)
            .unwrap();
        let admin = Actor {
            request_id: "test",
            label: format!("user:{admin_id}"),
        };
        let tenant = store.create_tenant("Acme", &admin).unwrap().id;
        let other_tenant = store.create_tenant("Globex", &admin).unwrap().id;
        let editor = Actor {
            request_id: "test",
            label: "user:usr_editor".into(),
        };
        let project = store
            .create_project(&tenant, "Move", &store::test_plan("ledger"), &editor)
            .unwrap()
            .id;
        Fixture {
            store,
            tenant,
            other_tenant,
            project,
            admin,
        }
    }

    #[test]
    fn a_mailbox_with_unfinished_work_cannot_be_queued_again() {
        let fixture = fixture();
        fixture.approve();
        let mailbox = "a@acme.example".to_owned();
        let queue = |mailboxes: &[String]| {
            fixture.store.create_assignments(
                &fixture.tenant,
                &fixture.project,
                mailboxes,
                &fixture.admin,
            )
        };
        let [assignment] = &queue(std::slice::from_ref(&mailbox)).unwrap()[..] else {
            panic!("one assignment");
        };
        // A retried request, while queued.
        assert!(matches!(
            queue(std::slice::from_ref(&mailbox)),
            Err(StoreError::Conflict(_))
        ));
        let worker = fixture.worker(&fixture.tenant, "agent");
        let lease = fixture.store.lease(&worker, 60, "test").unwrap().unwrap();
        assert_eq!(lease.assignment_id, assignment.id);
        // While a worker is running it.
        assert!(matches!(
            queue(std::slice::from_ref(&mailbox)),
            Err(StoreError::Conflict(_))
        ));
        fixture
            .store
            .complete(
                &worker,
                &lease.assignment_id,
                lease.fencing_token,
                Outcome::Failed,
                &serde_json::json!({"job_id": "a@acme.example", "plan_revision": lease.plan_revision, "detail": "retry"}),
                "test",
            )
            .unwrap();
        // Finished work may be run again.
        queue(std::slice::from_ref(&mailbox)).unwrap();
        // The same mailbox twice in one request.
        assert!(matches!(
            queue(&["b@acme.example".to_owned(), "b@acme.example".to_owned()]),
            Err(StoreError::Conflict(_))
        ));
    }

    #[test]
    fn assignments_are_listed_in_stable_pages() {
        let fixture = fixture();
        fixture.approve();
        let created = fixture
            .store
            .create_assignments(
                &fixture.tenant,
                &fixture.project,
                &[
                    "a@acme.example".to_owned(),
                    "b@acme.example".to_owned(),
                    "job-1".to_owned(),
                ],
                &fixture.admin,
            )
            .unwrap();
        let mut seen = Vec::new();
        let mut after = None;
        loop {
            let page = fixture
                .store
                .assignments(&fixture.tenant, &fixture.project, after.as_deref(), 2)
                .unwrap();
            let Some(last) = page.last() else { break };
            after = Some(last.id.clone());
            seen.extend(page.iter().map(|assignment| assignment.id.clone()));
        }
        let mut expected = created
            .iter()
            .map(|assignment| assignment.id.clone())
            .collect::<Vec<_>>();
        expected.sort();
        let mut sorted = seen.clone();
        sorted.sort();
        assert_eq!(sorted, expected);
        assert_eq!(seen.len(), 3);
        assert!(matches!(
            fixture
                .store
                .assignments(&fixture.tenant, &fixture.project, Some("asg_none"), 2),
            Err(StoreError::Invalid(_))
        ));
    }

    impl Fixture {
        fn approve(&self) {
            let revision = self
                .store
                .project(&self.tenant, &self.project)
                .unwrap()
                .plan_revision;
            let admin_id = self.admin.label.trim_start_matches("user:").to_owned();
            self.store
                .approve_project(
                    &self.tenant,
                    &self.project,
                    revision,
                    &admin_id,
                    &self.admin,
                )
                .unwrap();
        }

        fn worker(&self, tenant: &str, name: &str) -> WorkerIdentity {
            let (token, _) = self
                .store
                .create_enrollment(tenant, name, 10, &self.admin)
                .unwrap();
            let (view, credential) = self
                .store
                .enroll_worker(&token, &["imapsync".into()], "r")
                .unwrap();
            assert!(
                self.store.enroll_worker(&token, &[], "r").is_err(),
                "enrollment is single-use"
            );
            let identity = self.store.worker_identity(&credential).unwrap().unwrap();
            assert_eq!(identity.id, view.id);
            identity
        }

        /// Expire a lease and let its reassignment grace pass.
        fn expire_lease(&self, assignment: &str) {
            self.set_lease_expiry(assignment, now() - REASSIGN_GRACE_SECONDS - 1);
        }

        fn set_lease_expiry(&self, assignment: &str, at: i64) {
            self.store
                .lock()
                .execute(
                    "UPDATE assignments SET lease_expires_at=?2 WHERE id=?1",
                    params![assignment, at],
                )
                .unwrap();
        }
    }

    #[test]
    fn assignments_need_an_approved_plan_and_stay_in_their_tenant() {
        let fixture = fixture();
        assert!(matches!(
            fixture.store.create_assignments(
                &fixture.tenant,
                &fixture.project,
                &["a@acme.example".into()],
                &fixture.admin
            ),
            Err(StoreError::Conflict(_))
        ));
        fixture.approve();
        fixture
            .store
            .create_assignments(
                &fixture.tenant,
                &fixture.project,
                &["a@acme.example".into()],
                &fixture.admin,
            )
            .unwrap();
        assert_eq!(
            fixture.store.assignments(
                &fixture.other_tenant,
                &fixture.project,
                None,
                MAX_ASSIGNMENT_PAGE
            ),
            Err(StoreError::NotFound)
        );
        let outsider = fixture.worker(&fixture.other_tenant, "globex-1");
        assert_eq!(fixture.store.lease(&outsider, 300, "r").unwrap(), None);
    }

    #[test]
    fn a_stale_worker_is_fenced_after_its_lease_moves() {
        let fixture = fixture();
        fixture.approve();
        let [assignment] = &fixture
            .store
            .create_assignments(
                &fixture.tenant,
                &fixture.project,
                &["a@acme.example".into()],
                &fixture.admin,
            )
            .unwrap()[..]
        else {
            panic!("one assignment")
        };
        let first = fixture.worker(&fixture.tenant, "w1");
        let second = fixture.worker(&fixture.tenant, "w2");

        let lease = fixture.store.lease(&first, 300, "r").unwrap().unwrap();
        assert_eq!(
            (lease.assignment_id.as_str(), lease.fencing_token),
            (assignment.id.as_str(), 1)
        );
        assert_eq!(lease.plan["ledger_project_id"], "ledger");

        let mut mismatched = store::test_result();
        mismatched["job_id"] = serde_json::json!("b@acme.example");
        assert!(matches!(
            fixture.store.complete(
                &first,
                &lease.assignment_id,
                lease.fencing_token,
                Outcome::Completed,
                &mismatched,
                "r",
            ),
            Err(StoreError::Invalid(_))
        ));
        let mismatched_revision = serde_json::json!({
            "job_id": "a@acme.example",
            "plan_revision": lease.plan_revision + 1,
            "detail": "wrong revision"
        });
        assert!(matches!(
            fixture.store.complete(
                &first,
                &lease.assignment_id,
                lease.fencing_token,
                Outcome::Completed,
                &mismatched_revision,
                "r",
            ),
            Err(StoreError::Invalid(_))
        ));
        let listed = lease.plan["mailboxes"].as_object().unwrap();
        assert_eq!(
            listed.keys().collect::<Vec<_>>(),
            ["a@acme.example"],
            "a lease carries only its own mailbox's entry"
        );
        assert_eq!(
            fixture.store.lease(&second, 300, "r").unwrap(),
            None,
            "a live lease is not handed out twice"
        );

        fixture.expire_lease(&assignment.id);
        assert_eq!(fixture.store.lease(&second, 300, "r").unwrap(), None);
        fixture
            .store
            .requeue_assignment(
                &fixture.tenant,
                &fixture.project,
                &assignment.id,
                "first worker's host checked",
                &fixture.admin,
            )
            .unwrap();
        let taken_over = fixture.store.lease(&second, 300, "r").unwrap().unwrap();
        assert_eq!(taken_over.fencing_token, 2);

        // The first worker comes back: every write with its old token fails.
        let result = serde_json::json!({
            "job_id": "a@acme.example",
            "plan_revision": lease.plan_revision,
            "detail": "done"
        });
        assert!(matches!(
            fixture
                .store
                .renew_lease(&first, &assignment.id, 1, 300, "r"),
            Err(StoreError::Conflict(_))
        ));
        assert!(matches!(
            fixture
                .store
                .complete(&first, &assignment.id, 1, Outcome::Completed, &result, "r"),
            Err(StoreError::Conflict(_))
        ));
        // Even with the new token it is not the holder.
        assert!(
            fixture
                .store
                .complete(&first, &assignment.id, 2, Outcome::Completed, &result, "r")
                .is_err()
        );
        fixture
            .store
            .complete(&second, &assignment.id, 2, Outcome::Completed, &result, "r")
            .unwrap();
        let stored = &fixture
            .store
            .assignments(&fixture.tenant, &fixture.project, None, MAX_ASSIGNMENT_PAGE)
            .unwrap()[0];
        assert_eq!(stored.state, "completed");
        assert_eq!(stored.result, Some(result));

        let denials = fixture
            .store
            .audit_entries(Some(&fixture.tenant), None, 50)
            .unwrap();
        assert!(
            denials.iter().any(
                |entry| entry["decision"] == "deny" && entry["action"] == "assignment.complete"
            )
        );
    }

    #[test]
    fn lease_checks_use_time_after_waiting_for_the_database_mutex() {
        let fixture = fixture();
        fixture.approve();
        let assignment = fixture
            .store
            .create_assignments(
                &fixture.tenant,
                &fixture.project,
                &["a@acme.example".into()],
                &fixture.admin,
            )
            .unwrap()
            .remove(0);
        let worker = fixture.worker(&fixture.tenant, "contended");
        let lease = fixture.store.lease(&worker, 30, "r").unwrap().unwrap();
        let store = std::sync::Arc::new(fixture.store);
        let connection = store.lock();
        connection
            .execute(
                "UPDATE assignments SET lease_expires_at=?2 WHERE id=?1",
                params![assignment.id, now() + 1],
            )
            .unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker_store = store.clone();
        let worker_id = worker.clone();
        let assignment_id = assignment.id.clone();
        let token = lease.fencing_token;
        let renewal = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            worker_store.renew_lease(&worker_id, &assignment_id, token, 30, "r")
        });
        started_rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1_200));
        drop(connection);
        assert!(matches!(
            renewal.join().unwrap(),
            Err(StoreError::Conflict(_))
        ));

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let worker_store = store.clone();
        let worker_id = worker.clone();
        let assignment_id = assignment.id.clone();
        let result = serde_json::json!({
            "job_id": "a@acme.example",
            "plan_revision": lease.plan_revision,
            "detail": "done"
        });
        let completion = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            worker_store.complete(
                &worker_id,
                &assignment_id,
                token,
                Outcome::Completed,
                &result,
                "r",
            )
        });
        let connection = store.lock();
        connection
            .execute(
                "UPDATE assignments SET lease_expires_at=?2 WHERE id=?1",
                params![assignment.id, now() + 1],
            )
            .unwrap();
        started_rx.recv().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1_200));
        drop(connection);
        assert!(matches!(
            completion.join().unwrap(),
            Err(StoreError::Conflict(_))
        ));
    }

    #[test]
    fn revoking_a_worker_stops_its_credential_and_holds_its_leases_until_expiry() {
        let fixture = fixture();
        fixture.approve();
        fixture
            .store
            .create_assignments(
                &fixture.tenant,
                &fixture.project,
                &["a@acme.example".into()],
                &fixture.admin,
            )
            .unwrap();
        let (token, _) = fixture
            .store
            .create_enrollment(&fixture.tenant, "w1", 10, &fixture.admin)
            .unwrap();
        let (_, credential) = fixture.store.enroll_worker(&token, &[], "r").unwrap();
        let worker = fixture.store.worker_identity(&credential).unwrap().unwrap();
        let lease = fixture.store.lease(&worker, 300, "r").unwrap().unwrap();

        assert_eq!(
            fixture
                .store
                .revoke_worker(&fixture.tenant, &worker.id, &fixture.admin)
                .unwrap(),
            1
        );
        assert_eq!(fixture.store.worker_identity(&credential).unwrap(), None);
        assert_eq!(
            fixture.store.lease(&worker, 300, "r"),
            Err(StoreError::NotFound),
            "a stale identity snapshot cannot lease work after revocation"
        );
        assert!(
            fixture
                .store
                .complete(
                    &worker,
                    &lease.assignment_id,
                    lease.fencing_token,
                    Outcome::Completed,
                    &store::test_result(),
                    "r"
                )
                .is_err()
        );
        let replacement = fixture.worker(&fixture.tenant, "w2");
        assert_eq!(
            fixture.store.lease(&replacement, 300, "r").unwrap(),
            None,
            "the revoked worker may still be stopping its engine"
        );
        fixture.expire_lease(&lease.assignment_id);
        assert_eq!(
            fixture.store.lease(&replacement, 300, "r").unwrap(),
            None,
            "an expired lease of a revoked worker needs reconciliation first"
        );
        fixture
            .store
            .requeue_assignment(
                &fixture.tenant,
                &fixture.project,
                &lease.assignment_id,
                "revoked worker's host is decommissioned",
                &fixture.admin,
            )
            .unwrap();
        let next = fixture
            .store
            .lease(&replacement, 300, "r")
            .unwrap()
            .unwrap();
        assert_eq!(next.fencing_token, lease.fencing_token + 1);
        assert_eq!(
            fixture
                .store
                .revoke_worker(&fixture.other_tenant, &replacement.id, &fixture.admin),
            Err(StoreError::NotFound),
            "a worker cannot be revoked through another tenant"
        );
    }

    #[test]
    fn malformed_persisted_json_fails_closed_without_claiming_work() {
        let first = fixture();
        first.approve();
        let [assignment] = &first
            .store
            .create_assignments(
                &first.tenant,
                &first.project,
                &["a@acme.example".into()],
                &first.admin,
            )
            .unwrap()[..]
        else {
            panic!("one assignment")
        };
        let worker = first.worker(&first.tenant, "w1");
        first
            .store
            .lock()
            .execute(
                "UPDATE projects SET plan='not-json' WHERE tenant_id=?1 AND id=?2",
                params![first.tenant, first.project],
            )
            .unwrap();

        assert!(first.store.lease(&worker, 300, "r").is_err());
        let connection = first.store.lock();
        let (state, fencing_token): (String, i64) = connection
            .query_row(
                "SELECT state,fencing_token FROM assignments WHERE tenant_id=?1 AND id=?2",
                params![first.tenant, assignment.id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((state.as_str(), fencing_token), ("queued", 0));
        drop(connection);
        assert!(first.store.project(&first.tenant, &first.project).is_err());

        let second = fixture();
        second.approve();
        let [assignment] = &second
            .store
            .create_assignments(
                &second.tenant,
                &second.project,
                &["b@acme.example".into()],
                &second.admin,
            )
            .unwrap()[..]
        else {
            panic!("one assignment")
        };
        second
            .store
            .lock()
            .execute(
                "UPDATE assignments SET result='not-json' WHERE tenant_id=?1 AND id=?2",
                params![second.tenant, assignment.id],
            )
            .unwrap();
        assert!(
            second
                .store
                .assignments(&second.tenant, &second.project, None, MAX_ASSIGNMENT_PAGE)
                .is_err()
        );
    }

    #[test]
    fn a_plan_change_stops_renewals_and_new_leases() {
        let fixture = fixture();
        fixture.approve();
        fixture
            .store
            .create_assignments(
                &fixture.tenant,
                &fixture.project,
                &["a@acme.example".into(), "b@acme.example".into()],
                &fixture.admin,
            )
            .unwrap();
        let worker = fixture.worker(&fixture.tenant, "w1");
        let lease = fixture.store.lease(&worker, 300, "r").unwrap().unwrap();
        fixture
            .store
            .update_plan(
                &fixture.tenant,
                &fixture.project,
                &store::test_plan("ledger-new"),
                1,
                &fixture.admin,
            )
            .unwrap();
        assert!(
            fixture
                .store
                .renew_lease(&worker, &lease.assignment_id, lease.fencing_token, 300, "r")
                .is_err()
        );
        assert_eq!(fixture.store.lease(&worker, 300, "r").unwrap(), None);
    }

    #[test]
    fn an_expired_lease_needs_reconciliation_and_is_never_handed_out_again() {
        let fixture = fixture();
        fixture.approve();
        fixture
            .store
            .create_assignments(
                &fixture.tenant,
                &fixture.project,
                &["a@acme.example".into()],
                &fixture.admin,
            )
            .unwrap();
        let first = fixture.worker(&fixture.tenant, "w1");
        let second = fixture.worker(&fixture.tenant, "w2");
        let lease = fixture.store.lease(&first, 300, "r").unwrap().unwrap();
        let state = |fixture: &Fixture| {
            fixture
                .store
                .assignments(&fixture.tenant, &fixture.project, None, MAX_ASSIGNMENT_PAGE)
                .unwrap()[0]
                .state
                .clone()
        };

        // Expired, but the first worker may still be stopping its engine.
        fixture.set_lease_expiry(&lease.assignment_id, now() - REASSIGN_GRACE_SECONDS + 5);
        assert_eq!(fixture.store.lease(&second, 300, "r").unwrap(), None);
        assert_eq!(state(&fixture), "leased");
        assert!(
            fixture
                .store
                .renew_lease(&first, &lease.assignment_id, lease.fencing_token, 300, "r")
                .is_err(),
            "an expired lease cannot be renewed"
        );

        // Past the grace, the engine's fate is still unknown to the service:
        // the assignment waits for an operator instead of a new worker.
        fixture.expire_lease(&lease.assignment_id);
        assert_eq!(fixture.store.lease(&second, 300, "r").unwrap(), None);
        assert_eq!(state(&fixture), "needs_reconciliation");
        assert!(
            fixture
                .store
                .complete(
                    &first,
                    &lease.assignment_id,
                    lease.fencing_token,
                    Outcome::Completed,
                    &store::test_result(),
                    "r"
                )
                .is_err(),
            "a late result cannot settle an assignment under reconciliation"
        );

        // An operator requeues it with a reason; only then can it run again.
        assert!(matches!(
            fixture.store.requeue_assignment(
                &fixture.tenant,
                &fixture.project,
                &lease.assignment_id,
                "  ",
                &fixture.admin
            ),
            Err(StoreError::Invalid(_))
        ));
        let requeued = fixture
            .store
            .requeue_assignment(
                &fixture.tenant,
                &fixture.project,
                &lease.assignment_id,
                "w1's host checked: no engine running; mailbox verified",
                &fixture.admin,
            )
            .unwrap();
        assert_eq!(requeued.state, "queued");
        assert!(matches!(
            fixture.store.requeue_assignment(
                &fixture.tenant,
                &fixture.project,
                &lease.assignment_id,
                "again",
                &fixture.admin
            ),
            Err(StoreError::Conflict(_))
        ));
        let next = fixture.store.lease(&second, 300, "r").unwrap().unwrap();
        assert_eq!(next.fencing_token, lease.fencing_token + 1);
        assert_eq!(
            fixture.store.requeue_assignment(
                &fixture.other_tenant,
                &fixture.project,
                &lease.assignment_id,
                "cross-tenant",
                &fixture.admin
            ),
            Err(StoreError::NotFound),
            "another tenant cannot requeue it"
        );
    }

    #[test]
    fn worker_results_stay_secret_free() {
        let fixture = fixture();
        fixture.approve();
        fixture
            .store
            .create_assignments(
                &fixture.tenant,
                &fixture.project,
                &["a@acme.example".into()],
                &fixture.admin,
            )
            .unwrap();
        let worker = fixture.worker(&fixture.tenant, "w1");
        let lease = fixture.store.lease(&worker, 300, "r").unwrap().unwrap();
        let mut extra_field = store::test_result();
        extra_field["pw"] = "hunter2".into();
        for result in [serde_json::json!({"oauth_token": "x"}), extra_field] {
            assert!(matches!(
                fixture.store.complete(
                    &worker,
                    &lease.assignment_id,
                    lease.fencing_token,
                    Outcome::Failed,
                    &result,
                    "r"
                ),
                Err(StoreError::Invalid(_))
            ));
        }
    }

    #[test]
    fn enrollment_tokens_are_short_lived_and_typed() {
        let fixture = fixture();
        assert!(
            fixture
                .store
                .create_enrollment(
                    &fixture.tenant,
                    "w",
                    MAX_ENROLLMENT_MINUTES + 1,
                    &fixture.admin
                )
                .is_err()
        );
        assert_eq!(
            fixture
                .store
                .enroll_worker("mss_s_not-an-enrollment", &[], "r")
                .map(|_| ()),
            Err(StoreError::NotFound)
        );
        let (token, _) = fixture
            .store
            .create_enrollment(&fixture.tenant, "w", 1, &fixture.admin)
            .unwrap();
        fixture
            .store
            .lock()
            .execute("UPDATE worker_enrollments SET expires_at=?1", [now() - 1])
            .unwrap();
        assert_eq!(
            fixture.store.enroll_worker(&token, &[], "r").map(|_| ()),
            Err(StoreError::NotFound)
        );
        assert!(
            fixture
                .store
                .enroll_worker(&"x".repeat(10), &["bad cap".into()], "r")
                .is_err()
        );
    }
}
