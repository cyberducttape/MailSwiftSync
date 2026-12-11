//! Activity and bounded engine-output presentation.

use crate::ui::{
    StatusSeverity, WorkspaceView, contains_case_insensitive, needs_operator_review, status_color,
};
use crate::{App, MAX_ACTIVITY_HISTORY_ROWS};
use eframe::egui::{self, Color32, RichText};
use std::sync::atomic::Ordering;

impl App {
    pub(crate) fn stop_confirmation(&mut self, ctx: &egui::Context) {
        if !self.stop_confirm_open || !self.running() {
            return;
        }
        let mut close_requested = false;
        let response = egui::Modal::new(egui::Id::new("stop_migration_confirmation")).show(ctx, |ui| {
                let modal_heading = ui.heading(RichText::new(self.language.message("ui.the-migration-will-stop-where-it-is")).color(self.theme_colors().danger));
crate::ui::name_modal(ui, &modal_heading);
                ui.label(self.language.message("ui.the-destination-may-be-partially-migrated-a-later-preflight-delta-or-verifi-6f22cab9e0"));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let keep_running = ui.button(self.language.message("ui.keep-running"));
                    if !self.stop_confirm_focus_requested {
                        keep_running.request_focus();
                        self.stop_confirm_focus_requested = true;
                    }
                    if keep_running.clicked() {
                        close_requested = true;
                    }
                    if ui.add(egui::Button::new(RichText::new(self.language.message("ui.stop-migration")).color(Color32::WHITE)).fill(self.theme_colors().danger)).clicked() {
                        if let Some(cancel) = &self.cancel_requested {
                            cancel.store(true, Ordering::Relaxed);
                        }
                        self.set_status(
                            self.language.message("ui.cancellation-requested"),
                            StatusSeverity::Warning,
                        );
                        close_requested = true;
                    }
                });
            });
        self.stop_confirm_open = !(close_requested || response.should_close());
        if !self.stop_confirm_open {
            self.stop_confirm_focus_requested = false;
        }
    }

    pub(crate) fn activity_view(&mut self, ui: &mut egui::Ui) {
        crate::ui::page_header(
            ui,
            self.language.message("ui.activity"),
            self.language.message("ui.live-output-is-retained-here-for-operator-review-durable-run-history-remain-c0022b7aa7"),
        );
        self.operations_panel(ui);
        let selected_recovery_guidance = self
            .job_id
            .as_deref()
            .and_then(|job_id| self.cached_report_mailbox(job_id))
            .and_then(|mailbox| {
                mailbox.attention_reason.and_then(|reason| {
                    crate::core::recovery_dashboard::InterruptionReason::from_attention_reason(
                        reason,
                    )
                    .map(|interruption| {
                        (
                            reason.label(),
                            crate::core::recovery_dashboard::RecoveryPlanner::generate_guidance(
                                interruption,
                            ),
                        )
                    })
                })
            });
        if let Some((reason_label, guidance)) = selected_recovery_guidance {
            crate::ui::card(ui, |ui| {
                ui.heading(self.language.message("ui.recovery-guidance"));
                ui.label(
                    RichText::new(self.language.text(reason_label))
                        .color(self.theme_colors().warning),
                );
                ui.label(
                    RichText::new(
                        self.language
                            .text("Do not resume until the current endpoint and durable state have been reviewed."),
                    )
                    .color(self.theme_colors().text_secondary),
                );
                for step in guidance {
                    ui.label(format!("• {}", self.language.text(step)));
                }
            });
            ui.add_space(8.0);
        }
        if !self.workspace_read_only
            && let Some(job) = self.job_id.as_deref()
        {
            let state = self
                .ui_snapshot
                .verification_rows
                .iter()
                .find(|mailbox| mailbox.job.id == job)
                .map(|mailbox| mailbox.job.state.clone());
            match state.as_deref() {
                Some(state) if needs_operator_review(state) => {
                    if ui
                        .button(self.language.message("ui.prepare-safe-retry"))
                        .clicked()
                    {
                        self.form.dry_run = true;
                        self.abandon_live_confirmation();
                        self.active_view = WorkspaceView::Plan;
                        self.set_status(
                    self.language.message("ui.retry-prepared-as-a-dry-preflight-review-the-exact-plan-before-any-live-run"),
                            StatusSeverity::Info,
                        );
                    }
                }
                Some(_) | None => {}
            }
        }
        crate::ui::card(ui, |ui| {
            ui.horizontal(|ui| {
                let running = self.running();
                ui.heading(if running {
                    self.language.message("ui.run-in-progress")
                } else {
                    self.language.message("ui.no-active-run")
                });
                if let Some(started_at) = self.run_started_at {
                    ui.label(
                        self.language
                            .text("Elapsed {}")
                            .replace("{}", &crate::ui::format_elapsed(started_at.elapsed())),
                    );
                }
                ui.label(
                    RichText::new(&self.status.text)
                        .color(status_color(self.status.severity, self.theme_colors())),
                );
                // Actions sit at the card's right edge, apart from the run
                // status; right-to-left layout adds them last to first.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.hold_button(ui);
                    if running
                        && ui
                            .button(self.language.message("ui.stop-migration"))
                            .clicked()
                    {
                        self.stop_confirm_open = true;
                        self.stop_confirm_focus_requested = false;
                    }
                    ui.menu_button(self.language.message("ui.raw-output"), |ui| {
                        ui.label(
                            RichText::new(self.language.message("ui.may-contain-mailbox-metadata"))
                                .color(self.theme_colors().warning),
                        );
                        if ui
                            .button(self.language.message("ui.copy-redacted-engine-output"))
                            .clicked()
                        {
                            ui.ctx().copy_text(
                                self.output.iter().cloned().collect::<Vec<_>>().join("\n"),
                            );
                            ui.close();
                        }
                    });
                    if ui
                        .button(self.language.message("ui.copy-support-summary"))
                        .clicked()
                    {
                        ui.ctx().copy_text(self.support_summary());
                    }
                });
            });
            ui.add_space(8.0);
            let console = ui.visuals().extreme_bg_color;
            egui::Frame::new()
                .fill(console)
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .hscroll(true)
                        .stick_to_bottom(true)
                        .max_height(420.0)
                        .show_rows(ui, 18.0, self.output.len(), |ui, rows| {
                            for index in rows {
                                if let Some(line) = self.output.get(index) {
                                    ui.add(
                                        egui::Label::new(RichText::new(line).monospace())
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                    );
                                }
                            }
                        });
                });
        });
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.heading(self.language.message("ui.durable-run-history"));
            let history_label = if self.activity_show_all {
                self.language.message("ui.show-recent-20")
            } else {
                self.language.message("ui.show-up-to-250-runs")
            };
            if ui.button(history_label).clicked() {
                self.activity_show_all = !self.activity_show_all;
            }
        });
        let Some(_project) = self.active_project_id().map(str::to_owned) else {
            ui.label(
                RichText::new(
                    self.language
                        .text("Create or restore a project to see durable runs."),
                )
                .color(self.theme_colors().text_secondary),
            );
            return;
        };
        let run_limit = if self.activity_show_all {
            MAX_ACTIVITY_HISTORY_ROWS
        } else {
            20
        };
        ui.horizontal_wrapped(|ui| {
            let field_label = ui.label(self.language.message("ui.filter-history"));
            crate::ui::LabelledField::link_label(
                &ui.add(
                    crate::ui::field(&mut self.activity_search)
                        .hint_text(
                            self.language
                                .text("mailbox, phase, engine, run ID, or detail"),
                        )
                        .desired_width(280.0),
                ),
                &field_label,
            );
            let status_filter = egui::ComboBox::from_id_salt("activity_status_filter")
                .selected_text(match self.activity_status_filter.as_str() {
                    "errors" => self.language.message("ui.errors-and-attention"),
                    "running" => self.language.message("ui.running-f4ccae29"),
                    "completed" => self.language.message("ui.completed-22a970d2"),
                    _ => self.language.message("ui.all-statuses"),
                })
                .show_ui(ui, |ui| {
                    for (value, label) in [
                        ("all", self.language.message("ui.all-statuses")),
                        ("errors", self.language.message("ui.errors-and-attention")),
                        ("running", self.language.message("ui.running-f4ccae29")),
                        ("completed", self.language.message("ui.completed-22a970d2")),
                    ] {
                        ui.selectable_value(&mut self.activity_status_filter, value.into(), label);
                    }
                });
            crate::ui::name_control(
                &status_filter.response,
                self.language.message("ui.run-status-filter"),
            );
        });
        let runs = self
            .ui_snapshot
            .runs
            .iter()
            .take(run_limit as usize)
            .cloned()
            .collect::<Vec<_>>();
        match runs {
            runs if runs.is_empty() => {
                ui.label(
                    RichText::new(self.language.message("ui.no-durable-runs-recorded-yet"))
                        .color(self.theme_colors().text_secondary),
                );
            }
            runs => {
                let search = self.activity_search.trim();
                let visible = runs
                    .iter()
                    .enumerate()
                    .filter(|(_, run)| {
                        let status_match = match self.activity_status_filter.as_str() {
                            "errors" => run.status != "completed" && run.status != "running",
                            "running" => run.status == "running",
                            "completed" => run.status == "completed",
                            _ => true,
                        };
                        let mailbox = run
                            .destination_mailbox
                            .as_deref()
                            .or(run.source_mailbox.as_deref())
                            .unwrap_or("batch");
                        let text_match = search.is_empty()
                            || [
                                run.id.as_str(),
                                mailbox,
                                run.phase_at_start.as_str(),
                                run.engine.as_str(),
                                run.status.as_str(),
                                run.failure_code.as_deref().unwrap_or_default(),
                                run.detail.as_str(),
                            ]
                            .iter()
                            .any(|value| contains_case_insensitive(value, search));
                        status_match && text_match
                    })
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>();
                ui.label(
                    RichText::new(
                        self.language
                            .text("{} visible of {} loaded")
                            .replacen("{}", &visible.len().to_string(), 1)
                            .replacen("{}", &runs.len().to_string(), 1),
                    )
                    .color(self.theme_colors().text_secondary),
                );
                if self.activity_show_all && runs.len() == MAX_ACTIVITY_HISTORY_ROWS as usize {
                    ui.label(
                        RichText::new(self.language.message("ui.showing-the-newest-250-runs-export-the-audit-report-for-complete-history"))
                            .color(self.theme_colors().text_secondary),
                    );
                }
                egui::Grid::new("durable_run_history")
                    .striped(true)
                    .show(ui, |ui| {
                        for label in [
                            "Run", "Mailbox", "Stage", "Engine", "Status", "Started", "Finished",
                            "Detail",
                        ] {
                            crate::ui::table_header(ui, self.language.text(label));
                        }
                        ui.end_row();
                    });
                egui::ScrollArea::vertical()
                    .id_salt("durable_run_history_rows")
                    .max_height(420.0)
                    .show_rows(ui, 32.0, visible.len(), |ui, rows| {
                        egui::Grid::new("durable_run_history_rows_grid")
                            .striped(true)
                            .show(ui, |ui| {
                                for row in rows {
                                    let index = visible[row];
                                    let run = &runs[index];
                                    ui.label(
                                        RichText::new(&run.id[..8.min(run.id.len())]).monospace(),
                                    );
                                    ui.label(
                                        run.destination_mailbox
                                            .as_deref()
                                            .or(run.source_mailbox.as_deref())
                                            .unwrap_or("Batch")
                                            .to_owned(),
                                    );
                                    ui.label(&run.phase_at_start);
                                    ui.label(&run.engine);
                                    ui.label(RichText::new(&run.status).color(
                                        if run.status == "completed" {
                                            self.theme_colors().success
                                        } else if run.status == "running" {
                                            self.theme_colors().info
                                        } else {
                                            self.theme_colors().danger
                                        },
                                    ));
                                    ui.label(&run.started_at);
                                    ui.label(
                                        run.finished_at
                                            .as_deref()
                                            .unwrap_or(self.language.message("ui.in-progress")),
                                    );
                                    ui.vertical(|ui| {
                                        if let Some(code) = run.failure_code.as_deref() {
                                            ui.monospace(code).on_hover_text("Stable failure code");
                                        }
                                        if run.detail.is_empty() {
                                            if run.failure_code.is_none() {
                                                ui.label(
                                                    self.language.message("ui.not-applicable"),
                                                );
                                            }
                                        } else {
                                            ui.label(&run.detail);
                                        }
                                    });
                                    ui.end_row();
                                }
                            });
                    });
            }
        }
    }
}
