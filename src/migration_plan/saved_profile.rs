//! The versioned saved-profile file format and report plan snapshots.

use super::*;

pub(super) const MAX_PROFILE_BYTES: u64 = 1024 * 1024;

pub(super) const PROFILE_FORMAT: &str = "mailswiftsync-profile";

pub(super) const PROFILE_FORMAT_VERSION: i64 = 1;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SavedProfileRevision {
    pub(crate) path: Option<PathBuf>,
    pub(crate) sha256: Option<String>,
}

#[derive(Debug)]
pub(crate) struct SavedProfileLoadError {
    pub(crate) message: String,
    pub(crate) revision: Option<SavedProfileRevision>,
}

impl std::fmt::Display for SavedProfileLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

pub(super) fn saved_profile_revision(
    path: Option<PathBuf>,
    contents: Option<&[u8]>,
) -> SavedProfileRevision {
    SavedProfileRevision {
        path,
        sha256: contents
            .map(|contents| crate::oauth_refresh::durable::digest_hex(&Sha256::digest(contents))),
    }
}

fn load_error(
    message: impl Into<String>,
    revision: Option<SavedProfileRevision>,
) -> SavedProfileLoadError {
    SavedProfileLoadError {
        message: message.into(),
        revision,
    }
}

pub(crate) fn acquire_saved_profile_lock() -> Result<crate::process::InstanceLock, String> {
    let path = Form::path()?;
    acquire_profile_lock_for(&path)
}

pub(super) fn acquire_profile_lock_for(
    path: &Path,
) -> Result<crate::process::InstanceLock, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Saved profile path has no parent directory.".to_owned())?;
    credentials::ensure_private_directory(parent).map_err(|error| error.to_string())?;
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    crate::process::acquire_named_lock_with_timeout(
        Path::new(&lock_path),
        "another MailSwiftSync process is updating the saved profile; retry when it finishes",
        Duration::from_secs(35),
    )
}

pub(super) fn ensure_profile_revision_matches(
    expected: &SavedProfileRevision,
    current: &SavedProfileRevision,
) -> Result<(), String> {
    if expected == current {
        Ok(())
    } else {
        Err(
            "the saved profile changed in another process; reload it and review your changes before saving"
                .into(),
        )
    }
}

#[derive(serde::Serialize)]
pub(super) struct SavedProfile<'a> {
    pub(super) format: &'static str,
    pub(super) format_version: i64,
    pub(super) profile: &'a Profile,
}

pub(super) fn read_profile_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let path_metadata = std::fs::symlink_metadata(path)?;
    if path_metadata.file_type().is_symlink() || !path_metadata.is_file() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "saved profile is not a regular file (symlinks and special files are unsupported)",
        ));
    }
    let mut file = open_profile_file(path)?;
    let opened_metadata = file.metadata()?;
    if !opened_metadata.is_file() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "saved profile is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if path_metadata.dev() != opened_metadata.dev()
            || path_metadata.ino() != opened_metadata.ino()
        {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "saved profile changed while it was opened",
            ));
        }
    }
    #[cfg(windows)]
    {
        if crate::windows_private::path_identity(path)?
            != crate::windows_private::handle_identity(&file)?
        {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "saved profile changed while it was opened",
            ));
        }
    }
    if opened_metadata.len() > MAX_PROFILE_BYTES {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("profile exceeds the {MAX_PROFILE_BYTES}-byte limit"),
        ));
    }
    let mut contents = Vec::new();
    file.by_ref()
        .take(MAX_PROFILE_BYTES + 1)
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > MAX_PROFILE_BYTES {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("profile exceeds the {MAX_PROFILE_BYTES}-byte limit"),
        ));
    }
    Ok(contents)
}

fn open_profile_file(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
    }
    #[cfg(windows)]
    {
        return crate::windows_private::open_no_follow(
            path,
            false,
            windows_sys::Win32::Foundation::GENERIC_READ,
        );
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::OpenOptions::new().read(true).open(path)
    }
}

pub(crate) fn decode_report_run_snapshot(
    snapshot: &str,
) -> Result<Option<RunPlanSnapshot>, String> {
    if snapshot.trim().is_empty() {
        return Ok(None);
    }
    if snapshot.len() as u64 > MAX_PROFILE_BYTES {
        return Err(format!(
            "The evidence run plan snapshot exceeds the {MAX_PROFILE_BYTES}-byte limit"
        ));
    }
    toml::from_str(snapshot)
        .map(Some)
        .map_err(|error| format!("The evidence run plan snapshot is corrupt: {error}"))
}

impl RunProfileSnapshot {
    /// Rehydrate only the non-secret plan needed by an independent verifier.
    /// Runtime credentials are deliberately supplied separately by the
    /// operator and are never recovered from the immutable run snapshot.
    #[allow(clippy::field_reassign_with_default)]
    pub(crate) fn into_profile(self) -> Profile {
        let mut profile = Profile::default();
        profile.name = self.name;
        profile.source_host = self.source_host;
        profile.source_port = self.source_port;
        profile.source_tls = self.source_tls;
        profile.source_ca_bundle = self.source_ca_bundle;
        profile.source_certificate_pin_sha256 = self.source_certificate_pin_sha256;
        profile.allow_insecure_source_transport = self.allow_insecure_source_transport;
        profile.source_user = self.source_user;
        profile.source_rate_tenant = self.source_rate_tenant;
        profile.source_auth = self.source_auth;
        profile.source_credential_id = self.source_credential_id;
        profile.source_oauth_refresh_credential_id = self.source_oauth_refresh_credential_id;
        profile.destination_host = self.destination_host;
        profile.destination_user = self.destination_user;
        profile.destination_rate_tenant = self.destination_rate_tenant;
        profile.destination_auth = self.destination_auth;
        profile.destination_credential_id = self.destination_credential_id;
        profile.destination_oauth_refresh_credential_id =
            self.destination_oauth_refresh_credential_id;
        profile.destination_port = self.destination_port;
        profile.destination_tls = self.destination_tls;
        profile.destination_ca_bundle = self.destination_ca_bundle;
        profile.destination_certificate_pin_sha256 = self.destination_certificate_pin_sha256;
        profile.imapsync_path = self.imapsync_path;
        profile.engine = self.engine;
        profile.doveadm_path = self.doveadm_path;
        profile.dovecot_config = self.dovecot_config;
        profile.batch_concurrency = self.batch_concurrency;
        profile.batch_retry_count = self.batch_retry_count;
        profile.batch_process_starts_per_second = self.batch_process_starts_per_second;
        profile.max_messages_per_second = self.max_messages_per_second;
        profile.max_bytes_per_second = self.max_bytes_per_second;
        profile.body_hash_verification = self.body_hash_verification;
        profile.body_hash_max_bytes = self.body_hash_max_bytes;
        profile.body_hash_max_total_bytes = self.body_hash_max_total_bytes;
        profile.migration_timeout_hours = self.migration_timeout_hours;
        profile.automap = self.automap;
        profile.folder_mapping_rules = self.folder_mapping_rules;
        profile.addheader = self.addheader;
        profile.justfolders = self.justfolders;
        profile.sync_internaldates = self.sync_internaldates;
        profile.useuid = self.useuid;
        profile.usecache = self.usecache;
        profile.fastio1 = self.fastio1;
        profile.fastio2 = self.fastio2;
        profile.allowsizemismatch = self.allowsizemismatch;
        profile.dovecot_strategy = self.dovecot_strategy;
        profile.delete2 = self.delete2;
        profile
    }
}

pub(super) fn decode_saved_profile(path: &Path, text: &str) -> Result<Profile, String> {
    let raw: toml::Value = toml::from_str(text)
        .map_err(|error| format!("could not decode saved profile {}: {error}", path.display()))?;
    let profile_value = if raw.get("format").is_some() || raw.get("format_version").is_some() {
        let format = raw.get("format").and_then(toml::Value::as_str);
        if format != Some(PROFILE_FORMAT) {
            return Err(format!(
                "saved profile {} has an unknown or invalid format identifier",
                path.display()
            ));
        }
        let version = raw.get("format_version").and_then(toml::Value::as_integer);
        match version {
            Some(PROFILE_FORMAT_VERSION) => raw.get("profile").ok_or_else(|| {
                format!(
                    "saved profile {} is missing its profile table",
                    path.display()
                )
            })?,
            Some(version) => {
                return Err(format!(
                    "saved profile {} uses unsupported format version {version}",
                    path.display()
                ));
            }
            None => {
                return Err(format!(
                    "saved profile {} has a missing or invalid format version",
                    path.display()
                ));
            }
        }
    } else {
        // Version zero is the historical bare-Profile TOML format. Keep this
        // explicit migration path so existing installations remain readable.
        &raw
    };
    let remote_execution = profile_value
        .get("dovecot_execution")
        .and_then(toml::Value::as_str)
        .is_some_and(|value| value.eq_ignore_ascii_case("ssh"));
    let automatic_remote_execution = profile_value
        .get("dovecot_execution")
        .and_then(toml::Value::as_str)
        .is_some_and(|value| {
            value.eq_ignore_ascii_case("automatic")
                && !["localhost", "127.0.0.1", "::1"].contains(
                    &profile_value
                        .get("destination_host")
                        .and_then(toml::Value::as_str)
                        .unwrap_or_default()
                        .trim(),
                )
        });
    let remote_user = profile_value
        .get("dovecot_ssh_user")
        .and_then(toml::Value::as_str)
        .is_some_and(|value| !value.trim().is_empty());
    if remote_execution || automatic_remote_execution || remote_user {
        return Err(format!(
            "saved profile {} requests unsupported remote Dovecot execution; use local doveadm or imapsync",
            path.display()
        ));
    }
    profile_value
        .clone()
        .try_into()
        .map_err(|error| format!("could not decode saved profile {}: {error}", path.display()))
}

impl Form {
    pub(crate) fn path() -> Result<std::path::PathBuf, String> {
        dirs_next::config_dir()
            .map(|directory| directory.join("mailswiftsync/profile.toml"))
            .ok_or_else(|| {
                "Cannot determine a durable configuration directory; repair the OS profile or use an explicit state path.".to_owned()
            })
    }

    pub(crate) fn load() -> Result<Self, String> {
        Self::load_with_revision()
            .map(|(form, _)| form)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn load_with_revision() -> Result<(Self, SavedProfileRevision), SavedProfileLoadError>
    {
        let mut form = Self::default();
        let path = Self::path().map_err(|error| load_error(error, None))?;
        let legacy = path
            .parent()
            .and_then(|parent| parent.parent())
            .map(|directory| directory.join("sourcecraft-imapsync/profile.toml"))
            .ok_or_else(|| {
                load_error("Saved profile path has no configuration directory.", None)
            })?;
        let stored = match read_profile_file(&path) {
            Ok(contents) => Some((path, contents)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match read_profile_file(&legacy) {
                    Ok(contents) => Some((legacy, contents)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    Err(error) => {
                        return Err(load_error(
                            format!("could not read legacy profile: {error}"),
                            Some(saved_profile_revision(Some(legacy), None)),
                        ));
                    }
                }
            }
            Err(error) => {
                return Err(load_error(
                    format!("could not read profile: {error}"),
                    Some(saved_profile_revision(Some(path), None)),
                ));
            }
        };
        if let Some((path, contents)) = stored {
            // Fingerprint the raw bytes before decoding, so a profile with
            // damaged encoding can still be identified and repaired.
            let revision = saved_profile_revision(Some(path.clone()), Some(&contents));
            form.profile = std::str::from_utf8(&contents)
                .map_err(|error| format!("could not read profile: {error}"))
                .and_then(|text| decode_saved_profile(&path, text))
                .map_err(|error| load_error(error, Some(revision.clone())))?;
            Ok((form, revision))
        } else {
            Ok((form, saved_profile_revision(None, None)))
        }
    }

    #[allow(dead_code)]
    pub(crate) fn save(&self) -> Result<(), String> {
        let (_, revision) = Self::load_with_revision().map_err(|error| {
            format!(
                "the saved profile is unreadable; use explicit profile repair before saving: {error}"
            )
        })?;
        self.save_with_revision(&revision).map(|_| ())
    }

    pub(crate) fn save_with_revision(
        &self,
        expected_revision: &SavedProfileRevision,
    ) -> Result<SavedProfileRevision, String> {
        let _profile_lock = acquire_saved_profile_lock()?;
        let (existing, current_revision) = Self::load_with_revision().map_err(|error| {
            format!(
                "the saved profile became unreadable; it was left untouched and needs explicit repair: {error}"
            )
        })?;
        ensure_profile_revision_matches(expected_revision, &current_revision)?;
        // Serialize profile attachment with reviewed cleanup and OAuth token
        // rotation. A cleanup that wins this lock removes the keyring item;
        // in that case a new profile reference must not be written afterward.
        let mut oauth_ids = std::collections::BTreeSet::new();
        for id in [
            self.profile.source_oauth_refresh_credential_id.trim(),
            self.profile.destination_oauth_refresh_credential_id.trim(),
        ] {
            if crate::oauth_authorize::is_generated_refresh_credential_id(id) {
                oauth_ids.insert(id.to_owned());
            }
        }
        let _locks = oauth_ids
            .iter()
            .map(|id| crate::oauth_refresh::durable::acquire_oauth_refresh_lock(id))
            .collect::<Result<Vec<_>, _>>()?;

        if !oauth_ids.is_empty() {
            let previously_attached = [
                existing.profile.source_oauth_refresh_credential_id.trim(),
                existing
                    .profile
                    .destination_oauth_refresh_credential_id
                    .trim(),
            ];
            for id in &oauth_ids {
                if !previously_attached.contains(&id.as_str())
                    && !crate::oauth_authorize::generated_oauth_refresh_credential_exists(id)?
                {
                    return Err(format!(
                        "OAuth credential `{id}` is no longer present in the OS keyring; reconnect the account before saving."
                    ));
                }
            }
        }

        let path = Self::path()?;
        if let Some(parent) = path.parent() {
            credentials::ensure_private_directory(parent).map_err(|e| e.to_string())?;
        }
        let content = toml::to_string_pretty(&SavedProfile {
            format: PROFILE_FORMAT,
            format_version: PROFILE_FORMAT_VERSION,
            profile: &self.profile,
        })
        .map_err(|e| e.to_string())?;
        write_private_atomic(&path, &content).map_err(|e| e.to_string())?;
        Ok(saved_profile_revision(Some(path), Some(content.as_bytes())))
    }

    /// Replace an unreadable saved profile only after preserving the prior
    /// file privately. This is used only after the GUI's explicit repair
    /// confirmation; generated OAuth IDs are all verified because the old
    /// profile cannot establish which credentials were already attached.
    pub(crate) fn replace_unreadable_saved_profile(
        &self,
        expected_revision: &SavedProfileRevision,
    ) -> Result<(PathBuf, SavedProfileRevision), String> {
        let _profile_lock = acquire_saved_profile_lock()?;
        let load_error = match Self::load_with_revision() {
            Ok(_) => {
                return Err(
                    "The saved profile is readable now; restart the app and review it before saving."
                        .into(),
                );
            }
            Err(error) => {
                let Some(current_revision) = error.revision.as_ref() else {
                    return Err(
                        "the unreadable saved profile could not be identified; it was left untouched"
                            .into(),
                    );
                };
                ensure_profile_revision_matches(expected_revision, current_revision).map_err(
                    |_| {
                        "the unreadable saved profile changed in another process; reload it and review the repair before replacing it".to_owned()
                    },
                )?;
                if expected_revision.sha256.is_none() {
                    return Err(format!(
                        "the unreadable profile could not be safely fingerprinted; it was left untouched: {error}"
                    ));
                }
                error
            }
        };
        let path = Self::path()?;
        let source = expected_revision.path.as_ref().ok_or_else(|| {
            format!("The unreadable saved profile could not be located for backup: {load_error}")
        })?;

        let mut oauth_ids = std::collections::BTreeSet::new();
        for id in [
            self.profile.source_oauth_refresh_credential_id.trim(),
            self.profile.destination_oauth_refresh_credential_id.trim(),
        ] {
            if crate::oauth_authorize::is_generated_refresh_credential_id(id) {
                oauth_ids.insert(id.to_owned());
            }
        }
        let _locks = oauth_ids
            .iter()
            .map(|id| crate::oauth_refresh::durable::acquire_oauth_refresh_lock(id))
            .collect::<Result<Vec<_>, _>>()?;
        for id in &oauth_ids {
            if !crate::oauth_authorize::generated_oauth_refresh_credential_exists(id)? {
                return Err(format!(
                    "OAuth credential `{id}` is no longer present in the OS keyring; reconnect the account before repairing the profile."
                ));
            }
        }

        let parent = path
            .parent()
            .ok_or_else(|| "Saved profile path has no parent directory.".to_owned())?;
        credentials::ensure_private_directory(parent).map_err(|error| error.to_string())?;
        let content = toml::to_string_pretty(&SavedProfile {
            format: PROFILE_FORMAT,
            format_version: PROFILE_FORMAT_VERSION,
            profile: &self.profile,
        })
        .map_err(|error| error.to_string())?;
        let backup = replace_profile_preserving_unreadable(
            &path,
            source,
            &content,
            expected_revision.sha256.as_deref(),
        )?;
        Ok((
            backup,
            saved_profile_revision(Some(path), Some(content.as_bytes())),
        ))
    }
}

pub(super) fn replace_profile_preserving_unreadable(
    target: &Path,
    source: &Path,
    content: &str,
    expected_source_sha256: Option<&str>,
) -> Result<PathBuf, String> {
    let parent = target
        .parent()
        .ok_or_else(|| "Saved profile path has no parent directory.".to_owned())?;
    credentials::ensure_private_directory(parent).map_err(|error| error.to_string())?;
    let (backup, backup_sha256) = preserve_unreadable_profile(source, parent)?;
    if expected_source_sha256.is_some_and(|expected| expected != backup_sha256) {
        return Err(format!(
            "the unreadable profile changed while its backup was being created; the private backup is at {} and no replacement was written",
            backup.display()
        ));
    }
    write_private_atomic(target, content).map_err(|error| {
        format!(
            "could not write the repaired profile; the unreadable original remains at {} and its private backup is at {}: {error}",
            source.display(),
            backup.display()
        )
    })?;
    Ok(backup)
}

fn preserve_unreadable_profile(
    source: &Path,
    backup_directory: &Path,
) -> Result<(PathBuf, String), String> {
    let source_file = open_profile_file(source)
        .map_err(|error| format!("could not safely open the unreadable profile: {error}"))?;
    let metadata = source_file
        .metadata()
        .map_err(|error| format!("could not inspect the unreadable profile: {error}"))?;
    if metadata.len() > MAX_PROFILE_BYTES {
        return Err(format!(
            "the unreadable profile exceeds the {MAX_PROFILE_BYTES}-byte backup limit; it was left untouched"
        ));
    }
    let mut source_file = source_file.take(MAX_PROFILE_BYTES.saturating_add(1));
    let mut contents = Vec::with_capacity(metadata.len() as usize);
    source_file
        .read_to_end(&mut contents)
        .map_err(|error| format!("could not read the unreadable profile for backup: {error}"))?;
    if contents.len() as u64 > MAX_PROFILE_BYTES {
        return Err(format!(
            "the unreadable profile grew beyond the {MAX_PROFILE_BYTES}-byte backup limit; it was left untouched"
        ));
    }
    let backup_sha256 = crate::oauth_refresh::durable::digest_hex(&Sha256::digest(&contents));
    let backup = backup_directory.join(format!(
        "profile.toml.repair-backup-{}.toml",
        uuid::Uuid::new_v4()
    ));
    crate::atomic_artifact::write_private_atomic_with(&backup, |destination| {
        destination.write_all(&contents)
    })
    .map_err(|error| format!("could not preserve the unreadable profile privately: {error}"))?;
    Ok((backup, backup_sha256))
}
