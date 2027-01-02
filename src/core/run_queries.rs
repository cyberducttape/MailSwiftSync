use super::*;

impl StateStore {
    #[cfg(test)]
    pub fn run_status(&self, run_id: &str) -> rusqlite::Result<Option<String>> {
        self.connection
            .query_row("SELECT status FROM runs WHERE id=?1", [run_id], |row| {
                row.get(0)
            })
            .optional()
    }
    pub fn latest_run(&self, job_id: &str) -> rusqlite::Result<Option<RunSummary>> {
        self.connection
            .query_row(
                "SELECT id,job_id,parent_run_id,engine,phase_at_start,plan_snapshot,status,started_at,finished_at,detail,failure_code FROM runs WHERE job_id=?1 ORDER BY started_at DESC, rowid DESC LIMIT 1",
                [job_id],
                |row| {
                    Ok(RunSummary {
                        id: row.get(0)?,
                        job_id: row.get(1)?,
                        parent_run_id: row.get(2)?,
                        engine: row.get(3)?,
                        phase_at_start: row.get(4)?,
                        plan_snapshot: row.get(5)?,
                        status: row.get(6)?,
                        started_at: row.get(7)?,
                        finished_at: row.get(8)?,
                        detail: row.get(9)?,
                        failure_code: row.get(10)?,
                    })
                },
            )
            .optional()
    }

    /// Return the most recent completed transfer run accepted by
    /// `is_baseline`, excluding audit-only verification runs. Reverification
    /// evidence must be anchored to a transfer baseline rather than whichever
    /// history row happens to be newest; the caller rejects baselines it can
    /// only judge from the plan snapshot, such as dry-run preflights, which
    /// also finish as `completed`.
    pub fn latest_completed_transfer_run(
        &self,
        job_id: &str,
        mut is_baseline: impl FnMut(&RunSummary) -> bool,
    ) -> rusqlite::Result<Option<RunSummary>> {
        let mut statement = self.connection.prepare(
            "SELECT id,job_id,parent_run_id,engine,phase_at_start,plan_snapshot,status,started_at,finished_at,detail,failure_code FROM runs WHERE job_id=?1 AND status='completed' AND engine <> 'imap-verification' ORDER BY finished_at DESC, rowid DESC",
        )?;
        let mut rows = statement.query([job_id])?;
        while let Some(row) = rows.next()? {
            let run = RunSummary {
                id: row.get(0)?,
                job_id: row.get(1)?,
                parent_run_id: row.get(2)?,
                engine: row.get(3)?,
                phase_at_start: row.get(4)?,
                plan_snapshot: row.get(5)?,
                status: row.get(6)?,
                started_at: row.get(7)?,
                finished_at: row.get(8)?,
                detail: row.get(9)?,
                failure_code: row.get(10)?,
            };
            if is_baseline(&run) {
                return Ok(Some(run));
            }
        }
        Ok(None)
    }

    /// Load one explicitly selected completed transfer run for a mailbox.
    /// Verification-only runs and runs from another mailbox cannot be used as
    /// transfer baselines.
    pub fn completed_transfer_run(
        &self,
        job_id: &str,
        run_id: &str,
    ) -> rusqlite::Result<Option<RunSummary>> {
        self.connection
            .query_row(
                "SELECT id,job_id,parent_run_id,engine,phase_at_start,plan_snapshot,status,started_at,finished_at,detail,failure_code FROM runs WHERE id=?1 AND job_id=?2 AND status='completed' AND engine <> 'imap-verification'",
                params![run_id, job_id],
                |row| {
                    Ok(RunSummary {
                        id: row.get(0)?,
                        job_id: row.get(1)?,
                        parent_run_id: row.get(2)?,
                        engine: row.get(3)?,
                        phase_at_start: row.get(4)?,
                        plan_snapshot: row.get(5)?,
                        status: row.get(6)?,
                        started_at: row.get(7)?,
                        finished_at: row.get(8)?,
                        detail: row.get(9)?,
                        failure_code: row.get(10)?,
                    })
                },
            )
            .optional()
    }

    /// When a completed verification-only run of this mailbox against this
    /// transfer finished, if the ledger holds it together with its evidence.
    pub fn completed_verification_run_time(
        &self,
        project_id: &str,
        job_id: &str,
        run_id: &str,
        transfer_run_id: &str,
    ) -> rusqlite::Result<Option<String>> {
        self.connection
            .query_row(
                "SELECT r.finished_at FROM runs r WHERE r.id=?1 AND r.project_id=?2 AND r.job_id=?3 AND r.parent_run_id=?4 AND r.status='completed' AND r.engine='imap-verification' AND r.finished_at IS NOT NULL AND EXISTS(SELECT 1 FROM evidence_history e WHERE e.run_id=r.id AND e.job_id=r.job_id)",
                params![run_id, project_id, job_id, transfer_run_id],
                |row| row.get(0),
            )
            .optional()
    }

    #[cfg(test)]
    pub fn run(&self, run_id: &str) -> rusqlite::Result<Option<RunSummary>> {
        self.connection
            .query_row(
                "SELECT id,job_id,parent_run_id,engine,phase_at_start,plan_snapshot,status,started_at,finished_at,detail,failure_code FROM runs WHERE id=?1",
                [run_id],
                |row| {
                    Ok(RunSummary {
                        id: row.get(0)?,
                        job_id: row.get(1)?,
                        parent_run_id: row.get(2)?,
                        engine: row.get(3)?,
                        phase_at_start: row.get(4)?,
                        plan_snapshot: row.get(5)?,
                        status: row.get(6)?,
                        started_at: row.get(7)?,
                        finished_at: row.get(8)?,
                        detail: row.get(9)?,
                        failure_code: row.get(10)?,
                    })
                },
            )
            .optional()
    }
    #[cfg(test)]
    pub fn recent_runs(&self, project_id: &str, limit: u32) -> rusqlite::Result<Vec<RunSummary>> {
        let mut statement = self.connection.prepare(
            "SELECT id,job_id,parent_run_id,engine,phase_at_start,plan_snapshot,status,started_at,finished_at,detail,failure_code FROM runs WHERE project_id=?1 ORDER BY started_at DESC, rowid DESC LIMIT ?2",
        )?;
        statement
            .query_map(params![project_id, limit], |row| {
                Ok(RunSummary {
                    id: row.get(0)?,
                    job_id: row.get(1)?,
                    parent_run_id: row.get(2)?,
                    engine: row.get(3)?,
                    phase_at_start: row.get(4)?,
                    plan_snapshot: row.get(5)?,
                    status: row.get(6)?,
                    started_at: row.get(7)?,
                    finished_at: row.get(8)?,
                    detail: row.get(9)?,
                    failure_code: row.get(10)?,
                })
            })?
            .collect()
    }
}
