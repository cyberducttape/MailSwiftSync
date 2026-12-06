//! Account identity: credentials, OAuth sign-in state, discovery results and
//! test outcomes belong to one account and never carry over to another.

use super::account::CredentialState;
use super::app_state::{AccountCheck, AutoconfigRequest, OAuthAuthorizationResult};
use crate::App;
use crate::provider::ProviderPreset;
use crate::ui::StatusSeverity;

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
        crate::credentials::ensure_private_directory(&directory).unwrap();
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
    assert_eq!(app.oauth_authorization_login_hint, "old.person@gmail.com");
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
fn stale_oauth_completion_changes_nothing_but_the_warning() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "before@example.test".into();
    app.form.profile.source_auth = "password".into();
    app.form.source_password = "kept-secret".to_owned().into();
    app.open_card_oauth_connect(true, "google", "before@example.test");
    let result = oauth_result(app, true, true, false);

    app.form.profile.source_user = "after@example.test".into();
    app.complete_oauth_authorization(result);

    assert!(app.oauth_authorization_result.is_none());
    assert_eq!(app.form.profile.source_auth, "password");
    assert!(!app.form.source_password.is_empty());
    assert_eq!(app.status.severity, StatusSeverity::Warning);
    assert!(app.status.text.contains("changed during sign-in"));
    assert_ne!(
        app.account_credential_state(true),
        CredentialState::Verified
    );
}

#[test]
fn current_oauth_completion_is_applied_and_judged_by_its_test() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@example.test".into();
    app.open_card_oauth_connect(true, "google", "person@example.test");
    // Stored, but the token refresh and IMAP sign-in were not confirmed.
    let result = oauth_result(app, true, true, false);
    app.complete_oauth_authorization(result);
    assert_eq!(app.form.profile.source_auth, "oauth2");
    assert!(app.oauth_authorization_result.is_some());
    assert_eq!(
        app.account_credential_state(true),
        CredentialState::ReauthenticationRequired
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
    app.apply_provider_preset(true, ProviderPreset::Microsoft365);
    assert!(app.form.source_password.is_empty());
    assert!(app.form.profile.source_credential_id.is_empty());
    assert!(
        app.form
            .profile
            .source_oauth_refresh_credential_id
            .is_empty()
    );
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
fn a_password_typed_before_choosing_a_server_with_the_same_method_is_kept() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    assert!(app.form.profile.destination_host.trim().is_empty());
    app.form.profile.destination_auth = "password".into();
    app.form.destination_password = "typed-first".to_owned().into();
    app.apply_provider_preset(false, ProviderPreset::ICloud);
    assert!(!app.form.destination_password.is_empty());
    // A preset that signs in with OAuth drops it.
    app.apply_provider_preset(false, ProviderPreset::Microsoft365);
    assert!(app.form.destination_password.is_empty());
}

fn discovered() -> Result<crate::mail_autoconfig::DiscoveredImap, String> {
    Ok(crate::mail_autoconfig::DiscoveredImap {
        host: "mail.first.example".into(),
        port: "993".into(),
        tls: "imaps",
        auth: "password",
    })
}

#[test]
fn discovery_result_for_an_edited_address_is_discarded() {
    let mut test = TestApp::new();
    let app = &mut test.app;
    app.form.profile.source_user = "person@first.example".into();
    app.autoconfig_request = Some(AutoconfigRequest {
        source: true,
        user: "person@first.example".into(),
        provider: app.source_provider,
        email_domain: "first.example".into(),
        lookup_domain: "first.example".into(),
        account_generation: app.account_generations[0],
    });
    app.form.profile.source_user = "person@second.example".into();
    app.complete_autoconfig_lookup(true, "first.example", discovered());
    assert!(app.form.profile.source_host.is_empty());
    assert!(app.autoconfig_request.is_none());

    // A changed provider choice also discards it.
    app.form.profile.source_user = "person@first.example".into();
    app.autoconfig_request = Some(AutoconfigRequest {
        source: true,
        user: "person@first.example".into(),
        provider: ProviderPreset::Fastmail,
        email_domain: "first.example".into(),
        lookup_domain: "first.example".into(),
        account_generation: app.account_generations[0],
    });
    app.complete_autoconfig_lookup(true, "first.example", discovered());
    assert!(app.form.profile.source_host.is_empty());

    // A result for the account as it still is applies, to that side only.
    app.autoconfig_request = Some(AutoconfigRequest {
        source: true,
        user: "person@first.example".into(),
        provider: app.source_provider,
        email_domain: "first.example".into(),
        lookup_domain: "first.example".into(),
        account_generation: app.account_generations[0],
    });
    app.complete_autoconfig_lookup(false, "first.example", discovered());
    assert!(app.form.profile.destination_host.is_empty());
    app.autoconfig_request = Some(AutoconfigRequest {
        source: true,
        user: "person@first.example".into(),
        provider: app.source_provider,
        email_domain: "first.example".into(),
        lookup_domain: "first.example".into(),
        account_generation: app.account_generations[0],
    });
    app.complete_autoconfig_lookup(true, "first.example", discovered());
    assert_eq!(app.form.profile.source_host, "mail.first.example");
}
