use crate::ui::format_phase_name;
use crate::ui::status_color;
use crate::*;

/// The single next readiness step for a one-mailbox plan. Plan and Overview
/// both present this, so the operator never sees two competing next actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanWorkflowStep {
    Assess,
    TestAccounts,
    DryPreflight,
    StartLive,
}

fn plan_workflow_step(
    assessment_complete: bool,
    dovecot: bool,
    account_test_current: bool,
    plaintext_source_acknowledged: bool,
    live_preflight_current: bool,
) -> PlanWorkflowStep {
    if !assessment_complete {
        PlanWorkflowStep::Assess
    } else if !dovecot && !account_test_current && !plaintext_source_acknowledged {
        PlanWorkflowStep::TestAccounts
    } else if live_preflight_current {
        PlanWorkflowStep::StartLive
    } else {
        PlanWorkflowStep::DryPreflight
    }
}

fn plan_configuration_enabled(migration_running: bool) -> bool {
    !migration_running
}

fn selection_inspector_in_side_panel(
    view: WorkspaceView,
    has_selection: bool,
    inspector_open: bool,
    wide_layout: bool,
) -> bool {
    view == WorkspaceView::Mailboxes && has_selection && inspector_open && wide_layout
}

impl eframe::App for App {
    /// Runs before every frame and, unlike `ui`, also while the window is
    /// minimized or hidden, so a running migration keeps draining events.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !cfg!(test) {
            self.refresh_engine_check_identity();
        }
        self.poll();
        // Tests drive frames without a real engine on PATH; they set the
        // presence they need instead of spawning `imapsync --version`.
        if !cfg!(test) {
            self.start_engine_presence_check();
        }
        if ctx.input(|input| input.viewport().close_requested())
            && (self.running()
                || self.profile_save_receiver.is_some()
                || self
                    .oauth_cleanup_activity
                    .load(std::sync::atomic::Ordering::Acquire)
                    > 0)
        {
            // The desktop owns the controller. Closing it would trigger the
            // platform process-containment policy and interrupt the engine;
            // do not let a window-manager close silently become a stop action.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_during_run_confirm_open = true;
        }
        // eframe only repaints on input. Background work reports through
        // channels drained by `poll`, and workers wait (with timeouts) for
        // durable acknowledgements, so keep frames coming while any is in
        // flight — otherwise an idle window stalls or fails a migration.
        if !self.deferred_events.is_empty() || !self.pending_db_events.is_empty() {
            ctx.request_repaint();
        } else if self.background_work_pending() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        } else if self.bulk_selection_view_dirty
            && let Some(retry_at) = self.bulk_selection_retry_at
        {
            let delay = retry_at.saturating_duration_since(std::time::Instant::now());
            ctx.request_repaint_after(delay.max(std::time::Duration::from_millis(50)));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        ctx.set_zoom_factor(self.ui_scale);
        let colors = self.theme_colors();

        ctx.set_visuals(colors.visuals(self.dark_mode));

        ui.painter()
            .rect_filled(ui.max_rect(), 0.0, colors.background);

        let header_frame = egui::Frame::side_top_panel(ui.style())
            .fill(colors.panel)
            .inner_margin(egui::Margin::symmetric(16, 10))
            .stroke(egui::Stroke::new(1.0, colors.quiet_border()));
        egui::Panel::top("project_header")
            .resizable(false)
            .show_separator_line(false)
            .frame(header_frame)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (brand_marker, _) =
                        ui.allocate_exact_size(egui::vec2(6.0, 22.0), egui::Sense::hover());
                    ui.painter().rect_filled(brand_marker, 3.0, colors.info);
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new("MailSwiftSync")
                            .family(crate::ui::fonts::semibold())
                            .size(17.0)
                            .extra_letter_spacing(-0.1)
                            .color(colors.info),
                    );
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);
                    let project_name = self.ui_snapshot.project.as_ref().map_or_else(
                        || self.language.message("ui.no-project-selected").to_owned(),
                        |project| project.name.clone(),
                    );
                    let phase = self
                        .ui_snapshot
                        .project
                        .as_ref()
                        .map(|project| self.language.text(format_phase_name(project.phase)));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.running() && ui.button(self.language.message("ui.stop")).clicked() {
                            self.stop_confirm_open = true;
                            self.stop_confirm_focus_requested = false;
                        }
                        if self.ui_snapshot.is_stale() {
                            ui.label(
                                egui::RichText::new(
                                    self.ui_snapshot.stale_notice().unwrap_or_else(|| {
                                        self.language.message("ui.durable-view-is-stale").to_owned()
                                    }),
                                )
                                .color(colors.warning),
                            );
                        }
                        // Status text is stored as a String; translate it
                        // when it is a fixed catalog message.
                        let status_text = self
                            .language
                            .lookup(&self.status.text)
                            .unwrap_or(&self.status.text);
                        let status_tint = status_color(self.status.severity, colors);
                        let status_response = ui.add(
                            egui::Button::new(
                                egui::RichText::new(status_text)
                                    .small()
                                    .strong()
                                    .family(crate::ui::fonts::medium())
                                    .color(status_tint),
                            )
                            .fill(status_tint.gamma_multiply(0.12))
                            .stroke(egui::Stroke::new(1.0, status_tint.gamma_multiply(0.45)))
                            .corner_radius(egui::CornerRadius::same(12)),
                        );
                        status_response.clone().on_hover_text("Open Activity");
                        if status_response.clicked() {
                            self.activity_search = self.run_id.clone().unwrap_or_default();
                            self.active_view = WorkspaceView::Activity;
                        }
                        // The title and phase get only what the status
                        // controls leave, so a long name or a large
                        // interface size truncates the name instead of
                        // drawing it underneath the controls.
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let reserve = phase.map_or(0.0, |phase| {
                                crate::ui::pill_width(ui, phase) + ui.spacing().item_spacing.x
                            });
                            let name_width = (ui.available_width() - reserve).max(40.0);
                            ui.scope(|ui| {
                                ui.set_max_width(name_width);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&project_name)
                                            .strong()
                                            .family(crate::ui::fonts::medium()),
                                    )
                                    .truncate(),
                                );
                            });
                            if let Some(phase) = phase {
                                crate::ui::pill(ui, phase, colors.info);
                            }
                        });
                    });
                });
            });

        let navigation_frame = egui::Frame::side_top_panel(ui.style())
            .fill(colors.panel)
            .inner_margin(egui::Margin::symmetric(10, 14))
            .stroke(egui::Stroke::new(1.0, colors.quiet_border()));
        let compact_navigation = ui.available_width() < 1040.0;
        egui::Panel::left("workspace_navigation")
            .resizable(false)
            .show_separator_line(false)
            .exact_size(if compact_navigation { 64.0 } else { 200.0 })
            .frame(navigation_frame)
            .show(ui, |ui| {
                if !compact_navigation {
                    crate::ui::section_label(ui, self.language.message("ui.workspace"));
                    ui.add_space(4.0);
                }
                for (view, icon, label) in [
                    (
                        WorkspaceView::Overview,
                        crate::ui::WorkspaceIcon::Overview,
                        "Overview",
                    ),
                    (WorkspaceView::Plan, crate::ui::WorkspaceIcon::Plan, "Plan"),
                    (
                        WorkspaceView::Mailboxes,
                        crate::ui::WorkspaceIcon::Mailboxes,
                        "Mailboxes",
                    ),
                    (
                        WorkspaceView::Activity,
                        crate::ui::WorkspaceIcon::Activity,
                        "Activity",
                    ),
                    (
                        WorkspaceView::Verification,
                        crate::ui::WorkspaceIcon::Verification,
                        "Verification",
                    ),
                    (
                        WorkspaceView::Recovery,
                        crate::ui::WorkspaceIcon::Recovery,
                        "Recovery",
                    ),
                ] {
                    let item = if compact_navigation {
                        crate::ui::nav_icon_item(
                            ui,
                            self.active_view == view,
                            icon,
                            self.language.text(label),
                        )
                    } else {
                        crate::ui::nav_item(
                            ui,
                            self.active_view == view,
                            icon,
                            self.language.text(label),
                        )
                    };
                    if item.clicked() {
                        self.active_view = view;
                        self.refresh_ui_snapshot_now();
                        // Re-check readiness staleness on the next frame so a
                        // page never shows observations for an edited plan.
                        self.capability_staleness_checked_at = None;
                    }
                }
                ui.add_space(12.0);
                if !compact_navigation {
                    crate::ui::section_label(ui, self.language.message("ui.manage"));
                    ui.add_space(4.0);
                }
                let projects_item = if compact_navigation {
                    crate::ui::nav_icon_item(
                        ui,
                        self.projects_open,
                        crate::ui::WorkspaceIcon::Projects,
                        self.language.message("ui.projects"),
                    )
                } else {
                    crate::ui::nav_item(
                        ui,
                        self.projects_open,
                        crate::ui::WorkspaceIcon::Projects,
                        self.language.message("ui.projects"),
                    )
                };
                if projects_item.clicked() {
                    self.projects_open = true;
                }
                let settings_item = if compact_navigation {
                    crate::ui::nav_icon_item(
                        ui,
                        self.settings_open,
                        crate::ui::WorkspaceIcon::Settings,
                        self.language.message("ui.settings"),
                    )
                } else {
                    crate::ui::nav_item(
                        ui,
                        self.settings_open,
                        crate::ui::WorkspaceIcon::Settings,
                        self.language.message("ui.settings"),
                    )
                };
                if settings_item.clicked() {
                    self.settings_open = true;
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    let (dot, text) = if self.running() {
                        (
                            colors.success,
                            self.language.message("ui.migration-running"),
                        )
                    } else {
                        (
                            colors.text_secondary,
                            self.language.message("ui.no-active-migration"),
                        )
                    };
                    ui.horizontal(|ui| {
                        let (dot_rect, _) =
                            ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                        ui.painter().circle_filled(dot_rect.center(), 3.0, dot);
                        if !compact_navigation {
                            ui.label(
                                egui::RichText::new(text)
                                    .small()
                                    .color(colors.text_secondary),
                            );
                        }
                    });
                });
            });

        if self.active_view != WorkspaceView::Mailboxes || self.bulk_selection_is_empty() {
            self.bulk_inspector_open = false;
        }
        let wide_mailbox_layout = ui.available_width() >= 1120.0;
        self.bulk_inspector_side_panel = selection_inspector_in_side_panel(
            self.active_view,
            !self.bulk_selection_is_empty(),
            self.bulk_inspector_open,
            wide_mailbox_layout,
        );
        if self.active_view == WorkspaceView::Mailboxes
            && !self.bulk_selection_is_empty()
            && self.bulk_inspector_side_panel
        {
            // Once per frame, before the drawer that renders it.
            self.refresh_bulk_selection_view();
            egui::Panel::right("selection_review_drawer")
                .resizable(true)
                .default_size(320.0)
                .show(ui, |ui| {
                    if let Some(job_id) = self.selection_review_drawer(ui) {
                        self.job_id = Some(job_id);
                        self.active_view = WorkspaceView::Verification;
                    }
                });
        }

        // Keep the next safe Plan action and its provider qualification
        // context visible while the account and policy form scrolls.
        if self.active_view == WorkspaceView::Plan {
            let footer = egui::Frame::side_top_panel(ui.style())
                .fill(colors.panel)
                .inner_margin(egui::Margin::symmetric(24, 10))
                .stroke(egui::Stroke::new(1.0, colors.quiet_border()));
            egui::Panel::bottom("plan_workflow_footer")
                .resizable(false)
                .show_separator_line(false)
                .frame(footer)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width().min(1120.0));
                    crate::ui::section_label(ui, self.language.message("ui.next-readiness-action"));
                    self.plan_workflow_controls(ui);
                });
        }

        let content_frame = egui::Frame::central_panel(ui.style())
            .fill(colors.background)
            .inner_margin(egui::Margin::symmetric(24, 18));
        egui::CentralPanel::default()
            .frame(content_frame)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // Keep line lengths readable on wide displays, and
                        // leave a gutter for the floating scroll bar so it
                        // never draws over the cards' right edge.
                        let scroll = &ui.spacing().scroll;
                        let gutter = scroll.bar_width + scroll.bar_inner_margin;
                        ui.set_max_width((ui.available_width() - gutter).min(1120.0));
                        self.hold_banner(ui);
                        match self.active_view {
                            WorkspaceView::Overview => self.overview_view(ui),
                            WorkspaceView::Plan => self.plan_view(ui),
                            WorkspaceView::Mailboxes => self.mailbox_view(ui),
                            WorkspaceView::Activity => self.activity_view(ui),
                            WorkspaceView::Verification => self.verification_view(ui),
                            WorkspaceView::Recovery => self.recovery_view(ui),
                        }
                    });
            });

        self.projects_dialog(&ctx);
        self.settings_dialog(&ctx);
        self.keyring_dialog(&ctx);
        self.credential_delete_confirmation(&ctx);
        self.engine_dialog(&ctx);
        self.hold_dialog(&ctx);
        self.preview(&ctx);
        self.advanced_dialog(&ctx);
        self.live_confirmation(&ctx);
        self.stop_confirmation(&ctx);
        self.bulk_sheet_selection(&ctx);
        self.bulk_plaintext_import_confirmation(&ctx);
        self.bulk_clear_confirmation(&ctx);
        self.bulk_import_confirmation(&ctx);
        self.bulk_live_confirmation(&ctx);
        self.close_during_run_confirmation(&ctx);
        self.profile_repair_confirmation(&ctx);
    }
}

impl App {
    fn profile_repair_confirmation(&mut self, ctx: &egui::Context) {
        if !self.profile_repair_confirmation_open {
            return;
        }
        let mut confirm = false;
        let mut close = false;
        egui::Modal::new(egui::Id::new("profile_repair_confirmation")).show(ctx, |ui| {
            let heading = ui.heading(self.language.message("ui.profile-repair-title"));
            crate::ui::name_modal(ui, &heading);
            ui.label(self.language.message("ui.profile-repair-description"));
            ui.label(self.language.message("ui.profile-repair-backup-warning"));
            ui.horizontal(|ui| {
                if ui.button(self.language.message("ui.cancel")).clicked() {
                    close = true;
                }
                if ui
                    .button(self.language.message("ui.repair-and-save-profile"))
                    .clicked()
                {
                    confirm = true;
                }
            });
        });
        if close || confirm {
            self.profile_repair_confirmation_open = false;
        }
        if confirm {
            self.start_profile_repair();
        }
    }

    fn close_during_run_confirmation(&mut self, ctx: &egui::Context) {
        if !self.close_during_run_confirm_open {
            return;
        }
        if !self.running()
            && self
                .oauth_cleanup_activity
                .load(std::sync::atomic::Ordering::Acquire)
                == 0
        {
            self.close_during_run_confirm_open = false;
            return;
        }
        let mut open = true;
        egui::Modal::new(egui::Id::new("close_during_run_confirmation"))
            .show(ctx, |ui| {
                let modal_heading = ui.heading(self.language.message("ui.migration-still-running"));
crate::ui::name_modal(ui, &modal_heading);
                if self.running() {
                    ui.label(self.language.message("ui.this-desktop-owns-the-migration-controller-closing-the-window-will-interrup-27f78da0f7"));
                    ui.label(self.language.message("ui.to-stop-safely-use-stop-migration-in-activity-and-wait-for-the-run-to-finis-e79da693d4"));
                } else {
                    ui.label(self.language.message("ui.oauth-cleanup-active-close-warning"));
                }
                ui.horizontal(|ui| {
                    let stay = ui.button(self.language.message("ui.keep-window-open"));
                    if stay.clicked() {
                        open = false;
                    }
                    if ui.button(self.language.message("ui.go-to-activity")).clicked() {
                        self.active_view = WorkspaceView::Activity;
                        open = false;
                    }
                });
            });
        self.close_during_run_confirm_open = open;
    }

    fn current_dry_preflight_ready(&self) -> bool {
        let Some(job_id) = self.job_id.as_deref() else {
            return false;
        };
        let current_credentials = self.form.credential_binding_fingerprint();
        if self.preflight_credential_fingerprint.as_deref() != Some(current_credentials.as_str()) {
            return false;
        }
        let current_plan = crate::plan_identity::fingerprint_digest(&self.form.plan_fingerprint());
        let durable_plan_matches = matches!(
            self.store.preflight_plan(job_id),
            Ok(Some(ref fingerprint)) if fingerprint == &current_plan
        );
        let mailbox_ready = matches!(
            self.store.mailbox_state(job_id),
            Ok(Some(ref state)) if state == "ready" || state == "delta_required"
        );
        let project_ready = self.project_id.as_deref().is_some_and(|project_id| {
            self.store
                .project(project_id)
                .ok()
                .flatten()
                .is_some_and(|project| {
                    matches!(
                        project.phase,
                        core::Phase::Preflight
                            | core::Phase::Pilot
                            | core::Phase::Seed
                            | core::Phase::CatchUp
                            | core::Phase::FinalDelta
                            | core::Phase::Verification
                    )
                })
        });
        durable_plan_matches && mailbox_ready && project_ready
    }

    fn plan_view(&mut self, ui: &mut egui::Ui) {
        let colors = self.theme_colors();
        crate::ui::page_header(
            ui,
            self.language.message("ui.migration-plan"),
            self.language
                .text("Choose the systems and accounts involved in this migration."),
        );
        self.engine_setup_banner(ui);
        if self.running() {
            ui.label(
                egui::RichText::new(self.language.message("ui.plan-locked-during-migration"))
                    .small()
                    .color(colors.warning),
            );
            ui.add_space(8.0);
        }
        let dovecot = self.form.engine() == core::Engine::Dovecot;
        ui.add_enabled_ui(plan_configuration_enabled(self.running()), |ui| {
        crate::ui::card(ui, |ui| {
            crate::ui::form_row(ui, self.language.message("ui.plan-name"), |ui| {
                ui.add(crate::ui::field(&mut self.form.profile.name).desired_width(360.0))
            });
            if dovecot {
                // The expert method lives under Advanced; never leave it as
                // hidden state that changes destination semantics.
                ui.label(
                    egui::RichText::new(format!(
                        "{} · {}",
                        self.language.message("ui.migration-method"),
                        self.language.message("ui.local-dovecot-migration-doveadm")
                    ))
                    .small()
                    .color(colors.warning),
                );
            }
        });
        crate::ui::card(ui, |ui| {
            egui::CollapsingHeader::new(
                egui::RichText::new(self.language.message("ui.advanced-migration-settings"))
                    .strong().family(crate::ui::fonts::medium()),
            )
            .id_salt("advanced_migration_settings")
            .show(ui, |ui| {
                crate::ui::section_label(ui, self.language.message("ui.migration-method"));
                ui.horizontal_wrapped(|ui| {
                    ui.radio_value(
                        &mut self.form.profile.engine,
                        core::Engine::ImapSync,
                        self.language.message("ui.standard-imap-migration-imapsync"),
                    );
                    ui.radio_value(
                        &mut self.form.profile.engine,
                        core::Engine::Dovecot,
                        self.language.message("ui.local-dovecot-migration-doveadm"),
                    );
                });
                ui.label(
                    egui::RichText::new(self.language.text(if self.form.engine() == core::Engine::Dovecot {
                        "Advanced method: runs local Dovecot tools and follows Dovecot-specific destination semantics."
                    } else {
                        "Recommended for provider-to-provider moves; runs the imapsync engine."
                    }))
                    .small()
                    .color(colors.text_secondary),
                );
                ui.add_space(8.0);
                // Buttons carry their own names; "Tools" is a group caption,
                // not a field label, so it is not linked to them.
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(self.language.message("ui.tools"))
                            .color(ui.visuals().weak_text_color()),
                    );
                    if ui
                        .button(format!(
                            "{}…",
                            self.language.message("ui.os-keyring-credentials")
                        ))
                        .clicked()
                    {
                        self.keyring_open = true;
                        self.prefill_oauth_registration();
                    }
                    if ui
                        .button(format!(
                            "{}…",
                            self.language.message("ui.choose-migration-engine")
                        ))
                        .clicked()
                    {
                        self.engine_open = true;
                    }
                });
            });
        });
        ui.add_space(16.0);
        if ui.available_width() < 900.0 {
            self.endpoint_plan_panel(ui, true, dovecot, colors.info);
            self.endpoint_plan_panel(ui, false, dovecot, colors.success);
        } else {
            ui.columns(2, |columns| {
                self.account_card(&mut columns[0], true, dovecot, colors.info);
                self.account_card(&mut columns[1], false, dovecot, colors.success);
            });
            ui.columns(2, |columns| {
                self.connection_settings_section(&mut columns[0], true, dovecot);
                self.connection_settings_section(&mut columns[1], false, dovecot);
            });
        }
        ui.add_space(12.0);
        let mutation_policy = self.form.profile.destination_mutation_policy();
        let folder_summary = if self.form.profile.justfolders {
            self.language.message("ui.folders-only")
        } else if self.form.profile.automap {
            self.language.message("ui.mail-and-standard-folder-mapping")
        } else {
            self.language.message("ui.mail-and-original-folder-names")
        };
        // The level this plan can actually establish, not the one its engine
        // could reach with other settings: automap or header mutation leaves
        // an imapsync plan with counts-only evidence.
        let plan_assurance = crate::runner::plan_assurance(&self.form);
        let verification_summary = match plan_assurance {
            core::AssuranceLevel::Aggregate => self.language.message("ui.level-1-aggregate-evidence"),
            core::AssuranceLevel::Metadata => self
                .language
                .message("ui.level-2-metadata-reconciliation-plan-dependent"),
            core::AssuranceLevel::Content => self
                .language
                .message("ui.level-3-bounded-content-fingerprints"),
        };
        let verification_limitation = crate::runner::message_verification_limitation(&self.form);
        if self
            .policy_assurance_cache
            .as_ref()
            .is_none_or(|(read_at, _)| read_at.elapsed() >= std::time::Duration::from_secs(1))
        {
            self.policy_assurance_cache = Some((
                std::time::Instant::now(),
                crate::controller::policy_required_assurance(),
            ));
        }
        let (policy_shortfall, policy_error) = match self
            .policy_assurance_cache
            .as_ref()
            .map(|(_, required)| required.clone())
        {
            Some(Ok(required)) => (required.filter(|required| *required > plan_assurance), None),
            Some(Err(error)) => (None, Some(error)),
            None => (None, None),
        };
        crate::ui::card(ui, |ui| {
            ui.heading(self.language.message("ui.migration-policy"));
            egui::Grid::new("migration_policy_summary")
                .num_columns(2)
                .striped(false)
                .spacing([16.0, 5.0])
                .show(ui, |ui| {
                    ui.label(self.language.message("ui.folder-handling"));
                    ui.label(folder_summary);
                    ui.end_row();
                    ui.label(self.language.message("ui.destination-behavior"));
                    ui.label(
                        egui::RichText::new(self.language.text(mutation_policy.label())).color(
                            if mutation_policy.may_remove_destination_state() {
                                colors.danger
                            } else {
                                colors.success
                            },
                        ),
                    );
                    ui.end_row();
                    ui.label(self.language.message("ui.verification"));
                    ui.label(verification_summary);
                    ui.end_row();
                });
            if let Some(limitation) = verification_limitation {
                ui.label(
                    egui::RichText::new(self.language.text(limitation))
                        .small()
                        .color(colors.warning),
                );
            }
            if let Some(required) = policy_shortfall {
                ui.label(
                    egui::RichText::new(
                        self.language
                            .message("ui.assurance-below-policy")
                            .replace("{required}", self.language.message(assurance_label_key(required))),
                    )
                    .color(colors.danger),
                );
            }
            if let Some(error) = policy_error {
                ui.label(
                    egui::RichText::new(
                        self.language
                            .message("ui.organization-policy-could-not-be-loaded"),
                    )
                    .color(colors.danger),
                );
                ui.label(egui::RichText::new(error).small().color(colors.text_secondary));
            }
        });
        ui.add_space(8.0);
        egui::CollapsingHeader::new(
            self.language
                .message("ui.provider-qualification-and-detailed-simulation"),
        )
        .id_salt("provider_qualification_and_simulation")
        .show(ui, |ui| {
            self.provider_qualification_card(ui);
            ui.add_space(8.0);
            self.migration_simulation_card(ui);
        });
        if !dovecot {
            ui.add_space(16.0);
            egui::CollapsingHeader::new(self.language.message("ui.advanced-engine-options"))
                .id_salt("advanced_engine_options")
                .show(ui, |ui| {
                    crate::ui::card(ui, |ui| {
                        crate::ui::section_label(ui, self.language.message("ui.imapsync-options"));
                        ui.horizontal_wrapped(|ui| {
                            ui.checkbox(
                                &mut self.form.profile.automap,
                                self.language
                                    .message("ui.map-standard-folders-automatically"),
                            );
                            ui.checkbox(
                                &mut self.form.profile.justfolders,
                                self.language.message("ui.folders-only"),
                            );
                            ui.checkbox(
                                &mut self.form.profile.addheader,
                                self.language
                                    .message("ui.add-message-id-header-when-needed"),
                            );
                        });
                        crate::ui::section_label(
                            ui,
                            self.language.message("ui.typed-folder-mappings"),
                        );
                        ui.label(self.language.message("ui.typed-folder-mappings-description"));
                        self.special_folder_mapping_section(ui);
                        let mut remove_mapping = None;
                        for (index, rule) in self.form.profile.folder_mapping_rules.iter().enumerate() {
                            ui.horizontal(|ui| {
                                let label = if rule.exclude {
                                    format!(
                                        "{}: {}",
                                        self.language.message("ui.exclude"),
                                        rule.source
                                    )
                                } else {
                                    format!("{} → {}", rule.source, rule.destination)
                                };
                                ui.label(label);
                                if ui
                                    .small_button(self.language.message("ui.remove"))
                                    .clicked()
                                {
                                    remove_mapping = Some(index);
                                }
                            });
                        }
                        if let Some(index) = remove_mapping {
                            self.form.profile.folder_mapping_rules.remove(index);
                        }
                        ui.horizontal(|ui| {
                            ui.add(
                                crate::ui::field(&mut self.folder_mapping_source)
                                    .hint_text(self.language.message("ui.source-folder")),
                            );
                            ui.label("→");
                            ui.add(
                                crate::ui::field(&mut self.folder_mapping_destination)
                                    .hint_text(self.language.message("ui.destination-folder")),
                            );
                            ui.checkbox(
                                &mut self.folder_mapping_exclude,
                                self.language.message("ui.exclude-source-folder"),
                            );
                            let can_add = !self.folder_mapping_source.trim().is_empty()
                                && (self.folder_mapping_exclude
                                    || !self.folder_mapping_destination.trim().is_empty());
                            if ui
                                .add_enabled(
                                    can_add,
                                    egui::Button::new(
                                        self.language.message("ui.add-mapping"),
                                    ),
                                )
                                .clicked()
                            {
                                self.form.profile.folder_mapping_rules.push(
                                    crate::migration_plan::FolderMappingRule {
                                        source: self.folder_mapping_source.trim().to_owned(),
                                        destination: self.folder_mapping_destination.trim().to_owned(),
                                        exclude: self.folder_mapping_exclude,
                                    },
                                );
                                self.folder_mapping_source.clear();
                                self.folder_mapping_destination.clear();
                                self.folder_mapping_exclude = false;
                            }
                        });
                        Self::text_field(
                            ui,
                            self.language.message("ui.extra-imapsync-options"),
                            &mut self.form.profile.extra_options,
                        );
                        crate::ui::form_row(
                            ui,
                            self.language.message("ui.imapsync-executable"),
                            |ui| {
                                ui.add(
                                    crate::ui::field(
                                        &mut self.form.profile.imapsync_path,
                                    )
                                    .hint_text(
                                        self.language
                                            .text("Leave empty to use imapsync from PATH."),
                                    )
                                    .desired_width(f32::INFINITY),
                                )
                            },
                        );
                    })
                });
        }
        // Both engines: Dovecot backup mirrors, imapsync --delete2 deletes.
        let policy = self.form.profile.destination_mutation_policy();
        if policy.may_remove_destination_state() {
            ui.add_space(12.0);
            crate::ui::card(ui, |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "⚠ {}",
                        self.language.message("ui.destination-state-may-be-removed")
                    ))
                    .strong().family(crate::ui::fonts::medium())
                    .color(colors.danger),
                );
                ui.label(
                    egui::RichText::new(self.language.text(policy.warning())).color(colors.danger),
                );
            });
        }
        ui.add_space(16.0);
        crate::ui::card(ui, |ui| self.provider_runbook_panel(ui));
        });
        ui.add_space(8.0);
        egui::CollapsingHeader::new(self.language.message("ui.plan-tools"))
            .id_salt("plan_tools")
            .show(ui, |ui| {
                crate::ui::card(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .button(self.language.message("ui.save-create-project"))
                            .clicked()
                        {
                            self.create_project();
                        }
                        if ui
                            .add_enabled(
                                self.workspace_switch_allowed(),
                                egui::Button::new(self.language.message("ui.save-profile")),
                            )
                            .clicked()
                        {
                            if self.profile_available {
                                self.start_profile_save();
                            } else {
                                self.profile_repair_confirmation_open = true;
                            }
                        }
                        if ui
                            .button(self.language.message("ui.preview-command"))
                            .clicked()
                        {
                            self.preview = true;
                        }
                        if ui.button(self.language.message("ui.advanced")).clicked() {
                            self.advanced_open = true;
                        }
                    });
                });
            });
    }

    pub(crate) fn current_plan_workflow_step(&self) -> PlanWorkflowStep {
        let current_plan = crate::plan_identity::fingerprint_digest(&self.form.plan_fingerprint());
        let account_test_current = crate::controller::capability_observation_matches(
            self.capability_observation_fingerprint.as_deref(),
            &current_plan,
            self.capability_observation_credential_fingerprint
                .as_deref(),
            &self.account_test_credential_fingerprint(),
        ) && self.source_capabilities.is_some()
            && self.destination_capabilities.is_some()
            && crate::controller::configuration_readiness_errors(&self.form).is_empty();
        plan_workflow_step(
            !self.preflight.is_empty()
                && crate::controller::configuration_readiness_errors(&self.form).is_empty(),
            self.form.engine() == core::Engine::Dovecot,
            account_test_current,
            self.form.profile.source_tls == "plain"
                && self.form.profile.allow_insecure_source_transport
                && self.form.profile.destination_tls != "plain",
            self.current_dry_preflight_ready(),
        )
    }

    pub(crate) fn plan_workflow_hint(step: PlanWorkflowStep) -> &'static str {
        match step {
            PlanWorkflowStep::Assess => {
                "Check that the plan is complete before testing the accounts."
            }
            PlanWorkflowStep::TestAccounts => {
                "Sign in to both accounts and list their folders. Nothing is copied."
            }
            PlanWorkflowStep::DryPreflight => {
                "Rehearse the migration. Nothing is written to the destination."
            }
            PlanWorkflowStep::StartLive => {
                "The rehearsal passed for this exact plan. Start copying when you are ready; you will be asked to confirm."
            }
        }
    }

    /// Render the one primary readiness button (or Stop while running) and
    /// its hint. Shared by the Plan page and the Overview lifecycle card.
    pub(crate) fn plan_workflow_controls(&mut self, ui: &mut egui::Ui) {
        let colors = self.theme_colors();
        let workflow_step = self.current_plan_workflow_step();
        self.provider_qualification_banner(ui);
        if self.running() {
            if ui
                .button(self.language.message("ui.stop-migration"))
                .clicked()
            {
                self.stop_confirm_open = true;
                self.stop_confirm_focus_requested = false;
            }
        } else {
            let label = match workflow_step {
                PlanWorkflowStep::Assess => self.language.message("ui.assess-configuration"),
                PlanWorkflowStep::TestAccounts => {
                    if self.capability_receiver.is_some() {
                        self.language.text("Cancel account test")
                    } else {
                        self.language.message("ui.test-both-accounts")
                    }
                }
                PlanWorkflowStep::DryPreflight => {
                    self.language.message("ui.run-preflight-3cd0b7eb")
                }
                PlanWorkflowStep::StartLive => self.language.message("ui.start-live-migration"),
            };
            let in_flight = workflow_step == PlanWorkflowStep::TestAccounts
                && self.capability_receiver.is_some();
            let clicked = if in_flight {
                ui.button(label).clicked()
            } else {
                crate::ui::primary_button(ui, label).clicked()
            };
            if clicked {
                if in_flight {
                    if let Some(cancel) = &self.capability_probe_cancel {
                        cancel.store(true, std::sync::atomic::Ordering::Release);
                    }
                } else {
                    match workflow_step {
                        PlanWorkflowStep::Assess => self.assess_plan_on_request(),
                        PlanWorkflowStep::TestAccounts => self.start_capability_probe(),
                        PlanWorkflowStep::DryPreflight => {
                            self.form.dry_run = true;
                            self.start();
                        }
                        PlanWorkflowStep::StartLive => {
                            self.form.dry_run = false;
                            self.start();
                        }
                    }
                }
            }
        }
        let workflow_hint = if workflow_step == PlanWorkflowStep::DryPreflight
            && self.form.profile.source_tls == "plain"
            && self.form.profile.allow_insecure_source_transport
            && !self.form.profile.destination_tls.eq("plain")
            && self.capability_observation_fingerprint.is_none()
        {
            "Account testing is unavailable over plaintext. Your explicit insecure-source acknowledgement lets you continue with a dry rehearsal; live migration still requires its separate cleartext confirmation."
        } else {
            Self::plan_workflow_hint(workflow_step)
        };
        ui.label(
            egui::RichText::new(self.language.text(workflow_hint))
                .small()
                .color(colors.text_secondary),
        );
    }

    fn endpoint_plan_panel(
        &mut self,
        ui: &mut egui::Ui,
        source: bool,
        dovecot: bool,
        color: egui::Color32,
    ) {
        self.account_card(ui, source, dovecot, color);
        self.connection_settings_section(ui, source, dovecot);
    }

    /// Kept separate from the account card so the two-column layout can put
    /// both sides' headers on one row even when the cards differ in height.
    fn connection_settings_section(&mut self, ui: &mut egui::Ui, source: bool, dovecot: bool) {
        if self.oauth_cleanup_active() {
            ui.label(
                self.language
                    .message("ui.oauth-cleanup-locks-connection-settings"),
            );
            return;
        }
        let language = self.language;
        let fixed_endpoint = (source || !dovecot)
            && !matches!(
                self.effective_provider(source),
                ProviderPreset::GenericImap | ProviderPreset::CpanelDovecot
            );
        ui.add_space(10.0);
        let id_salt = if source {
            "source_connection_settings"
        } else {
            "destination_connection_settings"
        };
        egui::CollapsingHeader::new(language.message("ui.advanced-connection-settings"))
            .id_salt(id_salt)
            .show(ui, |ui| {
                crate::ui::card(ui, |ui| {
                    let endpoint = |profile: &crate::Profile| {
                        let fields = if source {
                            [
                                &profile.source_host,
                                &profile.source_port,
                                &profile.source_tls,
                                &profile.source_auth,
                            ]
                        } else {
                            [
                                &profile.destination_host,
                                &profile.destination_port,
                                &profile.destination_tls,
                                &profile.destination_auth,
                            ]
                        };
                        fields.map(Clone::clone)
                    };
                    let previous = endpoint(&self.form.profile);
                    if source || !dovecot {
                        let profile = &mut self.form.profile;
                        let (host, auth) = if source {
                            (&mut profile.source_host, &mut profile.source_auth)
                        } else {
                            (&mut profile.destination_host, &mut profile.destination_auth)
                        };
                        if fixed_endpoint {
                            Self::text_field(ui, language.message("ui.server"), host);
                        }
                        crate::ui::form_row(ui, language.message("ui.authentication"), |ui| {
                            egui::ComboBox::from_id_salt(("auth_method", source))
                                .selected_text(if auth_method_is_oauth(auth) {
                                    "OAuth 2.0 / XOAUTH2"
                                } else {
                                    language.message("ui.password")
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        auth,
                                        "password".into(),
                                        language.message("ui.password"),
                                    );
                                    ui.selectable_value(
                                        auth,
                                        "oauth2".into(),
                                        "OAuth 2.0 / XOAUTH2",
                                    );
                                })
                        });
                    }
                    if source {
                        Self::text_field(
                            ui,
                            language.message("ui.port"),
                            &mut self.form.profile.source_port,
                        );
                        Self::text_field(
                            ui,
                            language.message("ui.credential-id"),
                            &mut self.form.profile.source_credential_id,
                        );
                        Self::text_field(
                            ui,
                            language.message("ui.ca-bundle"),
                            &mut self.form.profile.source_ca_bundle,
                        );
                        if !dovecot {
                            Self::text_field(
                                ui,
                                language.message("ui.certificate-pin-sha-256"),
                                &mut self.form.profile.source_certificate_pin_sha256,
                            );
                        }
                        Self::tls_field(
                            ui,
                            language.message("ui.tls"),
                            &mut self.form.profile.source_tls,
                            "source_tls",
                        );
                        ui.checkbox(
                            &mut self.form.profile.allow_insecure_source_transport,
                            language.message("ui.allow-insecure-source-transport-review-carefully"),
                        );
                    } else if dovecot {
                        ui.label(
                            egui::RichText::new(
                                language.message("ui.destination-local-dovecot-storage"),
                            )
                            .color(self.theme_colors().text_secondary),
                        );
                        Self::text_field(
                            ui,
                            language.message("ui.credential-id"),
                            &mut self.form.profile.destination_credential_id,
                        );
                    } else {
                        Self::text_field(
                            ui,
                            language.message("ui.port"),
                            &mut self.form.profile.destination_port,
                        );
                        Self::text_field(
                            ui,
                            language.message("ui.credential-id"),
                            &mut self.form.profile.destination_credential_id,
                        );
                        Self::text_field(
                            ui,
                            language.message("ui.ca-bundle"),
                            &mut self.form.profile.destination_ca_bundle,
                        );
                        Self::text_field(
                            ui,
                            language.message("ui.certificate-pin-sha-256"),
                            &mut self.form.profile.destination_certificate_pin_sha256,
                        );
                        Self::tls_field(
                            ui,
                            language.message("ui.tls"),
                            &mut self.form.profile.destination_tls,
                            "destination_tls",
                        );
                    }
                    if endpoint(&self.form.profile) != previous {
                        self.forget_account_credentials(source);
                    }
                });
            });
    }

    fn text_field(ui: &mut egui::Ui, label: &str, value: &mut String) {
        crate::ui::form_row(ui, label, |ui| {
            ui.add(crate::ui::field(value).desired_width(f32::INFINITY))
        });
    }

    fn tls_field(ui: &mut egui::Ui, label: &str, value: &mut String, id_salt: &str) {
        crate::ui::form_row(ui, label, |ui| {
            egui::ComboBox::from_id_salt(id_salt)
                .selected_text(value.as_str())
                .show_ui(ui, |ui| {
                    for mode in ["imaps", "starttls", "plain"] {
                        ui.selectable_value(value, mode.to_owned(), mode);
                    }
                })
        });
    }

    fn provider_runbook_panel(&self, ui: &mut egui::Ui) {
        ui.collapsing(
            self.language.message("ui.provider-readiness-runbook"),
            |ui| {
                // Built only while expanded; the runbook allocates every step.
                let runbook = crate::core::provider_runbooks::RunbookGenerator::generate(
                    self.source_provider.runbook_name(),
                    self.destination_provider.runbook_name(),
                );
                ui.label(
                    self.language
                        .text("Read-only operational guidance. Preflight and live admission remain authoritative."),
                );
                ui.label(
                    self.language
                        .text("Guidance version: {}")
                        .replace("{}", &runbook.guidance_version),
                );
                ui.label(
                    egui::RichText::new(runbook.provider)
                        .strong().family(crate::ui::fonts::medium())
                        .color(self.theme_colors().info),
                );
                egui::ScrollArea::vertical()
                    .max_height(240.0)
                    .show(ui, |ui| {
                        for step in &runbook.pre_migration_checklist {
                            ui.separator();
                            ui.label(
                                egui::RichText::new(format!(
                                    "{}. {}",
                                    step.step_number, step.action
                                ))
                                .strong().family(crate::ui::fonts::medium()),
                            );
                            ui.label(format!("{} {}", self.language.message("ui.why"), step.why));
                            ui.label(format!(
                                "{} {}",
                                self.language.message("ui.success"),
                                step.success_indicator
                            ));
                        }
                        if !runbook.known_issues.is_empty() {
                            ui.separator();
                            ui.label(
                                egui::RichText::new(self.language.message("ui.known-provider-issues"))
                                    .strong().family(crate::ui::fonts::medium())
                                    .color(self.theme_colors().warning),
                            );
                            for issue in &runbook.known_issues {
                                ui.label(format!("{}: {}", issue.issue, issue.workaround));
                            }
                        }
                    });
            },
        );
    }
}

/// Locale key naming an assurance level for operators.
pub(crate) fn assurance_label_key(level: core::AssuranceLevel) -> &'static str {
    match level {
        core::AssuranceLevel::Aggregate => "ui.assurance-aggregate",
        core::AssuranceLevel::Metadata => "ui.assurance-metadata",
        core::AssuranceLevel::Content => "ui.assurance-content",
    }
}

#[cfg(test)]
mod workflow_tests {
    use super::{
        PlanWorkflowStep, plan_configuration_enabled, plan_workflow_step,
        selection_inspector_in_side_panel,
    };
    use crate::ui::WorkspaceView;

    #[test]
    fn plan_actions_follow_assess_test_preflight_live_sequence() {
        assert_eq!(
            plan_workflow_step(false, false, false, false, false),
            PlanWorkflowStep::Assess
        );
        assert_eq!(
            plan_workflow_step(true, false, false, false, false),
            PlanWorkflowStep::TestAccounts
        );
        assert_eq!(
            plan_workflow_step(true, false, true, false, false),
            PlanWorkflowStep::DryPreflight
        );
        assert_eq!(
            plan_workflow_step(true, false, true, false, true),
            PlanWorkflowStep::StartLive
        );
    }

    #[test]
    fn local_dovecot_skips_unsupported_imap_probe_step() {
        assert_eq!(
            plan_workflow_step(true, true, false, false, false),
            PlanWorkflowStep::DryPreflight
        );
    }

    #[test]
    fn plan_configuration_locks_only_while_a_migration_is_running() {
        assert!(plan_configuration_enabled(false));
        assert!(!plan_configuration_enabled(true));
    }

    #[test]
    fn batch_inspector_uses_a_side_panel_only_when_requested_and_wide() {
        assert!(!selection_inspector_in_side_panel(
            WorkspaceView::Mailboxes,
            true,
            false,
            true
        ));
        assert!(!selection_inspector_in_side_panel(
            WorkspaceView::Mailboxes,
            true,
            true,
            false
        ));
        assert!(!selection_inspector_in_side_panel(
            WorkspaceView::Mailboxes,
            false,
            true,
            true
        ));
        assert!(!selection_inspector_in_side_panel(
            WorkspaceView::Overview,
            true,
            true,
            true
        ));
        assert!(selection_inspector_in_side_panel(
            WorkspaceView::Mailboxes,
            true,
            true,
            true
        ));
    }

    #[test]
    fn active_migration_cancels_window_close_request() {
        use crate::ui::App;
        use eframe::App as EframeApp;
        use eframe::egui::{RawInput, ViewportCommand, ViewportEvent, ViewportId};

        let state_path = std::env::temp_dir().join(format!(
            "mailswiftsync-close-guard-{}.db",
            uuid::Uuid::new_v4()
        ));
        let mut app = App::from_state_path(Some(&state_path));
        let (_sender, receiver) = std::sync::mpsc::channel();
        app.receiver = Some(receiver);
        let context = crate::ui::styled_test_context();
        let mut frame = eframe::Frame::_new_kittest();
        let mut input = RawInput::default();
        input
            .viewports
            .entry(ViewportId::ROOT)
            .or_default()
            .events
            .push(ViewportEvent::Close);
        let output = context.run_ui(input, |ui| EframeApp::logic(&mut app, ui.ctx(), &mut frame));

        assert!(app.close_during_run_confirm_open);
        assert!(
            output.viewport_output[&ViewportId::ROOT]
                .commands
                .iter()
                .any(|command| matches!(command, ViewportCommand::CancelClose))
        );

        drop(app);
        let _ = std::fs::remove_file(&state_path);
        let _ = std::fs::remove_file(state_path.with_extension("lock"));
    }
}
