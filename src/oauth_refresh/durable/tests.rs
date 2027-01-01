use super::{
    oauth_refresh_credential_digest, oauth_refresh_file_recovery_path, oauth_refresh_lock_path,
    oauth_refresh_recovery_path, read_pending_oauth_refresh_recovery, with_oauth_refresh_lock_in,
};

#[test]
fn recovery_config_path_is_adjacent_and_requires_a_filename() {
    let config_path = std::path::Path::new("run-config.json");
    assert_eq!(
        oauth_refresh_file_recovery_path(config_path).unwrap(),
        std::path::PathBuf::from("run-config.json.oauth-refresh-recovery")
    );
    assert!(oauth_refresh_file_recovery_path(std::path::Path::new("")).is_err());
}

#[test]
fn refresh_paths_use_the_credential_digest_and_missing_recovery_is_a_noop() {
    let directory = std::path::PathBuf::from("private-oauth-data");
    let credential_id = "mailswiftsync-source-alice@example.org-test";
    let digest = oauth_refresh_credential_digest(credential_id);
    assert_eq!(
        oauth_refresh_lock_path(&directory, credential_id),
        directory.join(format!("{digest}.lock"))
    );
    assert_eq!(
        oauth_refresh_recovery_path(&directory, credential_id),
        directory.join(format!("{digest}.json"))
    );

    let missing_recovery = std::env::temp_dir()
        .join(format!("mss-oauth-recovery-{}", uuid::Uuid::new_v4()))
        .join("missing.json");
    assert!(
        read_pending_oauth_refresh_recovery(&missing_recovery)
            .unwrap()
            .is_none()
    );
}

#[test]
fn malformed_recovery_metadata_fails_closed_before_restoring_a_token() {
    let directory = std::env::temp_dir().join(format!(
        "mss-oauth-recovery-validation-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir(&directory).unwrap();
    crate::credentials::restrict_directory_permissions(&directory).unwrap();
    let rotated = crate::oauth_refresh::OAuthRefreshConfig {
        token_endpoint: "https://oauth.example.test/token".into(),
        client_id: "client".into(),
        client_secret: crate::credentials::SecretString::from("client-secret"),
        refresh_token: crate::credentials::SecretString::from("rotated-refresh-token"),
    };
    let rotated = crate::oauth_refresh::encode_refresh_config(&rotated);

    for (name, format_version, keyed_fingerprint) in [
        ("missing-hmac.json", 2, None),
        ("unknown-version.json", 3, Some("fingerprint")),
    ] {
        let path = directory.join(name);
        let record = serde_json::json!({
            "format_version": format_version,
            "previous_config_hmac_sha256": keyed_fingerprint,
            "rotated_config": rotated.as_str(),
        });
        crate::atomic_artifact::write_private_atomic(
            &path,
            &serde_json::to_string(&record).unwrap(),
        )
        .unwrap();
        let error = match read_pending_oauth_refresh_recovery(&path) {
            Ok(_) => panic!("malformed recovery metadata was accepted"),
            Err(error) => error,
        };
        if format_version == 2 {
            assert!(
                error.contains("missing its keyed config fingerprint"),
                "{error}"
            );
        } else {
            assert!(error.contains("unsupported version"), "{error}");
        }
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn credential_storage_and_cleanup_share_one_serialized_lock() {
    use std::sync::mpsc;

    let directory =
        std::env::temp_dir().join(format!("mss-oauth-lifecycle-lock-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    crate::credentials::restrict_directory_permissions(&directory).unwrap();
    let credential_id = format!("mailswiftsync-source-lock-{}", uuid::Uuid::new_v4());
    let (first_entered_tx, first_entered_rx) = mpsc::channel();
    let (release_first_tx, release_first_rx) = mpsc::channel();
    let first_directory = directory.clone();
    let first_id = credential_id.clone();
    let first = std::thread::spawn(move || {
        with_oauth_refresh_lock_in(&first_directory, &first_id, || {
            first_entered_tx.send(()).unwrap();
            release_first_rx.recv().unwrap();
            Ok(())
        })
    });
    first_entered_rx.recv().unwrap();

    let (second_attempting_tx, second_attempting_rx) = mpsc::channel();
    let (second_entered_tx, second_entered_rx) = mpsc::channel();
    let second_directory = directory.clone();
    let second_id = credential_id.clone();
    let second = std::thread::spawn(move || {
        second_attempting_tx.send(()).unwrap();
        with_oauth_refresh_lock_in(&second_directory, &second_id, || {
            second_entered_tx.send(()).unwrap();
            Ok(())
        })
    });
    second_attempting_rx.recv().unwrap();
    assert!(
        second_entered_rx
            .recv_timeout(std::time::Duration::from_millis(40))
            .is_err()
    );
    release_first_tx.send(()).unwrap();
    first.join().unwrap().unwrap();
    second_entered_rx
        .recv_timeout(std::time::Duration::from_secs(1))
        .unwrap();
    second.join().unwrap().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}
