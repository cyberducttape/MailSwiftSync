use super::*;

fn failure_code_from_detail(detail: &str) -> Option<&str> {
    let code = detail.split_once("[failure_code=")?.1.split_once(']')?.0;
    (!code.is_empty()
        && code.len() <= 64
        && code.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte)
        }))
    .then_some(code)
}

fn validate_managed_cutover_run_admission(
    tx: &rusqlite::Transaction<'_>,
    project_id: &str,
    phase: &str,
) -> rusqlite::Result<()> {
    let cutover: Option<(String, Option<String>, bool)> = tx
        .query_row(
            "SELECT stage,source_quiescence_at,approved_by IS NOT NULL FROM cutover_workflows WHERE project_id=?1",
            [project_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((stage, source_quiescence_at, approved)) = cutover {
        if !approved {
            return Err(super::ledger_rejection(
                "the managed cutover workflow has not been approved",
            ));
        }
        super::cutover::validate_cutover_run_stage(&stage, phase, source_quiescence_at.as_deref())
            .map_err(|reason| {
                super::ledger_rejection_owned(format!("managed cutover: {reason}"))
            })?;
    }
    Ok(())
}

fn ensure_no_active_destination_lock_conflict(
    tx: &rusqlite::Transaction<'_>,
    candidates: &[String],
    excluded_job_ids: &BTreeSet<String>,
) -> rusqlite::Result<()> {
    let mut statement = tx.prepare(
        "SELECT j.id,j.destination_mailbox,j.config FROM mailbox_jobs j
         WHERE EXISTS(SELECT 1 FROM runs r WHERE r.project_id=j.project_id AND r.job_id=j.id AND r.status IN ('queued','running'))",
    )?;
    for row in statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })? {
        let (job_id, destination, config) = row?;
        if excluded_job_ids.contains(&job_id) {
            continue;
        }
        let active_identity = normalized_destination_lock_identity(&destination, config.as_deref());
        if candidates
            .iter()
            .any(|candidate| candidate == &active_identity)
        {
            return Err(super::ledger_rejection(
                "another active run already targets this destination mailbox",
            ));
        }
    }
    Ok(())
}

impl StateStore {
    /// Start a verification-only run without changing the mailbox's
    /// migration state. This keeps post-migration audits independent from
    /// the original transfer lifecycle.
    #[cfg(test)]
    pub fn begin_verification_run(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        plan_snapshot: &str,
    ) -> rusqlite::Result<()> {
        self.begin_verification_run_with_baseline(project_id, job_id, run_id, None, plan_snapshot)
    }

    /// Start an audit run tied to a completed transfer baseline. The
    /// relationship is persisted in `parent_run_id` so later evidence can
    /// distinguish a post-migration certification from an unrelated mailbox
    /// observation.
    pub fn begin_verification_run_from_transfer(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        transfer_run_id: &str,
        plan_snapshot: &str,
    ) -> rusqlite::Result<()> {
        self.begin_verification_run_with_baseline(
            project_id,
            job_id,
            run_id,
            Some(transfer_run_id),
            plan_snapshot,
        )
    }

    fn begin_verification_run_with_baseline(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        transfer_run_id: Option<&str>,
        plan_snapshot: &str,
    ) -> rusqlite::Result<()> {
        if plan_snapshot.len() > MAX_PERSISTED_PROFILE_BYTES {
            return Err(super::ledger_rejection(
                "the plan snapshot exceeds the persisted profile size limit",
            ));
        }
        let tx = self.connection.unchecked_transaction()?;
        let (phase, destination, config): (String, String, Option<String>) = tx.query_row(
            "SELECT p.phase,j.destination_mailbox,j.config FROM projects p JOIN mailbox_jobs j ON j.project_id=p.id WHERE p.id=?1 AND j.id=?2",
            params![project_id, job_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        validate_managed_cutover_run_admission(&tx, project_id, &phase)?;
        let active: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE project_id=?1 AND job_id=?2 AND status IN ('queued','running'))",
            params![project_id, job_id],
            |row| row.get(0),
        )?;
        if active {
            return Err(super::ledger_rejection(
                "the mailbox already has an active run",
            ));
        }
        if let Some(transfer_run_id) = transfer_run_id {
            let valid_baseline: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM runs WHERE id=?1 AND project_id=?2 AND job_id=?3 AND engine <> 'imap-verification' AND status='completed')",
                params![transfer_run_id, project_id, job_id],
                |row| row.get(0),
            )?;
            if !valid_baseline {
                return Err(super::ledger_rejection(
                    "the baseline is not a completed transfer run of this mailbox",
                ));
            }
        }
        ensure_no_active_destination_lock_conflict(
            &tx,
            &[normalized_destination_lock_identity(
                &destination,
                config.as_deref(),
            )],
            &BTreeSet::from([job_id.to_owned()]),
        )?;
        tx.execute(
            "INSERT INTO runs(id,project_id,job_id,parent_run_id,engine,phase_at_start,plan_snapshot,status) VALUES(?1,?2,?3,?4,'imap-verification',?5,?6,'running')",
            params![run_id, project_id, job_id, transfer_run_id, phase, plan_snapshot],
        )?;
        super::StateStore::index_run_oauth_snapshot_in_tx(&tx, run_id, plan_snapshot)?;
        super::cutover::invalidate_cutover_readiness_for_new_run(&tx, project_id, job_id, run_id)?;
        tx.execute(
            "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,?2,'verification_started',?3)",
            params![project_id, run_id, format!("verification-only ({job_id})")],
        )?;
        tx.commit()
    }

    /// Atomically records a run and moves its mailbox into `running`.
    /// Keeping these writes together prevents restart recovery from seeing a
    /// running mailbox without the run record needed to explain it.
    #[cfg(test)]
    pub fn begin_run(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        engine: &str,
    ) -> rusqlite::Result<()> {
        self.begin_run_with_snapshot(project_id, job_id, run_id, engine, "")
    }
    /// Atomically starts a mailbox run and persists its immutable, secret-free
    /// execution-plan snapshot (with session passwords excluded).
    pub fn begin_run_with_snapshot(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        engine: &str,
        plan_snapshot: &str,
    ) -> rusqlite::Result<()> {
        if plan_snapshot.len() > MAX_PERSISTED_PROFILE_BYTES {
            return Err(super::ledger_rejection(
                "the plan snapshot exceeds the persisted profile size limit",
            ));
        }
        let tx = self.connection.unchecked_transaction()?;
        let (current, phase_at_start, destination, config):
            (String, String, String, Option<String>) = tx.query_row(
            "SELECT j.state,p.phase,j.destination_mailbox,j.config FROM mailbox_jobs j JOIN projects p ON p.id=j.project_id WHERE j.id=?1 AND j.project_id=?2",
            params![job_id, project_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        validate_managed_cutover_run_admission(&tx, project_id, &phase_at_start)?;
        if phase_at_start == Phase::Complete.as_str() {
            return Err(super::ledger_rejection("the project is complete"));
        }
        if let Some(hold) = super::holds::project_hold_in(&tx, project_id)? {
            return Err(super::holds::held_refusal(&hold));
        }
        // A mailbox may never have two active runs. Recovery must first move
        // the previous run to an operator-review state before retrying it.
        if current == "running" || !valid_mailbox_transition(&current, "running") {
            return Err(super::ledger_rejection_owned(format!(
                "a mailbox in state {current} cannot start"
            )));
        }
        let active_run_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE project_id=?1 AND job_id=?2 AND status IN ('queued','running'))",
            params![project_id, job_id],
            |row| row.get(0),
        )?;
        if active_run_exists {
            return Err(super::ledger_rejection(
                "the mailbox already has an active run",
            ));
        }
        ensure_no_active_destination_lock_conflict(
            &tx,
            &[normalized_destination_lock_identity(
                &destination,
                config.as_deref(),
            )],
            &BTreeSet::from([job_id.to_owned()]),
        )?;
        tx.execute(
            "INSERT INTO runs(id,project_id,job_id,engine,phase_at_start,plan_snapshot,status) VALUES(?1,?2,?3,?4,?5,?6,'running')",
            params![run_id, project_id, job_id, engine, phase_at_start, plan_snapshot],
        )?;
        super::StateStore::index_run_oauth_snapshot_in_tx(&tx, run_id, plan_snapshot)?;
        super::cutover::invalidate_cutover_readiness_for_new_run(&tx, project_id, job_id, run_id)?;
        tx.execute(
            "UPDATE mailbox_jobs SET state='running',attention_reason=NULL,attempt=CASE WHEN state<>'running' THEN attempt+1 ELSE attempt END WHERE id=?1",
            [job_id],
        )?;
        tx.execute(
            "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,?2,'run_started',?3)",
            params![project_id, run_id, format!("{engine} ({run_id})")],
        )?;
        tx.commit()
    }
    /// Start a batch as one durable boundary. Child mailboxes remain queued
    /// until an individual worker claims them, so durable state reflects work
    /// that has actually reached the execution layer.
    #[cfg(test)]
    pub fn begin_batch_run(
        &self,
        project_id: &str,
        job_ids: &[String],
        run_id: &str,
        engine: &str,
        expected_plans: &[String],
    ) -> rusqlite::Result<()> {
        self.begin_batch_run_with_snapshot(project_id, job_ids, run_id, engine, expected_plans, "")
    }
    /// Atomically starts a batch and stores its immutable, secret-free plan
    /// snapshot alongside the parent run (with session passwords excluded).
    #[cfg(test)]
    pub fn begin_batch_run_with_snapshot(
        &self,
        project_id: &str,
        job_ids: &[String],
        run_id: &str,
        engine: &str,
        expected_plans: &[String],
        plan_snapshot: &str,
    ) -> rusqlite::Result<()> {
        self.begin_batch_run_with_children(
            project_id,
            job_ids,
            run_id,
            engine,
            expected_plans,
            plan_snapshot,
            &[],
        )
        .map(|_| ())
    }

    /// Atomically starts a batch parent and one durable child run per
    /// mailbox. Child runs and mailbox rows remain queued until workers claim
    /// them, so durable state reflects actual worker ownership.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_batch_run_with_children(
        &self,
        project_id: &str,
        job_ids: &[String],
        run_id: &str,
        engine: &str,
        expected_plans: &[String],
        plan_snapshot: &str,
        child_plans: &[BatchChildPlan],
    ) -> rusqlite::Result<Vec<String>> {
        if plan_snapshot.len() > MAX_PERSISTED_PROFILE_BYTES
            || child_plans
                .iter()
                .any(|plan| plan.plan_snapshot.len() > MAX_PERSISTED_PROFILE_BYTES)
        {
            return Err(super::ledger_rejection(
                "a batch plan snapshot exceeds the persisted profile size limit",
            ));
        }
        let mut unique_job_ids = BTreeSet::new();
        let duplicate_job_id = job_ids.iter().any(|job_id| !unique_job_ids.insert(job_id));
        if job_ids.is_empty()
            || duplicate_job_id
            || (!expected_plans.is_empty() && expected_plans.len() != job_ids.len())
            || (!child_plans.is_empty() && child_plans.len() != job_ids.len())
        {
            return Err(super::ledger_rejection(
                "the batch mailbox selection or plan list is inconsistent",
            ));
        }
        let tx = self.connection.unchecked_transaction()?;
        let phase_at_start: String = tx.query_row(
            "SELECT phase FROM projects WHERE id=?1",
            [project_id],
            |row| row.get(0),
        )?;
        validate_managed_cutover_run_admission(&tx, project_id, &phase_at_start)?;
        if phase_at_start == Phase::Complete.as_str() {
            return Err(super::ledger_rejection("the project is complete"));
        }
        if let Some(hold) = super::holds::project_hold_in(&tx, project_id)? {
            return Err(super::holds::held_refusal(&hold));
        }
        let mut destinations = BTreeSet::new();
        let mut destination_locks = Vec::with_capacity(job_ids.len());
        for (index, job_id) in job_ids.iter().enumerate() {
            let (
                current,
                destination,
                destination_identity,
                actual_plan,
                config,
                active_run_exists,
            ): (
                String,
                String,
                String,
                Option<String>,
                Option<String>,
                bool,
            ) = tx.query_row(
                "SELECT j.state,j.destination_mailbox,j.destination_identity,j.preflight_plan,j.config,
                        EXISTS(SELECT 1 FROM runs r WHERE r.project_id=j.project_id AND r.job_id=j.id AND r.status IN ('queued','running'))
                 FROM mailbox_jobs j WHERE j.id=?1 AND j.project_id=?2",
                params![job_id, project_id],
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
            )?;
            let identity = if destination_identity.is_empty() {
                normalized_destination_identity(&destination, config.as_deref())
            } else {
                destination_identity
            };
            if !destinations.insert(identity) {
                return Err(super::ledger_rejection(
                    "two batch mailboxes target the same destination mailbox",
                ));
            }
            destination_locks.push(normalized_destination_lock_identity(
                &destination,
                config.as_deref(),
            ));
            // Reject an already-running child rather than treating it as a
            // harmless retry. This keeps one durable execution owner per
            // mailbox even when two callers race.
            if current == "running" || !valid_mailbox_transition(&current, "running") {
                return Err(super::ledger_rejection_owned(format!(
                    "a mailbox in state {current} cannot start"
                )));
            }
            if active_run_exists {
                return Err(super::ledger_rejection(
                    "a batch mailbox already has an active run",
                ));
            }
            if let Some(expected_plan) = expected_plans.get(index)
                && actual_plan.as_deref() != Some(expected_plan.as_str())
            {
                return Err(super::ledger_rejection(
                    "a batch mailbox plan changed since it was confirmed",
                ));
            }
        }
        ensure_no_active_destination_lock_conflict(
            &tx,
            &destination_locks,
            &job_ids.iter().cloned().collect(),
        )?;
        tx.execute(
            "INSERT INTO runs(id,project_id,job_id,engine,phase_at_start,plan_snapshot,status) VALUES(?1,?2,NULL,?3,?4,?5,'running')",
            params![run_id, project_id, engine, phase_at_start, plan_snapshot],
        )?;
        super::StateStore::index_run_oauth_snapshot_in_tx(&tx, run_id, plan_snapshot)?;
        let mut child_run_ids = Vec::with_capacity(job_ids.len());
        for (index, job_id) in job_ids.iter().enumerate() {
            let child_run_id = Uuid::new_v4().to_string();
            let child_plan = child_plans.get(index);
            let child_engine = child_plan
                .map(|plan| plan.engine.as_str())
                .unwrap_or(engine);
            let child_snapshot = child_plan
                .map(|plan| plan.plan_snapshot.as_str())
                .unwrap_or("");
            tx.execute(
                "INSERT INTO runs(id,project_id,job_id,parent_run_id,engine,phase_at_start,plan_snapshot,status) VALUES(?1,?2,?3,?4,?5,?6,?7,'queued')",
                params![
                    child_run_id,
                    project_id,
                    job_id,
                    run_id,
                    child_engine,
                    phase_at_start,
                    child_snapshot
                ],
            )?;
            super::StateStore::index_run_oauth_snapshot_in_tx(&tx, &child_run_id, child_snapshot)?;
            super::cutover::invalidate_cutover_readiness_for_new_run(
                &tx,
                project_id,
                job_id,
                &child_run_id,
            )?;
            if let Some(version) = child_plan.and_then(|plan| plan.engine_version.as_deref()) {
                tx.execute(
                    "INSERT INTO engine_versions(run_id,version) VALUES(?1,?2)",
                    params![child_run_id, version],
                )?;
            }
            child_run_ids.push(child_run_id);
        }
        tx.execute(
            "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,?2,'run_started',?3)",
            params![
                project_id,
                run_id,
                format!("{engine} ({run_id}); {} child jobs", job_ids.len())
            ],
        )?;
        tx.commit().map(|()| child_run_ids)
    }
    /// Legacy test fixture for the pre-child batch model. Production callers
    /// must use `claim_batch_mailbox_for_child`, which binds the mailbox,
    /// parent wave, and child run in one transaction. Keeping this helper
    /// test-only prevents an external caller from accidentally bypassing the
    /// mailbox-specific child ownership invariant.
    #[cfg(test)]
    pub fn claim_batch_mailbox(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
    ) -> rusqlite::Result<()> {
        let tx = self.connection.unchecked_transaction()?;
        let parent_is_running: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id=?1 AND project_id=?2 AND job_id IS NULL AND status='running')",
            params![run_id, project_id],
            |row| row.get(0),
        )?;
        if !parent_is_running {
            return Err(super::ledger_rejection(
                "the batch run is no longer running",
            ));
        }
        let (current, phase): (String, String) = tx.query_row(
            "SELECT j.state,p.phase FROM mailbox_jobs j JOIN projects p ON p.id=j.project_id WHERE j.id=?1 AND j.project_id=?2",
            params![job_id, project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        validate_managed_cutover_run_admission(&tx, project_id, &phase)?;
        if phase == Phase::Complete.as_str() {
            return Err(super::ledger_rejection("the project is complete"));
        }
        if let Some(hold) = super::holds::project_hold_in(&tx, project_id)? {
            return Err(super::holds::held_refusal(&hold));
        }
        if current == "running" {
            return tx.commit();
        }
        if !valid_mailbox_transition(&current, "running") {
            return Err(super::ledger_rejection_owned(format!(
                "a mailbox in state {current} cannot start"
            )));
        }
        tx.execute(
            "UPDATE mailbox_jobs SET state='running',attention_reason=NULL,attempt=attempt+1 WHERE id=?1 AND project_id=?2",
            params![job_id, project_id],
        )?;
        tx.execute(
            "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,?2,'mailbox_claimed',?3)",
            params![
                project_id,
                run_id,
                format!("{job_id} claimed by batch run {run_id}")
            ],
        )?;
        tx.commit()
    }
    /// Claim a mailbox for its durable child run. The parent run proves that
    /// this belongs to the active batch, while the child relation prevents a
    /// worker from attaching a process to another row in the same project.
    pub fn claim_batch_mailbox_for_child(
        &self,
        project_id: &str,
        job_id: &str,
        parent_run_id: &str,
        child_run_id: &str,
    ) -> rusqlite::Result<()> {
        let tx = self.connection.unchecked_transaction()?;
        let parent_is_running: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id=?1 AND project_id=?2 AND job_id IS NULL AND status='running')",
            params![parent_run_id, project_id],
            |row| row.get(0),
        )?;
        let child_status: String = tx.query_row(
            "SELECT status FROM runs WHERE id=?1 AND project_id=?2 AND job_id=?3 AND parent_run_id=?4",
            params![child_run_id, project_id, job_id, parent_run_id],
            |row| row.get(0),
        )?;
        if !parent_is_running {
            return Err(super::ledger_rejection(
                "the batch run is no longer running",
            ));
        }
        // A claim starts a queued child. A child that is already running
        // belongs to an earlier claim and needs reconciliation, not a
        // second claim.
        if child_status != "queued" {
            return Err(super::ledger_rejection_owned(format!(
                "the child run is already {child_status}"
            )));
        }
        let (current, phase): (String, String) = tx.query_row(
            "SELECT j.state,p.phase FROM mailbox_jobs j JOIN projects p ON p.id=j.project_id WHERE j.id=?1 AND j.project_id=?2",
            params![job_id, project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        validate_managed_cutover_run_admission(&tx, project_id, &phase)?;
        if phase == Phase::Complete.as_str() {
            return Err(super::ledger_rejection("the project is complete"));
        }
        if let Some(hold) = super::holds::project_hold_in(&tx, project_id)? {
            return Err(super::holds::held_refusal(&hold));
        }
        if current == "running" {
            return Err(super::ledger_rejection("the mailbox is already running"));
        }
        if !valid_mailbox_transition(&current, "running") {
            return Err(super::ledger_rejection_owned(format!(
                "a mailbox in state {current} cannot start"
            )));
        }
        // Both transitions must move exactly one row, or the transaction
        // rolls back instead of committing half a claim.
        let mailboxes = tx.execute(
            "UPDATE mailbox_jobs SET state='running',attention_reason=NULL,attempt=attempt+1 WHERE id=?1 AND project_id=?2 AND state=?3",
            params![job_id, project_id, current],
        )?;
        let children = tx.execute(
            "UPDATE runs SET status='running' WHERE id=?1 AND project_id=?2 AND job_id=?3 AND parent_run_id=?4 AND status='queued'",
            params![child_run_id, project_id, job_id, parent_run_id],
        )?;
        if mailboxes != 1 || children != 1 {
            return Err(super::ledger_rejection(
                "the mailbox or child run changed during the claim",
            ));
        }
        tx.execute(
            "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,?2,'mailbox_claimed',?3)",
            params![
                project_id,
                child_run_id,
                format!("{job_id} claimed by child run {child_run_id}")
            ],
        )?;
        tx.commit()
    }

    /// Test-only legacy helper. Production retries keep the original child
    /// claim and run ownership across internal attempts; releasing ownership
    /// between attempts reintroduces UI timing races.
    #[cfg(test)]
    pub fn release_batch_mailbox_for_retry(
        &self,
        project_id: &str,
        job_id: &str,
        parent_run_id: &str,
        child_run_id: &str,
    ) -> rusqlite::Result<()> {
        let tx = self.connection.unchecked_transaction()?;
        let parent_is_running: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id=?1 AND project_id=?2 AND job_id IS NULL AND status='running')",
            params![parent_run_id, project_id],
            |row| row.get(0),
        )?;
        let child_is_running: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id=?1 AND project_id=?2 AND job_id=?3 AND parent_run_id=?4 AND status='running')",
            params![child_run_id, project_id, job_id, parent_run_id],
            |row| row.get(0),
        )?;
        let mailbox_is_running: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM mailbox_jobs WHERE id=?1 AND project_id=?2 AND state='running')",
            params![job_id, project_id],
            |row| row.get(0),
        )?;
        if !parent_is_running || !child_is_running || !mailbox_is_running {
            return Err(rusqlite::Error::InvalidQuery);
        }
        tx.execute(
            "UPDATE runs SET status='queued',detail='released for transient retry' WHERE id=?1 AND project_id=?2 AND job_id=?3 AND parent_run_id=?4 AND status='running'",
            params![child_run_id, project_id, job_id, parent_run_id],
        )?;
        tx.execute(
            "UPDATE mailbox_jobs SET state='ready',attention_reason=NULL WHERE id=?1 AND project_id=?2 AND state='running'",
            params![job_id, project_id],
        )?;
        tx.execute(
            "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,?2,'mailbox_retry_released',?3)",
            params![project_id, child_run_id, format!("{job_id} released for transient retry")],
        )?;
        tx.commit()
    }
    pub fn finish_run(&self, run_id: &str, status: &str, detail: &str) -> rusqlite::Result<()> {
        if !matches!(
            status,
            "completed" | "failed" | "cancelled" | "abandoned" | "verification_failed"
        ) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let failure_code = (status != "completed")
            .then(|| failure_code_from_detail(detail))
            .flatten();
        let detail = bounded_event_detail(detail);
        let tx = self.connection.unchecked_transaction()?;
        let project_id: String = tx.query_row(
            "SELECT project_id FROM runs WHERE id=?1 AND status='running'",
            [run_id],
            |row| row.get(0),
        )?;
        // A parent batch is not complete while any child is still queued or
        // running.  Keep this invariant in the store so a controller bug or
        // partial event stream cannot produce a deceptively terminal batch.
        let has_unfinished_children: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE parent_run_id=?1 AND status IN ('queued','running'))",
            [run_id],
            |row| row.get(0),
        )?;
        if has_unfinished_children {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let has_unsuccessful_children: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE parent_run_id=?1 AND status<>'completed')",
            [run_id],
            |row| row.get(0),
        )?;
        if status == "completed" && has_unsuccessful_children {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let changed = tx.execute(
            "UPDATE runs SET status=?1,finished_at=CURRENT_TIMESTAMP,detail=?2,failure_code=?3 WHERE id=?4 AND status='running'",
            params![status, detail, failure_code, run_id],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute("DELETE FROM active_processes WHERE run_id=?1", [run_id])?;
        tx.execute(
            "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,?2,'run_finished',?3)",
            params![project_id, run_id, detail],
        )?;
        tx.commit()
    }
    /// Atomically completes a single-mailbox run and records the durable
    /// mailbox state.  Completion is deliberately one transaction: a run
    /// must never be marked finished while its mailbox remains `running` (or
    /// vice versa) after a database failure or process interruption.
    #[cfg(test)]
    pub fn finish_run_for_mailbox(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        run_status: &str,
        mailbox_state: &str,
        detail: &str,
    ) -> rusqlite::Result<()> {
        self.finish_run_for_mailbox_with_checkpoint(
            project_id,
            job_id,
            run_id,
            run_status,
            mailbox_state,
            detail,
            None,
        )
    }

    /// Atomically completes a mailbox run and optionally advances its
    /// Dovecot stateful-sync checkpoint. A checkpoint is written only as part
    /// of the same terminal transaction, so a process result and its resume
    /// state can never diverge in the ledger.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_run_for_mailbox_with_checkpoint(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        run_status: &str,
        mailbox_state: &str,
        detail: &str,
        checkpoint: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.finish_run_for_mailbox_with_preflight_plan_and_checkpoint(
            project_id,
            job_id,
            run_id,
            run_status,
            mailbox_state,
            detail,
            None,
            checkpoint,
        )
    }

    /// Atomically completes a mailbox run, optionally records its successful
    /// dry-preflight digest, and optionally advances its Dovecot checkpoint.
    /// The two digests are deliberately committed with the terminal state so
    /// a live batch cannot observe a ready child without its preflight proof.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_run_for_mailbox_with_preflight_plan_and_checkpoint(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        run_status: &str,
        mailbox_state: &str,
        detail: &str,
        preflight_plan: Option<&str>,
        checkpoint: Option<&str>,
    ) -> rusqlite::Result<()> {
        if preflight_plan.is_some_and(|value| {
            value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return Err(super::ledger_rejection(
                "preflight plan digest is not 64 hexadecimal characters",
            ));
        }
        if checkpoint.is_some_and(|value| !valid_dovecot_checkpoint(value)) {
            return Err(super::ledger_rejection("Dovecot checkpoint is malformed"));
        }
        if checkpoint.is_some() && run_status != "completed" {
            return Err(super::ledger_rejection(
                "a checkpoint can only be committed with a completed run",
            ));
        }
        if !matches!(
            run_status,
            "completed" | "failed" | "cancelled" | "verification_failed"
        ) {
            return Err(super::ledger_rejection("unknown terminal run status"));
        }
        if !matches!(
            mailbox_state,
            "ready"
                | "completed"
                | "verified"
                | "delta_required"
                | "verification_difference"
                | "failed"
                | "cancelled"
                | "attention"
        ) {
            return Err(super::ledger_rejection("unknown terminal mailbox state"));
        }
        let failure_code = (run_status != "completed")
            .then(|| failure_code_from_detail(detail))
            .flatten();
        let attention_reason =
            attention_reason_for(mailbox_state, detail).map(AttentionReason::as_str);
        let detail = bounded_event_detail(detail);
        let tx = self.connection.unchecked_transaction()?;
        let current: String = tx.query_row(
            "SELECT state FROM mailbox_jobs WHERE id=?1 AND project_id=?2",
            params![job_id, project_id],
            |row| row.get(0),
        )?;
        let terminal_pair_is_valid = match run_status {
            "completed" => matches!(
                mailbox_state,
                "ready" | "completed" | "delta_required" | "verification_difference" | "attention"
            ),
            "failed" => matches!(mailbox_state, "failed" | "attention"),
            "cancelled" => matches!(mailbox_state, "cancelled" | "attention"),
            "verification_failed" => {
                matches!(mailbox_state, "attention" | "verification_difference")
            }
            _ => false,
        };
        if !terminal_pair_is_valid {
            return Err(super::ledger_rejection(
                "run status and mailbox state are not a valid terminal pair",
            ));
        }
        // Verification must be committed together with the evidence that
        // proves this run.  Merely finding an older evidence row is not
        // sufficient: otherwise a later run could reuse stale evidence and
        // manufacture `verified` through this generic terminal path.
        if mailbox_state == "verified" {
            return Err(super::ledger_rejection(
                "verified requires the evidence commit path",
            ));
        }
        if current != mailbox_state && !valid_mailbox_transition(&current, mailbox_state) {
            return Err(super::ledger_rejection(
                "mailbox state transition is not allowed",
            ));
        }
        let run_changed = tx.execute(
            "UPDATE runs SET status=?1,finished_at=CURRENT_TIMESTAMP,detail=?2,failure_code=?3 WHERE id=?4 AND project_id=?5 AND job_id=?6 AND (status='running' OR (status='queued' AND ?1 IN ('cancelled','failed','verification_failed'))) ",
            params![run_status, detail, failure_code, run_id, project_id, job_id],
        )?;
        if run_changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        tx.execute(
            "UPDATE mailbox_jobs SET state=?1,attention_reason=?2,preflight_plan=COALESCE(?3,preflight_plan),checkpoint=COALESCE(?4,checkpoint) WHERE id=?5 AND project_id=?6",
            params![mailbox_state, attention_reason, preflight_plan, checkpoint, job_id, project_id],
        )?;
        tx.execute("DELETE FROM active_processes WHERE run_id=?1", [run_id])?;
        tx.execute(
            "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,?2,'run_finished',?3)",
            params![
                project_id,
                run_id,
                if run_status == "completed" {
                    "success"
                } else {
                    "failure"
                }
            ],
        )?;
        tx.commit()
    }
    /// Atomically records terminal verification evidence and completes the
    /// active run. A verified result is allowed to move directly from
    /// `running` here because the evidence and terminal transition share one
    /// transaction; ordinary mailbox-state updates still reject that jump.
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub fn finish_run_for_mailbox_with_evidence(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        run_status: &str,
        mailbox_state: &str,
        detail: &str,
        value: &MailboxEvidence,
    ) -> rusqlite::Result<()> {
        self.finish_run_for_mailbox_with_evidence_and_checkpoint(
            project_id,
            job_id,
            run_id,
            run_status,
            mailbox_state,
            detail,
            value,
            None,
        )
    }

    /// Atomically records verification evidence, completes the run, updates
    /// the mailbox state, and optionally stores the new Dovecot checkpoint.
    #[allow(clippy::too_many_arguments)]
    #[allow(dead_code)]
    pub fn finish_run_for_mailbox_with_evidence_and_checkpoint(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        run_status: &str,
        mailbox_state: &str,
        detail: &str,
        value: &MailboxEvidence,
        checkpoint: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.finish_run_for_mailbox_with_evidence_and_mismatches_and_checkpoint(
            project_id,
            job_id,
            run_id,
            run_status,
            mailbox_state,
            detail,
            value,
            &[],
            checkpoint,
        )
    }

    /// Atomically records evidence and durable mismatch records, completes a
    /// mailbox run, and optionally stores the new Dovecot checkpoint.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_run_for_mailbox_with_evidence_and_mismatches_and_checkpoint(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        run_status: &str,
        mailbox_state: &str,
        detail: &str,
        value: &MailboxEvidence,
        mismatches: &(impl super::MismatchSource + ?Sized),
        checkpoint: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.finish_run_for_mailbox_with_evidence_and_mismatches_and_preflight_plan_and_checkpoint(
            project_id,
            job_id,
            run_id,
            run_status,
            mailbox_state,
            detail,
            value,
            mismatches,
            None,
            checkpoint,
        )
    }

    /// Atomically records evidence, completes a mailbox run, and optionally
    /// persists both the dry-preflight digest and Dovecot checkpoint.
    #[allow(clippy::too_many_arguments)]
    #[allow(dead_code)]
    pub fn finish_run_for_mailbox_with_evidence_and_preflight_plan_and_checkpoint(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        run_status: &str,
        mailbox_state: &str,
        detail: &str,
        value: &MailboxEvidence,
        preflight_plan: Option<&str>,
        checkpoint: Option<&str>,
    ) -> rusqlite::Result<()> {
        self.finish_run_for_mailbox_with_evidence_and_mismatches_and_preflight_plan_and_checkpoint(
            project_id,
            job_id,
            run_id,
            run_status,
            mailbox_state,
            detail,
            value,
            &[],
            preflight_plan,
            checkpoint,
        )
    }

    /// Atomically records terminal verification evidence or successful
    /// preflight observations, completes the mailbox run, and optionally
    /// persists the preflight digest and Dovecot checkpoint. A ready mailbox
    /// may carry evidence only when its immutable preflight digest is supplied;
    /// preflight evidence is telemetry, not a verification claim. Mismatch
    /// rows are committed in the same transaction as terminal evidence.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_run_for_mailbox_with_evidence_and_mismatches_and_preflight_plan_and_checkpoint(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        run_status: &str,
        mailbox_state: &str,
        detail: &str,
        value: &MailboxEvidence,
        mismatches: &(impl super::MismatchSource + ?Sized),
        preflight_plan: Option<&str>,
        checkpoint: Option<&str>,
    ) -> rusqlite::Result<()> {
        if preflight_plan.is_some_and(|value| {
            value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
        }) {
            return Err(super::ledger_rejection(
                "preflight plan digest is not 64 hexadecimal characters",
            ));
        }
        if checkpoint.is_some_and(|value| !valid_dovecot_checkpoint(value)) {
            return Err(super::ledger_rejection("Dovecot checkpoint is malformed"));
        }
        let successful_preflight = mailbox_state == "ready" && preflight_plan.is_some();
        if run_status != "completed"
            || (!successful_preflight
                && !matches!(
                    mailbox_state,
                    // Attention keeps exact evidence that falls short of the
                    // required assurance, so the operator can see what was
                    // established.
                    "verified" | "delta_required" | "verification_difference" | "attention"
                ))
        {
            return Err(super::ledger_rejection(
                "evidence commit requires a completed run and an evidence-backed state",
            ));
        }
        // `verified` is a claim about the evidence, not merely a requested
        // mailbox state. Keep this invariant in the store so a future caller
        // cannot accidentally promote mismatching aggregate evidence by
        // bypassing the current UI decision logic.
        if mailbox_state == "verified" && !value.is_exact_match() {
            return Err(super::ledger_rejection(
                "verified requires exactly matching evidence",
            ));
        }
        // An explicit exact label is a durable claim about the messages even
        // when the terminal state is verification_difference. Do not allow a
        // caller to persist that label with message counters that describe a
        // different result and rely on the next database reopen to discover
        // the contradiction. Lost or altered flags make the label
        // FlagsChanged, but partial or excepted flag coverage is a separate
        // dimension: exact messages with such coverage are a valid, reviewable
        // result (displayed as verified with exceptions), not a contradiction.
        if value.verification_outcome.is_some_and(|outcome| {
            matches!(
                outcome,
                VerificationOutcome::ExactBodyMatch | VerificationOutcome::ExactMetadataMatch
            ) && !value.exact_label_is_consistent(outcome)
        }) {
            return Err(super::ledger_rejection(
                "an exact verification label contradicts the evidence counters",
            ));
        }
        if successful_preflight && mismatches.mismatch_count() != 0 {
            return Err(super::ledger_rejection(
                "a successful preflight cannot carry message mismatches",
            ));
        }
        let attention_reason =
            attention_reason_for(mailbox_state, detail).map(AttentionReason::as_str);
        let detail = bounded_event_detail(detail);
        let tx = self.connection.unchecked_transaction()?;
        let current: String = tx.query_row(
            "SELECT state FROM mailbox_jobs WHERE id=?1 AND project_id=?2",
            params![job_id, project_id],
            |row| row.get(0),
        )?;
        let evidence_terminal_jump = current == "running"
            && matches!(
                mailbox_state,
                "verified" | "delta_required" | "verification_difference"
            );
        if current != mailbox_state
            && !evidence_terminal_jump
            && !valid_mailbox_transition(&current, mailbox_state)
        {
            return Err(super::ledger_rejection(
                "mailbox state transition is not allowed",
            ));
        }
        let run_changed = tx.execute(
            "UPDATE runs SET status='completed',finished_at=CURRENT_TIMESTAMP,detail=?1 WHERE id=?2 AND project_id=?3 AND job_id=?4 AND status='running'",
            params![detail, run_id, project_id, job_id],
        )?;
        if run_changed != 1 {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        let source_messages = sqlite_i64(value.source_messages)?;
        let destination_messages = sqlite_i64(value.destination_messages)?;
        let source_bytes = sqlite_i64(value.source_bytes)?;
        let destination_bytes = sqlite_i64(value.destination_bytes)?;
        let unmatched_messages = sqlite_optional_i64(value.unmatched_messages)?;
        let failed_messages = sqlite_i64(value.failed_messages)?;
        let source_folders = sqlite_i64(value.source_folders)?;
        let destination_folders = sqlite_i64(value.destination_folders)?;
        let missing_messages = sqlite_i64(value.missing_messages)?;
        let extra_messages = sqlite_i64(value.extra_messages)?;
        let modified_messages = sqlite_i64(value.modified_messages)?;
        let probable_messages = sqlite_i64(value.probable_messages)?;
        let rfc_message_id_matches = sqlite_i64(value.rfc_message_id_matches)?;
        let synthetic_identity_matches = sqlite_i64(value.synthetic_identity_matches)?;
        let verification_outcome = if successful_preflight {
            VerificationOutcome::Incomplete
        } else {
            value.verification_outcome()
        };
        let authoritative = value.authoritative && !successful_preflight;
        tx.execute("INSERT INTO evidence_history(job_id,run_id,verification_method,verification_outcome,source_messages,destination_messages,source_bytes,destination_bytes,unmatched_messages,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,probable_messages,rfc_message_id_matches,synthetic_identity_matches) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)", params![job_id, run_id, value.verification_method().as_str(), verification_outcome.as_str(), source_messages, destination_messages, source_bytes, destination_bytes, unmatched_messages, failed_messages, source_folders, destination_folders, authoritative, missing_messages, extra_messages, modified_messages, probable_messages, rfc_message_id_matches, synthetic_identity_matches])?;
        super::evidence_ops::upsert_evidence_projection(
            &tx,
            job_id,
            run_id,
            value,
            verification_outcome,
            authoritative,
        )?;
        tx.execute(
            "DELETE FROM message_mismatches WHERE job_id=?1 AND run_id=?2",
            params![job_id, run_id],
        )?;
        let mut insert = tx.prepare_cached(
            "INSERT INTO message_mismatches(id,job_id,run_id,mismatch_type,source_uid,dest_uid,source_message_id,dest_message_id,source_size_bytes,dest_size_bytes,source_date,dest_date,source_folder,destination_folder,source_uidvalidity,destination_uidvalidity,source_fingerprint,destination_fingerprint,source_folder_digest,destination_folder_digest) VALUES(?1,?2,?3,?4,?5,?6,NULL,NULL,?7,?8,?9,?10,NULL,NULL,?11,?12,?13,?14,?15,?16)",
        )?;
        // Stream rows (possibly from a durable verification stage) and validate
        // each before inserting it; any rejection rolls back the whole commit.
        mismatches.try_for_each_mismatch(&mut |mismatch| {
            if mismatch_row_is_invalid(mismatch, job_id, run_id) {
                return Err(super::ledger_rejection(
                    "a message mismatch row is out of bounds or contains control characters",
                ));
            }
            let source_size = mismatch
                .source_size_bytes
                .map(i64::try_from)
                .transpose()
                .map_err(|_| {
                    super::ledger_rejection("a message mismatch number exceeds the ledger range")
                })?;
            let destination_size = mismatch
                .dest_size_bytes
                .map(i64::try_from)
                .transpose()
                .map_err(|_| {
                    super::ledger_rejection("a message mismatch number exceeds the ledger range")
                })?;
            let source_uidvalidity = mismatch
                .source_uidvalidity
                .map(i64::try_from)
                .transpose()
                .map_err(|_| {
                    super::ledger_rejection("a message mismatch number exceeds the ledger range")
                })?;
            let destination_uidvalidity = mismatch
                .destination_uidvalidity
                .map(i64::try_from)
                .transpose()
                .map_err(|_| {
                    super::ledger_rejection("a message mismatch number exceeds the ledger range")
                })?;
            // Privacy boundary: by default, omit sensitive mailbox-derived metadata
            // (message IDs, folder names) from durable storage. Only UIDs, sizes, dates,
            // and fingerprints are retained for investigation. Operators should use the
            // verification reports for detailed evidence export, not the durable ledger.
            // This prevents accidental disclosure of folder structures and message
            // identifiers in database backups and exports. Folders are kept only
            // as project-scoped digests so differences can be grouped by folder.
            let digest = |folder: &Option<String>| {
                folder
                    .as_deref()
                    .map(|folder| super::folder_digest(project_id, folder))
            };
            insert.execute(params![
                mismatch.id,
                job_id,
                run_id,
                mismatch.mismatch_type.as_str(),
                mismatch.source_uid,
                mismatch.dest_uid,
                source_size,
                destination_size,
                mismatch.source_date,
                mismatch.dest_date,
                source_uidvalidity,
                destination_uidvalidity,
                mismatch.source_fingerprint,
                mismatch.destination_fingerprint,
                digest(&mismatch.source_folder),
                digest(&mismatch.destination_folder),
            ])?;
            Ok(())
        })?;
        drop(insert);
        tx.execute(
            "UPDATE mailbox_jobs SET state=?1,attention_reason=?2,preflight_plan=COALESCE(?3,preflight_plan),checkpoint=COALESCE(?4,checkpoint) WHERE id=?5 AND project_id=?6",
            params![mailbox_state, attention_reason, preflight_plan, checkpoint, job_id, project_id],
        )?;
        if mailbox_state == "verified" {
            super::cutover::maybe_emit_cutover_ready(&tx, project_id)?;
        }
        tx.execute("DELETE FROM active_processes WHERE run_id=?1", [run_id])?;
        tx.execute(
            "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,?2,'run_finished',?3)",
            params![
                project_id,
                run_id,
                if successful_preflight {
                    "successful preflight with engine observations"
                } else {
                    "success with verification evidence"
                }
            ],
        )?;
        tx.commit()
    }
}

/// Bounds and control-character checks for one persisted mismatch row.
fn mismatch_row_is_invalid(mismatch: &MessageMismatch, job_id: &str, run_id: &str) -> bool {
    mismatch.job_id.as_ref() != job_id
        || mismatch.run_id.as_ref() != run_id
        || mismatch.id.is_empty()
        || mismatch.id.len() > 256
        || mismatch
            .source_uid
            .as_deref()
            .is_some_and(|value| value.len() > 256)
        || mismatch
            .dest_uid
            .as_deref()
            .is_some_and(|value| value.len() > 256)
        || mismatch
            .source_folder
            .as_deref()
            .is_some_and(|value| value.len() > 4096)
        || mismatch
            .destination_folder
            .as_deref()
            .is_some_and(|value| value.len() > 4096)
        || mismatch
            .source_message_id
            .as_deref()
            .is_some_and(|value| value.len() > 4096)
        || mismatch
            .dest_message_id
            .as_deref()
            .is_some_and(|value| value.len() > 4096)
        || mismatch
            .source_date
            .as_deref()
            .is_some_and(|value| value.len() > 256)
        || mismatch
            .dest_date
            .as_deref()
            .is_some_and(|value| value.len() > 256)
        || mismatch
            .source_fingerprint
            .as_deref()
            .is_some_and(|value| value.len() > 128)
        || mismatch
            .destination_fingerprint
            .as_deref()
            .is_some_and(|value| value.len() > 128)
        || [
            mismatch.source_uid.as_deref(),
            mismatch.dest_uid.as_deref(),
            mismatch.source_folder.as_deref(),
            mismatch.destination_folder.as_deref(),
            mismatch.source_message_id.as_deref(),
            mismatch.dest_message_id.as_deref(),
            mismatch.source_date.as_deref(),
            mismatch.dest_date.as_deref(),
            mismatch.source_fingerprint.as_deref(),
            mismatch.destination_fingerprint.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|value| value.chars().any(char::is_control))
}

/// Event kind recording a batch retry and its wall-clock deadline.
pub(crate) const RETRY_SCHEDULED_EVENT: &str = "retry_scheduled";
const NOT_BEFORE_FIELD: &str = "; not_before_unix=";

/// The non-secret detail of a `retry_scheduled` event. The deadline is the
/// last field so `pending_retry_deadlines` can read it back.
pub(crate) fn retry_scheduled_detail(
    attempt: u32,
    max_retries: u32,
    failure_class: &str,
    failure_code: &str,
    not_before_unix: u64,
) -> String {
    format!(
        "retry {attempt} of {max_retries} after {failure_class}; failure_code={failure_code}{NOT_BEFORE_FIELD}{not_before_unix}"
    )
}

impl StateStore {
    /// The latest retry deadline each mailbox in `project_id` recorded, when
    /// it is later than `now_unix`. A batch interrupted during a retry wait
    /// leaves one behind, and the next run holds that mailbox until then
    /// instead of contacting the provider early.
    pub fn pending_retry_deadlines(
        &self,
        project_id: &str,
        now_unix: u64,
    ) -> rusqlite::Result<std::collections::HashMap<String, u64>> {
        let mut statement = self.connection.prepare(
            "SELECT r.job_id,e.detail FROM events e JOIN runs r ON r.id=e.run_id WHERE e.project_id=?1 AND e.kind=?2 AND r.job_id IS NOT NULL ORDER BY e.id",
        )?;
        let rows = statement.query_map(params![project_id, RETRY_SCHEDULED_EVENT], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut latest = std::collections::HashMap::new();
        for row in rows {
            let (job_id, detail) = row?;
            let Some(at) = detail
                .rsplit_once(NOT_BEFORE_FIELD)
                .and_then(|(_, at)| at.parse::<u64>().ok())
            else {
                continue;
            };
            latest.insert(job_id, at);
        }
        latest.retain(|_, at| *at > now_unix);
        Ok(latest)
    }
}

pub(crate) const VERIFICATION_CAPACITY_EVENT: &str = "verification_capacity";
const MAX_VERIFICATION_CAPACITY_DETAIL_BYTES: usize = 1_000;

/// The detail of a `verification_capacity` event: the preflight row's status
/// (`passed`, `blocked`, or `unknown`), then its explanation, bounded so a
/// long probe error cannot grow the ledger.
pub(crate) fn verification_capacity_detail(status: &str, explanation: &str) -> String {
    let mut end = explanation
        .len()
        .min(MAX_VERIFICATION_CAPACITY_DETAIL_BYTES);
    while !explanation.is_char_boundary(end) {
        end -= 1;
    }
    format!("{status}: {}", &explanation[..end])
}

impl StateStore {
    /// The latest verification capacity row each mailbox in `project_id`
    /// recorded during a batch dry run, as `(status, explanation)`.
    pub fn latest_verification_capacity(
        &self,
        project_id: &str,
    ) -> rusqlite::Result<std::collections::HashMap<String, (String, String)>> {
        let mut statement = self.connection.prepare(
            "SELECT r.job_id,e.detail FROM events e JOIN runs r ON r.id=e.run_id WHERE e.project_id=?1 AND e.kind=?2 AND r.job_id IS NOT NULL ORDER BY e.id",
        )?;
        let rows = statement
            .query_map(params![project_id, VERIFICATION_CAPACITY_EVENT], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
        let mut latest = std::collections::HashMap::new();
        for row in rows {
            let (job_id, detail) = row?;
            if let Some((status, explanation)) = detail.split_once(": ") {
                latest.insert(job_id, (status.to_owned(), explanation.to_owned()));
            }
        }
        Ok(latest)
    }
}
