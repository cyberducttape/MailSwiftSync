//! Read-only qualification-envelope diagnostics for operators.

use crate::process::{
    CapturedOutput, READER_DRAIN_TIMEOUT, RevocableReaderSecrets,
    collect_revocably_redacted_lines_with_callback, configure_process_group,
    receive_revocable_reader_result, wait_with_timeout,
};
use crate::{core::Engine, migration_plan::Form, verification::ImapsyncOutputProfile};
use fs2::available_space;
use serde::Serialize;
use std::{
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
    thread,
    time::{Duration, Instant},
};

/// Same allowance as a launch-time probe: the packaged Windows imapsync.exe
/// unpacks its bundled Perl on a cold start.
const IMAPSYNC_DOCTOR_TIMEOUT: Duration = crate::runner::ENGINE_VERSION_PROBE_TIMEOUT;

#[derive(Debug)]
pub(crate) struct DoctorCheck {
    pub(crate) name: &'static str,
    pub(crate) status: &'static str,
    pub(crate) detail: String,
}

impl Serialize for DoctorCheck {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let remediation = remediation(self.name, self.status);
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("name", self.name)?;
        map.serialize_entry("status", self.status)?;
        map.serialize_entry("detail", &self.detail)?;
        if let Some(remediation) = remediation {
            map.serialize_entry("remediation", remediation)?;
        }
        map.end()
    }
}

/// What to do about a check that is not ready; `None` for a ready one.
fn remediation(name: &str, status: &str) -> Option<&'static str> {
    if !matches!(status, "blocked" | "review") {
        return None;
    }
    Some(match name {
        "imapsync executable" => {
            "Install imapsync 2.314 and put it on PATH, or set its path in the migration plan. Other versions may transfer but cannot produce trusted verification evidence."
        }
        "doveadm executable" => {
            "Install Dovecot's doveadm on this host, or set its path in the migration plan."
        }
        "keyring configuration" => {
            "Store the account passwords or OAuth refresh tokens in the OS keyring from the Account view, or with `mailswiftsync oauth-authorize`."
        }
        "configured plan envelope" => {
            "Save a migration plan in the desktop app, or pass one to the headless commands."
        }
        "database" => {
            "Open MailSwiftSync once to create its ledger, or pass the path of an existing one; if the file is damaged, restore it with `mailswiftsync restore`."
        }
        "state directory permissions" | "secret runtime directory" => {
            "Create the directory, owned by the account running MailSwiftSync and accessible only to it (mode 0700 on Unix)."
        }
        "free space" => {
            "Free at least 1 GiB on the state filesystem; large verification runs need more, shown in preflight."
        }
        "source TLS connection" | "destination TLS connection" => {
            "Check the host, port, TLS mode, firewall, CA bundle and certificate pin in the plan, then run `doctor --connect` again."
        }
        "source OAuth refresh" | "destination OAuth refresh" => {
            "Authorize the account again with `mailswiftsync oauth-authorize`, which stores a new refresh token."
        }
        "provider-pair qualification" => {
            "Enter the source and destination servers on the Plan page; MailSwiftSync then shows how well that provider pair has been tested."
        }
        _ => "Review this check's detail before starting a migration.",
    })
}

#[derive(Debug, Serialize)]
pub(crate) struct DoctorReport {
    pub(crate) product_version: &'static str,
    pub(crate) git_revision: &'static str,
    pub(crate) operating_system: String,
    pub(crate) state_path: Option<String>,
    pub(crate) checks: Vec<DoctorCheck>,
    pub(crate) overall: &'static str,
}

/// `connect` also tests the saved plan's servers over the network. It
/// handshakes and reads the greeting without signing in, and it loads OAuth
/// refresh settings without exchanging them, because an exchange can rotate
/// the refresh token. A doctor run must not change anything.
pub(crate) fn run(state_path: Option<&Path>, connect: bool) -> DoctorReport {
    let mut checks = Vec::new();
    let profile = Form::load().ok();
    let selected_engine = profile
        .as_ref()
        .map(|form| form.profile.engine)
        .unwrap_or(Engine::ImapSync);
    match selected_engine {
        Engine::Dovecot => {
            let doveadm_path = profile
                .as_ref()
                .map(|form| form.profile.doveadm_path.trim())
                .filter(|path| !path.is_empty())
                .unwrap_or("doveadm");
            checks.push(check_doveadm(doveadm_path));
        }
        Engine::Auto | Engine::ImapSync => {
            let imapsync_path = profile
                .as_ref()
                .map(|form| form.profile.imapsync_path.trim())
                .filter(|path| !path.is_empty())
                .unwrap_or("imapsync");
            checks.push(check_imapsync(imapsync_path));
        }
    }
    checks.push(DoctorCheck {
        name: "verification parser",
        status: "ready",
        detail: "trusted imapsync evidence parser contract: version 2.314".into(),
    });
    checks.push(DoctorCheck {
        name: "keyring configuration",
        status: if profile.as_ref().is_some_and(|form| {
            !form.profile.source_credential_id.trim().is_empty()
                || !form.profile.destination_credential_id.trim().is_empty()
                || !form.profile.source_oauth_refresh_credential_id.trim().is_empty()
                || !form.profile.destination_oauth_refresh_credential_id.trim().is_empty()
        }) { "configured" } else { "review" },
        detail: profile.as_ref().map_or_else(
            || "saved profile unavailable; inspect credential references before launch".into(),
            |form| format!(
                "password references: source={}, destination={}; OAuth refresh references: source={}, destination={}",
                present(&form.profile.source_credential_id),
                present(&form.profile.destination_credential_id),
                present(&form.profile.source_oauth_refresh_credential_id),
                present(&form.profile.destination_oauth_refresh_credential_id),
            ),
        ),
    });
    if connect && let Some(form) = &profile {
        checks.extend(connection_checks(form));
    }
    if profile.as_ref().is_some_and(|form| {
        form.profile.source_host.trim().is_empty()
            && form.profile.destination_host.trim().is_empty()
    }) {
        checks.push(DoctorCheck {
            name: "provider-pair qualification",
            status: "review",
            detail: "no source or destination server saved yet".into(),
        });
    } else if let Some(form) = profile.as_ref() {
        let qualification = crate::provider_qualification::for_endpoints(
            &form.profile.source_host,
            &form.profile.destination_host,
        );
        let status = match qualification.status {
            crate::provider_qualification::QualificationState::Qualified => "ready",
            crate::provider_qualification::QualificationState::GenericLabOnly
            | crate::provider_qualification::QualificationState::NotQualified
            | crate::provider_qualification::QualificationState::Unknown => "review",
        };
        let mut detail = format!(
            "{}; tested engine: {}; last qualified: {}; evidence digest: {}; limitations: {}",
            qualification.pair,
            qualification.tested_engine.as_deref().unwrap_or("unknown"),
            qualification.last_qualified.as_deref().unwrap_or("none"),
            qualification.evidence_digest.as_deref().unwrap_or("none"),
            qualification.limitations,
        );
        detail.push_str(&format!(
            "; qualification state: {:?}; invalidation conditions: {}",
            qualification.status,
            if qualification.invalidation_conditions.is_empty() {
                "not available".to_owned()
            } else {
                qualification.invalidation_conditions.join("; ")
            },
        ));
        checks.push(DoctorCheck {
            name: "provider-pair qualification",
            status,
            detail,
        });
    }
    if let Some(form) = profile {
        checks.push(DoctorCheck {
            name: "configured plan envelope",
            status: "detected",
            detail: format!(
                "engine={}, source TLS={}, destination TLS={}, source auth={}, destination auth={}",
                form.profile.engine.label(),
                form.profile.source_tls,
                form.profile.destination_tls,
                form.profile.source_auth,
                form.profile.destination_auth,
            ),
        });
    } else {
        checks.push(DoctorCheck {
            name: "configured plan envelope",
            status: "review",
            detail: "no saved profile; doctor reports host capability only".into(),
        });
    }
    checks.push(check_state_path(state_path));
    if let Some(path) = state_path {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        checks.push(check_private_directory(
            "state directory permissions",
            directory,
            "review",
            "does not exist yet",
        ));
    }
    // Passfiles and OAuth token files live here for the life of a run.
    checks.push(check_private_directory(
        "secret runtime directory",
        &crate::credentials::secret_runtime_base(),
        "ready",
        "will be created owner-only on first run",
    ));
    checks.push(check_free_space(state_path));

    let overall = if checks.iter().any(|check| check.status == "blocked") {
        "blocked"
    } else if checks.iter().any(|check| check.status == "review") {
        "review"
    } else {
        "ready"
    };
    DoctorReport {
        product_version: env!("CARGO_PKG_VERSION"),
        git_revision: option_env!("MAILSWIFTSYNC_GIT_SHA").unwrap_or("unknown"),
        operating_system: operating_system(),
        state_path: state_path.map(|path| path.display().to_string()),
        checks,
        overall,
    }
}

fn connection_checks(form: &Form) -> Vec<DoctorCheck> {
    let profile = &form.profile;
    let sides = [
        (
            "source TLS connection",
            "source OAuth refresh",
            true,
            crate::imap_probe::endpoint_for_probe(&profile.source_host, &profile.source_port),
            &profile.source_tls,
            &profile.source_ca_bundle,
            &profile.source_certificate_pin_sha256,
        ),
        (
            "destination TLS connection",
            "destination OAuth refresh",
            false,
            crate::imap_probe::endpoint_for_probe(
                &profile.destination_host,
                &profile.destination_port,
            ),
            &profile.destination_tls,
            &profile.destination_ca_bundle,
            &profile.destination_certificate_pin_sha256,
        ),
    ];
    let mut checks = Vec::new();
    for (tls_name, oauth_name, source, endpoint, transport, ca_bundle, pin) in sides {
        checks.push(tls_check(tls_name, endpoint, transport, ca_bundle, pin));
        if let Some(check) = oauth_check(oauth_name, form.load_oauth_refresh_config(source)) {
            checks.push(check);
        }
    }
    checks
}

fn tls_check(
    name: &'static str,
    endpoint: Result<String, String>,
    transport: &str,
    ca_bundle: &str,
    pin: &str,
) -> DoctorCheck {
    let (status, detail) = match endpoint {
        Err(error) => ("blocked", error),
        Ok(_) if transport == "plain" => (
            "review",
            "the plan uses plain IMAP, so there is no TLS to test".to_owned(),
        ),
        Ok(endpoint) => {
            match crate::imap_probe::probe_tls_reachability(&endpoint, transport, ca_bundle, pin) {
                Ok(()) => (
                    "ready",
                    format!(
                        "{endpoint}: certificate validated and greeting received; not signed in"
                    ),
                ),
                Err(error) => ("blocked", error),
            }
        }
    };
    DoctorCheck {
        name,
        status,
        detail,
    }
}

/// `None` when the plan does not use a stored OAuth refresh token.
fn oauth_check(
    name: &'static str,
    config: Result<Option<crate::oauth_refresh::OAuthRefreshConfig>, String>,
) -> Option<DoctorCheck> {
    let (status, detail) = match config {
        Ok(None) => return None,
        Ok(Some(_)) => (
            "ready",
            "refresh settings load from the keyring; the token was not exchanged, so its validity is not established".to_owned(),
        ),
        Err(error) => ("blocked", error),
    };
    Some(DoctorCheck {
        name,
        status,
        detail,
    })
}

fn check_imapsync(path: &str) -> DoctorCheck {
    with_install_hint(check_executable_version(
        path,
        "imapsync executable",
        Some(is_qualified_version),
    ))
}

/// Point an unqualified or missing engine at the one-command installer when
/// this host has an automatic route.
fn with_install_hint(mut check: DoctorCheck) -> DoctorCheck {
    if check.status != "qualified"
        && matches!(
            crate::engine_install::plan_for_host(),
            crate::engine_install::InstallPlan::Automatic(_)
        )
    {
        check.detail.push_str(
            "; run `mailswiftsync install-engine` to install the qualified imapsync 2.314",
        );
    }
    check
}

fn check_doveadm(path: &str) -> DoctorCheck {
    check_executable_version(path, "doveadm executable", None)
}

fn check_executable_version(
    path: &str,
    name: &'static str,
    qualification: Option<fn(&str) -> bool>,
) -> DoctorCheck {
    check_executable_version_with_reader_timeout(path, name, qualification, READER_DRAIN_TIMEOUT)
}

fn check_executable_version_with_reader_timeout(
    path: &str,
    name: &'static str,
    qualification: Option<fn(&str) -> bool>,
    reader_drain_timeout: Duration,
) -> DoctorCheck {
    let mut command = Command::new(path);
    crate::process::apply_engine_environment(&mut command);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_process_group(&mut command);
    let mut child = match crate::process::spawn_in_process_group(&mut command) {
        Ok(child) => child,
        Err(error) => {
            return DoctorCheck {
                name,
                status: "blocked",
                detail: format!("could not execute {path}: {error}"),
            };
        }
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = wait_with_timeout(&mut child, Duration::from_secs(1), &AtomicBool::new(true));
        return DoctorCheck {
            name,
            status: "blocked",
            detail: format!("{path}: could not capture version output"),
        };
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = wait_with_timeout(&mut child, Duration::from_secs(1), &AtomicBool::new(true));
        return DoctorCheck {
            name,
            status: "blocked",
            detail: format!("{path}: could not capture version diagnostics"),
        };
    };
    let reader_secrets = RevocableReaderSecrets::new(&[]);
    let stdout_secrets = reader_secrets.clone();
    let (stdout_tx, stdout_rx) = std::sync::mpsc::sync_channel(1);
    let stdout_thread = thread::spawn(move || {
        let _ = stdout_tx.send(capture_doctor_output_revocable(stdout, &stdout_secrets));
    });
    let stderr_secrets = reader_secrets.clone();
    let (stderr_tx, stderr_rx) = std::sync::mpsc::sync_channel(1);
    let stderr_thread = thread::spawn(move || {
        let _ = stderr_tx.send(capture_doctor_output_revocable(stderr, &stderr_secrets));
    });
    let cancel = AtomicBool::new(false);
    let outcome = wait_with_timeout(&mut child, IMAPSYNC_DOCTOR_TIMEOUT, &cancel);
    let reader_deadline = Instant::now() + reader_drain_timeout;
    let stdout = receive_revocable_reader_result(
        stdout_rx,
        stdout_thread,
        reader_deadline,
        "stdout",
        &reader_secrets,
    )
    .and_then(|output| output.map_err(|error| format!("stdout capture failed: {error}")));
    let stderr = receive_revocable_reader_result(
        stderr_rx,
        stderr_thread,
        reader_deadline,
        "stderr",
        &reader_secrets,
    )
    .and_then(|output| output.map_err(|error| format!("stderr capture failed: {error}")));
    let reader_failure = stdout
        .as_ref()
        .err()
        .or_else(|| stderr.as_ref().err())
        .cloned();
    match outcome {
        Ok(outcome) if outcome.timed_out => DoctorCheck {
            name,
            status: "blocked",
            detail: format!(
                "{path} did not return --version within {} seconds",
                IMAPSYNC_DOCTOR_TIMEOUT.as_secs()
            ),
        },
        Ok(outcome) if outcome.cancelled => DoctorCheck {
            name,
            status: "blocked",
            detail: format!("{path} version probe was cancelled"),
        },
        Ok(outcome) if outcome.exit_code == Some(0) => {
            if let Some(error) = reader_failure {
                return DoctorCheck {
                    name,
                    status: "blocked",
                    detail: format!("{path} version output could not be drained: {error}"),
                };
            }
            let version = first_captured_line(stdout.as_ref().ok())
                .or_else(|| first_captured_line(stderr.as_ref().ok()))
                .unwrap_or_else(|| "(no version output)".into());
            let status = match qualification {
                Some(qualification) if qualification(&version) => "qualified",
                Some(_) => "review",
                None => "available",
            };
            DoctorCheck {
                name,
                status,
                detail: format!("{path}: {version}"),
            }
        }
        Ok(outcome) => DoctorCheck {
            name,
            status: "blocked",
            detail: format!("{path} exited with {:?}", outcome.exit_code),
        },
        Err(error) => DoctorCheck {
            name,
            status: "blocked",
            detail: format!("{path} version probe failed: {error}"),
        },
    }
}

fn is_qualified_version(version_line: &str) -> bool {
    matches!(
        crate::verification::imapsync_output_profile(Some(version_line)),
        ImapsyncOutputProfile::Packaged2314
    )
}

#[cfg(test)]
fn capture_doctor_output<R: std::io::Read>(reader: R) -> std::io::Result<CapturedOutput> {
    crate::process::collect_redacted_lines_with_callback(reader, &[], |_| {})
}

fn capture_doctor_output_revocable<R: crate::process::PipePolling>(
    reader: R,
    secrets: &RevocableReaderSecrets,
) -> std::io::Result<CapturedOutput> {
    collect_revocably_redacted_lines_with_callback(reader, secrets, |_| {})
}

fn first_captured_line(output: Option<&CapturedOutput>) -> Option<String> {
    output
        .and_then(|output| output.lines.iter().find(|line| !line.trim().is_empty()))
        .map(|line| line.trim().to_owned())
}

/// Mark the database check blocked with `detail`, for a ledger location
/// that could not be resolved (such as a remembered workspace that is gone).
pub(crate) fn block_database(report: &mut DoctorReport, detail: String) {
    let check = DoctorCheck {
        name: "database",
        status: "blocked",
        detail,
    };
    match report
        .checks
        .iter_mut()
        .find(|check| check.name == "database")
    {
        Some(existing) => *existing = check,
        None => report.checks.push(check),
    }
    report.overall = "blocked";
}

fn check_state_path(path: Option<&Path>) -> DoctorCheck {
    let Some(path) = path else {
        return DoctorCheck {
            name: "database",
            status: "review",
            detail: "no ledger yet: MailSwiftSync creates one the first time it opens, or pass the path of an existing ledger".into(),
        };
    };
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => DoctorCheck {
            name: "database",
            status: "ready",
            detail: format!("{} ({} bytes)", path.display(), metadata.len()),
        },
        Ok(_) => DoctorCheck {
            name: "database",
            status: "blocked",
            detail: format!("{} is not a regular file", path.display()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => DoctorCheck {
            name: "database",
            status: "review",
            detail: format!("{} does not exist yet", path.display()),
        },
        Err(error) => DoctorCheck {
            name: "database",
            status: "blocked",
            detail: format!("{}: {error}", path.display()),
        },
    }
}

/// The controller refuses to persist state, or to write passfiles, in a
/// directory another user can write. Report that before a run does.
fn check_private_directory(
    name: &'static str,
    directory: &Path,
    missing_status: &'static str,
    missing_detail: &str,
) -> DoctorCheck {
    match crate::credentials::verify_private_directory(directory) {
        Ok(()) => DoctorCheck {
            name,
            status: "ready",
            detail: format!("{} is owner-only", directory.display()),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => DoctorCheck {
            name,
            status: missing_status,
            detail: format!("{} {missing_detail}", directory.display()),
        },
        Err(error) => DoctorCheck {
            name,
            status: "blocked",
            detail: format!("{}: {error}", directory.display()),
        },
    }
}

/// Process exit status for `doctor --strict`: 1 when a check is blocked, 3
/// when the transfer engine is present but not the qualified version, else 0.
/// A short checklist for a person at a terminal: one line per check, what
/// to do under each check that is not ready, and an overall verdict.
pub(crate) fn render_text(report: &DoctorReport) -> String {
    use std::fmt::Write as _;
    let mut text = format!("MailSwiftSync {} setup check\n\n", report.product_version);
    for check in &report.checks {
        let mark = match check.status {
            "blocked" => "✗",
            "review" => "!",
            _ => "✓",
        };
        let _ = writeln!(text, "  {mark} {}: {}", check.name, check.detail);
        if let Some(remediation) = remediation(check.name, check.status) {
            let _ = writeln!(text, "      → {remediation}");
        }
    }
    let verdict = match report.overall {
        "blocked" => "Blocked: fix the ✗ items before migrating.",
        "review" => "Usable, with items to review (!) before a live migration.",
        _ => "Ready.",
    };
    let _ = write!(
        text,
        "\n{verdict}\nFor scripts, run `mailswiftsync doctor --json`."
    );
    text
}

pub(crate) fn strict_exit_code(report: &DoctorReport) -> i32 {
    if report.overall == "blocked" {
        1
    } else if report
        .checks
        .iter()
        .any(|check| check.name == "imapsync executable" && check.status == "review")
    {
        3
    } else {
        0
    }
}

fn check_free_space(path: Option<&Path>) -> DoctorCheck {
    let directory = path
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."));
    match available_space(directory) {
        Ok(bytes) => DoctorCheck {
            name: "free space",
            status: if bytes >= 1_073_741_824 {
                "ready"
            } else {
                "review"
            },
            detail: format!("{} bytes available at {}", bytes, directory.display()),
        },
        Err(error) => DoctorCheck {
            name: "free space",
            status: "review",
            detail: format!(
                "could not determine space at {}: {error}",
                directory.display()
            ),
        },
    }
}

fn present(value: &str) -> &'static str {
    if value.trim().is_empty() {
        "not configured"
    } else {
        "configured"
    }
}

fn operating_system() -> String {
    format!(
        "{} {} ({})",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::env::consts::FAMILY
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn terminal_checklist_marks_each_check_and_says_what_to_do() {
        let report = DoctorReport {
            product_version: "9.9.9",
            git_revision: "unknown",
            operating_system: "test".into(),
            state_path: None,
            checks: vec![
                DoctorCheck {
                    name: "verification parser",
                    status: "ready",
                    detail: "ok".into(),
                },
                DoctorCheck {
                    name: "imapsync executable",
                    status: "review",
                    detail: "imapsync: 2.229".into(),
                },
                DoctorCheck {
                    name: "database",
                    status: "blocked",
                    detail: "damaged".into(),
                },
            ],
            overall: "blocked",
        };
        let text = render_text(&report);
        assert!(
            text.starts_with("MailSwiftSync 9.9.9 setup check"),
            "{text}"
        );
        assert!(text.contains("  ✓ verification parser: ok"), "{text}");
        assert!(
            text.contains("  ! imapsync executable: imapsync: 2.229"),
            "{text}"
        );
        assert!(text.contains("  ✗ database: damaged"), "{text}");
        assert!(text.contains("→ Install imapsync 2.314"), "{text}");
        assert!(text.contains("Blocked: fix the ✗ items"), "{text}");
        assert!(text.contains("doctor --json"), "{text}");
    }

    #[test]
    fn doctor_output_capture_is_bounded_and_keeps_the_version_line() {
        let input = format!("imapsync 2.314\n{}\n", "x".repeat(3 * 1024 * 1024));
        let captured = capture_doctor_output(Cursor::new(input)).unwrap();
        assert_eq!(
            first_captured_line(Some(&captured)).as_deref(),
            Some("imapsync 2.314")
        );
        assert!(
            captured
                .lines
                .iter()
                .any(|line| line.contains("line truncated by MailSwiftSync"))
        );
        assert!(captured.lines.iter().map(String::len).sum::<usize>() <= 2 * 1024 * 1024 + 128);
    }

    #[test]
    fn private_directory_check_blocks_shared_directories() {
        let base = std::env::temp_dir().join(format!("mss-doctor-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&base).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o777)).unwrap();
            let check =
                check_private_directory("state directory permissions", &base, "review", "missing");
            assert_eq!(check.status, "blocked", "{}", check.detail);
            std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let check =
            check_private_directory("state directory permissions", &base, "review", "missing");
        assert_eq!(check.status, "ready", "{}", check.detail);
        std::fs::remove_dir(&base).unwrap();
        let missing =
            check_private_directory("secret runtime directory", &base, "ready", "missing");
        assert_eq!(missing.status, "ready");
    }

    #[test]
    fn strict_exit_code_distinguishes_blocked_and_unqualified_engines() {
        let report = |overall, engine_status| DoctorReport {
            product_version: "test",
            git_revision: "test",
            operating_system: String::new(),
            state_path: None,
            checks: vec![DoctorCheck {
                name: "imapsync executable",
                status: engine_status,
                detail: String::new(),
            }],
            overall,
        };
        assert_eq!(strict_exit_code(&report("blocked", "blocked")), 1);
        assert_eq!(strict_exit_code(&report("review", "review")), 3);
        assert_eq!(strict_exit_code(&report("review", "qualified")), 0);
    }

    #[test]
    fn doctor_requires_an_exact_qualified_engine_version() {
        assert!(is_qualified_version("imapsync 2.314"));
        assert!(is_qualified_version("v2.314"));
        assert!(!is_qualified_version("imapsync 2.3140"));
        assert!(!is_qualified_version("imapsync 12.314"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn doctor_bounds_output_drain_when_detached_descendant_inherits_pipe() {
        let Some(setsid) = crate::plan_identity::resolve_executable("setsid") else {
            eprintln!("skipping doctor pipe-leak test: setsid is unavailable");
            return;
        };
        let directory = std::env::temp_dir().join(format!(
            "mss-doctor-pipe-leak-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        let executable = directory.join("fake-imapsync");
        let pid_file = directory.join("detached.pid");
        let script = format!(
            "#!/bin/sh\n{} /bin/sh -c 'echo $$ > {}; exec /bin/sleep 2' &\ni=0\nwhile [ ! -s '{}' ] && [ \"$i\" -lt 100 ]; do sleep 0.01; i=$((i + 1)); done\n[ -s '{}' ] || exit 9\nprintf 'imapsync 2.314\\n'\n",
            setsid.display(),
            pid_file.display(),
            pid_file.display(),
            pid_file.display(),
        );
        std::fs::write(&executable, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        let started = Instant::now();
        let check = check_executable_version_with_reader_timeout(
            &executable.to_string_lossy(),
            "imapsync executable",
            Some(is_qualified_version),
            Duration::from_millis(100),
        );
        let elapsed = started.elapsed();

        let detached_pid = (0..20).find_map(|_| {
            std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|value| value.trim().parse::<libc::pid_t>().ok())
                .or_else(|| {
                    thread::sleep(Duration::from_millis(25));
                    None
                })
        });
        if let Some(pid) = detached_pid {
            // SAFETY: the fixture created this detached process group and
            // wrote its process ID to the private test directory.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        let _ = std::fs::remove_dir_all(&directory);

        assert_eq!(check.status, "blocked", "{}", check.detail);
        assert!(
            check.detail.contains("reader was stopped"),
            "expected interrupted reader-drain diagnostic, got: {}",
            check.detail
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "doctor hung for {elapsed:?}"
        );
    }

    #[test]
    fn every_check_that_is_not_ready_says_what_to_do() {
        for name in [
            "imapsync executable",
            "doveadm executable",
            "keyring configuration",
            "configured plan envelope",
            "database",
            "state directory permissions",
            "secret runtime directory",
            "free space",
            "source TLS connection",
            "destination OAuth refresh",
        ] {
            for status in ["blocked", "review"] {
                let text = remediation(name, status).unwrap();
                assert_ne!(text, remediation("unknown", status).unwrap(), "{name}");
            }
            assert!(remediation(name, "ready").is_none());
        }
        let check = DoctorCheck {
            name: "free space",
            status: "review",
            detail: "low".into(),
        };
        let rendered = serde_json::to_value(&check).unwrap();
        assert_eq!(rendered["status"], "review");
        assert!(rendered["remediation"].as_str().is_some());
        let ready = DoctorCheck {
            name: "free space",
            status: "ready",
            detail: "ok".into(),
        };
        assert!(
            serde_json::to_value(&ready)
                .unwrap()
                .get("remediation")
                .is_none()
        );
    }

    #[test]
    fn connection_checks_report_without_signing_in() {
        let plain = tls_check(
            "source TLS connection",
            Ok("imap.example".into()),
            "plain",
            "",
            "",
        );
        assert_eq!(plain.status, "review");
        let invalid = tls_check(
            "source TLS connection",
            Err("no host".into()),
            "imaps",
            "",
            "",
        );
        assert_eq!(invalid.status, "blocked");
        let refused = tls_check(
            "destination TLS connection",
            Ok("127.0.0.1:1".into()),
            "imaps",
            "",
            "",
        );
        assert_eq!(refused.status, "blocked", "{}", refused.detail);
        assert!(oauth_check("source OAuth refresh", Ok(None)).is_none());
        let failed = oauth_check("source OAuth refresh", Err("locked".into())).unwrap();
        assert_eq!(failed.status, "blocked");
    }
}
