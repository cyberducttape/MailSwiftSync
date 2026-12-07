//! Database-backed presentation read model for the workspace views.
//!
//! Rendering must consume these values rather than querying SQLite from an
//! egui view. The controller refreshes the model at a low frequency and
//! invalidates it immediately when the selected project changes.

use crate::App;
use crate::core::{self, StateStore};
use crate::migration_plan::Form;
use crate::ui::{StatusSeverity, contains_case_insensitive, format_phase_name, job_state_badge};
use eframe::egui::{self, RichText};
use std::time::{Duration, Instant};

pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const MAILBOX_PAGE_SIZE: u32 = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceView {
    Overview,
    Plan,
    Mailboxes,
    Activity,
    Verification,
    Recovery,
}

pub(crate) struct WorkspaceRefreshOptions<'a> {
    pub(crate) active_project_id: Option<&'a str>,
    pub(crate) all_projects_loaded: bool,
    pub(crate) mailbox_offset: u32,
    pub(crate) mailbox_cursor: Option<i64>,
    pub(crate) verification_offset: u32,
    pub(crate) verification_cursor: Option<i64>,
    pub(crate) verification_attention_reason: Option<core::AttentionReason>,
    pub(crate) load_report: bool,
    pub(crate) load_runs: bool,
}

/// Owned form of `WorkspaceRefreshOptions`, sent to the read-model worker
/// and compared to decide whether a completed snapshot still matches the
/// view that is on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnedRefreshOptions {
    pub(crate) active_project_id: Option<String>,
    pub(crate) all_projects_loaded: bool,
    pub(crate) mailbox_offset: u32,
    pub(crate) mailbox_cursor: Option<i64>,
    pub(crate) verification_offset: u32,
    pub(crate) verification_cursor: Option<i64>,
    pub(crate) verification_attention_reason: Option<core::AttentionReason>,
    pub(crate) load_report: bool,
    pub(crate) load_runs: bool,
}

impl OwnedRefreshOptions {
    pub(crate) fn borrowed(&self) -> WorkspaceRefreshOptions<'_> {
        WorkspaceRefreshOptions {
            active_project_id: self.active_project_id.as_deref(),
            all_projects_loaded: self.all_projects_loaded,
            mailbox_offset: self.mailbox_offset,
            mailbox_cursor: self.mailbox_cursor,
            verification_offset: self.verification_offset,
            verification_cursor: self.verification_cursor,
            verification_attention_reason: self.verification_attention_reason,
            load_report: self.load_report,
            load_runs: self.load_runs,
        }
    }
}

/// Resolve the project that owns the current workspace. An active run has
/// precedence over selection because the operator must continue seeing the
/// durable project that owns an executing process.
pub(crate) fn preferred_project_id<'a>(
    active_run_project: Option<&'a str>,
    selected_project: Option<&'a str>,
    single_project: Option<&'a str>,
    batch_project: Option<&'a str>,
) -> Option<&'a str> {
    active_run_project
        .or(selected_project)
        .or(batch_project)
        .or(single_project)
}

/// Rebuild the project-browser index without cloning project rows. Keeping
/// this policy beside the workspace read model gives the UI a stable, tested
/// searchable view over durable project metadata.
pub(crate) fn filter_project_indices(
    projects: &[core::ProjectListItem],
    query: &str,
    visible_indices: &mut Vec<usize>,
) {
    visible_indices.clear();
    for (index, project) in projects.iter().enumerate() {
        if query.is_empty()
            || contains_case_insensitive(&project.name, query)
            || contains_case_insensitive(&project.source_endpoint, query)
            || contains_case_insensitive(&project.destination_endpoint, query)
        {
            visible_indices.push(index);
        }
    }
}

/// The durable read model rendered by the workspace views. Individual read
/// failures retain the last successful value so a transient SQLite contention
/// event does not blank the operator's view.
#[derive(Clone, Default)]
pub(crate) struct WorkspaceSnapshot {
    pub(crate) projects: Vec<core::ProjectListItem>,
    pub(crate) projects_revision: u64,
    pub(crate) runs: Vec<core::RunListItem>,
    pub(crate) verification_rows: Vec<core::ReportMailboxSnapshot>,
    pub(crate) verification_loaded: bool,
    verification_offset: u32,
    verification_cursor: Option<i64>,
    pub(crate) verification_last_rowid: Option<i64>,
    pub(crate) project: Option<core::Project>,
    /// Operator hold on the selected project, refreshed with the project.
    pub(crate) project_hold: Option<core::ProjectHold>,
    pub(crate) jobs: Vec<core::MailboxJob>,
    mailbox_first_rowid: Option<i64>,
    mailbox_last_rowid: Option<i64>,
    pub(crate) mailbox_counts: core::MailboxStateCounts,
    pub(crate) attention_reason_counts: std::collections::BTreeMap<String, usize>,
    verification_attention_reason: Option<core::AttentionReason>,
    snapshot_project_id: Option<String>,
    durable_revision: Option<i64>,
    project_revision: Option<i64>,
    mailbox_offset: Option<u32>,
    mailbox_cursor: Option<i64>,
    runs_revision: Option<i64>,
    refreshed_at: Option<Instant>,
    last_successful_refresh: Option<Instant>,
    refresh_error: Option<String>,
}

struct RefreshSkipState {
    project_changed: bool,
    report_needs_load: bool,
    runs_need_load: bool,
    refresh_error_present: bool,
    observed_revision: Option<i64>,
    durable_revision: Option<i64>,
    observed_project_revision: Option<i64>,
    project_revision: Option<i64>,
    refresh_errors_empty: bool,
}

fn refresh_can_be_skipped(state: RefreshSkipState) -> bool {
    !state.project_changed
        && !state.report_needs_load
        && !state.runs_need_load
        && !state.refresh_error_present
        && state.observed_revision.is_some()
        && state.observed_revision == state.durable_revision
        && state.observed_project_revision == state.project_revision
        && state.refresh_errors_empty
}

impl WorkspaceSnapshot {
    pub(crate) fn invalidate(&mut self) {
        self.refreshed_at = None;
        self.verification_rows.clear();
        self.verification_loaded = false;
        self.verification_offset = 0;
        self.verification_cursor = None;
        self.verification_last_rowid = None;
        self.durable_revision = None;
        self.project_revision = None;
        self.mailbox_offset = None;
        self.mailbox_cursor = None;
        self.mailbox_first_rowid = None;
        self.mailbox_last_rowid = None;
        self.runs_revision = None;
    }

    /// Drop project-scoped rows when the view retargets another project so
    /// a previous project's data is never shown under the new selection.
    pub(crate) fn reset_project_scope(&mut self, project_id: Option<String>) {
        self.snapshot_project_id = project_id;
        self.verification_rows.clear();
        self.verification_loaded = false;
        self.verification_offset = 0;
        self.verification_cursor = None;
        self.verification_last_rowid = None;
        self.runs.clear();
        self.runs_revision = None;
        self.project = None;
        self.project_hold = None;
        self.jobs.clear();
        self.attention_reason_counts.clear();
        self.verification_attention_reason = None;
    }

    pub(crate) fn project_scope(&self) -> Option<&str> {
        self.snapshot_project_id.as_deref()
    }

    /// Whether the displayed mailbox page is the one the view asked for.
    /// Cursor pagination must not advance from a page still being loaded.
    pub(crate) fn shows_mailbox_page(&self, offset: u32, cursor: Option<i64>) -> bool {
        self.mailbox_offset == Some(offset) && self.mailbox_cursor == cursor
    }

    pub(crate) fn shows_verification_page(
        &self,
        offset: u32,
        cursor: Option<i64>,
        attention_reason: Option<core::AttentionReason>,
    ) -> bool {
        self.verification_loaded
            && self.verification_offset == offset
            && self.verification_cursor == cursor
            && self.verification_attention_reason == attention_reason
    }

    pub(crate) fn stale_notice(&self) -> Option<String> {
        let error = self.refresh_error.as_ref()?;
        let age = self
            .last_successful_refresh
            .map(|at| format!("{} ago", format_refresh_age(at.elapsed())))
            .unwrap_or_else(|| "with no successful refresh yet".into());
        Some(format!(
            "Durable state view is stale ({age}). The last refresh failed: {error}"
        ))
    }

    /// Whether any part of the cached durable view failed to refresh. A stale
    /// projection may remain visible for continuity, but callers must not
    /// treat it as current state for actions that can mutate a migration.
    pub(crate) fn is_stale(&self) -> bool {
        self.refresh_error.is_some()
    }

    #[allow(dead_code)]
    pub(crate) fn durable_revision(&self) -> Option<i64> {
        self.durable_revision
    }

    /// Refresh the UI's durable read model when it is stale or the selected
    /// project changed. Rendering itself never calls SQLite. Returns whether
    /// the snapshot may have changed (false when the refresh was skipped).
    pub(crate) fn refresh(
        &mut self,
        store: &StateStore,
        options: WorkspaceRefreshOptions<'_>,
    ) -> bool {
        let project_id = options.active_project_id.map(str::to_owned);
        let project_changed = project_id.as_deref() != self.snapshot_project_id.as_deref();
        let report_needs_load = options.load_report
            && (!self.verification_loaded
                || self.verification_offset != options.verification_offset
                || self.verification_cursor != options.verification_cursor
                || self.verification_attention_reason != options.verification_attention_reason);
        let runs_need_load = options.load_runs && self.runs_revision != self.project_revision;
        if !project_changed
            && !report_needs_load
            && self
                .refreshed_at
                .is_some_and(|at| at.elapsed() < REFRESH_INTERVAL)
        {
            return false;
        }

        self.refreshed_at = Some(Instant::now());
        let mut refresh_errors = Vec::new();
        let observed_revision = match store.read_model_revision() {
            Ok(revision) => Some(revision),
            Err(error) => {
                refresh_errors.push(format!("read-model revision: {error}"));
                None
            }
        };
        let observed_project_revision =
            project_id
                .as_deref()
                .and_then(|id| match store.project_read_model_revision(id) {
                    Ok(revision) => Some(revision),
                    Err(error) => {
                        refresh_errors.push(format!("project read-model revision: {error}"));
                        None
                    }
                });
        if refresh_can_be_skipped(RefreshSkipState {
            project_changed,
            report_needs_load,
            runs_need_load,
            refresh_error_present: self.refresh_error.is_some(),
            observed_revision,
            durable_revision: self.durable_revision,
            observed_project_revision,
            project_revision: self.project_revision,
            refresh_errors_empty: refresh_errors.is_empty(),
        }) {
            self.refresh_error = None;
            self.last_successful_refresh = Some(Instant::now());
            return false;
        }
        let project_limit = if options.all_projects_loaded {
            usize::MAX
        } else {
            500
        };
        match store.recent_projects(project_limit) {
            Ok(value) => {
                if self.projects != value {
                    self.projects = value;
                    self.projects_revision = self.projects_revision.wrapping_add(1);
                }
            }
            Err(error) => refresh_errors.push(format!("project list: {error}")),
        }

        if project_changed {
            self.reset_project_scope(project_id.clone());
        }

        let Some(project_id) = project_id else {
            if refresh_errors.is_empty() {
                self.durable_revision = observed_revision;
                self.last_successful_refresh = Some(Instant::now());
                self.refresh_error = None;
            } else {
                self.refresh_error = Some(refresh_errors.join("; "));
            }
            return true;
        };

        let project_data_changed = project_changed
            || observed_project_revision != self.project_revision
            || self.project.is_none()
            || self.mailbox_offset != Some(options.mailbox_offset)
            || self.mailbox_cursor != options.mailbox_cursor;
        if project_data_changed {
            match store.project_hold(&project_id) {
                Ok(value) => self.project_hold = value,
                Err(error) => refresh_errors.push(format!("project hold: {error}")),
            }
            match store.project(&project_id) {
                Ok(value) => {
                    self.project = value;
                    if let Some(value) = self.project.as_ref()
                        && !self.projects.iter().any(|item| item.id == value.id)
                    {
                        self.projects.push(core::ProjectListItem {
                            id: value.id.clone(),
                            name: value.name.clone(),
                            source_endpoint: value.source_endpoint.clone(),
                            destination_endpoint: value.destination_endpoint.clone(),
                            phase: value.phase,
                        });
                        self.projects_revision = self.projects_revision.wrapping_add(1);
                    }
                }
                Err(error) => refresh_errors.push(format!("selected project: {error}")),
            }
            match store.mailbox_page(&project_id, options.mailbox_cursor, MAILBOX_PAGE_SIZE) {
                Ok(value) => {
                    self.jobs = value.rows;
                    self.mailbox_first_rowid = value.first_rowid;
                    self.mailbox_last_rowid = value.last_rowid;
                    self.mailbox_offset = Some(options.mailbox_offset);
                    self.mailbox_cursor = options.mailbox_cursor;
                }
                Err(error) => refresh_errors.push(format!("mailboxes: {error}")),
            }
            match store.mailbox_state_counts(&project_id) {
                Ok(value) => self.mailbox_counts = value,
                Err(error) => refresh_errors.push(format!("mailbox counts: {error}")),
            }
            match store.mailbox_attention_reason_counts(&project_id) {
                Ok(value) => self.attention_reason_counts = value,
                Err(error) => refresh_errors.push(format!("attention reason counts: {error}")),
            }
        }
        if options.load_report {
            let page = match options.verification_attention_reason {
                Some(reason) => store.verification_rows_for_attention_reason(
                    &project_id,
                    options.verification_cursor,
                    MAILBOX_PAGE_SIZE,
                    reason,
                ),
                None => store.verification_rows(
                    &project_id,
                    options.verification_cursor,
                    MAILBOX_PAGE_SIZE,
                ),
            };
            match page {
                Ok(value) => {
                    self.verification_rows = value.rows;
                    self.verification_last_rowid = value.last_rowid;
                    self.verification_loaded = true;
                    self.verification_offset = options.verification_offset;
                    self.verification_cursor = options.verification_cursor;
                    self.verification_attention_reason = options.verification_attention_reason;
                }
                Err(error) => refresh_errors.push(format!("verification rows: {error}")),
            }
        }
        if options.load_runs {
            match store.recent_run_list(&project_id, crate::MAX_ACTIVITY_HISTORY_ROWS) {
                Ok(value) => self.runs = value,
                Err(error) => refresh_errors.push(format!("run history: {error}")),
            }
            if refresh_errors.is_empty() {
                self.runs_revision = observed_project_revision;
            }
        }
        if refresh_errors.is_empty() {
            self.durable_revision = observed_revision;
            self.project_revision = observed_project_revision;
            self.last_successful_refresh = Some(Instant::now());
            self.refresh_error = None;
        } else {
            self.refresh_error = Some(refresh_errors.join("; "));
        }
        true
    }
}

impl App {
    pub(crate) fn start_new_migration(&mut self) {
        if self.running() {
            self.set_status(
                "A migration is running; finish or stop it before starting a new workspace.",
                StatusSeverity::Warning,
            );
            return;
        }
        self.set_selected_project_id(None);
        self.workspace_read_only = false;
        self.project_id = None;
        self.job_id = None;
        self.queue.detach();
        self.clear_bulk_selection();
        self.mark_bulk_jobs_changed();
        self.preflight.clear();
        if let Some(cancel) = &self.capability_probe_cancel {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        self.capability_receiver = None;
        self.capability_probe_cancel = None;
        self.capability_probe_request_id = None;
        self.capability_probe_fingerprint = None;
        self.capability_probe_credential_fingerprint = None;
        self.capability_observation_fingerprint = None;
        self.capability_observation_credential_fingerprint = None;
        self.source_capabilities = None;
        self.destination_capabilities = None;
        self.live_auth_proof = None;
        self.live_confirmed = false;
        self.live_confirmation_plan = None;
        self.mailbox_identity_acknowledged = false;
        self.form = Form::default();
        self.active_view = WorkspaceView::Plan;
        self.set_status(
            "New migration workspace ready; configure the endpoints before preflight.",
            StatusSeverity::Info,
        );
    }

    /// Render a paged historical mailbox view from the cached workspace
    /// snapshot. Returning whether the view handled the request keeps the
    /// mutable Mailboxes workspace focused on live/batch actions.
    pub(crate) fn historical_mailbox_view(&mut self, ui: &mut egui::Ui) -> bool {
        if !self.workspace_read_only {
            return false;
        }
        if self.active_project_id().is_none() || self.ui_snapshot.project.is_none() {
            ui.label(
                self.language
                    .message("ui.no-historical-project-is-selected"),
            );
            return true;
        }
        let colors = self.theme_colors();
        let page_len = self.ui_snapshot.jobs.len();
        let requested = self.snapshot_refresh_options();
        let page_loaded = self
            .ui_snapshot
            .shows_mailbox_page(requested.mailbox_offset, requested.mailbox_cursor);
        let total_jobs = self.ui_snapshot.mailbox_counts.total;
        ui.label(
            RichText::new(format!(
                "Showing {}–{} of {total_jobs} durable mailbox record(s) · read-only",
                self.historical_mailbox_offset + 1,
                (self.historical_mailbox_offset as usize + page_len).min(total_jobs)
            ))
            .strong()
            .family(crate::ui::fonts::medium()),
        );
        let jobs = &self.ui_snapshot.jobs;
        egui::ScrollArea::vertical().max_height(520.0).show_rows(
            ui,
            32.0,
            jobs.len(),
            |ui, rows| {
                egui::Grid::new("historical_mailboxes")
                    .striped(true)
                    .show(ui, |ui| {
                        if rows.start == 0 {
                            crate::ui::table_header(
                                ui,
                                self.language.message("ui.source-0e570ca6"),
                            );
                            crate::ui::table_header(
                                ui,
                                self.language.message("ui.destination-293d404a"),
                            );
                            crate::ui::table_header(ui, self.language.message("ui.state-a3b50c47"));
                            ui.end_row();
                        }
                        for index in rows {
                            let job = &jobs[index];
                            ui.label(&job.source_mailbox);
                            ui.label(&job.destination_mailbox);
                            let (badge, color) = job_state_badge(&job.state, colors);
                            crate::ui::status_label(ui, self.language.text(badge), color);
                            ui.end_row();
                        }
                    });
            },
        );
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.historical_mailbox_offset > 0 && page_loaded,
                    egui::Button::new(self.language.message("ui.previous-200")),
                )
                .clicked()
            {
                self.historical_mailbox_offset = self.historical_mailbox_offset.saturating_sub(200);
                self.historical_mailbox_cursor =
                    self.historical_mailbox_cursor_stack.pop().flatten();
                self.refresh_ui_snapshot_now();
            }
            if ui
                .add_enabled(
                    page_loaded && self.historical_mailbox_offset as usize + page_len < total_jobs,
                    egui::Button::new(self.language.message("ui.next-200")),
                )
                .clicked()
            {
                if let Some(last_rowid) = self.ui_snapshot.mailbox_last_rowid {
                    self.historical_mailbox_cursor_stack
                        .push(self.historical_mailbox_cursor);
                    self.historical_mailbox_cursor = Some(last_rowid);
                }
                self.historical_mailbox_offset = self.historical_mailbox_offset.saturating_add(200);
                self.refresh_ui_snapshot_now();
            }
        });
        true
    }

    fn refresh_project_filter_cache(&mut self) {
        let query = self.project_search.trim().to_owned();
        let source_revision = self.ui_snapshot.projects_revision;
        if self.project_filter_query == query
            && self.project_filter_source_revision == source_revision
        {
            return;
        }

        self.project_filter_query = query.clone();
        self.project_filter_source_revision = source_revision;
        filter_project_indices(
            &self.ui_snapshot.projects,
            &query,
            &mut self.project_visible_indices,
        );
    }

    pub(crate) fn projects_dialog(&mut self, ctx: &egui::Context) {
        if !self.projects_open {
            return;
        }
        self.refresh_project_filter_cache();
        let mut open = self.projects_open;
        let mut selected_project = None;
        let mut new_migration_requested = false;
        crate::ui::dialog_window(ctx, self.language.message("ui.projects"), 760.0)
            .open(&mut open)
            .default_height(520.0)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.heading(self.language.message("ui.migration-projects"));
                ui.label(RichText::new(self.language.message("ui.select-a-durable-project-to-make-it-the-workspace-for-reports-mailboxes-act-cee37f439c")).color(self.theme_colors().text_secondary));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let field_label = ui.label(self.language.message("ui.search"));
                    crate::ui::LabelledField::link_label(&ui.add(crate::ui::field(&mut self.project_search)
                        .hint_text(self.language.message("ui.project-name-source-or-destination"))
                        .desired_width(320.0)), &field_label);
                });
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        self.language
                            .count_message(self.project_visible_indices.len() as u64, "ui.project-s", "ui.project-s-one"),
                    )
                    .color(self.theme_colors().text_secondary),
                );
                egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                    egui::Grid::new("project_browser").striped(true).show(ui, |ui| {
                        crate::ui::table_header(ui, self.language.message("ui.project-98595978"));
                        crate::ui::table_header(ui, self.language.message("ui.phase"));
                        crate::ui::table_header(ui, self.language.message("ui.source-0e570ca6"));
                        crate::ui::table_header(ui, self.language.message("ui.destination-293d404a"));
                        ui.end_row();
                        for &index in &self.project_visible_indices {
                            let project = &self.ui_snapshot.projects[index];
                            let selected = self.selected_project_id.as_deref() == Some(project.id.as_str());
                            if ui.selectable_label(selected, &project.name).clicked() {
                                selected_project = Some(project.id.clone());
                            }
                            ui.label(self.language.text(format_phase_name(project.phase)));
                            ui.label(&project.source_endpoint);
                            ui.label(&project.destination_endpoint);
                            ui.end_row();
                        }
                    });
                });
                ui.add_space(8.0);
                if ui.button(self.language.message("ui.new-migration-plan")).clicked() {
                    new_migration_requested = true;
                }
            });
        if let Some(project_id) = selected_project {
            self.select_workspace_project(project_id);
            open = false;
        }
        if new_migration_requested {
            self.start_new_migration();
            open = false;
        }
        self.projects_open = open && self.projects_open;
    }
}

fn format_refresh_age(age: Duration) -> String {
    let seconds = age.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / 3_600)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RefreshSkipState, WorkspaceSnapshot, filter_project_indices, preferred_project_id,
        refresh_can_be_skipped,
    };
    use crate::core::{Phase, ProjectListItem};

    #[test]
    fn project_filter_matches_name_and_endpoints_without_copying_rows() {
        let projects = vec![
            ProjectListItem {
                id: "one".into(),
                name: "Acme migration".into(),
                source_endpoint: "imap.acme.test".into(),
                destination_endpoint: "mail.example.test".into(),
                phase: Phase::Discovery,
            },
            ProjectListItem {
                id: "two".into(),
                name: "Contoso migration".into(),
                source_endpoint: "old.contoso.test".into(),
                destination_endpoint: "mail.example.test".into(),
                phase: Phase::Preflight,
            },
        ];
        let mut visible = vec![99];

        filter_project_indices(&projects, "ACME", &mut visible);
        assert_eq!(visible, vec![0]);
        filter_project_indices(&projects, "CONTOSO.TEST", &mut visible);
        assert_eq!(visible, vec![1]);
        filter_project_indices(&projects, "", &mut visible);
        assert_eq!(visible, vec![0, 1]);
    }

    #[test]
    fn active_run_project_takes_precedence_over_workspace_selection() {
        assert_eq!(
            preferred_project_id(
                Some("active"),
                Some("selected"),
                Some("single"),
                Some("batch"),
            ),
            Some("active")
        );
        assert_eq!(
            preferred_project_id(None, Some("selected"), Some("single"), Some("batch")),
            Some("selected")
        );
        assert_eq!(
            preferred_project_id(None, None, Some("single"), Some("batch")),
            Some("batch")
        );
    }

    #[test]
    fn fresh_snapshot_has_no_stale_notice() {
        let snapshot = WorkspaceSnapshot::default();
        assert!(!snapshot.is_stale());
        assert!(snapshot.stale_notice().is_none());
    }

    #[test]
    fn failed_refresh_is_explicitly_stale_even_when_old_data_is_retained() {
        let snapshot = WorkspaceSnapshot {
            refresh_error: Some("database is busy".into()),
            ..WorkspaceSnapshot::default()
        };
        assert!(snapshot.is_stale());
        let notice = snapshot.stale_notice().unwrap();
        assert!(notice.contains("no successful refresh yet"));
        assert!(notice.contains("database is busy"));
    }

    #[test]
    fn failed_refresh_cannot_be_skipped_when_revisions_are_unchanged() {
        assert!(!refresh_can_be_skipped(RefreshSkipState {
            project_changed: false,
            report_needs_load: false,
            runs_need_load: false,
            refresh_error_present: true,
            observed_revision: Some(7),
            durable_revision: Some(7),
            observed_project_revision: Some(11),
            project_revision: Some(11),
            refresh_errors_empty: true,
        },));
        assert!(refresh_can_be_skipped(RefreshSkipState {
            project_changed: false,
            report_needs_load: false,
            runs_need_load: false,
            refresh_error_present: false,
            observed_revision: Some(7),
            durable_revision: Some(7),
            observed_project_revision: Some(11),
            project_revision: Some(11),
            refresh_errors_empty: true,
        },));
    }
}
