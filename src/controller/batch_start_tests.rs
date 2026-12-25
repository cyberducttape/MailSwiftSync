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
