//! Background SQLite reads for the virtualized mailbox queue.
//!
//! Filtering, viewport paging, row loading, and the selection projection all
//! share one read-only worker connection. Requests carry the complete view
//! identity; responses for an old filter or queue generation are discarded.

use crate::core::StateStore;
use crate::ui::queue_model::{MailboxQueue, QueueReadProjection, QueueReadRequest};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;

struct Response {
    request: QueueReadRequest,
    result: Result<QueueReadProjection, String>,
}

pub(crate) enum QueueReadPoll {
    Idle,
    Applied,
    Failed(String),
}

pub(crate) struct QueueReadWorker {
    thread: Option<thread::JoinHandle<()>>,
    requests: Option<Sender<QueueReadRequest>>,
    responses: Receiver<Response>,
    in_flight: Option<QueueReadRequest>,
    last_sent: Option<QueueReadRequest>,
    desired: Option<QueueReadRequest>,
    retry_after: Option<std::time::Instant>,
    force_filter: bool,
}

fn worker_loop(path: PathBuf, requests: Receiver<QueueReadRequest>, responses: Sender<Response>) {
    let store = match StateStore::open_readonly(&path) {
        Ok(store) => store,
        Err(error) => {
            let _ = responses.send(Response {
                request: QueueReadRequest {
                    project_id: None,
                    len: 0,
                    generation: 0,
                    search: String::new(),
                    state_filter: String::new(),
                    page_matches: false,
                    page_range: 0..0,
                    load_rowids: Vec::new(),
                    load_job_ids: Vec::new(),
                    transient: Default::default(),
                    selected_ids: Vec::new(),
                    all_selected: false,
                    selection_summary_requested: false,
                    force_filter: false,
                },
                result: Err(format!(
                    "Could not open mailbox queue read connection: {error}"
                )),
            });
            return;
        }
    };
    let mut queue = MailboxQueue::default();
    while let Ok(mut request) = requests.recv() {
        while let Ok(newer) = requests.try_recv() {
            request = newer;
        }
        let result = Ok(queue.read_projection(&store, request.clone()));
        if responses.send(Response { request, result }).is_err() {
            return;
        }
    }
}

impl Drop for QueueReadWorker {
    fn drop(&mut self) {
        // Disconnect before joining so an idle reader wakes and closes SQLite.
        drop(self.requests.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl QueueReadWorker {
    pub(crate) fn spawn(path: PathBuf) -> std::io::Result<Self> {
        let (request_tx, request_rx) = mpsc::channel();
        let (response_tx, response_rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("mailswiftsync-mailbox-queue-read".into())
            .spawn(move || worker_loop(path, request_rx, response_tx))?;
        Ok(Self {
            thread: Some(thread),
            requests: Some(request_tx),
            responses: response_rx,
            in_flight: None,
            last_sent: None,
            desired: None,
            retry_after: None,
            force_filter: false,
        })
    }

    pub(crate) fn request(&mut self, request: QueueReadRequest) {
        self.desired = Some(request);
        self.send_if_idle();
    }

    fn send_if_idle(&mut self) -> bool {
        if self.in_flight.is_some() {
            return true;
        }
        let Some(mut request) = self.desired.clone() else {
            return true;
        };
        if self
            .retry_after
            .is_some_and(|at| std::time::Instant::now() < at)
        {
            return true;
        }
        if self.force_filter {
            request.force_filter = true;
        }
        let mut comparable = request.clone();
        comparable.force_filter = false;
        if self.last_sent.as_ref() == Some(&comparable) {
            return true;
        }
        if self
            .requests
            .as_ref()
            .expect("active reader")
            .send(request.clone())
            .is_err()
        {
            self.last_sent = Some(comparable);
            return false;
        }
        self.in_flight = Some(request.clone());
        self.last_sent = Some(comparable);
        self.force_filter = false;
        self.retry_after = None;
        true
    }

    pub(crate) fn poll(
        &mut self,
        queue: &mut MailboxQueue,
        current: &QueueReadRequest,
    ) -> QueueReadPoll {
        self.desired = Some(current.clone());
        let mut outcome = QueueReadPoll::Idle;
        match self.responses.try_recv() {
            Ok(response) => {
                self.in_flight = None;
                match response.result {
                    Ok(projection)
                        if same_view(&response.request, current)
                            && projection.project_id == current.project_id
                            && projection.generation == current.generation =>
                    {
                        if let Some(error) = projection.filter_error.as_ref() {
                            self.force_filter = true;
                            self.last_sent = None;
                            self.retry_after = Some(
                                std::time::Instant::now() + std::time::Duration::from_millis(500),
                            );
                            outcome = QueueReadPoll::Failed(error.clone());
                        } else {
                            let summary_failed = projection
                                .selection_summary
                                .as_ref()
                                .is_some_and(Result::is_err);
                            if summary_failed {
                                self.last_sent = None;
                                self.retry_after = Some(
                                    std::time::Instant::now()
                                        + std::time::Duration::from_millis(500),
                                );
                                outcome = QueueReadPoll::Failed(
                                    "mailbox selection summary could not be loaded".to_owned(),
                                );
                            } else {
                                self.retry_after = None;
                                outcome = QueueReadPoll::Applied;
                            }
                            queue.apply_read_projection(projection);
                        }
                    }
                    Ok(_) => {
                        self.force_filter = true;
                        self.last_sent = None;
                    }
                    Err(error) => {
                        // The worker may have computed a filter before the row
                        // read failed. Since no projection reached the model,
                        // ask it to send that filter again with the retry.
                        self.force_filter = true;
                        self.last_sent = None;
                        self.retry_after =
                            Some(std::time::Instant::now() + std::time::Duration::from_millis(500));
                        outcome = QueueReadPoll::Failed(error);
                    }
                }
            }
            Err(TryRecvError::Disconnected) => {
                return QueueReadPoll::Failed(
                    "mailbox queue read worker terminated unexpectedly".to_owned(),
                );
            }
            Err(TryRecvError::Empty) => {}
        }
        if !self.send_if_idle() {
            return QueueReadPoll::Failed(
                "mailbox queue read worker terminated unexpectedly".to_owned(),
            );
        }
        outcome
    }

    pub(crate) fn in_flight(&self) -> bool {
        self.in_flight.is_some()
            || self.retry_after.is_some()
            || self.desired.as_ref().is_some_and(|desired| {
                self.last_sent.as_ref() != Some(desired)
                    && self
                        .retry_after
                        .is_none_or(|at| std::time::Instant::now() >= at)
            })
    }
}

fn same_view(left: &QueueReadRequest, right: &QueueReadRequest) -> bool {
    left.project_id == right.project_id
        && left.len == right.len
        && left.generation == right.generation
        && left.search == right.search
        && left.state_filter == right.state_filter
        && left.page_matches == right.page_matches
        && left.load_job_ids == right.load_job_ids
        && left.transient == right.transient
        && left.selected_ids == right.selected_ids
        && left.all_selected == right.all_selected
        && left.selection_summary_requested == right.selection_summary_requested
}

#[cfg(test)]
mod tests {
    use super::{QueueReadPoll, QueueReadWorker, same_view};
    use crate::ui::queue_model::{MailboxQueue, QueueReadRequest};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn request() -> QueueReadRequest {
        QueueReadRequest {
            project_id: Some("project".into()),
            len: 20,
            generation: 4,
            search: "alice".into(),
            state_filter: "queued".into(),
            page_matches: false,
            page_range: 0..32,
            load_rowids: vec![1, 2],
            load_job_ids: Vec::new(),
            transient: Default::default(),
            selected_ids: vec!["mailbox-1".into()],
            all_selected: false,
            selection_summary_requested: true,
            force_filter: false,
        }
    }

    fn private_test_directory(prefix: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("mailswiftsync-{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        directory
    }

    #[test]
    fn view_identity_ignores_viewport_but_rejects_stale_generations_and_filters() {
        let original = request();
        let mut next_page = original.clone();
        next_page.page_range = 32..64;
        next_page.load_rowids = vec![3, 4];
        assert!(same_view(&original, &next_page));

        let mut stale_generation = original.clone();
        stale_generation.generation += 1;
        assert!(!same_view(&original, &stale_generation));

        let mut changed_filter = original.clone();
        changed_filter.search = "bob".into();
        assert!(!same_view(&original, &changed_filter));

        let mut changed_selection = original.clone();
        changed_selection.selected_ids = vec!["mailbox-2".into()];
        assert!(!same_view(&original, &changed_selection));
    }

    #[test]
    fn selection_summary_failure_respects_the_500ms_retry_backoff() {
        let request = request();
        let store = crate::core::StateStore::in_memory().unwrap();
        let mut model = MailboxQueue::default();
        let projection = model
            .read_projection(&store, request.clone())
            .with_selection_summary_failure_for_test();
        let (request_sender, request_receiver) = std::sync::mpsc::channel();
        let (response_sender, response_receiver) = std::sync::mpsc::channel();
        let mut worker = QueueReadWorker {
            thread: None,
            requests: Some(request_sender),
            responses: response_receiver,
            in_flight: Some(request.clone()),
            last_sent: Some(request.clone()),
            desired: Some(request.clone()),
            retry_after: None,
            force_filter: false,
        };
        assert!(
            response_sender
                .send(super::Response {
                    request: request.clone(),
                    result: Ok(projection),
                })
                .is_ok()
        );

        let mut queue = MailboxQueue::default();
        assert!(matches!(
            worker.poll(&mut queue, &request),
            QueueReadPoll::Failed(_)
        ));
        let retry_at = worker
            .retry_after
            .expect("failed summary schedules a retry");
        assert!(
            retry_at.saturating_duration_since(Instant::now()) >= Duration::from_millis(450),
            "retry deadline should remain close to the configured 500ms backoff"
        );
        assert!(
            request_receiver.try_recv().is_err(),
            "retry was sent too early"
        );

        worker.retry_after = Some(Instant::now() - Duration::from_millis(1));
        let _ = worker.poll(&mut queue, &request);
        assert!(
            request_receiver.try_recv().is_ok(),
            "retry was not sent after backoff"
        );
    }

    #[test]
    fn a_discarded_filter_projection_is_retransmitted_with_the_mailbox_page() {
        let directory = private_test_directory("queue-read-worker");
        let path = directory.join("state.db");
        use crate::bulk_import::{BulkImportResult, BulkJob};
        let mut app = crate::App::from_state_path(Some(&path));
        let jobs = [
            ("alice@example.org", "alice@example.net"),
            ("bob@example.org", "bob@example.net"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (source_user, destination_user))| {
            let mut form = app.form.clone_without_credentials();
            form.profile.source_host = "source.example".into();
            form.profile.destination_host = "destination.example".into();
            form.profile.source_user = source_user.into();
            form.profile.destination_user = destination_user.into();
            BulkJob::from_form(format!("Mailbox {index}"), form, "test import".into())
        })
        .collect();
        app.apply_bulk_import_result(Ok(BulkImportResult::Jobs(jobs)));
        let project_id = app.queue.project_id().unwrap().to_owned();
        let mut ids = Vec::new();
        app.store
            .queue_durable_scan(&project_id, |row| ids.push(row.id))
            .unwrap();
        let alice = ids[0].clone();
        let bob = ids[1].clone();
        drop(app);

        let mut queue = MailboxQueue::default();
        queue.attach(project_id.clone(), 2);
        let mut initial = request();
        initial.project_id = Some(project_id);
        initial.len = 2;
        initial.generation = queue.generation();
        initial.search.clear();
        initial.state_filter.clear();
        initial.page_range = 0..10;
        initial.selected_ids = vec![alice.clone()];
        let mut changed = initial.clone();
        changed.selected_ids = vec![bob.clone()];
        changed.load_job_ids = vec![bob.clone()];

        let mut worker = QueueReadWorker::spawn(path).unwrap();
        assert!(matches!(
            worker.poll(&mut queue, &initial),
            QueueReadPoll::Idle
        ));
        assert!(worker.in_flight());

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut applied = false;
        while !applied {
            assert!(Instant::now() < deadline, "queue replacement never arrived");
            applied = matches!(worker.poll(&mut queue, &changed), QueueReadPoll::Applied);
            if !applied {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        assert!(queue.current_filter_matches("", "", false));
        assert_eq!(queue.visible_count(), 2);
        let page = queue.cached_visible_page(0..2).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(queue.cached(page[0]).unwrap().id, alice);
        assert_eq!(queue.cached_by_job_id(&bob).unwrap().id, bob);
        drop(worker);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn a_row_read_failure_retries_the_filter_after_the_database_recovers() {
        use crate::bulk_import::{BulkImportResult, BulkJob};
        let directory = private_test_directory("queue-read-retry");
        let path = directory.join("state.db");
        let mut app = crate::App::from_state_path(Some(&path));
        let mut form = app.form.clone_without_credentials();
        form.profile.source_host = "source.example".into();
        form.profile.destination_host = "destination.example".into();
        form.profile.source_user = "alice@example.org".into();
        form.profile.destination_user = "alice@example.net".into();
        let job = BulkJob::from_form("Alice".into(), form, "test import".into());
        app.apply_bulk_import_result(Ok(BulkImportResult::Jobs(vec![job])));
        let project_id = app.queue.project_id().unwrap().to_owned();
        let mut queue = MailboxQueue::default();
        queue.attach(project_id.clone(), 1);
        let mut request = request();
        request.project_id = Some(project_id);
        request.len = 1;
        request.generation = queue.generation();
        request.search.clear();
        request.state_filter.clear();
        request.page_range = 1..1;

        let connection = rusqlite::Connection::open(&path).unwrap();
        let mut worker = QueueReadWorker::spawn(path.clone()).unwrap();
        assert!(matches!(
            worker.poll(&mut queue, &request),
            QueueReadPoll::Idle
        ));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(
                Instant::now() < deadline,
                "initial queue read did not finish"
            );
            if matches!(worker.poll(&mut queue, &request), QueueReadPoll::Applied) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        connection
            .execute_batch("ALTER TABLE mailbox_jobs RENAME TO hidden_mailbox_jobs")
            .unwrap();
        request.page_range = 0..1;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_read_failure = false;
        while !saw_read_failure {
            assert!(
                Instant::now() < deadline,
                "queue read failure was not reported"
            );
            saw_read_failure =
                matches!(worker.poll(&mut queue, &request), QueueReadPoll::Failed(_));
            if !saw_read_failure {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        connection
            .execute_batch("ALTER TABLE hidden_mailbox_jobs RENAME TO mailbox_jobs")
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut applied = false;
        while !applied {
            assert!(Instant::now() < deadline, "queue filter was not restored");
            applied = matches!(worker.poll(&mut queue, &request), QueueReadPoll::Applied);
            if !applied {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(queue.current_filter_matches("", "", false));
        assert_eq!(queue.visible_count(), 1);
        assert_eq!(queue.cached_visible_page(0..1).unwrap().len(), 1);
        drop(worker);
        drop(connection);
        drop(app);
        let _ = std::fs::remove_dir_all(directory);
    }
}
