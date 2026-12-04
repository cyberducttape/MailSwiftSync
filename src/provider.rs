//! Provider connection presets used to reduce first-run configuration work.
//!
//! These are endpoint hints, not provider integrations. They never provision
//! accounts, request OAuth consent, or imply that a provider's policy permits
//! password authentication. Readiness discovery and the selected engine remain
//! authoritative.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ProviderPreset {
    #[default]
    GenericImap,
    CpanelDovecot,
    GoogleWorkspace,
    Microsoft365,
    Fastmail,
    ZohoMail,
    ICloud,
    YahooMail,
    AolMail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProviderDefaults {
    pub(crate) host: &'static str,
    pub(crate) port: &'static str,
    pub(crate) tls: &'static str,
    pub(crate) auth: &'static str,
    pub(crate) note: &'static str,
}

impl ProviderPreset {
    pub(crate) const ALL: [Self; 9] = [
        Self::GenericImap,
        Self::CpanelDovecot,
        Self::GoogleWorkspace,
        Self::Microsoft365,
        Self::ICloud,
        Self::YahooMail,
        Self::AolMail,
        Self::Fastmail,
        Self::ZohoMail,
    ];

    #[cfg(test)]
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::GenericImap => "Generic IMAP preset",
            Self::CpanelDovecot => "cPanel / Dovecot preset",
            Self::GoogleWorkspace => "Google Workspace preset",
            Self::Microsoft365 => "Microsoft 365 preset",
            Self::Fastmail => "Fastmail preset",
            Self::ZohoMail => "Zoho Mail preset",
            Self::ICloud => "iCloud Mail preset",
            Self::YahooMail => "Yahoo Mail preset",
            Self::AolMail => "AOL Mail preset",
        }
    }

    /// Provider name for account cards (without the "preset" suffix).
    pub(crate) fn display_name(self) -> &'static str {
        match self {
            Self::GenericImap => "Other IMAP server",
            Self::CpanelDovecot => "cPanel / Dovecot",
            Self::GoogleWorkspace => "Gmail / Google Workspace",
            Self::Microsoft365 => "Microsoft 365 / Outlook.com",
            Self::Fastmail => "Fastmail",
            Self::ZohoMail => "Zoho Mail",
            Self::ICloud => "iCloud Mail",
            Self::YahooMail => "Yahoo Mail",
            Self::AolMail => "AOL Mail",
        }
    }

    /// Stable identifier used by `capabilities.toml` qualification records.
    pub(crate) fn qualification_id(self) -> &'static str {
        match self {
            Self::GenericImap => "generic_imap",
            Self::CpanelDovecot => "cpanel_dovecot",
            Self::GoogleWorkspace => "google_workspace",
            Self::Microsoft365 => "microsoft365",
            Self::Fastmail => "fastmail",
            Self::ZohoMail => "zoho_mail",
            Self::ICloud => "icloud",
            Self::YahooMail => "yahoo_mail",
            Self::AolMail => "aol_mail",
        }
    }

    /// Parse the stable provider identifiers accepted by the qualification
    /// status CLI. Display labels and endpoint hostnames are intentionally not
    /// accepted as identifiers so automation remains unambiguous.
    pub(crate) fn from_qualification_id(value: &str) -> Option<Self> {
        match value {
            "generic_imap" => Some(Self::GenericImap),
            "cpanel_dovecot" => Some(Self::CpanelDovecot),
            "google_workspace" => Some(Self::GoogleWorkspace),
            "microsoft365" => Some(Self::Microsoft365),
            "fastmail" => Some(Self::Fastmail),
            "zoho_mail" => Some(Self::ZohoMail),
            "icloud" => Some(Self::ICloud),
            "yahoo_mail" => Some(Self::YahooMail),
            "aol_mail" => Some(Self::AolMail),
            _ => None,
        }
    }

    /// Recognize a provider from its preset IMAP endpoint so profiles loaded
    /// without a remembered preset still get the provider-specific card.
    pub(crate) fn infer_from_host(host: &str) -> Option<Self> {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        Self::ALL.into_iter().find(|preset| {
            let preset_host = preset.defaults().host;
            !preset_host.is_empty() && host == preset_host
        })
    }

    pub(crate) fn runbook_name(self) -> &'static str {
        match self {
            Self::GenericImap => "generic",
            Self::CpanelDovecot => "generic",
            Self::GoogleWorkspace => "gmail",
            Self::Microsoft365 => "microsoft365",
            Self::Fastmail => "fastmail",
            Self::ZohoMail => "zoho",
            Self::ICloud | Self::YahooMail | Self::AolMail => "generic",
        }
    }

    pub(crate) fn defaults(self) -> ProviderDefaults {
        match self {
            Self::GenericImap => ProviderDefaults {
                host: "",
                port: "993",
                tls: "imaps",
                auth: "password",
                note: "Enter the provider's documented IMAP endpoint and authentication policy.",
            },
            Self::CpanelDovecot => ProviderDefaults {
                host: "",
                port: "993",
                tls: "imaps",
                auth: "password",
                note: "Enter the cPanel mail server for this domain. cPanel endpoints vary by hosting provider; confirm the hostname in the hosting account.",
            },
            Self::GoogleWorkspace => ProviderDefaults {
                host: "imap.gmail.com",
                port: "993",
                tls: "imaps",
                auth: "oauth2",
                note: "Personal Gmail: use a Google app password (needs 2-Step Verification). Workspace administrators can register their own OAuth client and use Connect Google Workspace account below.",
            },
            Self::Microsoft365 => ProviderDefaults {
                host: "outlook.office365.com",
                port: "993",
                tls: "imaps",
                auth: "oauth2",
                note: "Register your own OAuth application, then use Connect Microsoft 365 account below to store a refresh token; live launches refresh access tokens automatically. Exchange Online IMAP and tenant OAuth policy must permit the account.",
            },
            Self::Fastmail => ProviderDefaults {
                host: "imap.fastmail.com",
                port: "993",
                tls: "imaps",
                auth: "password",
                note: "Use a Fastmail app password, not the primary account password; create it in Fastmail security settings before preflight.",
            },
            Self::ZohoMail => ProviderDefaults {
                host: "imap.zoho.com",
                port: "993",
                tls: "imaps",
                auth: "password",
                note: "Zoho region and account policy may change the endpoint; confirm the documented IMAP host before preflight.",
            },
            Self::ICloud => ProviderDefaults {
                host: "imap.mail.me.com",
                port: "993",
                tls: "imaps",
                auth: "password",
                note: "Use an app-specific password, not your Apple Account password: create one at account.apple.com under Sign-In and Security.",
            },
            Self::YahooMail => ProviderDefaults {
                host: "imap.mail.yahoo.com",
                port: "993",
                tls: "imaps",
                auth: "password",
                note: "Use a Yahoo app password, not your account password: create one in Yahoo Account Security under Generate app password.",
            },
            Self::AolMail => ProviderDefaults {
                host: "imap.aol.com",
                port: "993",
                tls: "imaps",
                auth: "password",
                note: "Use an AOL app password, not your account password: create one in AOL Account Security under Generate app password.",
            },
        }
    }
}

/// A one-click endpoint hint derived from the account address the operator
/// typed. It is computed offline from the address alone: nothing is looked up
/// over the network and nothing leaves the machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EndpointSuggestion {
    /// The address belongs to a hosted provider with a preset.
    Preset(ProviderPreset),
    /// A conventional `imap.<domain>` guess for any other domain. Preflight
    /// still decides whether it is right.
    Host(String),
}

/// Consumer and hosted domains whose IMAP endpoint is the preset's. Custom
/// domains hosted by these providers cannot be recognized offline and get the
/// `imap.<domain>` guess instead.
const PROVIDER_DOMAINS: &[(&str, ProviderPreset)] = &[
    ("gmail.com", ProviderPreset::GoogleWorkspace),
    ("googlemail.com", ProviderPreset::GoogleWorkspace),
    ("outlook.com", ProviderPreset::Microsoft365),
    ("hotmail.com", ProviderPreset::Microsoft365),
    ("live.com", ProviderPreset::Microsoft365),
    ("msn.com", ProviderPreset::Microsoft365),
    ("fastmail.com", ProviderPreset::Fastmail),
    ("fastmail.fm", ProviderPreset::Fastmail),
    ("zoho.com", ProviderPreset::ZohoMail),
    ("zohomail.com", ProviderPreset::ZohoMail),
    ("icloud.com", ProviderPreset::ICloud),
    ("me.com", ProviderPreset::ICloud),
    ("mac.com", ProviderPreset::ICloud),
    ("yahoo.com", ProviderPreset::YahooMail),
    ("ymail.com", ProviderPreset::YahooMail),
    ("rocketmail.com", ProviderPreset::YahooMail),
    ("aol.com", ProviderPreset::AolMail),
    ("aim.com", ProviderPreset::AolMail),
];

/// Suggest server settings for an account address such as `ana@example.com`.
/// Returns `None` unless the text is a plausible address with a dotted DNS
/// domain, so plain user names (common for cPanel and Dovecot) get no hint.
pub(crate) fn suggest_endpoint_for_address(address: &str) -> Option<EndpointSuggestion> {
    let (local, domain) = address.trim().split_once('@')?;
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    if local.is_empty() || !valid_dns_domain(&domain) {
        return None;
    }
    if let Some((_, preset)) = PROVIDER_DOMAINS.iter().find(|(known, _)| *known == domain) {
        return Some(EndpointSuggestion::Preset(*preset));
    }
    Some(EndpointSuggestion::Host(format!("imap.{domain}")))
}

/// Whether an address is a consumer Gmail account rather than a Workspace
/// domain. Such accounts sign in with an app password, because registering
/// an OAuth client is not something an individual can reasonably do.
pub(crate) fn is_personal_google_address(address: &str) -> bool {
    address
        .trim()
        .rsplit_once('@')
        .map(|(_, domain)| domain.trim_end_matches('.').to_ascii_lowercase())
        .is_some_and(|domain| matches!(domain.as_str(), "gmail.com" | "googlemail.com"))
}

fn valid_dns_domain(domain: &str) -> bool {
    let labels: Vec<&str> = domain.split('.').collect();
    domain.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        && labels
            .last()
            .is_some_and(|tld| !tld.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::{EndpointSuggestion, ProviderPreset, suggest_endpoint_for_address};

    #[test]
    fn account_addresses_suggest_presets_or_a_conventional_imap_host() {
        assert_eq!(
            suggest_endpoint_for_address(" Ana@GMail.com "),
            Some(EndpointSuggestion::Preset(ProviderPreset::GoogleWorkspace))
        );
        assert_eq!(
            suggest_endpoint_for_address("bo@hotmail.com"),
            Some(EndpointSuggestion::Preset(ProviderPreset::Microsoft365))
        );
        assert_eq!(
            suggest_endpoint_for_address("cy@fastmail.fm."),
            Some(EndpointSuggestion::Preset(ProviderPreset::Fastmail))
        );
        assert_eq!(
            suggest_endpoint_for_address("dee@zohomail.com"),
            Some(EndpointSuggestion::Preset(ProviderPreset::ZohoMail))
        );
        assert_eq!(
            suggest_endpoint_for_address("eve@me.com"),
            Some(EndpointSuggestion::Preset(ProviderPreset::ICloud))
        );
        assert_eq!(
            suggest_endpoint_for_address("fay@yahoo.com"),
            Some(EndpointSuggestion::Preset(ProviderPreset::YahooMail))
        );
        assert_eq!(
            suggest_endpoint_for_address("gus@aol.com"),
            Some(EndpointSuggestion::Preset(ProviderPreset::AolMail))
        );
        assert_eq!(
            suggest_endpoint_for_address("info@Example.co.uk"),
            Some(EndpointSuggestion::Host("imap.example.co.uk".into()))
        );
        for no_hint in [
            "",
            "ana",
            "@example.com",
            "ana@",
            "ana@localhost",
            "ana@exa mple.com",
            "ana@-example.com",
            "ana@example..com",
            "ana@10.0.0.1",
            "a@b@example.com",
        ] {
            assert_eq!(suggest_endpoint_for_address(no_hint), None, "{no_hint}");
        }
    }

    #[test]
    fn only_consumer_gmail_addresses_count_as_personal_google_accounts() {
        use super::is_personal_google_address;
        assert!(is_personal_google_address(" Ana@GMail.com "));
        assert!(is_personal_google_address("bo@googlemail.com."));
        assert!(!is_personal_google_address("ana@workspace.example"));
        assert!(!is_personal_google_address("ana@notgmail.com"));
        assert!(!is_personal_google_address("gmail.com"));
    }

    #[test]
    fn hosted_provider_endpoints_are_recognized_for_loaded_profiles() {
        assert_eq!(
            ProviderPreset::infer_from_host("IMAP.gmail.com."),
            Some(ProviderPreset::GoogleWorkspace)
        );
        assert_eq!(
            ProviderPreset::infer_from_host("outlook.office365.com"),
            Some(ProviderPreset::Microsoft365)
        );
        // Presets without a fixed endpoint never match, including empty hosts.
        assert_eq!(ProviderPreset::infer_from_host(""), None);
        assert_eq!(ProviderPreset::infer_from_host("imap.example.com"), None);
        for preset in ProviderPreset::ALL {
            assert!(!preset.display_name().contains("preset"));
        }
    }

    #[test]
    fn presets_are_explicit_hints_with_safe_defaults() {
        assert_eq!(
            ProviderPreset::GoogleWorkspace.defaults().host,
            "imap.gmail.com"
        );
        assert_eq!(ProviderPreset::GoogleWorkspace.defaults().auth, "oauth2");
        assert_eq!(
            ProviderPreset::Microsoft365.defaults().host,
            "outlook.office365.com"
        );
        assert_eq!(ProviderPreset::Fastmail.defaults().port, "993");
        assert_eq!(ProviderPreset::CpanelDovecot.defaults().port, "993");
        assert_eq!(ProviderPreset::ALL.len(), 9);
        for (preset, host) in [
            (ProviderPreset::ICloud, "imap.mail.me.com"),
            (ProviderPreset::YahooMail, "imap.mail.yahoo.com"),
            (ProviderPreset::AolMail, "imap.aol.com"),
        ] {
            let defaults = preset.defaults();
            assert_eq!(
                (defaults.host, defaults.port, defaults.tls),
                (host, "993", "imaps")
            );
            // Consumer providers take app passwords, never the account password.
            assert_eq!(defaults.auth, "password");
            assert!(defaults.note.contains("password, not your"), "{preset:?}");
            assert_eq!(preset.runbook_name(), "generic");
        }
        assert!(ProviderPreset::GoogleWorkspace.label().ends_with(" preset"));
        assert!(ProviderPreset::Microsoft365.label().ends_with(" preset"));
        assert_eq!(ProviderPreset::GoogleWorkspace.runbook_name(), "gmail");
        assert_eq!(ProviderPreset::Microsoft365.runbook_name(), "microsoft365");
        assert_eq!(ProviderPreset::Fastmail.runbook_name(), "fastmail");
    }

    #[test]
    fn every_stable_qualification_id_round_trips_and_unknown_ids_are_rejected() {
        for preset in ProviderPreset::ALL {
            assert_eq!(
                ProviderPreset::from_qualification_id(preset.qualification_id()),
                Some(preset)
            );
        }
        assert_eq!(
            ProviderPreset::from_qualification_id("Google Workspace"),
            None
        );
        assert_eq!(ProviderPreset::from_qualification_id("unknown"), None);
    }
}
