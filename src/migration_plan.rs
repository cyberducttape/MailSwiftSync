mod credential_identity;
pub(crate) use credential_identity::forget_oauth_identity;
mod profile;
pub(crate) use profile::DestinationMutationPolicy;
mod engine_command;
mod fingerprint;
pub(crate) mod folder_roles;
mod keyring_credentials;
mod saved_profile;
mod validation;
pub(crate) use engine_command::*;
pub(crate) use keyring_credentials::*;
pub(crate) use saved_profile::*;
#[cfg(test)]
use validation::validate_certificate_pin;

use crate::atomic_artifact::write_private_atomic;
use crate::command::remove_placeholder_options;
use crate::imap_probe::{command_endpoint_parts, command_port};
use crate::{
    DOVECOT_SYNC_LOCK_WAIT_SECONDS, core, create_secret_directory,
    credentials::{self, SecretString},
    endpoint, engine,
    plan_identity::{
        configured_file_content_identity, executable_content_identity, snapshot_sha256,
    },
    write_secret_file,
};
use keyring::Entry;
pub(crate) use profile::{
    DovecotMigrationStrategy, FolderMappingRule, MAX_BATCH_CONCURRENCY,
    MAX_BATCH_PROCESS_STARTS_PER_SECOND, Profile, RunPlanSnapshot, RunProfileSnapshot,
    auth_method_is_oauth, completeness, default_auth_method, default_destination_tls,
    default_doveadm_path, default_migration_timeout_hours, default_source_tls,
    effective_batch_concurrency, effective_batch_concurrency_for_limits,
    effective_batch_process_starts_per_second, effective_batch_verification_workers,
};
use sha2::{Digest, Sha256};
use std::{
    io::{Error, ErrorKind, Read},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};
use zeroize::Zeroizing;

#[derive(Clone)]
pub(crate) struct Form {
    pub(crate) profile: Profile,
    pub(crate) source_password: SecretString,
    pub(crate) destination_password: SecretString,
    pub(crate) dry_run: bool,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            profile: Profile {
                name: "New migration".into(),
                imapsync_path: "imapsync".into(),
                source_tls: default_source_tls(),
                source_auth: default_auth_method(),
                destination_tls: default_destination_tls(),
                destination_auth: default_auth_method(),
                doveadm_path: default_doveadm_path(),
                migration_timeout_hours: default_migration_timeout_hours(),
                automap: false,
                sync_internaldates: true,
                ..Default::default()
            },
            source_password: SecretString::default(),
            destination_password: SecretString::default(),
            dry_run: true,
        }
    }
}

impl Form {
    pub(crate) const KEYRING_SERVICE: &'static str = "com.mailswiftsync.mailbox";
    /// Deliberately a distinct keyring service from `KEYRING_SERVICE`, even
    /// though an operator may reuse the same ID string for both entries: a
    /// refresh configuration carries a client secret and refresh token, not
    /// an access token, and must never be returned by a plain password load.
    pub(crate) const OAUTH_REFRESH_KEYRING_SERVICE: &'static str =
        "com.mailswiftsync.oauth-refresh";

    /// Clone the non-secret migration defaults for a bulk row.
    ///
    /// Imported rows must provide their own credentials (or credential IDs),
    /// so copying the base form's secret fields only creates unnecessary
    /// transient secret material.
    pub(crate) fn clone_without_credentials(&self) -> Self {
        Self {
            profile: self.profile.clone(),
            source_password: SecretString::default(),
            destination_password: SecretString::default(),
            dry_run: self.dry_run,
        }
    }

    /// Canonical provider of one endpoint, whose documented error signatures
    /// classify the failures that endpoint reports.
    pub(crate) fn endpoint_provider(&self, side: crate::imap_probe::MailSide) -> &'static str {
        let host = match side {
            crate::imap_probe::MailSide::Source => &self.profile.source_host,
            crate::imap_probe::MailSide::Destination => &self.profile.destination_host,
        };
        crate::core::provider_intelligence::canonical_provider(host)
    }

    /// Source and destination providers, in that order.
    pub(crate) fn endpoint_providers(&self) -> (&'static str, &'static str) {
        (
            self.endpoint_provider(crate::imap_probe::MailSide::Source),
            self.endpoint_provider(crate::imap_probe::MailSide::Destination),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::saved_profile::{
        acquire_profile_lock_for, ensure_profile_revision_matches, read_profile_file,
        replace_profile_preserving_unreadable, saved_profile_revision,
    };
    use super::{
        DovecotConfigDialect, Form, MAX_PROFILE_BYTES, OAuthRefreshOutcome, PROFILE_FORMAT,
        PROFILE_FORMAT_VERSION, Profile, SavedProfile, decode_report_run_snapshot,
        decode_saved_profile, dovecot_config_dialect, persist_rotated_refresh_config_with_retry,
        validate_certificate_pin,
    };
    use crate::SecretString;
    use crate::oauth_refresh::OAuthRefreshConfig;
    use std::path::Path;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn unreadable_profile_repair_preserves_a_private_copy_before_replacement() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-profile-repair-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("profile.toml");
        let old_contents = b"broken = [";
        std::fs::write(&path, old_contents).unwrap();

        let expected = saved_profile_revision(
            Some(path.clone()),
            Some(std::str::from_utf8(old_contents).unwrap()),
        );
        let backup = replace_profile_preserving_unreadable(
            &path,
            &path,
            "format = 'repaired'\n",
            expected.sha256.as_deref(),
        )
        .unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), old_contents);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "format = 'repaired'\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&backup).unwrap().permissions().mode() & 0o077,
                0
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn failed_profile_repair_keeps_original_and_private_backup() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-profile-repair-failure-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let source = directory.join("old-profile.toml");
        std::fs::write(&source, b"broken = [").unwrap();
        let target = directory.join("profile.toml");
        std::fs::create_dir(&target).unwrap();

        let error = replace_profile_preserving_unreadable(&target, &source, "new profile", None)
            .unwrap_err();
        assert!(error.contains("private backup"), "{error}");
        assert_eq!(std::fs::read(&source).unwrap(), b"broken = [");
        assert_eq!(
            std::fs::read_dir(&directory)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry
                    .file_name()
                    .to_string_lossy()
                    .contains("repair-backup"))
                .count(),
            1
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn profile_reader_rejects_fifo_without_waiting_for_a_writer() {
        use std::{
            ffi::CString,
            os::unix::ffi::OsStrExt,
            time::{Duration, Instant},
        };

        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-profile-fifo-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("profile.toml");
        let encoded_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is a NUL-terminated string and the directory is a
        // private test fixture; mkfifo does not retain the pointer.
        assert_eq!(unsafe { libc::mkfifo(encoded_path.as_ptr(), 0o600) }, 0);

        let started = Instant::now();
        let error = read_profile_file(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(started.elapsed() < Duration::from_secs(1));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn profile_reader_rejects_symlinks_instead_of_following_them() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-profile-symlink-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let target = directory.join("target.toml");
        let link = directory.join("profile.toml");
        std::fs::write(&target, "name = 'private'\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert_eq!(
            read_profile_file(&link).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn repair_revision_conflict_preserves_the_other_process_profile() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-profile-revision-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("profile.toml");
        let malformed = "broken = [";
        std::fs::write(&path, malformed).unwrap();
        let expected = saved_profile_revision(Some(path.clone()), Some(malformed));
        let new_profile = "format = 'repaired-by-another-process'\n";

        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let (conflict_tx, conflict_rx) = std::sync::mpsc::channel();
        let reader_path = path.clone();
        let reader = std::thread::spawn(move || {
            resume_rx.recv().unwrap();
            let _lock = acquire_profile_lock_for(&reader_path).unwrap();
            let current_text = read_profile_file(&reader_path).unwrap();
            let current = saved_profile_revision(Some(reader_path), Some(&current_text));
            conflict_tx
                .send(ensure_profile_revision_matches(&expected, &current).is_err())
                .unwrap();
        });

        let _writer_lock = acquire_profile_lock_for(&path).unwrap();
        crate::atomic_artifact::write_private_atomic(&path, new_profile).unwrap();
        drop(_writer_lock);
        resume_tx.send(()).unwrap();
        assert!(conflict_rx.recv().unwrap());
        reader.join().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), new_profile);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn dovecot_mail_location_syntax_tracks_supported_major_minor_versions() {
        assert_eq!(
            dovecot_config_dialect("2.3.19.1 (9b53102964)").unwrap(),
            DovecotConfigDialect::Legacy23
        );
        assert_eq!(
            dovecot_config_dialect("2.4.0 (abc123)").unwrap(),
            DovecotConfigDialect::Modern24
        );
        assert!(dovecot_config_dialect("not-a-version").is_err());
        assert!(dovecot_config_dialect("2.5.0").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn dovecot_config_dialect_is_probed_from_the_selected_doveadm() {
        use super::detect_dovecot_config_dialect;
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!(
            "mailswiftsync-doveadm-version-{}-{}.sh",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, "#!/bin/sh\nprintf '2.3.19.1 (fixture)\\n'\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            detect_dovecot_config_dialect(&path.to_string_lossy()).unwrap(),
            DovecotConfigDialect::Legacy23
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn dovecot_source_commands_use_the_matching_mail_location_dialect() {
        let mut form = Form::default();
        form.profile.engine = crate::core::Engine::Dovecot;
        form.dry_run = true;
        for (dialect, expected, unexpected) in [
            (
                DovecotConfigDialect::Legacy23,
                "mail_location=imapc:",
                "mail_driver=imapc",
            ),
            (
                DovecotConfigDialect::Modern24,
                "mail_driver=imapc",
                "mail_location=imapc:",
            ),
        ] {
            let (_, args) = form
                .command_with_checkpoint_and_mode_and_config(true, None, true, None, dialect)
                .unwrap();
            assert!(args.iter().any(|argument| argument == expected));
            assert!(!args.iter().any(|argument| argument == unexpected));
            let verification = form.dovecot_verification_commands_with_config(true, None, dialect);
            assert!(
                verification[0]
                    .1
                    .iter()
                    .any(|argument| argument == expected)
            );
            assert!(
                !verification[0]
                    .1
                    .iter()
                    .any(|argument| argument == unexpected)
            );
            assert!(verification.iter().all(|(_, arguments)| {
                arguments
                    .iter()
                    .any(|argument| argument == "messages vsize uidvalidity")
            }));
        }
    }

    #[test]
    fn legacy_remote_dovecot_profiles_fail_closed() {
        let result = decode_saved_profile(
            Path::new("profile.toml"),
            "dovecot_execution = \"ssh\"\ndovecot_ssh_user = \"migration\"\n",
        );
        let error = match result {
            Ok(_) => panic!("legacy remote profile should be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("unsupported remote Dovecot execution"));

        let result = decode_saved_profile(
            Path::new("profile.toml"),
            "dovecot_execution = \"automatic\"\ndestination_host = \"mail.example\"\n",
        );
        assert!(result.is_err());
    }

    #[test]
    fn saved_profile_envelope_round_trips_and_rejects_unknown_versions() {
        let profile = Profile::default();
        let encoded = toml::to_string_pretty(&SavedProfile {
            format: PROFILE_FORMAT,
            format_version: PROFILE_FORMAT_VERSION,
            profile: &profile,
        })
        .unwrap();
        assert!(encoded.contains("format = \"mailswiftsync-profile\""));
        assert!(encoded.contains("format_version = 1"));
        let decoded = decode_saved_profile(Path::new("profile.toml"), &encoded).unwrap();
        assert_eq!(decoded.name, profile.name);

        let error = match decode_saved_profile(
            Path::new("profile.toml"),
            "format = \"mailswiftsync-profile\"\nformat_version = 2\n\n[profile]\nname = \"future\"\n",
        ) {
            Ok(_) => panic!("future profile version should be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("unsupported format version 2"));

        let error = match decode_saved_profile(
            Path::new("profile.toml"),
            "format = \"other-profile\"\nformat_version = 1\n\n[profile]\n",
        ) {
            Ok(_) => panic!("unknown profile format should be rejected"),
            Err(error) => error,
        };
        assert!(error.contains("unknown or invalid format identifier"));
    }

    #[test]
    fn bare_legacy_saved_profile_remains_readable() {
        let profile = Profile {
            name: "legacy".into(),
            ..Default::default()
        };
        let legacy_toml = toml::to_string_pretty(&profile).unwrap();
        let decoded = decode_saved_profile(Path::new("profile.toml"), &legacy_toml).unwrap();
        assert_eq!(decoded.name, "legacy");
    }

    #[test]
    fn report_snapshot_decode_allows_empty_legacy_snapshots() {
        assert!(decode_report_run_snapshot("  \n").unwrap().is_none());
        match decode_report_run_snapshot("not a run snapshot") {
            Ok(_) => panic!("malformed report snapshot was accepted"),
            Err(error) => assert!(error.contains("plan snapshot is corrupt")),
        }
        let oversized = "x".repeat(MAX_PROFILE_BYTES as usize + 1);
        let error = decode_report_run_snapshot(&oversized)
            .err()
            .expect("oversized report snapshot must be rejected");
        assert!(error.contains("exceeds"));
    }

    /// Run snapshots record the destination mutation policy; snapshots
    /// written before the field existed still report the derived policy.
    #[test]
    fn run_snapshots_record_and_derive_the_destination_policy() {
        let mut form = Form::default();
        form.profile.engine = crate::core::Engine::Dovecot;
        form.profile.dovecot_strategy =
            crate::migration_plan::DovecotMigrationStrategy::InitialMirror;
        let snapshot = form.plan_snapshot();
        assert!(
            snapshot
                .contains("destination_mutation_policy = \"mirror_may_remove_destination_state\""),
            "{snapshot}"
        );
        let legacy = snapshot
            .lines()
            .filter(|line| {
                !line.starts_with("destination_mutation_policy")
                    && !line.starts_with("source_rate_tenant")
                    && !line.starts_with("destination_rate_tenant")
            })
            .collect::<Vec<_>>()
            .join("\n");
        let decoded = decode_report_run_snapshot(&legacy).unwrap().unwrap();
        assert!(decoded.profile.source_rate_tenant.is_empty());
        assert!(decoded.profile.destination_rate_tenant.is_empty());
        assert_eq!(
            decoded.profile.destination_mutation_policy(),
            "mirror_may_remove_destination_state"
        );
    }

    #[test]
    fn certificate_pins_require_sha256_hex() {
        assert!(validate_certificate_pin(&"ab".repeat(32), "source").is_ok());
        assert!(validate_certificate_pin(&"AB".repeat(32), "source").is_ok());
        assert!(validate_certificate_pin("", "source").is_ok());
        assert!(validate_certificate_pin("not-a-pin", "source").is_err());
        assert!(validate_certificate_pin(&"g".repeat(64), "source").is_err());
    }

    #[test]
    fn certificate_pins_fail_closed_when_transfer_engine_cannot_enforce_them() {
        for engine in [crate::core::Engine::ImapSync, crate::core::Engine::Dovecot] {
            let mut form = Form::default();
            form.profile.engine = engine;
            form.profile.source_host = "imap.source.example".into();
            form.profile.source_user = "user@source.example".into();
            form.profile.destination_host = "imap.destination.example".into();
            form.profile.destination_user = "user@destination.example".into();
            form.profile.source_certificate_pin_sha256 = "ab".repeat(32);
            let error = form.validate_internal(false).unwrap_err();
            assert!(error.contains("Certificate pin"), "{error}");
            assert!(
                error.contains("cannot currently be enforced")
                    || error.contains("not currently supported"),
                "{error}"
            );
        }
    }

    #[test]
    fn credential_free_form_clone_preserves_plan_defaults() {
        let base = Form {
            source_password: "source-secret".into(),
            destination_password: "destination-secret".into(),
            dry_run: false,
            ..Form::default()
        };

        let clone = base.clone_without_credentials();

        assert_eq!(clone.profile.name, base.profile.name);
        assert_eq!(clone.profile.source_tls, base.profile.source_tls);
        assert_eq!(clone.profile.destination_tls, base.profile.destination_tls);
        assert!(!clone.dry_run);
        assert!(clone.source_password.is_empty());
        assert!(clone.destination_password.is_empty());
    }

    #[test]
    fn profile_rust_default_matches_serde_runtime_defaults() {
        let profile = crate::migration_plan::profile::Profile::default();
        assert_eq!(profile.batch_concurrency, 2);
        assert!(!profile.automap);
        assert!(profile.sync_internaldates);
        assert_eq!(profile.source_tls, "imaps");
        assert_eq!(profile.destination_tls, "imaps");
        assert_eq!(profile.source_auth, "password");
        assert_eq!(profile.destination_auth, "password");
    }

    #[test]
    fn rate_tenant_scope_is_bounded_and_bound_to_plan_fingerprint() {
        let mut form = Form::default();
        form.profile.source_host = "imap.source.example".into();
        form.profile.source_user = "user@source.example".into();
        form.profile.destination_host = "imap.destination.example".into();
        form.profile.destination_user = "user@destination.example".into();
        assert!(form.validate_internal(false).is_ok());
        let original = form.plan_fingerprint();
        form.profile.source_rate_tenant = "source-tenant-guid".into();
        assert_ne!(original, form.plan_fingerprint());
        assert!(form.validate_internal(false).is_ok());

        form.profile.source_rate_tenant = "x".repeat(257);
        assert!(
            form.validate_internal(false)
                .unwrap_err()
                .contains("Source provider tenant scope")
        );
        form.profile.source_rate_tenant = " ".repeat(257);
        assert!(
            form.validate_internal(false)
                .unwrap_err()
                .contains("Source provider tenant scope")
        );
        form.profile.source_rate_tenant = "tenant\nforged".into();
        assert!(
            form.validate_internal(false)
                .unwrap_err()
                .contains("Source provider tenant scope")
        );
    }

    #[test]
    fn migration_plan_rejects_same_source_and_destination_mailbox_at_same_endpoint() {
        let mut form = Form::default();
        form.profile.source_host = "IMAP.Example.test.".into();
        form.profile.source_port = "19143".into();
        form.profile.source_user = "User@example.test".into();
        form.profile.destination_host = "imap.example.test".into();
        form.profile.destination_port = "19143".into();
        form.profile.destination_user = "user@example.test".into();

        let error = form.validate_internal(false).unwrap_err();
        assert!(error.contains("same IMAP mailbox"), "{error}");
        assert!(error.contains("same normalized host and port"), "{error}");
    }

    #[test]
    fn migration_plan_rejects_ipv4_and_its_mapped_ipv6_alias_as_self_copy() {
        let mut form = Form::default();
        form.profile.source_host = "192.0.2.10".into();
        form.profile.source_user = "user@example.test".into();
        form.profile.destination_host = "[::ffff:c000:20a]".into();
        form.profile.destination_user = "USER@example.test".into();

        let error = form.validate_internal(false).unwrap_err();
        assert!(error.contains("same IMAP mailbox"), "{error}");
    }

    #[test]
    fn migration_plan_rejects_plain_source_and_starttls_destination_on_same_default_port() {
        let mut form = Form::default();
        form.profile.source_host = "mail.example.test".into();
        form.profile.source_tls = "plain".into();
        form.profile.allow_insecure_source_transport = true;
        form.profile.source_user = "same@example.test".into();
        form.profile.destination_host = "MAIL.example.test.".into();
        form.profile.destination_tls = "starttls".into();
        form.profile.destination_user = "SAME@example.test".into();

        let error = form.validate_internal(false).unwrap_err();
        assert!(error.contains("same IMAP mailbox"), "{error}");
    }

    #[test]
    fn migration_plan_allows_distinct_mailboxes_or_distinct_hosts() {
        let mut form = Form::default();
        form.profile.source_host = "imap.example.test:993".into();
        form.profile.source_user = "source@example.test".into();
        form.profile.destination_host = "imap.example.test:143".into();
        form.profile.destination_user = "destination@example.test".into();
        assert!(form.validate_internal(false).is_ok());

        // Separate IMAP services on one host are a valid source/destination
        // pair (for example, isolated Dovecot instances in the integration
        // lab). Endpoint identity must include the effective port.
        form.profile.destination_user = "source@example.test".into();
        assert!(form.validate_internal(false).is_ok());

        form.profile.destination_host = "other.example.test:143".into();
        assert!(form.validate_internal(false).is_ok());
    }

    #[test]
    fn microsoft_365_imap_rejects_password_authentication() {
        let mut form = Form::default();
        form.profile.source_host = "outlook.office365.com".into();
        form.profile.source_user = "user@example.com".into();
        form.profile.destination_host = "imap.example.com".into();
        form.profile.destination_user = "user@example.com".into();
        form.profile.source_auth = "password".into();
        let error = form.validate_internal(false).unwrap_err();
        assert!(error.contains("requires OAuth 2.0 / Modern Authentication"));
    }

    #[test]
    fn microsoft_365_admission_normalizes_host_port_case_and_trailing_dot() {
        for host in [
            "outlook.office365.com:993",
            "OUTLOOK.OFFICE365.COM.:993",
            "mail.outlook.office365.com:993",
            "exchange.microsoft.com",
            "autodiscover.exchange.microsoft.com:993",
        ] {
            let mut form = Form::default();
            form.profile.source_host = host.into();
            form.profile.source_user = "user@example.com".into();
            form.profile.destination_host = "imap.example.com".into();
            form.profile.destination_user = "user@example.com".into();
            form.profile.source_auth = "password".into();

            let error = form.validate_internal(false).unwrap_err();
            assert!(
                error.contains("requires OAuth 2.0 / Modern Authentication"),
                "expected Microsoft 365 policy rejection for {host:?}, got: {error}"
            );
        }
    }

    #[test]
    fn microsoft_365_admission_does_not_match_deceptive_domain_suffixes() {
        let mut form = Form::default();
        form.profile.source_host = "exchange.microsoft.com.attacker.example".into();
        form.profile.source_user = "user@example.com".into();
        form.profile.destination_host = "imap.example.com".into();
        form.profile.destination_user = "user@example.com".into();
        form.profile.source_auth = "password".into();

        assert!(form.validate_internal(false).is_ok());
    }

    #[test]
    fn microsoft_365_admission_applies_to_destination_with_embedded_port() {
        let mut form = Form::default();
        form.profile.source_host = "imap.example.com".into();
        form.profile.source_user = "user@example.com".into();
        form.profile.destination_host = "outlook.office365.com:993".into();
        form.profile.destination_user = "user@example.com".into();
        form.profile.destination_auth = "password".into();

        let error = form.validate_internal(false).unwrap_err();
        assert!(error.contains("Destination Microsoft 365 IMAP requires OAuth"));
    }

    #[test]
    fn oauth_refresh_is_a_no_op_for_password_authentication() {
        let mut form = Form::default();
        form.profile.source_auth = "password".into();
        form.profile.source_oauth_refresh_credential_id = "some-id".into();
        assert!(matches!(
            form.refresh_oauth_access_token(true).unwrap(),
            OAuthRefreshOutcome::NotConfigured
        ));
    }

    #[test]
    fn oauth_refresh_is_a_no_op_without_a_configured_refresh_credential_id() {
        let mut form = Form::default();
        form.profile.source_auth = "oauth2".into();
        form.profile.source_oauth_refresh_credential_id = "   ".into();
        assert!(matches!(
            form.refresh_oauth_access_token(true).unwrap(),
            OAuthRefreshOutcome::NotConfigured
        ));
    }

    #[test]
    fn rotated_refresh_persistence_retries_an_injected_first_keyring_failure() {
        let config = OAuthRefreshConfig {
            token_endpoint: "https://oauth.example.test/token".into(),
            client_id: "client".into(),
            client_secret: SecretString::default(),
            refresh_token: SecretString::from("rotated-refresh-token"),
        };
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&attempts);
        persist_rotated_refresh_config_with_retry(&config, |_config| {
            let attempt = observed.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                Err("injected keyring write failure".into())
            } else {
                Ok(())
            }
        })
        .expect("a transient keyring failure should be retried");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn rotated_refresh_persistence_stops_after_bounded_keyring_failures() {
        let config = OAuthRefreshConfig {
            token_endpoint: "https://oauth.example.test/token".into(),
            client_id: "client".into(),
            client_secret: SecretString::default(),
            refresh_token: SecretString::from("rotated-refresh-token"),
        };
        let attempts = AtomicUsize::new(0);
        let error = persist_rotated_refresh_config_with_retry(&config, |_config| {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err("persistent keyring write failure".into())
        })
        .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
        assert!(error.contains("persistent keyring write failure"));
    }
}
