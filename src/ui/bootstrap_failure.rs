//! Startup shell: the fatal screen shown when no state store could be opened,
//! and the restart path that lets the person retry or move the workspace
//! without quitting MailSwiftSync.
//!
//! Recovery never resets, moves, or deletes an existing ledger. Retrying
//! reopens the same path; choosing another folder starts a new, separate
//! workspace there and leaves the old ledger untouched. A chosen workspace
//! that opens durably is remembered, so the next normal launch opens it
//! again (`MAILSWIFTSYNC_STATE_PATH` still wins).

use super::UiLanguage;
use crate::App;
use crate::bootstrap::BootstrapFailure;
use crate::workspace_location::{WorkspaceLocationFile, WorkspaceSource};
use eframe::egui;
use std::path::{Path, PathBuf};

/// The window's contents: either the workspace, or the fatal screen while no
/// state store could be opened.
pub(crate) struct StartupShell {
    contents: StartupContents,
    /// Where the chosen workspace is remembered; `None` in unit tests.
    location: Option<WorkspaceLocationFile>,
}

pub(crate) enum StartupContents {
    Running(Box<App>),
    Failed(BootstrapFailureScreen),
}

impl StartupShell {
    /// Open the workspace at `state_override`, or the one a normal launch
    /// opens: `MAILSWIFTSYNC_STATE_PATH`, the remembered choice, the default.
    pub(crate) fn start(state_override: Option<PathBuf>) -> Self {
        Self::start_with(state_override, WorkspaceLocationFile::user())
    }

    pub(crate) fn start_with(
        state_override: Option<PathBuf>,
        location: Option<WorkspaceLocationFile>,
    ) -> Self {
        let saved = location
            .as_ref()
            .map(WorkspaceLocationFile::load)
            .unwrap_or_default();
        let chosen = state_override.is_some();
        let resolved = match state_override {
            Some(path) => Ok((path, WorkspaceSource::Chosen)),
            None => crate::storage_paths::resolve_state_path(
                std::env::var_os("MAILSWIFTSYNC_STATE_PATH"),
                saved.current.clone(),
                dirs_next::data_local_dir(),
            ),
        };
        let attempted = resolved.as_ref().ok().map(|(path, _)| path.clone());
        let mut choices = saved.recent.clone();
        choices.extend(crate::storage_paths::default_state_path());
        let mut unique = Vec::new();
        for path in choices {
            if Some(&path) != attempted.as_ref() && !unique.contains(&path) {
                unique.push(path);
            }
        }
        let contents = match App::try_from_state_path(attempted.as_deref()) {
            Ok(mut app) => {
                app.workspace_source =
                    resolved.map_or(WorkspaceSource::Default, |(_, source)| source);
                app.workspace_choices = unique;
                // Remember a chosen workspace only once it opened durably:
                // a temporary fallback must never become the next start.
                if chosen
                    && app.persistence_available
                    && let (Some(file), Some(path)) = (&location, attempted.as_deref())
                    && let Err(error) =
                        file.remember(path, crate::storage_paths::default_state_path().as_deref())
                {
                    let message = app
                        .language
                        .message("ui.workspace-not-remembered")
                        .replace("{error}", &error);
                    app.set_status(message, crate::StatusSeverity::Warning);
                }
                StartupContents::Running(Box::new(prepare(app)))
            }
            Err(failure) => {
                eprintln!("{failure}");
                let mut screen = BootstrapFailureScreen::new(
                    failure,
                    crate::ui::AppearancePreferences::load().language,
                    attempted,
                );
                screen.workspace_choices = unique;
                StartupContents::Failed(screen)
            }
        };
        Self { contents, location }
    }

    /// Replace the current contents with a fresh start. The old workspace is
    /// dropped first so it releases its instance lock on the ledger.
    fn restart(&mut self, state_override: Option<PathBuf>) {
        let previous = std::mem::replace(
            &mut self.contents,
            StartupContents::Failed(BootstrapFailureScreen::placeholder()),
        );
        drop(previous);
        *self = Self::start_with(state_override, self.location.clone());
    }
}

fn prepare(mut app: App) -> App {
    #[cfg(debug_assertions)]
    crate::ui::debug_scene::apply(&mut app);
    app.enable_snapshot_worker();
    app.enable_queue_read_worker();
    app
}

impl eframe::App for StartupShell {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if let StartupContents::Running(app) = &mut self.contents {
            app.logic(ctx, frame);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let request = match &mut self.contents {
            StartupContents::Running(app) => {
                app.ui(ui, frame);
                app.take_workspace_restart_request()
            }
            StartupContents::Failed(screen) => screen.show(ui),
        };
        if let Some(state_override) = request {
            self.restart(state_override);
            ui.ctx().request_repaint();
        }
    }
}

/// Where a workspace chosen by the person lives: a new `MailSwiftSync`
/// folder inside the chosen folder, so MailSwiftSync creates (and secures)
/// the directory itself instead of changing permissions on the user's own.
pub(crate) fn workspace_in_folder(folder: &Path) -> PathBuf {
    folder.join("MailSwiftSync").join("state.db")
}

/// A plain-text report for a support request: version, platform, the ledger
/// path, and the errors. It contains no credentials or mailbox data.
pub(crate) fn startup_diagnostic_report(state_path: Option<&Path>, errors: &[&str]) -> String {
    let mut report = format!(
        "MailSwiftSync {}\nPlatform: {} {}\nWorkspace ledger: {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        state_path.map_or_else(
            || "unavailable".to_owned(),
            |path| path.display().to_string()
        ),
    );
    for error in errors {
        report.push_str(error);
        report.push('\n');
    }
    report
}

/// Ask the OS to show `path`'s folder in its file manager.
pub(crate) fn open_containing_folder(ctx: &egui::Context, path: &Path) {
    if let Some(folder) = path.parent() {
        ctx.open_url(egui::OpenUrl::new_tab(format!(
            "file://{}",
            folder.display()
        )));
    }
}

/// Offer the other known workspaces; returns the ledger the person picked.
/// The default location is named as such so it is recognisable.
pub(crate) fn workspace_choice_buttons(
    ui: &mut egui::Ui,
    language: UiLanguage,
    choices: &[PathBuf],
    enabled: bool,
) -> Option<PathBuf> {
    if choices.is_empty() {
        return None;
    }
    let default = crate::storage_paths::default_state_path();
    let mut picked = None;
    ui.label(
        egui::RichText::new(language.message("ui.workspace-recent"))
            .strong()
            .family(crate::ui::fonts::medium()),
    );
    for path in choices {
        let label = if Some(path) == default.as_ref() {
            language
                .message("ui.workspace-default-named")
                .replace("{path}", &path.display().to_string())
        } else {
            path.display().to_string()
        };
        if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
            picked = Some(path.clone());
        }
    }
    picked
}

/// Ask for a folder for a new workspace; `None` when the dialog is cancelled.
pub(crate) fn choose_workspace_folder() -> Option<PathBuf> {
    rfd::FileDialog::new()
        .pick_folder()
        .map(|folder| workspace_in_folder(&folder))
}

/// Replaces the workspace when bootstrap failed. It offers no migration
/// controls: without durable or temporary state nothing can be recorded.
pub(crate) struct BootstrapFailureScreen {
    failure: BootstrapFailure,
    language: UiLanguage,
    /// The ledger this start tried to open, when one could be determined.
    state_path: Option<PathBuf>,
    /// Other workspaces to try: remembered recent ones and the default.
    workspace_choices: Vec<PathBuf>,
}

impl BootstrapFailureScreen {
    pub(crate) fn new(
        failure: BootstrapFailure,
        language: UiLanguage,
        state_path: Option<PathBuf>,
    ) -> Self {
        Self {
            failure,
            language,
            state_path,
            workspace_choices: Vec::new(),
        }
    }

    fn placeholder() -> Self {
        Self::new(
            BootstrapFailure {
                durable: String::new(),
                temporary: String::new(),
            },
            UiLanguage::English,
            None,
        )
    }

    pub(crate) fn diagnostic_report(&self) -> String {
        startup_diagnostic_report(
            self.state_path.as_deref(),
            &[
                BootstrapFailure::SUMMARY,
                &self.failure.durable,
                &self.failure.temporary,
            ],
        )
    }

    /// Draw the screen; returns a restart request (the ledger to try) when
    /// the person asked to retry or chose another folder.
    fn show(&mut self, ui: &mut egui::Ui) -> Option<Option<PathBuf>> {
        let language = self.language;
        let mut request = None;
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(language.text("ui.bootstrap-failure-title"));
            ui.add_space(8.0);
            ui.label(language.text("ui.bootstrap-failure-summary"));
            ui.label(language.text("ui.bootstrap-failure-nothing-deleted"));
            ui.add_space(8.0);
            if let Some(path) = &self.state_path {
                ui.horizontal_wrapped(|ui| {
                    ui.label(language.text("ui.state-file"));
                    ui.monospace(path.display().to_string());
                });
            }
            ui.label(
                egui::RichText::new(language.text("ui.bootstrap-failure-details"))
                    .strong()
                    .family(crate::ui::fonts::medium()),
            );
            ui.monospace(&self.failure.durable);
            ui.monospace(&self.failure.temporary);
            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                if crate::ui::primary_button(ui, language.text("ui.bootstrap-failure-retry"))
                    .clicked()
                {
                    request = Some(self.state_path.clone());
                }
                if ui
                    .button(language.text("ui.workspace-choose-folder"))
                    .on_hover_text(language.text("ui.workspace-choose-folder-hint"))
                    .clicked()
                    && let Some(path) = choose_workspace_folder()
                {
                    request = Some(Some(path));
                }
                if let Some(path) = &self.state_path
                    && ui
                        .button(language.text("ui.workspace-open-folder"))
                        .clicked()
                {
                    open_containing_folder(ui.ctx(), path);
                }
                if ui
                    .button(language.text("ui.copy-diagnostic-report"))
                    .clicked()
                {
                    ui.ctx().copy_text(self.diagnostic_report());
                }
                if ui
                    .button(language.text("ui.bootstrap-failure-close"))
                    .clicked()
                {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.add_space(8.0);
            if let Some(path) =
                workspace_choice_buttons(ui, language, &self.workspace_choices, true)
            {
                request = Some(Some(path));
            }
        });
        request
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> BootstrapFailureScreen {
        BootstrapFailureScreen::new(
            BootstrapFailure {
                durable: "Persistent SQLite state unavailable: disk I/O error".into(),
                temporary: "SQLite in-memory store unavailable: out of memory".into(),
            },
            UiLanguage::English,
            Some(PathBuf::from(
                "/home/person/.local/share/mailswiftsync/state.db",
            )),
        )
    }

    #[test]
    fn failure_screen_renders_without_migration_controls() {
        let mut screen = screen();
        let context = crate::ui::styled_test_context();
        let output = context.run_ui(egui::RawInput::default(), |ui| {
            assert!(screen.show(ui).is_none());
        });
        assert!(!output.shapes.is_empty());
    }

    #[test]
    fn diagnostic_report_names_version_path_and_both_errors() {
        let report = screen().diagnostic_report();
        assert!(report.starts_with(&format!("MailSwiftSync {}", env!("CARGO_PKG_VERSION"))));
        assert!(report.contains("/home/person/.local/share/mailswiftsync/state.db"));
        assert!(report.contains("disk I/O error"));
        assert!(report.contains("out of memory"));
    }

    #[test]
    fn a_chosen_folder_gets_its_own_mailswiftsync_subfolder() {
        assert_eq!(
            workspace_in_folder(Path::new("/media/usb")),
            Path::new("/media/usb")
                .join("MailSwiftSync")
                .join("state.db")
        );
    }

    #[test]
    fn a_new_workspace_in_a_chosen_folder_is_durable_and_leaves_the_old_one_alone() {
        let root = std::env::temp_dir().join(format!(
            "mailswiftsync-startup-shell-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let old = root.join("old").join("state.db");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"not a database").unwrap();
        // The folder picker only returns folders that exist; this one is an
        // ordinary user folder that only its owner can write to. (A folder
        // writable by other users is refused, as for the default location.)
        std::fs::create_dir_all(root.join("chosen")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The preference folder is created inside this one.
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(root.join("chosen"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let chosen = workspace_in_folder(&root.join("chosen"));
        let location = WorkspaceLocationFile::at(root.join("config/workspace.toml"));
        let shell = StartupShell::start_with(Some(chosen.clone()), Some(location.clone()));
        let StartupContents::Running(app) = shell.contents else {
            panic!("a writable chosen folder must open");
        };
        assert!(app.persistence_available, "{:?}", app.persistence_detail);
        assert_eq!(app.state_path.as_deref(), Some(chosen.as_path()));
        assert_eq!(std::fs::read(&old).unwrap(), b"not a database");
        drop(app);

        // Quit, then start the way the desktop entry does: no path given.
        // The chosen workspace opens again, and the old ledger is untouched.
        if std::env::var_os("MAILSWIFTSYNC_STATE_PATH").is_none() {
            let shell = StartupShell::start_with(None, Some(location.clone()));
            let StartupContents::Running(app) = shell.contents else {
                panic!("the remembered workspace must open");
            };
            assert_eq!(app.state_path.as_deref(), Some(chosen.as_path()));
            assert_eq!(app.workspace_source, WorkspaceSource::Chosen);
            assert!(!app.workspace_choices.contains(&chosen));
            assert_eq!(
                app.workspace_choices.last(),
                crate::storage_paths::default_state_path().as_ref(),
                "the default workspace stays one click away"
            );
            drop(app);
        }
        assert_eq!(std::fs::read(&old).unwrap(), b"not a database");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A chosen folder that could not hold a durable ledger falls back to a
    /// temporary workspace for this session only; it is never remembered.
    #[test]
    fn a_workspace_that_did_not_open_durably_is_not_remembered() {
        let root = std::env::temp_dir().join(format!(
            "mailswiftsync-startup-unremembered-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        // A file where the workspace folder would have to be created.
        std::fs::write(root.join("blocked"), b"a file, not a folder").unwrap();
        let chosen = root.join("blocked").join("MailSwiftSync").join("state.db");
        let location = WorkspaceLocationFile::at(root.join("config/workspace.toml"));
        let shell = StartupShell::start_with(Some(chosen), Some(location.clone()));
        if let StartupContents::Running(app) = &shell.contents {
            assert!(!app.persistence_available);
        }
        drop(shell);
        assert_eq!(location.load().current, None);
        assert!(location.load().recent.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_failure_screen_offers_the_other_workspaces() {
        let other = PathBuf::from("/srv/mail/MailSwiftSync/state.db");
        let mut screen = screen();
        screen.workspace_choices = vec![other.clone()];
        let context = crate::ui::styled_test_context();
        context.enable_accesskit();
        let mut frame = |events: Vec<egui::Event>| {
            let mut request = None;
            let output = context.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| request = screen.show(ui),
            );
            (request, output.platform_output.accesskit_update)
        };
        let (request, update) = frame(Vec::new());
        assert!(request.is_none(), "nothing is chosen without a click");
        let label = other.display().to_string();
        let button = update
            .expect("accessibility tree")
            .nodes
            .into_iter()
            .find(|(_, node)| {
                node.role() == egui::accesskit::Role::Button && node.label() == Some(label.as_str())
            })
            .map(|(id, _)| id)
            .expect("a button for the other workspace");
        let (request, _) = frame(vec![egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: button,
                data: None,
            },
        )]);
        assert_eq!(request, Some(Some(other)));
    }
}
