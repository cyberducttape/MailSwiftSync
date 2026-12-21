//! Batch workspace actions owned by the UI layer.
//!
//! Durable admission and worker policy remain in `controller`; this module
//! only translates an admitted batch into the presentation state needed by
//! the egui shell.

use crate::App;
use crate::controller::{
    BatchActionPlan, BatchActionPlanBuilder, BatchActionRow, BatchExecutionMode, BulkRetryScope,
    BulkStateSet,
};
use crate::ui::WorkspaceView;
use crate::ui::job_state_badge;
use crate::ui::status::recommended_workspace_action;
use eframe::egui::{self, RichText};
use egui_extras::{Column, TableBuilder};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OperatorActionColumn {
    Compact,
    FullText,
}

fn operator_action_column(table_width: f32) -> OperatorActionColumn {
    if table_width >= 1100.0 {
        OperatorActionColumn::FullText
    } else {
        OperatorActionColumn::Compact
    }
}

impl App {
    pub(crate) fn current_batch_action_plan(
        &self,
        execution_mode: BatchExecutionMode,
        retry_scope: BulkRetryScope,
    ) -> BatchActionPlan {
        // Stream the durable queue; only selected rows enter the plan. The
        // durable state (not the presented one) is what admission evaluates,
        // so both compute the same identity. Selected IDs missing from the
        // queue stay in the plan with no durable state so they cannot
        // disappear from a safety confirmation.
        let mut builder = BatchActionPlanBuilder::new(
            retry_scope,
            self.effective_batch_profile().batch_concurrency,
            execution_mode,
        );
        if let Some(project_id) = self.queue.project_id() {
            if self.bulk_all_selected {
                if let Err(error) = self.store.queue_scan(project_id, |row| {
                    if !self.bulk_is_selected(&row.id) {
                        return;
                    }
                    builder.add(BatchActionRow {
                        id: &row.id,
                        selected: true,
                        visible: self.queue.is_visible(row.rowid),
                        durable_state: Some(&row.durable_state),
                        destructive: row.destructive,
                    });
                }) {
                    builder.fail_closed(
                        self.bulk_selection_count(),
                        format!("Could not read the durable selection; batch confirmation is blocked: {error}"),
                    );
                }
            } else {
                match self.store.queue_plans(
                    project_id,
                    &self.bulk_selected_ids.iter().cloned().collect::<Vec<_>>(),
                ) {
                    Ok(rows) => {
                        let found = rows
                            .iter()
                            .map(|row| row.id.clone())
                            .collect::<std::collections::HashSet<_>>();
                        for row in rows {
                            builder.add(BatchActionRow {
                                id: &row.id,
                                selected: true,
                                visible: self.queue.is_visible(row.rowid),
                                durable_state: Some(&row.state),
                                destructive: row.destructive,
                            });
                        }
                        for id in self
                            .bulk_selected_ids
                            .iter()
                            .filter(|id| !found.contains(*id))
                        {
                            builder.add(BatchActionRow {
                                id,
                                selected: true,
                                visible: false,
                                durable_state: None,
                                destructive: false,
                            });
                        }
                    }
                    Err(error) => builder.fail_closed(
                        self.bulk_selection_count(),
                        format!("Could not read the durable selection; batch confirmation is blocked: {error}"),
                    ),
                }
            }
        } else if self.bulk_selection_count() > 0 {
            builder.fail_closed(
                self.bulk_selection_count(),
                "Could not identify the durable queue; batch confirmation is blocked.".to_owned(),
            );
        }
        builder.finish()
    }

    /// Recompute the cached selection projection after selection, queue, or
    /// state changes. Selections can cover all 100k rows, so the drawer and
    /// the Overview share this instead of each scanning the selection.
    pub(crate) fn refresh_bulk_selection_view(&mut self) {
        if !self.bulk_selection_view_dirty {
            return;
        }
        if self.queue_read_worker_required {
            self.refresh_bulk_filter_cache();
            if !self.queue.current_filter_matches(
                &self.bulk_search,
                &self.bulk_state_filter,
                self.bulk_selection_is_empty(),
            ) {
                return;
            }
            if let Some(error) = self.queue.selection_projection_error().map(str::to_owned) {
                self.keep_stale_bulk_selection(error);
                return;
            }
            let mut selected_ids = self.bulk_selected_ids.iter().cloned().collect::<Vec<_>>();
            selected_ids.sort();
            if !self
                .queue
                .selection_projection_matches(&selected_ids, self.bulk_all_selected)
            {
                return;
            }
            if let Some(summary) = self.queue.selection_projection() {
                self.bulk_selection_view = SelectionView {
                    rows: if self.bulk_all_selected && self.bulk_selection_count() > 1 {
                        Vec::new()
                    } else {
                        summary.selected_rowids.clone()
                    },
                    selected_loaded: summary.selected_loaded,
                    ready: summary.ready,
                    review: summary.review,
                    live_eligible: summary.live_eligible,
                    delta_eligible: summary.delta_eligible,
                    visible: if self.queue.is_unfiltered_paged() {
                        summary.selected_loaded
                    } else {
                        summary.visible
                    },
                };
                self.bulk_selection_view_dirty = false;
                self.bulk_selection_retry_at = None;
                self.bulk_selection_error = None;
            }
            return;
        }
        if self
            .bulk_selection_retry_at
            .is_some_and(|retry_at| std::time::Instant::now() < retry_at)
        {
            return;
        }
        self.refresh_bulk_filter_cache();
        if let Some(error) = self.queue.filter_error().map(str::to_owned) {
            self.keep_stale_bulk_selection(error);
            return;
        }
        let mut view = SelectionView::default();
        // Compact select-all keeps no per-row list.
        let compact_all = self.bulk_all_selected && self.bulk_selection_count() > 1;
        if let Some(project_id) = self.queue.project_id() {
            let all_rows_visible = self.queue.is_unfiltered_paged();
            match self.store.queue_selection_summary(
                project_id,
                &self.bulk_selected_ids.iter().cloned().collect::<Vec<_>>(),
                self.bulk_all_selected,
                self.queue.visible(),
            ) {
                Ok(summary) => {
                    if !compact_all {
                        view.rows = summary.selected_rowids;
                    }
                    view.selected_loaded = summary.selected_loaded;
                    view.ready = summary.ready;
                    view.review = summary.review;
                    view.live_eligible = summary.live_eligible;
                    view.delta_eligible = summary.delta_eligible;
                    view.visible = if all_rows_visible {
                        summary.selected_loaded
                    } else {
                        summary.visible
                    };
                }
                Err(error) => return self.keep_stale_bulk_selection(error.to_string()),
            }
        }
        self.bulk_selection_view = view;
        self.bulk_selection_view_dirty = false;
        self.bulk_selection_retry_at = None;
        self.bulk_selection_error = None;
    }

    pub(crate) fn keep_stale_bulk_selection(&mut self, error: String) {
        const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
        self.bulk_selection_error = Some(error.clone());
        self.bulk_message = self
            .language
            .message("ui.selection-summary-refresh-failed")
            .replace("{error}", &error);
        self.bulk_selection_retry_at = Some(std::time::Instant::now() + RETRY_DELAY);
        // Keep dirty set so the next bounded retry runs automatically.
        self.bulk_selection_view_dirty = true;
    }

    /// The first selected job ID in queue order.
    pub(crate) fn first_selected_job_id(&self) -> Option<String> {
        let project_id = self.queue.project_id()?;
        if self.bulk_all_selected {
            self.store
                .first_queue_job_excluding(project_id, &self.bulk_selected_ids)
                .ok()
                .flatten()
        } else {
            self.store
                .first_queue_job_in(project_id, &self.bulk_selected_ids)
                .ok()
                .flatten()
        }
    }

    pub(crate) fn mailbox_view(&mut self, ui: &mut egui::Ui) {
        if crate::bulk_import::plaintext_secret_import_enabled() {
            ui.colored_label(
                self.theme_colors().danger,
                self.language
                    .message("ui.plaintext-import-capability-warning"),
            );
            ui.add_space(6.0);
        }
        let colors = self.theme_colors();
        crate::ui::page_header(
            ui,
            self.language.message("ui.mailboxes-b23105d5"),
            self.language
                .text("Review, filter, select, and operate on customer mailboxes."),
        );
        if self.historical_mailbox_view(ui) {
            return;
        }
        // Import results, start blocks, and queue-tool outcomes.
        if !self.bulk_message.is_empty() {
            crate::ui::card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(&self.bulk_message).color(colors.text_primary));
                    if self.batch_admission_receiver.is_some()
                        && ui.button(self.language.text("Cancel admission")).clicked()
                        && let Some(cancel) = &self.batch_admission_cancel
                    {
                        cancel.store(true, std::sync::atomic::Ordering::Release);
                        self.bulk_message =
                            self.language.text("Cancelling batch admission…").into();
                    }
                    if ui
                        .small_button(self.language.message("ui.dismiss"))
                        .clicked()
                    {
                        self.bulk_message.clear();
                    }
                });
            });
            ui.add_space(8.0);
        }
        if self.queue.is_empty() {
            crate::ui::card(ui, |ui| {
                ui.label(
                    RichText::new(self.language.message("ui.no-bulk-mailbox-list-loaded"))
                        .size(17.0)
                        .strong()
                        .family(crate::ui::fonts::semibold()),
                );
                ui.label(
                    self.language
                        .text("A single mailbox can be configured from the migration plan."),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let import_available = crate::ui::mailbox_import_available(
                        self.running(),
                        self.bulk_import_receiver.is_some(),
                    );
                    let import = ui
                        .add_enabled_ui(import_available, |ui| {
                            crate::ui::primary_button(
                                ui,
                                self.language.message("ui.import-csv-xlsx"),
                            )
                        })
                        .inner
                        .on_disabled_hover_text(
                            self.language
                                .message("ui.mailbox-import-unavailable-during-operation"),
                        );
                    if import.clicked() {
                        self.choose_bulk_import();
                    }
                    if ui
                        .button(self.language.message("ui.open-migration-plan-0342a28e"))
                        .clicked()
                    {
                        self.active_view = WorkspaceView::Plan;
                    }
                });
                ui.label(
                    RichText::new(
                        self.language
                            .text("CSV or XLSX only; legacy .xls files must be converted first."),
                    )
                    .size(12.0)
                    .color(colors.text_secondary),
                );
            });
        } else {
            self.refresh_bulk_filter_cache();
            if let Some(error) = self.queue.filter_error().map(str::to_owned) {
                self.queue_unavailable_card(ui, "Mailbox filtering unavailable", &error);
                return;
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(
                        self.language
                            .text("{} mailbox jobs in scope")
                            .replace("{}", &self.queue.len().to_string()),
                    )
                    .strong().family(crate::ui::fonts::medium()),
                );
                if ui
                    .add_enabled(
                        crate::ui::mailbox_import_available(
                            self.running(),
                            self.bulk_import_receiver.is_some(),
                        ),
                        egui::Button::new(self.language.message("ui.import-csv-xlsx")),
                    )
                    .on_disabled_hover_text(self.language.message(
                        "ui.mailbox-import-unavailable-during-operation",
                    ))
                    .clicked()
                {
                    self.choose_bulk_import();
                }
                if ui
                    .add_enabled(
                        !self.bulk_selection_is_empty(),
                        egui::Button::new(self.language.message("ui.export-selected-set")),
                    )
                    .on_hover_text(self.language.text(
                        "Writes the selected rows as JSON without credentials or engine options.",
                    ))
                    .clicked()
                {
                    self.bulk_message = match self.export_bulk_selection() {
                        Ok(()) => self
                            .language
                            .text("Selected batch rows exported without credentials or engine options.")
                            .to_owned(),
                        Err(error) => error,
                    };
                }
                if ui
                    .add_enabled(
                        !self.running(),
                        egui::Button::new(self.language.message("ui.clear-queue")),
                    )
                    .clicked()
                {
                    self.bulk_clear_confirm_open = true;
                }
            });
            // One queue scan serves the selection counts and queue health.
            self.refresh_bulk_selection_view();
            let summary = match self.bulk_queue_summary() {
                Ok(summary) => summary,
                Err(error) => {
                    self.queue_unavailable_card(ui, "Queue status unavailable", &error);
                    return;
                }
            };
            crate::ui::card(ui, |ui| {
                crate::ui::section_label(ui, self.language.message("ui.queue-health"));
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    for (count, label, color) in [
                        (summary.imported, "{} imported", colors.text_secondary),
                        (summary.queued, "{} queued", colors.text_secondary),
                        (summary.preflight, "{} preflight", colors.info),
                        (summary.ready, "{} ready", colors.info),
                        (summary.running, "{} running", colors.info),
                        (summary.verified, "{} verified", colors.success),
                    ] {
                        crate::ui::pill(
                            ui,
                            &self.language.text(label).replace("{}", &count.to_string()),
                            color,
                        );
                    }
                    if summary.attention > 0 {
                        crate::ui::pill(
                            ui,
                            &self
                                .language
                                .text("{} attention")
                                .replace("{}", &summary.attention.to_string()),
                            colors.warning,
                        );
                    }
                    if summary.failed > 0 {
                        crate::ui::pill(
                            ui,
                            &self
                                .language
                                .text("{} failed")
                                .replace("{}", &summary.failed.to_string()),
                            colors.danger,
                        );
                    }
                    if summary.delta_required > 0 {
                        crate::ui::pill(
                            ui,
                            &self
                                .language
                                .text("{} delta required")
                                .replace("{}", &summary.delta_required.to_string()),
                            colors.warning,
                        );
                    }
                    let unresolved = summary.unresolved();
                    crate::ui::pill(
                        ui,
                        &self
                            .language
                            .text("{} unresolved")
                            .replace("{}", &unresolved.to_string()),
                        if unresolved == 0 {
                            colors.success
                        } else {
                            colors.danger
                        },
                    );
                });
                ui.add_space(2.0);
                ui.label(RichText::new(self.language.message("ui.use-the-state-filter-and-select-visible-to-act-on-a-focused-set-live-execut-0cd48b4754")).small().color(colors.text_secondary));
            });
            ui.add_space(12.0);
            self.batch_workflow_card(ui, &summary);
            ui.add_space(12.0);
            egui::CollapsingHeader::new(self.language.text("Operator tools"))
                .id_salt("mailbox_operator_tools")
                .default_open(false)
                .show(ui, |ui| {
                    self.queue_settings_card(ui);
                });
            ui.add_space(12.0);
            let mut selection_changed = false;
            ui.horizontal_wrapped(|ui| {
                let field_label = ui.label(self.language.message("ui.search"));
                crate::ui::LabelledField::link_label(
                    &ui.add(
                        crate::ui::field(&mut self.bulk_search)
                            .hint_text(self.language.message("ui.mailbox-host-or-user"))
                            .desired_width(220.0),
                    ),
                    &field_label,
                );
                // One list drives both the options and the selected label, so
                // a filter set elsewhere (a command-center bucket) is named.
                let state_options: [(&str, &str); 14] = [
                    ("all", self.language.text("All states")),
                    (
                        "needs_attention",
                        self.language.message("ui.bucket-needs-attention"),
                    ),
                    ("retrying", self.language.message("ui.bucket-retrying")),
                    ("migrating", self.language.message("ui.bucket-migrating")),
                    ("waiting", self.language.message("ui.bucket-waiting")),
                    ("completed", self.language.message("ui.bucket-completed")),
                    ("imported", self.language.text("Imported")),
                    ("ready", self.language.text("Ready")),
                    ("attention", self.language.text("Attention")),
                    ("failed", self.language.text("Failed")),
                    ("delta_required", self.language.text("Delta required")),
                    (
                        "verification_difference",
                        self.language.message("ui.state-verification-difference"),
                    ),
                    ("verified", self.language.text("Verified")),
                    (
                        "verified_with_exceptions",
                        self.language.text("Verified with exceptions"),
                    ),
                ];
                let selected_label = state_options
                    .iter()
                    .find(|(value, _)| *value == self.bulk_state_filter)
                    .map_or(self.bulk_state_filter.as_str(), |(_, label)| label);
                let state_filter = egui::ComboBox::from_id_salt("mailbox_state_filter")
                    .selected_text(selected_label.to_owned())
                    .show_ui(ui, |ui| {
                        for (value, label) in state_options {
                            ui.selectable_value(&mut self.bulk_state_filter, value.into(), label);
                        }
                    });
                crate::ui::name_control(
                    &state_filter.response,
                    self.language.text("Mailbox state filter"),
                );
                if ui
                    .button(self.language.message("ui.select-visible"))
                    .clicked()
                {
                    // Use the same cached filter the table renders, so the
                    // selection is exactly the rows on screen.
                    self.refresh_bulk_filter_cache();
                    if self.queue.visible_count() == self.queue.len() {
                        self.select_all_bulk_rows();
                    } else {
                        self.bulk_all_selected = false;
                        if let Some(project_id) = self.queue.project_id() {
                            match self
                                .queue
                                .materialize_visible(&self.store)
                                .and_then(|rowids| {
                                    self.store.queue_rows(project_id, &rowids).map_err(|error| {
                                        format!("Could not read visible mailbox rows: {error}")
                                    })
                                }) {
                                Ok(rows) => {
                                    self.bulk_selected_ids =
                                        rows.into_iter().map(|row| row.id).collect();
                                }
                                Err(error) => self.bulk_message = error,
                            }
                        } else {
                            self.bulk_selected_ids.clear();
                        }
                        self.bulk_selection_view_dirty = true;
                    }
                    selection_changed = true;
                }
                if ui
                    .button(self.language.message("ui.select-unresolved"))
                    .clicked()
                {
                    self.select_bulk_state_set(BulkStateSet::Unresolved);
                    selection_changed = true;
                }
                if ui
                    .button(self.language.message("ui.select-attention"))
                    .clicked()
                {
                    self.select_bulk_state_set(BulkStateSet::Attention);
                    selection_changed = true;
                }
                if ui
                    .button(self.language.message("ui.clear-selection"))
                    .clicked()
                {
                    self.clear_bulk_selection();
                    selection_changed = true;
                }
            });
            // Rebuild normalized search values and filtered indices only when
            // the queue, query, or state filter changes. The table still
            // virtualizes row widgets without doing a full filter pass on
            // every repaint.
            // The shell computed the selection view before drawing the review
            // drawer; recompute only if this frame changed the selection or
            // the filter, and repaint so the drawer catches up.
            if self.refresh_bulk_filter_cache() || selection_changed {
                self.refresh_bulk_selection_view();
                ui.ctx().request_repaint();
            }
            if let Some(error) = self.queue_read_error.clone() {
                self.queue_unavailable_card(ui, "Mailbox queue read unavailable", &error);
                return;
            }
            if self.queue_read_worker_required
                && !self.queue.current_filter_matches(
                    &self.bulk_search,
                    &self.bulk_state_filter,
                    self.bulk_selection_is_empty(),
                )
            {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(self.language.message("ui.loading-mailbox-queue"));
                });
                return;
            }
            if let Some(error) = self.queue.filter_error().map(str::to_owned) {
                self.queue_unavailable_card(ui, "Mailbox filtering unavailable", &error);
                return;
            }
            let visible_count = self.queue.visible_count();
            let visible_and_selected = self.bulk_selection_view.visible;
            // Selected IDs no longer in the queue count as hidden too.
            let hidden_selected = self
                .bulk_selection_count()
                .saturating_sub(visible_and_selected);

            // "visible" alone read as the number of rows on screen; the
            // middle figure is selected rows that the current filter shows.
            let status_text = self
                .language
                .message("ui.selection-summary")
                .replace("{selected}", &self.bulk_selection_count().to_string())
                .replace("{shown}", &visible_and_selected.to_string())
                .replace("{hidden}", &hidden_selected.to_string());

            let has_selection = !self.bulk_selection_is_empty();
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(status_text).color(self.theme_colors().text_secondary));
                if has_selection {
                    let review_label = self
                        .language
                        .text("Review selected ({})")
                        .replace("{}", &self.bulk_selection_count().to_string());
                    let review_clicked = ui.small_button(review_label).clicked();
                    let actions_clicked = ui
                        .small_button(self.language.message("ui.actions-toggle-inspector"))
                        .clicked();
                    if review_clicked || actions_clicked {
                        self.bulk_inspector_open = !self.bulk_inspector_open;
                    }
                    if ui
                        .small_button(
                            self.language
                                .message("ui.wave-create-button")
                                .replace("{}", &self.bulk_selection_count().to_string()),
                        )
                        .clicked()
                    {
                        self.waves.creating = true;
                        self.waves.message = None;
                    }
                }
            });
            self.wave_create_form(ui);
            if let Some(wave) = self.selected_wave() {
                ui.label(
                    RichText::new(
                        self.language
                            .message("ui.wave-selection-active")
                            .replace("{}", &wave.settings.name),
                    )
                    .color(self.theme_colors().info),
                );
            }
            if hidden_selected > 0 {
                ui.label(
                    RichText::new(
                        self.language
                            .count_message(hidden_selected as u64, "ui.mailbox-es-are-selected-but-hidden-by-the-current-filter-they-will-still-be-c678bb6765", "ui.mailbox-es-are-selected-but-hidden-by-the-current-filter-they-will-still-be-c678bb6765-one"),
                    )
                    .color(self.theme_colors().warning),
                );
            }
            let mut open_assessment = None;
            if has_selection && self.bulk_inspector_open && !self.bulk_inspector_side_panel {
                crate::ui::card(ui, |ui| {
                    open_assessment = self.selection_review_drawer(ui);
                });
            }
            let selected_count = self.bulk_selection_count();
            let live_count = self.bulk_selection_view.live_eligible;
            let delta_count = self.bulk_selection_view.delta_eligible;
            let mut run_preflight = false;
            let mut run_live = false;
            let mut run_delta = false;
            let mut review_selected = false;
            if has_selection && self.bulk_inspector_open {
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            has_selection && !self.running(),
                            egui::Button::new(
                                self.language
                                    .text("Run preflight ({})")
                                    .replace("{}", &selected_count.to_string()),
                            ),
                        )
                        .clicked()
                    {
                        run_preflight = true;
                    }
                    let live_enabled = live_count > 0 && !self.running();
                    let live_label = RichText::new(
                        self.language
                            .text("Run live migration ({})")
                            .replace("{}", &live_count.to_string()),
                    );
                    if ui
                        .add_enabled(
                            live_enabled,
                            egui::Button::new(live_label).fill(ui.visuals().widgets.active.bg_fill),
                        )
                        .clicked()
                    {
                        run_live = true;
                    }
                    if ui
                        .add_enabled(
                            delta_count > 0 && !self.running(),
                            egui::Button::new(
                                self.language
                                    .text("Run final delta ({})")
                                    .replace("{}", &delta_count.to_string()),
                            ),
                        )
                        .clicked()
                    {
                        run_delta = true;
                    }
                    if ui
                        .add_enabled(
                            // Rows only have verification records once a run
                            // has examined them.
                            self.bulk_selection_count() == 1 && self.queue.project_id().is_some(),
                            egui::Button::new(self.language.message("ui.review-verification")),
                        )
                        .clicked()
                    {
                        review_selected = true;
                    }
                });
            }
            if has_selection && self.bulk_inspector_open && live_count < selected_count {
                let ineligible = selected_count - live_count;
                ui.label(
                    RichText::new(self.language.count_message(
                        ineligible as u64,
                        "ui.selected-mailbox-es-are-unavailable-for-live-migration",
                        "ui.selected-mailbox-es-are-unavailable-for-live-migration-one",
                    ))
                    .color(self.theme_colors().text_secondary),
                );
            }
            if has_selection && self.bulk_inspector_open && delta_count < selected_count {
                let ineligible = selected_count - delta_count;
                ui.label(
                    RichText::new(self.language.count_message(
                        ineligible as u64,
                        "ui.selected-mailbox-es-are-not-marked-as-requiring-a-final-delta",
                        "ui.selected-mailbox-es-are-not-marked-as-requiring-a-final-delta-one",
                    ))
                    .color(self.theme_colors().text_secondary),
                );
            }
            if run_preflight {
                self.bulk_mode = BatchExecutionMode::Preflight;
                self.bulk_retry_scope = BulkRetryScope::All;
                self.start_bulk();
            } else if run_live {
                self.bulk_mode = BatchExecutionMode::Live;
                self.bulk_retry_scope = BulkRetryScope::All;
                self.start_bulk();
            } else if run_delta {
                self.bulk_mode = BatchExecutionMode::Live;
                self.bulk_retry_scope = BulkRetryScope::DeltaRequired;
                self.start_bulk();
            } else if review_selected && let Some(job_id) = self.first_selected_job_id() {
                self.job_id = Some(job_id);
                self.active_view = WorkspaceView::Verification;
            }
            if let Some(job_id) = open_assessment {
                self.job_id = Some(job_id);
                self.active_view = WorkspaceView::Verification;
            }
            ui.add_space(8.0);
            // Rows are read from the ledger on demand. Prefetch around the
            // range shown last frame; the default unfiltered view pages row
            // IDs from SQLite instead of materializing all 100k IDs.
            let (prefetch_start, prefetch_end) = {
                let (start, end) = self.bulk_rendered_range;
                let start = start.saturating_sub(64).min(visible_count);
                let end = end
                    .saturating_add(64)
                    .max(start.saturating_add(64))
                    .min(visible_count);
                (start, end)
            };
            let prefetch = if self.queue_read_worker_required {
                self.queue
                    .cached_visible_page(prefetch_start..prefetch_end)
                    .unwrap_or_default()
            } else {
                self.queue
                    .visible_page(&self.store, prefetch_start..prefetch_end)
                    .unwrap_or_else(|error| {
                        self.bulk_message = error;
                        Vec::new()
                    })
            };
            if !self.queue_read_worker_required
                && let Err(error) = self.queue.load(&self.store, &prefetch)
            {
                self.bulk_message = error;
            }
            let page_rowids = std::cell::RefCell::new((prefetch_start, prefetch));
            let rendered = std::cell::Cell::new((usize::MAX, 0_usize));
            let missing = std::cell::RefCell::new(Vec::new());
            let table_width = ui.available_width();
            let show_endpoints = table_width >= 760.0;
            let action_column = operator_action_column(table_width);
            let show_operator_action = action_column == OperatorActionColumn::FullText;
            // An auto column only grows to its content after the remainder
            // columns have claimed the width, which pushed long badges past
            // the panel edge. Reserve the widest badge in this language.
            let badge_size = egui::TextStyle::Body.resolve(ui.style()).size;
            let state_width = crate::ui::status::JOB_BADGE_STATES
                .iter()
                .map(|state| {
                    let (badge, color) = job_state_badge(state, colors);
                    let text = crate::ui::status_text(self.language.text(badge), color, badge_size);
                    ui.fonts_mut(|fonts| fonts.layout_job(text).size().x)
                })
                .fold(96.0_f32, f32::max)
                + 4.0;
            // Resizable columns draw permanent dividers in the border colour;
            // soften them so rows read as rows, not a spreadsheet grid.
            let divider = ui.visuals().widgets.noninteractive.bg_stroke;
            ui.visuals_mut().widgets.noninteractive.bg_stroke.color =
                divider.color.gamma_multiply(0.35);
            let mut table = TableBuilder::new(ui)
                .striped(true)
                .resizable(true)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::auto())
                .column(Column::remainder().at_least(120.0).clip(true));
            if show_endpoints {
                table = table
                    .column(Column::remainder().at_least(110.0).clip(true))
                    .column(Column::remainder().at_least(110.0).clip(true));
            }
            table = table.column(Column::initial(state_width).at_least(96.0).clip(true));
            if show_operator_action {
                table = table.column(Column::remainder().at_least(90.0).clip(true));
            } else {
                table = table.column(Column::initial(32.0).at_least(28.0).clip(true));
            }
            table
                .header(32.0, |mut header| {
                    let mut labels = vec!["", "Mailbox"];
                    if show_endpoints {
                        labels.extend(["Source", "Destination"]);
                    }
                    labels.push("State");
                    if show_operator_action {
                        labels.push("Operator action");
                    } else {
                        labels.push("");
                    }
                    for label in labels {
                        header.col(|ui| {
                            crate::ui::table_header(ui, self.language.text(label));
                        });
                    }
                })
                .body(|body| {
                    body.rows(42.0, visible_count, |mut row| {
                        let position = row.index();
                        let (start, end) = rendered.get();
                        rendered.set((start.min(position), end.max(position + 1)));
                        let rowid = {
                            let mut page = page_rowids.borrow_mut();
                            let page_end = page.0.saturating_add(page.1.len());
                            if position < page.0 || position >= page_end {
                                let start = position.saturating_sub(16);
                                let end = start.saturating_add(64).min(visible_count);
                                let page_result = if self.queue_read_worker_required {
                                    self.queue
                                        .cached_visible_page(start..end)
                                        .ok_or_else(|| "page is still loading".to_owned())
                                } else {
                                    self.queue.visible_page(&self.store, start..end)
                                };
                                match page_result {
                                    Ok(rowids) => *page = (start, rowids),
                                    Err(_) if self.queue_read_worker_required => {
                                        page.0 = position;
                                        page.1.clear();
                                    }
                                    Err(error) => {
                                        self.bulk_message = error;
                                        page.0 = position;
                                        page.1.clear();
                                    }
                                }
                            }
                            let Some(rowid) = page.1.get(position.saturating_sub(page.0)).copied()
                            else {
                                row.col(|ui| {
                                    ui.spinner();
                                });
                                return;
                            };
                            rowid
                        };
                        let Some(job) = self.queue.cached(rowid) else {
                            missing.borrow_mut().push(rowid);
                            row.col(|ui| {
                                ui.spinner();
                            });
                            return;
                        };
                        let job_id = &job.id;
                        let job_state = self.queue.presented_state(job);
                        let mut selected = self.bulk_is_selected(job_id);
                        let all_selected = self.bulk_all_selected;
                        row.col(|ui| {
                            let accessible_name = self
                                .language
                                .text("Select {} → {}")
                                .replace("{}", &job.source_user)
                                .replacen("{}", &job.destination_user, 1);
                            let response = ui.checkbox(&mut selected, "");
                            response.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::Checkbox,
                                    ui.is_enabled(),
                                    selected,
                                    accessible_name.clone(),
                                )
                            });
                            if response.changed() {
                                if all_selected {
                                    if selected {
                                        self.bulk_selected_ids.remove(job_id);
                                    } else {
                                        self.bulk_selected_ids.insert(job_id.clone());
                                    }
                                } else if selected {
                                    self.bulk_selected_ids.insert(job_id.clone());
                                } else {
                                    self.bulk_selected_ids.remove(job_id);
                                }
                                // Counts and the drawer refresh next frame.
                                self.bulk_selection_view_dirty = true;
                                ui.ctx().request_repaint();
                            }
                        });
                        row.col(|ui| {
                            ui.label(&job.label);
                        });
                        if show_endpoints {
                            row.col(|ui| {
                                crate::ui::endpoint_cell(ui, &job.source_host, &job.source_user);
                            });
                            row.col(|ui| {
                                crate::ui::endpoint_cell(
                                    ui,
                                    &job.destination_host,
                                    &job.destination_user,
                                );
                            });
                        }
                        row.col(|ui| {
                            let (badge, color) = job_state_badge(job_state, colors);
                            crate::ui::status_label(ui, self.language.text(badge), color);
                        });
                        if show_operator_action {
                            row.col(|ui| {
                                if job_state == "attention" {
                                    if let Some(reason) = job.attention_reason.as_ref() {
                                        ui.label(
                                            RichText::new(
                                                self.language.text(reason.recommended_action()),
                                            )
                                            .color(self.theme_colors().text_secondary),
                                        );
                                    } else {
                                        ui.label(
                                            RichText::new(
                                                self.language
                                                    .message("ui.inspect-durable-run-detail"),
                                            )
                                            .color(self.theme_colors().text_secondary),
                                        );
                                    }
                                }
                            });
                        } else {
                            row.col(|ui| {
                                if job_state == "attention" {
                                    let action = job
                                        .attention_reason
                                        .map(|reason| {
                                            self.language.text(reason.recommended_action())
                                        })
                                        .unwrap_or_else(|| {
                                            self.language.message("ui.inspect-durable-run-detail")
                                        });
                                    let accessible_label = format!(
                                        "{}: {action}",
                                        self.language.message("ui.operator-action")
                                    );
                                    let response = ui.label(
                                        RichText::new("!")
                                            .strong()
                                            .color(self.theme_colors().warning),
                                    );
                                    response.widget_info(|| {
                                        egui::WidgetInfo::labeled(
                                            egui::WidgetType::Label,
                                            true,
                                            accessible_label.clone(),
                                        )
                                    });
                                    response.on_hover_text(accessible_label);
                                }
                            });
                        }
                    });
                });
            ui.visuals_mut().widgets.noninteractive.bg_stroke = divider;
            let (start, end) = rendered.get();
            if start != usize::MAX {
                self.bulk_rendered_range = (start, end);
            }
            let missing = missing.into_inner();
            if !missing.is_empty() {
                if self.queue_read_worker_required {
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(100));
                } else {
                    if let Err(error) = self.queue.load(&self.store, &missing) {
                        self.bulk_message = error;
                    }
                    ui.ctx().request_repaint();
                }
            }
            ui.label(
                RichText::new(self.language.message("ui.batch-actions-apply-only-to-explicitly-selected-rows-use-select-unresolved-a54ac35192"))
                    .color(self.theme_colors().text_secondary),
            );
        }
    }

    fn batch_workflow_card(
        &mut self,
        ui: &mut egui::Ui,
        summary: &crate::controller::BulkQueueSummary,
    ) {
        let colors = self.theme_colors();
        let phase = self
            .ui_snapshot
            .project
            .as_ref()
            .map_or(crate::core::Phase::Discovery, |project| project.phase);
        let next = recommended_workspace_action(
            phase,
            !self.preflight.is_empty(),
            summary.attention,
            self.running(),
            summary.total > 0,
            false,
        );
        // Same steps and labels as the Overview lifecycle; Attention has no
        // current step.
        let workflow_index = crate::ui::overview::LIFECYCLE
            .iter()
            .position(|(step, _, _)| *step == phase)
            .unwrap_or(usize::MAX);
        crate::ui::card(ui, |ui| {
            ui.horizontal(|ui| {
                crate::ui::section_label(ui, self.language.text("Migration workflow"));
                crate::ui::pill(
                    ui,
                    self.language
                        .text(crate::ui::status::format_phase_name(phase)),
                    colors.info,
                );
            });
            ui.label(RichText::new(self.language.text(next.text)).color(colors.text_secondary));
            ui.horizontal_wrapped(|ui| {
                for (index, (_, title_key, _)) in crate::ui::overview::LIFECYCLE.iter().enumerate()
                {
                    if index > 0 {
                        ui.label(RichText::new("›").color(colors.text_secondary));
                    }
                    let title = self.language.message(title_key);
                    if workflow_index != usize::MAX && index < workflow_index {
                        let size = egui::TextStyle::Body.resolve(ui.style()).size;
                        ui.label(crate::ui::status_text(
                            &format!("✓ {title}"),
                            colors.success,
                            size,
                        ));
                    } else {
                        let text = RichText::new(format!("{} {title}", index + 1));
                        ui.label(if index == workflow_index {
                            text.color(colors.info).family(crate::ui::fonts::medium())
                        } else {
                            text.color(colors.text_secondary)
                        });
                    }
                }
            });
            // The workflow's recommended next step is the page's primary action.
            if !self.running()
                && crate::ui::primary_button(ui, self.language.text(next.button_label)).clicked()
            {
                self.active_view = next.destination;
            }
            if summary.unresolved() > 0 {
                ui.horizontal_wrapped(|ui| {
                    let blockers = match summary.unresolved() {
                        1 => self
                            .language
                            .message("ui.mailbox-blocks-next-step")
                            .to_owned(),
                        count => self
                            .language
                            .message("ui.mailboxes-block-next-step")
                            .replace("{}", &count.to_string()),
                    };
                    ui.label(RichText::new(blockers).color(colors.warning));
                    if ui
                        .button(self.language.text("Open actionable blockers"))
                        .clicked()
                    {
                        self.active_view = WorkspaceView::Recovery;
                    }
                });
            }
        });
    }

    /// Worker pool, transient retries, and OS-keyring references for rows
    /// without credentials. Collapsed by default to keep the table in view.
    fn queue_settings_card(&mut self, ui: &mut egui::Ui) {
        let colors = self.theme_colors();
        let editable = !self.running();
        let mut apply_source = false;
        let mut apply_destination = false;
        crate::ui::card(ui, |ui| {
            egui::CollapsingHeader::new(
                RichText::new(self.language.message("ui.queue-settings")).strong().family(crate::ui::fonts::medium()),
            )
            .id_salt("queue_settings")
            .show(ui, |ui| {
                crate::ui::form_row(ui, self.language.message("ui.concurrent-workers"), |ui| {
                    let field = ui.add_enabled(
                        editable,
                        egui::DragValue::new(&mut self.form.profile.batch_concurrency)
                            .range(1..=crate::migration_plan::MAX_BATCH_CONCURRENCY),
                    );
                    ui.label(
                        RichText::new(
                            self.language
                                .text("Applies to preflight and live migration."),
                        )
                        .small()
                        .color(colors.text_secondary),
                    );
                    field
                });
                crate::ui::form_row(ui, self.language.message("ui.verification-workers"), |ui| {
                    let transfer_workers = crate::migration_plan::effective_batch_concurrency(
                        self.form.profile.batch_concurrency,
                    );
                    let field = ui.add_enabled(
                        editable,
                        egui::DragValue::new(&mut self.form.profile.batch_verification_workers)
                            .range(0..=transfer_workers),
                    );
                    ui.label(
                        RichText::new(self.language.message("ui.verification-workers-hint"))
                            .small()
                            .color(colors.text_secondary),
                    );
                    field
                });
                crate::ui::form_row(ui, self.language.text("Process starts per second"), |ui| {
                    let field = ui.add_enabled(
                        editable,
                        egui::DragValue::new(
                            &mut self.form.profile.batch_process_starts_per_second,
                        )
                        .range(1..=crate::migration_plan::MAX_BATCH_PROCESS_STARTS_PER_SECOND),
                    );
                    ui.label(
                        RichText::new(self.language.text(
                            "Global launch ceiling; provider and credential domains still adapt independently.",
                        ))
                        .small()
                        .color(colors.text_secondary),
                    );
                    field
                });
                crate::ui::form_row(ui, self.language.message("ui.transient-retries"), |ui| {
                    let field = ui.add_enabled(
                        editable,
                        egui::DragValue::new(&mut self.form.profile.batch_retry_count).range(0..=3),
                    );
                    ui.label(
                        RichText::new(self.language.text(
                            "Authentication and configuration failures are never retried.",
                        ))
                        .small()
                        .color(colors.text_secondary),
                    );
                    field
                });
                ui.add_space(8.0);
                crate::ui::section_label(ui, self.language.message("ui.passwordless-queue-credentials"));
                ui.label(
                    RichText::new(self.language.message("ui.apply-an-existing-os-keyring-reference-to-rows-that-do-not-already-have-a-p-9e461c8815"))
                        .small()
                        .color(colors.text_secondary),
                );
                for (label, value, button, flag) in [
                    (
                        "Source keyring ID",
                        &mut self.bulk_source_keyring_apply,
                        "Apply to empty source rows",
                        &mut apply_source,
                    ),
                    (
                        "Destination keyring ID",
                        &mut self.bulk_destination_keyring_apply,
                        "Apply to empty destination rows",
                        &mut apply_destination,
                    ),
                ] {
                    crate::ui::form_row(ui, self.language.text(label), |ui| {
                        let field = ui.add_enabled(
                            editable,
                            crate::ui::field(value).desired_width(180.0),
                        );
                        if ui
                            .add_enabled(editable, egui::Button::new(self.language.text(button)))
                            .clicked()
                        {
                            *flag = true;
                        }
                        field
                    });
                }
            });
        });
        if apply_source {
            self.apply_bulk_keyring_id(true);
        }
        if apply_destination {
            self.apply_bulk_keyring_id(false);
        }
    }

    pub(crate) fn selection_review_drawer(&mut self, ui: &mut egui::Ui) -> Option<String> {
        ui.horizontal(|ui| {
            ui.heading(
                self.language
                    .text("Review selected ({})")
                    .replace("{}", &self.bulk_selection_count().to_string()),
            );
            if ui
                .small_button(self.language.message("ui.close-inspector"))
                .clicked()
            {
                self.bulk_inspector_open = false;
            }
        });
        ui.label(
            RichText::new(
                self.language
                    .text("Selected mailbox scope remains explicit while this drawer is open."),
            )
            .size(12.0)
            .color(self.theme_colors().text_secondary),
        );
        if let Some(error) = self.bulk_selection_error.as_deref() {
            ui.colored_label(
                self.theme_colors().warning,
                self.language
                    .message("ui.selection-summary-stale")
                    .replace("{error}", error),
            );
        }
        ui.separator();
        if self.bulk_selection_is_empty() {
            ui.label(
                RichText::new(self.language.message("ui.no-mailboxes-selected"))
                    .color(self.theme_colors().text_secondary),
            );
            return None;
        }
        let mut open_assessment = None;
        if self.bulk_selection_count() == 1 {
            if let Some(&rowid) = self.bulk_selection_view.rows.first() {
                if self.queue_read_worker_required {
                    if self.queue.cached(rowid).is_some() {
                        open_assessment = self.review_card(ui, rowid);
                    } else {
                        ui.spinner();
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(100));
                    }
                } else {
                    if let Err(error) = self.queue.load(&self.store, &[rowid]) {
                        self.bulk_message = error;
                    }
                    open_assessment = self.review_card(ui, rowid);
                }
            } else {
                ui.label(
                    self.language
                        .text("The selected mailbox is not present in the current queue."),
                );
            }
            return open_assessment;
        }

        let ready_count = self.bulk_selection_view.ready;
        let review_count = self.bulk_selection_view.review;
        crate::ui::card(ui, |ui| {
            ui.heading(
                self.language
                    .text("{} selected")
                    .replace("{}", &self.bulk_selection_count().to_string()),
            );
            ui.label(
                RichText::new(
                    self.language
                        .text("{} ready for pilot")
                        .replace("{}", &ready_count.to_string()),
                )
                .color(self.theme_colors().success),
            );
            if review_count > 0 {
                ui.label(
                    RichText::new(
                        self.language
                            .text("{} require operator review")
                            .replace("{}", &review_count.to_string()),
                    )
                    .color(self.theme_colors().warning),
                );
            }
            let other_count = self
                .bulk_selection_view
                .selected_loaded
                .saturating_sub(ready_count + review_count);
            if other_count > 0 {
                ui.label(
                    RichText::new(
                        self.language
                            .text("{} in other states; not classified as ready or review-blocked")
                            .replace("{}", &other_count.to_string()),
                    )
                    .color(self.theme_colors().text_secondary),
                );
            }
            let unavailable_count = self
                .bulk_selection_count()
                .saturating_sub(self.bulk_selection_view.selected_loaded);
            if unavailable_count > 0 {
                ui.label(
                    RichText::new(
                        self.language
                            .text("{} selected rows are unavailable in the loaded queue.")
                            .replace("{}", &unavailable_count.to_string()),
                    )
                    .color(self.theme_colors().danger),
                );
            }
            ui.label(
                RichText::new(self.language.message("ui.size-and-completion-time-estimates-require-inventory-and-throughput-data-no-aa15a03260"))
                    .small()
                    .color(self.theme_colors().text_secondary),
            );
        });
        ui.add_space(8.0);
        // Selections can cover the whole 100k-row queue, so lay out only the
        // cards in view. Every card has the same six single-line rows, which
        // gives `show_rows` a uniform height; long values truncate and show
        // the full text on hover.
        let selected = std::mem::take(&mut self.bulk_selection_view.rows);
        let line = ui.text_style_height(&egui::TextStyle::Body);
        let spacing = ui.spacing().item_spacing.y;
        // Six lines, five gaps between them, the card's 12 px vertical
        // margins, and its 1 px border.
        let card_height = 6.0 * line + 5.0 * spacing + 2.0 * 12.0 + 2.0;
        let rendered = std::cell::Cell::new((usize::MAX, 0_usize));
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, card_height, selected.len(), |ui, rows| {
                let (start, end) = rendered.get();
                rendered.set((start.min(rows.start), end.max(rows.end)));
                let rowids = &selected[rows];
                if !self.queue_read_worker_required
                    && let Err(error) = self.queue.load(&self.store, rowids)
                {
                    self.bulk_message = error;
                }
                for rowid in rowids {
                    if let Some(job) = self.queue.cached(*rowid) {
                        self.review_summary_card(ui, job);
                    } else if self.queue_read_worker_required {
                        ui.spinner();
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(100));
                    }
                }
            });
        let (start, end) = rendered.get();
        if start != usize::MAX {
            self.bulk_selection_rendered_range = (start, end);
        }
        self.bulk_selection_view.rows = selected;
        open_assessment
    }

    fn review_summary_card(&self, ui: &mut egui::Ui, job: &crate::core::QueueRow) {
        let policy = row_policy(job);
        let line = |ui: &mut egui::Ui, text: RichText| {
            let full = text.text().to_owned();
            ui.add(egui::Label::new(text).truncate())
                .on_hover_text(full);
        };
        crate::ui::card(ui, |ui| {
            line(
                ui,
                RichText::new(&job.label)
                    .strong()
                    .family(crate::ui::fonts::medium()),
            );
            line(ui, RichText::new(format!("{} →", job.source_user)));
            line(ui, RichText::new(&job.destination_user));
            line(ui, RichText::new(format!("{} →", job.source_host)));
            line(ui, RichText::new(&job.destination_host));
            let (badge, color) =
                job_state_badge(self.queue.presented_state(job), self.theme_colors());
            ui.horizontal(|ui| {
                crate::ui::status_label(ui, self.language.text(badge), color);
                ui.separator();
                ui.add(
                    egui::Label::new(RichText::new(self.language.text(policy.label())).color(
                        if policy.may_remove_destination_state() {
                            self.theme_colors().danger
                        } else {
                            self.theme_colors().text_primary
                        },
                    ))
                    .truncate(),
                )
                .on_hover_text(self.language.text(policy.warning()));
            });
        });
    }

    fn review_card(&self, ui: &mut egui::Ui, rowid: i64) -> Option<String> {
        let job = self.queue.cached(rowid)?;
        let job_id = &job.id;
        // The same derived policy the batch plan counts and confirms.
        let policy = row_policy(job);
        let removes = policy.may_remove_destination_state();
        let line = |ui: &mut egui::Ui, text: RichText| {
            let full = text.text().to_owned();
            ui.add(egui::Label::new(text).truncate())
                .on_hover_text(full);
        };
        let evidence = self
            .ui_snapshot
            .verification_rows
            .iter()
            .find(|row| row.job.id == *job_id);
        let show_assessment = evidence.is_some();
        let mut open_assessment = false;
        crate::ui::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading(&job.label);
                let (badge, color) =
                    job_state_badge(self.queue.presented_state(job), self.theme_colors());
                crate::ui::pill(ui, self.language.text(badge), color);
            });
            ui.separator();
            ui.label(
                egui::RichText::new(self.language.message("ui.source-0e570ca6"))
                    .strong()
                    .family(crate::ui::fonts::medium()),
            );
            line(
                ui,
                RichText::new(&job.source_user)
                    .strong()
                    .family(crate::ui::fonts::medium()),
            );
            line(ui, RichText::new(&job.source_host).small());
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(self.language.message("ui.destination-293d404a"))
                    .strong()
                    .family(crate::ui::fonts::medium()),
            );
            line(
                ui,
                RichText::new(&job.destination_user)
                    .strong()
                    .family(crate::ui::fonts::medium()),
            );
            line(ui, RichText::new(&job.destination_host).small());
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(self.language.message("ui.migration-behavior"))
                    .strong()
                    .family(crate::ui::fonts::medium()),
            );
            line(
                ui,
                RichText::new(self.language.text(policy.label()))
                    .strong()
                    .family(crate::ui::fonts::medium())
                    .color(if removes {
                        self.theme_colors().danger
                    } else {
                        self.theme_colors().text_primary
                    }),
            );
            line(
                ui,
                RichText::new(self.language.text(policy.warning()))
                    .small()
                    .color(if removes {
                        self.theme_colors().danger
                    } else {
                        self.theme_colors().text_secondary
                    }),
            );
            let metadata_verified = evidence.is_some_and(|mailbox| {
                mailbox.evidence.as_ref().is_some_and(|(_, value, _)| {
                    matches!(
                        value.verification_method(),
                        crate::core::VerificationMethod::MetadataReconciliation
                            | crate::core::VerificationMethod::BodyHash
                    ) && value.is_exact_match()
                })
            });
            let content_verified = evidence.is_some_and(|mailbox| {
                mailbox.evidence.as_ref().is_some_and(|(_, value, _)| {
                    value.verification_method() == crate::core::VerificationMethod::BodyHash
                        && value.verification_outcome()
                            == crate::core::VerificationOutcome::ExactBodyMatch
                        && value.is_exact_match()
                })
            });
            ui.add_space(6.0);
            ui.label(
                RichText::new(self.language.message("ui.assurance"))
                    .strong()
                    .family(crate::ui::fonts::medium()),
            );
            for (label, status) in [
                (
                    self.language.message("ui.transfer"),
                    matches!(
                        self.queue.presented_state(job),
                        "completed"
                            | "verified"
                            | "verified_with_exceptions"
                            | "delta_required"
                            | "verification_difference"
                    ),
                ),
                (
                    self.language.message("ui.assurance-metadata"),
                    metadata_verified,
                ),
                (
                    self.language.message("ui.assurance-content"),
                    content_verified,
                ),
            ] {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(label).strong());
                    ui.label(self.language.message(if status {
                        "ui.confirmed"
                    } else {
                        "ui.not-confirmed"
                    }));
                });
            }
            ui.horizontal(|ui| {
                ui.label(RichText::new(self.language.message("ui.cutover")).strong());
                ui.label(self.language.message("ui.not-confirmed"))
                    .on_hover_text(self.language.message(
                        "ui.cutover-approval-requires-explicit-operator-customer-approval",
                    ));
            });
            if let Some((_, inventory, snapshot)) = evidence.and_then(|row| row.evidence.as_ref()) {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        self.language.message("ui.recorded-verification-inventory"),
                    )
                    .strong()
                    .family(crate::ui::fonts::medium()),
                );
                line(
                    ui,
                    RichText::new(
                        self.language
                            .text("{} folders · {} messages · {}")
                            .replacen("{}", &inventory.source_folders.to_string(), 1)
                            .replacen("{}", &inventory.source_messages.to_string(), 1)
                            .replacen("{}", &format_data_size(inventory.source_bytes), 1),
                    ),
                );
                if let Some(snapshot) = snapshot {
                    let digest = crate::plan_identity::fingerprint_digest(snapshot);
                    line(
                        ui,
                        RichText::new(
                            self.language
                                .text("Recorded plan snapshot digest: {}")
                                .replace("{}", &digest[..12]),
                        )
                        .small(),
                    );
                }
            }
            if show_assessment
                && ui
                    .button(self.language.message("ui.view-complete-assessment"))
                    .clicked()
            {
                open_assessment = true;
            }
        });
        if open_assessment {
            return Some(job_id.clone());
        }
        None
    }

    fn queue_unavailable_card(&mut self, ui: &mut egui::Ui, title: &'static str, error: &str) {
        let colors = self.theme_colors();
        let mut retry = false;
        crate::ui::card(ui, |ui| {
            ui.label(
                RichText::new(self.language.text(title).to_owned())
                    .strong()
                    .family(crate::ui::fonts::medium())
                    .color(colors.danger),
            );
            ui.label(RichText::new(error).color(colors.text_secondary));
            retry = ui.button(self.language.text("Retry queue read")).clicked();
        });
        if retry {
            self.queue.invalidate();
            self.queue.retry_filter();
            self.bulk_selection_view = SelectionView::default();
            self.bulk_selection_view_dirty = true;
            ui.ctx().request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{OperatorActionColumn, operator_action_column};

    #[test]
    fn operator_action_remains_available_when_the_full_text_column_does_not_fit() {
        assert_eq!(operator_action_column(760.0), OperatorActionColumn::Compact);
        assert_eq!(
            operator_action_column(1099.9),
            OperatorActionColumn::Compact
        );
        assert_eq!(
            operator_action_column(1100.0),
            OperatorActionColumn::FullText
        );
    }
}

/// A row's stored destination-mutation policy. A row without one (never
/// indexed) is shown with the most cautious applicable policy.
fn row_policy(job: &crate::core::QueueRow) -> crate::migration_plan::DestinationMutationPolicy {
    crate::migration_plan::DestinationMutationPolicy::parse(&job.policy).unwrap_or(
        if job.destructive {
            crate::migration_plan::DestinationMutationPolicy::MirrorMayRemoveDestinationState
        } else {
            crate::migration_plan::DestinationMutationPolicy::Additive
        },
    )
}

fn format_data_size(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes >= GIB as u64 {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else if bytes >= MIB as u64 {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else if bytes >= KIB as u64 {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// One frame's projection of the explicit selection onto the queue.
#[derive(Default)]
pub(crate) struct SelectionView {
    /// Queue row IDs of selected rows, ascending. Compact select-all keeps
    /// no list rather than materializing the set.
    pub(crate) rows: Vec<i64>,
    /// Selected rows that the current filter shows.
    pub(crate) visible: usize,
    /// Selected rows a live run (all scope) would include.
    pub(crate) live_eligible: usize,
    /// Selected rows a final-delta run would include.
    pub(crate) delta_eligible: usize,
    pub(crate) selected_loaded: usize,
    pub(crate) ready: usize,
    pub(crate) review: usize,
}

#[cfg(test)]
mod selection_inspector_tests {
    use super::{SelectionView, format_data_size};

    #[test]
    fn recorded_data_size_uses_readable_binary_units_without_rounding_small_values_to_zero() {
        assert_eq!(format_data_size(0), "0 B");
        assert_eq!(format_data_size(1536), "1.5 KiB");
        assert_eq!(format_data_size(2 * 1024 * 1024), "2.0 MiB");
        assert_eq!(format_data_size(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn failed_selection_refresh_retains_view_and_schedules_bounded_retry() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-stale-selection-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let state_path = directory.join("state.db");
        let mut app = crate::App::from_state_path(Some(&state_path));
        app.bulk_selection_view = SelectionView {
            selected_loaded: 12,
            ready: 9,
            review: 3,
            ..SelectionView::default()
        };
        app.bulk_selection_view_dirty = true;

        app.keep_stale_bulk_selection("database is locked".into());

        assert_eq!(app.bulk_selection_view.selected_loaded, 12);
        assert_eq!(app.bulk_selection_view.ready, 9);
        assert_eq!(app.bulk_selection_view.review, 3);
        assert!(app.bulk_selection_view_dirty);
        assert!(app.bulk_selection_retry_at.is_some());
        assert!(
            app.bulk_selection_error
                .as_deref()
                .unwrap()
                .contains("locked")
        );
        drop(app);
        let _ = std::fs::remove_file(&state_path);
        let _ = std::fs::remove_dir(directory);
    }
}
