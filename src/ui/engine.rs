//! Migration-engine selection and local Dovecot configuration view.

use crate::engine_install::{
    Elevation, InstallPlan, InstallProgress, InstalledEngine, QUALIFIED_IMAPSYNC_VERSION,
};
use crate::{App, StatusSeverity, core};
use eframe::egui::{self, RichText};
use std::sync::mpsc;

/// What MailSwiftSync knows about the configured imapsync.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum EnginePresence {
    /// Not checked yet (or the plan uses Dovecot, which needs no imapsync).
    Unchecked,
    Checking,
    Qualified,
    /// Installed, but not the qualified version; carries what it reported.
    Unqualified(String),
    Missing,
}

/// Snapshot tying an engine result to both the configured command and the
/// exact executable file the worker inspected.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EngineCheckIdentity {
    pub(crate) configuration_generation: u64,
    pub(crate) configured_path: String,
    pub(crate) canonical_path: Option<String>,
    pub(crate) file_identity: Option<String>,
    pub(crate) content_digest: String,
}

/// Operator/workspace identity for an installation request. This deliberately
/// excludes executable metadata: installing the engine is expected to change
/// those bytes, while project and engine selection must remain unchanged.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EngineInstallRequest {
    pub(crate) project_id: Option<String>,
    pub(crate) workspace_generation: u64,
    pub(crate) selected_engine: core::Engine,
    pub(crate) configured_path: String,
    pub(crate) plan_fingerprint: String,
}

/// Messages from the engine install/check worker.
pub(crate) enum EngineSetupMessage {
    Progress(InstallProgress),
    Installed {
        requested: EngineInstallRequest,
        result: Result<InstalledEngine, String>,
    },
    Checked {
        requested: EngineCheckIdentity,
        completed: EngineCheckIdentity,
        version: String,
        qualified: bool,
    },
}

fn engine_check_identity(configured_path: &str, generation: u64) -> EngineCheckIdentity {
    let configured_path = if configured_path.trim().is_empty() {
        "imapsync".to_owned()
    } else {
        configured_path.trim().to_owned()
    };
    let canonical_path = crate::plan_identity::resolve_executable(&configured_path);
    let file_identity = canonical_path.as_ref().and_then(|path| {
        let metadata = std::fs::metadata(path).ok()?;
        let modified = metadata.modified().ok();
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut identity = format!("size={};modified={modified:?}", metadata.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            identity.push_str(&format!(
                ";device={};inode={};changed={}.{}",
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec()
            ));
        }
        Some(identity)
    });
    let content_digest = crate::plan_identity::executable_content_identity(&configured_path);
    EngineCheckIdentity {
        configuration_generation: generation,
        configured_path,
        canonical_path: canonical_path.map(|path| path.to_string_lossy().into_owned()),
        file_identity,
        content_digest,
    }
}

fn engine_install_result_matches_plan(
    requested: &EngineInstallRequest,
    current: Option<&EngineInstallRequest>,
) -> bool {
    current == Some(requested)
}

impl App {
    pub(crate) fn engine_dialog(&mut self, ctx: &egui::Context) {
        if !self.engine_open {
            return;
        }
        let mut open = self.engine_open;
        let mut close_requested = false;
        crate::ui::dialog_window(ctx, self.language.message("ui.choose-migration-engine"), 520.0)
            .open(&mut open)
            .collapsible(false)
            .show(ctx, |ui| {
 crate::ui::dialog_body(ui, |ui| {
                ui.heading(self.language.message("ui.how-should-this-migration-run"));
                ui.label(RichText::new(self.language.message("ui.select-the-execution-engine-that-fits-the-destination-mailswiftsync-owns-pl-d8fb4be0d4")).color(self.theme_colors().text_secondary));
                ui.add_space(8.0);
                let editable = !self.running();
                ui.add_enabled_ui(editable, |ui| {
                    for engine in [core::Engine::Auto, core::Engine::Dovecot, core::Engine::ImapSync] {
                        ui.radio_value(
                            &mut self.form.profile.engine,
                            engine,
                            self.language.text(engine.label()),
                        );
                        if self.form.profile.engine == engine {
                            ui.label(RichText::new(self.language.text(engine.description())).size(12.0).color(self.theme_colors().text_secondary));
                        }
                    }
                    if self.form.profile.engine == core::Engine::Dovecot {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let field_label = ui.label("doveadm");
                            crate::ui::LabelledField::link_label(&crate::ui::text_field(ui, &mut self.form.profile.doveadm_path), &field_label);
                        });
                        ui.horizontal(|ui| {
                            let field_label = ui.label(self.language.message("ui.config"));
                            crate::ui::LabelledField::link_label(&crate::ui::text_field(ui, &mut self.form.profile.dovecot_config), &field_label);
                        });
                        ui.label(RichText::new(self.language.message("ui.native-dovecot-execution-is-local-only-until-a-secret-safe-broker-is-implemented")).size(12.0).color(self.theme_colors().text_secondary));
                        ui.label(RichText::new(self.language.message("ui.dry-mode-only-lists-the-destination-mailbox-native-dovecot-uses-the-selecte-338016b9c5")).size(12.0).color(self.theme_colors().text_secondary));
                    }
                });
                if !editable {
                    ui.label(RichText::new(self.language.message("ui.engine-and-execution-settings-are-locked-while-a-migration-is-running")).color(self.theme_colors().text_secondary));
                }
                if self.form.profile.engine != core::Engine::Dovecot {
                    ui.separator();
                    ui.add_enabled_ui(editable, |ui| self.imapsync_setup_section(ui));
                }
                ui.add_space(8.0);
                if ui.button(self.language.message("ui.continue-to-migration-plan")).clicked() {
                    close_requested = true;
                }
            })
 });
        self.engine_open = open && !close_requested;
    }

    /// Check or install the qualified imapsync without leaving the app.
    fn imapsync_setup_section(&mut self, ui: &mut egui::Ui) {
        let colors = self.theme_colors();
        ui.label(
            RichText::new(
                self.language
                    .text("imapsync {} engine")
                    .replace("{}", QUALIFIED_IMAPSYNC_VERSION),
            )
            .strong()
            .family(crate::ui::fonts::medium()),
        );
        let busy = self.engine_setup_receiver.is_some();
        let plan = crate::engine_install::plan_for_host();
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !busy,
                    egui::Button::new(self.language.text("Check installed engine")),
                )
                .clicked()
            {
                self.start_engine_check();
            }
            if desktop_install_available(plan) {
                let label = self
                    .language
                    .text("Install imapsync {}")
                    .replace("{}", QUALIFIED_IMAPSYNC_VERSION);
                let clicked = if busy {
                    ui.add_enabled(false, egui::Button::new(label)).clicked()
                } else {
                    crate::ui::primary_button(ui, &label).clicked()
                };
                if clicked {
                    self.start_engine_install();
                }
            }
        });
        match plan {
            InstallPlan::Manual(guidance) => {
                ui.label(
                    RichText::new(self.language.text(guidance))
                        .size(12.0)
                        .color(colors.text_secondary),
                );
            }
            InstallPlan::Automatic(method)
                if method.needs_elevation()
                    && !crate::engine_install::desktop_elevation_available() =>
            {
                ui.label(
                    RichText::new(self.language.text(
                        "Desktop elevation (pkexec) is unavailable; run `mailswiftsync install-engine` in a terminal.",
                    ))
                    .size(12.0)
                    .color(colors.text_secondary),
                );
            }
            InstallPlan::Automatic(_) => {
                ui.label(
                    RichText::new(self.language.text(
                        "Downloads from the official imapsync site and installs only if the pinned SHA-256 matches.",
                    ))
                    .size(12.0)
                    .color(colors.text_secondary),
                );
            }
        }
        self.engine_setup_feedback(ui, true);
    }

    /// Install progress and the latest check/install result. The banner
    /// already states what the check found, so it omits check warnings.
    fn engine_setup_feedback(&mut self, ui: &mut egui::Ui, include_check_warnings: bool) {
        let colors = self.theme_colors();
        if let Some(progress) = &self.engine_setup_progress {
            let text = match progress {
                InstallProgress::Downloading {
                    received,
                    total: Some(total),
                } if *total > 0 => self
                    .language
                    .text("Downloading… {}%")
                    .replace("{}", &(received * 100 / total).to_string()),
                InstallProgress::Downloading { .. } => {
                    self.language.text("Downloading…").to_owned()
                }
                InstallProgress::Verified => self.language.text("Download verified.").to_owned(),
                InstallProgress::Installing => self
                    .language
                    .text("Installing… approve the system prompt if one appears.")
                    .to_owned(),
                InstallProgress::PackageManager(detail) => detail.clone(),
                InstallProgress::Checking => self
                    .language
                    .text("Confirming the engine version…")
                    .to_owned(),
            };
            ui.label(RichText::new(text).color(colors.info));
            if matches!(
                progress,
                InstallProgress::Installing | InstallProgress::PackageManager(_)
            ) && let Some(cancellation) = &self.engine_setup_cancel
                && ui
                    .button(self.language.text("Request safe cancellation"))
                    .clicked()
            {
                cancellation.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        if let Some((text, severity)) = &self.engine_setup_status
            && (include_check_warnings || *severity != StatusSeverity::Warning)
        {
            ui.label(RichText::new(text).color(crate::ui::status_color(*severity, colors)));
        }
    }

    /// Check the configured imapsync once, in the background, so the setup
    /// banner can say whether it is installed before the first preflight.
    pub(crate) fn start_engine_presence_check(&mut self) {
        if self.engine_presence == EnginePresence::Unchecked
            && self.engine_setup_receiver.is_none()
            && self.form.profile.engine != core::Engine::Dovecot
        {
            self.start_engine_check();
        }
    }

    /// A prominent card on Overview and Plan while imapsync is missing or
    /// unqualified, with the one-click install where the host supports it.
    pub(crate) fn engine_setup_banner(&mut self, ui: &mut egui::Ui) {
        if self.form.profile.engine == core::Engine::Dovecot {
            return;
        }
        let (title, detail) = match &self.engine_presence {
            EnginePresence::Missing => (
                self.language
                    .message("ui.engine-banner-missing-title")
                    .to_owned(),
                self.language.message("ui.engine-banner-missing-detail"),
            ),
            EnginePresence::Unqualified(version) => (
                self.language
                    .message("ui.engine-banner-unqualified-title")
                    .replace("{}", version),
                self.language.message("ui.engine-banner-unqualified-detail"),
            ),
            EnginePresence::Unchecked | EnginePresence::Checking | EnginePresence::Qualified => {
                return;
            }
        };
        let colors = self.theme_colors();
        let busy = self.engine_setup_receiver.is_some();
        let editable = !self.running();
        crate::ui::card(ui, |ui| {
            ui.label(
                RichText::new(title)
                    .strong()
                    .family(crate::ui::fonts::medium())
                    .color(colors.warning),
            );
            ui.label(RichText::new(detail).color(colors.text_secondary));
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if desktop_install_available(crate::engine_install::plan_for_host()) {
                    let label = self
                        .language
                        .text("Install imapsync {}")
                        .replace("{}", QUALIFIED_IMAPSYNC_VERSION);
                    let clicked = if busy || !editable {
                        ui.add_enabled(false, egui::Button::new(label)).clicked()
                    } else {
                        crate::ui::primary_button(ui, &label).clicked()
                    };
                    if clicked {
                        self.start_engine_install();
                    }
                }
                if ui
                    .button(self.language.message("ui.engine-banner-open-setup"))
                    .clicked()
                {
                    self.engine_open = true;
                }
            });
            self.engine_setup_feedback(ui, false);
        });
        ui.add_space(12.0);
    }

    pub(crate) fn start_engine_check(&mut self) {
        if self.engine_setup_receiver.is_some() {
            return;
        }
        self.refresh_engine_check_identity();
        let path = self
            .engine_check_identity
            .as_ref()
            .map(|identity| identity.configured_path.clone())
            .unwrap_or_else(|| "imapsync".into());
        let requested = self.engine_check_identity.clone().unwrap();
        let (tx, rx) = mpsc::channel();
        self.engine_setup_receiver = Some(rx);
        self.engine_setup_status = None;
        self.engine_presence = EnginePresence::Checking;
        std::thread::spawn(move || {
            let before = engine_check_identity(&path, requested.configuration_generation);
            let identity = crate::runner::resolve_imapsync_identity(&path);
            let completed = engine_check_identity(&path, requested.configuration_generation);
            let completed = if before == requested {
                completed
            } else {
                before
            };
            let _ = tx.send(EngineSetupMessage::Checked {
                requested,
                completed,
                qualified: identity.output_profile
                    == crate::verification::ImapsyncOutputProfile::Packaged2314,
                version: identity.version,
            });
        });
    }

    /// Detect configuration edits and executable replacement on every UI
    /// frame. A cached result becomes Unchecked as soon as its identity no
    /// longer describes the current command.
    pub(crate) fn refresh_engine_check_identity(&mut self) {
        let configured_path = self.form.profile.imapsync_path.trim().to_owned();
        if self.engine_configuration_path.as_deref() != Some(configured_path.as_str()) {
            self.engine_configuration_path = Some(configured_path.clone());
            self.engine_configuration_generation =
                self.engine_configuration_generation.wrapping_add(1);
        }
        let current = engine_check_identity(&configured_path, self.engine_configuration_generation);
        self.engine_check_identity = Some(current.clone());
        if self
            .engine_presence_identity
            .as_ref()
            .is_some_and(|cached| cached != &current)
        {
            self.engine_presence_identity = None;
            if self.engine_presence != EnginePresence::Checking {
                self.engine_presence = EnginePresence::Unchecked;
                self.engine_setup_status = None;
            }
        }
    }

    fn engine_install_request_identity(&self) -> EngineInstallRequest {
        EngineInstallRequest {
            project_id: self.active_project_id().map(str::to_owned),
            workspace_generation: self.workspace_generation,
            selected_engine: self.form.profile.engine,
            configured_path: self.form.profile.imapsync_path.trim().to_owned(),
            plan_fingerprint: self.form.plan_fingerprint(),
        }
    }

    fn start_engine_install(&mut self) {
        let InstallPlan::Automatic(method) = crate::engine_install::plan_for_host() else {
            return;
        };
        let requested = self.engine_install_request_identity();
        let (tx, rx) = mpsc::channel();
        let cancellation = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.engine_setup_cancel = (method
            != crate::engine_install::InstallMethod::WindowsPortable)
            .then(|| cancellation.clone());
        self.engine_setup_receiver = Some(rx);
        self.engine_setup_status = None;
        self.engine_setup_progress = None;
        std::thread::spawn(move || {
            let progress_tx = tx.clone();
            let result = crate::engine_install::install_with_cancellation(
                method,
                Elevation::Pkexec,
                &cancellation,
                |event| {
                    let _ = progress_tx.send(EngineSetupMessage::Progress(event));
                },
            );
            let _ = tx.send(EngineSetupMessage::Installed { requested, result });
        });
    }

    /// Drain the engine worker; a vanished worker releases the dialog.
    pub(crate) fn poll_engine_setup(&mut self) {
        loop {
            let message = self
                .engine_setup_receiver
                .as_ref()
                .map(mpsc::Receiver::try_recv);
            match message {
                Some(Ok(EngineSetupMessage::Progress(progress))) => {
                    self.engine_setup_progress = Some(progress);
                }
                Some(Ok(EngineSetupMessage::Checked {
                    requested,
                    completed,
                    version,
                    qualified,
                })) => {
                    self.engine_setup_receiver = None;
                    self.engine_setup_cancel = None;
                    if requested != completed
                        || self.engine_check_identity.as_ref() != Some(&completed)
                    {
                        self.engine_presence = EnginePresence::Unchecked;
                        self.engine_presence_identity = None;
                        self.engine_setup_status = None;
                        continue;
                    }
                    self.engine_presence_identity = Some(completed);
                    self.engine_presence = if qualified {
                        EnginePresence::Qualified
                    } else if version == "unknown" {
                        EnginePresence::Missing
                    } else {
                        EnginePresence::Unqualified(version.clone())
                    };
                    self.engine_setup_status = Some(if qualified {
                        (
                            self.language
                                .text("✓ imapsync {} is qualified")
                                .replace("{}", &version),
                            StatusSeverity::Success,
                        )
                    } else if version == "unknown" {
                        (
                            self.language
                                .text("! imapsync was not found or did not report a version")
                                .to_owned(),
                            StatusSeverity::Warning,
                        )
                    } else {
                        (
                            self.language
                                .text("! imapsync {} is not the qualified version; transfers would be unverified")
                                .replace("{}", &version),
                            StatusSeverity::Warning,
                        )
                    });
                }
                Some(Ok(EngineSetupMessage::Installed { requested, result })) => {
                    self.engine_setup_receiver = None;
                    self.engine_setup_cancel = None;
                    self.engine_setup_progress = None;
                    match result {
                        Ok(engine) => {
                            let current = self.engine_install_request_identity();
                            let requested_still_current =
                                engine_install_result_matches_plan(&requested, Some(&current));
                            if requested_still_current {
                                self.form.profile.imapsync_path =
                                    engine.executable.to_string_lossy().into_owned();
                            }
                            self.refresh_engine_check_identity();
                            let text = if requested_still_current {
                                self.engine_presence_identity = self.engine_check_identity.clone();
                                self.engine_presence = EnginePresence::Qualified;
                                self.language
                                    .text("✓ Installed imapsync {} and selected it for this plan")
                                    .replace("{}", &engine.version)
                            } else {
                                self.language
                                    .text("✓ Installed imapsync {}. The plan changed during installation, so its engine selection was left unchanged.")
                                    .replace("{}", &engine.version)
                            };
                            self.set_status(text.clone(), StatusSeverity::Success);
                            self.engine_setup_status = Some((
                                text,
                                if requested_still_current {
                                    StatusSeverity::Success
                                } else {
                                    StatusSeverity::Info
                                },
                            ));
                        }
                        Err(error) => {
                            self.engine_setup_status =
                                Some((format!("✕ {error}"), StatusSeverity::Error));
                        }
                    }
                }
                Some(Err(mpsc::TryRecvError::Disconnected)) => {
                    self.engine_setup_receiver = None;
                    self.engine_setup_cancel = None;
                    self.engine_setup_progress = None;
                    self.engine_setup_status = Some((
                        format!(
                            "✕ Engine setup {}",
                            crate::controller::poll::WORKER_STOPPED_UNEXPECTEDLY
                        ),
                        StatusSeverity::Error,
                    ));
                }
                Some(Err(mpsc::TryRecvError::Empty)) | None => break,
            }
        }
    }
}

/// Whether the desktop can install the qualified engine itself: always when
/// no root is needed (Windows, Homebrew), and through the system package
/// manager only when a graphical elevation prompt exists.
fn desktop_install_available(plan: InstallPlan) -> bool {
    match plan {
        InstallPlan::Automatic(method) if method.needs_elevation() => {
            crate::engine_install::desktop_elevation_available()
        }
        InstallPlan::Automatic(_) => true,
        InstallPlan::Manual(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{EngineCheckIdentity, EngineInstallRequest, engine_install_result_matches_plan};
    use crate::core;

    fn identity(path: &str, generation: u64) -> EngineCheckIdentity {
        EngineCheckIdentity {
            configuration_generation: generation,
            configured_path: path.to_owned(),
            canonical_path: Some(path.to_owned()),
            file_identity: Some("inode=1".into()),
            content_digest: "sha256:abc".into(),
        }
    }

    #[test]
    fn installation_selects_engine_only_for_the_plan_that_started_it() {
        let requested = EngineInstallRequest {
            project_id: Some("project-a".into()),
            workspace_generation: 3,
            selected_engine: core::Engine::ImapSync,
            configured_path: "imapsync".into(),
            plan_fingerprint: "plan-a".into(),
        };
        assert!(engine_install_result_matches_plan(
            &requested,
            Some(&requested)
        ));
        assert!(!engine_install_result_matches_plan(
            &requested,
            Some(&EngineInstallRequest {
                project_id: Some("project-b".into()),
                ..requested.clone()
            })
        ));
        assert!(!engine_install_result_matches_plan(
            &requested,
            Some(&EngineInstallRequest {
                workspace_generation: 4,
                ..requested.clone()
            })
        ));
        assert!(!engine_install_result_matches_plan(
            &requested,
            Some(&EngineInstallRequest {
                configured_path: "custom-imapsync".into(),
                workspace_generation: 4,
                ..requested.clone()
            })
        ));
        assert!(!engine_install_result_matches_plan(
            &requested,
            Some(&EngineInstallRequest {
                plan_fingerprint: "plan-b".into(),
                ..requested.clone()
            })
        ));
        assert!(!engine_install_result_matches_plan(&requested, None));
        // Installation may alter executable bytes without changing the
        // user's project or engine selection; that is checked separately by
        // EngineCheckIdentity after installation completes.
        let before_install = identity("imapsync", 3);
        let after_install = EngineCheckIdentity {
            file_identity: Some("inode=2".into()),
            content_digest: "sha256:installed".into(),
            ..before_install
        };
        assert_ne!(after_install, identity("imapsync", 3));
    }
}
