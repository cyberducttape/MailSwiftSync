//! Startup shell: the fatal screen shown when no state store could be opened,
//! and the restart path that lets the person retry or move the workspace
//! without quitting MailSwiftSync.
//!
//! Recovery never resets, moves, or deletes an existing ledger. Retrying
//! reopens the same path; choosing another folder starts a new, separate
//! workspace there and leaves the old ledger untouched.

use super::UiLanguage;
use crate::App;
use crate::bootstrap::BootstrapFailure;
use eframe::egui;
use std::path::{Path, PathBuf};

/// The window's contents: either the workspace, or the fatal screen while no
/// state store could be opened.
pub(crate) enum StartupShell {
    Running(Box<App>),
    Failed(BootstrapFailureScreen),
}

impl StartupShell {
    /// Open the workspace at `state_override`, or the default ledger.
    pub(crate) fn start(state_override: Option<PathBuf>) -> Self {
        let attempted = state_override
            .clone()
            .or_else(|| crate::storage_paths::persistent_state_path().ok());
        match App::try_from_state_path(state_override.as_deref()) {
            Ok(app) => Self::Running(Box::new(prepare(app))),
            Err(failure) => {
                eprintln!("{failure}");
                Self::Failed(BootstrapFailureScreen::new(
                    failure,
                    crate::ui::AppearancePreferences::load().language,
                    attempted,
                ))
            }
        }
    }

    /// Replace the current contents with a fresh start. The old workspace is
    /// dropped first so it releases its instance lock on the ledger.
    fn restart(&mut self, state_override: Option<PathBuf>) {
        let previous = std::mem::replace(self, Self::Failed(BootstrapFailureScreen::placeholder()));
        drop(previous);
        *self = Self::start(state_override);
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
        if let Self::Running(app) = self {
            app.logic(ctx, frame);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let request = match self {
            Self::Running(app) => {
                app.ui(ui, frame);
                app.take_workspace_restart_request()
            }
            Self::Failed(screen) => screen.show(ui),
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
    if let Some(url) = path.parent().and_then(folder_url) {
        ctx.open_url(egui::OpenUrl::new_tab(url));
    }
}

/// The `file:` URL of a folder. Built by the URL library rather than by
/// pasting the path into a string: Windows drive letters and separators,
/// spaces, `%`, `#`, `?` and non-ASCII names are encoded so the file manager
/// opens exactly this folder. `None` when the path cannot be made absolute
/// or has no URL form.
pub(crate) fn folder_url(folder: &Path) -> Option<String> {
    let folder = std::path::absolute(folder).ok()?;
    url::Url::from_directory_path(&folder)
        .ok()
        .map(String::from)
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

    /// Reserved and non-ASCII characters must survive the trip through the
    /// URL: the file manager has to open this folder, not a truncated one.
    #[test]
    fn folder_urls_encode_reserved_and_unicode_names() {
        let base = std::env::temp_dir();
        for name in [
            "with space",
            "100% done",
            "a#b",
            "what?",
            "Jürgen Übersicht",
            "Surat ✉ 文件",
        ] {
            let folder = base.join(name);
            let url = folder_url(&folder).expect("absolute folder has a URL");
            assert!(url.starts_with("file:///"), "{url}");
            assert!(url.ends_with('/'), "a folder URL ends with a slash: {url}");
            assert!(
                !url.contains(' ') && !url[8..].contains('#') && !url.contains('?'),
                "{url}"
            );
            let parsed = url::Url::parse(&url).unwrap();
            assert_eq!(parsed.to_file_path().unwrap(), folder, "{url}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_folder_urls_are_percent_encoded() {
        assert_eq!(
            folder_url(Path::new("/srv/Mail Box/100%/a#b/Jürgen")).as_deref(),
            Some("file:///srv/Mail%20Box/100%25/a%23b/J%C3%BCrgen/")
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_folder_urls_keep_the_drive_and_encode_the_rest() {
        assert_eq!(
            folder_url(Path::new(r"C:\Users\Jürgen\Mail Box\100%\a#b")).as_deref(),
            Some("file:///C:/Users/J%C3%BCrgen/Mail%20Box/100%25/a%23b/")
        );
        assert_eq!(
            folder_url(Path::new(r"\\server\share\Mail Box")).as_deref(),
            Some("file://server/share/Mail%20Box/")
        );
    }

    #[test]
    fn a_relative_folder_is_opened_from_the_current_directory() {
        let url = folder_url(Path::new("relative folder")).unwrap();
        let expected = std::env::current_dir().unwrap().join("relative folder");
        assert_eq!(
            url::Url::parse(&url).unwrap().to_file_path().unwrap(),
            expected
        );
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
            std::fs::set_permissions(root.join("chosen"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let chosen = workspace_in_folder(&root.join("chosen"));
        let shell = StartupShell::start(Some(chosen.clone()));
        let StartupShell::Running(app) = shell else {
            panic!("a writable chosen folder must open");
        };
        assert!(app.persistence_available, "{:?}", app.persistence_detail);
        assert_eq!(app.state_path.as_deref(), Some(chosen.as_path()));
        assert_eq!(std::fs::read(&old).unwrap(), b"not a database");
        drop(app);
        let _ = std::fs::remove_dir_all(&root);
    }
}
