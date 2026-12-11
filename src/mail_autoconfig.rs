//! Opt-in lookup of a custom domain's published IMAP settings.
//!
//! Only the domain's own Mozilla-format autoconfig endpoints are asked, over
//! HTTPS: `https://autoconfig.<domain>/mail/config-v1.1.xml` and
//! `https://<domain>/.well-known/autoconfig/mail/config-v1.1.xml`. No third
//! party (such as a shared ISP database) is contacted and the account
//! address is never sent, only the domain the operator already typed. The
//! lookup runs only when the operator clicks for it, and the result is a
//! suggestion that preflight still verifies.

use quick_xml::Reader;
use quick_xml::events::Event;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

/// Shared by one lookup's worker thread and the account card that started
/// it. Cancelling asks the worker to stop; it checks before every HTTPS
/// request and between body chunks. A request already in flight cannot be
/// torn down by the blocking client, so it ends within its connect and total
/// timeouts. `finished` turns true when the worker has really ended.
#[derive(Clone, Debug, Default)]
pub(crate) struct LookupControl {
    cancelled: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
}

impl LookupControl {
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Marks the lookup finished when dropped, on every exit path of the
    /// worker, including a panic.
    pub(crate) fn finish_on_drop(&self) -> FinishOnDrop {
        FinishOnDrop(self.finished.clone())
    }
}

pub(crate) struct FinishOnDrop(Arc<AtomicBool>);

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// At most this many lookup workers run at once in one application, however
/// often lookups are started and cancelled.
pub(crate) const MAX_ACTIVE_LOOKUPS: usize = 2;

/// Counts running lookup workers against [`MAX_ACTIVE_LOOKUPS`].
#[derive(Clone, Debug, Default)]
pub(crate) struct LookupSlots(Arc<AtomicUsize>);

impl LookupSlots {
    /// The one counter for the whole application. Switching workspace
    /// replaces the application state, but workers of the old workspace
    /// keep their slots until they end, so the limit holds across switches.
    pub(crate) fn application() -> Self {
        static SLOTS: std::sync::OnceLock<LookupSlots> = std::sync::OnceLock::new();
        SLOTS.get_or_init(Self::default).clone()
    }

    /// A slot for one more worker, or `None` when the limit is reached. The
    /// slot is released when the returned guard is dropped.
    pub(crate) fn try_acquire(&self) -> Option<LookupSlot> {
        self.0
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_ACTIVE_LOOKUPS).then_some(active + 1)
            })
            .ok()
            .map(|_| LookupSlot(self.0.clone()))
    }

    #[cfg(test)]
    pub(crate) fn active(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

pub(crate) struct LookupSlot(Arc<AtomicUsize>);

impl Drop for LookupSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) const LOOKUP_CANCELLED: &str = "the lookup was cancelled";

/// IMAP settings published for a domain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiscoveredImap {
    pub(crate) host: String,
    pub(crate) port: String,
    /// `imaps` or `starttls`; plaintext servers are never offered.
    pub(crate) tls: &'static str,
    /// `password`, `oauth2`, or `unsupported` when the provider published a
    /// mechanism MailSwiftSync cannot use.
    pub(crate) auth: &'static str,
    /// Provider's locally expanded login suggestion, if published.
    pub(crate) username: Option<String>,
    /// Mechanisms from the provider for an actionable unsupported-auth error.
    pub(crate) unsupported_auth: Vec<String>,
}

#[derive(Default)]
struct DiscoveryCandidates {
    unsupported_fallback: Option<DiscoveredImap>,
}

impl DiscoveryCandidates {
    fn consider(&mut self, candidate: DiscoveredImap) -> Option<DiscoveredImap> {
        if candidate.auth == "unsupported" {
            if self.unsupported_fallback.is_none() {
                self.unsupported_fallback = Some(candidate);
            }
            None
        } else {
            Some(candidate)
        }
    }
}

const MAX_CONFIG_BYTES: u64 = 256 * 1024;

pub(crate) fn autoconfig_urls(domain: &str) -> [String; 2] {
    [
        format!("https://autoconfig.{domain}/mail/config-v1.1.xml"),
        format!("https://{domain}/.well-known/autoconfig/mail/config-v1.1.xml"),
    ]
}

/// Ask the domain's autoconfig endpoints, in order, for its IMAP server.
/// Stops with [`LOOKUP_CANCELLED`] as soon as `control` is cancelled.
pub(crate) fn discover(
    domain: &str,
    email: &str,
    control: &LookupControl,
) -> Result<DiscoveredImap, String> {
    if control.is_cancelled() {
        return Err(LOOKUP_CANCELLED.into());
    }
    let redirect_domain = domain.trim_end_matches('.').to_ascii_lowercase();
    let client = reqwest::blocking::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(15))
        // A domain may point its autoconfig endpoint at another host. Keep
        // redirects within the domain the operator asked us to inspect.
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            let allowed = attempt
                .url()
                .host_str()
                .is_some_and(|host| redirect_host_is_in_domain(host, &redirect_domain));
            if allowed && attempt.previous().len() < 3 {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .user_agent(concat!("MailSwiftSync/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("could not prepare the lookup: {error}"))?;
    let mut last_error = String::new();
    let mut candidates = DiscoveryCandidates::default();
    for url in autoconfig_urls(domain) {
        if control.is_cancelled() {
            return Err(LOOKUP_CANCELLED.into());
        }
        let response = match client
            .get(&url)
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
        {
            Ok(response) => response,
            Err(error) => {
                last_error = error.without_url().to_string();
                continue;
            }
        };
        let mut body = Vec::new();
        match read_body(response.take(MAX_CONFIG_BYTES + 1), &mut body, control) {
            Ok(true) => {}
            Ok(false) => return Err(LOOKUP_CANCELLED.into()),
            Err(error) => {
                last_error = error.to_string();
                continue;
            }
        }
        if body.len() as u64 > MAX_CONFIG_BYTES {
            last_error = "the published configuration is too large".into();
            continue;
        }
        if let Some(found) = parse_autoconfig(&String::from_utf8_lossy(&body), domain, email) {
            if let Some(supported) = candidates.consider(found) {
                return Ok(supported);
            }
            last_error = "one endpoint published an unsupported authentication method".into();
            continue;
        }
        last_error = "the published configuration lists no encrypted IMAP server".into();
    }
    if let Some(unsupported) = candidates.unsupported_fallback {
        return Ok(unsupported);
    }
    Err(format!(
        "{domain} publishes no mail settings MailSwiftSync could use ({last_error}). Enter the server from your provider's documentation."
    ))
}

/// Read `reader` into `body` in small chunks, checking for cancellation in
/// between. `Ok(false)` means the lookup was cancelled.
fn read_body(
    mut reader: impl Read,
    body: &mut Vec<u8>,
    control: &LookupControl,
) -> std::io::Result<bool> {
    let mut chunk = [0_u8; 8 * 1024];
    loop {
        if control.is_cancelled() {
            return Ok(false);
        }
        match reader.read(&mut chunk) {
            Ok(0) => return Ok(true),
            Ok(read) => body.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Redirects may stay on the domain itself, its `autoconfig.` host, or its
/// `www.` host: many sites send `example.org` to `www.example.org`, which
/// broke the well-known lookup for them. Other hosts, including other
/// subdomains, are refused.
fn redirect_host_is_in_domain(host: &str, domain: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.eq_ignore_ascii_case(domain)
        || ["autoconfig.", "www."]
            .iter()
            .any(|prefix| host.eq_ignore_ascii_case(&format!("{prefix}{domain}")))
}

#[derive(Default)]
struct Candidate {
    host: String,
    port: String,
    socket: String,
    auth: Vec<String>,
    username: Option<String>,
}

/// Pick the first IMAP server over implicit TLS, else over STARTTLS.
pub(crate) fn parse_autoconfig(xml: &str, domain: &str, email: &str) -> Option<DiscoveredImap> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut candidates = Vec::new();
    let mut current: Option<Candidate> = None;
    let mut field: Option<String> = None;
    loop {
        match reader.read_event().ok()? {
            Event::Start(start) => {
                let name = start.local_name().as_ref().to_owned();
                if name == "incomingServer" {
                    let imap = start.attributes().flatten().any(|attribute| {
                        attribute.key.local_name().as_ref() == "type"
                            && attribute.value.as_ref().eq_ignore_ascii_case("imap")
                    });
                    current = imap.then(Candidate::default);
                } else if current.is_some() {
                    field = Some(name);
                }
            }
            Event::Text(text) => {
                if let (Some(candidate), Some(name)) = (current.as_mut(), field.as_deref()) {
                    let value = AsRef::<str>::as_ref(&text).trim().to_owned();
                    match name {
                        "hostname" => candidate.host = value,
                        "port" => candidate.port = value,
                        "socketType" => candidate.socket = value,
                        "authentication" => candidate.auth.push(value),
                        "username" => candidate.username = Some(value),
                        _ => {}
                    }
                }
            }
            Event::End(end) => {
                if end.local_name().as_ref() == "incomingServer" {
                    candidates.extend(current.take());
                }
                field = None;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let mut unsupported = None;
    for socket in ["SSL", "STARTTLS"] {
        for candidate in candidates
            .iter()
            .filter(|candidate| candidate.socket.eq_ignore_ascii_case(socket))
        {
            if let Some(found) = usable(candidate, domain, email) {
                if found.auth != "unsupported" {
                    return Some(found);
                }
                unsupported.get_or_insert(found);
            }
        }
    }
    unsupported
}

fn usable(candidate: &Candidate, domain: &str, email: &str) -> Option<DiscoveredImap> {
    let host = candidate
        .host
        .replace("%EMAILDOMAIN%", domain)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let valid_host = !host.is_empty()
        && host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        });
    let port = candidate
        .port
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)?;
    if !valid_host {
        return None;
    }
    let tls = if candidate.socket.eq_ignore_ascii_case("SSL") {
        "imaps"
    } else {
        "starttls"
    };
    let has_password = candidate
        .auth
        .iter()
        .any(|method| method.eq_ignore_ascii_case("password-cleartext"));
    let has_oauth = candidate
        .auth
        .iter()
        .any(|method| method.eq_ignore_ascii_case("OAuth2"));
    let (auth, unsupported_auth) = if has_password {
        ("password", Vec::new())
    } else if has_oauth {
        ("oauth2", Vec::new())
    } else {
        ("unsupported", candidate.auth.clone())
    };
    let username = candidate.username.as_deref().map(|template| {
        let email = email.trim();
        let email_domain = email
            .rsplit_once('@')
            .map(|(_, domain)| domain)
            .unwrap_or(domain);
        let local = email
            .rsplit_once('@')
            .map(|(local, _)| local)
            .unwrap_or(email);
        template
            .replace("%EMAILADDRESS%", email)
            .replace("%EMAILLOCALPART%", local)
            .replace("%EMAILDOMAIN%", email_domain)
    });
    Some(DiscoveredImap {
        host,
        port: port.to_string(),
        tls,
        auth,
        username,
        unsupported_auth,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        DiscoveredImap, DiscoveryCandidates, autoconfig_urls, parse_autoconfig,
        redirect_host_is_in_domain,
    };

    const CONFIG: &str = r#"<?xml version="1.0"?>
<clientConfig version="1.1">
  <emailProvider id="example.org">
    <domain>example.org</domain>
    <incomingServer type="pop3">
      <hostname>pop.example.org</hostname><port>995</port><socketType>SSL</socketType>
    </incomingServer>
    <incomingServer type="imap">
      <hostname>plain.example.org</hostname><port>143</port><socketType>plain</socketType>
      <authentication>password-cleartext</authentication>
    </incomingServer>
    <incomingServer type="imap">
      <hostname>starttls.%EMAILDOMAIN%</hostname><port>143</port><socketType>STARTTLS</socketType>
      <authentication>password-cleartext</authentication>
    </incomingServer>
    <incomingServer type="imap">
      <hostname>IMAP.%EMAILDOMAIN%</hostname>
      <port>993</port>
      <socketType>SSL</socketType>
      <username>%EMAILADDRESS%</username>
      <authentication>OAuth2</authentication>
      <authentication>password-cleartext</authentication>
    </incomingServer>
    <outgoingServer type="smtp">
      <hostname>smtp.example.org</hostname><port>465</port><socketType>SSL</socketType>
    </outgoingServer>
  </emailProvider>
</clientConfig>"#;

    #[test]
    fn implicit_tls_imap_is_preferred_and_placeholders_are_filled() {
        assert_eq!(
            parse_autoconfig(CONFIG, "example.org", "alice@example.org"),
            Some(DiscoveredImap {
                host: "imap.example.org".into(),
                port: "993".into(),
                tls: "imaps",
                auth: "password",
                username: Some("alice@example.org".into()),
                unsupported_auth: Vec::new(),
            })
        );
    }

    #[test]
    fn starttls_is_used_only_without_implicit_tls_and_plaintext_never() {
        let starttls_only = CONFIG.replace(
            "<socketType>SSL</socketType>\n      <username>",
            "<socketType>plain</socketType>\n      <username>",
        );
        assert_eq!(
            parse_autoconfig(&starttls_only, "example.org", "alice@example.org")
                .map(|found| (found.host, found.tls)),
            Some(("starttls.example.org".into(), "starttls"))
        );
        let plaintext_only = r#"<clientConfig><emailProvider><incomingServer type="imap">
            <hostname>imap.example.org</hostname><port>143</port><socketType>plain</socketType>
            </incomingServer></emailProvider></clientConfig>"#;
        assert_eq!(
            parse_autoconfig(plaintext_only, "example.org", "alice@example.org"),
            None
        );
    }

    #[test]
    fn oauth_only_servers_select_oauth_and_bad_entries_are_ignored() {
        let oauth = r#"<clientConfig><emailProvider>
            <incomingServer type="imap"><hostname>bad host</hostname><port>993</port><socketType>SSL</socketType></incomingServer>
            <incomingServer type="imap"><hostname>imap.example.org</hostname><port>99999</port><socketType>SSL</socketType></incomingServer>
            <incomingServer type="imap"><hostname>mail.example.org</hostname><port>993</port><socketType>SSL</socketType><authentication>OAuth2</authentication></incomingServer>
            </emailProvider></clientConfig>"#;
        assert_eq!(
            parse_autoconfig(oauth, "example.org", "alice@example.org")
                .map(|found| (found.host, found.auth)),
            Some(("mail.example.org".into(), "oauth2"))
        );
        assert_eq!(
            parse_autoconfig("not xml <<<", "example.org", "alice@example.org"),
            None
        );
        assert_eq!(
            parse_autoconfig("", "example.org", "alice@example.org"),
            None
        );
    }

    #[test]
    fn username_templates_expand_locally_and_unknown_auth_is_not_guessed() {
        let config = r#"<clientConfig><emailProvider><incomingServer type="imap">
            <hostname>mail.example.org</hostname><port>993</port><socketType>SSL</socketType>
            <username>%EMAILLOCALPART%@%EMAILDOMAIN%</username><authentication>SCRAM-SHA-256</authentication>
            </incomingServer></emailProvider></clientConfig>"#;
        let found = parse_autoconfig(config, "example.org", "alice@example.org").unwrap();
        assert_eq!(found.username.as_deref(), Some("alice@example.org"));
        assert_eq!(found.auth, "unsupported");
        assert_eq!(found.unsupported_auth, ["SCRAM-SHA-256"]);

        let address = config.replace("%EMAILLOCALPART%@%EMAILDOMAIN%", "%EMAILADDRESS%");
        assert_eq!(
            parse_autoconfig(&address, "example.org", "alice@example.org")
                .unwrap()
                .username
                .as_deref(),
            Some("alice@example.org")
        );
        let absent_auth = config.replace("<authentication>SCRAM-SHA-256</authentication>", "");
        assert_eq!(
            parse_autoconfig(&absent_auth, "example.org", "alice@example.org")
                .unwrap()
                .auth,
            "unsupported"
        );
    }

    #[test]
    fn discovery_prefers_second_supported_endpoint_over_first_unsupported_one() {
        let unsupported = DiscoveredImap {
            host: "first.example.org".into(),
            port: "993".into(),
            tls: "imaps",
            auth: "unsupported",
            username: Some("alice".into()),
            unsupported_auth: vec!["SCRAM-SHA-256".into()],
        };
        let supported = DiscoveredImap {
            host: "second.example.org".into(),
            port: "993".into(),
            tls: "imaps",
            auth: "password",
            username: None,
            unsupported_auth: Vec::new(),
        };
        let mut candidates = DiscoveryCandidates::default();
        assert!(candidates.consider(unsupported.clone()).is_none());
        assert_eq!(candidates.consider(supported.clone()), Some(supported));
        assert_eq!(candidates.unsupported_fallback, Some(unsupported.clone()));

        let mut only_unsupported = DiscoveryCandidates::default();
        assert!(only_unsupported.consider(unsupported.clone()).is_none());
        assert_eq!(only_unsupported.unsupported_fallback, Some(unsupported));
    }

    #[test]
    fn only_the_domains_own_https_endpoints_are_asked() {
        let urls = autoconfig_urls("example.org");
        assert_eq!(
            urls,
            [
                "https://autoconfig.example.org/mail/config-v1.1.xml".to_owned(),
                "https://example.org/.well-known/autoconfig/mail/config-v1.1.xml".to_owned(),
            ]
        );
        for url in urls {
            assert!(!url.contains('@') && !url.contains('?'));
        }
    }

    #[test]
    fn autoconfig_redirects_stay_within_the_requested_domain() {
        for host in [
            "example.org",
            "autoconfig.example.org",
            "www.example.org",
            "WWW.Example.org.",
        ] {
            assert!(redirect_host_is_in_domain(host, "example.org"), "{host}");
        }
        for host in [
            "example.org.attacker.invalid",
            "notexample.org",
            "attacker.invalid",
            "mail.example.org",
            "www.example.org.attacker.invalid",
            "wwwexample.org",
        ] {
            assert!(!redirect_host_is_in_domain(host, "example.org"), "{host}");
        }
    }
}

#[cfg(test)]
mod network_tests {
    /// Opt-in check against real published configurations:
    /// `MAILSWIFTSYNC_TEST_AUTOCONFIG=1 cargo test -- --ignored real_autoconfig`.
    #[test]
    #[ignore]
    fn real_autoconfig_endpoints_yield_encrypted_imap() {
        if std::env::var_os("MAILSWIFTSYNC_TEST_AUTOCONFIG").is_none() {
            return;
        }
        for domain in ["posteo.de", "mailbox.org"] {
            let found = super::discover(
                domain,
                &format!("person@{domain}"),
                &super::LookupControl::default(),
            )
            .unwrap();
            assert!(found.host.ends_with(domain), "{domain}: {found:?}");
            assert!(matches!(found.tls, "imaps" | "starttls"), "{found:?}");
            eprintln!("{domain}: {found:?}");
        }
        assert!(
            super::discover(
                "example.invalid",
                "person@example.invalid",
                &super::LookupControl::default()
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod lookup_control_tests {
    use super::{
        LOOKUP_CANCELLED, LookupControl, LookupSlots, MAX_ACTIVE_LOOKUPS, discover, read_body,
    };
    use std::io::Read;
    use std::time::Duration;

    #[test]
    fn a_cancelled_lookup_contacts_nobody() {
        let control = LookupControl::default();
        control.cancel();
        let started = std::time::Instant::now();
        // No network is used: the check comes before the client is built.
        let error = discover("example.org", "person@example.org", &control).unwrap_err();
        assert_eq!(error, LOOKUP_CANCELLED);
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn reading_a_body_stops_between_chunks_once_cancelled() {
        struct CancelAfterFirstChunk(LookupControl, usize);
        impl Read for CancelAfterFirstChunk {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                self.1 += 1;
                self.0.cancel();
                buffer[0] = b'x';
                Ok(1)
            }
        }
        let control = LookupControl::default();
        let mut reader = CancelAfterFirstChunk(control.clone(), 0);
        let mut body = Vec::new();
        assert!(!read_body(&mut reader, &mut body, &control).unwrap());
        assert_eq!(reader.1, 1, "nothing more is read after cancelling");
        let mut body = Vec::new();
        assert!(
            read_body(
                &b"<clientConfig/>"[..],
                &mut body,
                &LookupControl::default()
            )
            .unwrap()
        );
        assert_eq!(body, b"<clientConfig/>");
    }

    /// Every workspace a run of the application opens draws from the same
    /// counter (the only test that uses it, so nothing else interferes).
    #[test]
    fn the_application_counter_is_shared_by_every_workspace() {
        let first_workspace = super::LookupSlots::application();
        let second_workspace = super::LookupSlots::application();
        let held = first_workspace.try_acquire().unwrap();
        assert_eq!(second_workspace.active(), 1);
        drop(held);
        assert_eq!(second_workspace.active(), 0);
    }

    #[test]
    fn lookup_workers_are_bounded() {
        let slots = LookupSlots::default();
        let held = (0..MAX_ACTIVE_LOOKUPS)
            .map(|_| slots.try_acquire().expect("free slot"))
            .collect::<Vec<_>>();
        assert!(slots.try_acquire().is_none(), "no worker beyond the limit");
        drop(held);
        assert_eq!(slots.active(), 0);
        assert!(slots.try_acquire().is_some());
    }

    #[test]
    fn a_worker_is_marked_finished_on_every_exit() {
        let control = LookupControl::default();
        let worker = control.clone();
        let _ = std::thread::spawn(move || {
            let _finished = worker.finish_on_drop();
            panic!("worker failure");
        })
        .join();
        assert!(control.is_finished());
    }
}
