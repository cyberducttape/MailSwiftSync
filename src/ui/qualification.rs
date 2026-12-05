//! Operator-facing provider qualification and pre-migration simulation.

use crate::{App, core, provider_qualification};
use eframe::egui::{self, RichText};

fn qualification_status_key(status: provider_qualification::QualificationState) -> &'static str {
    match status {
        provider_qualification::QualificationState::Qualified => "ui.provider-status-qualified",
        provider_qualification::QualificationState::GenericLabOnly => {
            "ui.provider-status-generic-lab"
        }
        provider_qualification::QualificationState::NotQualified => {
            "ui.provider-status-not-qualified"
        }
        provider_qualification::QualificationState::Unknown => "ui.provider-status-unknown",
    }
}

impl App {
    pub(crate) fn provider_qualification_banner(&self, ui: &mut egui::Ui) {
        let colors = self.theme_colors();
        let status =
            provider_qualification::for_presets(self.source_provider, self.destination_provider);
        let status_color = match status.status {
            provider_qualification::QualificationState::Qualified => colors.success,
            provider_qualification::QualificationState::Unknown => colors.danger,
            _ => colors.warning,
        };
        crate::ui::card(ui, |ui| {
            let heading = self
                .language
                .message("ui.provider-path-qualification-status")
                .replace("{pair}", &status.pair)
                .replace(
                    "{status}",
                    self.language
                        .message(qualification_status_key(status.status)),
                );
            ui.add(
                egui::Label::new(
                    RichText::new(heading)
                        .strong()
                        .family(crate::ui::fonts::medium())
                        .color(status_color),
                )
                .wrap(),
            );
            if status.status == provider_qualification::QualificationState::Qualified {
                ui.add(
                    egui::Label::new(
                        RichText::new(&status.limitations).color(colors.text_secondary),
                    )
                    .wrap(),
                );
            } else {
                ui.add(
                    egui::Label::new(
                        RichText::new(self.language.message("ui.provider-qualification-warning"))
                            .color(colors.text_secondary),
                    )
                    .wrap(),
                );
            }
        });
    }

    pub(crate) fn provider_qualification_card(&self, ui: &mut egui::Ui) {
        let colors = self.theme_colors();
        let status =
            provider_qualification::for_presets(self.source_provider, self.destination_provider);
        let status_color = match status.status {
            provider_qualification::QualificationState::Qualified => colors.success,
            provider_qualification::QualificationState::Unknown => colors.danger,
            _ => colors.warning,
        };

        crate::ui::card(ui, |ui| {
            ui.horizontal(|ui| {
                crate::ui::section_label(ui, self.language.message("ui.provider-qualification"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(
                            self.language
                                .message(qualification_status_key(status.status)),
                        )
                        .strong()
                        .family(crate::ui::fonts::medium())
                        .color(status_color),
                    );
                });
            });
            ui.label(
                RichText::new(&status.pair)
                    .size(16.0)
                    .strong()
                    .family(crate::ui::fonts::semibold()),
            );
            ui.label(
                RichText::new(
                    self.language
                        .message("ui.provider-qualification-record-source"),
                )
                .small()
                .color(colors.text_secondary),
            );
            ui.label(RichText::new(&status.limitations).color(colors.text_secondary));
            if let Some(date) = status.last_qualified.as_deref() {
                ui.label(
                    self.language
                        .message("ui.provider-last-qualified")
                        .replace("{}", date),
                );
            }
            if let Some(engine) = status.tested_engine.as_deref() {
                ui.label(
                    self.language
                        .message("ui.provider-tested-engine")
                        .replace("{}", engine),
                );
            }
            if let Some(digest) = status.evidence_digest.as_deref() {
                ui.label(
                    RichText::new(
                        self.language
                            .message("ui.provider-evidence-digest")
                            .replace("{}", digest),
                    )
                    .small()
                    .color(colors.text_secondary),
                );
            }
            if status.status != provider_qualification::QualificationState::Qualified {
                ui.label(
                    RichText::new(self.language.message("ui.provider-qualification-warning"))
                        .color(colors.warning),
                );
            }
            ui.add_space(5.0);
            if !status.invalidation_conditions.is_empty() {
                ui.label(
                    RichText::new(self.language.message("ui.provider-invalidation-conditions"))
                        .strong()
                        .small(),
                );
                for condition in status.invalidation_conditions {
                    ui.label(
                        RichText::new(format!("• {condition}"))
                            .small()
                            .color(colors.text_secondary),
                    );
                }
            }
        });
    }

    pub(crate) fn migration_simulation_card(&self, ui: &mut egui::Ui) {
        let colors = self.theme_colors();
        let policy = self.form.profile.destination_mutation_policy();
        let source_authenticated = self.source_capabilities.is_some();
        let destination_authenticated = self.destination_capabilities.is_some();
        let source_folders = self
            .source_capabilities
            .as_ref()
            .filter(|caps| caps.inventory_complete)
            .map(|caps| caps.mailbox_count);
        let destination_folders = self
            .destination_capabilities
            .as_ref()
            .filter(|caps| caps.inventory_complete)
            .map(|caps| caps.mailbox_count);
        let namespace_assessment = self
            .source_capabilities
            .as_ref()
            .and_then(|source| source.namespace.as_ref())
            .zip(
                self.destination_capabilities
                    .as_ref()
                    .and_then(|destination| destination.namespace.as_ref()),
            )
            .map(|(source, destination)| {
                if source.personal != destination.personal {
                    "namespace prefix/delimiter warning"
                } else if !source.shared.is_empty()
                    || !destination.shared.is_empty()
                    || !source.other_users.is_empty()
                    || !destination.other_users.is_empty()
                {
                    "shared or other-user namespaces detected"
                } else {
                    "personal namespaces match"
                }
            })
            .unwrap_or("namespace mapping not yet assessed");
        let source_namespace_details = format_namespace_details(
            self.source_capabilities
                .as_ref()
                .and_then(|capabilities| capabilities.namespace.as_ref()),
            self.language,
        );
        let destination_namespace_details = format_namespace_details(
            self.destination_capabilities
                .as_ref()
                .and_then(|capabilities| capabilities.namespace.as_ref()),
            self.language,
        );
        let source_capacity =
            format_quota_details(self.source_capabilities.as_ref(), self.language, false);
        let destination_capacity =
            format_quota_details(self.destination_capabilities.as_ref(), self.language, true);
        let risks = simulation_risks(
            namespace_assessment != "personal namespaces match"
                && namespace_assessment != "namespace mapping not yet assessed",
            self.destination_capabilities
                .as_ref()
                .is_some_and(|capabilities| capabilities.quota_exceeded),
            source_authenticated && destination_authenticated,
            source_folders.is_some() && destination_folders.is_some(),
        )
        .into_iter()
        .map(|risk| self.language.text(risk))
        .collect::<Vec<_>>()
        .join(" · ");
        let source_auth = if source_authenticated {
            self.language
                .text("Authenticated in the latest readiness check")
        } else {
            self.language.message("ui.not-yet-verified")
        };
        let destination_auth = if destination_authenticated {
            self.language
                .text("Authenticated in the latest readiness check")
        } else {
            self.language.message("ui.not-yet-verified")
        };
        let source_auth_method = auth_method_label(&self.form.profile.source_auth);
        let destination_auth_method = auth_method_label(&self.form.profile.destination_auth);
        let destination_behavior = if self.form.dry_run {
            self.language
                .text("No destination writes are intended during preflight")
        } else {
            self.language.text(policy.warning())
        };
        let engine = match self.form.engine() {
            core::Engine::Dovecot => "Dovecot doveadm",
            _ => "imapsync",
        };
        let engine_path = match self.form.engine() {
            core::Engine::Dovecot => self.form.profile.doveadm_path.as_str(),
            _ => self.form.profile.imapsync_path.as_str(),
        };
        let engine_path = if engine_path.trim().is_empty() {
            self.language.message("ui.resolved-from-path").to_owned()
        } else {
            engine_path.to_owned()
        };
        let scale = if let (Some(source), Some(destination)) = (source_folders, destination_folders)
        {
            self.language
                .text("Folder inventory: {} source · {} destination")
                .replacen("{}", &source.to_string(), 1)
                .replacen("{}", &destination.to_string(), 1)
        } else {
            self.language
                .text("Message count and data volume are not known yet")
                .to_owned()
        };
        let scope = if self.queue.is_empty() {
            self.language
                .message("ui.one-mailbox-plan-template")
                .to_owned()
        } else {
            self.language
                .text("{} selected of {} queued mailbox(es)")
                .replacen("{}", &self.bulk_selection_count().to_string(), 1)
                .replacen("{}", &self.queue.len().to_string(), 1)
        };

        crate::ui::card(ui, |ui| {
            crate::ui::section_label(ui, self.language.message("ui.pre-migration-simulation"));
            ui.label(
                RichText::new(self.language.text(
                    "Plan preview only — estimates are shown only when supported by observed data.",
                ))
                .small()
                .color(colors.text_secondary),
            );
            egui::Grid::new("migration_simulation_facts")
                .num_columns(2)
                .striped(false)
                .spacing([18.0, 7.0])
                .show(ui, |ui| {
                    simulation_row(ui, self.language.message("ui.scope-f0350657"), &scope);
                    simulation_row(
                        ui,
                        self.language.message("ui.source-56ccd012"),
                        self.language
                            .text("Read-only; source messages are not deleted by default"),
                    );
                    simulation_row(
                        ui,
                        self.language.message("ui.destination-27a4be0d"),
                        destination_behavior,
                    );
                    simulation_row(ui, self.language.text("Source capacity"), &source_capacity);
                    simulation_row(
                        ui,
                        self.language.text("Destination capacity"),
                        &destination_capacity,
                    );
                    simulation_row(
                        ui,
                        self.language.message("ui.engine-8215b59c"),
                        &format!(
                            "{engine} · {engine_path} · {}",
                            self.language.message("ui.engine-version-not-yet-checked")
                        ),
                    );
                    simulation_row(
                        ui,
                        self.language.message("ui.mapping"),
                        &format!(
                            "{} · {}",
                            if self.form.profile.automap {
                                self.language
                                    .message("ui.standard-folder-automapping-enabled")
                            } else {
                                self.language
                                    .message("ui.standard-folder-automapping-disabled")
                            },
                            self.language.text(namespace_assessment)
                        ),
                    );
                    simulation_row(
                        ui,
                        self.language.message("ui.source-namespace"),
                        &source_namespace_details,
                    );
                    simulation_row(
                        ui,
                        self.language.message("ui.destination-namespace"),
                        &destination_namespace_details,
                    );
                    simulation_row(
                        ui,
                        self.language.message("ui.auth"),
                        &format!(
                            "Source ({}): {} · Destination ({}): {}",
                            self.language.text(source_auth_method),
                            source_auth,
                            self.language.text(destination_auth_method),
                            destination_auth
                        ),
                    );
                    simulation_row(ui, self.language.message("ui.estimated-scale"), &scale);
                    simulation_row(ui, self.language.message("ui.risks"), &risks);
                });
            ui.add_space(5.0);
            ui.label(
                RichText::new(self.language.message("ui.proposed-execution"))
                    .small()
                    .strong()
                    .family(crate::ui::fonts::medium()),
            );
            ui.label(
                RichText::new(self.language.text(
                    "Preflight → small pilot → seed → catch-up → final delta → independent verification",
                ))
                .color(colors.text_secondary),
            );
        });
    }
}

fn format_namespace_details(
    namespace: Option<&core::NamespaceInfo>,
    language: crate::ui::UiLanguage,
) -> String {
    let Some(namespace) = namespace else {
        return language.message("ui.namespace-not-reported").to_owned();
    };
    let sections = [
        ("ui.namespace-personal", namespace.personal.as_slice()),
        ("ui.namespace-shared", namespace.shared.as_slice()),
        ("ui.namespace-other-users", namespace.other_users.as_slice()),
    ];
    sections
        .into_iter()
        .map(|(label, entries)| {
            let values = if entries.is_empty() {
                language.message("ui.namespace-none-advertised").to_owned()
            } else {
                entries
                    .iter()
                    .map(|entry| {
                        format!("prefix={:?}, delimiter={:?}", entry.prefix, entry.delimiter)
                    })
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            format!("{}: {values}", language.message(label))
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod namespace_detail_tests {
    use super::format_namespace_details;
    use crate::core::{NamespaceEntry, NamespaceInfo};
    use crate::ui::UiLanguage;

    #[test]
    fn namespace_details_show_prefix_delimiter_and_shared_entries() {
        let namespace = NamespaceInfo {
            personal: vec![NamespaceEntry {
                prefix: String::new(),
                delimiter: Some('/'),
            }],
            shared: vec![NamespaceEntry {
                prefix: "Shared/".into(),
                delimiter: Some('/'),
            }],
            other_users: Vec::new(),
        };
        let details = format_namespace_details(Some(&namespace), UiLanguage::English);
        assert!(details.contains(r#"Personal: prefix="", delimiter=Some('/')"#));
        assert!(details.contains(r#"Shared: prefix="Shared/", delimiter=Some('/')"#));
        assert!(details.contains("Other users: none advertised"));
    }

    #[test]
    fn namespace_details_distinguish_not_reported_from_empty_namespaces() {
        assert_eq!(
            format_namespace_details(None, UiLanguage::English),
            "not reported"
        );
        let details =
            format_namespace_details(Some(&NamespaceInfo::default()), UiLanguage::English);
        assert!(details.contains("Personal: none advertised"));
    }
}

fn simulation_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(
        RichText::new(label)
            .small()
            .strong()
            .family(crate::ui::fonts::medium()),
    );
    ui.label(value);
    ui.end_row();
}

fn format_quota_details(
    capabilities: Option<&core::ServerCapabilities>,
    language: crate::ui::UiLanguage,
    destination: bool,
) -> String {
    let Some(capabilities) = capabilities else {
        return language
            .text("Not observed; run endpoint readiness checks")
            .to_owned();
    };
    if capabilities.quota_exceeded {
        return if destination {
            language
                .text("Blocked: provider-reported INBOX-root quota is exhausted")
                .to_owned()
        } else {
            language
                .text("Observed: source INBOX-root quota is exhausted; source remains read-only")
                .to_owned()
        };
    }
    if !capabilities.quota_resources.is_empty() || capabilities.append_limit_bytes.is_some() {
        let quota_details = capabilities
            .quota_resources
            .iter()
            .map(|(resource, quota)| format!("{resource} {} / {}", quota.used, quota.limit))
            .collect::<Vec<_>>()
            .join(" · ");
        let mut details = Vec::new();
        if !quota_details.is_empty() {
            details.push(format!(
                "{}{}",
                language.text("INBOX-root quota provider units: "),
                quota_details
            ));
        }
        if let Some(limit) = capabilities.append_limit_bytes {
            details.push(format!(
                "{}{}",
                language.message("ui.max-append-message"),
                limit
            ));
        }
        return details.join(" · ");
    }
    if !capabilities.quota_observed {
        return language
            .text("Unknown: provider did not report usable INBOX-root quota headroom")
            .to_owned();
    }
    let details = capabilities
        .quota_resources
        .iter()
        .map(|(resource, quota)| format!("{resource} {} / {}", quota.used, quota.limit))
        .collect::<Vec<_>>()
        .join(" · ");
    if details.is_empty() {
        language
            .message("ui.observed-no-supported-quota-or-message-size-limit")
            .to_owned()
    } else {
        format!(
            "{}{}",
            language.text("INBOX-root quota provider units: "),
            details
        )
    }
}

fn auth_method_label(method: &str) -> &'static str {
    match method {
        "oauth2" => "OAuth 2.0",
        "password" => "Password / app password",
        _ => "Configured authentication",
    }
}

fn simulation_risks(
    namespace_warning: bool,
    destination_quota_exhausted: bool,
    authentication_verified: bool,
    inventory_available: bool,
) -> Vec<&'static str> {
    let mut risks = Vec::new();
    if destination_quota_exhausted {
        risks.push("High: destination quota is currently exhausted");
    }
    if namespace_warning {
        risks.push("Medium: namespace or shared-folder behavior needs review");
    }
    if !authentication_verified {
        risks.push("Readiness pending: authenticate both endpoints");
    }
    if !inventory_available {
        risks.push("Inventory pending: mailbox scale is unknown");
    }
    if risks.is_empty() {
        risks.push("No risk is established yet; provider-specific review is still required");
    }
    risks
}

#[cfg(test)]
mod tests {
    use super::{format_quota_details, simulation_risks};
    use crate::core::ServerCapabilities;
    use crate::provider::ProviderPreset;
    use crate::provider_qualification::{QualificationState, for_presets};

    #[test]
    fn qualification_ui_uses_the_shared_registry_for_declared_and_unlisted_pairs() {
        let status = for_presets(
            ProviderPreset::GoogleWorkspace,
            ProviderPreset::Microsoft365,
        );
        assert_eq!(status.status, QualificationState::NotQualified);
        assert_eq!(status.pair, "Google Workspace → Microsoft 365");

        let unlisted = for_presets(ProviderPreset::ZohoMail, ProviderPreset::Microsoft365);
        assert_eq!(unlisted.status, QualificationState::Unknown);
    }

    #[test]
    fn simulation_reports_observed_risks_and_does_not_claim_unknown_safety() {
        assert_eq!(
            simulation_risks(false, false, false, false),
            [
                "Readiness pending: authenticate both endpoints",
                "Inventory pending: mailbox scale is unknown"
            ]
        );
        assert_eq!(
            simulation_risks(true, true, true, true),
            [
                "High: destination quota is currently exhausted",
                "Medium: namespace or shared-folder behavior needs review"
            ]
        );
        assert_eq!(
            simulation_risks(false, false, true, true),
            ["No risk is established yet; provider-specific review is still required"]
        );
    }

    #[test]
    fn simulation_never_turns_missing_quota_into_capacity_headroom() {
        let capabilities =
            ServerCapabilities::from_inventory_summary("* CAPABILITY IMAP4rev1 QUOTA", 1, 0);
        assert_eq!(
            format_quota_details(Some(&capabilities), crate::ui::UiLanguage::English, true),
            "Unknown: provider did not report usable INBOX-root quota headroom"
        );
    }
}
