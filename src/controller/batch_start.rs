//! Batch launch orchestration owned by the controller layer.

use crate::controller::{
    BatchExecutionContext, BatchLaunchRequest, BatchStartContext, BatchStartDecision,
    BatchWorkerLaunch, admit_batch_launch, launch_batch_worker_with_cancel,
};
use crate::{App, StatusSeverity};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::Instant,
};

/// A filesystem or SQLite call can outlive cancellation while the underlying
/// mount is stalled. Keep those abandoned admission threads bounded across
/// workspace replacement so retries cannot grow the process indefinitely.
const MAX_ACTIVE_BATCH_ADMISSIONS: usize = 2;
const BATCH_ADMISSION_BUSY: &str =
    "Too many batch admissions are still waiting on storage; wait for one to finish and try again.";
static ACTIVE_BATCH_ADMISSIONS: AtomicUsize = AtomicUsize::new(0);

struct BatchAdmissionSlot(&'static AtomicUsize);

impl BatchAdmissionSlot {
    fn acquire() -> Option<Self> {
        Self::acquire_in(&ACTIVE_BATCH_ADMISSIONS)
    }

    fn acquire_in(active: &'static AtomicUsize) -> Option<Self> {
        active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |running| {
                (running < MAX_ACTIVE_BATCH_ADMISSIONS).then_some(running + 1)
            })
            .ok()
            .map(|_| Self(active))
    }
}

impl Drop for BatchAdmissionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct BatchAdmissionCompletion {
    pub(crate) project_id: String,
    pub(crate) run_id: String,
    pub(crate) mode: crate::controller::BatchExecutionMode,
    pub(crate) profile: crate::Profile,
    pub(crate) job_count: usize,
    pub(crate) active_run: crate::controller::ActiveRunContext,
    pub(crate) worker: BatchWorkerLaunch,
}

struct BatchAdmissionInputs {
    path: PathBuf,
    project_id: String,
    run_id: String,
    mode: crate::controller::BatchExecutionMode,
    profile: crate::Profile,
    selection_scope: crate::controller::SelectionScope,
    retry_scope: crate::controller::BulkRetryScope,
    credential_fingerprints: std::collections::HashMap<String, String>,
    session_secrets: crate::controller::queue::SessionSecrets,
    expected_action_plan_hash: Option<String>,
    acknowledge_ambiguous_destination_case: bool,
    acknowledge_ambiguous_mailbox_identity: bool,
    batch_concurrency: usize,
    verification_workers: usize,
    launch_starts_per_second: usize,
    retry_count: usize,
    verification_state_path: Option<PathBuf>,
    diagnostic_logger: Option<Arc<crate::DiagnosticLogger>>,
}

fn spawn_batch_admission(
    inputs: BatchAdmissionInputs,
    cancel: Arc<AtomicBool>,
) -> mpsc::Receiver<Result<BatchAdmissionCompletion, String>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let Some(slot) = BatchAdmissionSlot::acquire() else {
        let _ = sender.send(Err(BATCH_ADMISSION_BUSY.into()));
        return receiver;
    };
    let worker_sender = sender.clone();
    let spawned = std::thread::Builder::new()
        .name("mailswiftsync-batch-admission".into())
        .spawn(move || {
            let _slot = slot;
            let result = (|| {
                let store = crate::core::StateStore::open_for_control(&inputs.path)
                    .map_err(|error| format!("Could not open the durable migration ledger: {error}"))?;
                let loader = crate::controller::queue::ledger_job_loader(
                    &store,
                    Some(inputs.path.clone()),
                    &inputs.project_id,
                    inputs.profile.clone(),
                    inputs.session_secrets.clone(),
                    inputs.mode.is_preflight(),
                )
                .map_err(|error| error.to_string())?;
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| since.as_secs());
                let retry_deadlines = store
                    .pending_retry_deadlines(&inputs.project_id, now_unix)
                    .map_err(|error| {
                        format!(
                            "Could not read retry deadlines from the durable migration ledger: {error}"
                        )
                    })?;
                let admission = admit_batch_launch(BatchLaunchRequest {
                    store: &store,
                    project_id: &inputs.project_id,
                    selection_scope: &inputs.selection_scope,
                    retry_scope: inputs.retry_scope,
                    mode: inputs.mode,
                    fallback_profile: &inputs.profile,
                    expected_credential_fingerprints: &inputs.credential_fingerprints,
                    session_secrets: &inputs.session_secrets,
                    expected_action_plan_hash: inputs.expected_action_plan_hash.as_deref(),
                    acknowledge_ambiguous_destination_case: inputs
                        .acknowledge_ambiguous_destination_case,
                    acknowledge_ambiguous_mailbox_identity: inputs
                        .acknowledge_ambiguous_mailbox_identity,
                    run_id: &inputs.run_id,
                    cancel: Some(&cancel),
                })?;
                let prepared = admission.prepared;
                let selected_job_ids = prepared.selected_job_ids.clone();
                let job_count = selected_job_ids.len();
                let concurrency = crate::migration_plan::effective_batch_concurrency(
                    inputs.batch_concurrency,
                );
                let worker = launch_batch_worker_with_cancel(
                    BatchExecutionContext {
                        concurrency,
                        verification_workers: crate::migration_plan::effective_batch_verification_workers(
                            inputs.verification_workers,
                            concurrency,
                        ),
                        provider_rate_ceilings: prepared.provider_rate_ceilings,
                        launch_starts_per_second: inputs.launch_starts_per_second,
                        mode: inputs.mode,
                        retry_count: inputs.retry_count,
                        job_count,
                        queue_job_ids: selected_job_ids,
                        child_run_ids: admission.active_run.batch_child_run_ids.clone(),
                        queue_checkpoints: prepared.queue_checkpoints,
                        batch_project_id: inputs.project_id.clone(),
                        batch_run_id: inputs.run_id.clone(),
                        loader,
                        retry_deadlines,
                        imapsync_executables: prepared.imapsync_executables,
                        verification_state_path: inputs.verification_state_path,
                        diagnostic_logger: inputs.diagnostic_logger,
                    },
                    Arc::clone(&cancel),
                );
                Ok(BatchAdmissionCompletion {
                    project_id: inputs.project_id,
                    run_id: inputs.run_id,
                    mode: inputs.mode,
                    profile: inputs.profile,
                    job_count,
                    active_run: admission.active_run,
                    worker,
                })
            })();
            let _ = worker_sender.send(result);
        });
    if let Err(error) = spawned {
        let _ = sender.send(Err(format!(
            "Could not start batch admission worker: {error}"
        )));
    }
    receiver
}

impl App {
    /// Stop a batch that was admitted by a workspace which is being replaced.
    /// The worker checks this token between durable reads and immediately
    /// before committing run rows.
    pub(crate) fn cancel_pending_batch_admission(&self) {
        if let Some(cancel) = &self.batch_admission_cancel {
            cancel.cancel();
        }
    }

    /// Admit and start a batch after the UI has selected an execution mode.
    /// Rendering remains in `ui/batch.rs`; durable admission and worker
    /// ownership remain in the controller layer.
    pub(crate) fn start_bulk(&mut self) {
        if self.batch_admission_receiver.is_some() || self.receiver.is_some() {
            return;
        }
        let mode = self.bulk_mode;
        let live = mode.is_live();
        match crate::controller::batch_start_decision(BatchStartContext {
            mode,
            durable_view_stale: self.ui_snapshot.is_stale(),
            profile_available: self.profile_available,
            read_only_project: self.workspace_read_only,
            process_review_required: self.process_review_required,
            has_jobs: !self.queue.is_empty(),
            live_confirmed: self.bulk_live_confirmed,
            persistence_available: self.persistence_available,
        }) {
            BatchStartDecision::Block(block) => {
                self.bulk_message = self.language.text(block.message()).into();
                return;
            }
            BatchStartDecision::ConfirmLive => {
                self.refresh_ui_snapshot_now();
                self.bulk_live_confirm_open = true;
                self.bulk_live_confirm_focus_requested = false;
                self.bulk_confirmation_summary = None;
                return;
            }
            BatchStartDecision::Proceed => {}
        }
        if live {
            self.bulk_live_confirmed = false;
        }
        let Some(project_id) = self.queue.project_id().map(str::to_owned) else {
            self.bulk_message = self
                .language
                .text("Import a mailbox file before running a batch.")
                .into();
            return;
        };
        self.durability_error = false;
        self.durability_recovery_pending = false;
        self.pending_batch_evidence.clear();
        self.pending_batch_mismatches.clear();
        self.pending_batch_checkpoints.clear();
        // A selected wave launches only inside its maintenance window.
        if live
            && let Some(wave) = self.selected_wave()
            && let Some(window) = wave.settings.maintenance_window.as_deref()
            && crate::maintenance_window::MaintenanceWindow::parse(window)
                .is_ok_and(|window| !window.contains_now())
        {
            self.bulk_message = self
                .language
                .message("ui.wave-outside-window")
                .replace("{wave}", &wave.settings.name)
                .replace("{window}", window);
            return;
        }
        let batch_profile = self.effective_batch_profile();
        let Some(path) = self
            .state_path
            .clone()
            .filter(|_| self.persistence_available)
        else {
            self.bulk_message = "Durable workspace storage is required for batch admission.".into();
            return;
        };
        let run_id = uuid::Uuid::new_v4().to_string();
        let inputs = BatchAdmissionInputs {
            path,
            project_id,
            run_id,
            mode,
            profile: batch_profile.clone(),
            selection_scope: self.bulk_selection_scope(),
            retry_scope: self.bulk_retry_scope,
            credential_fingerprints: self.queue.preflight_credentials.clone(),
            session_secrets: self.queue.session_secrets.clone(),
            expected_action_plan_hash: self
                .bulk_confirmation_summary
                .as_ref()
                .map(|plan| plan.identity_hash.clone()),
            acknowledge_ambiguous_destination_case: self.bulk_destination_case_acknowledged,
            acknowledge_ambiguous_mailbox_identity: self.bulk_mailbox_identity_acknowledged,
            batch_concurrency: batch_profile.batch_concurrency,
            verification_workers: batch_profile.batch_verification_workers,
            launch_starts_per_second:
                crate::migration_plan::effective_batch_process_starts_per_second(
                    self.form.profile.batch_process_starts_per_second,
                ),
            retry_count: self.form.profile.batch_retry_count.min(3),
            verification_state_path: self.state_path.clone(),
            diagnostic_logger: self.diagnostic_logger.clone(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.batch_admission_cancel =
            Some(crate::ui::BatchAdmissionCancel::new(Arc::clone(&cancel)));
        self.batch_admission_receiver = Some(spawn_batch_admission(inputs, cancel));
        self.bulk_message = self
            .language
            .text("Preparing batch admission in the background…")
            .into();
    }

    pub(crate) fn complete_batch_admission(
        &mut self,
        result: Result<BatchAdmissionCompletion, String>,
    ) {
        self.batch_admission_receiver = None;
        let completion = match result {
            Ok(completion) => {
                if let Some(mut cancel) = self.batch_admission_cancel.take() {
                    cancel.disarm();
                }
                completion
            }
            Err(error) => {
                self.batch_admission_cancel = None;
                self.bulk_message = error;
                return;
            }
        };
        self.selected_project_id = Some(completion.project_id.clone());
        self.bulk_live_run = completion.mode.is_live();
        self.run_id = Some(completion.run_id);
        self.locked_profile = Some(completion.profile);
        self.active_run = Some(completion.active_run);
        if let Some(run) = self.active_run.as_mut() {
            run.verification_state_path = self.state_path.clone();
        }
        self.mark_bulk_jobs_changed();
        self.cancel_requested = Some(completion.worker.cancel.clone());
        self.receiver = Some(completion.worker.receiver);
        self.run_started_at = Some(Instant::now());
        self.run_telemetry
            .reset(Instant::now(), completion.job_count);
        self.set_status(
            format!(
                "{}: {} jobs",
                if completion.mode.is_live() {
                    "Batch migration"
                } else {
                    "Batch validation"
                },
                completion.job_count
            ),
            StatusSeverity::Info,
        );
        self.output.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{BatchAdmissionSlot, MAX_ACTIVE_BATCH_ADMISSIONS};
    use crate::controller::BatchExecutionMode;
    use crate::controller::batch::BatchStartBlock;
    use rusqlite::OptionalExtension;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestApp {
        app: crate::App,
        directory: PathBuf,
    }

    impl Drop for TestApp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    /// An App on a durable ledger in a fresh owner-only directory, with
    /// `rows` imported mailboxes all selected.
    fn app_with_rows(rows: usize) -> TestApp {
        use crate::bulk_import::{BulkImportResult, BulkJob};
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-batch-start-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let mut app = crate::App::from_state_path(Some(&directory.join("state.db")));
        if rows > 0 {
            let jobs = (0..rows)
                .map(|index| {
                    let mut form = app.form.clone_without_credentials();
                    form.profile.source_host = "source.example".into();
                    form.profile.destination_host = "destination.example".into();
                    form.profile.source_user = format!("user{index}@source.example");
                    form.profile.destination_user = format!("user{index}@destination.example");
                    form.source_password = String::from("source-secret").into();
                    form.destination_password = String::from("destination-secret").into();
                    BulkJob::from_form(format!("Mailbox {index}"), form, "imported".into())
                })
                .collect::<Vec<_>>();
            app.apply_bulk_import_result(Ok(BulkImportResult::Jobs(jobs)));
            app.select_all_bulk_rows();
        }
        TestApp { app, directory }
    }

    fn finish_admission(app: &mut crate::App) {
        let receiver = app
            .batch_admission_receiver
            .take()
            .expect("batch admission worker was started");
        let result = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("batch admission worker returned");
        app.complete_batch_admission(result);
    }

    #[test]
    fn blocked_start_reports_the_block_and_launches_nothing() {
        let mut test = app_with_rows(0);
        let app = &mut test.app;
        app.bulk_mode = BatchExecutionMode::Preflight;
        app.start_bulk();
        assert_eq!(app.bulk_message, BatchStartBlock::NoJobs.message());
        assert!(app.receiver.is_none() && app.run_id.is_none());
    }

    #[test]
    fn dropping_an_app_cancels_pending_batch_admission() {
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut test = app_with_rows(0);
        test.app.batch_admission_cancel = Some(crate::ui::BatchAdmissionCancel::new(
            std::sync::Arc::clone(&cancelled),
        ));

        drop(test);

        assert!(cancelled.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn completed_admission_hands_off_its_cancellation_token() {
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut guard = crate::ui::BatchAdmissionCancel::new(std::sync::Arc::clone(&cancelled));

        guard.disarm();
        drop(guard);

        assert!(!cancelled.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn abandoned_batch_admissions_cannot_exceed_the_process_limit() {
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        let held = (0..MAX_ACTIVE_BATCH_ADMISSIONS)
            .map(|_| BatchAdmissionSlot::acquire_in(&ACTIVE).expect("an admission slot"))
            .collect::<Vec<_>>();
        assert!(BatchAdmissionSlot::acquire_in(&ACTIVE).is_none());
        drop(held);
        assert_eq!(ACTIVE.load(Ordering::Acquire), 0);
    }

    #[test]
    fn unconfirmed_live_start_opens_the_confirmation_instead_of_launching() {
        let mut test = app_with_rows(1);
        let app = &mut test.app;
        app.bulk_mode = BatchExecutionMode::Live;
        app.bulk_live_confirmed = false;
        app.start_bulk();
        assert!(app.bulk_live_confirm_open);
        assert!(app.bulk_confirmation_summary.is_none());
        assert!(app.receiver.is_none() && app.run_id.is_none());
    }

    #[test]
    fn live_wave_outside_its_maintenance_window_is_refused() {
        let mut test = app_with_rows(2);
        let app = &mut test.app;
        // Every day except today and tomorrow, so a midnight rollover during
        // the test cannot move "now" into the window.
        let today = jiff::ZonedDateTime::now().weekday();
        let days = [
            jiff::civil::Weekday::Monday,
            jiff::civil::Weekday::Tuesday,
            jiff::civil::Weekday::Wednesday,
            jiff::civil::Weekday::Thursday,
            jiff::civil::Weekday::Friday,
            jiff::civil::Weekday::Saturday,
            jiff::civil::Weekday::Sunday,
        ]
        .into_iter()
        .filter(|day| *day != today && *day != today.next())
        .map(|day| format!("{day:?}"))
        .collect::<Vec<_>>()
        .join(",");
        let window = format!("00:00-00:00@{days}");
        assert!(crate::maintenance_window::MaintenanceWindow::parse(&window).is_ok());
        app.bulk_all_selected = false;
        let project_id = app.queue.project_id().unwrap().to_owned();
        let mut members = std::collections::HashSet::new();
        app.store
            .queue_durable_scan(&project_id, |row| {
                members.insert(row.id);
            })
            .unwrap();
        app.bulk_selected_ids = members;
        let wave = crate::core::Wave {
            id: "wave".into(),
            position: 1,
            settings: crate::core::WaveSettings {
                name: "Night shift".into(),
                scheduled_at: None,
                maintenance_window: Some(window.clone()),
                concurrency: None,
            },
            approved_by: None,
            approved_at: None,
        };
        app.bulk_wave = Some((wave, app.bulk_selected_ids.clone()));
        assert!(app.selected_wave().is_some());
        app.bulk_mode = BatchExecutionMode::Live;
        app.bulk_live_confirmed = true;
        app.start_bulk();
        assert!(
            app.bulk_message.contains("Night shift"),
            "{}",
            app.bulk_message
        );
        assert!(app.bulk_message.contains(&window), "{}", app.bulk_message);
        assert!(
            !app.bulk_live_confirmed,
            "a confirmation is spent by one attempt"
        );
        assert!(app.receiver.is_none() && app.run_id.is_none());
    }

    #[test]
    fn live_start_without_a_preflighted_plan_fails_admission_closed() {
        let mut test = app_with_rows(1);
        let app = &mut test.app;
        app.bulk_mode = BatchExecutionMode::Live;
        app.bulk_live_confirmed = true;
        app.start_bulk();
        assert!(app.batch_admission_receiver.is_some());
        assert!(
            app.run_id.is_none(),
            "UI must not claim admission synchronously"
        );
        finish_admission(app);
        assert!(!app.bulk_message.is_empty());
        assert!(!app.bulk_live_confirmed);
        assert!(app.receiver.is_none() && app.run_id.is_none() && app.active_run.is_none());
    }

    #[test]
    fn retry_deadline_read_failure_does_not_commit_batch_admission() {
        let mut test = app_with_rows(1);
        let app = &mut test.app;
        app.bulk_mode = BatchExecutionMode::Preflight;
        let project_id = app.queue.project_id().unwrap().to_owned();
        let connection = rusqlite::Connection::open(
            app.state_path
                .as_ref()
                .expect("test app has a durable ledger"),
        )
        .unwrap();
        let job_id: String = connection
            .query_row(
                "SELECT id FROM mailbox_jobs WHERE project_id=?1 LIMIT 1",
                [&project_id],
                |row| row.get(0),
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO runs(id, project_id, job_id, engine, status) VALUES ('retry-read-fault-run', ?1, ?2, 'imapsync', 'completed')",
                [&project_id, &job_id],
            )
            .unwrap();
        // SQLite permits a blob in a TEXT column. Reading it as a Rust String
        // makes pending_retry_deadlines fail while normal ledger writes remain
        // usable, matching the failure that must be handled before admission.
        connection
            .execute(
                "INSERT INTO events(project_id, run_id, kind, detail) VALUES (?1, 'retry-read-fault-run', 'retry_scheduled', x'80')",
                [&project_id],
            )
            .unwrap();
        let project_phase_before = app
            .store
            .project(&project_id)
            .unwrap()
            .expect("test project exists")
            .phase;
        let cutover_stage_before: Option<String> = connection
            .query_row(
                "SELECT stage FROM cutover_workflows WHERE project_id=?1",
                [&project_id],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        let active_runs_before: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM runs WHERE project_id=?1 AND status IN ('queued','running')",
                [&project_id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(app.store.pending_retry_deadlines(&project_id, 0).is_err());

        app.start_bulk();

        assert!(app.batch_admission_receiver.is_some());
        assert!(app.run_id.is_none());
        finish_admission(app);

        assert!(app.bulk_message.contains("Could not read retry deadlines"));
        assert!(app.receiver.is_none());
        assert!(app.run_id.is_none());
        assert!(app.active_run.is_none());
        let durable_runs: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM runs WHERE project_id=?1",
                [&project_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            durable_runs, 1,
            "failed preparation must not create additional runs"
        );
        assert_eq!(
            app.store
                .project(&project_id)
                .unwrap()
                .expect("test project remains")
                .phase,
            project_phase_before,
            "failed preparation must not change the cutover phase"
        );
        let cutover_stage_after: Option<String> = connection
            .query_row(
                "SELECT stage FROM cutover_workflows WHERE project_id=?1",
                [&project_id],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(cutover_stage_after, cutover_stage_before);
        let active_runs_after: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM runs WHERE project_id=?1 AND status IN ('queued','running')",
                [&project_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            active_runs_after, active_runs_before,
            "failed preparation must not create destination locks through queued or running runs"
        );
    }
}
