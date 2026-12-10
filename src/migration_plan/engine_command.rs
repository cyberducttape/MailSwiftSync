//! Building imapsync and Dovecot engine commands from a validated plan.

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DovecotConfigDialect {
    Legacy23,
    Modern24,
}

pub(super) fn dovecot_config_dialect(version: &str) -> Result<DovecotConfigDialect, String> {
    let version_token = version.split_whitespace().next().unwrap_or_default();
    let mut components = version_token.split('.');
    let major = components
        .next()
        .and_then(|component| component.parse::<u32>().ok());
    let minor = components
        .next()
        .and_then(|component| component.parse::<u32>().ok());
    match (major, minor) {
        (Some(2), Some(3)) => Ok(DovecotConfigDialect::Legacy23),
        (Some(2), Some(4)) => Ok(DovecotConfigDialect::Modern24),
        _ => Err(format!(
            "unsupported or unrecognized Dovecot version {version:?}; native migration currently supports Dovecot 2.3 and 2.4"
        )),
    }
}

pub(super) fn detect_dovecot_config_dialect(
    doveadm_path: &str,
) -> Result<DovecotConfigDialect, String> {
    let version = crate::runner::probe_engine_version(doveadm_path)
        .or_else(|| {
            let configured = resolve_executable_path(doveadm_path)?;
            let path_doveadm = resolve_executable_path("doveadm")?;
            (configured == path_doveadm)
                .then(|| crate::runner::probe_engine_version("dovecot"))
                .flatten()
        })
        .ok_or_else(|| {
        "could not determine the configured doveadm version; refusing to guess its mail-location configuration syntax".to_owned()
        })?;
    dovecot_config_dialect(&version)
}

pub(super) fn resolve_executable_path(executable: &str) -> Option<PathBuf> {
    crate::plan_identity::resolve_executable(executable)
}

pub(super) fn append_imapc_mail_settings(args: &mut Vec<String>, dialect: DovecotConfigDialect) {
    args.extend(["-o".into()]);
    match dialect {
        DovecotConfigDialect::Legacy23 => args.push("mail_location=imapc:".into()),
        DovecotConfigDialect::Modern24 => {
            args.push("mail_driver=imapc".into());
            args.extend(["-o".into(), "mail_path=".into()]);
        }
    }
}

pub(crate) fn effective_destination_tls(mode: &str) -> &str {
    if mode == "starttls" {
        "starttls"
    } else {
        "imaps"
    }
}

pub(crate) fn default_imap_port(tls_mode: &str) -> u16 {
    match tls_mode {
        "starttls" | "plain" => 143,
        _ => 993,
    }
}

pub(super) fn is_microsoft_365_endpoint(configured_endpoint: &str, tls_mode: &str) -> bool {
    let Ok((host, _)) = endpoint::parts(configured_endpoint, default_imap_port(tls_mode)) else {
        // Endpoint syntax is validated separately and will produce its own
        // actionable error. Do not attempt provider identification on invalid input.
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    ["outlook.office365.com", "exchange.microsoft.com"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

pub(crate) fn dovecot_ssl_mode(mode: &str) -> &str {
    match mode {
        "plain" => "no",
        other => other,
    }
}

pub(crate) fn append_dovecot_source_tls_policy(
    args: &mut Vec<String>,
    mode: &str,
    ca_bundle: &str,
) {
    if mode != "plain" {
        args.extend(["-o".into(), "ssl_client_require_valid_cert=yes".into()]);
        if !ca_bundle.trim().is_empty() {
            args.extend([
                "-o".into(),
                format!("ssl_client_ca_file={}", ca_bundle.trim()),
            ]);
        }
    }
}

pub(super) fn dovecot_config_path(path: &Path) -> Result<String, String> {
    let value = path
        .to_str()
        .ok_or_else(|| "Dovecot config and secret paths must be valid UTF-8".to_owned())?;
    if value.chars().any(char::is_whitespace) || value.contains(['\n', '\r', '"']) {
        return Err("Dovecot config and secret paths cannot contain whitespace or quotes".into());
    }
    Ok(value.to_owned())
}

pub(super) fn resolve_dovecot_base_config(configured: &str) -> Result<PathBuf, String> {
    if !configured.trim().is_empty() {
        let path = PathBuf::from(configured);
        if path.is_file() {
            return path.canonicalize().map_err(|error| {
                format!("could not resolve the configured Dovecot config file: {error}")
            });
        }
        return Err("the configured Dovecot config file does not exist or is not a file".into());
    }

    [
        "/etc/dovecot/dovecot.conf",
        "/usr/local/etc/dovecot/dovecot.conf",
        "/opt/homebrew/etc/dovecot/dovecot.conf",
    ]
    .into_iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
    .ok_or_else(|| {
        String::from(
            "could not locate the default Dovecot config; set the Dovecot Config path explicitly",
        )
    })?
    .canonicalize()
    .map_err(|error| format!("could not resolve the Dovecot config file: {error}"))
}

pub(super) fn write_dovecot_runtime_config(
    directory: &Path,
    configured_base: &str,
    password_file: &Path,
    dialect: DovecotConfigDialect,
) -> Result<PathBuf, String> {
    let base = resolve_dovecot_base_config(configured_base)?;
    let base = dovecot_config_path(&base)?;
    let password = dovecot_config_path(password_file)?;
    let runtime_config = directory.join("mailswiftsync-doveadm.conf");
    let _runtime_config_path = dovecot_config_path(&runtime_config)?;
    let version_header = match dialect {
        DovecotConfigDialect::Legacy23 => "",
        // Dovecot 2.4 requires this setting before even an !include directive.
        // The included operator config may repeat the same version setting.
        DovecotConfigDialect::Modern24 => "dovecot_config_version = 2.4.0\n",
    };
    let contents = format!("{version_header}!include {base}\nimapc_password = <{password}\n");
    write_secret_file(&runtime_config, &contents)
        .map_err(|error| format!("could not prepare private Dovecot runtime config: {error}"))?;
    Ok(runtime_config)
}

/// An immutable plan that has passed the full admission validator. Engine
/// invocation preparation is intentionally available only through this type.
pub(crate) struct ValidatedPlan<'a> {
    pub(super) form: &'a Form,
}

impl ValidatedPlan<'_> {
    #[cfg(test)]
    pub(crate) fn prepared_command(&self) -> Result<PreparedCommand, String> {
        self.prepare_command_with_dialect(1, None, Some(DovecotConfigDialect::Modern24))
    }

    pub(crate) fn prepared_command_with_throttle_divisor_and_checkpoint(
        &self,
        throttle_divisor: usize,
        checkpoint: Option<&str>,
    ) -> Result<PreparedCommand, String> {
        let form = self.form;
        let dovecot_dialect = if form.engine() == core::Engine::Dovecot {
            Some(detect_dovecot_config_dialect(&form.profile.doveadm_path)?)
        } else {
            None
        };
        self.prepare_command_with_dialect(throttle_divisor, checkpoint, dovecot_dialect)
    }

    fn prepare_command_with_dialect(
        &self,
        throttle_divisor: usize,
        checkpoint: Option<&str>,
        dovecot_dialect: Option<DovecotConfigDialect>,
    ) -> Result<PreparedCommand, String> {
        let form = self.form;
        if form.engine() == core::Engine::Dovecot {
            let dovecot_dialect = dovecot_dialect.ok_or_else(|| {
                "Dovecot command preparation requires a detected configuration dialect".to_owned()
            })?;
            let secret_dir = create_secret_directory()?;
            // Owns the credential directory from creation: every early return
            // below removes it, until cleanup is handed to the prepared command.
            let cleanup = crate::credentials::CleanupGuard::new(vec![secret_dir.clone()]);
            let preparation = (|| {
                let source_file = secret_dir.join("source.secret");
                write_secret_file(&source_file, form.source_password.as_str()).map_err(
                    |error| format!("could not prepare source credential file: {error}"),
                )?;
                let runtime_config = write_dovecot_runtime_config(
                    &secret_dir,
                    &form.profile.dovecot_config,
                    &source_file,
                    dovecot_dialect,
                )?;
                let config_path = runtime_config.to_string_lossy();
                let (executable, args) = form.command_with_checkpoint_and_mode_and_config(
                    false,
                    checkpoint,
                    form.dry_run,
                    Some(&config_path),
                    dovecot_dialect,
                )?;
                #[cfg(test)]
                fail_after_credentials_for_test(&secret_dir)?;
                let verification = if form.dry_run {
                    Vec::new()
                } else {
                    form.dovecot_verification_commands_with_config(
                        false,
                        Some(&config_path),
                        dovecot_dialect,
                    )
                };
                Ok((executable, args, verification))
            })();
            let ((executable, args, verification), cleanup) =
                finish_command_preparation(cleanup, preparation)?;
            return Ok(PreparedCommand {
                executable,
                args,
                cleanup,
                env: Vec::new(),
                verification,
            });
        }
        let mut args = engine::imapsync_args(&form.profile, form.dry_run, throttle_divisor)?;
        let secret_dir = create_secret_directory()?;
        let cleanup = crate::credentials::CleanupGuard::new(vec![secret_dir.clone()]);
        let preparation = (|| {
            let source_file = secret_dir.join("source.secret");
            let destination_file = secret_dir.join("destination.secret");
            write_secret_file(&source_file, form.source_password.as_str())
                .and_then(|_| {
                    write_secret_file(&destination_file, form.destination_password.as_str())
                })
                .map_err(|error| {
                    format!("Could not prepare temporary credential files: {error}")
                })?;
            if auth_method_is_oauth(&form.profile.source_auth) {
                args.extend([
                    "--oauthaccesstoken1".into(),
                    source_file.to_string_lossy().into_owned(),
                ]);
                append_oauth_refresh_command(&mut args, 1, form, &secret_dir, &source_file)?;
            } else {
                args.extend([
                    "--passfile1".into(),
                    source_file.to_string_lossy().into_owned(),
                ]);
            }
            if auth_method_is_oauth(&form.profile.destination_auth) {
                args.extend([
                    "--oauthaccesstoken2".into(),
                    destination_file.to_string_lossy().into_owned(),
                ]);
                append_oauth_refresh_command(&mut args, 2, form, &secret_dir, &destination_file)?;
            } else {
                args.extend([
                    "--passfile2".into(),
                    destination_file.to_string_lossy().into_owned(),
                ]);
            }
            #[cfg(test)]
            fail_after_credentials_for_test(&secret_dir)?;
            Ok(())
        })();
        let (_, cleanup) = finish_command_preparation(cleanup, preparation)?;
        Ok(PreparedCommand {
            executable: form.profile.imapsync_path.clone(),
            args,
            cleanup,
            env: Vec::new(),
            verification: Vec::new(),
        })
    }
}

fn finish_command_preparation<T>(
    mut cleanup: crate::credentials::CleanupGuard,
    result: Result<T, String>,
) -> Result<(T, Vec<PathBuf>), String> {
    match result {
        Ok(value) => Ok((value, cleanup.disarm())),
        Err(preparation_error) => match cleanup.cleanup_now() {
            Ok(()) => Err(preparation_error),
            Err(cleanup_error) => Err(format!("{preparation_error}; {cleanup_error}")),
        },
    }
}

#[cfg(test)]
thread_local! {
    /// Fails command preparation after the credential files exist, so tests
    /// can prove an error at that point leaves no credentials behind.
    pub(crate) static FAIL_AFTER_CREDENTIALS: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// The credential directory and whether its source credential existed
    /// when the injected failure fired.
    pub(crate) static FAILED_CREDENTIAL_DIRECTORY: std::cell::RefCell<Option<(PathBuf, bool)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn fail_after_credentials_for_test(secret_dir: &Path) -> Result<(), String> {
    if !FAIL_AFTER_CREDENTIALS.with(std::cell::Cell::get) {
        return Ok(());
    }
    let source_written = secret_dir.join("source.secret").is_file();
    FAILED_CREDENTIAL_DIRECTORY
        .with(|slot| *slot.borrow_mut() = Some((secret_dir.to_path_buf(), source_written)));
    Err("injected failure after credential files were written".into())
}

/// Give qualified imapsync a protected refresh configuration and token path.
/// imapsync invokes this command before each OAuth authentication, including
/// reconnects, and rereads the token file. Secrets stay in owner-only files;
/// the command line contains only paths. The per-run refresh configuration is
/// intentionally separate from the OS keyring so a rotated provider token is
/// serialized by the atomic file update without exposing it to argv.
fn append_oauth_refresh_command(
    args: &mut Vec<String>,
    side: u8,
    form: &Form,
    secret_dir: &Path,
    token_file: &Path,
) -> Result<(), String> {
    let refresh_id = if side == 1 {
        form.profile.source_oauth_refresh_credential_id.trim()
    } else {
        form.profile.destination_oauth_refresh_credential_id.trim()
    };
    if refresh_id.is_empty() {
        return Ok(());
    }
    let config = form
        .load_oauth_refresh_config(side == 1)?
        .ok_or_else(|| {
            format!(
                "automatic OAuth refresh is configured for side {side}, but its keyring configuration is unavailable"
            )
        })?;
    let config_file = secret_dir.join(format!("oauth-refresh-{side}.json"));
    write_private_atomic(
        &config_file,
        &crate::oauth_refresh::encode_refresh_config(&config),
    )
    .map_err(|error| format!("could not prepare OAuth refresh configuration: {error}"))?;
    let executable = std::env::current_exe()
        .map_err(|error| format!("could not locate MailSwiftSync OAuth refresh helper: {error}"))?;
    let executable = executable.to_string_lossy();
    let config = config_file.to_string_lossy();
    let token = token_file.to_string_lossy();
    let command = oauth_refresh_command_line(
        cfg!(windows),
        &[
            &executable,
            "oauth-access-token",
            &config,
            &token,
            "--persist-keyring-id",
            refresh_id,
        ],
    )?;
    args.extend([format!("--oauthrefreshcmd{side}"), command]);
    Ok(())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Build the `--oauthrefreshcmd` string for the host imapsync.
///
/// On Unix imapsync runs the string through `/bin/sh`. On Windows imapsync
/// 2.314 passes it to Perl's `IPC::Open3`, which spawns the program directly
/// when the string has no `%`, `<`, `>` or `|` outside double quotes: it
/// splits at spaces outside double quotes, keeps already-quoted arguments
/// unchanged, and hands the joined line to `CreateProcess`. Every argument is
/// therefore double-quoted, and anything that would send the line through
/// `cmd.exe` or change how it splits is refused instead of escaped.
fn oauth_refresh_command_line(windows: bool, args: &[&str]) -> Result<String, String> {
    if windows {
        windows_direct_spawn_command_line(args)
    } else {
        Ok(args
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" "))
    }
}

fn windows_direct_spawn_command_line(args: &[&str]) -> Result<String, String> {
    let mut quoted = Vec::with_capacity(args.len());
    for arg in args {
        let refused = if arg.is_empty() {
            Some("is empty")
        } else if arg.contains('"') {
            Some("contains a double quote")
        } else if arg.contains('%') {
            Some("contains %, which Windows would expand")
        } else if arg.chars().any(|c| c.is_control()) {
            Some("contains a control character")
        } else if arg.ends_with('\\') {
            Some("ends with a backslash")
        } else {
            None
        };
        if let Some(reason) = refused {
            return Err(format!(
                "Automatic OAuth refresh cannot run on this Windows computer because a MailSwiftSync file path {reason}. Move MailSwiftSync or its temporary folder to a path without that character, or use an app password where the provider supports it."
            ));
        }
        quoted.push(format!("\"{arg}\""));
    }
    Ok(quoted.join(" "))
}

pub(crate) struct PreparedCommand {
    pub(crate) executable: String,
    pub(crate) args: Vec<String>,
    pub(crate) cleanup: Vec<PathBuf>,
    pub(crate) env: Vec<(String, credentials::SecretString)>,
    pub(crate) verification: Vec<(String, Vec<String>)>,
}

impl Form {
    #[cfg(test)]
    pub(crate) fn args(&self, redact: bool) -> Vec<String> {
        self.args_with_throttle_divisor(redact, 1)
    }

    #[cfg(test)]
    pub(crate) fn args_with_throttle_divisor(
        &self,
        redact: bool,
        throttle_divisor: usize,
    ) -> Vec<String> {
        self.args_with_throttle_divisor_and_mode(redact, throttle_divisor, self.dry_run)
            .expect("test form uses valid extra options")
    }

    pub(crate) fn args_with_throttle_divisor_and_mode(
        &self,
        redact: bool,
        throttle_divisor: usize,
        dry_run: bool,
    ) -> Result<Vec<String>, String> {
        let _ = redact;
        engine::imapsync_preview_args(&self.profile, dry_run, throttle_divisor)
    }

    /// Build the exact secret-free command shown by the execution-plan
    /// preview. The imapsync branch returns the same validated canonical
    /// argument vector that the runtime command builder is permitted to use;
    /// it must never fall back to silently omitting an invalid expert option.
    pub(crate) fn preview_command(&self) -> Result<(String, Vec<String>), String> {
        self.validate_internal(false)?;
        if self.engine() == core::Engine::Dovecot {
            return self.command(true);
        }
        Ok((
            self.profile.imapsync_path.clone(),
            engine::imapsync_preview_args(&self.profile, self.dry_run, 1)?,
        ))
    }

    pub(crate) fn engine(&self) -> core::Engine {
        // The desktop cannot safely infer the destination's mail stack from a
        // hostname or a locally installed executable; see effective_engine.
        self.profile.effective_engine()
    }

    pub(crate) fn command(&self, redact: bool) -> Result<(String, Vec<String>), String> {
        self.command_with_checkpoint(redact, None)
    }

    pub(crate) fn command_with_checkpoint(
        &self,
        redact: bool,
        checkpoint: Option<&str>,
    ) -> Result<(String, Vec<String>), String> {
        self.command_with_checkpoint_and_mode(redact, checkpoint, self.dry_run)
    }

    pub(crate) fn command_with_checkpoint_and_mode(
        &self,
        redact: bool,
        checkpoint: Option<&str>,
        dry_run: bool,
    ) -> Result<(String, Vec<String>), String> {
        self.command_with_checkpoint_and_mode_and_config(
            redact,
            checkpoint,
            dry_run,
            None,
            DovecotConfigDialect::Modern24,
        )
    }

    pub(super) fn command_with_checkpoint_and_mode_and_config(
        &self,
        redact: bool,
        checkpoint: Option<&str>,
        dry_run: bool,
        runtime_config: Option<&str>,
        dovecot_dialect: DovecotConfigDialect,
    ) -> Result<(String, Vec<String>), String> {
        if self.engine() != core::Engine::Dovecot {
            return Ok((
                self.profile.imapsync_path.clone(),
                self.args_with_throttle_divisor_and_mode(redact, 1, dry_run)?,
            ));
        }
        let source_default_port = default_imap_port(&self.profile.source_tls);
        let (source_host, endpoint_port) =
            command_endpoint_parts(&self.profile.source_host, source_default_port);
        let source_port = command_port(&self.profile.source_port, endpoint_port);
        // No `-k`: doveadm keeps only its import_environment defaults. The
        // source password reaches doveadm through the private runtime config,
        // never through the environment.
        let mut args = Vec::new();
        if let Some(config) = runtime_config {
            args.extend(["-c".into(), config.to_owned()]);
        } else if !self.profile.dovecot_config.trim().is_empty() {
            args.extend(["-c".into(), self.profile.dovecot_config.clone()]);
        }
        args.extend([
            "-o".into(),
            format!("imapc_host={source_host}"),
            "-o".into(),
            format!("imapc_ssl={}", dovecot_ssl_mode(&self.profile.source_tls)),
            "-o".into(),
            format!("imapc_user={}", self.profile.source_user),
        ]);
        append_dovecot_source_tls_policy(
            &mut args,
            &self.profile.source_tls,
            &self.profile.source_ca_bundle,
        );
        if !self.profile.source_port.trim().is_empty() {
            args.extend([
                "-o".into(),
                format!("imapc_port={}", self.profile.source_port.trim()),
            ]);
        } else {
            args.extend(["-o".into(), format!("imapc_port={source_port}")]);
        }
        if dry_run {
            append_imapc_mail_settings(&mut args, dovecot_dialect);
            args.extend([
                "mailbox".into(),
                "list".into(),
                "-u".into(),
                self.profile.source_user.clone(),
            ]);
        } else {
            let preservation_sync = self.profile.dovecot_strategy.uses_preservation_sync();
            // `-l`, `-s`, `-1`, and `-u` are dsync subcommand options, not
            // global doveadm options. Put the sync/backup subcommand before
            // them or Dovecot 2.3 rejects the command as invalid.
            args.push(if preservation_sync { "sync" } else { "backup" }.into());
            args.extend(["-l".into(), DOVECOT_SYNC_LOCK_WAIT_SECONDS.to_string()]);
            // Dovecot prints a new state string when -s is supplied. An
            // empty state requests an initial stateful pass; a prior
            // committed checkpoint makes later passes incremental.
            args.extend([
                "-s".into(),
                core::dovecot_checkpoint_state(checkpoint.unwrap_or_default()).to_owned(),
            ]);
            if preservation_sync {
                args.push("-1".into());
            }
            args.extend([
                "-Ru".into(),
                self.profile.destination_user.clone(),
                "imapc:".into(),
            ]);
        }
        Ok((self.profile.doveadm_path.clone(), args))
    }

    #[cfg(test)]
    pub(crate) fn local_doveadm(&self) -> bool {
        true
    }

    #[cfg(test)]
    pub(crate) fn dovecot_verification_commands(&self, redact: bool) -> Vec<(String, Vec<String>)> {
        self.dovecot_verification_commands_with_config(redact, None, DovecotConfigDialect::Modern24)
    }

    pub(super) fn dovecot_verification_commands_with_config(
        &self,
        redact: bool,
        runtime_config: Option<&str>,
        dovecot_dialect: DovecotConfigDialect,
    ) -> Vec<(String, Vec<String>)> {
        if self.engine() != core::Engine::Dovecot {
            return Vec::new();
        }
        let _ = redact;
        let source_default_port = default_imap_port(&self.profile.source_tls);
        let (source_host, endpoint_port) =
            command_endpoint_parts(&self.profile.source_host, source_default_port);
        let source_port = command_port(&self.profile.source_port, endpoint_port);
        let mut source = Vec::new();
        if let Some(config) = runtime_config {
            source.extend(["-c".into(), config.to_owned()]);
        } else if !self.profile.dovecot_config.trim().is_empty() {
            source.extend(["-c".into(), self.profile.dovecot_config.clone()]);
        }
        source.extend([
            "-o".into(),
            format!("imapc_host={source_host}"),
            "-o".into(),
            format!("imapc_ssl={}", dovecot_ssl_mode(&self.profile.source_tls)),
            "-o".into(),
            format!("imapc_user={}", self.profile.source_user),
        ]);
        // These are global `doveadm -o` settings, so they must all precede
        // the `mailbox status` subcommand (the same rule as sync/backup).
        append_dovecot_source_tls_policy(
            &mut source,
            &self.profile.source_tls,
            &self.profile.source_ca_bundle,
        );
        if !self.profile.source_port.trim().is_empty() {
            source.extend([
                "-o".into(),
                format!("imapc_port={}", self.profile.source_port.trim()),
            ]);
        } else {
            source.extend(["-o".into(), format!("imapc_port={source_port}")]);
        }
        append_imapc_mail_settings(&mut source, dovecot_dialect);
        source.extend([
            "mailbox".into(),
            "status".into(),
            "-u".into(),
            self.profile.source_user.clone(),
            "messages vsize uidvalidity".into(),
            "*".into(),
        ]);
        let mut destination = Vec::new();
        if let Some(config) = runtime_config {
            destination.extend(["-c".into(), config.to_owned()]);
        } else if !self.profile.dovecot_config.trim().is_empty() {
            destination.extend(["-c".into(), self.profile.dovecot_config.clone()]);
        }
        destination.extend([
            "mailbox".into(),
            "status".into(),
            "-u".into(),
            self.profile.destination_user.clone(),
            "messages vsize uidvalidity".into(),
            "*".into(),
        ]);
        vec![
            (self.profile.doveadm_path.clone(), source),
            (self.profile.doveadm_path.clone(), destination),
        ]
    }

    pub(crate) fn dovecot_destination_preflight_commands(&self) -> Vec<(String, Vec<String>)> {
        if self.engine() != core::Engine::Dovecot {
            return Vec::new();
        }
        let mut user = Vec::new();
        if !self.profile.dovecot_config.trim().is_empty() {
            user.extend(["-c".into(), self.profile.dovecot_config.clone()]);
        }
        user.extend(["user".into(), self.profile.destination_user.clone()]);
        // Do not open or enumerate the destination mailboxes before the first
        // dsync. Dovecot warns that this can alter INBOX GUID/UIDVALIDITY and
        // cause the initial backup to fail (or reconcile the wrong state).
        // The userdb lookup validates the local destination identity without
        // touching the mailbox store.
        vec![(self.profile.doveadm_path.clone(), user)]
    }
}

#[cfg(test)]
mod dovecot_runtime_config_tests {
    use super::{DovecotConfigDialect, write_dovecot_runtime_config};
    use std::fs;

    fn runtime_config(dialect: DovecotConfigDialect) -> String {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-doveadm-config-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir(&directory).unwrap();
        let base = directory.join("dovecot.conf");
        fs::write(&base, "dovecot_config_version = 2.4.0\n").unwrap();
        let password = directory.join("source.secret");
        fs::write(&password, "fixture-secret").unwrap();

        let runtime =
            write_dovecot_runtime_config(&directory, base.to_str().unwrap(), &password, dialect)
                .unwrap();
        let contents = fs::read_to_string(runtime).unwrap();
        fs::remove_dir_all(directory).unwrap();
        contents
    }

    #[test]
    fn modern_runtime_config_declares_version_before_include() {
        let contents = runtime_config(DovecotConfigDialect::Modern24);
        assert!(contents.starts_with("dovecot_config_version = 2.4.0\n!include "));
        assert!(contents.contains("\nimapc_password = <"));
    }

    #[test]
    fn legacy_runtime_config_does_not_add_modern_version_setting() {
        let contents = runtime_config(DovecotConfigDialect::Legacy23);
        assert!(contents.starts_with("!include "));
        assert!(!contents.contains("dovecot_config_version = 2.4.0"));
    }
}

#[cfg(test)]
mod oauth_refresh_command_tests {
    use super::{oauth_refresh_command_line, shell_quote};

    #[test]
    fn posix_refresh_command_quotes_spaces_unicode_and_shell_metacharacters() {
        assert_eq!(
            shell_quote("/tmp/Mail Swift/配置'sync;$()"),
            "'/tmp/Mail Swift/配置'\\''sync;$()'"
        );
        assert_eq!(
            oauth_refresh_command_line(false, &["/opt/Mail Swift/mss", "oauth-access-token"])
                .unwrap(),
            "'/opt/Mail Swift/mss' 'oauth-access-token'"
        );
    }

    #[test]
    fn windows_refresh_command_quotes_every_argument_for_direct_spawn() {
        let line = oauth_refresh_command_line(
            true,
            &[
                r"C:\Users\Ana O'Brien (Work)\AppData\Local\MailSwiftSync\mailswiftsync.exe",
                "oauth-access-token",
                r"C:\Users\Ana O'Brien (Work)\AppData\Local\Temp\run-1\oauth-refresh-1.json",
                r"\\server\share\配置 & co\source.secret",
                "--persist-keyring-id",
                "mailswiftsync-oauth-ms365",
            ],
        )
        .unwrap();
        assert_eq!(
            line,
            r#""C:\Users\Ana O'Brien (Work)\AppData\Local\MailSwiftSync\mailswiftsync.exe" "oauth-access-token" "C:\Users\Ana O'Brien (Work)\AppData\Local\Temp\run-1\oauth-refresh-1.json" "\\server\share\配置 & co\source.secret" "--persist-keyring-id" "mailswiftsync-oauth-ms365""#
        );
    }

    #[test]
    fn windows_refresh_command_refuses_what_would_reach_cmd_or_resplit() {
        for bad in [
            r"C:\Users\100%\mss.exe",
            "C:\\Users\\a\"b\\mss.exe",
            "C:\\Users\\a\nb\\mss.exe",
            r"C:\Users\a\",
            "",
        ] {
            let error = oauth_refresh_command_line(true, &[bad, "oauth-access-token"]).unwrap_err();
            assert!(error.contains("Automatic OAuth refresh cannot run"));
            assert!(!error.contains(bad) || bad.is_empty());
        }
    }

    /// Runs the generated line through Strawberry Perl's `IPC::Open3`, the
    /// call imapsync 2.314 makes for `--oauthrefreshcmd`, with spaces,
    /// parentheses, an apostrophe and `&` in every path (Perl sees the ANSI code page, so the paths stay ASCII). CI sets
    /// `MAILSWIFTSYNC_REQUIRE_STRAWBERRY_PERL` so a missing Perl fails.
    #[cfg(windows)]
    #[test]
    fn windows_refresh_command_reaches_the_helper_through_perl_open3() {
        use std::process::Command;
        let required = std::env::var_os("MAILSWIFTSYNC_REQUIRE_STRAWBERRY_PERL").is_some();
        let perl_bin = std::env::var_os("MAILSWIFTSYNC_STRAWBERRY_PERL_BIN")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Strawberry\perl\bin"));
        if !perl_bin.join("perl.exe").is_file() {
            assert!(!required, "Strawberry Perl is required for this check");
            eprintln!("skipping: Strawberry Perl not found");
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "mailswiftsync-refresh-cmd-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let spaced = root.join("Ana O'Brien (Work) & Co");
        std::fs::create_dir_all(&spaced).unwrap();
        // A junction puts perl.exe itself under the awkward path while its
        // DLLs still load from the same directory.
        let junction = spaced.join("perl bin");
        let status = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&junction)
            .arg(&perl_bin)
            .status()
            .unwrap();
        assert!(status.success());
        let script = spaced.join("echo args.pl");
        std::fs::write(
            &script,
            "binmode STDOUT, ':raw'; print join(qq(\\n), @ARGV), qq(\\n);\n",
        )
        .unwrap();
        let config = spaced.join("oauth-refresh-1.json");
        let token = spaced.join("source.secret");
        let executable = junction.join("perl.exe");
        let args = [
            executable.to_str().unwrap(),
            script.to_str().unwrap(),
            "oauth-access-token",
            config.to_str().unwrap(),
            token.to_str().unwrap(),
            "--persist-keyring-id",
            "mailswiftsync-oauth-ms365",
        ];
        let line = oauth_refresh_command_line(true, &args).unwrap();
        let output = Command::new(perl_bin.join("perl.exe"))
            .args([
                "-MIPC::Open3",
                "-e",
                "my $c = shift; my ($w, $r, $e); my $pid = IPC::Open3::open3($w, $r, $e, $c); \
                 waitpid($pid, 0); binmode $r, ':raw'; print <$r>; exit($? >> 8);",
            ])
            .arg(&line)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "the helper did not run through Perl"
        );
        let printed = String::from_utf8(output.stdout).unwrap();
        let received: Vec<&str> = printed.lines().collect();
        // Remove the junction itself, never what it points to.
        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(received, args[2..].to_vec());
    }
}
