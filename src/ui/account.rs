use crate::{App, Form, StatusSeverity, auth_method_is_oauth, credentials::SecretString};
use eframe::egui::{self, Color32, RichText};
use sha2::{Digest, Sha256};
use std::sync::{Arc, atomic::AtomicBool, mpsc};

use super::app_state::{CredentialDeleteTarget, EndpointChange, ManualOAuthRefreshResult};
use super::keyring_ops::KeyringOperation;

/// What is known about one account's sign-in, in the order a first-time
/// user meets it. Derived from evidence, never from a keyring ID alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CredentialState {
    NotConfigured,
    CredentialEntered,
    CheckingKeyring,
    CredentialSaved,
    Testing,
    Verified,
    ReauthenticationRequired,
}

pub(crate) fn password_reveal_allowed(editable: bool, requested: bool) -> bool {
    editable && requested
}

pub(crate) fn password_visibility_id(title: &str) -> egui::Id {
    egui::Id::new(("password_visibility", title))
}

fn authorization_missing(
    local_dovecot: bool,
    saved_credential: bool,
    has_session_credential: bool,
) -> bool {
    !local_dovecot && !saved_credential && !has_session_credential
}

/// Masked secret entry with a reveal toggle that is only honoured while the
/// plan is editable.
fn secret_row(
    ui: &mut egui::Ui,
    language: crate::ui::UiLanguage,
    label: &str,
    password: &mut SecretString,
    visibility_title: &str,
) {
    let editable = ui.is_enabled();
    crate::ui::form_row(ui, label, |ui| {
        let visibility_id = password_visibility_id(visibility_title);
        let visible = ui.ctx().data_mut(|data| {
            let requested = data.get_temp::<bool>(visibility_id).unwrap_or(false);
            if !editable {
                data.remove::<bool>(visibility_id);
            }
            password_reveal_allowed(editable, requested)
        });
        // Reserve the toggle's measured width, so a longer translation never
        // pushes the row (and every card below it) past the column edge.
        let toggle = language.text(if visible { "Hide" } else { "Show" });
        let toggle_width = egui::WidgetText::from(toggle)
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Button,
            )
            .size()
            .x
            + 2.0 * ui.spacing().button_padding.x
            + ui.spacing().item_spacing.x;
        let field = ui.add(
            crate::ui::field(password.as_mut_string())
                .password(!visible)
                .desired_width((ui.available_width() - toggle_width).max(80.0)),
        );
        if ui.button(toggle).clicked() {
            ui.ctx()
                .data_mut(|data| data.insert_temp(visibility_id, !visible));
        }
        field
    });
}

fn inline_field_error(
    ui: &mut egui::Ui,
    language: crate::ui::UiLanguage,
    label: &str,
    value: &str,
    required: bool,
) {
    let message = if required && value.trim().is_empty() {
        Some(language.message("ui.is-required").replace("{}", label))
    } else if !value.is_empty() && value.chars().any(char::is_control) {
        Some(
            language
                .text("{} contains an invalid control character.")
                .replace("{}", label),
        )
    } else {
        None
    };
    if let Some(message) = message {
        ui.label(
            RichText::new(message)
                .color(ui.visuals().error_fg_color)
                .size(12.0),
        );
    }
}

/// Provider whose browser sign-in MailSwiftSync can run from the account
/// card, as the `oauth_authorize` provider name and display label.
fn browser_oauth_provider(preset: crate::ProviderPreset) -> Option<(&'static str, &'static str)> {
    match preset {
        crate::ProviderPreset::GoogleWorkspace => Some(("google", "Google Workspace")),
        crate::ProviderPreset::Microsoft365 => Some(("microsoft", "Microsoft 365")),
        _ => None,
    }
}

/// Google's own page for creating app passwords; opened only on click.
const GOOGLE_APP_PASSWORDS_URL: &str = "https://myaccount.google.com/apppasswords";

fn normalized_mail_domain(domain: &str) -> String {
    domain.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn email_domain(user: &str) -> String {
    user.rsplit_once('@')
        .map(|(_, domain)| normalized_mail_domain(domain))
        .unwrap_or_default()
}

fn default_oauth_keyring_id(source: bool, user: &str) -> String {
    format!(
        "mailswiftsync-{}-{}-{}",
        if source { "source" } else { "destination" },
        user.trim(),
        uuid::Uuid::new_v4()
    )
}

fn defer_ambiguous_oauth_credential_cleanup(
    ledger_path: &std::path::Path,
    credential_id: &str,
) -> Result<bool, String> {
    let store = crate::core::StateStore::open_for_control(ledger_path)
        .map_err(|error| format!("could not open cleanup ledger: {error}"))?;
    store
        .mark_oauth_cleanup_required(credential_id)
        .map_err(|error| format!("could not persist cleanup state: {error}"))
}

fn remove_reviewed_oauth_credential(
    ledger_path: &std::path::Path,
    credential_id: &str,
    active_profile: &crate::migration_plan::Profile,
    load_saved_profile: impl FnOnce() -> Result<Form, String>,
    delete_credential: impl FnOnce(&str) -> Result<(), String>,
) -> Result<ReviewedCleanupOutcome, String> {
    validate_oauth_cleanup_target(credential_id)?;
    let saved = load_saved_profile()
        .map_err(|error| format!("cannot verify saved credential ownership: {error}"))?;
    if profile_references_oauth_credential(active_profile, credential_id)
        || profile_references_oauth_credential(&saved.profile, credential_id)
    {
        let store = crate::core::StateStore::open_for_control(ledger_path)
            .map_err(|error| format!("could not open cleanup ledger: {error}"))?;
        store
            .clear_oauth_cleanup_record(credential_id)
            .map_err(|error| {
                format!("could not clear attached credential cleanup record: {error}")
            })?;
        return Ok(ReviewedCleanupOutcome::Attached);
    }
    let store = crate::core::StateStore::open_for_control(ledger_path)
        .map_err(|error| format!("could not open cleanup ledger: {error}"))?;
    let phase = store
        .oauth_cleanup_phase(credential_id)
        .map_err(|error| format!("could not verify pending cleanup record: {error}"))?;
    match phase.as_deref() {
        None => return Ok(ReviewedCleanupOutcome::MissingRecord),
        Some("cleanup_required") => {}
        Some("pending" | "stored") => {
            // Startup can preserve pending/stored rows while the saved profile
            // is unreadable. The operator's confirmation is still current, but
            // advance only this existing row before proceeding with deletion.
            if !store
                .mark_oauth_cleanup_required(credential_id)
                .map_err(|error| format!("could not advance cleanup record for review: {error}"))?
            {
                return Ok(ReviewedCleanupOutcome::MissingRecord);
            }
        }
        Some(phase) => {
            return Err(format!(
                "the cleanup record has an unsupported phase ({phase}); it remains queued for review"
            ));
        }
    }
    if store
        .oauth_credential_is_referenced_by_queue(credential_id)
        .map_err(|error| format!("could not verify active-workspace mailbox references: {error}"))?
    {
        return Err(
            "the credential is still referenced by a mailbox in the active workspace".into(),
        );
    }
    delete_credential(credential_id)?;
    store
        .clear_oauth_cleanup_record(credential_id)
        .map_err(|error| format!("credential was deleted but cleanup record remains: {error}"))?;
    Ok(ReviewedCleanupOutcome::Deleted)
}

fn validate_oauth_cleanup_target(credential_id: &str) -> Result<(), String> {
    crate::oauth_authorize::validate_keyring_id(credential_id)?;
    if !crate::oauth_authorize::is_generated_refresh_credential_id(credential_id) {
        return Err(
            "OAuth authorization requires a fresh MailSwiftSync-generated keyring ID so an unattached credential can be cleaned up safely. Start a new authorization to generate one.".into(),
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReviewedCleanupOutcome {
    Deleted,
    Attached,
    MissingRecord,
}

fn profile_references_oauth_credential(
    profile: &crate::migration_plan::Profile,
    credential_id: &str,
) -> bool {
    [
        profile.source_oauth_refresh_credential_id.trim(),
        profile.destination_oauth_refresh_credential_id.trim(),
    ]
    .contains(&credential_id)
}

fn forget_attached_oauth_cleanup_reviews(
    review_ids: &mut Vec<String>,
    confirmation: &mut Option<String>,
    attached_ids: &[String],
) {
    review_ids.retain(|review_id| !attached_ids.contains(review_id));
    if confirmation
        .as_ref()
        .is_some_and(|id| attached_ids.contains(id))
    {
        *confirmation = None;
    }
}

fn deliver_oauth_persistence_result(
    sender: std::sync::mpsc::Sender<crate::ui::app_state::OAuthAuthorizationMessage>,
    persisted: crate::ui::app_state::OAuthAuthorizationPersisted,
    cleanup_on_disconnect: impl FnOnce(std::path::PathBuf, String),
) {
    if let Err(disconnected) = sender.send(
        crate::ui::app_state::OAuthAuthorizationMessage::Persisted(persisted),
    ) && let crate::ui::app_state::OAuthAuthorizationMessage::Persisted(persisted) =
        disconnected.0
        && persisted.cleanup_if_unattached
    {
        cleanup_on_disconnect(persisted.cleanup_ledger_path, persisted.credential_id);
    }
}

impl App {
    /// One source or destination account card, provider first: choose the
    /// provider, enter the mailbox user, then sign in. Endpoint, port, TLS,
    /// trust anchors and the authentication override live under Advanced.
    pub(crate) fn account_card(
        &mut self,
        ui: &mut egui::Ui,
        source: bool,
        dovecot: bool,
        color: Color32,
    ) {
        let language = self.language;
        let local_dovecot = !source && dovecot;
        let account_editable = !self.oauth_cleanup_active();
        ui.add_enabled_ui(account_editable, |ui| {
            crate::ui::card(ui, |ui| {
                let title = if source {
                    language.message("ui.source-account")
                } else if local_dovecot {
                    language.text("Local Dovecot destination")
                } else {
                    language.text("Destination account")
                };
                ui.label(
                    RichText::new(title)
                        .size(16.0)
                        .strong()
                        .family(crate::ui::fonts::semibold())
                        .color(color),
                );
                if local_dovecot {
                    ui.label(
                        RichText::new(language.message("ui.local-dovecot-account"))
                            .size(12.0)
                            .color(ui.visuals().weak_text_color()),
                    );
                } else {
                    self.provider_picker(ui, source);
                }
                let preset = self.effective_provider(source);
                let fixed_endpoint = !local_dovecot
                    && !matches!(
                        preset,
                        crate::ProviderPreset::GenericImap | crate::ProviderPreset::CpanelDovecot
                    );
                let profile = &mut self.form.profile;
                let (host, user) = if source {
                    (&mut profile.source_host, &mut profile.source_user)
                } else {
                    (&mut profile.destination_host, &mut profile.destination_user)
                };
                // The address comes first: typing it offers the server settings
                // below. "Required" errors wait until a field has been used, so
                // a fresh plan does not open covered in red.
                let touched = &mut self.account_fields_touched[usize::from(!source)];
                let user_response = crate::ui::form_row(ui, language.message("ui.user"), |ui| {
                    ui.add(
                        crate::ui::field(user)
                            .hint_text(language.message("ui.user-hint"))
                            .desired_width(f32::INFINITY),
                    )
                });
                if source && self.focus_source_user_after_navigation {
                    user_response.request_focus();
                    self.focus_source_user_after_navigation = false;
                }
                touched[0] |= user_response.changed() || user_response.lost_focus();
                inline_field_error(ui, language, language.message("ui.user"), user, touched[0]);
                let mut identity_changed = user_response.changed();
                if fixed_endpoint {
                    // Provider presets own the endpoint; it remains editable
                    // under Advanced connection settings.
                    ui.label(
                        RichText::new(format!("{} · {}", language.message("ui.server"), host))
                            .size(12.0)
                            .color(ui.visuals().weak_text_color()),
                    );
                } else {
                    let host_response =
                        crate::ui::form_row(ui, language.message("ui.server"), |ui| {
                            ui.add(crate::ui::field(host).desired_width(f32::INFINITY))
                        });
                    identity_changed |= host_response.changed();
                    touched[1] |= host_response.changed() || host_response.lost_focus();
                    inline_field_error(
                        ui,
                        language,
                        language.message("ui.server"),
                        host,
                        touched[1],
                    );
                }
                let suggest_endpoint = !local_dovecot && !fixed_endpoint && host.trim().is_empty();
                if identity_changed {
                    self.forget_account_credentials(source);
                }
                if !local_dovecot {
                    self.render_endpoint_review(ui, source);
                }
                if suggest_endpoint {
                    let selected = if source {
                        self.source_provider
                    } else {
                        self.destination_provider
                    };
                    self.endpoint_suggestion(ui, source, selected);
                }
                if !local_dovecot {
                    self.render_username_suggestion(ui, source);
                }
                if !local_dovecot {
                    ui.add_space(6.0);
                    self.account_sign_in(ui, source, preset);
                }
            })
        });
    }

    fn account_sign_in(&mut self, ui: &mut egui::Ui, source: bool, preset: crate::ProviderPreset) {
        let language = self.language;
        let colors = self.theme_colors();
        let profile = &self.form.profile;
        let (auth, credential_id, refresh_id, user) = if source {
            (
                profile.source_auth.clone(),
                profile.source_credential_id.trim().to_owned(),
                profile.source_oauth_refresh_credential_id.trim().to_owned(),
                profile.source_user.clone(),
            )
        } else {
            (
                profile.destination_auth.clone(),
                profile.destination_credential_id.trim().to_owned(),
                profile
                    .destination_oauth_refresh_credential_id
                    .trim()
                    .to_owned(),
                profile.destination_user.clone(),
            )
        };
        let oauth = auth_method_is_oauth(&auth);
        let session_secret = if source {
            !self.form.source_password.is_empty()
        } else {
            !self.form.destination_password.is_empty()
        };
        let state = self.account_credential_state(source);
        let reference_configured = !credential_id.is_empty() || (oauth && !refresh_id.is_empty());
        let reference_identity = self.credential_reference_identity(source);
        let index = usize::from(!source);
        if reference_configured
            && self.keyring_credential_checks[index]
                .as_ref()
                .is_none_or(|check| check.identity != reference_identity)
            && self.keyring_credential_check_pending[index].as_deref()
                != Some(reference_identity.as_str())
            && !self.keyring_operation_pending()
        {
            self.begin_keyring_operation(KeyringOperation::CheckCredential { source });
        }
        let connected = oauth && !refresh_id.is_empty();
        let saved_credential = !credential_id.is_empty() || connected;
        let missing = authorization_missing(false, saved_credential, session_secret);
        let visibility_title = if source {
            "source-account"
        } else {
            "destination-account"
        };
        self.credential_state_label(ui, state, oauth, &refresh_id, &credential_id);
        // Discovery fills the server, and a new server clears the password,
        // so pause secret entry until the lookup finishes or is cancelled.
        let lookup_pending = self.autoconfig_lookup_pending(source);
        if lookup_pending {
            ui.label(
                RichText::new(language.message("ui.autoconfig-password-after-lookup"))
                    .size(12.0)
                    .color(colors.text_secondary),
            );
        }
        if oauth {
            if let Some((provider, provider_label)) = browser_oauth_provider(preset) {
                let label = language
                    .text(if connected {
                        "Reconnect {} account"
                    } else {
                        "Connect {} account"
                    })
                    .replace("{}", provider_label);
                let panel_open = self.plan_oauth_connect_side == Some(source);
                let clicked = if panel_open {
                    false
                } else if connected {
                    ui.button(label).clicked()
                } else {
                    crate::ui::primary_button(ui, &label).clicked()
                };
                if clicked {
                    self.open_card_oauth_connect(source, provider, &user);
                }
                if panel_open {
                    crate::ui::card(ui, |ui| {
                        let ctx = ui.ctx().clone();
                        self.oauth_authorization_section(ui, ui.is_enabled(), &ctx, Some(source));
                        if ui.link(language.text("Hide sign-in details")).clicked() {
                            self.plan_oauth_connect_side = None;
                        }
                    });
                }
            } else {
                ui.label(
                    RichText::new(language.text(
                        "Browser sign-in is built in for Google Workspace and Microsoft 365. For other OAuth providers run `mailswiftsync oauth-authorize`, or paste an access token below.",
                    ))
                    .size(12.0)
                    .color(ui.visuals().weak_text_color()),
                );
            }
            if preset == crate::ProviderPreset::GoogleWorkspace
                && !connected
                && ui
                    .button(language.text("Use a Google app password instead"))
                    .on_hover_text(
                        language
                            .text("For personal Gmail accounts: no OAuth app registration needed."),
                    )
                    .clicked()
            {
                self.set_account_auth(source, "password");
            }
            egui::CollapsingHeader::new(language.text("Use a temporary access token instead"))
                .id_salt(("temporary_access_token", source))
                .default_open(session_secret)
                .show(ui, |ui| {
                    let password = if source {
                        &mut self.form.source_password
                    } else {
                        &mut self.form.destination_password
                    };
                    ui.add_enabled_ui(!lookup_pending, |ui| {
                        secret_row(
                            ui,
                            language,
                            language.message("ui.access-token"),
                            password,
                            visibility_title,
                        );
                    });
                });
        } else {
            let google = preset == crate::ProviderPreset::GoogleWorkspace;
            if google {
                ui.label(
                    RichText::new(language.text(
                        "Enter a 16-character Google app password, not your Google account password. Turn on 2-Step Verification first, then create the app password.",
                    ))
                    .size(12.0)
                    .color(colors.text_secondary),
                );
                ui.hyperlink_to(
                    language.text("Create a Google app password"),
                    GOOGLE_APP_PASSWORDS_URL,
                );
            }
            let password = if source {
                &mut self.form.source_password
            } else {
                &mut self.form.destination_password
            };
            ui.add_enabled_ui(!lookup_pending, |ui| {
                secret_row(
                    ui,
                    language,
                    language.message(if google {
                        "ui.app-password"
                    } else {
                        "ui.password"
                    }),
                    password,
                    visibility_title,
                );
            });
            self.remember_sign_in_control(ui, source);
            if google
                && ui
                    .link(language.text("Sign in with OAuth instead"))
                    .clicked()
            {
                self.set_account_auth(source, "oauth2");
            }
        }
        if missing {
            // Guidance for the next step, not an error: it reads as one only
            // once the account has been started.
            let started = self.account_fields_touched[usize::from(!source)][0];
            ui.label(
                RichText::new(format!(
                    "{}{}",
                    if started { "⚠ " } else { "" },
                    language.text(if oauth {
                        "Connect the account or provide an access token before testing it."
                    } else {
                        "Enter the password before testing the account."
                    })
                ))
                .color(if started {
                    colors.danger
                } else {
                    colors.text_secondary
                })
                .size(12.0),
            );
        }
    }

    /// One line saying what is known about the account's sign-in. Green is
    /// reserved for an account that passed a sign-in test as configured.
    fn credential_state_label(
        &self,
        ui: &mut egui::Ui,
        state: CredentialState,
        oauth: bool,
        refresh_id: &str,
        credential_id: &str,
    ) {
        let language = self.language;
        let colors = self.theme_colors();
        let saved_id = if oauth && !refresh_id.is_empty() {
            refresh_id
        } else {
            credential_id
        };
        let (text, color) = match state {
            CredentialState::NotConfigured => return,
            CredentialState::CredentialEntered => (
                language.text("Credential entered — authentication not tested").to_owned(),
                colors.text_secondary,
            ),
            CredentialState::CheckingKeyring => (
                language.text("Checking credential in the OS keyring…").to_owned(),
                colors.text_secondary,
            ),
            CredentialState::CredentialSaved => (
                language
                    .text("Credential saved in OS keyring (ID {}) — authentication not tested")
                    .replace("{}", saved_id),
                colors.text_secondary,
            ),
            CredentialState::Testing => (
                language.text("Testing the connection…").to_owned(),
                colors.text_secondary,
            ),
            CredentialState::Verified => (
                language
                    .text("✓ Account verified: signed in to this mailbox")
                    .to_owned(),
                colors.success,
            ),
            CredentialState::ReauthenticationRequired => (
                language
                    .text("⚠ Reauthentication required. The credential is missing or authentication failed.")
                    .to_owned(),
                colors.danger,
            ),
        };
        ui.label(RichText::new(text).color(color).size(12.0));
    }

    /// What to try next when a server rejected an account's sign-in during
    /// account testing. Provider, method, side, and failure class come from
    /// the worker's structured result, never endpoint-name matching.
    pub(crate) fn sign_in_failure_hint(
        &self,
        error: &crate::controller::AccountProbeError,
    ) -> Option<&'static str> {
        if error.classification != crate::controller::failure::FailureClass::Authentication {
            return None;
        }
        let preset = error
            .side
            .map(|_| error.provider)
            .unwrap_or(crate::ProviderPreset::GenericImap);
        let oauth = error.auth_method == "oauth2";
        let language = self.language;
        Some(match preset {
            _ if oauth => language.text(
                "The sign-in token was refused. Reconnect the account, or check that IMAP access is allowed for it.",
            ),
            crate::ProviderPreset::GoogleWorkspace => language.text(
                "Gmail needs a Google app password, not your normal password. Turn on 2-Step Verification, then create one at myaccount.google.com/apppasswords.",
            ),
            crate::ProviderPreset::Microsoft365 => language.text(
                "Microsoft 365 and Outlook.com do not accept passwords over IMAP. Use Connect Microsoft 365 account instead.",
            ),
            crate::ProviderPreset::ICloud
            | crate::ProviderPreset::YahooMail
            | crate::ProviderPreset::AolMail
            | crate::ProviderPreset::Fastmail => language.text(
                "This provider needs an app password, not your normal password. The note under Provider says where to create one.",
            ),
            _ => language.text(
                "Check the user name and password. Many providers need an app password for mail programs instead of your normal password.",
            ),
        })
    }

    /// Switch one account between password and OAuth sign-in. A secret typed
    /// for the other method, saved credential references and earlier test
    /// results never carry over.
    pub(crate) fn set_account_auth(&mut self, source: bool, method: &str) {
        let auth = if source {
            &mut self.form.profile.source_auth
        } else {
            &mut self.form.profile.destination_auth
        };
        if auth.as_str() != method {
            *auth = method.to_owned();
            self.forget_account_credentials(source);
        }
        if self.plan_oauth_connect_side == Some(source) {
            self.plan_oauth_connect_side = None;
        }
    }

    /// Drop everything that authenticated one account: the session secret,
    /// saved keyring references (the keyring entries themselves stay), the
    /// OAuth sign-in result and any earlier account test. Called whenever
    /// the account's provider, mailbox, server or sign-in method changes.
    /// Offer to keep a typed password in the OS keyring without opening the
    /// advanced credential manager or choosing a keyring ID.
    fn remember_sign_in_control(&mut self, ui: &mut egui::Ui, source: bool) {
        let index = usize::from(!source);
        let (password_entered, saved) = if source {
            (
                !self.form.source_password.is_empty(),
                !self.form.profile.source_credential_id.trim().is_empty(),
            )
        } else {
            (
                !self.form.destination_password.is_empty(),
                !self
                    .form
                    .profile
                    .destination_credential_id
                    .trim()
                    .is_empty(),
            )
        };
        if self.remember_credential_ids[index].is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(self.language.message("ui.remember-sign-in-saving"));
            });
            return;
        }
        if !password_entered || saved {
            return;
        }
        let clicked = ui
            .add_enabled(
                !self.keyring_operation_pending(),
                egui::Button::new(self.language.message("ui.remember-sign-in")),
            )
            .on_hover_text(self.language.message("ui.remember-sign-in-hint"))
            .clicked();
        ui.label(
            RichText::new(self.language.message("ui.remember-sign-in-session-only"))
                .size(12.0)
                .color(self.theme_colors().text_secondary),
        );
        if clicked {
            self.remember_sign_in(source);
        }
    }

    /// Store this account's session password under a new keyring ID.
    pub(crate) fn remember_sign_in(&mut self, source: bool) {
        if self.keyring_operation_pending() {
            return;
        }
        let id = format!(
            "mailswiftsync-{}-{}",
            if source { "source" } else { "destination" },
            uuid::Uuid::new_v4().simple()
        );
        if source {
            self.form.profile.source_credential_id = id.clone();
        } else {
            self.form.profile.destination_credential_id = id.clone();
        }
        self.remember_credential_ids[usize::from(!source)] = Some(id);
        self.begin_keyring_operation(KeyringOperation::StorePassword { source });
    }

    /// Whether the account has a session secret or a saved credential that
    /// [`Self::forget_account_credentials`] would clear.
    pub(crate) fn account_has_credentials(&self, source: bool) -> bool {
        let profile = &self.form.profile;
        if source {
            !self.form.source_password.is_empty()
                || !profile.source_credential_id.trim().is_empty()
                || !profile.source_oauth_refresh_credential_id.trim().is_empty()
        } else {
            !self.form.destination_password.is_empty()
                || !profile.destination_credential_id.trim().is_empty()
                || !profile
                    .destination_oauth_refresh_credential_id
                    .trim()
                    .is_empty()
        }
    }

    pub(crate) fn forget_account_credentials(&mut self, source: bool) {
        let profile = &mut self.form.profile;
        let generation = &mut self.account_generations[usize::from(!source)];
        *generation = generation.wrapping_add(1);
        self.autoconfig_username_suggestions[usize::from(!source)] = None;
        if source {
            self.form.source_password = SecretString::default();
            profile.source_credential_id.clear();
            profile.source_oauth_refresh_credential_id.clear();
        } else {
            self.form.destination_password = SecretString::default();
            profile.destination_credential_id.clear();
            profile.destination_oauth_refresh_credential_id.clear();
        }
        self.oauth_keyring_draft[usize::from(!source)] = None;
        self.remember_credential_ids[usize::from(!source)] = None;
        if self.oauth_authorization_source == source
            && let Some(cancel) = &self.oauth_authorization_cancel
        {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        if self
            .oauth_authorization_result
            .as_ref()
            .is_some_and(|result| result.source == source)
        {
            self.oauth_authorization_result = None;
        }
        if self.plan_oauth_connect_side == Some(source) {
            self.plan_oauth_connect_side = None;
        }
        if self
            .oauth_authorization_hint_account
            .as_ref()
            .is_some_and(|(side, _)| *side == source)
        {
            self.oauth_authorization_hint_account = None;
        }
        self.account_checks[usize::from(!source)] = None;
    }

    /// Everything an account test of one account depends on, including a
    /// digest of the session secret. Process-local; never persisted or shown.
    pub(crate) fn account_identity_key(&self, source: bool) -> String {
        let profile = &self.form.profile;
        let (fields, secret) = if source {
            (
                [
                    "source",
                    profile.source_host.trim(),
                    profile.source_port.trim(),
                    profile.source_user.trim(),
                    profile.source_tls.trim(),
                    profile.source_auth.trim(),
                    profile.source_credential_id.trim(),
                    profile.source_oauth_refresh_credential_id.trim(),
                    profile.source_ca_bundle.trim(),
                    profile.source_certificate_pin_sha256.trim(),
                ],
                &self.form.source_password,
            )
        } else {
            (
                [
                    "destination",
                    profile.destination_host.trim(),
                    profile.destination_port.trim(),
                    profile.destination_user.trim(),
                    profile.destination_tls.trim(),
                    profile.destination_auth.trim(),
                    profile.destination_credential_id.trim(),
                    profile.destination_oauth_refresh_credential_id.trim(),
                    profile.destination_ca_bundle.trim(),
                    profile.destination_certificate_pin_sha256.trim(),
                ],
                &self.form.destination_password,
            )
        };
        let mut digest = Sha256::new();
        for value in fields {
            digest.update(value.len().to_le_bytes());
            digest.update(value.as_bytes());
        }
        digest.update(secret.as_bytes());
        digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Identity for checking keyring presence. It binds the reference to the
    /// account and current entry ID, but does not include a session secret.
    pub(crate) fn credential_reference_identity(&self, source: bool) -> String {
        let profile = &self.form.profile;
        let values = if source {
            [
                "source",
                profile.source_host.trim(),
                profile.source_port.trim(),
                profile.source_user.trim(),
                profile.source_auth.trim(),
                profile.source_credential_id.trim(),
                profile.source_oauth_refresh_credential_id.trim(),
            ]
        } else {
            [
                "destination",
                profile.destination_host.trim(),
                profile.destination_port.trim(),
                profile.destination_user.trim(),
                profile.destination_auth.trim(),
                profile.destination_credential_id.trim(),
                profile.destination_oauth_refresh_credential_id.trim(),
            ]
        };
        let mut digest = Sha256::new();
        digest.update(self.account_generations[usize::from(!source)].to_le_bytes());
        for value in values {
            digest.update(value.len().to_le_bytes());
            digest.update(value.as_bytes());
        }
        digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Combined, process-local identity for the current account-test
    /// credentials. It is intentionally separate from the durable plan
    /// fingerprint, which must never contain session-secret material.
    pub(crate) fn account_test_credential_fingerprint(&self) -> String {
        let mut digest = Sha256::new();
        for identity in [
            self.account_identity_key(true),
            self.account_identity_key(false),
        ] {
            digest.update(identity.len().to_le_bytes());
            digest.update(identity.as_bytes());
        }
        digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Record the outcome of an account test for the identities captured
    /// when it started. A result for an account edited meanwhile is dropped.
    pub(crate) fn record_account_check(&mut self, source: bool, tested: &str, verified: bool) {
        if self.account_identity_key(source) != tested {
            return;
        }
        self.account_checks[usize::from(!source)] = Some(crate::ui::app_state::AccountCheck {
            identity: tested.to_owned(),
            verified,
        });
    }

    /// What is known about one account's sign-in. Only a successful test
    /// against the configured mailbox makes an account verified; a saved
    /// keyring reference alone does not.
    pub(crate) fn account_credential_state(&self, source: bool) -> CredentialState {
        let profile = &self.form.profile;
        let (auth, credential_id, refresh_id, secret) = if source {
            (
                &profile.source_auth,
                profile.source_credential_id.trim(),
                profile.source_oauth_refresh_credential_id.trim(),
                &self.form.source_password,
            )
        } else {
            (
                &profile.destination_auth,
                profile.destination_credential_id.trim(),
                profile.destination_oauth_refresh_credential_id.trim(),
                &self.form.destination_password,
            )
        };
        let oauth = auth_method_is_oauth(auth);
        let saved = !credential_id.is_empty() || (oauth && !refresh_id.is_empty());
        let authorizing = self.oauth_authorization_receiver.is_some()
            && self.oauth_authorization_source == source;
        if authorizing {
            return CredentialState::Testing;
        }
        if !saved && secret.is_empty() {
            return CredentialState::NotConfigured;
        }
        if self.capability_receiver.is_some() {
            return CredentialState::Testing;
        }
        if let Some(check) = &self.account_checks[usize::from(!source)]
            && check.identity == self.account_identity_key(source)
        {
            return if check.verified {
                CredentialState::Verified
            } else {
                CredentialState::ReauthenticationRequired
            };
        }
        if !saved {
            return CredentialState::CredentialEntered;
        }
        let index = usize::from(!source);
        let identity = self.credential_reference_identity(source);
        if self.keyring_credential_check_pending[index].as_deref() == Some(identity.as_str()) {
            return CredentialState::CheckingKeyring;
        }
        match self.keyring_credential_checks[index].as_ref() {
            Some(check) if check.identity == identity && check.exists => {
                CredentialState::CredentialSaved
            }
            Some(check) if check.identity == identity => CredentialState::ReauthenticationRequired,
            _ => CredentialState::CheckingKeyring,
        }
    }

    /// The last OAuth result, only while it still describes this account as
    /// currently configured (side, provider, tenant, client and mailbox).
    pub(crate) fn current_oauth_result(
        &self,
        source: bool,
    ) -> Option<&crate::ui::app_state::OAuthAuthorizationResult> {
        let result = self.oauth_authorization_result.as_ref()?;
        (result.source == source && result.marker == self.current_oauth_marker(source))
            .then_some(result)
    }

    fn oauth_keyring_target(&self, source: bool) -> &str {
        self.oauth_keyring_draft[usize::from(!source)]
            .as_deref()
            .unwrap_or(if source {
                &self.form.profile.source_oauth_refresh_credential_id
            } else {
                &self.form.profile.destination_oauth_refresh_credential_id
            })
            .trim()
    }

    pub(crate) fn current_oauth_marker(&self, source: bool) -> String {
        let tenant = if self.oauth_authorization_provider == "microsoft" {
            self.oauth_authorization_tenant.trim()
        } else {
            ""
        };
        oauth_authorization_marker(
            &self.form,
            source,
            &self.oauth_authorization_provider,
            tenant,
            self.oauth_authorization_client_id.trim(),
            self.oauth_keyring_target(source),
            self.account_generations[usize::from(!source)],
            self.effective_provider(source).qualification_id(),
        )
    }

    fn oauth_hint_identity(&self, source: bool) -> String {
        let profile = &self.form.profile;
        let (host, port, user, tls, ca, pin, auth) = if source {
            (
                &profile.source_host,
                &profile.source_port,
                &profile.source_user,
                &profile.source_tls,
                &profile.source_ca_bundle,
                &profile.source_certificate_pin_sha256,
                &profile.source_auth,
            )
        } else {
            (
                &profile.destination_host,
                &profile.destination_port,
                &profile.destination_user,
                &profile.destination_tls,
                &profile.destination_ca_bundle,
                &profile.destination_certificate_pin_sha256,
                &profile.destination_auth,
            )
        };
        format!(
            "{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}\0{}",
            self.account_generations[usize::from(!source)],
            self.effective_provider(source).qualification_id(),
            host.trim(),
            port.trim(),
            user.trim(),
            tls.trim(),
            ca.trim(),
            pin.trim(),
            auth.trim(),
            self.oauth_authorization_provider,
        )
    }

    /// Fill the OAuth login hint from the account the panel now targets. A
    /// hint edited for the same account is kept; another account's never is.
    pub(crate) fn sync_oauth_login_hint(&mut self) {
        let source = self.oauth_authorization_source;
        let user = if source {
            self.form.profile.source_user.trim()
        } else {
            self.form.profile.destination_user.trim()
        }
        .to_owned();
        let target = (source, self.oauth_hint_identity(source));
        if self.oauth_authorization_hint_account.as_ref() != Some(&target) {
            if let Some((previous_source, previous_identity)) =
                self.oauth_authorization_hint_account.take()
            {
                self.oauth_authorization_login_hints[usize::from(!previous_source)] = Some((
                    previous_identity,
                    self.oauth_authorization_login_hint.clone(),
                ));
            }
            let index = usize::from(!source);
            self.oauth_authorization_login_hint = self.oauth_authorization_login_hints[index]
                .as_ref()
                .filter(|(identity, _)| identity == &target.1)
                .map(|(_, hint)| hint.clone())
                .unwrap_or(user);
            self.oauth_authorization_hint_account = Some(target);
        }
    }

    /// Prepare the shared OAuth authorization state for one account card.
    pub(crate) fn open_card_oauth_connect(&mut self, source: bool, provider: &str, user: &str) {
        if self.oauth_authorization_receiver.is_some() {
            return;
        }
        self.oauth_authorization_source = source;
        if self.oauth_authorization_provider != provider {
            // A different provider's client ID never applies here.
            self.oauth_authorization_client_id.clear();
        }
        self.oauth_authorization_provider = provider.to_owned();
        self.prefill_oauth_registration();
        // A result for another account, provider, tenant or client must not
        // be shown on this card.
        if self.current_oauth_result(source).is_none() {
            self.oauth_authorization_result = None;
        }
        self.sync_oauth_login_hint();
        if self.oauth_keyring_target(source).is_empty() && !user.trim().is_empty() {
            self.oauth_keyring_draft[usize::from(!source)] =
                Some(default_oauth_keyring_id(source, user));
        }
        self.plan_oauth_connect_side = Some(source);
    }

    /// Reuse the organization's registration from an earlier sign-in when
    /// the panel opens or the provider changes, never while typing.
    pub(crate) fn prefill_oauth_registration(&mut self) {
        let Some(registration) = self
            .oauth_registrations
            .get(&self.oauth_authorization_provider)
            .cloned()
        else {
            return;
        };
        if self.oauth_authorization_client_id.trim().is_empty() {
            self.oauth_authorization_client_id = registration.client_id;
        }
        if self.oauth_authorization_provider == "microsoft"
            && self.oauth_authorization_tenant.trim().is_empty()
        {
            self.oauth_authorization_tenant = registration.tenant;
        }
    }

    /// One-time application registration steps and the exact values to
    /// enter, open until a client ID has been supplied.
    fn oauth_registration_guide(&mut self, ui: &mut egui::Ui) {
        let Some(guide) =
            crate::oauth_onboarding::registration_guide(&self.oauth_authorization_provider)
        else {
            return;
        };
        let colors = self.theme_colors();
        egui::CollapsingHeader::new(self.language.message("ui.oauth-guide-heading"))
            .id_salt((
                "oauth_registration_guide",
                self.oauth_authorization_provider.as_str(),
            ))
            .default_open(self.oauth_authorization_client_id.trim().is_empty())
            .show(ui, |ui| {
                ui.hyperlink_to(
                    self.language.message("ui.oauth-guide-open-console"),
                    guide.console_url,
                );
                for (number, step) in guide.steps.iter().enumerate() {
                    ui.label(format!("{}. {}", number + 1, self.language.text(step)));
                }
                ui.add_space(4.0);
                crate::ui::section_label(ui, self.language.message("ui.oauth-guide-values"));
                for value in guide.values {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(self.language.text(value.label))
                                .color(colors.text_secondary),
                        );
                        ui.monospace(value.value);
                        let copy = ui.small_button(self.language.message("ui.oauth-guide-copy"));
                        crate::ui::name_control(
                            &copy,
                            &self
                                .language
                                .message("ui.oauth-guide-copy-value")
                                .replace("{}", value.value),
                        );
                        if copy.clicked() {
                            ui.ctx().copy_text(value.value.to_owned());
                        }
                    });
                }
            });
    }

    /// Offer the server settings implied by the account address while the
    /// Server field is still empty. One click fills them in; nothing changes
    /// until then, and preflight still verifies the endpoint.
    fn endpoint_suggestion(
        &mut self,
        ui: &mut egui::Ui,
        source: bool,
        selected: crate::ProviderPreset,
    ) {
        use crate::provider::{EndpointSuggestion, suggest_endpoint_for_address};
        let user = if source {
            &self.form.profile.source_user
        } else {
            &self.form.profile.destination_user
        };
        let Some(suggestion) = suggest_endpoint_for_address(user) else {
            return;
        };
        let user_text = user.clone();
        // An explicit cPanel choice means a self-hosted server, so a hosted
        // provider preset would contradict it.
        if matches!(suggestion, EndpointSuggestion::Preset(_))
            && selected != crate::ProviderPreset::GenericImap
        {
            return;
        }
        let lookup_domain = match &suggestion {
            EndpointSuggestion::Host(host) => host.strip_prefix("imap.").map(str::to_owned),
            EndpointSuggestion::Preset(_) => None,
        };
        let label = match &suggestion {
            EndpointSuggestion::Preset(preset) => self
                .language
                .message("ui.suggest-provider-settings")
                .replace("{}", self.language.text(preset.display_name())),
            EndpointSuggestion::Host(host) => self
                .language
                .message("ui.suggest-server")
                .replace("{}", host),
        };
        // `imap.<domain>` is a naming convention, not something the provider
        // published; say so, unlike a lookup result or a known provider.
        let guessed_host = matches!(suggestion, EndpointSuggestion::Host(_));
        ui.horizontal_wrapped(|ui| {
            if ui.button(label).clicked() {
                let change = match suggestion {
                    EndpointSuggestion::Preset(preset) => {
                        // Personal Gmail accounts cannot register an OAuth
                        // client; an app password is their practical route.
                        let auth = crate::provider::is_personal_google_address(user_text.as_str())
                            .then_some("password");
                        EndpointChange::Preset { preset, auth }
                    }
                    EndpointSuggestion::Host(host) => EndpointChange::Host(host),
                };
                self.request_endpoint_change(source, change);
            }
            if let Some(domain) = lookup_domain {
                let index = usize::from(!source);
                if self.autoconfig_requests[index].is_some() {
                    ui.spinner();
                    ui.label(
                        self.language
                            .message("ui.autoconfig-looking-up")
                            .replace("{}", &domain),
                    );
                    if ui
                        .button(self.language.message("ui.autoconfig-cancel"))
                        .clicked()
                    {
                        self.cancel_autoconfig_lookup(source);
                    }
                } else {
                    let label = self
                        .language
                        .message("ui.autoconfig-look-up")
                        .replace("{}", &domain);
                    let stopping = self.autoconfig_stopping(source);
                    if stopping {
                        ui.spinner();
                        ui.label(self.language.message("ui.autoconfig-stopping"));
                    }
                    let response = ui
                        .add_enabled(!stopping, egui::Button::new(label))
                        .on_hover_text(
                            self.language
                                .message("ui.autoconfig-look-up-hint")
                                .replace("{}", &domain),
                        );
                    if response.clicked() {
                        self.start_autoconfig_lookup(source, domain);
                    }
                }
            }
            ui.label(
                RichText::new(self.language.message(if guessed_host {
                    "ui.guessed-server-from-address"
                } else {
                    "ui.suggested-from-address"
                }))
                .size(12.0)
                .color(self.theme_colors().text_secondary),
            );
        });
    }

    fn render_username_suggestion(&mut self, ui: &mut egui::Ui, source: bool) {
        let index = usize::from(!source);
        let Some(suggestion) = self.autoconfig_username_suggestions[index].clone() else {
            return;
        };
        let current_user = if source {
            self.form.profile.source_user.trim()
        } else {
            self.form.profile.destination_user.trim()
        };
        let current_project_id = self
            .current_editable_project_id()
            .map(str::to_owned)
            .or_else(|| self.selected_project_id.clone());
        let current = suggestion.account_generation == self.account_generations[index]
            && suggestion.account_fingerprint == self.autoconfig_account_fingerprint(source)
            && suggestion.project_id == current_project_id
            && suggestion
                .original_address
                .eq_ignore_ascii_case(current_user);
        if !current {
            self.autoconfig_username_suggestions[index] = None;
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(
                self.language
                    .message("ui.autoconfig-username-suggestion")
                    .replace("{username}", &suggestion.suggested_username),
            );
            if ui
                .button(self.language.message("ui.use-suggested-username"))
                .clicked()
            {
                self.request_endpoint_change(
                    source,
                    EndpointChange::Username(suggestion.suggested_username),
                );
            }
        });
    }

    /// Ask the domain's own autoconfig endpoints for its IMAP settings on a
    /// worker thread. Runs only on the operator's click.
    pub(crate) fn start_autoconfig_lookup(&mut self, source: bool, domain: String) {
        let index = usize::from(!source);
        if self.autoconfig_lookup_pending(source) {
            return;
        }
        // A cancelled worker may still be finishing a request; never pile up
        // another one beside it.
        if self.autoconfig_stopping(source) {
            self.set_status(
                self.language.message("ui.autoconfig-stopping"),
                StatusSeverity::Info,
            );
            return;
        }
        let Some(slot) = self.autoconfig_slots.try_acquire() else {
            self.set_status(
                self.language.message("ui.autoconfig-busy"),
                StatusSeverity::Info,
            );
            return;
        };
        self.autoconfig_username_suggestions[index] = None;
        let (tx, rx) = std::sync::mpsc::channel();
        let request_id = uuid::Uuid::new_v4().to_string();
        let request = self.autoconfig_identity(source, &domain, &request_id);
        let email = request.user.clone();
        let control = crate::mail_autoconfig::LookupControl::default();
        self.autoconfig_receivers[index] = Some(rx);
        self.autoconfig_requests[index] = Some(request);
        self.autoconfig_controls[index] = Some(control.clone());
        std::thread::spawn(move || {
            let _slot = slot;
            let _finished = control.finish_on_drop();
            let result = crate::mail_autoconfig::discover(&domain, &email, &control);
            if !control.is_cancelled() {
                let _ = tx.send((request_id, source, domain, result));
            }
        });
    }

    /// Stop this account's lookup: the worker is told to stop before its
    /// next request, and its result has nowhere to go. A new lookup for the
    /// account waits until the worker has ended.
    pub(crate) fn cancel_autoconfig_lookup(&mut self, source: bool) {
        let index = usize::from(!source);
        if self.autoconfig_requests[index].take().is_some() {
            self.autoconfig_receivers[index] = None;
            if let Some(control) = &self.autoconfig_controls[index] {
                control.cancel();
            }
            self.set_status(
                self.language.message("ui.autoconfig-cancelled"),
                StatusSeverity::Info,
            );
        }
    }

    /// Tell every lookup worker of this workspace to stop. Called when the
    /// workspace is torn down (a workspace switch or quitting), so no
    /// abandoned worker keeps making requests for a state that is gone.
    pub(crate) fn cancel_all_autoconfig_lookups(&mut self) {
        self.autoconfig_requests = [None, None];
        self.autoconfig_receivers = [None, None];
        for control in self.autoconfig_controls.iter().flatten() {
            control.cancel();
        }
    }

    /// A cancelled lookup's worker that has not ended yet.
    pub(crate) fn autoconfig_stopping(&self, source: bool) -> bool {
        self.autoconfig_controls[usize::from(!source)]
            .as_ref()
            .is_some_and(|control| control.is_cancelled() && !control.is_finished())
    }

    pub(crate) fn autoconfig_lookup_pending(&self, source: bool) -> bool {
        self.autoconfig_requests[usize::from(!source)].is_some()
    }

    pub(crate) fn autoconfig_identity(
        &self,
        source: bool,
        domain: &str,
        request_id: &str,
    ) -> crate::ui::app_state::AutoconfigRequest {
        let user = if source {
            &self.form.profile.source_user
        } else {
            &self.form.profile.destination_user
        };
        let project_id = self
            .current_editable_project_id()
            .map(str::to_owned)
            .or_else(|| self.selected_project_id.clone());
        crate::ui::app_state::AutoconfigRequest {
            request_id: request_id.to_owned(),
            project_id,
            account_configuration_fingerprint: self.autoconfig_account_fingerprint(source),
            source,
            user: user.trim().to_owned(),
            provider: self.effective_provider(source),
            email_domain: email_domain(user),
            lookup_domain: normalized_mail_domain(domain),
            account_generation: self.account_generations[usize::from(!source)],
        }
    }

    /// A nonpersistent digest of every account setting that can affect
    /// discovery result applicability. The account generation also prevents
    /// an edit-and-revert cycle from making an old result current again.
    pub(crate) fn autoconfig_account_fingerprint(&self, source: bool) -> String {
        let mut digest = Sha256::new();
        let profile = &self.form.profile;
        let (host, port, user, tls, auth) = if source {
            (
                &profile.source_host,
                &profile.source_port,
                &profile.source_user,
                &profile.source_tls,
                &profile.source_auth,
            )
        } else {
            (
                &profile.destination_host,
                &profile.destination_port,
                &profile.destination_user,
                &profile.destination_tls,
                &profile.destination_auth,
            )
        };
        let project_id = self
            .current_editable_project_id()
            .map(str::to_owned)
            .or_else(|| self.selected_project_id.clone())
            .unwrap_or_default();
        for field in [
            if source { "source" } else { "destination" },
            self.effective_provider(source).qualification_id(),
            host.trim(),
            port.trim(),
            user.trim(),
            tls.trim(),
            auth.trim(),
            &project_id,
        ] {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        digest.update(self.account_generations[usize::from(!source)].to_le_bytes());
        digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub(crate) fn complete_autoconfig_lookup(
        &mut self,
        request_id: &str,
        source: bool,
        domain: &str,
        result: Result<crate::mail_autoconfig::DiscoveredImap, String>,
    ) {
        // Apply a lookup only to the account it was made for: an address or
        // provider edited meanwhile must never receive another domain's
        // server, and with it the credentials typed later.
        let index = usize::from(!source);
        let Some(requested) = self.autoconfig_requests[index].clone() else {
            return;
        };
        // A stale worker must not clear or overwrite the state of a newer
        // lookup, even when both requests are for the same domain and side.
        if requested.request_id != request_id {
            return;
        }
        self.autoconfig_requests[index] = None;
        if requested != self.autoconfig_identity(source, domain, request_id) {
            return;
        }
        match result {
            Ok(found) => {
                if found.auth == "unsupported" {
                    let methods = if found.unsupported_auth.is_empty() {
                        "no authentication method was published".to_owned()
                    } else {
                        found.unsupported_auth.join(", ")
                    };
                    let message = self
                        .language
                        .message("ui.autoconfig-unsupported-auth")
                        .replace("{methods}", &methods);
                    self.set_status(message, StatusSeverity::Warning);
                    return;
                }
                // Never overwrite a server the operator typed meanwhile.
                let host = if source {
                    &self.form.profile.source_host
                } else {
                    &self.form.profile.destination_host
                };
                if !host.trim().is_empty() {
                    return;
                }
                self.request_endpoint_change(
                    source,
                    EndpointChange::Discovered {
                        domain: domain.to_owned(),
                        found,
                        project_id: requested.project_id.clone(),
                        address: requested.user.clone(),
                    },
                );
            }
            Err(error) => self.set_status(error, StatusSeverity::Warning),
        }
    }

    /// Apply a change that would sign the account out, or hold it for
    /// review when the account already has credentials: the person sees the
    /// new settings, and that they will sign in again, before anything is
    /// forgotten. Without credentials there is nothing to lose.
    pub(crate) fn request_endpoint_change(&mut self, source: bool, change: EndpointChange) {
        let index = usize::from(!source);
        if !self.account_has_credentials(source) {
            self.endpoint_reviews[index] = None;
            self.apply_endpoint_change(source, change);
            return;
        }
        if let EndpointChange::Discovered { domain, .. } = &change {
            let message = self
                .language
                .message("ui.endpoint-review-needed")
                .replace("{domain}", domain);
            self.set_status(message, StatusSeverity::Info);
        }
        self.endpoint_reviews[index] = Some(crate::ui::app_state::EndpointReview {
            change,
            account_generation: self.account_generations[index],
            account_fingerprint: self.autoconfig_account_fingerprint(source),
        });
    }

    fn apply_endpoint_change(&mut self, source: bool, change: EndpointChange) {
        match change {
            EndpointChange::Discovered {
                domain,
                found,
                project_id,
                address,
            } => self.apply_discovered_imap(source, &domain, found, project_id, address),
            EndpointChange::Host(host) => {
                let field = if source {
                    &mut self.form.profile.source_host
                } else {
                    &mut self.form.profile.destination_host
                };
                *field = host;
                self.forget_account_credentials(source);
            }
            EndpointChange::Preset { preset, auth } => {
                self.apply_provider_preset_with_auth(source, preset, auth);
            }
            EndpointChange::Username(username) => {
                self.autoconfig_username_suggestions[usize::from(!source)] = None;
                if source {
                    self.form.profile.source_user = username;
                } else {
                    self.form.profile.destination_user = username;
                }
                self.forget_account_credentials(source);
            }
        }
    }

    fn apply_discovered_imap(
        &mut self,
        source: bool,
        domain: &str,
        found: crate::mail_autoconfig::DiscoveredImap,
        project_id: Option<String>,
        address: String,
    ) {
        let index = usize::from(!source);
        let username_suggestion = found.username.clone().filter(|suggestion| {
            let current = if source {
                &self.form.profile.source_user
            } else {
                &self.form.profile.destination_user
            };
            !suggestion.trim().is_empty() && !suggestion.eq_ignore_ascii_case(current.trim())
        });
        let profile = &mut self.form.profile;
        let (host, port, tls, auth) = if source {
            (
                &mut profile.source_host,
                &mut profile.source_port,
                &mut profile.source_tls,
                &mut profile.source_auth,
            )
        } else {
            (
                &mut profile.destination_host,
                &mut profile.destination_port,
                &mut profile.destination_tls,
                &mut profile.destination_auth,
            )
        };
        // Never overwrite a server the operator typed meanwhile.
        if !host.trim().is_empty() {
            return;
        }
        let new_auth: String = found.auth.into();
        let identity_changed = host.trim() != found.host.trim()
            || port.trim() != found.port.trim()
            || tls.trim() != found.tls
            || auth.trim() != new_auth.trim();
        *host = found.host.clone();
        *port = found.port.clone();
        *tls = found.tls.into();
        *auth = new_auth;
        // Credentials stay bound to the server they were entered for,
        // so a new server clears them. Say so: a success message alone
        // would read as if the password were still there.
        let cleared_credentials = identity_changed && self.account_has_credentials(source);
        if identity_changed {
            self.forget_account_credentials(source);
        }
        let username_suggestion =
            username_suggestion.map(|name| crate::ui::app_state::UsernameSuggestion {
                account_generation: self.account_generations[index],
                account_fingerprint: self.autoconfig_account_fingerprint(source),
                project_id,
                original_address: address,
                suggested_username: name,
            });
        self.autoconfig_username_suggestions[index] = username_suggestion;
        let text = self
            .language
            .message(if cleared_credentials {
                "ui.autoconfig-found-reenter-credentials"
            } else {
                "ui.autoconfig-found"
            })
            .replace("{domain}", domain)
            .replace("{server}", &format!("{}:{}", found.host, found.port));
        self.set_status(
            text,
            if cleared_credentials {
                StatusSeverity::Warning
            } else {
                StatusSeverity::Success
            },
        );
    }

    /// The held change for this account, unless the account was edited
    /// after it was proposed (then it is dropped).
    pub(crate) fn current_endpoint_review(
        &mut self,
        source: bool,
    ) -> Option<crate::ui::app_state::EndpointReview> {
        let index = usize::from(!source);
        let review = self.endpoint_reviews[index].clone()?;
        if review.account_generation != self.account_generations[index]
            || review.account_fingerprint != self.autoconfig_account_fingerprint(source)
        {
            self.endpoint_reviews[index] = None;
            return None;
        }
        Some(review)
    }

    /// The person's answer to a held change: use it (and sign in again) or
    /// keep the current settings and credentials.
    pub(crate) fn resolve_endpoint_review(&mut self, source: bool, use_change: bool) {
        let Some(review) = self.current_endpoint_review(source) else {
            return;
        };
        if use_change {
            self.apply_endpoint_change(source, review.change);
        } else if let EndpointChange::Discovered {
            found,
            project_id,
            address,
            ..
        } = review.change
        {
            let current_user = if source {
                self.form.profile.source_user.trim()
            } else {
                self.form.profile.destination_user.trim()
            };
            if let Some(suggested_username) = found.username.filter(|suggestion| {
                !suggestion.trim().is_empty() && !suggestion.eq_ignore_ascii_case(current_user)
            }) {
                let index = usize::from(!source);
                self.autoconfig_username_suggestions[index] =
                    Some(crate::ui::app_state::UsernameSuggestion {
                        account_generation: self.account_generations[index],
                        account_fingerprint: self.autoconfig_account_fingerprint(source),
                        project_id,
                        original_address: address,
                        suggested_username,
                    });
            }
        }
        self.endpoint_reviews[usize::from(!source)] = None;
    }

    /// Show a held change and let the person use or keep it. It disappears
    /// when the account is edited meanwhile.
    fn render_endpoint_review(&mut self, ui: &mut egui::Ui, source: bool) {
        let Some(review) = self.current_endpoint_review(source) else {
            return;
        };
        let proposal = match &review.change {
            EndpointChange::Discovered { domain, found, .. } => self
                .language
                .message("ui.endpoint-review-discovered")
                .replace("{domain}", domain)
                .replace("{server}", &format!("{}:{}", found.host, found.port))
                .replace("{security}", &found.tls.to_ascii_uppercase()),
            EndpointChange::Host(host) => self
                .language
                .message("ui.endpoint-review-host")
                .replace("{server}", host),
            EndpointChange::Preset { preset, .. } => self
                .language
                .message("ui.endpoint-review-provider")
                .replace("{provider}", self.language.text(preset.display_name())),
            EndpointChange::Username(username) => self
                .language
                .message("ui.endpoint-review-username")
                .replace("{username}", username),
        };
        let p = &self.form.profile;
        let current = if source {
            [
                &p.source_host,
                &p.source_port,
                &p.source_tls,
                &p.source_auth,
                &p.source_user,
            ]
        } else {
            [
                &p.destination_host,
                &p.destination_port,
                &p.destination_tls,
                &p.destination_auth,
                &p.destination_user,
            ]
        }
        .map(Clone::clone);
        let current = current.each_ref().map(String::as_str);
        let mut proposed = current;
        match &review.change {
            EndpointChange::Preset { preset, auth } => {
                let d = preset.defaults();
                proposed = [d.host, d.port, d.tls, auth.unwrap_or(d.auth), current[4]];
            }
            EndpointChange::Discovered { found, .. } => {
                proposed = [&found.host, &found.port, found.tls, found.auth, current[4]]
            }
            EndpointChange::Host(host) => proposed[0] = host,
            EndpointChange::Username(user) => proposed[4] = user,
        }
        let colors = self.theme_colors();
        egui::Frame::group(ui.style())
            .stroke(egui::Stroke::new(1.0, colors.warning))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(self.language.message("ui.endpoint-review-title"))
                        .strong()
                        .family(crate::ui::fonts::medium()),
                );
                ui.label(proposal);
                egui::Grid::new(("endpoint-review", source))
                    .striped(true)
                    .show(ui, |ui| {
                        ui.label("");
                        ui.strong(self.language.message("ui.endpoint-review-current"));
                        ui.strong(self.language.message("ui.endpoint-review-proposed"));
                        ui.end_row();
                        for (i, key) in [
                            "ui.endpoint-review-server",
                            "ui.endpoint-review-port",
                            "ui.endpoint-review-encryption",
                            "ui.endpoint-review-auth",
                            "ui.endpoint-review-user",
                        ]
                        .iter()
                        .enumerate()
                        {
                            ui.label(self.language.message(key));
                            ui.label(current[i]);
                            if proposed[i] != current[i] {
                                ui.strong(proposed[i]);
                            } else {
                                ui.label(proposed[i]);
                            }
                            ui.end_row();
                        }
                    });
                ui.label(
                    RichText::new(self.language.message("ui.endpoint-review-sign-in-again"))
                        .color(colors.warning),
                );
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button(self.language.message("ui.endpoint-review-use"))
                        .clicked()
                    {
                        self.resolve_endpoint_review(source, true);
                    }
                    if ui
                        .button(self.language.message("ui.endpoint-review-keep"))
                        .clicked()
                    {
                        self.resolve_endpoint_review(source, false);
                    }
                });
            });
    }

    pub(crate) fn effective_provider(&self, source: bool) -> crate::ProviderPreset {
        let (selected, host) = if source {
            (self.source_provider, &self.form.profile.source_host)
        } else {
            (
                self.destination_provider,
                &self.form.profile.destination_host,
            )
        };
        if selected == crate::ProviderPreset::GenericImap {
            crate::ProviderPreset::infer_from_host(host).unwrap_or(selected)
        } else {
            selected
        }
    }

    fn provider_picker(&mut self, ui: &mut egui::Ui, source: bool) {
        let current = self.effective_provider(source);
        let mut selected = current;
        crate::ui::form_row(ui, self.language.message("ui.provider"), |ui| {
            egui::ComboBox::from_id_salt(("provider_preset", source))
                .selected_text(self.language.text(current.display_name()))
                // Span the field column like Server and User below.
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    for preset in crate::ProviderPreset::ALL {
                        ui.selectable_value(
                            &mut selected,
                            preset,
                            self.language.text(preset.display_name()),
                        );
                    }
                })
        });
        if selected != current {
            self.apply_provider_preset(source, selected);
        }
        if selected != crate::ProviderPreset::GenericImap {
            ui.label(
                RichText::new(self.language.text(selected.defaults().note))
                    .size(12.0)
                    .color(self.theme_colors().text_secondary),
            );
        }
    }

    pub(crate) fn keyring_dialog(&mut self, ctx: &egui::Context) {
        if !self.keyring_open {
            return;
        }
        let mut open = self.keyring_open;
        crate::ui::dialog_window(ctx, self.language.message("ui.os-keyring-credentials"), 620.0)
            .open(&mut open)
            .show(ctx, |ui| {
 crate::ui::dialog_body(ui, |ui| {
                ui.label(
                    RichText::new(
                    self.language.message("ui.keyring-ids-are-non-secret-references-saved-in-the-profile-passwords-and-oa-ec6c7dd669"),
                    )
                    .color(self.theme_colors().text_secondary),
                );
                ui.add_space(8.0);
                let editable = !self.running()
                    && !self.oauth_cleanup_active()
                    && self.manual_oauth_refresh_receiver.is_none()
                    && self.oauth_authorization_receiver.is_none()
                    && !self.keyring_operation_pending();
                ui.add_enabled_ui(editable, |ui| {
                    ui.horizontal(|ui| {
                        let field_label = ui.label(self.language.message("ui.source-id"));
                        crate::ui::LabelledField::link_label(&crate::ui::text_field(ui, &mut self.form.profile.source_credential_id), &field_label);
                    });
                    ui.horizontal(|ui| {
                        let field_label = ui.label(self.language.message("ui.destination-id"));
                        crate::ui::LabelledField::link_label(&crate::ui::text_field(ui, &mut self.form.profile.destination_credential_id), &field_label);
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let source_label = if auth_method_is_oauth(&self.form.profile.source_auth) {
                            self.language.message("ui.store-source-token")
                        } else {
                            self.language.message("ui.store-source-password")
                        };
                        if ui.button(source_label).clicked() {
                            self.begin_keyring_operation(KeyringOperation::StorePassword { source: true });
                        }
                        if ui.button(self.language.message("ui.load-source")).clicked() {
                            self.begin_keyring_operation(KeyringOperation::LoadPassword { source: true });
                        }
                        if ui.button(self.language.message("ui.delete-source")).clicked() {
                            self.credential_delete_confirmation =
                                Some(CredentialDeleteTarget::Password { source: true });
                        }
                    });
                    ui.horizontal(|ui| {
                        let destination_label = if auth_method_is_oauth(&self.form.profile.destination_auth) {
                            self.language.message("ui.store-destination-token")
                        } else {
                            self.language.message("ui.store-destination-password")
                        };
                        if ui.button(destination_label).clicked() {
                            self.begin_keyring_operation(KeyringOperation::StorePassword { source: false });
                        }
                        if ui.button(self.language.message("ui.load-destination")).clicked() {
                            self.begin_keyring_operation(KeyringOperation::LoadPassword { source: false });
                        }
                        if ui.button(self.language.message("ui.delete-destination")).clicked() {
                            self.credential_delete_confirmation =
                                Some(CredentialDeleteTarget::Password { source: false });
                        }
                    });
                });
                if !editable {
                    ui.label(RichText::new(self.language.message("ui.credential-settings-are-locked-while-a-migration-is-running-or-oauth-refres-57304003d5")).color(self.theme_colors().text_secondary));
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        self.language.message("ui.this-is-password-storage-not-oauth-modern-auth-do-not-use-it-as-a-substitut-6c48271e27"),
                    )
                    .size(12.0)
                    .color(self.theme_colors().danger),
                );
                ui.separator();
                self.oauth_authorization_section(ui, editable, ctx, None);
                self.oauth_cleanup_review_section(ui);
                ui.separator();
                self.oauth_refresh_section(ui, editable);
            });
            });
        self.keyring_open = open;
        self.oauth_cleanup_confirmation_dialog(ctx);
    }

    fn oauth_cleanup_review_section(&mut self, ui: &mut egui::Ui) {
        if self.oauth_cleanup_review_ids.is_empty() {
            return;
        }
        ui.separator();
        ui.heading(self.language.message("ui.oauth-cleanup-review-title"));
        ui.label(
            RichText::new(self.language.message("ui.oauth-cleanup-review-warning"))
                .size(12.0)
                .color(self.theme_colors().warning),
        );
        let pending = self.oauth_cleanup_review_ids.clone();
        for credential_id in pending {
            ui.horizontal_wrapped(|ui| {
                ui.monospace(&credential_id);
                if ui
                    .add_enabled(
                        self.workspace_switch_allowed(),
                        egui::Button::new(self.language.message("ui.oauth-cleanup-review-action")),
                    )
                    .clicked()
                {
                    self.oauth_cleanup_confirmation = Some(credential_id.clone());
                }
            });
        }
    }

    fn oauth_cleanup_confirmation_dialog(&mut self, ctx: &egui::Context) {
        let Some(credential_id) = self.oauth_cleanup_confirmation.clone() else {
            return;
        };
        let mut confirm = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::new("oauth_cleanup_confirmation")).show(ctx, |ui| {
            ui.set_min_width(520.0);
            crate::ui::dialog_body(ui, |ui| {
                ui.label(
                    RichText::new(
                        self.language
                            .message("ui.oauth-cleanup-review-confirm-warning"),
                    )
                    .color(self.theme_colors().warning),
                );
                ui.add_space(8.0);
                ui.monospace(&credential_id);
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(self.language.message("ui.oauth-cleanup-remove"))
                        .clicked()
                    {
                        confirm = true;
                    }
                    if ui.button(self.language.message("ui.cancel")).clicked() {
                        cancel = true;
                    }
                });
            });
        });
        if confirm {
            self.oauth_cleanup_confirmation = None;
            self.start_reviewed_oauth_cleanup(credential_id);
        } else if cancel {
            self.oauth_cleanup_confirmation = None;
        }
    }

    fn start_reviewed_oauth_cleanup(&mut self, credential_id: String) {
        if !self.workspace_switch_allowed() {
            self.set_status(
                self.language
                    .message("ui.oauth-cleanup-cannot-start-during-operation"),
                StatusSeverity::Warning,
            );
            return;
        }
        let Some(ledger_path) = self
            .state_path
            .clone()
            .filter(|_| self.persistence_available)
        else {
            self.set_status(
                self.language.message("ui.oauth-workspace-required"),
                StatusSeverity::Warning,
            );
            return;
        };
        let report = self.oauth_cleanup_sender.clone();
        let activity = self.oauth_cleanup_activity.clone();
        let active_profile = self.form.profile.clone();
        let spawn_failure_credential_id = credential_id.clone();
        let worker = crate::ui::spawn_oauth_cleanup_worker(
            "mailswiftsync-oauth-cleanup-review",
            activity.clone(),
            move || {
                let cleanup_result = crate::oauth_refresh::durable::with_oauth_refresh_lock(
                    &credential_id,
                    || {
                        remove_reviewed_oauth_credential(
                            &ledger_path,
                            &credential_id,
                            &active_profile,
                            crate::migration_plan::Form::load,
                            crate::oauth_authorize::delete_generated_oauth_refresh_credential_locked,
                        )
                    },
                );
                match cleanup_result {
                    Ok(ReviewedCleanupOutcome::Deleted) => {
                        crate::ui::report_oauth_cleanup_resolved(
                            &report,
                            &activity,
                            credential_id.clone(),
                            format!(
                                "OAuth credential {credential_id} was removed from the keyring and its cleanup record was cleared."
                            ),
                        )
                    }
                    Ok(ReviewedCleanupOutcome::Attached) => {
                        crate::ui::report_oauth_cleanup_resolved(
                            &report,
                            &activity,
                            credential_id.clone(),
                            format!(
                                "OAuth credential {credential_id} is attached; its cleanup record was cleared without deleting the keyring entry."
                            ),
                        )
                    }
                    Ok(ReviewedCleanupOutcome::MissingRecord) => {
                        crate::ui::report_oauth_cleanup_resolved(
                            &report,
                            &activity,
                            credential_id.clone(),
                            format!(
                                "OAuth credential {credential_id} has no cleanup record; no keyring deletion was performed."
                            ),
                        )
                    }
                    Err(error) => crate::ui::report_oauth_cleanup_review(
                        &report,
                        &activity,
                        credential_id.clone(),
                        format!(
                            "OAuth credential {credential_id} remains queued for review: {error}"
                        ),
                    ),
                }
            },
        );
        match worker {
            Ok(worker) => self.oauth_cleanup_workers.push(worker),
            Err(error) => crate::ui::report_oauth_cleanup_review(
                &self.oauth_cleanup_sender,
                &self.oauth_cleanup_activity,
                spawn_failure_credential_id.clone(),
                format!(
                    "OAuth credential {spawn_failure_credential_id} remains queued for review; could not start cleanup worker: {error}"
                ),
            ),
        }
    }

    /// Browser OAuth authorization. `fixed_side` is set when an account card
    /// hosts the flow: the side and provider then come from that card.
    fn oauth_authorization_section(
        &mut self,
        ui: &mut egui::Ui,
        editable: bool,
        ctx: &egui::Context,
        fixed_side: Option<bool>,
    ) {
        if self.oauth_authorization_receiver.is_none() {
            self.sync_oauth_login_hint();
        }
        if fixed_side.is_none() {
            ui.heading(self.language.message("ui.connect-provider-account"));
        }
        let durable_oauth_ready = self.persistence_available && self.state_path.is_some();
        if !durable_oauth_ready {
            ui.colored_label(
                self.theme_colors().warning,
                self.language.message("ui.oauth-workspace-required"),
            );
            if ui
                .button(self.language.message("ui.workspace-choose-folder"))
                .clicked()
                && let Some(path) = crate::ui::bootstrap_failure::choose_workspace_folder()
            {
                self.workspace_restart_request =
                    Some(crate::workspace_location::WorkspaceAction::CreateNew(path));
            }
        }
        ui.label(
            RichText::new(self.language.message("ui.oauth-app-registration-required"))
                .size(12.0)
                .color(self.theme_colors().text_secondary),
        );
        self.oauth_registration_guide(ui);
        let mut start = false;
        let pending = self.oauth_authorization_receiver.is_some();
        ui.add_enabled_ui(editable, |ui| {
            if fixed_side.is_none() {
                ui.horizontal(|ui| {
                    ui.label(self.language.message("ui.connect-account-side"));
                    ui.selectable_value(
                        &mut self.oauth_authorization_source,
                        true,
                        self.language.message("ui.source"),
                    );
                    ui.selectable_value(
                        &mut self.oauth_authorization_source,
                        false,
                        self.language.message("ui.destination"),
                    );
                });
                let provider_before = self.oauth_authorization_provider.clone();
                ui.horizontal(|ui| {
                    let field_label = ui.label(self.language.message("ui.provider"));
                    crate::ui::LabelledField::link_label(
                        &egui::ComboBox::from_id_salt("oauth_authorization_provider")
                            .selected_text(match self.oauth_authorization_provider.as_str() {
                                "microsoft" => "Microsoft 365",
                                _ => "Google Workspace",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.oauth_authorization_provider,
                                    "google".into(),
                                    "Google Workspace",
                                );
                                ui.selectable_value(
                                    &mut self.oauth_authorization_provider,
                                    "microsoft".into(),
                                    "Microsoft 365",
                                );
                            }),
                        &field_label,
                    );
                });
                if self.oauth_authorization_provider != provider_before {
                    self.oauth_authorization_client_id.clear();
                    self.prefill_oauth_registration();
                }
            }
            if self.oauth_authorization_provider == "microsoft" {
                ui.horizontal(|ui| {
                    let field_label = ui.label(self.language.message("ui.microsoft-tenant"));
                    crate::ui::LabelledField::link_label(
                        &crate::ui::text_field(ui, &mut self.oauth_authorization_tenant),
                        &field_label,
                    );
                });
                if let Some(problem) =
                    crate::oauth_onboarding::tenant_problem(&self.oauth_authorization_tenant)
                {
                    ui.label(
                        RichText::new(self.language.text(problem))
                            .small()
                            .color(self.theme_colors().warning),
                    );
                }
            }
            ui.horizontal(|ui| {
                let field_label = ui.label(self.language.message("ui.oauth-client-id"));
                crate::ui::LabelledField::link_label(
                    &crate::ui::text_field(ui, &mut self.oauth_authorization_client_id),
                    &field_label,
                );
            });
            if let Some(problem) = crate::oauth_onboarding::client_id_problem(
                &self.oauth_authorization_provider,
                &self.oauth_authorization_client_id,
            ) {
                ui.label(
                    RichText::new(self.language.text(problem))
                        .small()
                        .color(self.theme_colors().warning),
                );
            }
            ui.horizontal(|ui| {
                let field_label =
                    ui.label(self.language.message("ui.oauth-client-secret-optional"));
                crate::ui::LabelledField::link_label(
                    &ui.add(
                        crate::ui::field(self.oauth_authorization_client_secret.as_mut_string())
                            .password(true),
                    ),
                    &field_label,
                );
            });
            ui.horizontal(|ui| {
                let field_label = ui.label(self.language.message("ui.sign-in-hint-optional"));
                crate::ui::LabelledField::link_label(
                    &crate::ui::text_field(ui, &mut self.oauth_authorization_login_hint),
                    &field_label,
                );
            });
            let side = self.oauth_authorization_source;
            let mut target = self.oauth_keyring_draft[usize::from(!side)]
                .clone()
                .unwrap_or_else(|| self.oauth_keyring_target(side).to_owned());
            ui.horizontal(|ui| {
                let field_label = ui.label(self.language.message("ui.os-keyring-id"));
                let response = crate::ui::text_field(ui, &mut target);
                if response.changed() {
                    self.oauth_keyring_draft[usize::from(!side)] = Some(target);
                }
                crate::ui::LabelledField::link_label(&response, &field_label);
            });
            let provider_label = if self.oauth_authorization_provider == "microsoft" {
                "Microsoft 365"
            } else {
                "Google Workspace"
            };
            let start_label = self
                .language
                .message("ui.connect-account-in-browser")
                .replace("{}", provider_label);
            // A malformed client ID or tenant would only fail in the browser.
            let registration_valid = crate::oauth_onboarding::client_id_problem(
                &self.oauth_authorization_provider,
                &self.oauth_authorization_client_id,
            )
            .is_none()
                && (self.oauth_authorization_provider != "microsoft"
                    || crate::oauth_onboarding::tenant_problem(&self.oauth_authorization_tenant)
                        .is_none());
            start = if fixed_side.is_some() && !pending {
                ui.add_enabled_ui(registration_valid && durable_oauth_ready, |ui| {
                    crate::ui::primary_button(ui, &start_label)
                })
                .inner
                .clicked()
            } else {
                ui.add_enabled(
                    !pending && registration_valid && durable_oauth_ready,
                    egui::Button::new(start_label),
                )
                .clicked()
            };
        });
        if start {
            self.start_oauth_authorization(ctx);
        }
        if pending {
            let stage = self.oauth_authorization_stage;
            let waiting_for_browser =
                stage == Some(crate::ui::app_state::OAuthAuthorizationStage::WaitingForBrowser);
            ui.horizontal(|ui| {
                ui.label(self.language.message(match stage {
                    Some(crate::ui::app_state::OAuthAuthorizationStage::WaitingForBrowser) => {
                        "ui.waiting-for-provider-browser-authorization"
                    }
                    Some(crate::ui::app_state::OAuthAuthorizationStage::ExchangingCode) => {
                        "ui.oauth-code-received-completing-authorization"
                    }
                    Some(crate::ui::app_state::OAuthAuthorizationStage::TestingRefresh) => {
                        "ui.testing-oauth-token-refresh"
                    }
                    Some(crate::ui::app_state::OAuthAuthorizationStage::VerifyingImap) => {
                        "ui.verifying-imap-authentication"
                    }
                    Some(crate::ui::app_state::OAuthAuthorizationStage::SavingCredential) => {
                        "ui.saving-oauth-credential"
                    }
                    None => "ui.waiting-for-provider-browser-authorization",
                }));
                if stage == Some(crate::ui::app_state::OAuthAuthorizationStage::SavingCredential) {
                    ui.label(self.language.message("ui.wait-for-keyring-save"));
                } else if ui
                    .button(self.language.text("Cancel authorization"))
                    .clicked()
                    && let Some(cancel) = &self.oauth_authorization_cancel
                {
                    cancel.store(true, std::sync::atomic::Ordering::Release);
                }
            });
            if waiting_for_browser {
                ui.label(
                    self.language
                        .message("ui.register-this-loopback-redirect-uri"),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(&self.oauth_authorization_redirect_uri).monospace(),
                    )
                    .selectable(true),
                );
            }
        }
        if let Some(result) = self.oauth_authorization_result.as_ref() {
            ui.separator();
            ui.heading(self.language.message("ui.last-oauth-validation"));
            let stale = result.marker != self.current_oauth_marker(result.source);
            if stale {
                ui.label(
                    RichText::new(
                        self.language
                            .message("ui.oauth-validation-settings-changed"),
                    )
                    .color(self.theme_colors().warning),
                );
            }
            ui.label(format!(
                "{} · {}",
                if result.source {
                    self.language.message("ui.source")
                } else {
                    self.language.message("ui.destination")
                },
                result.provider
            ));
            ui.label(format!(
                "{}: {}",
                self.language.message("ui.tenant-setting"),
                if result.tenant.is_empty() {
                    self.language.message("ui.not-applicable")
                } else {
                    &result.tenant
                }
            ));
            ui.label(format!(
                "{}: {}",
                self.language.message("ui.oauth-authorization-stored"),
                if result.stored {
                    self.language.message("ui.saved")
                } else {
                    self.language.message("ui.not-saved")
                },
            ));
            ui.label(format!(
                "{}: {}",
                self.language.message("ui.oauth-token-refresh-tested"),
                if result.refresh_tested {
                    self.language.message("ui.tested")
                } else {
                    self.language.message("ui.not-tested")
                },
            ));
            ui.label(format!(
                "{} {} · {}",
                if result.imap_authenticated && !stale {
                    "✓"
                } else {
                    "○"
                },
                self.language.message("ui.imap-authentication-verified-for"),
                result.mailbox
            ));
            ui.label(format!(
                "{}: {} ({})",
                self.language.message("ui.last-checked"),
                result.checked_at,
                self.language.message("ui.this-session-only")
            ));
            if result.stored {
                ui.label(self.language.message("ui.save-oauth-settings-in-profile"));
            }
            if let Some(detail) = &result.detail {
                ui.label(RichText::new(detail).color(self.theme_colors().warning));
            }
        }
    }

    fn start_oauth_authorization(&mut self, ctx: &egui::Context) {
        if self.oauth_cleanup_active() || !self.workspace_switch_allowed() {
            self.set_status(
                self.language
                    .message("ui.oauth-cleanup-wait-before-oauth-authorization"),
                StatusSeverity::Warning,
            );
            return;
        }
        if !self.persistence_available || self.state_path.is_none() {
            self.set_status(
                self.language.message("ui.oauth-workspace-required"),
                StatusSeverity::Warning,
            );
            return;
        }
        let source = self.oauth_authorization_source;
        let provider = self.oauth_authorization_provider.clone();
        let tenant = if provider == "microsoft" {
            self.oauth_authorization_tenant.trim().to_owned()
        } else {
            String::new()
        };
        let client_id = self.oauth_authorization_client_id.trim().to_owned();
        let (host, port, user, tls, ca_bundle, pin) = if source {
            (
                self.form.profile.source_host.clone(),
                self.form.profile.source_port.clone(),
                self.form.profile.source_user.clone(),
                self.form.profile.source_tls.clone(),
                self.form.profile.source_ca_bundle.clone(),
                self.form.profile.source_certificate_pin_sha256.clone(),
            )
        } else {
            (
                self.form.profile.destination_host.clone(),
                self.form.profile.destination_port.clone(),
                self.form.profile.destination_user.clone(),
                self.form.profile.destination_tls.clone(),
                self.form.profile.destination_ca_bundle.clone(),
                self.form.profile.destination_certificate_pin_sha256.clone(),
            )
        };
        let temporary_keyring_id = default_oauth_keyring_id(source, &user);
        self.oauth_keyring_draft[usize::from(!source)] = Some(temporary_keyring_id.clone());
        let keyring_id = temporary_keyring_id;
        if let Err(error) = crate::oauth_authorize::validate_keyring_id(&keyring_id) {
            self.set_status(error, StatusSeverity::Error);
            return;
        }
        if user.trim().is_empty() {
            self.set_status(
                self.language
                    .message("ui.configure-mailbox-user-before-oauth-authorization"),
                StatusSeverity::Warning,
            );
            return;
        }
        let endpoint = match crate::imap_probe::endpoint_for_probe(&host, &port) {
            Ok(endpoint) => endpoint,
            Err(error) => {
                self.set_status(error, StatusSeverity::Error);
                return;
            }
        };
        let overrides = crate::oauth_authorize::ProviderOverrides {
            tenant: (provider == "microsoft").then_some(tenant.clone()),
            ..crate::oauth_authorize::ProviderOverrides::default()
        };
        let client_secret = (!self.oauth_authorization_client_secret.is_empty())
            .then(|| self.oauth_authorization_client_secret.clone());
        let (authorization, url) = match crate::oauth_authorize::PendingAuthorization::begin(
            &provider,
            overrides,
            &client_id,
            client_secret,
            (!self.oauth_authorization_login_hint.trim().is_empty())
                .then_some(self.oauth_authorization_login_hint.trim()),
        ) {
            Ok(value) => value,
            Err(error) => {
                self.set_status(error, StatusSeverity::Error);
                return;
            }
        };
        let redirect_uri = authorization.redirect_uri().to_owned();
        let marker = self.current_oauth_marker(source);
        let request_id = uuid::Uuid::new_v4().to_string();
        self.oauth_authorization_active_request =
            Some((request_id.clone(), source, marker.clone()));
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let mailbox = user.clone();
        let provider_label = if provider == "microsoft" {
            "Microsoft 365"
        } else {
            "Google Workspace"
        }
        .to_owned();
        let result_tenant = tenant.clone();
        let (sender, receiver) = mpsc::channel();
        let spawn = std::thread::Builder::new()
            .name("mailswiftsync-oauth-authorization-ui".into())
            .spawn(move || {
                let _ = sender.send(crate::ui::app_state::OAuthAuthorizationMessage::Progress(
                    crate::ui::app_state::OAuthAuthorizationStage::WaitingForBrowser,
                ));
                let mut result = crate::ui::app_state::OAuthAuthorizationResult {
                    request_id,
                    source,
                    marker,
                    provider: provider_label,
                    tenant: result_tenant,
                    mailbox: mailbox.clone(),
                    checked_at: String::new(),
                    stored: false,
                    refresh_tested: false,
                    imap_authenticated: false,
                    cancelled: false,
                    detail: None,
                    pending_config: None,
                    stored_credential_id: None,
                };
                match authorization.complete(&worker_cancel, |progress| {
                    let stage = match progress {
                        crate::oauth_authorize::AuthorizationProgress::CodeReceived => {
                            crate::ui::app_state::OAuthAuthorizationStage::ExchangingCode
                        }
                        crate::oauth_authorize::AuthorizationProgress::ConfigurationExchanged => {
                            crate::ui::app_state::OAuthAuthorizationStage::TestingRefresh
                        }
                    };
                    let _ = sender.send(
                        crate::ui::app_state::OAuthAuthorizationMessage::Progress(stage),
                    );
                }) {
                    Ok(mut config) => {
                        let _ = sender.send(
                            crate::ui::app_state::OAuthAuthorizationMessage::Progress(
                                crate::ui::app_state::OAuthAuthorizationStage::TestingRefresh,
                            ),
                        );
                        let refresh = crate::oauth_refresh::refresh_access_token(
                            &crate::oauth_refresh::RefreshRequest {
                                token_endpoint: &config.token_endpoint,
                                client_id: &config.client_id,
                                client_secret: Some(config.client_secret.as_str()),
                                refresh_token: config.refresh_token.as_str(),
                            },
                        );
                        match refresh {
                            Ok(token) => {
                                result.refresh_tested = true;
                                if let Some(rotated) = token.refresh_token {
                                    config.refresh_token = rotated;
                                }
                                let _ = sender.send(
                                    crate::ui::app_state::OAuthAuthorizationMessage::Progress(
                                        crate::ui::app_state::OAuthAuthorizationStage::VerifyingImap,
                                    ),
                                );
                                let credential = token.access_token.as_str();
                                match crate::imap_probe::probe_tls_authentication_with_transport(
                                    &endpoint,
                                    &user,
                                    credential,
                                    "oauth2",
                                    &tls,
                                    &ca_bundle,
                                    &pin,
                                ) {
                                    Ok(()) => {
                                        result.imap_authenticated = true;
                                        result.pending_config = Some(config);
                                    }
                                    Err(error) => {
                                        result.detail = Some(format!(
                                            "OAuth authorization and token refresh succeeded, but IMAP authentication failed: {error}"
                                        ));
                                    }
                                }
                            }
                            Err(error) => {
                                result.detail = Some(format!(
                                    "OAuth authorization completed, but token refresh failed: {error}"
                                ));
                            }
                        }
                    }
                    Err(error) => result.detail = Some(error),
                }
                result.checked_at = jiff::ZonedDateTime::now()
                    .strftime("%Y-%m-%d %H:%M:%S %Z")
                    .to_string();
                result.cancelled = worker_cancel.load(std::sync::atomic::Ordering::Acquire);
                let _ = sender.send(crate::ui::app_state::OAuthAuthorizationMessage::Finished(
                    result,
                ));
            });
        match spawn {
            Ok(_) => {
                self.oauth_authorization_receiver = Some(receiver);
                self.oauth_authorization_cancel = Some(cancel);
                self.oauth_authorization_stage =
                    Some(crate::ui::app_state::OAuthAuthorizationStage::WaitingForBrowser);
                self.oauth_authorization_redirect_uri = redirect_uri;
                self.oauth_authorization_result = None;
                self.oauth_authorization_client_secret = SecretString::default();
                ctx.open_url(egui::OpenUrl::new_tab(url));
                self.set_status(
                    self.language
                        .message("ui.oauth-browser-opened-waiting-for-authorization"),
                    StatusSeverity::Info,
                );
            }
            Err(error) => {
                self.oauth_authorization_active_request = None;
                self.set_status(
                    format!("Could not start OAuth authorization worker: {error}"),
                    StatusSeverity::Error,
                );
            }
        }
    }

    pub(crate) fn complete_oauth_authorization(
        &mut self,
        result: crate::ui::app_state::OAuthAuthorizationResult,
    ) {
        // Obsolete success, failure, or cancellation must have no visible
        // side effect on the account currently being edited.
        let request_is_current = self
            .oauth_authorization_active_request
            .as_ref()
            .is_some_and(|(request_id, source, marker)| {
                request_id == &result.request_id
                    && *source == result.source
                    && marker == &result.marker
            });
        if !request_is_current {
            return;
        }
        if result.marker != self.current_oauth_marker(result.source) {
            self.oauth_authorization_active_request = None;
            return;
        }
        if result.cancelled {
            self.set_status(
                "OAuth authorization was cancelled. No new credential was saved.",
                StatusSeverity::Info,
            );
            self.oauth_authorization_active_request = None;
            self.oauth_authorization_result = Some(result);
            return;
        }
        if result.refresh_tested && result.imap_authenticated && result.pending_config.is_some() {
            self.start_oauth_credential_persistence(result);
            return;
        }
        self.publish_oauth_authorization(result);
    }

    fn start_oauth_credential_persistence(
        &mut self,
        mut result: crate::ui::app_state::OAuthAuthorizationResult,
    ) {
        // Authorization always creates a fresh keyring reference. This worker
        // can therefore never overwrite a credential if settings change while
        // keyring IPC is in progress.
        let target = self.oauth_keyring_target(result.source).to_owned();
        if let Err(error) = validate_oauth_cleanup_target(&target) {
            result.detail = Some(format!(
                "The mailbox authenticated, but its OAuth credential reference is invalid: {error}"
            ));
            self.publish_oauth_authorization(result);
            return;
        }
        let Some(cleanup_ledger_path) = self
            .state_path
            .clone()
            .filter(|_| self.persistence_available)
        else {
            result.detail = Some(
                "OAuth credentials were not saved because durable cleanup tracking is unavailable. Reopen the durable workspace and authorize again.".into(),
            );
            self.publish_oauth_authorization(result);
            return;
        };
        let Some(config) = result.pending_config.take() else {
            self.publish_oauth_authorization(result);
            return;
        };
        let provider = self.oauth_authorization_provider.clone();
        let mut registrations = self.oauth_registrations.clone();
        registrations.remember(
            &provider,
            crate::oauth_onboarding::ClientRegistration {
                client_id: self.oauth_authorization_client_id.trim().to_owned(),
                tenant: result.tenant.clone(),
            },
        );
        let (sender, receiver) = mpsc::channel();
        self.oauth_authorization_receiver = Some(receiver);
        self.oauth_authorization_stage =
            Some(crate::ui::app_state::OAuthAuthorizationStage::SavingCredential);
        self.oauth_authorization_result = None;
        let cleanup_report = self.oauth_cleanup_sender.clone();
        let cleanup_activity = self.oauth_cleanup_activity.clone();
        let worker = crate::ui::spawn_oauth_cleanup_worker(
            "mailswiftsync-oauth-credential-persistence",
            cleanup_activity.clone(),
            move || {
                let keyring_result = match crate::core::StateStore::open_for_control(
                &cleanup_ledger_path,
            ) {
                Err(error) => Err(format!(
                    "OAuth credentials were not saved because cleanup tracking could not be opened: {error}"
                )),
                Ok(store) => match store.set_oauth_cleanup_phase(&target, "pending") {
                    Err(error) => Err(format!(
                        "OAuth credentials were not saved because cleanup tracking could not be written: {error}"
                    )),
                    Ok(()) => match crate::oauth_authorize::store_refresh_config(&target, &config) {
                        Ok(()) => store
                            .set_oauth_cleanup_phase(&target, "stored")
                            .map_err(|error| {
                                format!(
                                    "OAuth credentials were stored, but their cleanup state could not be recorded: {error}"
                                )
                            }),
                        Err(error) => Err(error),
                    },
                },
            };
                let persisted = crate::ui::app_state::OAuthAuthorizationPersisted {
                    result,
                    credential_id: target,
                    cleanup_ledger_path: cleanup_ledger_path.clone(),
                    cleanup_if_unattached: true,
                    keyring_result,
                    registrations,
                };
                deliver_oauth_persistence_result(sender, persisted, move |path, credential_id| {
                    let detail = match defer_ambiguous_oauth_credential_cleanup(
                        &path,
                        &credential_id,
                    ) {
                        Ok(true) => format!(
                            "OAuth credential {credential_id} cleanup remains queued for review because the shared keyring may be referenced by another workspace or backup."
                        ),
                        Ok(false) => format!(
                            "OAuth credential {credential_id} has no pending cleanup record; the keyring entry was left untouched and no record was recreated."
                        ),
                        Err(error) => format!(
                            "OAuth credential {credential_id} cleanup remains queued; could not record review state: {error}"
                        ),
                    };
                    crate::ui::report_oauth_cleanup_review(
                        &cleanup_report,
                        &cleanup_activity,
                        credential_id,
                        detail,
                    );
                });
            },
        );
        match worker {
            Ok(worker) => self.oauth_cleanup_workers.push(worker),
            Err(error) => {
                self.oauth_authorization_receiver = None;
                self.oauth_authorization_stage = None;
                self.oauth_authorization_active_request = None;
                self.set_status(
                    format!("Could not start OAuth credential persistence: {error}"),
                    StatusSeverity::Error,
                );
            }
        }
    }

    pub(crate) fn complete_oauth_persistence(
        &mut self,
        mut persisted: crate::ui::app_state::OAuthAuthorizationPersisted,
    ) {
        let request_is_current = self
            .oauth_authorization_active_request
            .as_ref()
            .is_some_and(|(request_id, source, marker)| {
                request_id == &persisted.result.request_id
                    && *source == persisted.result.source
                    && marker == &persisted.result.marker
            });
        if !request_is_current {
            self.cleanup_unattached_oauth_credential(
                persisted.credential_id,
                persisted.cleanup_ledger_path,
                persisted.cleanup_if_unattached,
            );
            return;
        }
        if persisted.result.marker != self.current_oauth_marker(persisted.result.source) {
            self.cleanup_unattached_oauth_credential(
                persisted.credential_id,
                persisted.cleanup_ledger_path,
                persisted.cleanup_if_unattached,
            );
            self.oauth_authorization_active_request = None;
            return;
        }
        if persisted.keyring_result.is_err() {
            self.cleanup_unattached_oauth_credential(
                persisted.credential_id.clone(),
                persisted.cleanup_ledger_path.clone(),
                persisted.cleanup_if_unattached,
            );
        }
        match persisted.keyring_result {
            Ok(()) => {
                persisted.result.stored = true;
                persisted.result.stored_credential_id = Some(persisted.credential_id.clone());
                self.oauth_registrations = persisted.registrations;
                self.oauth_keyring_draft[usize::from(!persisted.result.source)] = None;
                if persisted.result.source {
                    self.form.profile.source_oauth_refresh_credential_id = persisted.credential_id;
                    self.form.profile.source_credential_id.clear();
                    self.form.profile.source_auth = "oauth2".into();
                    self.form.source_password = SecretString::default();
                } else {
                    self.form.profile.destination_oauth_refresh_credential_id =
                        persisted.credential_id;
                    self.form.profile.destination_credential_id.clear();
                    self.form.profile.destination_auth = "oauth2".into();
                    self.form.destination_password = SecretString::default();
                }
                if let Err(error) = self.oauth_registrations.save() {
                    persisted.result.detail = Some(format!(
                        "OAuth was saved and verified, but the application registration could not be remembered: {error}"
                    ));
                }
            }
            Err(error) => {
                persisted.result.detail = Some(format!(
                    "The mailbox authenticated, but its OAuth credential could not be saved: {error}"
                ));
            }
        }
        self.publish_oauth_authorization(persisted.result);
    }

    fn cleanup_unattached_oauth_credential(
        &mut self,
        credential_id: String,
        cleanup_ledger_path: std::path::PathBuf,
        cleanup: bool,
    ) {
        if !cleanup {
            return;
        }
        let report = self.oauth_cleanup_sender.clone();
        let cleanup_activity = self.oauth_cleanup_activity.clone();
        let spawn_failure_credential_id = credential_id.clone();
        let worker = crate::ui::spawn_oauth_cleanup_worker(
            "mailswiftsync-oauth-cleanup-review-required",
            cleanup_activity.clone(),
            move || {
                let detail = match defer_ambiguous_oauth_credential_cleanup(
                    &cleanup_ledger_path,
                    &credential_id,
                ) {
                    Ok(true) => format!(
                        "OAuth credential {credential_id} cleanup remains queued for review because the shared keyring may be referenced by another workspace or backup."
                    ),
                    Ok(false) => format!(
                        "OAuth credential {credential_id} has no pending cleanup record; the keyring entry was left untouched and no record was recreated."
                    ),
                    Err(error) => format!(
                        "OAuth credential {credential_id} cleanup remains queued; could not record review state: {error}"
                    ),
                };
                crate::ui::report_oauth_cleanup_review(
                    &report,
                    &cleanup_activity,
                    credential_id,
                    detail,
                );
            },
        );
        match worker {
            Ok(worker) => self.oauth_cleanup_workers.push(worker),
            Err(error) => crate::ui::report_oauth_cleanup_review(
                &self.oauth_cleanup_sender,
                &self.oauth_cleanup_activity,
                spawn_failure_credential_id.clone(),
                format!(
                    "OAuth credential {spawn_failure_credential_id} remains queued for review; could not start review worker: {error}"
                ),
            ),
        }
    }

    pub(crate) fn clear_saved_oauth_cleanup_records(&mut self) -> Result<(), String> {
        let attached_ids: Vec<String> = [
            self.form.profile.source_oauth_refresh_credential_id.trim(),
            self.form
                .profile
                .destination_oauth_refresh_credential_id
                .trim(),
        ]
        .iter()
        .filter(|credential_id| {
            crate::oauth_authorize::is_generated_refresh_credential_id(credential_id)
        })
        .map(|credential_id| (*credential_id).to_owned())
        .collect();
        let mut errors = Vec::new();
        for credential_id in &attached_ids {
            if let Err(error) = self.store.clear_oauth_cleanup_record(credential_id) {
                errors.push(format!("{credential_id}: {error}"));
            }
        }
        forget_attached_oauth_cleanup_reviews(
            &mut self.oauth_cleanup_review_ids,
            &mut self.oauth_cleanup_confirmation,
            &attached_ids,
        );
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn publish_oauth_authorization(
        &mut self,
        mut result: crate::ui::app_state::OAuthAuthorizationResult,
    ) {
        self.oauth_authorization_active_request = None;
        result.marker = self.current_oauth_marker(result.source);
        let successful = result.stored && result.refresh_tested && result.imap_authenticated;
        if result.stored {
            let identity = self.account_identity_key(result.source);
            self.record_account_check(result.source, &identity, successful);
        }
        self.set_status(
            result.detail.clone().unwrap_or_else(|| {
                if successful {
                    self.language
                        .message("ui.oauth-authorized-refreshed-and-imap-verified")
                        .to_owned()
                } else if !result.stored {
                    self.language
                        .message("ui.oauth-authorization-not-saved-validation-incomplete")
                        .to_owned()
                } else {
                    self.language
                        .message("ui.oauth-authorization-stored-validation-incomplete")
                        .to_owned()
                }
            }),
            if successful {
                StatusSeverity::Success
            } else if result.detail.is_some() {
                StatusSeverity::Warning
            } else {
                StatusSeverity::Info
            },
        );
        self.oauth_authorization_result = Some(result);
    }

    /// Optional automatic-refresh configuration: an operator who has
    /// registered their own OAuth application with the provider and holds a
    /// refresh token can store it here so `reload_configured_keyring_credentials`
    /// exchanges it for a fresh access token before each live launch instead
    /// of requiring a freshly copied token every time.
    fn oauth_refresh_section(&mut self, ui: &mut egui::Ui, editable: bool) {
        ui.label(
            RichText::new(self.language.message("ui.automatic-oauth-refresh-optional"))
                .strong()
                .family(crate::ui::fonts::medium()),
        );
        ui.label(
            RichText::new(
                self.language.message("ui.requires-an-oauth-application-you-have-registered-with-the-provider-run-mai-0289eda4e9"),
            )
            .size(12.0)
            .color(self.theme_colors().text_secondary),
        );
        ui.add_enabled_ui(editable, |ui| {
            ui.horizontal(|ui| {
                let field_label = ui.label(self.language.message("ui.source-refresh-id"));
                crate::ui::LabelledField::link_label(&crate::ui::text_field(ui, &mut self.form.profile.source_oauth_refresh_credential_id), &field_label);
            });
            ui.horizontal(|ui| {
                let field_label = ui.label(self.language.message("ui.destination-refresh-id"));
                crate::ui::LabelledField::link_label(&crate::ui::text_field(ui,
                    &mut self.form.profile.destination_oauth_refresh_credential_id,
                ), &field_label);
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let field_label = ui.label(self.language.message("ui.token-endpoint"));
                crate::ui::LabelledField::link_label(&crate::ui::text_field(ui, &mut self.oauth_refresh_editor_endpoint), &field_label);
            });
            ui.horizontal(|ui| {
                let field_label = ui.label(self.language.message("ui.client-id"));
                crate::ui::LabelledField::link_label(&crate::ui::text_field(ui, &mut self.oauth_refresh_editor_client_id), &field_label);
            });
            ui.horizontal(|ui| {
                let field_label = ui.label(self.language.message("ui.client-secret-if-required"));
                crate::ui::LabelledField::link_label(&ui.add(
                    crate::ui::field(
                        self.oauth_refresh_editor_client_secret.as_mut_string(),
                    )
                    .password(true),
                ), &field_label);
            });
            ui.horizontal(|ui| {
                let field_label = ui.label(self.language.message("ui.refresh-token"));
                crate::ui::LabelledField::link_label(&ui.add(
                    crate::ui::field(
                        self.oauth_refresh_editor_refresh_token.as_mut_string(),
                    )
                    .password(true),
                ), &field_label);
            });
            ui.label(
                RichText::new(
                    self.language.message("ui.the-fields-above-are-entered-once-per-store-they-are-cleared-from-memory-im-9238dc1433"),
                )
                .size(12.0)
                .color(self.theme_colors().text_secondary),
            );
            ui.horizontal(|ui| {
                if ui.button(self.language.message("ui.store-for-source")).clicked() {
                    self.store_oauth_refresh_editor(true);
                }
                if ui.button(self.language.message("ui.store-for-destination")).clicked() {
                    self.store_oauth_refresh_editor(false);
                }
            });
            ui.horizontal(|ui| {
                let refresh_pending = self.manual_oauth_refresh_receiver.is_some();
                if ui
                    .add_enabled(
                        !refresh_pending,
                        egui::Button::new(if refresh_pending {
                            self.language.message("ui.refreshing-oauth-token")
                        } else {
                            self.language.message("ui.refresh-source-now")
                        }),
                    )
                    .clicked()
                {
                    self.run_manual_oauth_refresh(true);
                }
                if ui
                    .add_enabled(
                        !refresh_pending,
                        egui::Button::new(self.language.message("ui.refresh-destination-now")),
                    )
                    .clicked()
                {
                    self.run_manual_oauth_refresh(false);
                }
            });
            ui.horizontal(|ui| {
                if ui.button(self.language.message("ui.delete-source-refresh-config")).clicked() {
                    self.credential_delete_confirmation =
                        Some(CredentialDeleteTarget::OAuthRefresh { source: true });
                }
                if ui.button(self.language.message("ui.delete-destination-refresh-config")).clicked() {
                    self.credential_delete_confirmation =
                        Some(CredentialDeleteTarget::OAuthRefresh { source: false });
                }
            });
        });
    }

    fn run_manual_oauth_refresh(&mut self, source: bool) {
        if self.oauth_cleanup_active() || !self.workspace_switch_allowed() {
            self.set_status(
                self.language
                    .message("ui.oauth-cleanup-wait-before-oauth-refresh"),
                StatusSeverity::Warning,
            );
            return;
        }
        if self.manual_oauth_refresh_receiver.is_some() {
            return;
        }
        let form = self.form.clone();
        let worker_marker = manual_oauth_refresh_marker(&form, source);
        let (sender, receiver) = mpsc::channel();
        match std::thread::Builder::new()
            .name("mailswiftsync-oauth-refresh-ui".into())
            .spawn(move || {
                let mut form = form;
                let result = form.refresh_oauth_access_token(source).map(|outcome| {
                    let access_token = if source {
                        form.source_password
                    } else {
                        form.destination_password
                    };
                    (outcome, access_token)
                });
                let _ = sender.send(ManualOAuthRefreshResult {
                    source,
                    marker: worker_marker,
                    result,
                });
            }) {
            Ok(_) => {
                self.manual_oauth_refresh_receiver = Some(receiver);
                self.set_status(
                    "Refreshing OAuth token in the background…",
                    StatusSeverity::Info,
                );
            }
            Err(error) => self.set_status(
                format!("Could not start OAuth refresh worker: {error}"),
                StatusSeverity::Error,
            ),
        }
    }

    pub(crate) fn complete_manual_oauth_refresh(&mut self, result: ManualOAuthRefreshResult) {
        if result.marker != manual_oauth_refresh_marker(&self.form, result.source) {
            self.set_status(
                "OAuth refresh finished after account settings changed; its access token was discarded. Review the account and refresh again.",
                StatusSeverity::Warning,
            );
            return;
        }
        let side = self.language.text(if result.source {
            "Source"
        } else {
            "Destination"
        });
        match result.result {
            Ok((crate::migration_plan::OAuthRefreshOutcome::Refreshed { expires_in }, token)) => {
                if result.source {
                    self.form.source_password = token;
                } else {
                    self.form.destination_password = token;
                }
                let message = match expires_in {
                    Some(seconds) => self
                        .language
                        .text("{} OAuth access token refreshed (expires in {}s)")
                        .replacen("{}", side, 1)
                        .replacen("{}", &seconds.to_string(), 1),
                    None => self
                        .language
                        .text("{} OAuth access token refreshed")
                        .replace("{}", side),
                };
                self.set_status(message, StatusSeverity::Success);
            }
            Ok((crate::migration_plan::OAuthRefreshOutcome::NotConfigured, _)) => {
                self.set_status(
                    self.language
                        .text("No automatic refresh is configured for the {}")
                        .replace("{}", &side.to_lowercase()),
                    StatusSeverity::Info,
                );
            }
            Err(error) => self.set_status(error, StatusSeverity::Error),
        }
    }

    pub(crate) fn credential_delete_confirmation(&mut self, ctx: &egui::Context) {
        let Some(target) = self.credential_delete_confirmation else {
            return;
        };
        let (source, kind, keyring_id) = match target {
            CredentialDeleteTarget::Password { source } => (
                source,
                self.language.message("ui.saved-password-access-token"),
                if source {
                    self.form.profile.source_credential_id.as_str()
                } else {
                    self.form.profile.destination_credential_id.as_str()
                }
                .to_owned(),
            ),
            CredentialDeleteTarget::OAuthRefresh { source } => (
                source,
                self.language
                    .message("ui.automatic-oauth-refresh-configuration"),
                if source {
                    self.form
                        .profile
                        .source_oauth_refresh_credential_id
                        .as_str()
                } else {
                    self.form
                        .profile
                        .destination_oauth_refresh_credential_id
                        .as_str()
                }
                .to_owned(),
            ),
        };
        let side = self
            .language
            .text(if source { "Source" } else { "Destination" });
        let impact = match target {
            CredentialDeleteTarget::Password { .. } => self.language.text(
                "This permanently removes the saved credential from the OS keyring.",
            ),
            CredentialDeleteTarget::OAuthRefresh { .. } => self.language.text(
                "This removes only the locally stored OAuth refresh configuration; it does not revoke the provider token.",
            ),
        };
        let mut close = false;
        let response = egui::Modal::new(egui::Id::new("credential_delete_confirmation"))
            .show(ctx, |ui| {
                let modal_heading = ui.heading(
                    RichText::new(self.language.message("ui.delete-saved-credential-a75582b4"))
                        .color(self.theme_colors().danger),
                );
crate::ui::name_modal(ui, &modal_heading);
                ui.label(
                    self.language
                        .text("{}: {} · keyring ID: {}")
                        .replacen("{}", side, 1)
                        .replacen("{}", kind, 1)
                        .replacen("{}", &keyring_id, 1),
                );
                ui.label(format!(
                    "{impact} {}",
                    self.language.message("ui.the-profile-reference-and-any-credential-already-loaded-in-this-session-are-not-changed")
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let cancel = ui.button(self.language.message("ui.cancel"));
                    if !self.credential_delete_focus_requested {
                        cancel.request_focus();
                        self.credential_delete_focus_requested = true;
                    }
                    if cancel.clicked() {
                        close = true;
                    }
                    if ui
                        .add(
                            egui::Button::new(self.language.message("ui.delete-saved-credential-694a60a1"))
                                .fill(self.theme_colors().danger),
                        )
                        .clicked()
                    {
                        close = true;
                        self.begin_keyring_operation(KeyringOperation::Delete(target));
                    }
                });
            });
        if close || response.should_close() {
            self.credential_delete_confirmation = None;
            self.credential_delete_focus_requested = false;
        }
    }

    fn store_oauth_refresh_editor(&mut self, source: bool) {
        self.begin_keyring_operation(KeyringOperation::StoreOAuthRefresh { source });
    }
}

fn manual_oauth_refresh_marker(form: &crate::migration_plan::Form, source: bool) -> String {
    let (host, user, auth, refresh_id, access_token) = if source {
        (
            &form.profile.source_host,
            &form.profile.source_user,
            &form.profile.source_auth,
            &form.profile.source_oauth_refresh_credential_id,
            form.source_password.as_str(),
        )
    } else {
        (
            &form.profile.destination_host,
            &form.profile.destination_user,
            &form.profile.destination_auth,
            &form.profile.destination_oauth_refresh_credential_id,
            form.destination_password.as_str(),
        )
    };
    let mut digest = Sha256::new();
    for value in [
        host.as_str(),
        user.as_str(),
        auth.as_str(),
        refresh_id.as_str(),
    ] {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
    digest.update((access_token.len() as u64).to_be_bytes());
    digest.update(access_token.as_bytes());
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// These independent fields form the authorization identity and are deliberately
// explicit here so no account-affecting value is omitted from the marker.
#[allow(clippy::too_many_arguments)]
fn oauth_authorization_marker(
    form: &crate::migration_plan::Form,
    source: bool,
    provider: &str,
    tenant: &str,
    client_id: &str,
    target: &str,
    generation: u64,
    account_provider: &str,
) -> String {
    let (host, port, user, tls, ca, pin, keyring_id) = if source {
        (
            &form.profile.source_host,
            &form.profile.source_port,
            &form.profile.source_user,
            &form.profile.source_tls,
            &form.profile.source_ca_bundle,
            &form.profile.source_certificate_pin_sha256,
            &form.profile.source_oauth_refresh_credential_id,
        )
    } else {
        (
            &form.profile.destination_host,
            &form.profile.destination_port,
            &form.profile.destination_user,
            &form.profile.destination_tls,
            &form.profile.destination_ca_bundle,
            &form.profile.destination_certificate_pin_sha256,
            &form.profile.destination_oauth_refresh_credential_id,
        )
    };
    let mut digest = Sha256::new();
    for value in [
        if source { "source" } else { "destination" },
        provider,
        tenant,
        account_provider,
        client_id,
        target,
        &generation.to_string(),
        host,
        port,
        user,
        tls,
        ca,
        pin,
        keyring_id,
        if source {
            &form.profile.source_auth
        } else {
            &form.profile.destination_auth
        },
    ] {
        digest.update((value.len() as u64).to_be_bytes());
        digest.update(value.as_bytes());
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        authorization_missing, defer_ambiguous_oauth_credential_cleanup,
        deliver_oauth_persistence_result, manual_oauth_refresh_marker, oauth_authorization_marker,
        remove_reviewed_oauth_credential, validate_oauth_cleanup_target,
    };
    use crate::migration_plan::Form;

    #[test]
    fn missing_account_authorization_expands_but_saved_or_local_auth_does_not() {
        assert!(authorization_missing(false, false, false));
        assert!(!authorization_missing(false, true, false));
        assert!(!authorization_missing(false, false, true));
        assert!(!authorization_missing(true, false, false));
    }

    #[test]
    fn manual_refresh_marker_is_side_scoped_and_never_contains_token_material() {
        let mut form = Form::default();
        form.profile.source_host = "imap.source.example".into();
        form.profile.source_user = "source@example.test".into();
        form.profile.source_auth = "oauth2".into();
        form.profile.source_oauth_refresh_credential_id = "source-refresh".into();
        form.source_password = crate::credentials::SecretString::from("DO_NOT_EXPOSE");
        let initial = manual_oauth_refresh_marker(&form, true);
        assert!(!initial.contains("DO_NOT_EXPOSE"));
        form.profile.destination_host = "other.example".into();
        assert_eq!(initial, manual_oauth_refresh_marker(&form, true));
        form.profile.source_host = "changed.example".into();
        assert_ne!(initial, manual_oauth_refresh_marker(&form, true));
    }

    #[test]
    fn oauth_authorization_marker_binds_provider_and_target_identity() {
        let form = Form::default();
        let initial = oauth_authorization_marker(
            &form,
            false,
            "microsoft",
            "tenant-a",
            "client-a",
            "target",
            0,
            "microsoft365",
        );
        assert_eq!(
            initial,
            oauth_authorization_marker(
                &form,
                false,
                "microsoft",
                "tenant-a",
                "client-a",
                "target",
                0,
                "microsoft365"
            )
        );
        assert_ne!(
            initial,
            oauth_authorization_marker(
                &form,
                true,
                "microsoft",
                "tenant-a",
                "client-a",
                "target",
                0,
                "microsoft365"
            )
        );
        assert_ne!(
            initial,
            oauth_authorization_marker(
                &form,
                false,
                "microsoft",
                "tenant-b",
                "client-a",
                "target",
                0,
                "microsoft365"
            )
        );
        assert_ne!(
            initial,
            oauth_authorization_marker(
                &form,
                false,
                "microsoft",
                "tenant-a",
                "client-b",
                "target",
                0,
                "microsoft365"
            )
        );
        assert_ne!(
            initial,
            oauth_authorization_marker(
                &form,
                false,
                "microsoft",
                "tenant-a",
                "client-a",
                "target",
                1,
                "microsoft365"
            )
        );
        assert_ne!(
            initial,
            oauth_authorization_marker(
                &form,
                false,
                "microsoft",
                "tenant-a",
                "client-a",
                "target",
                0,
                "generic_imap"
            )
        );
    }

    #[test]
    fn disconnected_oauth_result_keeps_a_recoverable_cleanup_record() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-oauth-cleanup-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("state.db");
        let store = crate::core::StateStore::open(&path).unwrap();
        let credential_id = format!(
            "mailswiftsync-source-alice@example.org-{}",
            uuid::Uuid::new_v4()
        );
        store
            .set_oauth_cleanup_phase(&credential_id, "stored")
            .unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        drop(receiver);
        let result = crate::ui::app_state::OAuthAuthorizationResult {
            request_id: "request".into(),
            source: true,
            marker: "marker".into(),
            provider: "Google Workspace".into(),
            tenant: String::new(),
            mailbox: "alice@example.org".into(),
            checked_at: String::new(),
            stored: false,
            refresh_tested: true,
            imap_authenticated: true,
            cancelled: false,
            detail: None,
            pending_config: None,
            stored_credential_id: None,
        };
        deliver_oauth_persistence_result(
            sender,
            crate::ui::app_state::OAuthAuthorizationPersisted {
                result,
                credential_id: credential_id.clone(),
                cleanup_ledger_path: path.clone(),
                cleanup_if_unattached: true,
                keyring_result: Ok(()),
                registrations: crate::oauth_onboarding::ClientRegistrations::default(),
            },
            move |ledger_path, id| {
                assert_eq!(ledger_path, path);
                let store = crate::core::StateStore::open_for_control(ledger_path).unwrap();
                store
                    .set_oauth_cleanup_phase(&id, "cleanup_required")
                    .unwrap();
            },
        );
        assert_eq!(
            store.pending_oauth_cleanup().unwrap(),
            vec![(credential_id, "cleanup_required".into())]
        );
        drop(store);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn ambiguous_oauth_cleanup_is_recorded_without_deleting_shared_keyring_data() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-oauth-ambiguous-cleanup-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("state.db");
        let store = crate::core::StateStore::open(&path).unwrap();
        let credential_id = format!(
            "mailswiftsync-source-alice@example.org-{}",
            uuid::Uuid::new_v4()
        );
        store
            .set_oauth_cleanup_phase(&credential_id, "stored")
            .unwrap();

        assert!(defer_ambiguous_oauth_credential_cleanup(&path, &credential_id).unwrap());
        assert_eq!(
            store.pending_oauth_cleanup().unwrap(),
            vec![(credential_id, "cleanup_required".into())]
        );
        drop(store);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn delayed_oauth_cleanup_worker_does_not_resurrect_a_cleared_record() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-oauth-cleared-cleanup-worker-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("state.db");
        let store = crate::core::StateStore::open(&path).unwrap();
        let id = format!("mailswiftsync-source-delayed-{}", uuid::Uuid::new_v4());
        store.set_oauth_cleanup_phase(&id, "stored").unwrap();
        store.clear_oauth_cleanup_record(&id).unwrap();

        assert!(!defer_ambiguous_oauth_credential_cleanup(&path, &id).unwrap());
        assert_eq!(store.oauth_cleanup_phase(&id).unwrap(), None);
        drop(store);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn oauth_cleanup_rejects_operator_ids_that_are_not_freshly_generated() {
        let generated = format!(
            "mailswiftsync-source-alice@example.org-{}",
            uuid::Uuid::new_v4()
        );
        assert!(validate_oauth_cleanup_target(&generated).is_ok());
        let error = validate_oauth_cleanup_target("operator-managed-refresh-token").unwrap_err();
        assert!(error.contains("fresh MailSwiftSync-generated keyring ID"));
    }

    #[test]
    fn reviewed_oauth_cleanup_requires_detachment_and_clears_after_delete() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-oauth-reviewed-cleanup-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("state.db");
        let store = crate::core::StateStore::open(&path).unwrap();
        let credential_id = format!(
            "mailswiftsync-source-alice@example.org-{}",
            uuid::Uuid::new_v4()
        );
        store
            .set_oauth_cleanup_phase(&credential_id, "cleanup_required")
            .unwrap();

        let mut delete_called = false;
        let active = Form::default();
        let mut attached_form = Form::default();
        attached_form.profile.source_oauth_refresh_credential_id = credential_id.clone();
        let attached = remove_reviewed_oauth_credential(
            &path,
            &credential_id,
            &active.profile,
            || Ok(attached_form),
            |_| {
                delete_called = true;
                Ok(())
            },
        );
        assert_eq!(attached.unwrap(), super::ReviewedCleanupOutcome::Attached);
        assert!(!delete_called);
        assert!(store.pending_oauth_cleanup().unwrap().is_empty());

        store
            .set_oauth_cleanup_phase(&credential_id, "cleanup_required")
            .unwrap();

        remove_reviewed_oauth_credential(
            &path,
            &credential_id,
            &active.profile,
            || Ok(active.clone()),
            |id| {
                assert_eq!(id, credential_id);
                delete_called = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(delete_called);
        assert!(store.pending_oauth_cleanup().unwrap().is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn reviewed_cleanup_rejects_unreadable_saved_profile_and_cleared_record_without_deleting() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-oauth-stale-review-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("state.db");
        let store = crate::core::StateStore::open(&path).unwrap();
        let id = format!("mailswiftsync-source-test-{}", uuid::Uuid::new_v4());
        store
            .set_oauth_cleanup_phase(&id, "cleanup_required")
            .unwrap();
        let active = Form::default();
        let mut calls = 0;
        let failed_read = remove_reviewed_oauth_credential(
            &path,
            &id,
            &active.profile,
            || Err("malformed profile".into()),
            |_| {
                calls += 1;
                Ok(())
            },
        );
        assert!(
            failed_read
                .unwrap_err()
                .contains("cannot verify saved credential ownership")
        );
        store.clear_oauth_cleanup_record(&id).unwrap();
        let missing = remove_reviewed_oauth_credential(
            &path,
            &id,
            &active.profile,
            || Ok(active.clone()),
            |_| {
                calls += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(missing, super::ReviewedCleanupOutcome::MissingRecord);
        assert_eq!(calls, 0);
        drop(store);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn reviewed_cleanup_preserves_unreadable_rows_then_reconciles_pending_and_stored_rows() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-oauth-profile-repair-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("state.db");
        let store = crate::core::StateStore::open(&path).unwrap();
        let active = Form::default();

        for phase in ["pending", "stored"] {
            let id = format!("mailswiftsync-source-repair-{}", uuid::Uuid::new_v4());
            store.set_oauth_cleanup_phase(&id, phase).unwrap();
            let mut delete_calls = 0;
            let unreadable = remove_reviewed_oauth_credential(
                &path,
                &id,
                &active.profile,
                || Err("saved profile is malformed".into()),
                |_| {
                    delete_calls += 1;
                    Ok(())
                },
            );
            assert!(unreadable.is_err());
            assert_eq!(
                store.oauth_cleanup_phase(&id).unwrap().as_deref(),
                Some(phase)
            );
            assert_eq!(delete_calls, 0);

            let repaired = remove_reviewed_oauth_credential(
                &path,
                &id,
                &active.profile,
                || Ok(active.clone()),
                |_| {
                    delete_calls += 1;
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(repaired, super::ReviewedCleanupOutcome::Deleted);
            assert_eq!(delete_calls, 1);
            assert_eq!(store.oauth_cleanup_phase(&id).unwrap(), None);
        }

        drop(store);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn saved_profile_reference_blocks_cleanup_even_when_active_form_differs() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-oauth-saved-owner-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("state.db");
        let store = crate::core::StateStore::open(&path).unwrap();
        let id = format!("mailswiftsync-source-test-{}", uuid::Uuid::new_v4());
        store
            .set_oauth_cleanup_phase(&id, "cleanup_required")
            .unwrap();
        let active = Form::default();
        let mut saved = Form::default();
        saved.profile.destination_oauth_refresh_credential_id = id.clone();
        let mut calls = 0;
        let result = remove_reviewed_oauth_credential(
            &path,
            &id,
            &active.profile,
            || Ok(saved),
            |_| {
                calls += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(result, super::ReviewedCleanupOutcome::Attached);
        assert_eq!(calls, 0);
        assert!(store.pending_oauth_cleanup().unwrap().is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn saving_attached_oauth_credential_removes_stale_review_and_confirmation() {
        let attached = "mailswiftsync-source-test-123".to_owned();
        let mut reviews = vec![
            attached.clone(),
            "mailswiftsync-destination-test-456".into(),
        ];
        let mut confirmation = Some(attached.clone());
        super::forget_attached_oauth_cleanup_reviews(
            &mut reviews,
            &mut confirmation,
            std::slice::from_ref(&attached),
        );
        assert_eq!(reviews, vec!["mailswiftsync-destination-test-456"]);
        assert!(confirmation.is_none());
    }
}
