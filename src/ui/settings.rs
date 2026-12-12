use crate::App;
use crate::core;
use eframe::egui::{self, RichText};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SettingsAction {
    OpenMigrationPlan,
    OpenProjectBrowser,
    /// Reopen MailSwiftSync on this workspace ledger.
    SwitchWorkspace(std::path::PathBuf),
    /// Pick a folder for another workspace (opened, or created when empty).
    ChooseWorkspaceFolder,
    /// Take this workspace off the list; its data is left alone.
    ForgetWorkspace(std::path::PathBuf),
}

/// The open workspace, for the Settings dialog.
pub(crate) struct WorkspaceSummary<'a> {
    pub(crate) ledger: Option<&'a std::path::Path>,
    pub(crate) source: crate::workspace_location::WorkspaceSource,
    /// Other workspaces with what is known about their ledger.
    pub(crate) choices: Vec<(&'a std::path::Path, crate::workspace_location::Availability)>,
    /// Switching waits until no consequential background work is pending.
    pub(crate) can_switch: bool,
}

/// The other workspaces, each with its availability, an open button and
/// Remove from list, then Choose another folder.
fn workspace_rows(
    ui: &mut egui::Ui,
    language: crate::ui::UiLanguage,
    workspace: &WorkspaceSummary<'_>,
) -> Option<SettingsAction> {
    let default = crate::storage_paths::default_state_path();
    let mut action = None;
    if !workspace.choices.is_empty() {
        ui.label(
            RichText::new(language.message("ui.workspace-recent"))
                .strong()
                .family(crate::ui::fonts::medium()),
        );
    }
    for (path, available) in &workspace.choices {
        let is_default = default.as_deref() == Some(*path);
        let label = if is_default {
            language
                .message("ui.workspace-default-named")
                .replace("{path}", &path.display().to_string())
        } else {
            path.display().to_string()
        };
        ui.horizontal_wrapped(|ui| {
            // A missing default location is created on first use; any other
            // workspace must still be there to be opened.
            use crate::workspace_location::Availability;
            let openable =
                workspace.can_switch && (is_default || *available != Availability::Missing);
            if ui
                .add_enabled(openable, egui::Button::new(label))
                .on_disabled_hover_text(language.message(if workspace.can_switch {
                    "ui.workspace-unavailable-hint"
                } else {
                    "ui.workspace-switch-wait"
                }))
                .clicked()
            {
                action = Some(SettingsAction::SwitchWorkspace(path.to_path_buf()));
            }
            let status = match available {
                Availability::Checking => language.message("ui.workspace-checking").to_owned(),
                Availability::Available => language.message("ui.workspace-available").to_owned(),
                Availability::Missing if is_default => {
                    language.message("ui.workspace-default-new").to_owned()
                }
                Availability::Missing => language.message("ui.workspace-unavailable").to_owned(),
                Availability::NotResponding => {
                    language.message("ui.workspace-not-responding").to_owned()
                }
                Availability::Unknown(error) => language
                    .message("ui.workspace-check-failed")
                    .replace("{error}", error),
            };
            ui.label(RichText::new(status).size(12.0));
            if !is_default
                && ui
                    .small_button(language.message("ui.workspace-forget"))
                    .on_hover_text(language.message("ui.workspace-forget-hint"))
                    .clicked()
            {
                action = Some(SettingsAction::ForgetWorkspace(path.to_path_buf()));
            }
        });
    }
    if ui
        .add_enabled(
            workspace.can_switch,
            egui::Button::new(language.message("ui.workspace-choose-folder")),
        )
        .on_hover_text(language.message("ui.workspace-choose-folder-hint"))
        .on_disabled_hover_text(language.message("ui.workspace-switch-wait"))
        .clicked()
    {
        action = Some(SettingsAction::ChooseWorkspaceFolder);
    }
    if !workspace.can_switch {
        ui.label(RichText::new(language.message("ui.workspace-switch-wait")).size(12.0));
    }
    if workspace.source.environment_managed() {
        ui.label(RichText::new(language.message("ui.workspace-session-only")).size(12.0));
    }
    action
}

pub(crate) struct SettingsResult {
    pub(crate) action: Option<SettingsAction>,
    pub(crate) error: Option<String>,
}

/// Render operator/workspace settings without depending on the application
/// shell. Migration controls intentionally live on the plan screen; this
/// dialog only returns navigation actions to the shell.
pub(crate) fn show(
    ctx: &egui::Context,
    open: &mut bool,
    preferences: &mut crate::ui::AppearancePreferences,
    branding: &mut crate::branding::OperatorBranding,
    engine: core::Engine,
    workspace: WorkspaceSummary<'_>,
) -> SettingsResult {
    let theme = &mut preferences.theme;
    let dark_mode = &mut preferences.dark_mode;
    let ui_scale = &mut preferences.ui_scale;
    let language = &mut preferences.language;
    if !*open {
        return SettingsResult {
            action: None,
            error: None,
        };
    }
    let mut window_open = *open;
    let mut close_requested = false;
    let mut action = None;
    let mut error = None;
    crate::ui::dialog_window(ctx, language.message("ui.settings"), 560.0)
        .open(&mut window_open)
        .collapsible(false)
        .show(ctx, |ui| {
 crate::ui::dialog_body(ui, |ui| {
            ui.heading(language.message("ui.operator-settings"));
            ui.label(RichText::new(language.message("ui.appearance-and-workspace-tools-live-here-migration-connection-and-engine-ch-5f254b5b82")).color(if ui.visuals().dark_mode { crate::ui::ThemeColors::dark().text_secondary } else { crate::ui::ThemeColors::light().text_secondary }));
            ui.add_space(8.0);
            crate::ui::card(ui, |ui| {
                ui.heading(language.message("ui.appearance"));
                ui.horizontal(|ui| {
                    let field_label = ui.label(language.message("ui.color-pack"));
                    crate::ui::LabelledField::link_label(&egui::ComboBox::from_id_salt("appearance_theme")
                        .selected_text(theme.label())
                        .show_ui(ui, |ui| {
                            for option in crate::ui::ThemeKind::recommended() {
                                if ui.selectable_value(theme, *option, option.label()).clicked()
                                    && let Err(value) = (crate::ui::AppearancePreferences {
                                        theme: *theme,
                                        language: *language,
                                        dark_mode: *dark_mode,
                                        ui_scale: *ui_scale,
                                    }).save()
                                {
                                    error = Some(format!("{}: {value}", language.message("ui.could-not-save-appearance-preference")));
                                }
                            }
                        }), &field_label);
                });
                ui.collapsing(language.message("ui.additional-themes"), |ui| {
                    for option in crate::ui::ThemeKind::additional() {
                        if ui.selectable_value(theme, *option, option.label()).clicked()
                            && let Err(value) = (crate::ui::AppearancePreferences {
                                theme: *theme,
                                language: *language,
                                dark_mode: *dark_mode,
                                ui_scale: *ui_scale,
                            })
                            .save()
                        {
                            error = Some(format!(
                                "{}: {value}",
                                language.message("ui.could-not-save-appearance-preference")
                            ));
                        }
                    }
                });
                let theme_is_variable = matches!(theme, crate::ui::ThemeKind::Default);
                if theme_is_variable {
                    ui.horizontal(|ui| {
                        ui.label(language.message("ui.theme"));
                        let label = language.text(if *dark_mode { "Dark" } else { "Light" });
                        if ui.button(label).clicked() {
                            *dark_mode = !*dark_mode;
                            if let Err(value) = (crate::ui::AppearancePreferences {
                                theme: *theme,
                                language: *language,
                                dark_mode: *dark_mode,
                                ui_scale: *ui_scale,
                            })
                            .save()
                            {
                                error = Some(format!("{}: {value}", language.message("ui.could-not-save-appearance-preference")));
                            }
                        }
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.label(language.message("ui.theme"));
                        ui.label(RichText::new(theme.label()).color(if ui.visuals().dark_mode { crate::ui::ThemeColors::dark().text_secondary } else { crate::ui::ThemeColors::light().text_secondary }));
                        ui.label(RichText::new(language.message("ui.fixed-palette")).size(12.0).color(if ui.visuals().dark_mode { crate::ui::ThemeColors::dark().text_secondary } else { crate::ui::ThemeColors::light().text_secondary }));
                    });
                }
                ui.horizontal(|ui| {
                    ui.label(format!("{}: {:.0}%", language.message("ui.interface-size"), *ui_scale * 100.0));
                    let scale_before = *ui_scale;
                    if ui.button(language.message("ui.decrease")).clicked() {
                        *ui_scale = (*ui_scale - 0.10).max(0.90);
                    }
                    if ui.button(language.message("ui.increase")).clicked() {
                        *ui_scale = (*ui_scale + 0.10).min(crate::MAX_UI_SCALE);
                    }
                    if *ui_scale != scale_before
                        && let Err(value) = (crate::ui::AppearancePreferences {
                            theme: *theme,
                            language: *language,
                            dark_mode: *dark_mode,
                            ui_scale: *ui_scale,
                        })
                        .save()
                    {
                        error = Some(format!(
                            "{}: {value}",
                            language.message("ui.could-not-save-appearance-preference")
                        ));
                    }
                });
                ui.horizontal(|ui| {
                    let field_label = ui.label(language.message("ui.language"));
                    crate::ui::LabelledField::link_label(&egui::ComboBox::from_id_salt("appearance_language")
                        .selected_text(language.label())
                        .show_ui(ui, |ui| {
                            for option in crate::ui::UiLanguage::all() {
                                if ui.selectable_value(language, *option, option.label()).clicked()
                                    && let Err(value) = (crate::ui::AppearancePreferences {
                                        theme: *theme,
                                        language: *language,
                                        dark_mode: *dark_mode,
                                        ui_scale: *ui_scale,
                                    }).save()
                                {
                                    error = Some(format!("{}: {value}", language.message("ui.could-not-save-appearance-preference")));
                                }
                            }
                        }), &field_label);
                });
            });
            ui.add_space(8.0);
            crate::ui::card(ui, |ui| {
                ui.heading(language.message("ui.report-branding"));
                ui.label(RichText::new(language.message("ui.optional-applied-to-customer-proof-exports-as-an-issued-by-line-independent-90154a5591")).size(12.0).color(if ui.visuals().dark_mode { crate::ui::ThemeColors::dark().text_secondary } else { crate::ui::ThemeColors::light().text_secondary }));
                ui.horizontal(|ui| {
                    let field_label = ui.label(language.message("ui.agency-operator-name"));
                    crate::ui::LabelledField::link_label(&crate::ui::text_field(ui, &mut branding.name), &field_label);
                });
                ui.horizontal(|ui| {
                    let field_label = ui.label(language.message("ui.contact"));
                    crate::ui::LabelledField::link_label(&crate::ui::text_field(ui, &mut branding.contact), &field_label);
                });
                if ui.button(language.message("ui.save-report-branding")).clicked()
                    && let Err(value) = branding.save()
                {
                    error = Some(format!("{}: {value}", language.message("ui.could-not-save-report-branding")));
                }
            });
            ui.add_space(8.0);
            crate::ui::card(ui, |ui| {
                ui.heading(language.message("ui.workspace-tools"));
                if ui.button(language.message("ui.open-migration-plan-856d9db3")).clicked() {
                    action = Some(SettingsAction::OpenMigrationPlan);
                    close_requested = true;
                }
                if ui.button(language.message("ui.project-browser")).clicked() {
                    action = Some(SettingsAction::OpenProjectBrowser);
                    close_requested = true;
                }
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(language.message("ui.workspace-active"));
                    ui.monospace(workspace.ledger.map_or_else(
                        || language.message("ui.workspace-temporary").to_owned(),
                        |path| path.display().to_string(),
                    ));
                });
                ui.label(RichText::new(language.message(workspace.source.message_key())).size(12.0));
                if let Some(picked) = workspace_rows(ui, *language, &workspace) {
                    close_requested = matches!(picked, SettingsAction::SwitchWorkspace(_) | SettingsAction::ChooseWorkspaceFolder);
                    action = Some(picked);
                }
                ui.label(RichText::new(format!("{} {}. {}", language.message("ui.current-engine"), language.text(engine.label()), language.message("ui.connection-credentials-advanced-options-and-readiness-are-available-from-th-89dbcd1dd5"))).size(12.0).color(if ui.visuals().dark_mode { crate::ui::ThemeColors::dark().text_secondary } else { crate::ui::ThemeColors::light().text_secondary }));
            });
        })
 });
    *open = window_open && !close_requested;
    SettingsResult { action, error }
}

impl App {
    /// Take a workspace off the list of earlier workspaces. Its ledger and
    /// folder are not touched.
    pub(crate) fn forget_workspace(&mut self, ledger: &std::path::Path) {
        let result = self
            .workspace_location
            .as_ref()
            .map_or(Ok(()), |file| file.forget(ledger));
        match result {
            Ok(()) => {
                self.workspace_choices.retain(|path| path != ledger);
                let message = self
                    .language
                    .message("ui.workspace-forgotten")
                    .replace("{path}", &ledger.display().to_string());
                self.set_status(message, super::StatusSeverity::Success);
            }
            Err(error) => self.set_status(error, super::StatusSeverity::Error),
        }
    }

    pub(crate) fn settings_dialog(&mut self, ctx: &egui::Context) {
        let mut preferences = crate::ui::AppearancePreferences {
            theme: self.theme,
            language: self.language,
            dark_mode: self.dark_mode,
            ui_scale: self.ui_scale,
        };
        let can_switch = self.workspace_switch_allowed();
        self.workspace_availability.refresh(&self.workspace_choices);
        let result = show(
            ctx,
            &mut self.settings_open,
            &mut preferences,
            &mut self.branding,
            self.form.engine(),
            WorkspaceSummary {
                ledger: self
                    .state_path
                    .as_deref()
                    .filter(|_| self.persistence_available),
                source: self.workspace_source,
                choices: self
                    .workspace_choices
                    .iter()
                    .map(|path| {
                        (
                            path.as_path(),
                            self.workspace_availability.availability(path),
                        )
                    })
                    .collect(),
                can_switch,
            },
        );
        self.theme = preferences.theme;
        self.language = preferences.language;
        self.dark_mode = preferences.dark_mode;
        self.ui_scale = preferences.ui_scale;
        if let Some(error) = result.error {
            self.set_status(error, super::StatusSeverity::Error);
        }
        match result.action {
            Some(SettingsAction::OpenMigrationPlan) => {
                self.active_view = super::WorkspaceView::Plan;
            }
            Some(SettingsAction::OpenProjectBrowser) => {
                self.projects_open = true;
            }
            Some(SettingsAction::SwitchWorkspace(path)) => {
                self.workspace_restart_request = Some(
                    crate::workspace_location::WorkspaceAction::for_choice(&path),
                );
            }
            Some(SettingsAction::ChooseWorkspaceFolder) => {
                if let Some(path) = crate::ui::bootstrap_failure::choose_workspace_folder() {
                    self.workspace_restart_request =
                        Some(crate::workspace_location::WorkspaceAction::CreateNew(path));
                }
            }
            Some(SettingsAction::ForgetWorkspace(path)) => self.forget_workspace(&path),
            None => {}
        }
    }
}
