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

/// Show the folder that contains `path` in the system file manager.
/// The error, for the status line, says why it could not be opened.
pub(crate) fn open_containing_folder(path: &Path) -> Result<(), String> {
    let folder = path
        .parent()
        .ok_or_else(|| format!("{} has no containing folder", path.display()))?;
    let folder = std::path::absolute(folder).map_err(|error| error.to_string())?;
    if !folder.is_dir() {
        return Err(format!("{} does not exist", folder.display()));
    }
    open_folder(&folder)
}

/// Windows: the shell opens the folder in Explorer. The path is passed as
/// it is, never through a command line, so commas, spaces, `%` and
/// non-ASCII names need no quoting.
#[cfg(windows)]
fn open_folder(folder: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    let file: Vec<u16> = folder.as_os_str().encode_wide().chain(Some(0)).collect();
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    // SAFETY: both strings are NUL-terminated UTF-16 buffers that outlive the
    // call; the optional arguments are null as documented.
    let result = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    // ShellExecuteW reports success with a value greater than 32.
    if result as isize > 32 {
        Ok(())
    } else {
        Err(format!(
            "Windows could not open it (error {})",
            result as isize
        ))
    }
}

/// macOS opens folders in Finder with `open`; other Unix desktops use
/// `xdg-open`, which starts the file manager the person configured.
#[cfg(not(windows))]
fn open_folder(folder: &Path) -> Result<(), String> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    run_folder_opener(program, folder, std::time::Duration::from_secs(2))
}

/// Start `program` with the folder as its only argument (no shell, no
/// URL) and wait up to `limit` for its verdict: openers hand the folder to
/// the file manager and exit, and a non-zero exit means no handler opened
/// it. One still running after `limit` is left to finish on its own.
#[cfg(not(windows))]
fn run_folder_opener(
    program: &str,
    folder: &Path,
    limit: std::time::Duration,
) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not start {program}: {error}"))?;
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{program} could not open it ({status})")),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Ok(None) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return Ok(());
            }
            Err(error) => return Err(error.to_string()),
        }
    }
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
    /// Why Open workspace folder did not work, shown until the next try.
    open_folder_error: Option<String>,
}

/// The status text when the folder could not be shown: the reason and the
/// path, so the person can still find it by hand.
pub(crate) fn folder_open_failure(language: UiLanguage, path: &Path, error: &str) -> String {
    let folder = path.parent().unwrap_or(path);
    language
        .message("ui.workspace-open-folder-failed")
        .replace("{error}", error)
        .replace("{path}", &folder.display().to_string())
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
            open_folder_error: None,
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
            if let Some(error) = &self.open_folder_error {
                ui.colored_label(ui.visuals().warn_fg_color, error);
            }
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
                    self.open_folder_error = open_containing_folder(path)
                        .err()
                        .map(|error| folder_open_failure(language, path, &error));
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

    /// The folder reaches the opener exactly, as one argument, whatever its
    /// name: no URL encoding or shell quoting is involved.
    #[cfg(unix)]
    #[test]
    fn the_opener_receives_the_folder_path_unchanged() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "mailswiftsync-opener-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let record = root.join("arguments");
        let opener = root.join("fake-opener");
        std::fs::write(
            &opener,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$#\" \"$1\" > '{}'\n",
                record.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).unwrap();
        for name in [
            "with space",
            "100% done",
            "a#b?c",
            "comma, folder",
            "Jürgen Übersicht",
            "Surat ✉ 文件",
        ] {
            let folder = root.join(name);
            std::fs::create_dir_all(&folder).unwrap();
            run_folder_opener(
                opener.to_str().unwrap(),
                &folder,
                std::time::Duration::from_secs(5),
            )
            .unwrap();
            let recorded = std::fs::read_to_string(&record).unwrap();
            assert_eq!(recorded, format!("1\n{}\n", folder.display()), "{name}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn an_opener_that_fails_or_is_missing_is_reported() {
        let folder = std::env::temp_dir();
        let error =
            run_folder_opener("false", &folder, std::time::Duration::from_secs(5)).unwrap_err();
        assert!(error.contains("could not open it"), "{error}");
        let error = run_folder_opener(
            "mailswiftsync-no-such-opener",
            &folder,
            std::time::Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(error.contains("could not start"), "{error}");
    }

    /// On the Windows and macOS CI runners the real handler opens a real
    /// folder whose name needs care (Explorer through ShellExecuteW, Finder
    /// through `open`). Only under CI, so a local test run opens no windows.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn the_native_file_manager_accepts_a_folder_with_an_awkward_name() {
        if std::env::var_os("CI").is_none() {
            return;
        }
        let folder = std::env::temp_dir().join(format!(
            "MailSwiftSync Jürgen, 100% #{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&folder).unwrap();
        open_containing_folder(&folder.join("state.db")).unwrap();
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn a_missing_folder_is_reported_with_its_path() {
        let missing = std::env::temp_dir()
            .join(format!(
                "mailswiftsync-missing-{}",
                uuid::Uuid::new_v4().simple()
            ))
            .join("state.db");
        let error = open_containing_folder(&missing).unwrap_err();
        assert!(error.contains("does not exist"), "{error}");
        let text = folder_open_failure(UiLanguage::English, &missing, &error);
        assert!(
            text.contains(&missing.parent().unwrap().display().to_string()),
            "the person can still find the folder: {text}"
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
