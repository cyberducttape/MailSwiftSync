//! Account identity: credentials, OAuth sign-in state, discovery results and
//! test outcomes belong to one account and never carry over to another.

use super::account::CredentialState;
use super::app_state::{AccountCheck, OAuthAuthorizationResult};
use crate::App;
use crate::provider::ProviderPreset;

struct TestApp {
    app: App,
    directory: std::path::PathBuf,
}

impl TestApp {
    fn new() -> Self {
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join(format!("mailswiftsync-identity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let app = App::from_state_path(Some(&directory.join("state.db")));
        Self { app, directory }
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn oauth_result(app: &App, source: bool, stored: bool, verified: bool) -> OAuthAuthorizationResult {
    OAuthAuthorizationResult {
        request_id: uuid::Uuid::new_v4().to_string(),
        source,
        marker: app.current_oauth_marker(source),
        provider: app.oauth_authorization_provider.clone(),
        tenant: app.oauth_authorization_tenant.clone(),
        mailbox: String::new(),
        checked_at: String::new(),
        stored,
        refresh_tested: verified,
        imap_authenticated: verified,
        cancelled: false,
        detail: None,
        pending_config: None,
        stored_credential_id: None,
    }
}

#[test]
fn opening_both_browser_panels_does_not_make_either_account_look_saved() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    for source in [true, false] {
        app.set_account_auth(source, "oauth2");
        app.open_card_oauth_connect(source, "google", "person@example.test");
    }
    assert!(
        app.form
            .profile
            .source_oauth_refresh_credential_id
            .is_empty()
    );
    assert!(
        app.form
            .profile
            .destination_oauth_refresh_credential_id
            .is_empty()
    );
    for source in [true, false] {
        assert_eq!(
            app.account_credential_state(source),
            CredentialState::NotConfigured
        );
    }
}

#[test]
fn login_hint_follows_the_account_being_connected() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "old.person@gmail.com".into();
    app.form.profile.destination_user = "new.person@gmail.com".into();

    app.open_card_oauth_connect(true, "google", "old.person@gmail.com");
    assert_eq!(app.oauth_authorization_login_hint, "old.person@gmail.com");
    app.oauth_authorization_login_hint = "source-alias@gmail.com".into();

    // The destination card never suggests the source account.
    app.open_card_oauth_connect(false, "google", "new.person@gmail.com");
    assert_eq!(app.oauth_authorization_login_hint, "new.person@gmail.com");

    // A hint edited for this account survives reconnecting it.
    app.oauth_authorization_login_hint = "alias@gmail.com".into();
    app.open_card_oauth_connect(false, "google", "new.person@gmail.com");
    assert_eq!(app.oauth_authorization_login_hint, "alias@gmail.com");

    // A changed user name refills it.
    app.form.profile.destination_user = "renamed@gmail.com".into();
    app.open_card_oauth_connect(false, "google", "renamed@gmail.com");
    assert_eq!(app.oauth_authorization_login_hint, "renamed@gmail.com");

    // The shared panel's side switch does the same.
    app.oauth_authorization_source = true;
    app.sync_oauth_login_hint();
    assert_eq!(app.oauth_authorization_login_hint, "source-alias@gmail.com");
}

#[test]
fn oauth_result_for_another_account_or_tenant_is_not_shown() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.destination_user = "first@contoso.example".into();
    app.form.profile.destination_auth = "oauth2".into();
    app.open_card_oauth_connect(false, "microsoft", "first@contoso.example");
    app.oauth_authorization_tenant = "tenant-a".into();
    app.oauth_authorization_result = Some(oauth_result(app, false, true, true));
    assert!(app.current_oauth_result(false).is_some());

    // Another tenant: the earlier sign-in no longer describes this account.
    app.oauth_authorization_tenant = "tenant-b".into();
    assert!(app.current_oauth_result(false).is_none());
    app.oauth_authorization_tenant = "tenant-a".into();
    assert!(app.current_oauth_result(false).is_some());

    // Another mailbox on the same provider.
    app.form.profile.destination_user = "second@contoso.example".into();
    assert!(app.current_oauth_result(false).is_none());
    app.open_card_oauth_connect(false, "microsoft", "second@contoso.example");
    assert!(app.oauth_authorization_result.is_none());
    // And the other side never sees it.
    assert!(app.current_oauth_result(true).is_none());
}

#[test]
fn stale_cancelled_oauth_completion_changes_nothing() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "before@example.test".into();
    app.form.profile.source_auth = "password".into();
    app.form.source_password = "kept-secret".to_owned().into();
    app.open_card_oauth_connect(true, "google", "before@example.test");
    let mut result = oauth_result(app, true, true, false);
    result.cancelled = true;
    app.oauth_authorization_active_request = Some((
        result.request_id.clone(),
        result.source,
        result.marker.clone(),
    ));
    let prior_status = (app.status.text.clone(), app.status.severity);

    app.form.profile.source_user = "after@example.test".into();
    app.complete_oauth_authorization(result);

    assert!(app.oauth_authorization_result.is_none());
    assert_eq!(app.form.profile.source_auth, "password");
    assert!(!app.form.source_password.is_empty());
    assert_eq!((app.status.text.clone(), app.status.severity), prior_status);
    assert_ne!(
        app.account_credential_state(true),
        CredentialState::Verified
    );
}

#[test]
fn current_incomplete_oauth_completion_is_reported_without_claiming_a_saved_credential() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@example.test".into();
    app.open_card_oauth_connect(true, "google", "person@example.test");
    // Stored, but the token refresh and IMAP sign-in were not confirmed.
    let result = oauth_result(app, true, false, false);
    app.oauth_authorization_active_request = Some((
        result.request_id.clone(),
        result.source,
        result.marker.clone(),
    ));
    app.complete_oauth_authorization(result);
    assert_ne!(app.form.profile.source_auth, "oauth2");
    assert!(app.oauth_authorization_result.is_some());
    assert_eq!(
        app.account_credential_state(true),
        CredentialState::NotConfigured
    );
}

#[test]
fn a_saved_keyring_id_is_not_a_verified_account() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    assert_eq!(
        app.account_credential_state(false),
        CredentialState::NotConfigured
    );
    app.form.profile.destination_user = "person@example.test".into();
    app.form.profile.destination_host = "imap.example.test".into();
    app.form.profile.destination_auth = "oauth2".into();
    app.form.profile.destination_oauth_refresh_credential_id = "saved-refresh".into();
    assert_eq!(
        app.account_credential_state(false),
        CredentialState::CheckingKeyring
    );

    let tested = app.account_identity_key(false);
    app.record_account_check(false, &tested, true);
    assert_eq!(
        app.account_credential_state(false),
        CredentialState::Verified
    );

    // An account test in progress shows as testing.
    let (_sender, receiver) = std::sync::mpsc::channel();
    app.capability_receiver = Some(receiver);
    assert_eq!(
        app.account_credential_state(false),
        CredentialState::Testing
    );
    app.capability_receiver = None;

    // Editing the account retires the verification.
    app.form.profile.destination_user = "other@example.test".into();
    assert_eq!(
        app.account_credential_state(false),
        CredentialState::CheckingKeyring
    );
    // A test of the old identity cannot verify the new one.
    app.record_account_check(false, &tested, true);
    assert_eq!(
        app.account_credential_state(false),
        CredentialState::CheckingKeyring
    );

    let current = app.account_identity_key(false);
    app.account_checks[1] = Some(AccountCheck {
        identity: current,
        verified: false,
    });
    assert_eq!(
        app.account_credential_state(false),
        CredentialState::ReauthenticationRequired
    );
    // A new password is untested again.
    app.form.destination_password = "typed-again".to_owned().into();
    assert_eq!(
        app.account_credential_state(false),
        CredentialState::CheckingKeyring
    );
}

#[test]
fn changing_provider_drops_the_old_accounts_credentials() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.apply_provider_preset(true, ProviderPreset::GoogleWorkspace);
    app.set_account_auth(true, "password");
    app.form.profile.source_user = "person@example.test".into();
    app.form.source_password = "first-secret".to_owned().into();
    app.form.profile.source_credential_id = "saved-login".into();
    let tested = app.account_identity_key(true);
    app.record_account_check(true, &tested, true);

    // Re-selecting the same provider keeps everything.
    app.apply_provider_preset_with_auth(true, ProviderPreset::GoogleWorkspace, Some("password"));
    assert!(!app.form.source_password.is_empty());
    assert_eq!(app.form.profile.source_credential_id, "saved-login");
    assert_eq!(
        app.account_credential_state(true),
        CredentialState::Verified
    );

    // Another provider is another server: nothing carries over.
    app.form.profile.source_auth = "oauth2".into();
    app.form.profile.source_oauth_refresh_credential_id = "saved-refresh".into();
    app.oauth_keyring_draft[0] = Some("draft-refresh".into());
    app.oauth_authorization_result = Some(oauth_result(app, true, true, true));
    app.apply_provider_preset(true, ProviderPreset::Microsoft365);
    assert!(app.form.source_password.is_empty());
    assert!(app.form.profile.source_credential_id.is_empty());
    assert!(
        app.form
            .profile
            .source_oauth_refresh_credential_id
            .is_empty()
    );
    assert!(app.oauth_keyring_draft[0].is_none());
    assert!(app.oauth_authorization_result.is_none());
    assert!(app.account_checks[0].is_none());
    assert_eq!(
        app.account_credential_state(true),
        CredentialState::NotConfigured
    );

    // Switching sign-in method follows the same rule.
    app.form.profile.source_oauth_refresh_credential_id = "saved-refresh".into();
    app.set_account_auth(true, "password");
    assert!(
        app.form
            .profile
            .source_oauth_refresh_credential_id
            .is_empty()
    );
}

#[test]
fn choosing_a_provider_after_entering_a_password_requires_reentry() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    assert!(app.form.profile.destination_host.trim().is_empty());
    app.form.profile.destination_auth = "password".into();
    app.form.destination_password = "typed-first".to_owned().into();
    app.apply_provider_preset(false, ProviderPreset::ICloud);
    assert!(app.form.destination_password.is_empty());
    // A preset that signs in with OAuth also leaves no password credential.
    app.apply_provider_preset(false, ProviderPreset::Microsoft365);
    assert!(app.form.destination_password.is_empty());
}

fn discovered() -> Result<crate::mail_autoconfig::DiscoveredImap, String> {
    Ok(crate::mail_autoconfig::DiscoveredImap {
        host: "mail.first.example".into(),
        port: "993".into(),
        tls: "imaps",
        auth: "password",
        username: None,
        unsupported_auth: Vec::new(),
    })
}

#[test]
fn discovery_result_for_an_edited_address_is_discarded() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@first.example".into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "lookup-1"));
    app.form.profile.source_user = "person@second.example".into();
    app.complete_autoconfig_lookup("lookup-1", true, "first.example", discovered());
    assert!(app.form.profile.source_host.is_empty());
    assert!(app.autoconfig_requests[0].is_none());

    // A changed provider choice also discards it.
    app.form.profile.source_user = "person@first.example".into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "lookup-2"));
    app.source_provider = ProviderPreset::Fastmail;
    app.complete_autoconfig_lookup("lookup-2", true, "first.example", discovered());
    assert!(app.form.profile.source_host.is_empty());

    // A result for the account as it still is applies, to that side only.
    app.form.source_password = "typed-before-discovery".to_owned().into();
    app.form.profile.source_credential_id = "saved-before-discovery".into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "lookup-3"));
    app.complete_autoconfig_lookup("lookup-3", false, "first.example", discovered());
    assert!(app.form.profile.destination_host.is_empty());
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "lookup-4"));
    app.complete_autoconfig_lookup("lookup-4", true, "first.example", discovered());
    // The account has credentials, so the new server waits for review.
    assert!(app.form.profile.source_host.is_empty());
    app.resolve_endpoint_review(true, true);
    assert_eq!(app.form.profile.source_host, "mail.first.example");
    assert!(app.form.source_password.is_empty());
    assert!(app.form.profile.source_credential_id.is_empty());
}

#[test]
fn discovery_result_requires_the_same_request_and_project() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.selected_project_id = Some("project-a".into());
    app.form.profile.source_user = "person@first.example".into();
    app.autoconfig_requests[0] =
        Some(app.autoconfig_identity(true, "first.example", "lookup-current"));

    // A late response from a replaced request cannot clear the newer request.
    app.complete_autoconfig_lookup("lookup-old", true, "first.example", discovered());
    assert!(app.form.profile.source_host.is_empty());
    assert_eq!(
        app.autoconfig_requests[0].as_ref().unwrap().request_id,
        "lookup-current"
    );
    assert!(app.autoconfig_lookup_pending(true));

    // A project switch invalidates the request even when its mailbox fields
    // happen to be identical in both projects.
    app.selected_project_id = Some("project-b".into());
    app.complete_autoconfig_lookup("lookup-current", true, "first.example", discovered());
    assert!(app.form.profile.source_host.is_empty());
    assert!(app.autoconfig_requests[0].is_none());
    assert!(!app.autoconfig_lookup_pending(true));
}

#[test]
fn discovered_username_is_presented_for_confirmation_and_unknown_auth_is_rejected() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "alice@example.org".into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "example.org", "username-1"));
    let mut suggestion = discovered().unwrap();
    suggestion.username = Some("alice".into());
    app.complete_autoconfig_lookup("username-1", true, "example.org", Ok(suggestion));
    assert_eq!(app.form.profile.source_user, "alice@example.org");
    assert_eq!(
        app.autoconfig_username_suggestions[0]
            .as_ref()
            .map(|suggestion| suggestion.suggested_username.as_str()),
        Some("alice")
    );

    app.autoconfig_requests[0] =
        Some(app.autoconfig_identity(true, "example.org", "unsupported-1"));
    let original_host = app.form.profile.source_host.clone();
    let mut unsupported = discovered().unwrap();
    unsupported.auth = "unsupported";
    unsupported.unsupported_auth = vec!["SCRAM-SHA-256".into()];
    app.complete_autoconfig_lookup("unsupported-1", true, "example.org", Ok(unsupported));
    assert_eq!(app.form.profile.source_host, original_host);
}

#[test]
fn username_suggestions_are_independent_and_cleared_with_their_account() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.autoconfig_username_suggestions[0] = Some(crate::ui::app_state::UsernameSuggestion {
        account_generation: app.account_generations[0],
        account_fingerprint: app.autoconfig_account_fingerprint(true),
        project_id: None,
        original_address: "source@example.org".into(),
        suggested_username: "source-login".into(),
    });
    app.autoconfig_username_suggestions[1] = Some(crate::ui::app_state::UsernameSuggestion {
        account_generation: app.account_generations[1],
        account_fingerprint: app.autoconfig_account_fingerprint(false),
        project_id: None,
        original_address: "destination@example.net".into(),
        suggested_username: "destination-login".into(),
    });

    app.forget_account_credentials(true);
    assert!(app.autoconfig_username_suggestions[0].is_none());
    assert_eq!(
        app.autoconfig_username_suggestions[1]
            .as_ref()
            .map(|suggestion| suggestion.suggested_username.as_str()),
        Some("destination-login")
    );
}

#[test]
fn stale_oauth_persistence_does_not_remember_registration_or_attach_credential() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    let result = oauth_result(app, true, false, true);
    app.oauth_authorization_active_request =
        Some(("a-different-request".into(), true, result.marker.clone()));
    let registration = crate::oauth_onboarding::ClientRegistration {
        client_id: "uncommitted-client".into(),
        tenant: String::new(),
    };

    app.complete_oauth_persistence(crate::ui::app_state::OAuthAuthorizationPersisted {
        result,
        credential_id: "fresh-unattached-id".into(),
        cleanup_ledger_path: app.state_path.clone().unwrap(),
        cleanup_if_unattached: false,
        keyring_result: Ok(()),
        registrations: crate::oauth_onboarding::ClientRegistrations {
            google: Some(registration),
            microsoft: None,
        },
    });

    assert!(
        app.form
            .profile
            .source_oauth_refresh_credential_id
            .is_empty()
    );
    assert!(app.oauth_registrations.google.is_none());
}

#[test]
fn each_account_has_its_own_discovery_and_cancel() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@first.example".into();
    app.form.profile.destination_user = "person@second.example".into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "src-1"));
    app.autoconfig_requests[1] = Some(app.autoconfig_identity(false, "second.example", "dst-1"));
    assert!(app.autoconfig_lookup_pending(true));
    assert!(app.autoconfig_lookup_pending(false));

    // Cancelling the source lookup leaves the destination lookup running,
    // and a late source result is ignored.
    app.cancel_autoconfig_lookup(true);
    assert!(!app.autoconfig_lookup_pending(true));
    assert!(app.autoconfig_lookup_pending(false));
    app.complete_autoconfig_lookup("src-1", true, "first.example", discovered());
    assert!(app.form.profile.source_host.is_empty());

    let mut destination = discovered().unwrap();
    destination.host = "mail.second.example".into();
    app.complete_autoconfig_lookup("dst-1", false, "second.example", Ok(destination));
    assert_eq!(app.form.profile.destination_host, "mail.second.example");
    assert!(!app.autoconfig_lookup_pending(false));
}

#[test]
fn discovery_that_clears_a_typed_password_says_to_enter_it_again() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@first.example".into();
    app.form.source_password = "typed-before-lookup".to_owned().into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "pw-1"));
    app.complete_autoconfig_lookup("pw-1", true, "first.example", discovered());
    // Shown for review first; using it is the person's choice.
    assert!(app.form.profile.source_host.is_empty());
    app.resolve_endpoint_review(true, true);

    // The security boundary stays: a new server clears the secret.
    assert_eq!(app.form.profile.source_host, "mail.first.example");
    assert!(app.form.source_password.is_empty());
    let (message, severity) = (app.status.text.clone(), app.status.severity);
    assert!(
        message.contains("enter"),
        "status must ask for the password again"
    );
    assert_eq!(severity, crate::ui::StatusSeverity::Warning);

    // Without a secret to clear, the plain success message is kept.
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@first.example".into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "pw-2"));
    app.complete_autoconfig_lookup("pw-2", true, "first.example", discovered());
    assert_eq!(app.status.severity, crate::ui::StatusSeverity::Success);
}

#[test]
fn a_refused_remember_keeps_the_session_password_and_drops_the_reference() {
    use crate::ui::keyring_ops::{KeyringOperation, KeyringOperationResult};
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.source_password = "session-only".to_owned().into();
    app.form.profile.source_credential_id = "mailswiftsync-source-abc".into();
    app.remember_credential_ids[0] = Some("mailswiftsync-source-abc".into());
    app.complete_keyring_operation(KeyringOperationResult {
        operation: KeyringOperation::StorePassword { source: true },
        credential_id: "mailswiftsync-source-abc".into(),
        identity: None,
        outcome: Err("no secret service".into()),
    });
    assert!(app.form.profile.source_credential_id.is_empty());
    assert_eq!(app.form.source_password.as_str(), "session-only");
    assert!(app.remember_credential_ids[0].is_none());
    assert_eq!(app.status.severity, crate::ui::StatusSeverity::Warning);
    assert!(app.status.text.contains("until MailSwiftSync closes"));

    // A successful store keeps the new reference.
    app.form.profile.source_credential_id = "mailswiftsync-source-def".into();
    app.remember_credential_ids[0] = Some("mailswiftsync-source-def".into());
    app.complete_keyring_operation(KeyringOperationResult {
        operation: KeyringOperation::StorePassword { source: true },
        credential_id: "mailswiftsync-source-def".into(),
        identity: None,
        outcome: Ok(None),
    });
    assert_eq!(
        app.form.profile.source_credential_id,
        "mailswiftsync-source-def"
    );
    assert!(app.remember_credential_ids[0].is_none());
    assert_eq!(app.status.severity, crate::ui::StatusSeverity::Success);
}

#[test]
fn a_remember_result_for_a_changed_keyring_id_still_ends_the_pending_state() {
    use crate::ui::keyring_ops::{KeyringOperation, KeyringOperationResult};
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_credential_id = "edited-meanwhile".into();
    app.remember_credential_ids[0] = Some("mailswiftsync-source-old".into());
    app.complete_keyring_operation(KeyringOperationResult {
        operation: KeyringOperation::StorePassword { source: true },
        credential_id: "mailswiftsync-source-other".into(),
        identity: None,
        outcome: Err("no secret service".into()),
    });
    assert!(app.remember_credential_ids[0].is_none());
    assert_eq!(app.form.profile.source_credential_id, "edited-meanwhile");

    // Resetting the account's credentials also ends a pending Remember.
    app.remember_credential_ids[0] = Some("mailswiftsync-source-new".into());
    app.forget_account_credentials(true);
    assert!(app.remember_credential_ids[0].is_none());
}

#[test]
fn discovered_settings_wait_for_review_when_the_account_has_a_password() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@first.example".into();
    app.form.source_password = "typed-before-lookup".to_owned().into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "review-1"));
    app.complete_autoconfig_lookup("review-1", true, "first.example", discovered());
    // Nothing is applied or forgotten yet; the card shows the proposal.
    assert!(app.form.profile.source_host.is_empty());
    assert_eq!(app.form.source_password.as_str(), "typed-before-lookup");
    assert!(app.current_endpoint_review(true).is_some());
    assert!(
        app.status.text.contains("first.example"),
        "{}",
        app.status.text
    );

    app.resolve_endpoint_review(true, true);
    assert_eq!(app.form.profile.source_host, "mail.first.example");
    assert!(
        app.form.source_password.is_empty(),
        "never reused for a new server"
    );
    assert!(app.current_endpoint_review(true).is_none());
    assert_eq!(app.status.severity, crate::StatusSeverity::Warning);
}

#[test]
fn keeping_the_current_settings_keeps_the_credentials() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@first.example".into();
    app.form.profile.source_credential_id = "saved-source".into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "review-2"));
    app.complete_autoconfig_lookup("review-2", true, "first.example", discovered());
    app.resolve_endpoint_review(true, false);
    assert!(app.form.profile.source_host.is_empty());
    assert_eq!(app.form.profile.source_credential_id, "saved-source");
    assert!(app.current_endpoint_review(true).is_none());
}

#[test]
fn rejecting_discovered_settings_keeps_the_username_suggestion_reconsiderable() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "alice@example.org".into();
    app.form.profile.source_credential_id = "saved-source".into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "example.org", "review-user"));
    let mut found = discovered().unwrap();
    found.username = Some("alice".into());

    app.complete_autoconfig_lookup("review-user", true, "example.org", Ok(found));
    assert!(app.current_endpoint_review(true).is_some());
    assert!(app.autoconfig_username_suggestions[0].is_none());

    app.resolve_endpoint_review(true, false);

    assert!(app.form.profile.source_host.is_empty());
    assert_eq!(app.form.profile.source_user, "alice@example.org");
    assert_eq!(app.form.profile.source_credential_id, "saved-source");
    let retained = app.autoconfig_username_suggestions[0]
        .as_ref()
        .expect("rejected endpoint review keeps its independent username suggestion");
    assert_eq!(retained.suggested_username, "alice");
    assert_eq!(retained.original_address, "alice@example.org");
    assert_eq!(
        retained.account_fingerprint,
        app.autoconfig_account_fingerprint(true)
    );

    // The operator can reconsider the username from the existing result;
    // accepting it follows the normal credential invalidation path.
    app.request_endpoint_change(
        true,
        crate::ui::app_state::EndpointChange::Username(retained.suggested_username.clone()),
    );
    app.resolve_endpoint_review(true, true);
    assert_eq!(app.form.profile.source_user, "alice");
    assert!(app.form.profile.source_credential_id.is_empty());
}

#[test]
fn without_credentials_discovered_settings_apply_directly() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@first.example".into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "review-3"));
    app.complete_autoconfig_lookup("review-3", true, "first.example", discovered());
    assert_eq!(app.form.profile.source_host, "mail.first.example");
    assert!(app.current_endpoint_review(true).is_none());
    assert_eq!(app.status.severity, crate::StatusSeverity::Success);
}

#[test]
fn a_review_is_dropped_when_the_account_changes_meanwhile() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@first.example".into();
    app.form.source_password = "typed-before-lookup".to_owned().into();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "first.example", "review-4"));
    app.complete_autoconfig_lookup("review-4", true, "first.example", discovered());
    app.form.profile.source_user = "person@second.example".into();
    app.resolve_endpoint_review(true, true);
    assert!(
        app.form.profile.source_host.is_empty(),
        "a stale proposal is never applied"
    );
    assert!(app.current_endpoint_review(true).is_none());
}

#[test]
fn a_suggested_server_for_a_signed_in_account_is_reviewed_first() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.destination_user = "person@example.org".into();
    app.form.profile.destination_credential_id = "saved-destination".into();
    app.request_endpoint_change(
        false,
        crate::ui::app_state::EndpointChange::Host("imap.example.org".into()),
    );
    assert!(app.form.profile.destination_host.is_empty());
    assert_eq!(
        app.form.profile.destination_credential_id,
        "saved-destination"
    );
    app.resolve_endpoint_review(false, true);
    assert_eq!(app.form.profile.destination_host, "imap.example.org");
    assert!(app.form.profile.destination_credential_id.is_empty());
    // The source account was never involved.
    assert!(app.endpoint_reviews[0].is_none());
}

#[test]
fn a_cancelled_lookup_stops_its_worker_and_blocks_a_new_one_until_it_ends() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@example.org".into();
    // A lookup in flight, as start_autoconfig_lookup leaves it; the test
    // plays the worker so no network is used.
    let control = crate::mail_autoconfig::LookupControl::default();
    app.autoconfig_requests[0] = Some(app.autoconfig_identity(true, "example.org", "lookup-1"));
    app.autoconfig_controls[0] = Some(control.clone());
    let worker_running = control.finish_on_drop();

    app.cancel_autoconfig_lookup(true);
    assert!(control.is_cancelled(), "the worker is told to stop");
    assert!(!app.autoconfig_lookup_pending(true));
    assert!(app.autoconfig_stopping(true));
    assert!(
        app.background_work_pending(),
        "the card refreshes when it ends"
    );

    // Looking up again while the old worker still runs starts nothing.
    app.start_autoconfig_lookup(true, "example.org".into());
    assert!(app.autoconfig_receivers[0].is_none());
    assert!(!app.autoconfig_lookup_pending(true));
    assert_eq!(
        app.status.text,
        app.language.message("ui.autoconfig-stopping")
    );
    // The other account is not held up.
    assert!(!app.autoconfig_stopping(false));

    drop(worker_running);
    assert!(!app.autoconfig_stopping(true));
}

#[test]
fn no_lookup_starts_beyond_the_worker_limit() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@example.org".into();
    let slots = app.autoconfig_slots.clone();
    let held = (0..crate::mail_autoconfig::MAX_ACTIVE_LOOKUPS)
        .map(|_| slots.try_acquire().unwrap())
        .collect::<Vec<_>>();
    app.start_autoconfig_lookup(true, "example.org".into());
    assert!(app.autoconfig_receivers[0].is_none());
    assert!(!app.autoconfig_lookup_pending(true));
    assert_eq!(app.status.text, app.language.message("ui.autoconfig-busy"));
    drop(held);
    assert_eq!(slots.active(), 0);
}
