//! Interactive OAuth 2.0 authorization for the imapsync XOAUTH2 path.
//!
//! This is the native-application authorization-code flow (RFC 8252) with
//! PKCE (RFC 7636): MailSwiftSync prints the provider's consent URL, waits on
//! a one-shot loopback listener for the redirect, checks the `state` value,
//! exchanges the code over the same bounded HTTPS client used for refresh,
//! and stores the resulting refresh configuration in the OS keyring entry
//! that live launches already read. The operator still registers their own
//! OAuth application; MailSwiftSync ships no client ID of its own.
use crate::credentials::SecretString;
use crate::oauth_redirect::{RedirectOutcome, parse_redirect_request};
use crate::oauth_refresh::{OAuthRefreshConfig, RefreshedToken, post_token_request};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};
use std::{
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use uuid::Uuid;
use zeroize::Zeroizing;

/// How long the operator has to complete consent in the browser.
pub(crate) const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(300);
const REDIRECT_READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECT_REQUEST_BYTES: usize = 16 * 1024;
/// Browsers commonly request `/favicon.ico` next to the redirect. Bound how
/// many unrelated requests are tolerated before the flow gives up.
const MAX_UNRELATED_REQUESTS: usize = 8;
/// A mistyped or replayed callback must not end the flow, but a local
/// process sending a stream of bad callbacks must not keep the listener busy
/// for the whole consent window either. Past this budget the flow stops and
/// the operator starts a fresh authorization.
const MAX_INVALID_CALLBACKS: usize = 16;

/// Endpoints and request shape for one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderProfile {
    pub(crate) authorize_endpoint: String,
    pub(crate) token_endpoint: String,
    pub(crate) scope: String,
    pub(crate) extra_parameters: Vec<(&'static str, &'static str)>,
    /// Loopback host written into `redirect_uri`. It must match the host the
    /// operator registered with the provider.
    pub(crate) redirect_host: RedirectHost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedirectHost {
    Ipv4Loopback,
    Localhost,
}

impl RedirectHost {
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "127.0.0.1" => Ok(Self::Ipv4Loopback),
            "localhost" => Ok(Self::Localhost),
            _ => Err("--redirect-host must be 127.0.0.1 or localhost".into()),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Ipv4Loopback => "127.0.0.1",
            Self::Localhost => "localhost",
        }
    }
}

/// Operator-supplied overrides. Provider presets fill everything except the
/// client ID; `custom` requires the endpoints and scope explicitly.
#[derive(Debug, Default)]
pub(crate) struct ProviderOverrides {
    pub(crate) tenant: Option<String>,
    pub(crate) authorize_endpoint: Option<String>,
    pub(crate) token_endpoint: Option<String>,
    pub(crate) scope: Option<String>,
    pub(crate) redirect_host: Option<RedirectHost>,
}

pub(crate) fn provider_profile(
    provider: &str,
    overrides: ProviderOverrides,
) -> Result<ProviderProfile, String> {
    let mut profile = match provider {
        "google" => {
            if overrides.tenant.is_some() {
                return Err("--tenant applies only to the microsoft provider".into());
            }
            ProviderProfile {
                authorize_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".into(),
                token_endpoint: "https://oauth2.googleapis.com/token".into(),
                scope: "https://mail.google.com/".into(),
                // Google returns a refresh token only for offline access, and
                // only on a consent screen shown in this request.
                extra_parameters: vec![("access_type", "offline"), ("prompt", "consent")],
                redirect_host: RedirectHost::Ipv4Loopback,
            }
        }
        "microsoft" => {
            let tenant = overrides
                .tenant
                .as_deref()
                .ok_or("--tenant is required for the microsoft provider")?;
            validate_tenant(tenant)?;
            ProviderProfile {
                authorize_endpoint: format!(
                    "https://login.microsoftonline.com/{tenant}/oauth2/v2.0/authorize"
                ),
                token_endpoint: format!(
                    "https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token"
                ),
                scope: "https://outlook.office.com/IMAP.AccessAsUser.All offline_access".into(),
                extra_parameters: Vec::new(),
                redirect_host: RedirectHost::Localhost,
            }
        }
        "custom" => {
            if overrides.tenant.is_some() {
                return Err("--tenant applies only to the microsoft provider".into());
            }
            ProviderProfile {
                authorize_endpoint: overrides
                    .authorize_endpoint
                    .clone()
                    .ok_or("--authorize-url is required for the custom provider")?,
                token_endpoint: overrides
                    .token_endpoint
                    .clone()
                    .ok_or("--token-url is required for the custom provider")?,
                scope: overrides
                    .scope
                    .clone()
                    .ok_or("--scope is required for the custom provider")?,
                extra_parameters: Vec::new(),
                redirect_host: RedirectHost::Ipv4Loopback,
            }
        }
        _ => return Err("provider must be google, microsoft, or custom".into()),
    };
    if provider != "custom" {
        if let Some(endpoint) = overrides.authorize_endpoint {
            profile.authorize_endpoint = endpoint;
        }
        if let Some(endpoint) = overrides.token_endpoint {
            profile.token_endpoint = endpoint;
        }
        if let Some(scope) = overrides.scope {
            profile.scope = scope;
        }
    }
    if let Some(host) = overrides.redirect_host {
        profile.redirect_host = host;
    }
    for (name, endpoint) in [
        ("authorization", &profile.authorize_endpoint),
        ("token", &profile.token_endpoint),
    ] {
        let url = reqwest::Url::parse(endpoint)
            .map_err(|error| format!("invalid OAuth {name} endpoint: {error}"))?;
        if url.scheme() != "https" || url.host_str().is_none_or(str::is_empty) {
            return Err(format!("the OAuth {name} endpoint must be an https:// URL"));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(format!(
                "the OAuth {name} endpoint must not contain user information"
            ));
        }
        let policy = crate::organization_policy::OrganizationPolicy::load()
            .map_err(|error| format!("OAuth organization policy is unavailable: {error}"))?;
        crate::organization_policy::validate_oauth_endpoint_policy(
            &url,
            &policy.oauth,
            &format!("OAuth {name}"),
        )?;
    }
    if profile.scope.trim().is_empty() || profile.scope.chars().any(char::is_control) {
        return Err("the OAuth scope must be non-empty and contain no control characters".into());
    }
    Ok(profile)
}

fn validate_tenant(tenant: &str) -> Result<(), String> {
    if tenant.is_empty()
        || tenant.len() > 256
        || !tenant
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    {
        return Err(
            "--tenant must be a tenant ID, verified domain, organizations, or common".into(),
        );
    }
    Ok(())
}

/// PKCE verifier and its S256 challenge.
pub(crate) struct Pkce {
    pub(crate) verifier: Zeroizing<String>,
    pub(crate) challenge: String,
}

pub(crate) fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn random_token(bytes: usize) -> Result<Zeroizing<String>, String> {
    let mut buffer = Zeroizing::new(vec![0_u8; bytes]);
    SystemRandom::new()
        .fill(&mut buffer)
        .map_err(|_| "the operating system random source is unavailable".to_owned())?;
    Ok(Zeroizing::new(URL_SAFE_NO_PAD.encode(&*buffer)))
}

pub(crate) fn new_pkce() -> Result<Pkce, String> {
    // 32 random bytes encode to a 43-character verifier, the RFC 7636 minimum
    // length, drawn entirely from the unreserved character set.
    let verifier = random_token(32)?;
    let challenge = pkce_challenge(&verifier);
    Ok(Pkce {
        verifier,
        challenge,
    })
}

pub(crate) fn new_state() -> Result<Zeroizing<String>, String> {
    random_token(32)
}

pub(crate) fn redirect_uri(host: RedirectHost, port: u16) -> String {
    format!("http://{}:{port}/", host.as_str())
}

pub(crate) struct AuthorizationRequest<'a> {
    pub(crate) profile: &'a ProviderProfile,
    pub(crate) client_id: &'a str,
    pub(crate) redirect_uri: &'a str,
    pub(crate) state: &'a str,
    pub(crate) code_challenge: &'a str,
    pub(crate) login_hint: Option<&'a str>,
}

pub(crate) fn authorization_url(request: &AuthorizationRequest<'_>) -> Result<String, String> {
    let mut url = reqwest::Url::parse(&request.profile.authorize_endpoint)
        .map_err(|error| format!("invalid OAuth authorization endpoint: {error}"))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", request.client_id)
            .append_pair("redirect_uri", request.redirect_uri)
            .append_pair("scope", &request.profile.scope)
            .append_pair("state", request.state)
            .append_pair("code_challenge", request.code_challenge)
            .append_pair("code_challenge_method", "S256");
        for (name, value) in &request.profile.extra_parameters {
            query.append_pair(name, value);
        }
        if let Some(hint) = request.login_hint {
            query.append_pair("login_hint", hint);
        }
    }
    Ok(url.into())
}

/// Loopback listeners for one redirect port. `localhost` may resolve to
/// either loopback family in the operator's browser, so both are bound on the
/// same port when that host is registered.
pub(crate) struct RedirectListener {
    listeners: Vec<TcpListener>,
    port: u16,
}

/// One in-progress interactive authorization, prepared on the UI thread and
/// completed on a worker so neither the loopback wait nor HTTPS calls block
/// egui. PKCE/state material stays owned by the session and is zeroized when
/// it is dropped.
pub(crate) struct PendingAuthorization {
    profile: ProviderProfile,
    client_id: String,
    client_secret: Option<SecretString>,
    redirect_uri: String,
    state: Zeroizing<String>,
    pkce: Pkce,
    listener: RedirectListener,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthorizationProgress {
    CodeReceived,
    ConfigurationExchanged,
}

impl PendingAuthorization {
    pub(crate) fn begin(
        provider: &str,
        overrides: ProviderOverrides,
        client_id: &str,
        client_secret: Option<SecretString>,
        login_hint: Option<&str>,
    ) -> Result<(Self, String), String> {
        if client_id.trim().is_empty() || client_id.chars().any(char::is_control) {
            return Err(
                "the OAuth client ID must be non-empty and contain no control characters".into(),
            );
        }
        if login_hint.is_some_and(|hint| hint.chars().any(char::is_control)) {
            return Err("the OAuth login hint must not contain control characters".into());
        }
        let profile = provider_profile(provider, overrides)?;
        #[cfg(not(test))]
        {
            let policy = crate::organization_policy::OrganizationPolicy::load()
                .map_err(|error| format!("OAuth organization policy is unavailable: {error}"))?;
            let authorize_url = reqwest::Url::parse(&profile.authorize_endpoint)
                .map_err(|error| format!("invalid OAuth authorization endpoint: {error}"))?;
            crate::organization_policy::resolve_policy_checked_https_target(
                &authorize_url,
                policy.oauth.allow_private_networks,
                &policy.oauth.allowed_domains,
                "OAuth authorization",
            )?;
            // The browser owns the eventual authorization connection and
            // performs its own DNS resolution. This check protects the
            // hand-off boundary, while the authorization-code token exchange
            // separately pins its HTTP connection to the checked addresses.
        }
        let pkce = new_pkce()?;
        let state = new_state()?;
        let listener = RedirectListener::bind(profile.redirect_host)?;
        let redirect_uri = redirect_uri(profile.redirect_host, listener.port());
        let url = authorization_url(&AuthorizationRequest {
            profile: &profile,
            client_id,
            redirect_uri: &redirect_uri,
            state: &state,
            code_challenge: &pkce.challenge,
            login_hint,
        })?;
        Ok((
            Self {
                profile,
                client_id: client_id.to_owned(),
                client_secret,
                redirect_uri,
                state,
                pkce,
                listener,
            },
            url,
        ))
    }

    pub(crate) fn complete(
        self,
        cancelled: &AtomicBool,
        mut progress: impl FnMut(AuthorizationProgress),
    ) -> Result<OAuthRefreshConfig, String> {
        let code = self.listener.wait_for_code_cancellable(
            &self.state,
            AUTHORIZATION_TIMEOUT,
            cancelled,
        )?;
        progress(AuthorizationProgress::CodeReceived);
        let config = exchange_code(&CodeExchange {
            token_endpoint: &self.profile.token_endpoint,
            client_id: &self.client_id,
            client_secret: self.client_secret.as_ref().map(SecretString::as_str),
            code: &code,
            redirect_uri: &self.redirect_uri,
            code_verifier: &self.pkce.verifier,
        })?;
        if cancelled.load(Ordering::Acquire) {
            return Err("OAuth authorization was cancelled; no credential was saved.".into());
        }
        progress(AuthorizationProgress::ConfigurationExchanged);
        Ok(config)
    }

    /// CLI authorization explicitly stores the issued refresh configuration;
    /// the GUI uses `complete` and delays storage until account validation.
    pub(crate) fn complete_and_store(
        self,
        keyring_id: &str,
        cancelled: &AtomicBool,
        progress: impl FnMut(AuthorizationProgress),
    ) -> Result<(), String> {
        validate_keyring_id(keyring_id)?;
        let config = self.complete(cancelled, progress)?;
        if cancelled.load(Ordering::Acquire) {
            return Err("OAuth authorization was cancelled; no credential was saved.".into());
        }
        store_refresh_config(keyring_id, &config)
    }

    pub(crate) fn redirect_uri(&self) -> &str {
        &self.redirect_uri
    }
}

impl RedirectListener {
    pub(crate) fn bind(host: RedirectHost) -> Result<Self, String> {
        let ipv4 = TcpListener::bind(("127.0.0.1", 0))
            .map_err(|error| format!("could not open the loopback redirect listener: {error}"))?;
        let port = ipv4
            .local_addr()
            .map_err(|error| format!("could not read the redirect listener port: {error}"))?
            .port();
        let mut listeners = vec![ipv4];
        if host == RedirectHost::Localhost {
            // Best effort: a host without IPv6 loopback still serves 127.0.0.1.
            if let Ok(ipv6) = TcpListener::bind(("::1", port)) {
                listeners.push(ipv6);
            }
        }
        for listener in &listeners {
            listener
                .set_nonblocking(true)
                .map_err(|error| format!("could not configure the redirect listener: {error}"))?;
        }
        Ok(Self { listeners, port })
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// Wait for the provider's redirect and return the authorization code.
    #[cfg(test)]
    pub(crate) fn wait_for_code(
        &self,
        expected_state: &str,
        timeout: Duration,
    ) -> Result<Zeroizing<String>, String> {
        self.wait_for_code_inner(expected_state, timeout, None)
    }

    fn wait_for_code_cancellable(
        &self,
        expected_state: &str,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<Zeroizing<String>, String> {
        self.wait_for_code_inner(expected_state, timeout, Some(cancelled))
    }

    fn wait_for_code_inner(
        &self,
        expected_state: &str,
        timeout: Duration,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Zeroizing<String>, String> {
        let deadline = Instant::now() + timeout;
        let mut unrelated = 0_usize;
        let mut invalid_callbacks = 0_usize;
        loop {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err("OAuth authorization was cancelled; no token was stored".into());
            }
            // Checked on every pass, not only when the listener is idle: a
            // steady stream of connections must not extend the wait.
            if Instant::now() >= deadline {
                return Err(redirect_timeout_error(timeout, invalid_callbacks));
            }
            let mut accepted = None;
            for listener in &self.listeners {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepted = Some(stream);
                        break;
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                    Err(error) => {
                        return Err(format!("redirect listener failed: {error}"));
                    }
                }
            }
            let Some(mut stream) = accepted else {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            };
            match handle_redirect(&mut stream, expected_state, deadline) {
                RedirectOutcome::Code(code) => {
                    respond(
                        &mut stream,
                        "200 OK",
                        "MailSwiftSync received the authorization. You can close this window.",
                    );
                    return Ok(code);
                }
                RedirectOutcome::ProviderRejected(error) => {
                    respond(
                        &mut stream,
                        "400 Bad Request",
                        "MailSwiftSync did not accept this authorization. Return to the terminal for details.",
                    );
                    return Err(error);
                }
                RedirectOutcome::InvalidCallback(_error) => {
                    respond(
                        &mut stream,
                        "400 Bad Request",
                        "MailSwiftSync rejected this callback. The authorization flow is still waiting for the provider.",
                    );
                    invalid_callbacks = invalid_callbacks.saturating_add(1);
                    if invalid_callbacks > MAX_INVALID_CALLBACKS {
                        return Err(format!(
                            "too many invalid callback requests ({invalid_callbacks}) reached the redirect listener; no token was stored. Start the authorization again"
                        ));
                    }
                }
                RedirectOutcome::Idle => {}
                RedirectOutcome::Unrelated => {
                    respond(&mut stream, "404 Not Found", "Not found.");
                    unrelated += 1;
                    if unrelated > MAX_UNRELATED_REQUESTS {
                        return Err(
                            "too many unrelated requests reached the redirect listener".into()
                        );
                    }
                }
            }
        }
    }
}

fn redirect_timeout_error(timeout: Duration, invalid_callbacks: usize) -> String {
    let ignored = if invalid_callbacks == 0 {
        String::new()
    } else {
        format!("; ignored {invalid_callbacks} invalid callback request(s)")
    };
    format!(
        "no authorization redirect arrived within {} seconds{ignored}",
        timeout.as_secs(),
    )
}

fn handle_redirect(
    stream: &mut TcpStream,
    expected_state: &str,
    flow_deadline: Instant,
) -> RedirectOutcome {
    let head = match read_request_head(stream, flow_deadline) {
        Ok(head) => head,
        Err(error) => return RedirectOutcome::InvalidCallback(error),
    };
    // A connection that closed or idled without sending anything (a browser
    // preconnect) is neither a callback nor an unrelated request.
    if head.is_empty() {
        return RedirectOutcome::Idle;
    }
    parse_redirect_request(&head, expected_state)
}

/// Read one request head. The read timeout bounds each read; this also
/// bounds the whole head, so a client trickling bytes cannot hold the
/// single-threaded listener past the flow deadline or its cancellation.
fn read_request_head(
    stream: &mut TcpStream,
    flow_deadline: Instant,
) -> Result<Zeroizing<String>, String> {
    let deadline = flow_deadline.min(Instant::now() + REDIRECT_READ_TIMEOUT);
    stream
        .set_nonblocking(false)
        .map_err(|error| format!("could not read the authorization redirect: {error}"))?;
    let mut head = Zeroizing::new(Vec::new());
    let mut buffer = [0_u8; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if head.is_empty() {
                break;
            }
            return Err("the authorization redirect request was not completed in time".into());
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|error| format!("could not read the authorization redirect: {error}"))?;
        let count = match stream.read(&mut buffer) {
            Ok(count) => count,
            // Browsers open speculative preconnect sockets that may never
            // send a request. An idle connection is not a failed redirect.
            Err(error)
                if head.is_empty()
                    && matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                break;
            }
            Err(error) => {
                return Err(format!(
                    "could not read the authorization redirect: {error}"
                ));
            }
        };
        if count == 0 {
            break;
        }
        head.extend_from_slice(&buffer[..count]);
        if head.len() > MAX_REDIRECT_REQUEST_BYTES {
            return Err("the authorization redirect request is too large".into());
        }
    }
    String::from_utf8(head.to_vec())
        .map(Zeroizing::new)
        .map_err(|_| "the authorization redirect request is not valid UTF-8".into())
}

fn respond(stream: &mut TcpStream, status: &str, message: &str) {
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>MailSwiftSync</title><p>{message}</p>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.flush();
}

pub(crate) struct CodeExchange<'a> {
    pub(crate) token_endpoint: &'a str,
    pub(crate) client_id: &'a str,
    pub(crate) client_secret: Option<&'a str>,
    pub(crate) code: &'a str,
    pub(crate) redirect_uri: &'a str,
    pub(crate) code_verifier: &'a str,
}

pub(crate) fn code_exchange_form<'a>(exchange: &'a CodeExchange<'a>) -> Vec<(&'a str, &'a str)> {
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", exchange.code),
        ("redirect_uri", exchange.redirect_uri),
        ("client_id", exchange.client_id),
        ("code_verifier", exchange.code_verifier),
    ];
    if let Some(secret) = exchange.client_secret.filter(|secret| !secret.is_empty()) {
        form.push(("client_secret", secret));
    }
    form
}

/// Exchange the authorization code and build the refresh configuration that
/// live launches consume. A response without a refresh token is refused:
/// storing only a short-lived access token would fail on the next launch.
pub(crate) fn exchange_code(exchange: &CodeExchange<'_>) -> Result<OAuthRefreshConfig, String> {
    let token = post_token_request(
        exchange.token_endpoint,
        &code_exchange_form(exchange),
        "mailswiftsync-oauth-authorize",
    )
    .map_err(String::from)?;
    refresh_config_from_token(exchange, token)
}

fn refresh_config_from_token(
    exchange: &CodeExchange<'_>,
    token: RefreshedToken,
) -> Result<OAuthRefreshConfig, String> {
    let refresh_token = token.refresh_token.ok_or(
        "the provider issued no refresh token; request offline access (Google) or the offline_access scope (Microsoft) and consent again",
    )?;
    Ok(OAuthRefreshConfig {
        token_endpoint: exchange.token_endpoint.to_owned(),
        client_id: exchange.client_id.to_owned(),
        client_secret: SecretString::from(exchange.client_secret.unwrap_or_default().to_owned()),
        refresh_token,
    })
}

/// Store the configuration under an OAuth refresh keyring ID and read it back,
/// so a keyring backend that silently discards writes is reported now rather
/// than at the next live launch.
pub(crate) fn store_refresh_config(
    keyring_id: &str,
    config: &OAuthRefreshConfig,
) -> Result<(), String> {
    crate::oauth_refresh::durable::with_oauth_refresh_lock(keyring_id, || {
        store_refresh_config_locked(keyring_id, config)
    })
}

/// Store and verify an OAuth configuration when the caller already holds the
/// credential's refresh lock across a larger lifecycle transition.
pub(crate) fn store_refresh_config_locked(
    keyring_id: &str,
    config: &OAuthRefreshConfig,
) -> Result<(), String> {
    let entry = keyring::Entry::new(crate::Form::OAUTH_REFRESH_KEYRING_SERVICE, keyring_id)
        .map_err(|error| format!("Could not open OS keyring entry `{keyring_id}`: {error}"))?;
    entry
        .set_password(&crate::oauth_refresh::encode_refresh_config(config))
        .map_err(|error| format!("Could not store the OAuth refresh configuration: {error}"))?;
    let stored = Zeroizing::new(entry.get_password().map_err(|error| {
        format!("The OAuth refresh configuration could not be read back from the keyring: {error}")
    })?);
    verify_refresh_config_readback(config, &stored)
}

fn verify_refresh_config_readback(
    expected: &OAuthRefreshConfig,
    stored: &str,
) -> Result<(), String> {
    let decoded = crate::oauth_refresh::decode_refresh_config(stored)?;
    if decoded.token_endpoint != expected.token_endpoint
        || decoded.client_id != expected.client_id
        || decoded.client_secret.as_str() != expected.client_secret.as_str()
        || decoded.refresh_token.as_str() != expected.refresh_token.as_str()
    {
        return Err("The OS keyring returned a different OAuth refresh configuration".into());
    }
    Ok(())
}

/// Delete and reconcile a generated credential when the caller already holds
/// its refresh lock. The caller must have checked ownership and obtained the
/// operator's confirmation that other workspaces and backups do not use it.
pub(crate) fn delete_generated_oauth_refresh_credential_locked(
    keyring_id: &str,
) -> Result<(), String> {
    validate_keyring_id(keyring_id)?;
    if !is_generated_refresh_credential_id(keyring_id) {
        return Err("refusing to delete an operator-managed OAuth credential".into());
    }
    let data_directory = dirs_next::data_local_dir()
        .ok_or_else(|| "could not determine a private directory for OAuth cleanup".to_owned())?
        .join("mailswiftsync");
    let recovery_directory = data_directory.join("oauth-refresh-recovery");
    crate::credentials::ensure_private_directory(&recovery_directory)
        .map_err(|error| format!("could not secure OAuth recovery directory: {error}"))?;
    crate::oauth_refresh::durable::delete_generated_oauth_credential_locked_in(
        keyring_id,
        &recovery_directory,
        || {
            let entry = keyring::Entry::new(crate::Form::OAUTH_REFRESH_KEYRING_SERVICE, keyring_id)
                .map_err(|error| {
                    format!("Could not open OS keyring entry `{keyring_id}`: {error}")
                })?;
            match entry.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(error) => Err(format!(
                    "Could not remove the OAuth credential from the OS keyring: {error}"
                )),
            }
        },
    )?;
    crate::migration_plan::forget_oauth_identity(keyring_id);
    Ok(())
}

/// Verify that a fresh generated ID still names an OS keyring item. Profile
/// attachment uses this while holding the shared refresh lock, so it cannot
/// save an ID after a concurrent reviewed cleanup has deleted it.
pub(crate) fn generated_oauth_refresh_credential_exists(keyring_id: &str) -> Result<bool, String> {
    validate_keyring_id(keyring_id)?;
    if !is_generated_refresh_credential_id(keyring_id) {
        return Err("refusing to inspect an operator-managed OAuth credential".into());
    }
    let entry = keyring::Entry::new(crate::Form::OAUTH_REFRESH_KEYRING_SERVICE, keyring_id)
        .map_err(|error| format!("Could not open OS keyring entry `{keyring_id}`: {error}"))?;
    match entry.get_password() {
        Ok(secret) => {
            drop(zeroize::Zeroizing::new(secret));
            Ok(true)
        }
        Err(keyring::Error::NoEntry) => Ok(false),
        Err(error) => Err(format!(
            "Could not verify the OAuth credential in the OS keyring: {error}"
        )),
    }
}

pub(crate) fn validate_keyring_id(id: &str) -> Result<(), String> {
    if id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        return Err("the keyring ID must be 1-256 characters without control characters".into());
    }
    Ok(())
}

/// Only UUID-scoped IDs created by this authorization flow may enter the
/// cleanup ledger. This prevents a recovery record from deleting a manually
/// configured or previously attached keyring entry.
pub(crate) fn is_generated_refresh_credential_id(id: &str) -> bool {
    let Some(uuid_start) = id.len().checked_sub(36) else {
        return false;
    };
    if uuid_start == 0 || id.as_bytes().get(uuid_start - 1) != Some(&b'-') {
        return false;
    }
    let prefix = &id[..uuid_start - 1];
    (prefix.starts_with("mailswiftsync-source-")
        || prefix.starts_with("mailswiftsync-destination-"))
        && validate_keyring_id(id).is_ok()
        && Uuid::parse_str(&id[uuid_start..]).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn keyring_readback_requires_every_oauth_configuration_field_to_match() {
        let expected = OAuthRefreshConfig {
            token_endpoint: "https://oauth.example.test/token".into(),
            client_id: "client-a".into(),
            client_secret: SecretString::from("client-secret-a"),
            refresh_token: SecretString::from("refresh-token-a"),
        };
        let matching = crate::oauth_refresh::encode_refresh_config(&expected);
        assert!(verify_refresh_config_readback(&expected, &matching).is_ok());

        for changed in [
            OAuthRefreshConfig {
                token_endpoint: "https://other.example.test/token".into(),
                client_id: expected.client_id.clone(),
                client_secret: SecretString::from(expected.client_secret.as_str()),
                refresh_token: SecretString::from(expected.refresh_token.as_str()),
            },
            OAuthRefreshConfig {
                token_endpoint: expected.token_endpoint.clone(),
                client_id: "client-b".into(),
                client_secret: SecretString::from(expected.client_secret.as_str()),
                refresh_token: SecretString::from(expected.refresh_token.as_str()),
            },
            OAuthRefreshConfig {
                token_endpoint: expected.token_endpoint.clone(),
                client_id: expected.client_id.clone(),
                client_secret: SecretString::from("client-secret-b"),
                refresh_token: SecretString::from(expected.refresh_token.as_str()),
            },
            OAuthRefreshConfig {
                token_endpoint: expected.token_endpoint.clone(),
                client_id: expected.client_id.clone(),
                client_secret: SecretString::from(expected.client_secret.as_str()),
                refresh_token: SecretString::from("refresh-token-b"),
            },
        ] {
            let encoded = crate::oauth_refresh::encode_refresh_config(&changed);
            assert!(verify_refresh_config_readback(&expected, &encoded).is_err());
        }
    }

    fn google() -> ProviderProfile {
        provider_profile("google", ProviderOverrides::default()).unwrap()
    }

    #[test]
    fn pkce_challenge_matches_rfc_7636_appendix_b() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn generated_pkce_verifier_meets_rfc_length_and_alphabet() {
        let pkce = new_pkce().unwrap();
        assert!((43..=128).contains(&pkce.verifier.len()));
        assert!(
            pkce.verifier
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        );
        assert_eq!(pkce.challenge, pkce_challenge(&pkce.verifier));
        assert_ne!(new_state().unwrap().as_str(), new_state().unwrap().as_str());
    }

    #[test]
    fn provider_presets_and_overrides_are_validated() {
        let google = google();
        assert_eq!(google.scope, "https://mail.google.com/");
        assert!(
            google
                .extra_parameters
                .contains(&("access_type", "offline"))
        );
        assert_eq!(google.redirect_host, RedirectHost::Ipv4Loopback);

        let microsoft = provider_profile(
            "microsoft",
            ProviderOverrides {
                tenant: Some("contoso.onmicrosoft.com".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            microsoft.token_endpoint,
            "https://login.microsoftonline.com/contoso.onmicrosoft.com/oauth2/v2.0/token"
        );
        assert!(microsoft.scope.contains("offline_access"));
        assert_eq!(microsoft.redirect_host, RedirectHost::Localhost);

        assert!(provider_profile("microsoft", ProviderOverrides::default()).is_err());
        for tenant in ["", "a/b", "x?y=1", "tenant id"] {
            let result = provider_profile(
                "microsoft",
                ProviderOverrides {
                    tenant: Some(tenant.into()),
                    ..Default::default()
                },
            );
            assert!(result.is_err(), "{tenant}");
        }
        assert!(provider_profile("custom", ProviderOverrides::default()).is_err());
        assert!(
            provider_profile(
                "custom",
                ProviderOverrides {
                    authorize_endpoint: Some("http://idp.example/authorize".into()),
                    token_endpoint: Some("https://idp.example/token".into()),
                    scope: Some("imap".into()),
                    ..Default::default()
                },
            )
            .is_err(),
            "plain-HTTP endpoints are refused"
        );
        assert!(provider_profile("yahoo", ProviderOverrides::default()).is_err());
    }

    #[test]
    fn pending_google_authorization_prepares_a_loopback_pkce_url() {
        let (authorization, url) = PendingAuthorization::begin(
            "google",
            ProviderOverrides::default(),
            "desktop-client.apps.googleusercontent.com",
            None,
            Some("operator@example.test"),
        )
        .unwrap();
        let url = reqwest::Url::parse(&url).unwrap();
        let parameters = url
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(parameters.get("response_type").unwrap(), "code");
        assert_eq!(parameters.get("code_challenge_method").unwrap(), "S256");
        assert_eq!(parameters.get("scope").unwrap(), "https://mail.google.com/");
        assert_eq!(
            parameters.get("login_hint").unwrap(),
            "operator@example.test"
        );
        assert!(parameters.contains_key("state"));
        assert!(parameters.contains_key("code_challenge"));
        assert!(authorization.redirect_uri.starts_with("http://127.0.0.1:"));
    }

    #[test]
    fn pending_microsoft_authorization_binds_tenant_to_consent_endpoint() {
        let overrides = ProviderOverrides {
            tenant: Some("example.onmicrosoft.com".into()),
            ..ProviderOverrides::default()
        };
        let (authorization, url) =
            PendingAuthorization::begin("microsoft", overrides, "registered-client", None, None)
                .unwrap();
        assert!(url.starts_with(
            "https://login.microsoftonline.com/example.onmicrosoft.com/oauth2/v2.0/authorize?"
        ));
        assert!(authorization.redirect_uri.starts_with("http://localhost:"));
    }

    #[test]
    fn cancellable_browser_wait_returns_without_waiting_for_timeout() {
        let listener = RedirectListener::bind(RedirectHost::Ipv4Loopback).unwrap();
        let cancelled = AtomicBool::new(true);
        let result =
            listener.wait_for_code_cancellable("state", Duration::from_secs(30), &cancelled);
        assert_eq!(
            result.unwrap_err(),
            "OAuth authorization was cancelled; no token was stored"
        );
    }

    #[test]
    fn authorization_url_carries_pkce_state_and_provider_parameters() {
        let profile = google();
        let url = authorization_url(&AuthorizationRequest {
            profile: &profile,
            client_id: "client id",
            redirect_uri: "http://127.0.0.1:4242/",
            state: "state-value",
            code_challenge: "challenge",
            login_hint: Some("user@example.com"),
        })
        .unwrap();
        let parsed = reqwest::Url::parse(&url).unwrap();
        let query = parsed
            .query_pairs()
            .into_owned()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(parsed.host_str(), Some("accounts.google.com"));
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["client_id"], "client id");
        assert_eq!(query["redirect_uri"], "http://127.0.0.1:4242/");
        assert_eq!(query["scope"], "https://mail.google.com/");
        assert_eq!(query["state"], "state-value");
        assert_eq!(query["code_challenge"], "challenge");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["access_type"], "offline");
        assert_eq!(query["login_hint"], "user@example.com");
    }

    fn redirect_with(request: &'static [u8], state: &str) -> Result<Zeroizing<String>, String> {
        let listener = RedirectListener::bind(RedirectHost::Ipv4Loopback).unwrap();
        let port = listener.port();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.write_all(request).unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            response
        });
        let result = listener.wait_for_code(state, Duration::from_secs(5));
        client.join().unwrap();
        result
    }

    #[test]
    fn redirect_with_matching_state_yields_the_code() {
        let code = redirect_with(
            b"GET /?state=expected&code=4%2F0Abc HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "expected",
        )
        .unwrap();
        assert_eq!(code.as_str(), "4/0Abc");
    }

    #[test]
    fn redirect_with_wrong_or_missing_state_is_refused() {
        for request in [
            "GET /?state=forged&code=abc HTTP/1.1\r\n\r\n",
            "GET /?code=abc HTTP/1.1\r\n\r\n",
        ] {
            assert!(matches!(
                parse_redirect_request(request, "expected"),
                RedirectOutcome::InvalidCallback(_)
            ));
        }
    }

    #[test]
    fn provider_error_is_reported_only_with_a_valid_state() {
        let error = redirect_with(
            b"GET /?state=expected&error=access_denied&error_description=User%20declined HTTP/1.1\r\n\r\n",
            "expected",
        )
        .unwrap_err();
        assert!(
            error.contains("access_denied") && error.contains("User declined"),
            "{error}"
        );
    }

    #[test]
    fn repeated_parameters_are_refused() {
        let outcome = parse_redirect_request(
            "GET /?state=expected&code=a&code=b HTTP/1.1\r\n\r\n",
            "expected",
        );
        assert!(
            matches!(outcome, RedirectOutcome::InvalidCallback(error) if error.contains("repeated"))
        );
    }

    #[test]
    fn forged_wrong_state_callback_is_rejected_then_legitimate_callback_succeeds() {
        let listener = RedirectListener::bind(RedirectHost::Ipv4Loopback).unwrap();
        let port = listener.port();
        let client = thread::spawn(move || {
            let send = |request: &[u8]| {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
                stream.write_all(request).unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).unwrap();
                response
            };
            let forged = send(b"GET /?state=wrong&code=forged HTTP/1.1\r\n\r\n");
            let legitimate = send(b"GET /?state=expected&code=real-code HTTP/1.1\r\n\r\n");
            (forged, legitimate)
        });

        let code = listener
            .wait_for_code("expected", Duration::from_secs(5))
            .unwrap();
        let (forged_response, legitimate_response) = client.join().unwrap();
        assert!(forged_response.starts_with("HTTP/1.1 400 Bad Request"));
        assert!(legitimate_response.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(code.as_str(), "real-code");
    }

    #[test]
    fn unrelated_requests_are_answered_and_skipped() {
        let listener = RedirectListener::bind(RedirectHost::Ipv4Loopback).unwrap();
        let port = listener.port();
        let client = thread::spawn(move || {
            for request in [
                &b"GET /favicon.ico HTTP/1.1\r\n\r\n"[..],
                &b"GET /?state=expected&code=good HTTP/1.1\r\n\r\n"[..],
            ] {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
                stream.write_all(request).unwrap();
                let mut response = String::new();
                let _ = stream.read_to_string(&mut response);
            }
        });
        let code = listener
            .wait_for_code("expected", Duration::from_secs(5))
            .unwrap();
        client.join().unwrap();
        assert_eq!(code.as_str(), "good");
    }

    #[test]
    fn idle_preconnect_does_not_abort_the_flow() {
        let listener = RedirectListener::bind(RedirectHost::Ipv4Loopback).unwrap();
        let port = listener.port();
        let client = thread::spawn(move || {
            // A preconnect that closes without sending a request.
            drop(TcpStream::connect(("127.0.0.1", port)).unwrap());
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream
                .write_all(b"GET /?state=expected&code=good HTTP/1.1\r\n\r\n")
                .unwrap();
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
        });
        let code = listener
            .wait_for_code("expected", Duration::from_secs(5))
            .unwrap();
        client.join().unwrap();
        assert_eq!(code.as_str(), "good");
    }

    #[test]
    fn a_flood_of_invalid_callbacks_ends_the_flow_without_a_token() {
        let listener = RedirectListener::bind(RedirectHost::Ipv4Loopback).unwrap();
        let port = listener.port();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let client_stop = std::sync::Arc::clone(&stop);
        let client = thread::spawn(move || {
            while !client_stop.load(Ordering::Relaxed) {
                let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
                    break;
                };
                // Once the listener stops accepting, the kernel can still
                // complete handshakes into its backlog; never wait forever
                // for a reply that will not come.
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let _ = stream.write_all(b"GET /?state=wrong&code=forged HTTP/1.1\r\n\r\n");
                let mut response = String::new();
                let _ = stream.read_to_string(&mut response);
            }
        });
        let started = Instant::now();
        let error = listener
            .wait_for_code("expected", Duration::from_secs(30))
            .unwrap_err();
        stop.store(true, Ordering::Relaxed);
        drop(listener);
        client.join().unwrap();
        assert!(error.contains("too many invalid callback"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn continuous_connections_do_not_extend_the_wait_past_its_deadline() {
        let listener = RedirectListener::bind(RedirectHost::Ipv4Loopback).unwrap();
        let port = listener.port();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let client_stop = std::sync::Arc::clone(&stop);
        // Preconnects that close at once are not counted against any
        // budget, so only the deadline can end this wait.
        let client = thread::spawn(move || {
            while !client_stop.load(Ordering::Relaxed) {
                if TcpStream::connect(("127.0.0.1", port)).is_err() {
                    break;
                }
            }
        });
        let started = Instant::now();
        let error = listener
            .wait_for_code("expected", Duration::from_millis(500))
            .unwrap_err();
        stop.store(true, Ordering::Relaxed);
        drop(listener);
        client.join().unwrap();
        assert!(error.contains("no authorization redirect"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_trickled_request_head_cannot_hold_the_listener_past_the_deadline() {
        let listener = RedirectListener::bind(RedirectHost::Ipv4Loopback).unwrap();
        let port = listener.port();
        let client = thread::spawn(move || {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            // One byte at a time, each well inside the per-read timeout.
            for byte in b"GET /?state=expected&code=slow".iter().cycle().take(40) {
                if stream.write_all(&[*byte]).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let started = Instant::now();
        let error = listener
            .wait_for_code("expected", Duration::from_secs(1))
            .unwrap_err();
        assert!(error.contains("no authorization redirect"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(3));
        client.join().unwrap();
    }

    #[test]
    fn redirect_wait_times_out() {
        let listener = RedirectListener::bind(RedirectHost::Ipv4Loopback).unwrap();
        let error = listener
            .wait_for_code("expected", Duration::from_millis(200))
            .unwrap_err();
        assert!(error.contains("no authorization redirect"), "{error}");
    }

    #[test]
    fn code_exchange_sends_verifier_and_optional_secret() {
        let exchange = CodeExchange {
            token_endpoint: "https://oauth2.googleapis.com/token",
            client_id: "client",
            client_secret: Some("secret"),
            code: "code",
            redirect_uri: "http://127.0.0.1:4242/",
            code_verifier: "verifier",
        };
        let form = code_exchange_form(&exchange);
        assert!(form.contains(&("grant_type", "authorization_code")));
        assert!(form.contains(&("code_verifier", "verifier")));
        assert!(form.contains(&("redirect_uri", "http://127.0.0.1:4242/")));
        assert!(form.contains(&("client_secret", "secret")));
        let public = CodeExchange {
            client_secret: None,
            ..exchange
        };
        assert!(
            !code_exchange_form(&public)
                .iter()
                .any(|(name, _)| *name == "client_secret")
        );
    }

    #[test]
    fn token_without_refresh_token_is_refused() {
        let exchange = CodeExchange {
            token_endpoint: "https://oauth2.googleapis.com/token",
            client_id: "client",
            client_secret: None,
            code: "code",
            redirect_uri: "http://127.0.0.1:4242/",
            code_verifier: "verifier",
        };
        let token = RefreshedToken {
            access_token: SecretString::from("access".to_owned()),
            refresh_token: None,
            expires_in: Some(3600),
        };
        let error = refresh_config_from_token(&exchange, token).unwrap_err();
        assert!(error.contains("no refresh token"), "{error}");

        let token = RefreshedToken {
            access_token: SecretString::from("access".to_owned()),
            refresh_token: Some(SecretString::from("refresh".to_owned())),
            expires_in: None,
        };
        let config = refresh_config_from_token(&exchange, token).unwrap();
        assert_eq!(config.refresh_token.as_str(), "refresh");
        assert_eq!(config.token_endpoint, "https://oauth2.googleapis.com/token");
    }

    #[test]
    fn provider_overrides_apply_and_are_validated() {
        let overridden = provider_profile(
            "google",
            ProviderOverrides {
                authorize_endpoint: Some("https://accounts.google.com/o/oauth2/auth".into()),
                token_endpoint: Some("https://oauth2.googleapis.com/token2".into()),
                scope: Some("imap offline".into()),
                redirect_host: Some(RedirectHost::Localhost),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            overridden.authorize_endpoint,
            "https://accounts.google.com/o/oauth2/auth"
        );
        assert_eq!(
            overridden.token_endpoint,
            "https://oauth2.googleapis.com/token2"
        );
        assert_eq!(overridden.scope, "imap offline");
        assert_eq!(overridden.redirect_host, RedirectHost::Localhost);

        for provider in ["google", "custom"] {
            let error = provider_profile(
                provider,
                ProviderOverrides {
                    tenant: Some("contoso".into()),
                    ..Default::default()
                },
            )
            .unwrap_err();
            assert!(error.contains("--tenant"), "{provider}: {error}");
        }
        let custom = |authorize: Option<&str>, token: Option<&str>, scope: Option<&str>| {
            provider_profile(
                "custom",
                ProviderOverrides {
                    authorize_endpoint: authorize.map(str::to_owned),
                    token_endpoint: token.map(str::to_owned),
                    scope: scope.map(str::to_owned),
                    ..Default::default()
                },
            )
        };
        let https = Some("https://accounts.google.com/oauth");
        assert!(
            custom(None, https, Some("imap"))
                .unwrap_err()
                .contains("--authorize-url")
        );
        assert!(
            custom(https, None, Some("imap"))
                .unwrap_err()
                .contains("--token-url")
        );
        assert!(custom(https, https, None).unwrap_err().contains("--scope"));
        assert!(
            custom(Some("not a url"), https, Some("imap"))
                .unwrap_err()
                .contains("invalid")
        );
        assert!(
            custom(
                Some("https://user:pw@accounts.google.com/a"),
                https,
                Some("imap")
            )
            .unwrap_err()
            .contains("user information")
        );
        for scope in [" ", "imap\nadmin"] {
            assert!(
                custom(https, https, Some(scope))
                    .unwrap_err()
                    .contains("scope"),
                "{scope:?}"
            );
        }
        assert!(custom(https, https, Some("imap")).is_ok());
    }

    #[test]
    fn authorization_refuses_unsafe_client_id_and_login_hint() {
        for client_id in ["", "  ", "client\nid"] {
            let error = PendingAuthorization::begin(
                "google",
                ProviderOverrides::default(),
                client_id,
                None,
                None,
            )
            .err()
            .unwrap();
            assert!(error.contains("client ID"), "{client_id:?}: {error}");
        }
        let error = PendingAuthorization::begin(
            "google",
            ProviderOverrides::default(),
            "client",
            None,
            Some("user@example.test\r\nX: y"),
        )
        .err()
        .unwrap();
        assert!(error.contains("login hint"), "{error}");
    }

    #[test]
    fn completion_validates_the_keyring_id_and_honours_cancellation() {
        let begin = || {
            PendingAuthorization::begin(
                "google",
                ProviderOverrides::default(),
                "client",
                None,
                None,
            )
            .unwrap()
            .0
        };
        let mut reported = Vec::new();
        let error = validate_keyring_id("").unwrap_err();
        assert!(error.contains("keyring ID"), "{error}");
        let pending = begin();
        assert!(pending.redirect_uri().starts_with("http://127.0.0.1:"));
        let error = pending
            .complete(&AtomicBool::new(true), |step| reported.push(step))
            .unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
        assert!(reported.is_empty(), "no progress before a code arrives");
    }

    #[test]
    fn oversized_or_non_utf8_redirects_are_invalid_callbacks() {
        // An invalid callback keeps the listener waiting, so the wait ends
        // at its timeout and reports the ignored request.
        let wait = |request: Vec<u8>| {
            let listener = RedirectListener::bind(RedirectHost::Ipv4Loopback).unwrap();
            let port = listener.port();
            let client = thread::spawn(move || {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
                let _ = stream.write_all(&request);
                let mut response = String::new();
                let _ = stream.read_to_string(&mut response);
                response
            });
            let result = listener.wait_for_code("expected", Duration::from_secs(1));
            (result, client.join().unwrap())
        };
        let mut oversized = b"GET /?state=expected&code=".to_vec();
        oversized.extend(std::iter::repeat_n(b'a', MAX_REDIRECT_REQUEST_BYTES + 1));
        let mut non_utf8 = b"GET /?state=expected&code=\xff HTTP/1.1".to_vec();
        non_utf8.extend_from_slice(b"\r\n\r\n");
        for request in [oversized, non_utf8] {
            let (result, response) = wait(request);
            let error = result.unwrap_err();
            assert!(error.contains("ignored 1 invalid callback"), "{error}");
            assert!(
                response.starts_with("HTTP/1.1 400 Bad Request"),
                "{response}"
            );
        }
    }
}
