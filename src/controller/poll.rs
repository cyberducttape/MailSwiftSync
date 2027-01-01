use crate::*;

pub(crate) const WORKER_STOPPED_UNEXPECTEDLY: &str =
    "worker terminated unexpectedly before returning a result";

/// Outcome of draining one single-result background channel.
pub(crate) enum WorkerPoll<T> {
    Pending,
    Ready(T),
    /// The worker dropped its sender (exit or panic) without a result.
    Stopped,
}

/// Drain a single-result worker channel. Both a result and a disconnected
/// sender clear the slot, so a crashed worker can never leave its receiver
/// behind to make `background_work_pending` and the start/import guards
/// believe the operation is still running.
pub(crate) fn poll_worker<T>(slot: &mut Option<Receiver<T>>) -> WorkerPoll<T> {
    let Some(receiver) = slot.as_ref() else {
        return WorkerPoll::Pending;
    };
    match receiver.try_recv() {
        Ok(value) => {
            *slot = None;
            WorkerPoll::Ready(value)
        }
        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
            *slot = None;
            WorkerPoll::Stopped
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => WorkerPoll::Pending,
    }
}

impl App {
    pub(crate) fn poll(&mut self) {
        let mut latest_oauth_cleanup_notice = None;
        while let Ok(failure) = self.oauth_cleanup_receiver.try_recv() {
            self.oauth_cleanup_activity
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            if let Some(credential_id) = failure.credential_id.as_ref() {
                if failure.resolved {
                    self.oauth_cleanup_review_ids
                        .retain(|pending| pending != credential_id);
                } else if !self
                    .oauth_cleanup_review_ids
                    .iter()
                    .any(|pending| pending == credential_id)
                {
                    self.oauth_cleanup_review_ids.push(credential_id.clone());
                }
            }
            let prefix = if failure.severity == crate::StatusSeverity::Success {
                "INFO"
            } else {
                "WARNING"
            };
            push_visible_output(&mut self.output, format!("{prefix}: {}", failure.detail));
            latest_oauth_cleanup_notice = Some((failure.detail, failure.severity));
        }
        if let Some((detail, severity)) = latest_oauth_cleanup_notice {
            self.set_status(detail, severity);
        }
        self.poll_folder_opening();
        let queue_request = self.queue_read_request();
        let queue_filter_was_current = self.queue.current_filter_matches(
            &self.bulk_search,
            &self.bulk_state_filter,
            self.bulk_selection_is_empty(),
        );
        let selection_was_dirty = self.bulk_selection_view_dirty;
        let queue_read_poll = self
            .queue_read_worker
            .as_mut()
            .map(|worker| worker.poll(&mut self.queue, &queue_request));
        match queue_read_poll {
            Some(crate::ui::queue_read_worker::QueueReadPoll::Applied) => {
                self.queue_read_error = None;
                if selection_was_dirty || !queue_filter_was_current {
                    self.bulk_selection_view_dirty = true;
                    if let Some(error) = self.queue.selection_projection_error().map(str::to_owned)
                    {
                        self.keep_stale_bulk_selection(error);
                    } else {
                        self.refresh_bulk_selection_view();
                    }
                }
            }
            Some(crate::ui::queue_read_worker::QueueReadPoll::Failed(error)) => {
                self.queue_read_error = Some(error.clone());
                if self.bulk_selection_view_dirty {
                    self.keep_stale_bulk_selection(error);
                }
            }
            Some(crate::ui::queue_read_worker::QueueReadPoll::Idle) | None => {}
        }
        // Exact callers (probe results, assessment, admission) recompute the
        // fingerprint themselves; this per-frame check only expires stale
        // observations promptly, so it need not hash files on every repaint.
        let staleness_check_due = self
            .capability_staleness_checked_at
            .is_none_or(|checked| checked.elapsed() >= std::time::Duration::from_secs(1));
        if staleness_check_due {
            self.capability_staleness_checked_at = Some(std::time::Instant::now());
        }
        if staleness_check_due && self.invalidate_stale_capability_observation() {
            self.set_status(
                "Readiness observations expired because the migration plan changed; run discovery again.",
                StatusSeverity::Warning,
            );
        }
        match poll_worker(&mut self.batch_admission_receiver) {
            WorkerPoll::Ready(result) => self.complete_batch_admission(result),
            WorkerPoll::Stopped => {
                self.batch_admission_receiver = None;
                self.batch_admission_cancel = None;
                self.bulk_message = format!(
                    "Batch admission {WORKER_STOPPED_UNEXPECTEDLY}; no execution worker was started."
                );
                self.set_status(
                    format!("Batch admission {WORKER_STOPPED_UNEXPECTEDLY}."),
                    StatusSeverity::Error,
                );
            }
            WorkerPoll::Pending => {}
        }
        match poll_worker(&mut self.bulk_import_receiver) {
            WorkerPoll::Ready(result) => self.apply_bulk_import_result(result),
            WorkerPoll::Stopped => {
                self.capability_probe_cancel = None;
                self.apply_bulk_import_result(Err(format!(
                    "Mailbox import {WORKER_STOPPED_UNEXPECTEDLY}; no rows were imported."
                )));
                self.set_status(
                    format!("Mailbox import {WORKER_STOPPED_UNEXPECTEDLY}."),
                    StatusSeverity::Error,
                );
            }
            WorkerPoll::Pending => {}
        }
        if let Some(receiver) = &self.manual_oauth_refresh_receiver {
            match receiver.try_recv() {
                Ok(result) => {
                    self.manual_oauth_refresh_receiver = None;
                    self.complete_manual_oauth_refresh(result);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.manual_oauth_refresh_receiver = None;
                    self.set_status(
                        "OAuth refresh worker stopped before returning a result.",
                        StatusSeverity::Error,
                    );
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        match poll_worker(&mut self.report_export_receiver) {
            WorkerPoll::Ready((artifact, result)) => self.report_export_result(artifact, result),
            WorkerPoll::Stopped => self.set_status(
                format!("Report export {WORKER_STOPPED_UNEXPECTEDLY}."),
                StatusSeverity::Error,
            ),
            WorkerPoll::Pending => {}
        }
        match poll_worker(&mut self.profile_save_receiver) {
            WorkerPoll::Ready(Ok(result)) => {
                if let Some(worker) = self.profile_save_worker.take() {
                    let _ = worker.join();
                }
                self.profile_available = true;
                self.profile_revision = Some(result.profile_revision.clone());
                let backup_note = result.repair_backup.as_ref().map(|path| {
                    self.language
                        .message("ui.profile-repair-backup-note")
                        .replace("{}", &path.display().to_string())
                });
                match self.clear_saved_oauth_cleanup_records(&result.attached_ids) {
                    Ok(()) => self.set_status(
                        backup_note.unwrap_or_else(|| {
                            self.language
                                .message("ui.profile-saved-without-credential-material")
                                .to_owned()
                        }),
                        StatusSeverity::Success,
                    ),
                    Err(error) => self.set_status(
                        format!(
                            "{}: {error}{}",
                            self.language
                                .message("ui.profile-saved-cleanup-not-cleared"),
                            backup_note
                                .map(|note| format!(" {note}"))
                                .unwrap_or_default()
                        ),
                        StatusSeverity::Warning,
                    ),
                }
            }
            WorkerPoll::Ready(Err(error)) => {
                if let Some(worker) = self.profile_save_worker.take() {
                    let _ = worker.join();
                }
                self.set_status(
                    format!(
                        "{}: {error}",
                        self.language.message("ui.could-not-save-profile")
                    ),
                    StatusSeverity::Error,
                );
            }
            WorkerPoll::Stopped => {
                if let Some(worker) = self.profile_save_worker.take() {
                    let _ = worker.join();
                }
                self.set_status(
                    format!("Profile save {WORKER_STOPPED_UNEXPECTEDLY}."),
                    StatusSeverity::Error,
                );
            }
            WorkerPoll::Pending => {}
        }
        match poll_worker(&mut self.folder_role_receiver) {
            WorkerPoll::Ready(result) => self.complete_special_folder_probe(result),
            WorkerPoll::Stopped => {
                self.folder_role_error =
                    Some(format!("Folder role reader {WORKER_STOPPED_UNEXPECTEDLY}."));
            }
            WorkerPoll::Pending => {}
        }
        self.poll_engine_setup();
        for index in 0..2 {
            match poll_worker(&mut self.autoconfig_receivers[index]) {
                WorkerPoll::Ready((request_id, source, domain, result)) => {
                    self.complete_autoconfig_lookup(&request_id, source, &domain, result);
                }
                WorkerPoll::Stopped => {
                    self.autoconfig_requests[index] = None;
                    self.set_status(
                        format!("Mail settings lookup {WORKER_STOPPED_UNEXPECTEDLY}."),
                        StatusSeverity::Error,
                    );
                }
                WorkerPoll::Pending => {}
            }
        }
        match poll_worker(&mut self.keyring_operation_receiver) {
            WorkerPoll::Ready(result) => self.complete_keyring_operation(result),
            WorkerPoll::Stopped => self.set_status(
                format!("OS keyring {WORKER_STOPPED_UNEXPECTEDLY}."),
                StatusSeverity::Error,
            ),
            WorkerPoll::Pending => {}
        }
        loop {
            let message = self
                .oauth_authorization_receiver
                .as_ref()
                .map(Receiver::try_recv);
            match message {
                Some(Ok(crate::ui::OAuthAuthorizationMessage::Progress(stage))) => {
                    self.oauth_authorization_stage = Some(stage);
                }
                Some(Ok(crate::ui::OAuthAuthorizationMessage::Finished(result))) => {
                    let cancelled = self
                        .oauth_authorization_cancel
                        .as_ref()
                        .is_some_and(|token| token.load(std::sync::atomic::Ordering::Acquire));
                    self.oauth_authorization_receiver = None;
                    self.oauth_authorization_cancel = None;
                    self.oauth_authorization_stage = None;
                    let mut result = result;
                    result.cancelled |= cancelled;
                    self.complete_oauth_authorization(result);
                    break;
                }
                Some(Ok(crate::ui::OAuthAuthorizationMessage::Persisted(persisted))) => {
                    self.oauth_authorization_receiver = None;
                    self.oauth_authorization_cancel = None;
                    self.oauth_authorization_stage = None;
                    self.complete_oauth_persistence(persisted);
                    break;
                }
                Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                    self.oauth_authorization_receiver = None;
                    self.oauth_authorization_cancel = None;
                    self.oauth_authorization_stage = None;
                    let current = self
                        .oauth_authorization_active_request
                        .as_ref()
                        .is_some_and(|(_, source, marker)| {
                            marker == &self.current_oauth_marker(*source)
                        });
                    self.oauth_authorization_active_request = None;
                    if current {
                        self.set_status(
                            self.language.message(
                                "ui.oauth-authorization-worker-stopped-before-returning-a-result",
                            ),
                            StatusSeverity::Error,
                        );
                    }
                    break;
                }
                Some(Err(std::sync::mpsc::TryRecvError::Empty)) | None => break,
            }
        }
        let start_credentials_result = match poll_worker(&mut self.start_credentials_receiver) {
            WorkerPoll::Ready(result) => Some(result),
            WorkerPoll::Stopped => Some(Err(format!(
                "Credential loading {WORKER_STOPPED_UNEXPECTEDLY}; migration was not started."
            ))),
            WorkerPoll::Pending => None,
        };
        if let Some(result) = start_credentials_result {
            let probed_plan = self.start_credentials_plan.take();
            let current_plan = self.start_credentials_plan_marker();
            match result {
                Ok(form) if probed_plan.as_deref() == Some(current_plan.as_str()) => {
                    self.form = form;
                    self.credentials_ready_for_start = true;
                    self.start();
                }
                Ok(_) => {
                    self.credentials_ready_for_start = false;
                    self.abandon_live_confirmation();
                    self.set_status(
                        "The migration plan changed while credentials were loading; review it and start again.",
                        StatusSeverity::Warning,
                    );
                }
                Err(error) => {
                    self.credentials_ready_for_start = false;
                    self.abandon_live_confirmation();
                    self.set_status(error, StatusSeverity::Error);
                }
            }
        }
        let live_auth_result = match poll_worker(&mut self.live_auth_receiver) {
            WorkerPoll::Ready(result) => Some(result),
            WorkerPoll::Stopped => Some(Err(format!(
                "live authentication {WORKER_STOPPED_UNEXPECTEDLY}"
            ))),
            WorkerPoll::Pending => None,
        };
        if let Some(result) = live_auth_result {
            match result {
                Ok(proof) => {
                    self.live_auth_proof = Some(proof);
                    self.set_status(
                        "Fresh IMAPS authentication passed; continuing live admission…",
                        StatusSeverity::Success,
                    );
                    self.start();
                }
                Err(error) => {
                    self.live_auth_proof = None;
                    self.abandon_live_confirmation();
                    self.set_status(
                        format!("Live authentication failed; migration was not started: {error}"),
                        StatusSeverity::Error,
                    );
                }
            }
        }
        let capability_result = match poll_worker(&mut self.capability_receiver) {
            WorkerPoll::Ready(result) => Some(result),
            WorkerPoll::Stopped => {
                self.capability_probe_request_id = None;
                self.capability_probe_fingerprint = None;
                self.capability_probe_credential_fingerprint = None;
                self.account_check_pending = None;
                self.set_status(
                    format!(
                        "Testing the accounts failed: capability {WORKER_STOPPED_UNEXPECTEDLY}"
                    ),
                    StatusSeverity::Error,
                );
                None
            }
            WorkerPoll::Pending => None,
        };
        if let Some(result) = capability_result {
            let was_cancelled = self
                .capability_probe_cancel
                .take()
                .is_some_and(|token| token.load(std::sync::atomic::Ordering::Acquire));
            let current_fingerprint = plan_fingerprint_digest(&self.form.plan_fingerprint());
            let current_credential_fingerprint = self.account_test_credential_fingerprint();
            let matches = self
                .capability_probe_request_id
                .as_deref()
                .zip(self.capability_probe_fingerprint.as_deref())
                .zip(self.capability_probe_credential_fingerprint.as_deref())
                .is_some_and(|((request_id, fingerprint), credentials)| {
                    !was_cancelled
                        && capability_probe_result_matches(
                            &result,
                            request_id,
                            fingerprint,
                            &current_fingerprint,
                        )
                        && credentials == current_credential_fingerprint
                });
            self.capability_probe_request_id = None;
            self.capability_probe_fingerprint = None;
            let tested_credential_fingerprint = self.capability_probe_credential_fingerprint.take();
            if !matches {
                self.account_check_pending = None;
            }
            if was_cancelled {
                self.set_status("Account test cancelled.", StatusSeverity::Info);
            }
            if matches {
                if let Some([source_key, destination_key]) = self.account_check_pending.take() {
                    for (source, outcome, identity) in [
                        (true, &result.source, source_key),
                        (false, &result.destination, destination_key),
                    ] {
                        match outcome {
                            Ok(_) => self.record_account_check(source, &identity, true),
                            Err(error)
                                if error.classification
                                    == crate::controller::failure::FailureClass::Authentication =>
                            {
                                self.record_account_check(source, &identity, false)
                            }
                            Err(_) => {}
                        }
                    }
                }
                let both_succeeded = result.source.is_ok() && result.destination.is_ok();
                if both_succeeded {
                    self.source_capabilities = result.source.ok();
                    self.destination_capabilities = result.destination.ok();
                    self.capability_observation_fingerprint = Some(result.plan_fingerprint);
                    self.capability_observation_credential_fingerprint =
                        tested_credential_fingerprint;
                    self.set_status(
                        "Both accounts signed in and their folders were listed.",
                        StatusSeverity::Success,
                    );
                } else {
                    let mut details = Vec::new();
                    for (source, outcome) in [(true, &result.source), (false, &result.destination)]
                    {
                        let Err(error) = outcome else { continue };
                        let side = if source {
                            "Source account"
                        } else {
                            "Destination account"
                        };
                        let detail = format!("{side}: {}", error.detail);
                        let detail = self
                            .sign_in_failure_hint(error)
                            .map_or(detail.clone(), |hint| format!("{detail}. {hint}"));
                        details.push(detail);
                    }
                    self.source_capabilities = result.source.ok();
                    self.destination_capabilities = result.destination.ok();
                    self.capability_observation_fingerprint = None;
                    self.capability_observation_credential_fingerprint = None;
                    self.set_status(
                        format!("Testing the accounts failed: {}", details.join("; ")),
                        StatusSeverity::Error,
                    );
                }
                self.assess_plan();
            }
        }
        let mut event_cycle = controller::PollEventState {
            active_run: self.active_run.clone(),
            pending_db_events: std::mem::take(&mut self.pending_db_events),
            deferred_events: std::mem::take(&mut self.deferred_events),
            durability_errors: Vec::new(),
            recovered_durability: false,
            bulk_state_changed: false,
            ended_processes: HashSet::new(),
        };
        let mut done = self.process_poll_events(&mut event_cycle);
        let controller::PollEventState {
            active_run,
            mut pending_db_events,
            deferred_events,
            mut durability_errors,
            mut recovered_durability,
            bulk_state_changed,
            ..
        } = event_cycle;
        if bulk_state_changed {
            self.mark_bulk_state_changed();
        }
        if !pending_db_events.is_empty() {
            let write_started = std::time::Instant::now();
            let event_count = pending_db_events.len();
            let result = active_run.as_ref().map_or_else(
                || Err(rusqlite::Error::InvalidQuery),
                |_| persist_pending_events(&self.store, &pending_db_events),
            );
            if let Err(error) = result {
                self.durability_recovery_pending = true;
                durability_errors.push(format!(
                    "record execution events failed; diagnostics remain queued for retry: {error}; sqlite_write_ms={}; event_batch_size={event_count}",
                    write_started.elapsed().as_millis()
                ));
                self.pending_db_events = pending_db_events.clone();
            } else {
                pending_db_events.clear();
                if self.durability_recovery_pending {
                    recovered_durability = true;
                }
            }
        }
        let cycle_had_durability_errors = !durability_errors.is_empty();
        for error in durability_errors {
            self.report_store_error("batch event persistence", Err(error));
        }
        self.deferred_events = deferred_events;
        if recovered_durability
            && self.durability_recovery_pending
            && !cycle_had_durability_errors
            && pending_db_events.is_empty()
            && self.deferred_events.is_empty()
        {
            self.durability_error = false;
            self.durability_recovery_pending = false;
        }
        if !pending_db_events.is_empty() || !self.deferred_events.is_empty() {
            // A parent Finished event must not finalize the batch while a
            // child completion or its audit trail is waiting on durable
            // storage. The retained events will be retried on the next poll;
            // the terminal event itself must be retained after them, or the
            // run would never finish once the worker has exited.
            if let Some(result) = done.take() {
                self.deferred_events.push_back(Event::Finished(result));
            }
        }
        // First service worker requests and commit their durable acknowledgments.
        // Refreshing the presentation snapshot can perform synchronous SQLite
        // reads (including waiting on busy_timeout); it must not consume the
        // same deadline budget as a worker waiting for this controller.
        self.finish_poll_run(done, active_run, cycle_had_durability_errors);

        let was_workspace_stale = self.ui_snapshot.is_stale();
        self.refresh_ui_snapshot();
        if !was_workspace_stale && self.ui_snapshot.is_stale() && !self.running() {
            self.set_status(
                "Durable state view is stale; execution is disabled until SQLite refresh succeeds.",
                StatusSeverity::Error,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::WORKER_STOPPED_UNEXPECTEDLY;
    use crate::App;
    use std::sync::mpsc::{Sender, channel};

    fn with_app(test: impl FnOnce(&mut App)) {
        // StateStore requires its immediate parent to be private and owned by
        // the current user; the shared system temp directory is commonly root-owned.
        let state_dir = std::env::temp_dir().join(format!(
            "mailswiftsync-worker-stop-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&state_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let state_path = state_dir.join("state.db");
        let mut app = App::from_state_path(Some(&state_path));
        test(&mut app);
        drop(app);
        let _ = std::fs::remove_dir_all(state_dir);
    }

    #[test]
    fn a_refused_batch_claim_fails_the_child_without_a_durability_fault() {
        use crate::controller::{ActiveRunContext, Event, RunKind};
        with_app(|app| {
            let (project, job) = app
                .store
                .create_project_with_mailbox("claim-refusal", "source", "destination", "a", "a")
                .unwrap();
            let children = app
                .store
                .begin_batch_run_with_children(
                    &project.id,
                    std::slice::from_ref(&job),
                    "claim-batch",
                    "imapsync",
                    &[],
                    "",
                    &[],
                )
                .unwrap();
            app.active_run = Some(ActiveRunContext {
                run_id: "claim-batch".into(),
                project_id: project.id.clone(),
                job_id: None,
                batch_job_ids: vec![job.clone()],
                batch_child_indices: [(children[0].clone(), 0)].into_iter().collect(),
                batch_child_run_ids: children.clone(),
                batch_plan_fingerprints: Vec::new(),
                kind: RunKind::Batch,
                dry_run: false,
                plan_fingerprint: String::new(),
                credential_fingerprint: String::new(),
                source_provider: "generic".into(),
                destination_provider: "generic".into(),
                verification_state_path: None,
                required_assurance: None,
            });
            let (events, receiver) = std::sync::mpsc::sync_channel(8);
            app.receiver = Some(receiver);
            let mut claim = || {
                let (reply, response) = std::sync::mpsc::sync_channel(1);
                events
                    .send(Event::ClaimBatch {
                        project_id: project.id.clone(),
                        job_id: job.clone(),
                        parent_run_id: "claim-batch".into(),
                        child_run_id: children[0].clone(),
                        reply,
                    })
                    .unwrap();
                app.poll();
                response
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap()
            };
            claim().unwrap();
            // The mailbox is now running: a second claim is a policy
            // refusal the worker reports for this child, not a storage fault.
            let refused = claim().unwrap_err();
            assert!(
                matches!(&refused, crate::controller::ClaimRefusal::Rejected(reason) if reason.contains("already running")),
                "{refused:?}"
            );
            assert!(!app.durability_error);
            assert!(!app.status.text.contains("Durability error"));
        });
    }

    #[test]
    fn a_batch_dry_run_records_each_mailboxs_verification_capacity() {
        use crate::controller::{ActiveRunContext, Event, RunKind};
        with_app(|app| {
            let (project, job) = app
                .store
                .create_project_with_mailbox("capacity", "source", "destination", "a", "a")
                .unwrap();
            let children = app
                .store
                .begin_batch_run_with_children(
                    &project.id,
                    std::slice::from_ref(&job),
                    "capacity-batch",
                    "batch validation",
                    &[],
                    "",
                    &[],
                )
                .unwrap();
            app.active_run = Some(ActiveRunContext {
                run_id: "capacity-batch".into(),
                project_id: project.id.clone(),
                job_id: None,
                batch_job_ids: vec![job.clone()],
                batch_child_indices: [(children[0].clone(), 0)].into_iter().collect(),
                batch_child_run_ids: children.clone(),
                batch_plan_fingerprints: Vec::new(),
                kind: RunKind::Batch,
                dry_run: true,
                plan_fingerprint: String::new(),
                credential_fingerprint: String::new(),
                source_provider: "generic".into(),
                destination_provider: "generic".into(),
                verification_state_path: None,
                required_assurance: None,
            });
            let (events, receiver) = std::sync::mpsc::sync_channel(8);
            app.receiver = Some(receiver);
            let mut report = |child_run_id: &str, status: &'static str| {
                events
                    .send(Event::VerificationCapacity {
                        job_id: job.clone(),
                        child_run_id: child_run_id.into(),
                        status,
                        detail: format!("source counted; {status}"),
                    })
                    .unwrap();
                app.poll();
            };
            // A row for a run this batch does not own is not recorded.
            report("someone-else", "passed");
            report(&children[0], "blocked");

            let rows = app.store.latest_verification_capacity(&project.id).unwrap();
            assert_eq!(
                rows.get(&job),
                Some(&("blocked".to_owned(), "source counted; blocked".to_owned()))
            );
            assert_eq!(rows.len(), 1);
            assert!(!app.durability_error);
        });
    }

    #[test]
    fn a_scheduled_retry_is_recorded_with_its_wall_clock_deadline() {
        use crate::controller::{ActiveRunContext, Event, RunKind};
        with_app(|app| {
            let (project, job) = app
                .store
                .create_project_with_mailbox("retry-deadline", "source", "destination", "a", "a")
                .unwrap();
            let children = app
                .store
                .begin_batch_run_with_children(
                    &project.id,
                    std::slice::from_ref(&job),
                    "retry-batch",
                    "imapsync",
                    &[],
                    "",
                    &[],
                )
                .unwrap();
            app.active_run = Some(ActiveRunContext {
                run_id: "retry-batch".into(),
                project_id: project.id.clone(),
                job_id: None,
                batch_job_ids: vec![job.clone()],
                batch_child_indices: [(children[0].clone(), 0)].into_iter().collect(),
                batch_child_run_ids: children.clone(),
                batch_plan_fingerprints: Vec::new(),
                kind: RunKind::Batch,
                dry_run: false,
                plan_fingerprint: String::new(),
                credential_fingerprint: String::new(),
                source_provider: "generic".into(),
                destination_provider: "generic".into(),
                verification_state_path: None,
                required_assurance: None,
            });
            let (events, receiver) = std::sync::mpsc::sync_channel(8);
            app.receiver = Some(receiver);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let mut schedule = |child_run_id: &str, not_before_unix: u64| {
                events
                    .send(Event::RetryScheduled {
                        job_id: job.clone(),
                        child_run_id: child_run_id.into(),
                        not_before_unix,
                        attempt: 1,
                        max_retries: 2,
                        delay: std::time::Duration::from_secs(90),
                        failure_class: "capacity",
                        failure_code: "classified.capacity",
                    })
                    .unwrap();
                app.poll();
            };
            // A retry for a run this batch does not own is not recorded.
            schedule("someone-else", now + 600);
            schedule(&children[0], now + 90);

            let deadlines = app.store.pending_retry_deadlines(&project.id, now).unwrap();
            assert_eq!(deadlines.get(&job), Some(&(now + 90)));
            assert!(
                app.store
                    .pending_retry_deadlines(&project.id, now + 90)
                    .unwrap()
                    .is_empty()
            );
            assert!(!app.durability_error);
        });
    }

    #[test]
    fn a_held_project_refuses_the_claim_and_closes_the_child_without_failing_it() {
        use crate::controller::{ActiveRunContext, ClaimRefusal, Event, HELD_CHILD_STATE, RunKind};
        with_app(|app| {
            let (project, job) = app
                .store
                .create_project_with_mailbox("held-claim", "source", "destination", "a", "a")
                .unwrap();
            let children = app
                .store
                .begin_batch_run_with_children(
                    &project.id,
                    std::slice::from_ref(&job),
                    "held-batch",
                    "imapsync",
                    &[],
                    "",
                    &[],
                )
                .unwrap();
            let mailbox_before = app.store.mailbox_state(&job).unwrap();
            app.active_run = Some(ActiveRunContext {
                run_id: "held-batch".into(),
                project_id: project.id.clone(),
                job_id: None,
                batch_job_ids: vec![job.clone()],
                batch_child_indices: [(children[0].clone(), 0)].into_iter().collect(),
                batch_child_run_ids: children.clone(),
                batch_plan_fingerprints: Vec::new(),
                kind: RunKind::Batch,
                dry_run: false,
                plan_fingerprint: String::new(),
                credential_fingerprint: String::new(),
                source_provider: "generic".into(),
                destination_provider: "generic".into(),
                verification_state_path: None,
                required_assurance: None,
            });
            // Another process (the fleet API or the CLI) holds the project
            // after this batch started.
            app.store
                .hold_project(&project.id, "Alice", "customer freeze")
                .unwrap();
            let (events, receiver) = std::sync::mpsc::sync_channel(8);
            app.receiver = Some(receiver);
            let (reply, response) = std::sync::mpsc::sync_channel(1);
            events
                .send(Event::ClaimBatch {
                    project_id: project.id.clone(),
                    job_id: job.clone(),
                    parent_run_id: "held-batch".into(),
                    child_run_id: children[0].clone(),
                    reply,
                })
                .unwrap();
            app.poll();
            let refused = response
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap_err();
            let ClaimRefusal::Held(reason) = refused else {
                panic!("expected a hold refusal, got {refused:?}");
            };
            assert!(reason.contains("customer freeze by Alice"), "{reason}");

            let (reply, response) = std::sync::mpsc::sync_channel(1);
            events
                .send(Event::JobFinished {
                    job_id: job.clone(),
                    child_run_id: children[0].clone(),
                    state: HELD_CHILD_STATE.into(),
                    detail: reason,
                    credential_fingerprint: None,
                    reply,
                })
                .unwrap();
            app.poll();
            response
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap();
            assert_eq!(
                app.store.run_status(&children[0]).unwrap().as_deref(),
                Some("cancelled")
            );
            assert_eq!(app.store.mailbox_state(&job).unwrap(), mailbox_before);
            assert!(!app.durability_error);
        });
    }

    /// Simulate both ways a worker can vanish: returning without sending,
    /// and panicking while it owns the sender.
    fn stop_worker<T: Send + 'static>(sender: Sender<T>, panic: bool) {
        let worker = std::thread::spawn(move || {
            let _sender = sender;
            if panic {
                panic!("deliberate worker panic");
            }
        });
        assert_eq!(worker.join().is_err(), panic);
    }

    fn assert_released(app: &App, expected_status: &str) {
        assert!(
            !app.background_work_pending(),
            "a stopped worker left a receiver behind"
        );
        assert_eq!(app.status.severity, crate::StatusSeverity::Error);
        assert!(
            app.status.text.contains(expected_status),
            "unexpected status: {}",
            app.status.text
        );
    }

    fn oauth_result(app: &App, cancelled: bool) -> crate::ui::OAuthAuthorizationResult {
        crate::ui::OAuthAuthorizationResult {
            request_id: "oauth-request".into(),
            source: true,
            marker: app.current_oauth_marker(true),
            provider: "google".into(),
            tenant: String::new(),
            mailbox: "source@example.test".into(),
            checked_at: "test-time".into(),
            stored: false,
            refresh_tested: false,
            imap_authenticated: false,
            cancelled,
            detail: None,
            pending_config: None,
            stored_credential_id: None,
        }
    }

    fn bind_capability_result(
        app: &mut App,
        result: crate::controller::CapabilityProbeResult,
        cancelled: bool,
    ) {
        let request_id = result.request_id.clone();
        let plan_fingerprint = crate::plan_fingerprint_digest(&app.form.plan_fingerprint());
        app.capability_probe_request_id = Some(request_id);
        app.capability_probe_fingerprint = Some(plan_fingerprint);
        app.capability_probe_credential_fingerprint =
            Some(app.account_test_credential_fingerprint());
        app.account_check_pending = Some([
            app.account_identity_key(true),
            app.account_identity_key(false),
        ]);
        app.capability_probe_cancel = Some(std::sync::Arc::new(
            std::sync::atomic::AtomicBool::new(cancelled),
        ));
        let (sender, receiver) = channel();
        app.capability_receiver = Some(receiver);
        sender.send(result).unwrap();
    }

    fn account_capabilities() -> crate::core::ServerCapabilities {
        crate::core::ServerCapabilities::from_inventory_summary("* CAPABILITY IMAP4rev1\r\n", 2, 0)
    }

    fn auth_error(source: bool) -> crate::controller::AccountProbeError {
        crate::controller::AccountProbeError {
            side: Some(source),
            provider: crate::ProviderPreset::GenericImap,
            auth_method: "password".into(),
            classification: crate::controller::failure::FailureClass::Authentication,
            detail: "AUTHENTICATIONFAILED".into(),
        }
    }

    #[test]
    fn stopped_credential_loader_releases_start_and_reports() {
        for panic in [false, true] {
            with_app(|app| {
                let (sender, receiver) = channel();
                app.start_credentials_receiver = Some(receiver);
                app.start_credentials_plan = Some("plan".into());
                stop_worker(sender, panic);
                app.poll();
                assert_released(app, "Credential loading");
                assert!(app.status.text.contains(WORKER_STOPPED_UNEXPECTEDLY));
                assert!(app.start_credentials_plan.is_none());
                assert!(!app.credentials_ready_for_start);
            });
        }
    }

    #[test]
    fn stopped_live_auth_probe_releases_admission_and_reports() {
        for panic in [false, true] {
            with_app(|app| {
                let (sender, receiver) = channel();
                app.live_auth_receiver = Some(receiver);
                stop_worker(sender, panic);
                app.poll();
                assert_released(app, "Live authentication failed");
                assert!(app.live_auth_proof.is_none());
            });
        }
    }

    #[test]
    fn stopped_capability_probe_releases_discovery_and_reports() {
        for panic in [false, true] {
            with_app(|app| {
                let (sender, receiver) = channel();
                app.capability_receiver = Some(receiver);
                app.capability_probe_request_id = Some("request".into());
                app.capability_probe_fingerprint =
                    Some(crate::plan_fingerprint_digest(&app.form.plan_fingerprint()));
                stop_worker(sender, panic);
                app.poll();
                assert_released(app, "Testing the accounts failed");
                assert!(app.capability_probe_request_id.is_none());
                assert!(app.capability_probe_fingerprint.is_none());
            });
        }
    }

    #[test]
    fn stopped_bulk_importer_releases_import_and_reports() {
        for panic in [false, true] {
            with_app(|app| {
                let (sender, receiver) = channel();
                app.bulk_import_receiver = Some(receiver);
                stop_worker(sender, panic);
                app.poll();
                assert_released(app, "Mailbox import");
                assert!(app.bulk_message.contains(WORKER_STOPPED_UNEXPECTEDLY));
            });
        }
    }

    #[test]
    fn stopped_oauth_workers_release_their_receivers() {
        for panic in [false, true] {
            with_app(|app| {
                let (sender, receiver) = channel();
                app.manual_oauth_refresh_receiver = Some(receiver);
                stop_worker(sender, panic);
                app.poll();
                assert_released(app, "OAuth refresh worker stopped");
            });
            with_app(|app| {
                let (sender, receiver) = channel();
                app.oauth_authorization_receiver = Some(receiver);
                let marker = app.current_oauth_marker(true);
                app.oauth_authorization_active_request =
                    Some(("test-request".into(), true, marker));
                stop_worker(sender, panic);
                app.poll();
                assert_released(app, "OAuth authorization worker stopped");
                assert!(app.oauth_authorization_cancel.is_none());
            });
        }
    }

    #[test]
    fn obsolete_or_untracked_oauth_worker_stops_do_not_change_status() {
        with_app(|app| {
            app.set_status("Working on another account", crate::StatusSeverity::Info);
            let (sender, receiver) = channel::<crate::ui::OAuthAuthorizationMessage>();
            app.oauth_authorization_receiver = Some(receiver);
            drop(sender);

            app.poll();

            assert_eq!(app.status.text, "Working on another account");
            assert_eq!(app.status.severity, crate::StatusSeverity::Info);
            assert!(app.oauth_authorization_active_request.is_none());
        });

        with_app(|app| {
            app.set_status("Working on another account", crate::StatusSeverity::Info);
            let marker = app.current_oauth_marker(true);
            app.oauth_authorization_active_request =
                Some(("obsolete-request".into(), true, marker));
            app.form.profile.source_user = "changed@example.test".into();
            let (sender, receiver) = channel::<crate::ui::OAuthAuthorizationMessage>();
            app.oauth_authorization_receiver = Some(receiver);
            drop(sender);

            app.poll();

            assert_eq!(app.status.text, "Working on another account");
            assert_eq!(app.status.severity, crate::StatusSeverity::Info);
            assert!(app.oauth_authorization_active_request.is_none());
        });
    }

    #[test]
    fn oauth_progress_then_cancelled_completion_updates_only_the_current_request() {
        with_app(|app| {
            app.set_status("Authorizing account", crate::StatusSeverity::Info);
            let result = oauth_result(app, false);
            let marker = result.marker.clone();
            app.oauth_authorization_active_request =
                Some((result.request_id.clone(), true, marker));
            app.oauth_authorization_cancel = Some(std::sync::Arc::new(
                std::sync::atomic::AtomicBool::new(true),
            ));
            let (sender, receiver) = channel();
            app.oauth_authorization_receiver = Some(receiver);
            sender
                .send(crate::ui::OAuthAuthorizationMessage::Progress(
                    crate::ui::OAuthAuthorizationStage::TestingRefresh,
                ))
                .unwrap();

            app.poll();

            assert_eq!(
                app.oauth_authorization_stage,
                Some(crate::ui::OAuthAuthorizationStage::TestingRefresh)
            );
            sender
                .send(crate::ui::OAuthAuthorizationMessage::Finished(result))
                .unwrap();
            app.poll();

            assert!(app.oauth_authorization_receiver.is_none());
            assert!(app.oauth_authorization_active_request.is_none());
            assert!(app.oauth_authorization_result.as_ref().unwrap().cancelled);
            assert!(app.status.text.contains("cancelled"));
            assert_eq!(app.status.severity, crate::StatusSeverity::Info);
        });
    }

    #[test]
    fn current_oauth_persistence_failure_is_reported_without_attaching_a_credential() {
        with_app(|app| {
            let result = oauth_result(app, false);
            app.oauth_authorization_active_request =
                Some((result.request_id.clone(), true, result.marker.clone()));
            let (sender, receiver) = channel();
            app.oauth_authorization_receiver = Some(receiver);
            sender
                .send(crate::ui::OAuthAuthorizationMessage::Persisted(
                    crate::ui::OAuthAuthorizationPersisted {
                        result,
                        credential_id: "test-unattached-oauth-reference".into(),
                        cleanup_ledger_path: app.state_path.clone().unwrap(),
                        cleanup_if_unattached: false,
                        keyring_result: Err("simulated keyring failure".into()),
                        registrations: Default::default(),
                    },
                ))
                .unwrap();

            app.poll();

            assert!(
                app.form
                    .profile
                    .source_oauth_refresh_credential_id
                    .is_empty()
            );
            assert!(app.oauth_authorization_result.is_some());
            assert!(app.status.text.contains("could not be saved"));
            assert_eq!(app.status.severity, crate::StatusSeverity::Warning);
        });
    }

    #[test]
    fn simultaneous_oauth_cleanup_failures_are_all_kept_in_operator_output() {
        with_app(|app| {
            let first = "OAuth credential first cleanup failed and remains queued.";
            let second = "OAuth credential second cleanup failed and remains queued.";
            crate::ui::report_oauth_cleanup_failure(
                &app.oauth_cleanup_sender,
                &app.oauth_cleanup_activity,
                first.into(),
            );
            crate::ui::report_oauth_cleanup_failure(
                &app.oauth_cleanup_sender,
                &app.oauth_cleanup_activity,
                second.into(),
            );

            app.poll();

            assert!(
                app.output
                    .iter()
                    .any(|line| line == &format!("WARNING: {first}"))
            );
            assert!(
                app.output
                    .iter()
                    .any(|line| line == &format!("WARNING: {second}"))
            );
            assert_eq!(app.status.text, second);
            assert_eq!(app.status.severity, crate::StatusSeverity::Warning);
        });
    }

    #[test]
    fn oauth_cleanup_notice_keeps_idle_gui_polling_until_delivered() {
        with_app(|app| {
            crate::ui::report_oauth_cleanup_failure(
                &app.oauth_cleanup_sender,
                &app.oauth_cleanup_activity,
                "OAuth cleanup remains queued for review.".into(),
            );
            assert!(app.background_work_pending());
            assert!(!app.workspace_switch_allowed());

            // The normal frame loop calls poll while background_work_pending
            // is true; after delivery it can return to idle.
            app.poll();
            assert!(!app.background_work_pending());
            assert!(app.workspace_switch_allowed());
            assert!(app.status.text.contains("remains queued for review"));
        });
    }

    #[test]
    fn oauth_cleanup_review_is_delivered_and_removed_after_resolution() {
        with_app(|app| {
            let credential_id = format!("mailswiftsync-source-cleanup-{}", uuid::Uuid::new_v4());
            crate::ui::report_oauth_cleanup_review(
                &app.oauth_cleanup_sender,
                &app.oauth_cleanup_activity,
                credential_id.clone(),
                "Credential needs operator review.".into(),
            );
            assert!(app.background_work_pending());
            app.poll();
            assert_eq!(app.oauth_cleanup_review_ids, vec![credential_id.clone()]);

            crate::ui::report_oauth_cleanup_resolved(
                &app.oauth_cleanup_sender,
                &app.oauth_cleanup_activity,
                credential_id,
                "Credential was removed.".into(),
            );
            assert!(app.background_work_pending());
            app.poll();
            assert!(app.oauth_cleanup_review_ids.is_empty());
            assert!(!app.background_work_pending());
        });
    }

    #[test]
    fn current_capability_result_preserves_independent_account_outcomes() {
        with_app(|app| {
            let plan_fingerprint = crate::plan_fingerprint_digest(&app.form.plan_fingerprint());
            let result = crate::controller::CapabilityProbeResult {
                request_id: "capability-request".into(),
                plan_fingerprint,
                source: Ok(account_capabilities()),
                destination: Err(auth_error(false)),
            };
            bind_capability_result(app, result, false);

            app.poll();

            assert!(app.source_capabilities.is_some());
            assert!(app.destination_capabilities.is_none());
            assert!(app.capability_observation_fingerprint.is_none());
            assert!(
                app.status
                    .text
                    .contains("Destination account: AUTHENTICATIONFAILED")
            );
            assert_eq!(app.status.severity, crate::StatusSeverity::Error);
            assert!(app.account_checks[0].as_ref().unwrap().verified);
            assert!(!app.account_checks[1].as_ref().unwrap().verified);
        });
    }

    #[test]
    fn cancelled_capability_result_is_discarded_and_clears_pending_identity() {
        with_app(|app| {
            let plan_fingerprint = crate::plan_fingerprint_digest(&app.form.plan_fingerprint());
            let result = crate::controller::CapabilityProbeResult {
                request_id: "capability-request".into(),
                plan_fingerprint,
                source: Ok(account_capabilities()),
                destination: Ok(account_capabilities()),
            };
            bind_capability_result(app, result, true);

            app.poll();

            assert!(app.source_capabilities.is_none());
            assert!(app.destination_capabilities.is_none());
            assert!(app.account_check_pending.is_none());
            assert!(app.capability_observation_fingerprint.is_none());
            assert!(app.status.text.contains("Account test cancelled"));
            assert_eq!(app.status.severity, crate::StatusSeverity::Info);
        });
    }

    #[test]
    fn matching_capability_result_records_both_verified_accounts() {
        with_app(|app| {
            let plan_fingerprint = crate::plan_fingerprint_digest(&app.form.plan_fingerprint());
            let result = crate::controller::CapabilityProbeResult {
                request_id: "capability-request".into(),
                plan_fingerprint: plan_fingerprint.clone(),
                source: Ok(account_capabilities()),
                destination: Ok(account_capabilities()),
            };
            bind_capability_result(app, result, false);

            app.poll();

            assert!(app.source_capabilities.is_some());
            assert!(app.destination_capabilities.is_some());
            assert_eq!(
                app.capability_observation_fingerprint.as_deref(),
                Some(plan_fingerprint.as_str())
            );
            assert_eq!(
                app.capability_observation_credential_fingerprint.as_deref(),
                Some(app.account_test_credential_fingerprint().as_str())
            );
            assert!(app.account_checks.iter().all(Option::is_some));
            assert_eq!(app.status.severity, crate::StatusSeverity::Success);
        });
    }

    #[test]
    fn stale_capability_observation_is_invalidated_during_poll() {
        with_app(|app| {
            app.capability_observation_fingerprint = Some("previous-plan".into());

            app.poll();

            assert!(app.capability_observation_fingerprint.is_none());
            assert_eq!(app.status.severity, crate::StatusSeverity::Warning);
            assert!(app.status.text.contains("plan changed"));
        });
    }

    #[test]
    fn stopped_keyring_worker_releases_credential_controls() {
        for panic in [false, true] {
            with_app(|app| {
                let (sender, receiver) = channel();
                app.keyring_operation_receiver = Some(receiver);
                stop_worker(sender, panic);
                app.poll();
                assert_released(app, "OS keyring");
                assert!(!app.keyring_operation_pending());
            });
        }
    }

    #[test]
    fn stopped_execution_worker_without_terminal_event_ends_the_run() {
        for panic in [false, true] {
            with_app(|app| {
                let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                app.receiver = Some(receiver);
                stop_worker_sync(sender, panic);
                app.poll();
                assert!(
                    !app.running(),
                    "execution receiver survived a vanished worker"
                );
                assert!(!app.background_work_pending());
            });
        }
    }

    #[test]
    fn progress_from_the_active_process_reaches_telemetry_and_foreign_progress_does_not() {
        with_app(|app| {
            let (sender, receiver) = std::sync::mpsc::sync_channel(8);
            app.receiver = Some(receiver);
            app.active_run = Some(crate::controller::ActiveRunContext {
                run_id: "run-a".into(),
                project_id: "project-a".into(),
                job_id: Some("job-a".into()),
                batch_job_ids: Vec::new(),
                batch_child_run_ids: Vec::new(),
                batch_child_indices: std::collections::HashMap::new(),
                batch_plan_fingerprints: Vec::new(),
                kind: crate::controller::RunKind::Single,
                dry_run: true,
                plan_fingerprint: "plan-a".into(),
                credential_fingerprint: "credential-a".into(),
                source_provider: "generic".into(),
                destination_provider: "generic".into(),
                verification_state_path: None,
                required_assurance: None,
            });
            app.run_telemetry.reset(std::time::Instant::now(), 1);
            let progress = |bytes| crate::progress::TransferProgress {
                bytes_copied: bytes,
                messages_copied: 1,
                ..Default::default()
            };
            for (run_id, job_id, bytes) in [("run-a", "job-a", 5_000), ("run-b", "job-a", 9_000)] {
                sender
                    .send(crate::Event::Progress {
                        run_id: run_id.into(),
                        job_id: job_id.into(),
                        progress: progress(bytes),
                    })
                    .unwrap();
            }
            app.poll();
            assert_eq!(app.run_telemetry.totals(), (5_000, 1));
            app.active_run = None;
            app.receiver = None;
        });
    }

    #[test]
    fn stopped_engine_setup_worker_releases_the_dialog() {
        for panic in [false, true] {
            with_app(|app| {
                let (sender, receiver) = channel();
                app.engine_setup_receiver = Some(receiver);
                stop_worker(sender, panic);
                app.poll();
                assert!(app.engine_setup_receiver.is_none());
                assert!(!app.background_work_pending());
                let (text, _) = app.engine_setup_status.clone().unwrap();
                assert!(text.contains(WORKER_STOPPED_UNEXPECTEDLY), "{text}");
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn engine_check_reports_qualified_and_unqualified_versions() {
        use std::os::unix::fs::PermissionsExt;
        for (version, qualified) in [("2.314", true), ("2.229", false)] {
            with_app(|app| {
                let script = std::env::temp_dir().join(format!(
                    "mailswiftsync-engine-check-{}.sh",
                    uuid::Uuid::new_v4()
                ));
                std::fs::write(&script, format!("#!/bin/sh\nprintf '{version}\\n'\n")).unwrap();
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
                app.form.profile.imapsync_path = script.to_string_lossy().into_owned();
                app.start_engine_check();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while app.engine_setup_receiver.is_some() {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    app.poll();
                }
                let (text, severity) = app.engine_setup_status.clone().unwrap();
                assert!(text.contains(version), "{text}");
                assert_eq!(
                    severity == crate::StatusSeverity::Success,
                    qualified,
                    "{text}"
                );
                use crate::ui::engine::EnginePresence;
                let expected = if qualified {
                    EnginePresence::Qualified
                } else {
                    EnginePresence::Unqualified(version.to_owned())
                };
                assert_eq!(app.engine_presence, expected);
                let _ = std::fs::remove_file(script);
            });
        }
    }

    #[test]
    fn startup_engine_check_marks_a_missing_engine_once() {
        use crate::ui::engine::EnginePresence;
        with_app(|app| {
            app.form.profile.engine = crate::core::Engine::ImapSync;
            app.form.profile.imapsync_path = std::env::temp_dir()
                .join(format!("mailswiftsync-no-engine-{}", uuid::Uuid::new_v4()))
                .to_string_lossy()
                .into_owned();
            app.start_engine_presence_check();
            assert_eq!(app.engine_presence, EnginePresence::Checking);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while app.engine_setup_receiver.is_some() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(10));
                app.poll();
            }
            assert_eq!(app.engine_presence, EnginePresence::Missing);
            // A known result is not re-checked on every frame.
            app.start_engine_presence_check();
            assert!(app.engine_setup_receiver.is_none());
        });
        with_app(|app| {
            app.form.profile.engine = crate::core::Engine::Dovecot;
            app.start_engine_presence_check();
            assert!(app.engine_setup_receiver.is_none());
            assert_eq!(app.engine_presence, EnginePresence::Unchecked);
        });
    }

    fn stop_worker_sync<T: Send + 'static>(sender: std::sync::mpsc::SyncSender<T>, panic: bool) {
        let worker = std::thread::spawn(move || {
            let _sender = sender;
            if panic {
                panic!("deliberate worker panic");
            }
        });
        assert_eq!(worker.join().is_err(), panic);
    }
}
