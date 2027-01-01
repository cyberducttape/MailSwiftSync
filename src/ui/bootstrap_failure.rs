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
use crate::workspace_location::{
    PreferenceProblem, SavedWorkspaces, WorkspaceAction, WorkspaceLocationFile, WorkspaceSource,
    ledger_is_missing,
};
use eframe::egui;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The window's contents: either the workspace, or the fatal screen while no
/// state store could be opened.
pub(crate) struct StartupShell {
    contents: StartupContents,
    /// Where the chosen workspace is remembered; `None` in unit tests.
    location: Option<WorkspaceLocationFile>,
    /// `MAILSWIFTSYNC_STATE_PATH` as it was when MailSwiftSync started.
    environment: Option<OsString>,
    /// What this start tried to open, for Try again.
    attempt: Attempt,
    /// Check the workspace's storage on a worker before opening it, so a
    /// disconnected share cannot freeze the window (the desktop app); unit
    /// tests open synchronously.
    background: Option<StorageCheck>,
}

/// How the workspace's storage is touched before it is opened.
type StorageCheck = fn(&Path);

pub(crate) enum StartupContents {
    Running(Box<App>),
    Failed(BootstrapFailureScreen),
    Opening(OpeningScreen),
}

/// Shown while the workspace's storage is checked on a worker thread.
pub(crate) struct OpeningScreen {
    language: UiLanguage,
    attempt: Attempt,
    started: std::time::Instant,
    answered: std::sync::mpsc::Receiver<Box<StartupShell>>,
    pending: Option<Box<dyn FnOnce() + Send>>,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for OpeningScreen {
    fn drop(&mut self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

impl OpeningScreen {
    /// After this long the screen says the storage may be disconnected and
    /// offers a way out.
    const SLOW: std::time::Duration = std::time::Duration::from_secs(2);

    fn start(
        language: UiLanguage,
        attempt: Attempt,
        check: StorageCheck,
        location: Option<WorkspaceLocationFile>,
        environment: Option<OsString>,
        previous: Option<Box<App>>,
    ) -> Self {
        let (sender, answered) = std::sync::mpsc::sync_channel(0);
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = cancelled.clone();
        let target = attempt.clone();
        let work = move || {
            // Reader shutdown, schema checks and migrations can all block.
            drop(previous);
            if let Some(path) = &target.path {
                check(path);
            }
            if stop.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            let (saved, problem) = location
                .as_ref()
                .map(WorkspaceLocationFile::load_checked)
                .unwrap_or_default();
            let mut opening = target.clone();
            // Only the accepted result may change the next launch preference.
            opening.remember = false;
            let mut shell = StartupShell::open(opening, location, environment, &saved, problem);
            shell.attempt = target;
            shell.background = Some(check);
            let _ = sender.send(Box::new(shell));
        };
        let mut screen = Self {
            language,
            attempt,
            started: std::time::Instant::now(),
            answered,
            pending: Some(Box::new(work)),
            cancelled,
        };
        screen.launch();
        screen
    }

    fn launch(&mut self) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        struct Permit;
        impl Drop for Permit {
            fn drop(&mut self) {
                ACTIVE.fetch_sub(1, Ordering::Release);
            }
        }
        // An abandoned syscall keeps its slot. Only the current request
        // waits for capacity, without allocating a waiting thread.
        if self.pending.is_some()
            && ACTIVE
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    (n < 2).then_some(n + 1)
                })
                .is_ok()
        {
            let permit = Permit;
            let work = self.pending.take().expect("pending workspace");
            std::thread::spawn(move || {
                let _permit = permit;
                work();
            });
        }
    }

    fn slow(&self) -> bool {
        self.started.elapsed() >= Self::SLOW
    }

    fn show(&mut self, ui: &mut egui::Ui) -> Option<WorkspaceAction> {
        let language = self.language;
        let mut request = None;
        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.heading(language.message("ui.workspace-opening"));
            });
            if let Some(path) = &self.attempt.path {
                ui.monospace(path.display().to_string());
            }
            if self.slow() {
                ui.add_space(8.0);
                ui.label(language.message("ui.workspace-opening-slow"));
                ui.horizontal_wrapped(|ui| {
                    if crate::ui::primary_button(
                        ui,
                        language.message("ui.workspace-opening-default"),
                    )
                    .clicked()
                    {
                        request = Some(WorkspaceAction::ReturnToDefault);
                    }
                    if ui
                        .button(language.text("ui.workspace-choose-folder"))
                        .clicked()
                        && let Some(path) = choose_workspace_folder()
                    {
                        request = Some(WorkspaceAction::CreateNew(path));
                    }
                    if ui
                        .button(language.text("ui.bootstrap-failure-close"))
                        .clicked()
                    {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            }
        });
        request
    }
}

/// Touch the workspace's storage the way opening it will: the folder and
/// the ledger. Only its completion matters, not the answer.
fn touch_storage(ledger: &Path) {
    if let Some(folder) = ledger.parent() {
        let _ = std::fs::symlink_metadata(folder);
    }
    let _ = std::fs::symlink_metadata(ledger);
}

/// One attempt to open a workspace, with where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Attempt {
    /// `None` when no location could be determined at all.
    path: Option<PathBuf>,
    source: WorkspaceSource,
    /// Reopening a workspace used before: its ledger must exist already,
    /// and nothing is created when it does not.
    must_exist: bool,
    /// Remember it for the next normal launch once it opened durably.
    remember: bool,
}

impl Attempt {
    /// What a normal launch opens: the environment, the remembered choice
    /// (which must still exist), or the default location.
    fn normal(environment: Option<OsString>, saved: &SavedWorkspaces) -> Self {
        match crate::storage_paths::resolve_state_path(
            environment,
            saved.current.clone(),
            dirs_next::data_local_dir(),
        ) {
            Ok((path, source)) => Self {
                path: Some(path),
                must_exist: source == WorkspaceSource::Chosen,
                source,
                remember: false,
            },
            Err(_) => Self {
                path: None,
                source: WorkspaceSource::Default,
                must_exist: false,
                remember: false,
            },
        }
    }

    /// The attempt for an interactive request. While the environment
    /// selects the workspace, a choice applies to this session only.
    fn interactive(
        action: WorkspaceAction,
        previous: &Self,
        environment: Option<OsString>,
        saved: &SavedWorkspaces,
    ) -> Self {
        let managed = environment.is_some();
        let chosen_source = if managed {
            WorkspaceSource::Session
        } else {
            WorkspaceSource::Chosen
        };
        match action {
            WorkspaceAction::RetryCurrent if previous.path.is_none() => {
                Self::normal(environment, saved)
            }
            WorkspaceAction::RetryCurrent => previous.clone(),
            WorkspaceAction::OpenExisting(path) => Self {
                path: Some(path),
                source: chosen_source,
                must_exist: true,
                remember: !managed,
            },
            WorkspaceAction::CreateNew(path) => Self {
                path: Some(path),
                source: chosen_source,
                must_exist: false,
                remember: !managed,
            },
            WorkspaceAction::ReturnToDefault => Self {
                path: crate::storage_paths::default_state_path(),
                source: if managed {
                    WorkspaceSource::Session
                } else {
                    WorkspaceSource::Default
                },
                must_exist: false,
                remember: !managed,
            },
        }
    }
}

impl StartupShell {
    /// Open the workspace a normal launch opens: `MAILSWIFTSYNC_STATE_PATH`,
    /// the remembered choice, or the default.
    pub(crate) fn start() -> Self {
        Self::start_in_background(
            None,
            WorkspaceLocationFile::user(),
            std::env::var_os("MAILSWIFTSYNC_STATE_PATH"),
            touch_storage,
        )
    }

    /// Like [`StartupShell::start_with`], but the workspace's storage is
    /// checked on a worker first (`check`), and every later reopen too.
    pub(crate) fn start_in_background(
        action: Option<WorkspaceAction>,
        location: Option<WorkspaceLocationFile>,
        environment: Option<OsString>,
        check: StorageCheck,
    ) -> Self {
        let (saved, _) = location
            .as_ref()
            .map(WorkspaceLocationFile::load_checked)
            .unwrap_or_default();
        let normal = Attempt::normal(environment.clone(), &saved);
        let attempt = match action {
            None => normal,
            Some(action) => Attempt::interactive(action, &normal, environment.clone(), &saved),
        };
        Self {
            contents: StartupContents::Opening(OpeningScreen::start(
                crate::ui::AppearancePreferences::load().language,
                attempt.clone(),
                check,
                location.clone(),
                environment.clone(),
                None,
            )),
            location,
            environment,
            attempt,
            background: Some(check),
        }
    }

    /// Poll without doing any ledger I/O on the rendering thread.
    pub(crate) fn advance_opening(&mut self) {
        let StartupContents::Opening(screen) = &mut self.contents else {
            return;
        };
        screen.launch();
        if let Ok(shell) = screen.answered.try_recv() {
            *self = *shell;
            self.remember_opened();
        }
    }

    /// Open synchronously, for tests: the desktop app goes through
    /// [`StartupShell::start_in_background`].
    #[cfg(test)]
    pub(crate) fn start_with(
        action: Option<WorkspaceAction>,
        location: Option<WorkspaceLocationFile>,
        environment: Option<OsString>,
    ) -> Self {
        let (saved, problem) = location
            .as_ref()
            .map(WorkspaceLocationFile::load_checked)
            .unwrap_or_default();
        let normal = Attempt::normal(environment.clone(), &saved);
        let attempt = match action {
            None => normal,
            Some(action) => Attempt::interactive(action, &normal, environment.clone(), &saved),
        };
        Self::open(attempt, location, environment, &saved, problem)
    }

    fn open(
        attempt: Attempt,
        location: Option<WorkspaceLocationFile>,
        environment: Option<OsString>,
        saved: &SavedWorkspaces,
        problem: Option<PreferenceProblem>,
    ) -> Self {
        let mut choices = saved.recent.clone();
        choices.extend(crate::storage_paths::default_state_path());
        let mut unique = Vec::new();
        for path in choices {
            if Some(&path) != attempt.path.as_ref() && !unique.contains(&path) {
                unique.push(path);
            }
        }
        // A workspace used before is only reopened, never recreated: when
        // its ledger is gone (an unmounted drive, a disconnected share)
        // nothing is opened, created or locked there, not even its folder.
        if attempt.must_exist
            && let Some(path) = attempt.path.as_deref()
            && ledger_is_missing(path)
        {
            let mut screen = BootstrapFailureScreen::missing(
                crate::ui::AppearancePreferences::load().language,
                path.to_owned(),
            );
            screen.workspace_choices = unique;
            return Self {
                contents: StartupContents::Failed(screen),
                location,
                environment,
                attempt,
                background: None,
            };
        }
        let mode = if attempt.must_exist {
            crate::core::WorkspaceOpenMode::ExistingOnly
        } else {
            crate::core::WorkspaceOpenMode::CreateIfMissing
        };
        let contents = match App::try_from_state_path_with_mode(attempt.path.as_deref(), None, mode)
        {
            Ok(mut app) => {
                app.workspace_source = attempt.source;
                app.workspace_choices = unique;
                app.workspace_location = location.clone();
                // The saved choice exists but could not be used, so this is
                // the default workspace: say so, rather than let it look as
                // if every earlier migration had disappeared.
                if environment.is_none()
                    && let (Some(problem), Some(file)) = (&problem, &location)
                {
                    let message = app
                        .language
                        .message("ui.workspace-preference-problem")
                        .replace("{file}", &file.path().display().to_string())
                        .replace(
                            "{problem}",
                            &describe_preference_problem(app.language, problem),
                        );
                    app.set_status(message, crate::StatusSeverity::Warning);
                }
                StartupContents::Running(Box::new(prepare(app)))
            }
            // The ledger disappeared after the check above (the storage was
            // disconnected meanwhile): the same screen, nothing created.
            Err(failure) if failure.ledger_missing => {
                let mut screen = BootstrapFailureScreen::missing(
                    crate::ui::AppearancePreferences::load().language,
                    attempt.path.clone().unwrap_or_default(),
                );
                screen.workspace_choices = unique;
                StartupContents::Failed(screen)
            }
            Err(failure) => {
                eprintln!("{failure}");
                let mut screen = BootstrapFailureScreen::new(
                    failure,
                    crate::ui::AppearancePreferences::load().language,
                    attempt.path.clone(),
                );
                screen.workspace_choices = unique;
                StartupContents::Failed(screen)
            }
        };
        let mut shell = Self {
            contents,
            location,
            environment,
            attempt,
            background: None,
        };
        shell.remember_opened();
        shell
    }

    fn remember_opened(&mut self) {
        let attempt = &self.attempt;
        let StartupContents::Running(app) = &mut self.contents else {
            return;
        };
        // Remember a chosen workspace only once it opened durably:
        // a temporary fallback must never become the next start.
        if attempt.remember
            && app.persistence_available
            && let (Some(file), Some(path)) = (&self.location, attempt.path.as_deref())
            && let Err(error) =
                file.remember(path, crate::storage_paths::default_state_path().as_deref())
        {
            let message = app
                .language
                .message("ui.workspace-not-remembered")
                .replace("{error}", &error);
            app.set_status(message, crate::StatusSeverity::Warning);
        }
    }

    /// Replace the current contents with a fresh start. The old workspace is
    /// dropped first so it releases its instance lock on the ledger.
    fn restart(&mut self, action: WorkspaceAction) {
        let mut previous = std::mem::replace(
            &mut self.contents,
            StartupContents::Failed(BootstrapFailureScreen::placeholder()),
        );
        if let StartupContents::Running(app) = &mut previous {
            app.cancel_all_autoconfig_lookups();
            app.cancel_pending_batch_admission();
        }
        let (saved, problem) = self
            .location
            .as_ref()
            .map(WorkspaceLocationFile::load_checked)
            .unwrap_or_default();
        let attempt = Attempt::interactive(action, &self.attempt, self.environment.clone(), &saved);
        if let Some(check) = self.background {
            self.attempt = attempt.clone();
            self.contents = StartupContents::Opening(OpeningScreen::start(
                crate::ui::AppearancePreferences::load().language,
                attempt,
                check,
                self.location.clone(),
                self.environment.clone(),
                match previous {
                    StartupContents::Running(app) => Some(app),
                    _ => None,
                },
            ));
            return;
        }
        drop(previous);
        *self = Self::open(
            attempt,
            self.location.clone(),
            self.environment.clone(),
            &saved,
            problem,
        );
    }
}

/// Why the saved workspace choice could not be used, in the person's
/// language (the underlying error is the operating system's text).
fn describe_preference_problem(language: UiLanguage, problem: &PreferenceProblem) -> String {
    match problem {
        PreferenceProblem::Unreadable(error) => language
            .message("ui.workspace-preference-unreadable")
            .replace("{error}", error),
        PreferenceProblem::Invalid(error) => language
            .message("ui.workspace-preference-invalid")
            .replace("{error}", error),
        PreferenceProblem::Oversized => language
            .message("ui.workspace-preference-oversized")
            .to_owned(),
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
        self.advance_opening();
        match &mut self.contents {
            StartupContents::Running(app) => app.logic(ctx, frame),
            // Keep checking whether the storage answered.
            StartupContents::Opening(_) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            }
            StartupContents::Failed(_) => {}
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let request = match &mut self.contents {
            StartupContents::Running(app) => {
                app.ui(ui, frame);
                app.take_workspace_restart_request()
            }
            StartupContents::Failed(screen) => screen.show(ui),
            StartupContents::Opening(screen) => screen.show(ui),
        };
        if let Some(action) = request {
            self.restart(action);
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

/// The verdict of a request to show a folder, which may arrive later: an
/// opener can take seconds to fail, and the window never waits for it.
pub(crate) struct FolderOpening(
    std::sync::mpsc::Receiver<Result<(), String>>,
    std::time::Instant,
);
const OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

impl FolderOpening {
    fn spawn(work: impl FnOnce() -> Result<(), String> + Send + 'static) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(work());
        });
        Self(receiver, std::time::Instant::now())
    }

    #[cfg(test)]
    fn finished(result: Result<(), String>) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel();
        let _ = sender.send(result);
        Self(receiver, std::time::Instant::now())
    }

    /// `None` while the opener is still running; then its final verdict.
    pub(crate) fn poll(&self) -> Option<Result<(), String>> {
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(std::sync::mpsc::TryRecvError::Empty) if self.1.elapsed() >= OPEN_TIMEOUT => {
                Some(Err("folder opener timed out".into()))
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Some(Err("the folder opener ended without a result".into()))
            }
        }
    }
}

/// Show the folder that contains `path` in the system file manager. The
/// returned handle reports, when known, why it could not be opened.
pub(crate) fn open_containing_folder(path: &Path) -> FolderOpening {
    let path = path.to_owned();
    let started = std::time::Instant::now();
    FolderOpening::spawn(move || {
        // Keep ownership even when the window times out on a disconnected mount.
        #[cfg(not(test))]
        static ACTIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        #[cfg(not(test))]
        let _guard = ACTIVE
            .try_lock()
            .map_err(|_| "a folder is still opening".to_string())?;
        let parent = path
            .parent()
            .ok_or_else(|| format!("{} has no containing folder", path.display()))?;
        let folder = std::path::absolute(parent).map_err(|error| error.to_string())?;
        if !folder.is_dir() {
            return Err(format!("{} does not exist", folder.display()));
        }
        if started.elapsed() >= OPEN_TIMEOUT {
            return Err("folder opener timed out".into());
        }
        open_folder(&folder)
    })
}

/// Windows: the shell opens the folder in Explorer. The path is passed as
/// it is, never through a command line, so commas, spaces, `%` and
/// non-ASCII names need no quoting. `ShellExecuteW` hands the folder to
/// Explorer and returns its verdict straight away.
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
    wait_for_opener(program, folder)
}

#[cfg(all(test, not(windows)))]
fn run_folder_opener(program: &str, folder: &Path) -> FolderOpening {
    let program = program.to_owned();
    let folder = folder.to_owned();
    FolderOpening::spawn(move || wait_for_opener(&program, &folder))
}

#[cfg(not(windows))]
fn wait_for_opener(program: &str, folder: &Path) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .arg(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not start {program}: {error}"))?;
    let started = std::time::Instant::now();
    loop {
        match child.try_wait().map_err(|error| error.to_string())? {
            Some(status) if status.success() => return Ok(()),
            Some(status) => return Err(format!("{program} could not open it ({status})")),
            None if started.elapsed() >= OPEN_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{program} timed out"));
            }
            None => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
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
    /// The ledger of a workspace used before was not found, so nothing was
    /// opened: offer to try again once the storage is back, or explicitly
    /// start a new, empty workspace there.
    missing: bool,
    /// Why Open workspace folder did not work, shown until the next try.
    open_folder_error: Option<String>,
    /// An opener that has not reported back yet.
    folder_opening: Option<FolderOpening>,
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
            workspace_choices: Vec::new(),
            missing: false,
            open_folder_error: None,
            folder_opening: None,
        }
    }

    /// The screen for a workspace used before whose ledger is gone.
    pub(crate) fn missing(language: UiLanguage, state_path: PathBuf) -> Self {
        let mut screen = Self::new(
            BootstrapFailure::ledger_missing(&state_path),
            language,
            Some(state_path),
        );
        screen.missing = true;
        screen
    }

    fn placeholder() -> Self {
        Self::new(
            BootstrapFailure {
                durable: String::new(),
                temporary: String::new(),
                ledger_missing: false,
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

    /// Draw the screen; returns a restart request when the person asked to
    /// retry, chose another folder, or picked another workspace.
    fn show(&mut self, ui: &mut egui::Ui) -> Option<WorkspaceAction> {
        let language = self.language;
        let mut request = None;
        egui::CentralPanel::default().show(ui, |ui| {
            if self.missing {
                ui.heading(language.text("ui.workspace-missing-title"));
                ui.add_space(8.0);
                ui.label(language.text("ui.workspace-missing-summary"));
            } else {
                ui.heading(language.text("ui.bootstrap-failure-title"));
                ui.add_space(8.0);
                ui.label(language.text("ui.bootstrap-failure-summary"));
            }
            ui.label(language.text("ui.bootstrap-failure-nothing-deleted"));
            ui.add_space(8.0);
            if let Some(path) = &self.state_path {
                ui.horizontal_wrapped(|ui| {
                    ui.label(language.text("ui.state-file"));
                    ui.monospace(path.display().to_string());
                });
            }
            if !self.missing {
                ui.label(
                    egui::RichText::new(language.text("ui.bootstrap-failure-details"))
                        .strong()
                        .family(crate::ui::fonts::medium()),
                );
                ui.monospace(&self.failure.durable);
                ui.monospace(&self.failure.temporary);
            }
            ui.add_space(12.0);
            if let Some(opening) = &self.folder_opening {
                match opening.poll() {
                    None => ui
                        .ctx()
                        .request_repaint_after(std::time::Duration::from_millis(200)),
                    Some(result) => {
                        self.folder_opening = None;
                        if let (Err(error), Some(path)) = (result, &self.state_path) {
                            self.open_folder_error =
                                Some(folder_open_failure(language, path, &error));
                        }
                    }
                }
            }
            if let Some(error) = &self.open_folder_error {
                ui.colored_label(ui.visuals().warn_fg_color, error);
            }
            ui.horizontal_wrapped(|ui| {
                if crate::ui::primary_button(ui, language.text("ui.bootstrap-failure-retry"))
                    .clicked()
                {
                    request = Some(WorkspaceAction::RetryCurrent);
                }
                if ui
                    .button(language.text("ui.workspace-choose-folder"))
                    .on_hover_text(language.text("ui.workspace-choose-folder-hint"))
                    .clicked()
                    && let Some(path) = choose_workspace_folder()
                {
                    request = Some(WorkspaceAction::CreateNew(path));
                }
                if let Some(path) = &self.state_path
                    && self.folder_opening.is_none()
                    && ui
                        .button(language.text("ui.workspace-open-folder"))
                        .clicked()
                {
                    self.open_folder_error = None;
                    self.folder_opening = Some(open_containing_folder(path));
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
            if self.missing
                && let Some(path) = &self.state_path
            {
                ui.add_space(8.0);
                ui.label(language.text("ui.workspace-missing-create-warning"));
                if ui
                    .button(language.text("ui.workspace-missing-create"))
                    .clicked()
                {
                    request = Some(WorkspaceAction::CreateNew(path.clone()));
                }
            }
            ui.add_space(8.0);
            if let Some(path) =
                workspace_choice_buttons(ui, language, &self.workspace_choices, true)
            {
                request = Some(WorkspaceAction::for_choice(&path));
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
                ledger_missing: false,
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

    /// The opener's final verdict, waiting for it as the window would not.
    fn verdict(opening: FolderOpening) -> Result<(), String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if let Some(result) = opening.poll() {
                return result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the opener never reported"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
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
            verdict(run_folder_opener(opener.to_str().unwrap(), &folder)).unwrap();
            let recorded = std::fs::read_to_string(&record).unwrap();
            assert_eq!(recorded, format!("1\n{}\n", folder.display()), "{name}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn an_opener_that_fails_or_is_missing_is_reported() {
        let folder = std::env::temp_dir();
        let error = verdict(run_folder_opener("false", &folder)).unwrap_err();
        assert!(error.contains("could not open it"), "{error}");
        let error =
            verdict(run_folder_opener("mailswiftsync-no-such-opener", &folder)).unwrap_err();
        assert!(error.contains("could not start"), "{error}");
    }

    /// MSS-1211-06: an opener that fails only after several seconds. The
    /// window does not wait for it, and its failure is still reported when
    /// it comes (it used to count as success after two seconds).
    #[cfg(unix)]
    #[test]
    fn an_opener_that_fails_late_is_reported_without_blocking() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!(
            "mailswiftsync-late-opener-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let opener = root.join("slow-failing-opener");
        std::fs::write(&opener, "#!/bin/sh\nsleep 3\nexit 4\n").unwrap();
        std::fs::set_permissions(&opener, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started = std::time::Instant::now();
        let opening = run_folder_opener(opener.to_str().unwrap(), &root);
        assert!(opening.poll().is_none(), "still running");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "starting the opener does not wait for it"
        );
        let error = verdict(opening).unwrap_err();
        assert!(error.contains("could not open it"), "{error}");
        assert!(started.elapsed() >= std::time::Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The application reports a late failure in the status line.
    #[test]
    fn a_failed_folder_opening_reaches_the_status_line() {
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "mailswiftsync-opening-{}",
                uuid::Uuid::new_v4().simple()
            ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let ledger = directory.join("state.db");
        let mut app = App::from_state_path(Some(&ledger));
        app.folder_opening = Some((
            ledger.clone(),
            FolderOpening::finished(Err("xdg-open could not open it".into())),
        ));
        assert!(app.background_work_pending());
        app.poll_folder_opening();
        assert!(app.folder_opening.is_none());
        assert_eq!(app.status.severity, crate::StatusSeverity::Warning);
        assert!(app.status.text.contains("xdg-open could not open it"));
        assert!(app.status.text.contains(&directory.display().to_string()));
        drop(app);
        let _ = std::fs::remove_dir_all(&directory);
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
        verdict(open_containing_folder(&folder.join("state.db"))).unwrap();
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
        let opening = open_containing_folder(&missing);
        let error = verdict(opening).unwrap_err();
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
            // The preference folder is created inside this one.
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(root.join("chosen"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let chosen = workspace_in_folder(&root.join("chosen"));
        let location = WorkspaceLocationFile::at(root.join("config/workspace.toml"));
        let shell = StartupShell::start_with(
            Some(WorkspaceAction::CreateNew(chosen.clone())),
            Some(location.clone()),
            None,
        );
        let StartupContents::Running(app) = shell.contents else {
            panic!("a writable chosen folder must open");
        };
        assert!(app.persistence_available, "{:?}", app.persistence_detail);
        assert_eq!(app.state_path.as_deref(), Some(chosen.as_path()));
        assert_eq!(std::fs::read(&old).unwrap(), b"not a database");
        drop(app);

        // Quit, then start the way the desktop entry does: no path given.
        // The chosen workspace opens again, and the old ledger is untouched.
        let shell = StartupShell::start_with(None, Some(location.clone()), None);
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
        let shell = StartupShell::start_with(
            Some(WorkspaceAction::CreateNew(chosen)),
            Some(location.clone()),
            None,
        );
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
        assert_eq!(request, Some(WorkspaceAction::OpenExisting(other)));
    }

    /// Windows refuses to move or delete a file another handle still has
    /// open, and the readers of a workspace that was just closed release
    /// the ledger moments after it is dropped. Retry for a while.
    fn eventually<T>(mut operation: impl FnMut() -> std::io::Result<T>) -> T {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match operation() {
                Ok(value) => return value,
                Err(error) if std::time::Instant::now() >= deadline => {
                    panic!("still failing after 10 s: {error}")
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
    }

    /// An owner-only scratch folder with a remembered workspace in it.
    fn remembered_workspace(name: &str) -> (PathBuf, PathBuf, WorkspaceLocationFile) {
        let root = std::env::temp_dir().join(format!(
            "mailswiftsync-{name}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(root.join("drive")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(root.join("drive"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let ledger = workspace_in_folder(&root.join("drive"));
        let location = WorkspaceLocationFile::at(root.join("config/workspace.toml"));
        let shell = StartupShell::start_with(
            Some(WorkspaceAction::CreateNew(ledger.clone())),
            Some(location.clone()),
            None,
        );
        assert!(
            matches!(&shell.contents, StartupContents::Running(app) if app.persistence_available)
        );
        drop(shell);
        assert_eq!(location.load().current.as_deref(), Some(ledger.as_path()));
        (root, ledger, location)
    }

    /// MSS-1210-09: the remembered workspace's storage is gone (an
    /// unmounted drive). Nothing may be created there, not even the folder,
    /// and the recovery screen says so instead of opening an empty ledger.
    #[test]
    fn a_missing_remembered_workspace_is_never_recreated() {
        let (root, ledger, location) = remembered_workspace("missing-ledger");
        let workspace_folder = ledger.parent().unwrap().to_owned();
        eventually(|| std::fs::remove_dir_all(&workspace_folder));

        let mut shell = StartupShell::start_with(None, Some(location.clone()), None);
        let StartupContents::Failed(screen) = &shell.contents else {
            panic!("a missing remembered workspace must not open");
        };
        assert!(screen.missing);
        assert_eq!(screen.state_path.as_deref(), Some(ledger.as_path()));
        assert!(
            !workspace_folder.exists(),
            "nothing was created where the drive was"
        );
        assert_eq!(location.load().current.as_deref(), Some(ledger.as_path()));

        // Try again before the drive is back: still nothing created.
        shell.restart(WorkspaceAction::RetryCurrent);
        assert!(matches!(&shell.contents, StartupContents::Failed(screen) if screen.missing));
        assert!(!workspace_folder.exists());

        // Opening it from a list behaves the same.
        shell.restart(WorkspaceAction::OpenExisting(ledger.clone()));
        assert!(matches!(&shell.contents, StartupContents::Failed(screen) if screen.missing));
        assert!(!workspace_folder.exists());

        // Only the explicit choice starts a new, empty workspace there.
        shell.restart(WorkspaceAction::CreateNew(ledger.clone()));
        assert!(
            matches!(&shell.contents, StartupContents::Running(app) if app.persistence_available)
        );
        assert!(ledger.exists());
        drop(shell);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// MSS-1211-02: the ledger disappears between the shell's check and
    /// the open (storage disconnected at that moment). The open itself must
    /// refuse to create anything: here the check is skipped entirely and
    /// bootstrap is called directly in ExistingOnly mode.
    #[test]
    fn opening_an_existing_only_workspace_never_creates_a_ledger_or_folder() {
        let (root, ledger, _) = remembered_workspace("existing-only");
        let workspace_folder = ledger.parent().unwrap().to_owned();

        // The ledger file is gone but its folder is still there.
        eventually(|| std::fs::remove_file(&ledger));
        let failure = App::try_from_state_path_with_mode(
            Some(&ledger),
            None,
            crate::core::WorkspaceOpenMode::ExistingOnly,
        )
        .err()
        .expect("a missing ledger is not opened");
        assert!(failure.ledger_missing, "{failure}");
        assert!(!ledger.exists(), "no empty ledger was created");

        // The whole folder is gone (the drive was unmounted).
        eventually(|| std::fs::remove_dir_all(&workspace_folder));
        let failure = App::try_from_state_path_with_mode(
            Some(&ledger),
            None,
            crate::core::WorkspaceOpenMode::ExistingOnly,
        )
        .err()
        .expect("a missing workspace is not opened");
        assert!(failure.ledger_missing, "{failure}");
        assert!(!workspace_folder.exists(), "its folder was not recreated");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The database layer on its own: without SQLITE_OPEN_CREATE a missing
    /// ledger fails to open, whatever happened before.
    #[test]
    fn the_state_store_refuses_to_create_an_existing_only_ledger() {
        let (root, ledger, _) = remembered_workspace("store-existing-only");
        eventually(|| std::fs::remove_file(&ledger));
        assert!(
            crate::core::StateStore::open_with_mode(
                &ledger,
                crate::core::WorkspaceOpenMode::ExistingOnly
            )
            .is_err()
        );
        assert!(!ledger.exists());
        // Creating is still possible when asked for.
        crate::core::StateStore::open_with_mode(
            &ledger,
            crate::core::WorkspaceOpenMode::CreateIfMissing,
        )
        .expect("explicitly creating the ledger after ExistingOnly refused it");
        assert!(ledger.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Once the storage is back, Try again opens the original ledger.
    #[test]
    fn a_remembered_workspace_opens_again_once_its_storage_returns() {
        let (root, ledger, location) = remembered_workspace("returning-ledger");
        let workspace_folder = ledger.parent().unwrap().to_owned();
        let parked = root.join("parked");
        eventually(|| std::fs::rename(&workspace_folder, &parked));
        let mut shell = StartupShell::start_with(None, Some(location.clone()), None);
        assert!(matches!(&shell.contents, StartupContents::Failed(screen) if screen.missing));
        eventually(|| std::fs::rename(&parked, &workspace_folder));
        shell.restart(WorkspaceAction::RetryCurrent);
        let StartupContents::Running(app) = &shell.contents else {
            panic!("the returned workspace must open");
        };
        assert!(app.persistence_available, "{:?}", app.persistence_detail);
        assert_eq!(app.state_path.as_deref(), Some(ledger.as_path()));
        drop(shell);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// MSS-1210-11: while MAILSWIFTSYNC_STATE_PATH is set, an interactive
    /// choice applies to this session only, and retrying the environment's
    /// workspace keeps it environment-managed; neither is remembered.
    #[test]
    fn an_environment_managed_workspace_is_never_remembered_from_a_session() {
        let (root, remembered, location) = remembered_workspace("environment-managed");
        for folder in ["from-environment", "other"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(root.join(folder), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
        }
        let environment_ledger = workspace_in_folder(&root.join("from-environment"));
        let environment = Some(environment_ledger.clone().into_os_string());

        let mut shell = StartupShell::start_with(None, Some(location.clone()), environment.clone());
        let StartupContents::Running(app) = &shell.contents else {
            panic!("the environment's workspace must open");
        };
        assert_eq!(
            app.state_path.as_deref(),
            Some(environment_ledger.as_path())
        );
        assert_eq!(app.workspace_source, WorkspaceSource::Environment);

        shell.restart(WorkspaceAction::RetryCurrent);
        let StartupContents::Running(app) = &shell.contents else {
            panic!("retrying the environment's workspace must open it");
        };
        assert_eq!(app.workspace_source, WorkspaceSource::Environment);

        let other = workspace_in_folder(&root.join("other"));
        shell.restart(WorkspaceAction::CreateNew(other.clone()));
        let StartupContents::Running(app) = &shell.contents else {
            panic!("a chosen folder must open for the session");
        };
        assert_eq!(app.state_path.as_deref(), Some(other.as_path()));
        assert_eq!(app.workspace_source, WorkspaceSource::Session);
        drop(shell);

        let saved = location.load();
        assert_eq!(saved.current.as_deref(), Some(remembered.as_path()));
        assert!(!saved.recent.contains(&other));
        assert!(!saved.recent.contains(&environment_ledger));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// MSS-1210-10: switching drops this application state, so work whose
    /// result matters blocks it; a refused request is not kept to fire
    /// later. Passive work (a settings lookup) does not block.
    #[test]
    fn workspace_switching_waits_for_consequential_background_work() {
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!(
                "mailswiftsync-switch-{}",
                uuid::Uuid::new_v4().simple()
            ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let mut app = App::from_state_path(Some(&directory.join("state.db")));
        assert!(app.workspace_switch_allowed());

        let blockers: [fn(&mut App); 11] = [
            |app| app.capability_receiver = Some(std::sync::mpsc::channel().1),
            |app| app.live_auth_receiver = Some(std::sync::mpsc::channel().1),
            |app| app.manual_oauth_refresh_receiver = Some(std::sync::mpsc::channel().1),
            |app| app.report_export_receiver = Some(std::sync::mpsc::channel().1),
            |app| app.profile_save_receiver = Some(std::sync::mpsc::channel().1),
            |app| app.folder_role_receiver = Some(std::sync::mpsc::channel().1),
            |app| app.keyring_operation_receiver = Some(std::sync::mpsc::channel().1),
            |app| app.engine_setup_receiver = Some(std::sync::mpsc::channel().1),
            |app| app.oauth_authorization_receiver = Some(std::sync::mpsc::channel().1),
            |app| app.start_credentials_receiver = Some(std::sync::mpsc::channel().1),
            |app| app.bulk_import_receiver = Some(std::sync::mpsc::channel().1),
        ];
        for (index, block) in blockers.iter().enumerate() {
            block(&mut app);
            assert!(!app.workspace_switch_allowed(), "blocker {index}");
            app.workspace_restart_request = Some(WorkspaceAction::RetryCurrent);
            assert_eq!(
                app.take_workspace_restart_request(),
                None,
                "blocker {index}"
            );
            assert!(
                app.workspace_restart_request.is_none(),
                "a refused switch never fires later"
            );
            assert_eq!(app.status.severity, crate::StatusSeverity::Warning);
            app.capability_receiver = None;
            app.live_auth_receiver = None;
            app.manual_oauth_refresh_receiver = None;
            app.report_export_receiver = None;
            app.profile_save_receiver = None;
            app.folder_role_receiver = None;
            app.keyring_operation_receiver = None;
            app.engine_setup_receiver = None;
            app.oauth_authorization_receiver = None;
            app.start_credentials_receiver = None;
            app.bulk_import_receiver = None;
        }
        // A running migration blocks too.
        app.receiver = Some(std::sync::mpsc::channel().1);
        assert!(!app.workspace_switch_allowed());
        app.receiver = None;

        // A mail settings lookup is passive: its result is discarded.
        app.autoconfig_receivers[0] = Some(std::sync::mpsc::channel().1);
        assert!(app.workspace_switch_allowed());
        app.workspace_restart_request = Some(WorkspaceAction::RetryCurrent);
        assert_eq!(
            app.take_workspace_restart_request(),
            Some(WorkspaceAction::RetryCurrent)
        );
        drop(app);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// MSS-1211-07: switching workspace cancels the old workspace's lookup
    /// workers, and the worker limit is shared with the new workspace, so
    /// switching back and forth cannot pile up lookup threads.
    #[test]
    fn a_workspace_switch_cancels_lookups_and_keeps_the_worker_limit() {
        let (root, _, location) = remembered_workspace("switch-lookups");
        let mut shell = StartupShell::start_with(None, Some(location.clone()), None);
        let slots = crate::mail_autoconfig::LookupSlots::default();
        let control = crate::mail_autoconfig::LookupControl::default();
        // Two workers of the old workspace, played by the test: each holds
        // a slot until it ends.
        let held = (0..crate::mail_autoconfig::MAX_ACTIVE_LOOKUPS)
            .map(|_| slots.try_acquire().unwrap())
            .collect::<Vec<_>>();
        let StartupContents::Running(app) = &mut shell.contents else {
            panic!("the remembered workspace must open");
        };
        app.autoconfig_slots = slots.clone();
        app.form.profile.source_user = "person@example.org".into();
        app.autoconfig_requests[0] =
            Some(app.autoconfig_identity(true, "example.org", "before-switch"));
        app.autoconfig_controls[0] = Some(control.clone());

        shell.restart(WorkspaceAction::RetryCurrent);
        assert!(control.is_cancelled(), "the old worker is told to stop");

        let StartupContents::Running(app) = &mut shell.contents else {
            panic!("the workspace must open again");
        };
        app.autoconfig_slots = slots.clone();
        app.form.profile.source_user = "person@example.org".into();
        app.start_autoconfig_lookup(true, "example.org".into());
        assert!(
            app.autoconfig_receivers[0].is_none(),
            "no new worker while the old ones still hold every slot"
        );
        drop(held);
        assert_eq!(slots.active(), 0);
        drop(shell);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_workspace_switch_cancels_pending_batch_admission() {
        let (root, _, location) = remembered_workspace("switch-batch-admission");
        let mut shell = StartupShell::start_with(None, Some(location), None);
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let StartupContents::Running(app) = &mut shell.contents else {
            panic!("the remembered workspace must open");
        };
        app.batch_admission_cancel = Some(crate::ui::app_state::BatchAdmissionCancel::new(
            std::sync::Arc::clone(&cancelled),
        ));

        shell.restart(WorkspaceAction::RetryCurrent);

        assert!(
            cancelled.load(std::sync::atomic::Ordering::Acquire),
            "workspace replacement must cancel the old ledger's pending batch"
        );
        drop(shell);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// MSS-1211-04: a damaged saved choice opens the default workspace with
    /// a warning naming the file, never silently.
    #[test]
    fn a_damaged_saved_choice_is_announced_when_the_default_opens() {
        let (root, _, location) = remembered_workspace("damaged-choice");
        std::fs::write(location.path(), "current = [damaged").unwrap();
        let shell = StartupShell::start_with(None, Some(location.clone()), None);
        if let StartupContents::Running(app) = &shell.contents {
            assert_eq!(app.status.severity, crate::StatusSeverity::Warning);
            assert!(
                app.status
                    .text
                    .contains(&location.path().display().to_string()),
                "{}",
                app.status.text
            );
            let damaged = UiLanguage::English
                .message("ui.workspace-preference-invalid")
                .split('{')
                .next()
                .unwrap()
                .trim()
                .to_owned();
            assert!(app.status.text.contains(&damaged), "{}", app.status.text);
        }
        // Whether the default location could open here or not, the damaged
        // file is left for the person to inspect.
        assert!(location.path().exists());
        drop(shell);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// MSS-1211-03: a workspace whose storage does not answer (a hung
    /// network share) must not freeze the window. Opening waits on a worker;
    /// meanwhile another workspace can be chosen, and nothing is created at
    /// the unresponsive location.
    #[test]
    fn a_hung_storage_check_keeps_the_window_responsive() {
        static RELEASE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn check(path: &Path) {
            if path.to_string_lossy().contains("hung-share") {
                while !RELEASE.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
        let (root, remembered, location) = remembered_workspace("hung-storage");
        let hung = workspace_in_folder(&root.join("hung-share"));
        let mut shell = StartupShell::start_in_background(
            Some(WorkspaceAction::CreateNew(hung.clone())),
            Some(location.clone()),
            None,
            check,
        );
        let started = std::time::Instant::now();
        for _ in 0..20 {
            shell.advance_opening();
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the window never waits on the storage"
        );
        assert!(matches!(shell.contents, StartupContents::Opening(_)));

        // The person picks the workspace they used before instead.
        shell.restart(WorkspaceAction::OpenExisting(remembered.clone()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while matches!(shell.contents, StartupContents::Opening(_))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
            shell.advance_opening();
        }
        let StartupContents::Running(app) = &shell.contents else {
            panic!("the other workspace must open");
        };
        assert_eq!(app.state_path.as_deref(), Some(remembered.as_path()));
        assert!(
            !root.join("hung-share").join("MailSwiftSync").exists(),
            "nothing was created at the unresponsive location"
        );
        RELEASE.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(shell);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_slow_opening_offers_a_way_out() {
        let mut screen = OpeningScreen {
            language: UiLanguage::English,
            attempt: Attempt {
                path: Some(PathBuf::from("/mnt/share/MailSwiftSync/state.db")),
                source: WorkspaceSource::Chosen,
                must_exist: true,
                remember: false,
            },
            started: std::time::Instant::now()
                .checked_sub(OpeningScreen::SLOW * 2)
                .unwrap(),
            answered: std::sync::mpsc::channel().1,
            pending: None,
            cancelled: Default::default(),
        };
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
        assert!(request.is_none());
        let label = UiLanguage::English
            .message("ui.workspace-opening-default")
            .to_owned();
        let button = update
            .expect("accessibility tree")
            .nodes
            .into_iter()
            .find(|(_, node)| {
                node.role() == egui::accesskit::Role::Button && node.label() == Some(label.as_str())
            })
            .map(|(id, _)| id)
            .expect("a way back to the default workspace");
        let (request, _) = frame(vec![egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: button,
                data: None,
            },
        )]);
        assert_eq!(request, Some(WorkspaceAction::ReturnToDefault));
    }

    #[test]
    fn the_missing_workspace_screen_offers_an_explicit_new_workspace() {
        let ledger = PathBuf::from("/media/backup/MailSwiftSync/state.db");
        let mut screen = BootstrapFailureScreen::missing(UiLanguage::English, ledger.clone());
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
        let (_, update) = frame(Vec::new());
        let label = UiLanguage::English
            .text("ui.workspace-missing-create")
            .to_owned();
        let nodes = update.expect("accessibility tree").nodes;
        let title = UiLanguage::English.text("ui.workspace-missing-title");
        assert!(
            nodes
                .iter()
                .any(|(_, node)| node.label().or_else(|| node.value()) == Some(title)),
            "the screen says the workspace was not found"
        );
        let button = nodes
            .into_iter()
            .find(|(_, node)| {
                node.role() == egui::accesskit::Role::Button && node.label() == Some(label.as_str())
            })
            .map(|(id, _)| id)
            .expect("a button to start a new workspace");
        let (request, _) = frame(vec![egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: button,
                data: None,
            },
        )]);
        assert_eq!(request, Some(WorkspaceAction::CreateNew(ledger)));
    }
}
