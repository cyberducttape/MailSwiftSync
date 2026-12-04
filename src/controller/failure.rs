//! Failure taxonomy and retry policy for migration controller outcomes.

use crate::core;
use std::time::Duration;

/// The exponential part of a retry delay stops growing here. A longer
/// server-requested delay is still honoured.
const RETRY_CEILING_MILLIS: u64 = 120_000;

/// A uniform draw from `low..=high` milliseconds. If the OS random source
/// fails, the longest delay is used, so a fault slows retries down rather
/// than synchronising them.
fn uniform_millis(low: u64, high: u64) -> u64 {
    use ring::rand::SecureRandom;
    if high <= low {
        return low;
    }
    let mut bytes = [0_u8; 8];
    if ring::rand::SystemRandom::new().fill(&mut bytes).is_err() {
        return high;
    }
    // The modulo bias is below 2^-40 for spans up to a few minutes.
    low + u64::from_le_bytes(bytes) % (high - low + 1)
}

/// External success may advance the durable lifecycle only after the
/// terminal result has been committed and no durability fault remains.
pub(crate) fn terminal_phase_advance_allowed(
    external_succeeded: bool,
    terminal_write_ok: bool,
    durability_error: bool,
) -> bool {
    external_succeeded && terminal_write_ok && !durability_error
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FailureClass {
    Cancellation,
    Authentication,
    Quota,
    Capacity,
    Transport,
    Configuration,
    Message,
    Verification,
    Unknown,
}

/// Stable, provider-neutral identifiers persisted with controller failures.
/// These are an automation contract; diagnostics remain separate and may
/// change as providers revise their response text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FailureCode {
    ClassifiedCancellation,
    ClassifiedAuthentication,
    ClassifiedQuota,
    ClassifiedCapacity,
    ClassifiedTransport,
    ClassifiedConfiguration,
    ClassifiedMessage,
    ClassifiedVerification,
    ClassifiedUnknown,
    ImapTimeout,
    ImapConnection,
    ImapCancelled,
    ImapTls,
    ImapCertificate,
    ImapConfiguration,
    ImapProtocol,
    ImapVerificationLimit,
    ImapQuota,
    ImapStorage,
    OAuthAuthentication,
    OAuthCapacity,
    OAuthTransport,
    OAuthConfiguration,
    OAuthProvider,
    OAuthInvalidResponse,
    OAuthUnclassified,
}

impl FailureCode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ClassifiedCancellation => "classified.cancellation",
            Self::ClassifiedAuthentication => "classified.authentication",
            Self::ClassifiedQuota => "classified.quota",
            Self::ClassifiedCapacity => "classified.capacity",
            Self::ClassifiedTransport => "classified.transport",
            Self::ClassifiedConfiguration => "classified.configuration",
            Self::ClassifiedMessage => "classified.message",
            Self::ClassifiedVerification => "classified.verification",
            Self::ClassifiedUnknown => "classified.unknown",
            Self::ImapTimeout => "imap.timeout",
            Self::ImapConnection => "imap.connection",
            Self::ImapCancelled => "imap.cancelled",
            Self::ImapTls => "imap.tls",
            Self::ImapCertificate => "imap.certificate",
            Self::ImapConfiguration => "imap.configuration",
            Self::ImapProtocol => "imap.protocol",
            Self::ImapVerificationLimit => "imap.verification_limit",
            Self::ImapQuota => "imap.quota",
            Self::ImapStorage => "local.sqlite_storage",
            Self::OAuthAuthentication => "oauth.authentication",
            Self::OAuthCapacity => "oauth.capacity",
            Self::OAuthTransport => "oauth.transport",
            Self::OAuthConfiguration => "oauth.configuration",
            Self::OAuthProvider => "oauth.provider",
            Self::OAuthInvalidResponse => "oauth.invalid_response",
            Self::OAuthUnclassified => "oauth.unclassified",
        }
    }

    fn classified(class: FailureClass) -> Self {
        match class {
            FailureClass::Cancellation => Self::ClassifiedCancellation,
            FailureClass::Authentication => Self::ClassifiedAuthentication,
            FailureClass::Quota => Self::ClassifiedQuota,
            FailureClass::Capacity => Self::ClassifiedCapacity,
            FailureClass::Transport => Self::ClassifiedTransport,
            FailureClass::Configuration => Self::ClassifiedConfiguration,
            FailureClass::Message => Self::ClassifiedMessage,
            FailureClass::Verification => Self::ClassifiedVerification,
            FailureClass::Unknown => Self::ClassifiedUnknown,
        }
    }
}

impl FailureClass {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Cancellation => "cancelled",
            Self::Authentication => "authentication",
            Self::Quota => "quota",
            Self::Capacity => "capacity",
            Self::Transport => "transport",
            Self::Configuration => "configuration",
            Self::Message => "message",
            Self::Verification => "verification",
            Self::Unknown => "unknown",
        }
    }

    pub(crate) fn attention_reason(self) -> core::AttentionReason {
        match self {
            Self::Cancellation => core::AttentionReason::Interrupted,
            Self::Authentication => core::AttentionReason::AuthenticationFailed,
            Self::Quota => core::AttentionReason::CapacityLimited,
            Self::Capacity => core::AttentionReason::CapacityLimited,
            Self::Transport => core::AttentionReason::TransportFailed,
            Self::Configuration => core::AttentionReason::ConfigurationInvalid,
            Self::Message => core::AttentionReason::MessageRejected,
            Self::Verification => core::AttentionReason::VerificationIncomplete,
            Self::Unknown => core::AttentionReason::Unknown,
        }
    }

    pub(crate) fn parse_label(label: &str) -> Option<Self> {
        Some(match label {
            "cancelled" => Self::Cancellation,
            "authentication" => Self::Authentication,
            "quota" => Self::Quota,
            "capacity" => Self::Capacity,
            "transport" => Self::Transport,
            "configuration" => Self::Configuration,
            "message" => Self::Message,
            "verification" => Self::Verification,
            "unknown" => Self::Unknown,
            _ => return None,
        })
    }
}

/// Typed controller error used after the untrusted diagnostic edge has been
/// classified. Raw provider/engine text is retained only as bounded context;
/// retry, lifecycle, telemetry, and durable attention policy consume this
/// enum instead of reparsing prose.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MigrationError {
    Cancellation {
        detail: String,
    },
    Authentication {
        detail: String,
    },
    Quota {
        detail: String,
    },
    Capacity {
        detail: String,
        retry_after: Option<Duration>,
    },
    Transport {
        detail: String,
    },
    Configuration {
        detail: String,
    },
    Message {
        detail: String,
    },
    Verification {
        detail: String,
    },
    Unknown {
        detail: String,
    },
}

impl MigrationError {
    pub(crate) fn class(&self) -> FailureClass {
        match self {
            Self::Cancellation { .. } => FailureClass::Cancellation,
            Self::Authentication { .. } => FailureClass::Authentication,
            Self::Quota { .. } => FailureClass::Quota,
            Self::Capacity { .. } => FailureClass::Capacity,
            Self::Transport { .. } => FailureClass::Transport,
            Self::Configuration { .. } => FailureClass::Configuration,
            Self::Message { .. } => FailureClass::Message,
            Self::Verification { .. } => FailureClass::Verification,
            Self::Unknown { .. } => FailureClass::Unknown,
        }
    }

    #[cfg(test)]
    pub(crate) fn detail(&self) -> &str {
        match self {
            Self::Cancellation { detail }
            | Self::Authentication { detail }
            | Self::Quota { detail }
            | Self::Capacity { detail, .. }
            | Self::Transport { detail }
            | Self::Configuration { detail }
            | Self::Message { detail }
            | Self::Verification { detail }
            | Self::Unknown { detail } => detail,
        }
    }

    pub(crate) fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Capacity { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

fn controller_failure_class(error: &str) -> Option<FailureClass> {
    error
        .strip_prefix("[attention_reason=")
        .and_then(|value| value.split_once("] [class="))
        .and_then(|(_, value)| value.split_once(']'))
        .and_then(|(label, _)| FailureClass::parse_label(label))
}

fn classify_failure_text(provider: &str, error: &str) -> FailureClass {
    // Controller-generated failures carry a stable machine-readable class.
    // Prefer it over the diagnostic prose: retry and terminal-state policy
    // must not change because an engine happened to mention another keyword.
    if let Some(class) = controller_failure_class(error) {
        return class;
    }
    // Filesystem permission errors during private temporary-file cleanup are
    // local operational failures, not provider authentication failures. Keep
    // them out of endpoint-specific classification and automatic retries.
    if error
        .to_ascii_lowercase()
        .contains("could not remove sensitive temporary files")
    {
        return FailureClass::Unknown;
    }
    // A verifier safety limit is tagged at its source. It is verification
    // incompleteness, never a transport or capacity failure to retry.
    if core::VerificationLimit::from_detail(error).is_some() {
        return FailureClass::Verification;
    }

    // Runner diagnostics append a presentation-only tail after this marker.
    // It can contain arbitrary mailbox/server prose and must never influence
    // retry, cooldown, or terminal-state policy.
    let error = control_error_text(error);

    // Keep the controller taxonomy as the durable contract, but delegate
    // provider/IMAP signal recognition to the provider-intelligence module.
    // The caller supplies the execution-boundary provider identity selected
    // from the endpoint that emitted the failure. RFC IMAP signals remain
    // provider-neutral, while documented provider signatures are rejected
    // when they belong to a different provider. This keeps retry, cooldown,
    // and durable failure policy aligned with the endpoint that failed.
    let normalized_error = error.to_ascii_lowercase();
    // IMAP diagnostics often prefix a server response with a local operation
    // label such as "authentication failed". Preserve the signal from the
    // response itself when it clearly says the provider is busy.
    if normalized_error.contains("server busy") {
        return FailureClass::Capacity;
    }
    match crate::core::provider_intelligence::ProviderErrorClassifier::classify(provider, error) {
        crate::core::provider_intelligence::ProviderErrorType::AuthenticationExpired => {
            return FailureClass::Authentication;
        }
        crate::core::provider_intelligence::ProviderErrorType::TlsError
        | crate::core::provider_intelligence::ProviderErrorType::DnsError
        | crate::core::provider_intelligence::ProviderErrorType::TransportError => {
            return FailureClass::Transport;
        }
        crate::core::provider_intelligence::ProviderErrorType::ImapTaggedNo
        | crate::core::provider_intelligence::ProviderErrorType::ImapBad
        | crate::core::provider_intelligence::ProviderErrorType::EngineExit => {
            return FailureClass::Transport;
        }
        crate::core::provider_intelligence::ProviderErrorType::VerificationError => {
            return FailureClass::Verification;
        }
        crate::core::provider_intelligence::ProviderErrorType::RateLimited
        | crate::core::provider_intelligence::ProviderErrorType::ConnectionCapacity => {
            return FailureClass::Capacity;
        }
        crate::core::provider_intelligence::ProviderErrorType::MailboxQuotaExceeded
        | crate::core::provider_intelligence::ProviderErrorType::StorageQuotaExceeded => {
            return FailureClass::Quota;
        }
        crate::core::provider_intelligence::ProviderErrorType::Authentication => {
            return FailureClass::Authentication;
        }
        crate::core::provider_intelligence::ProviderErrorType::TemporaryProviderFailure => {
            // Preserve the controller's established retry contract: an IMAP
            // "server busy" response is capacity pressure and receives the
            // longer backoff, while other temporary provider failures remain
            // ordinary transport retries.
            if normalized_error.contains("server busy") {
                return FailureClass::Capacity;
            }
            return FailureClass::Transport;
        }
        crate::core::provider_intelligence::ProviderErrorType::Network => {
            return FailureClass::Transport;
        }
        crate::core::provider_intelligence::ProviderErrorType::PermanentProviderFailure => {}
    }

    let error = error.to_ascii_lowercase();
    if ["cancelled", "canceled", "operator cancellation"]
        .iter()
        .any(|marker| error.contains(marker))
    {
        FailureClass::Cancellation
    } else if [
        "rate limit",
        "rate-limit",
        "throttl",
        "too many connections",
        "too many requests",
        "server busy",
        "temporarily overloaded",
    ]
    .iter()
    .any(|marker| error.contains(marker))
    {
        FailureClass::Capacity
    } else if [
        "overquota",
        "over quota",
        "quota exceeded",
        "quota",
        "mailbox is full",
        "insufficient storage",
    ]
    .iter()
    .any(|marker| error.contains(marker))
    {
        FailureClass::Quota
    } else if [
        "message too large",
        "too large",
        "append failed",
        "invalid message",
        "message rejected",
        "msg rejected",
    ]
    .iter()
    .any(|marker| error.contains(marker))
    {
        FailureClass::Message
    } else if [
        "verification",
        "evidence incomplete",
        "evidence unavailable",
    ]
    .iter()
    .any(|marker| error.contains(marker))
    {
        FailureClass::Verification
    } else if [
        "the server's certificate",
        "invalid peer certificate",
        "certificate verify failed",
        "certificate validation",
        "certificate expired",
        "certificate sha-256 pin mismatch",
        "unknown issuer",
        "not valid for name",
    ]
    .iter()
    .any(|marker| error.contains(marker))
    {
        FailureClass::Configuration
    } else if [
        "timed out",
        "timeout",
        "operation would block",
        "connection reset",
        "connection refused",
        "connection closed",
        "peer closed connection",
        "connection aborted",
        "network is unreachable",
        "host is unreachable",
        "broken pipe",
        "unexpected eof",
        "failed to lookup address",
        "name or service not known",
        "nodename nor servname provided",
        "temporary failure in name resolution",
        "no address found",
        "tls handshake eof",
        "handshake timed out",
        "list response exceeded the 60-second processing limit",
        "temporarily unavailable",
        "try again",
        "throttl",
        "rate limit",
    ]
    .iter()
    .any(|marker| error.contains(marker))
    {
        FailureClass::Transport
    } else if [
        "authentication",
        "auth failed",
        "authentification",
        "invalid credentials",
        "login denied",
        "login failed",
        "authenticationfailed",
        "permission denied",
        "not authorized",
        "authorization failed",
        "access denied",
    ]
    .iter()
    .any(|marker| error.contains(marker))
    {
        FailureClass::Authentication
    } else if [
        "invalid option",
        "unknown option",
        "could not start",
        "not found",
        "no such file",
        "configuration",
        "invalid endpoint",
        "missing",
    ]
    .iter()
    .any(|marker| error.contains(marker))
    {
        FailureClass::Configuration
    } else {
        FailureClass::Unknown
    }
}

pub(crate) fn classify_error_for_provider(provider: &str, error: &str) -> MigrationError {
    let detail = control_error_text(error).to_owned();
    let class = classify_failure_text(provider, error);
    let retry_after =
        crate::core::provider_intelligence::provider_signal_for_provider(provider, &detail)
            .and_then(|signal| signal.retry_after);
    migration_error(class, detail, retry_after)
}

fn migration_error(
    class: FailureClass,
    detail: String,
    retry_after: Option<Duration>,
) -> MigrationError {
    match class {
        FailureClass::Cancellation => MigrationError::Cancellation { detail },
        FailureClass::Authentication => MigrationError::Authentication { detail },
        FailureClass::Quota => MigrationError::Quota { detail },
        FailureClass::Capacity => MigrationError::Capacity {
            detail,
            retry_after,
        },
        FailureClass::Transport => MigrationError::Transport { detail },
        FailureClass::Configuration => MigrationError::Configuration { detail },
        FailureClass::Message => MigrationError::Message { detail },
        FailureClass::Verification => MigrationError::Verification { detail },
        FailureClass::Unknown => MigrationError::Unknown { detail },
    }
}

#[cfg(test)]
pub(crate) fn classify_error(error: &str) -> MigrationError {
    classify_error_for_provider("generic", error)
}

#[cfg(test)]
pub(crate) fn classify_failure(error: &str) -> FailureClass {
    classify_error(error).class()
}

#[cfg(test)]
pub(crate) fn classify_failure_for_provider(provider: &str, error: &str) -> FailureClass {
    classify_error_for_provider(provider, error).class()
}

fn attributed_provider<'a>(
    sides: &[crate::controller::rate_domains::Side],
    provider_of: impl Fn(crate::controller::rate_domains::Side) -> &'a str,
) -> &'a str {
    match sides {
        [side] => provider_of(*side),
        _ => crate::core::provider_intelligence::UNATTRIBUTED_PROVIDER,
    }
}

/// A failure classified once, at the execution boundary, against the
/// provider of the endpoint that emitted it. Retry eligibility, backoff,
/// rate-domain cooldowns, and the durable detail all read this value, so
/// they cannot disagree, and none of them re-derives the class from text
/// that was later prefixed, redacted, or bounded for presentation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClassifiedFailure {
    provider: String,
    sides: Vec<crate::controller::rate_domains::Side>,
    error: MigrationError,
    provider_error: crate::core::provider_intelligence::ProviderErrorType,
    signal: Option<crate::core::provider_intelligence::ProviderSignal>,
    controller_marked: bool,
    verification_limit: bool,
    code: FailureCode,
}

impl ClassifiedFailure {
    /// Classify `error` for a known provider, with no side attribution.
    #[cfg(test)]
    pub(crate) fn new(provider: &str, error: &str) -> Self {
        Self::classify(provider, Vec::new(), error)
    }

    /// Classify `error` for the endpoint(s) it names. A failure attributed to
    /// exactly one side uses that side's provider vocabulary; an ambiguous one
    /// uses none.
    pub(crate) fn attributed<'a>(
        error: &str,
        sides: Vec<crate::controller::rate_domains::Side>,
        provider_of: impl Fn(crate::controller::rate_domains::Side) -> &'a str,
    ) -> Self {
        let provider = attributed_provider(&sides, provider_of);
        Self::classify(provider, sides, error)
    }

    /// Classify a single run's failure, attributing it to the source or
    /// destination provider only when the diagnostic names one endpoint.
    pub(crate) fn for_endpoints(
        error: &str,
        source_provider: &str,
        destination_provider: &str,
    ) -> Self {
        use crate::controller::rate_domains::{Side, failure_sides};
        Self::attributed(error, failure_sides(error), |side| match side {
            Side::Source => source_provider,
            Side::Destination => destination_provider,
        })
    }

    /// Classify a typed IMAP client failure from one endpoint. The client
    /// already knows a timeout from a rejected certificate, so only a server
    /// reply (or a producer that does not type its failures yet) is
    /// classified from text, with that endpoint's provider vocabulary.
    pub(crate) fn imap(
        error: &crate::imap_probe::ImapError,
        side: crate::controller::rate_domains::Side,
        provider: &str,
    ) -> Self {
        use crate::core::provider_intelligence::ProviderErrorType as Provider;
        use crate::imap_probe::ImapErrorKind as Kind;
        let (class, provider_error, code) = match error.kind() {
            Kind::Server | Kind::Unclassified => {
                return Self::classify(provider, vec![side], error.detail());
            }
            Kind::Storage => {
                return Self {
                    provider: provider.to_owned(),
                    sides: vec![side],
                    error: migration_error(FailureClass::Unknown, error.detail().to_owned(), None),
                    provider_error: Provider::PermanentProviderFailure,
                    signal: None,
                    controller_marked: true,
                    verification_limit: false,
                    code: FailureCode::ImapStorage,
                };
            }
            Kind::Cancelled => (
                FailureClass::Cancellation,
                Provider::PermanentProviderFailure,
                FailureCode::ImapCancelled,
            ),
            // The provider type gives the documented transport backoff.
            Kind::Timeout => (
                FailureClass::Transport,
                Provider::Network,
                FailureCode::ImapTimeout,
            ),
            Kind::Connection => (
                FailureClass::Transport,
                Provider::Network,
                FailureCode::ImapConnection,
            ),
            // Negotiation failures repeat until the server or the plan
            // changes, so neither is retried.
            Kind::Tls => (
                FailureClass::Transport,
                Provider::TlsError,
                FailureCode::ImapTls,
            ),
            Kind::Protocol => (
                FailureClass::Transport,
                Provider::ImapBad,
                FailureCode::ImapProtocol,
            ),
            Kind::Certificate => (
                FailureClass::Configuration,
                Provider::PermanentProviderFailure,
                FailureCode::ImapCertificate,
            ),
            Kind::Configuration => (
                FailureClass::Configuration,
                Provider::PermanentProviderFailure,
                FailureCode::ImapConfiguration,
            ),
            Kind::Limit(_) => (
                FailureClass::Verification,
                Provider::VerificationError,
                FailureCode::ImapVerificationLimit,
            ),
            Kind::QuotaExhausted => (
                FailureClass::Quota,
                Provider::StorageQuotaExceeded,
                FailureCode::ImapQuota,
            ),
        };
        Self {
            provider: provider.to_owned(),
            sides: vec![side],
            error: migration_error(class, error.detail().to_owned(), None),
            provider_error,
            signal: None,
            controller_marked: false,
            verification_limit: matches!(error.kind(), Kind::Limit(_)),
            code,
        }
    }

    /// Preserve OAuth refresh classification and an HTTP Retry-After value
    /// when the token endpoint fails before a migration engine is launched.
    pub(crate) fn oauth_refresh(
        error: &crate::oauth_refresh::OAuthRefreshError,
        side: crate::imap_probe::MailSide,
        provider: &str,
    ) -> Self {
        use crate::core::provider_intelligence::ProviderErrorType as Provider;
        use crate::oauth_refresh::OAuthRefreshErrorKind as Kind;
        let detail = error.to_string();
        let (class, provider_error, code) = match error.kind {
            Kind::Authentication => (
                FailureClass::Authentication,
                Provider::Authentication,
                FailureCode::OAuthAuthentication,
            ),
            Kind::Capacity => (
                FailureClass::Capacity,
                Provider::RateLimited,
                FailureCode::OAuthCapacity,
            ),
            Kind::Transport => (
                FailureClass::Transport,
                Provider::Network,
                FailureCode::OAuthTransport,
            ),
            Kind::Provider if error.retry_after.is_some() => (
                FailureClass::Capacity,
                Provider::TemporaryProviderFailure,
                FailureCode::OAuthProvider,
            ),
            Kind::Provider => (
                FailureClass::Transport,
                Provider::TemporaryProviderFailure,
                FailureCode::OAuthProvider,
            ),
            Kind::Configuration => (
                FailureClass::Configuration,
                Provider::PermanentProviderFailure,
                FailureCode::OAuthConfiguration,
            ),
            Kind::InvalidResponse => (
                FailureClass::Configuration,
                Provider::PermanentProviderFailure,
                FailureCode::OAuthInvalidResponse,
            ),
            // This producer explicitly could not classify the failure (for
            // example, keyring persistence after token rotation). Keep it
            // unknown and terminal instead of reinterpreting its diagnostic
            // text as a provider response.
            Kind::Unclassified => {
                return Self {
                    provider: provider.to_owned(),
                    sides: vec![side],
                    error: migration_error(FailureClass::Unknown, detail, None),
                    provider_error: Provider::PermanentProviderFailure,
                    signal: None,
                    controller_marked: true,
                    verification_limit: false,
                    code: FailureCode::OAuthUnclassified,
                };
            }
        };
        Self {
            provider: provider.to_owned(),
            sides: vec![side],
            error: migration_error(class, detail, error.retry_after),
            provider_error,
            signal: None,
            controller_marked: true,
            verification_limit: false,
            code,
        }
    }

    fn classify(
        provider: &str,
        sides: Vec<crate::controller::rate_domains::Side>,
        error: &str,
    ) -> Self {
        let text = control_error_text(error);
        let controller_marked = controller_failure_class(error).is_some();
        let verification_limit = core::VerificationLimit::from_detail(error).is_some();
        let classified = classify_error_for_provider(provider, error);
        let code = FailureCode::classified(classified.class());
        Self {
            provider: provider.to_owned(),
            sides,
            error: classified,
            provider_error: crate::core::provider_intelligence::ProviderErrorClassifier::classify(
                provider, text,
            ),
            signal: crate::core::provider_intelligence::provider_signal_for_provider(
                provider, text,
            ),
            controller_marked,
            verification_limit,
            code,
        }
    }

    pub(crate) fn class(&self) -> FailureClass {
        self.error.class()
    }

    pub(crate) fn code(&self) -> FailureCode {
        self.code
    }

    /// Provider whose vocabulary classified this failure.
    #[cfg(test)]
    pub(crate) fn provider(&self) -> &str {
        &self.provider
    }

    pub(crate) fn sides(&self) -> &[crate::controller::rate_domains::Side] {
        &self.sides
    }

    /// The delay the server itself requested, when it stated one.
    pub(crate) fn retry_after(&self) -> Option<Duration> {
        self.error.retry_after()
    }

    /// The provider's documented backoff for this kind of failure.
    pub(crate) fn suggested_delay(&self) -> Option<Duration> {
        self.provider_error.suggested_retry_delay()
    }

    /// Whether a later attempt could succeed, regardless of retry budget.
    pub(crate) fn is_transient(&self) -> bool {
        use crate::core::provider_intelligence::ProviderErrorType;
        let class = self.class();
        if class != FailureClass::Transport || self.controller_marked {
            return class == FailureClass::Capacity || class == FailureClass::Transport;
        }
        // The durable taxonomy folds several provider verdicts (tagged NO,
        // BAD, engine exit, TLS, DNS) into Transport for attention reporting,
        // but those verdicts carry their own retry contract: a tagged NO or
        // BAD can be a permanent policy or configuration rejection. Retry
        // only what the provider classifier itself declares retryable. Its
        // fallback verdict (PermanentProviderFailure) means it recognized
        // nothing, so the controller's own transport heuristics decided the
        // class and stand.
        match self.provider_error {
            ProviderErrorType::PermanentProviderFailure => true,
            provider => provider.is_retryable(),
        }
    }

    pub(crate) fn should_retry(&self, attempt: usize, retry_count: usize) -> bool {
        self.class() != FailureClass::Cancellation && attempt < retry_count && self.is_transient()
    }

    /// Backoff before retry number `attempt + 1`.
    pub(crate) fn retry_delay(&self, attempt: usize) -> Duration {
        // A delay the server itself requested (for example Exchange Online's
        // suggested backoff) is honored as the base, capped by the provider
        // module; otherwise the class default applies.
        let server_requested = self.retry_after();
        let base_millis = server_requested.or(self.suggested_delay()).map_or_else(
            || {
                if self.class() == FailureClass::Capacity {
                    5_000_u64
                } else {
                    1_000_u64
                }
            },
            |delay| delay.as_millis().min(u128::from(u64::MAX)) as u64,
        );
        // Full jitter above the floor: the delay is drawn uniformly from
        // [floor, max(min(cap, floor * 2^attempt), 1.5 * floor)], where the
        // floor is the server-requested, provider-documented, or class
        // delay. It is never sooner than required. Draws come from the OS
        // random source, because a clock- or PID-derived value correlates
        // between mailboxes failing at the same moment, and with no jitter
        // at the cap every capped retry woke at the same time.
        let multiplier = 1_u64 << attempt.min(5);
        let ceiling = base_millis
            .saturating_mul(multiplier)
            .min(RETRY_CEILING_MILLIS)
            .max(base_millis.saturating_add(base_millis / 2));
        Duration::from_millis(uniform_millis(base_millis, ceiling))
            .max(server_requested.unwrap_or_default())
    }

    /// Durable run detail: the class prefix this failure was classified
    /// with, followed by `presented`, the operator-facing text (redacted,
    /// possibly prefixed). `presented` is never reclassified.
    pub(crate) fn durable_detail(&self, presented: &str) -> String {
        self.render_detail(presented, true)
    }

    fn render_detail(&self, presented: &str, include_provider_context: bool) -> String {
        let class = self.class();
        // A recognized documented response names its source and, when the
        // failure needs a person, what to check. The tag follows the class so
        // the durable prefix parse is unchanged.
        let (signal, remediation) = self
            .signal
            .map(|signal| {
                let remediation = if signal.remediation.is_empty() {
                    String::new()
                } else {
                    format!(" Next step: {}.", signal.remediation)
                };
                (
                    format!("[signal={}:{}] ", signal.source, signal.name),
                    remediation,
                )
            })
            .unwrap_or_default();
        let provider_context = if include_provider_context
            && self.provider != crate::core::provider_intelligence::UNATTRIBUTED_PROVIDER
        {
            format!("[provider={}] ", self.provider)
        } else {
            String::new()
        };
        let attention_reason = if class == FailureClass::Verification && self.verification_limit {
            core::AttentionReason::VerificationLimitExceeded
        } else {
            class.attention_reason()
        };
        format!(
            "[attention_reason={}] [class={}] [failure_code={}] {provider_context}{signal}{presented}{remediation}",
            attention_reason.as_str(),
            class.label(),
            self.code.as_str(),
        )
    }
}

#[cfg(test)]
pub(crate) fn is_transient_batch_error(error: &str) -> bool {
    is_transient_batch_error_for_provider("generic", error)
}

#[cfg(test)]
pub(crate) fn is_transient_batch_error_for_provider(provider: &str, error: &str) -> bool {
    ClassifiedFailure::new(provider, error).is_transient()
}

#[cfg(test)]
pub(crate) fn should_retry_batch_error(error: &str, attempt: usize, retry_count: usize) -> bool {
    should_retry_batch_error_for_provider("generic", error, attempt, retry_count)
}

#[cfg(test)]
pub(crate) fn should_retry_batch_error_for_provider(
    provider: &str,
    error: &str,
    attempt: usize,
    retry_count: usize,
) -> bool {
    ClassifiedFailure::new(provider, error).should_retry(attempt, retry_count)
}

#[cfg(test)]
pub(crate) fn transient_retry_delay(error: &str, attempt: usize) -> Duration {
    transient_retry_delay_for_provider("generic", error, attempt)
}

#[cfg(test)]
pub(crate) fn transient_retry_delay_for_provider(
    provider: &str,
    error: &str,
    attempt: usize,
) -> Duration {
    ClassifiedFailure::new(provider, error).retry_delay(attempt)
}

/// Return only the primary failure, excluding untrusted diagnostic text added
/// for operator presentation by the process runner.
pub(crate) fn control_error_text(error: &str) -> &str {
    error
        .split_once("; recent output:")
        .map_or(error, |(primary, _)| primary)
}

/// Durable run detail for a transfer that completed without verification
/// evidence. A tagged safety limit becomes `verification_limit_exceeded` with
/// its guidance; any other verifier error stays `verification_incomplete`.
/// Neither is ever recorded as a verified or failed transfer.
pub(crate) fn incomplete_verification_detail(error: &str) -> String {
    match core::VerificationLimit::from_detail(error) {
        Some(limit) => limit.attention_detail(error),
        None => format!(
            "[attention_reason={}] message-level verification incomplete: {error}",
            core::AttentionReason::VerificationIncomplete.as_str()
        ),
    }
}

/// Produce a durable explanation when a live transfer completed but no
/// verification evidence was committed. Normally the verifier supplies its
/// own diagnostic; retain a useful attention reason if that event was lost or
/// the execution path failed to emit one.
pub(crate) fn completed_without_verification_detail(error: Option<&str>) -> String {
    let error = error
        .filter(|error| !error.trim().is_empty())
        .unwrap_or("verification produced neither evidence nor a failure detail");
    incomplete_verification_detail(error)
}

/// Bound a verifier error for durable storage without losing its limit tag.
pub(crate) fn bounded_verification_error(error: &str, max_chars: usize) -> String {
    let error = match core::VerificationLimit::from_detail(error) {
        Some(limit) if !error.starts_with(&limit.marker()) => limit.tag(error),
        _ => error.to_owned(),
    };
    error.chars().take(max_chars).collect()
}

/// Classify a failure with the provider selected at the execution boundary.
/// The provider marker is durable operator context; policy still consumes the
/// typed class and never parses the marker or raw diagnostic prose.
#[cfg(test)]
pub(crate) fn classified_failure_detail_for_provider(provider: &str, error: &str) -> String {
    ClassifiedFailure::new(provider, error).durable_detail(error)
}

#[cfg(test)]
pub(crate) fn classified_failure_detail(error: &str) -> String {
    ClassifiedFailure::new("generic", error).render_detail(error, false)
}

#[cfg(test)]
mod tests {
    #[test]
    fn oauth_refresh_failures_preserve_class_side_and_retry_after() {
        let error = crate::oauth_refresh::OAuthRefreshError::new(
            crate::oauth_refresh::OAuthRefreshErrorKind::Capacity,
            "token endpoint returned HTTP 429",
        )
        .with_retry_after(Some(std::time::Duration::from_secs(37)));
        let failure = super::ClassifiedFailure::oauth_refresh(
            &error,
            crate::imap_probe::MailSide::Destination,
            "microsoft365",
        );
        assert_eq!(failure.class(), super::FailureClass::Capacity);
        assert_eq!(failure.code().as_str(), "oauth.capacity");
        assert_eq!(
            failure.retry_after(),
            Some(std::time::Duration::from_secs(37))
        );
        assert_eq!(
            failure.sides(),
            &[crate::controller::rate_domains::Side::Destination]
        );
        assert!(failure.should_retry(0, 2));
        assert!(
            failure
                .durable_detail("throttled")
                .contains("[failure_code=oauth.capacity]")
        );
    }

    #[test]
    fn oauth_authentication_and_invalid_responses_are_not_retried() {
        for kind in [
            crate::oauth_refresh::OAuthRefreshErrorKind::Authentication,
            crate::oauth_refresh::OAuthRefreshErrorKind::InvalidResponse,
        ] {
            let error = crate::oauth_refresh::OAuthRefreshError::new(kind, "token refresh failed");
            let failure = super::ClassifiedFailure::oauth_refresh(
                &error,
                crate::imap_probe::MailSide::Source,
                "gmail",
            );
            assert!(!failure.should_retry(0, 2), "{kind:?}");
        }
    }

    #[test]
    fn unclassified_oauth_failure_does_not_parse_provider_words_from_detail() {
        let detail = "token rotation persistence failed after invalid_grant diagnostic";
        let error = crate::oauth_refresh::OAuthRefreshError::new(
            crate::oauth_refresh::OAuthRefreshErrorKind::Unclassified,
            detail,
        );
        let failure = super::ClassifiedFailure::oauth_refresh(
            &error,
            crate::imap_probe::MailSide::Destination,
            "gmail",
        );

        assert_eq!(failure.class(), super::FailureClass::Unknown);
        assert_eq!(failure.code().as_str(), "oauth.unclassified");
        assert!(!failure.should_retry(0, 3));
        assert_eq!(failure.error.detail(), detail);
        assert!(failure.signal.is_none());
        assert!(failure.controller_marked);
        assert!(
            failure
                .durable_detail(detail)
                .contains("[failure_code=oauth.unclassified]")
        );
    }

    #[test]
    fn sqlite_verification_stage_failure_is_terminal_local_infrastructure_error() {
        let error = crate::imap_probe::ImapError::storage(crate::core::MessageStageError::from(
            rusqlite::Error::InvalidQuery,
        ));
        let failure = super::ClassifiedFailure::imap(
            &error,
            crate::controller::rate_domains::Side::Destination,
            "microsoft365",
        );

        assert_eq!(failure.class(), super::FailureClass::Unknown);
        assert_eq!(
            failure.sides(),
            &[crate::controller::rate_domains::Side::Destination]
        );
        assert!(!failure.should_retry(0, 4));
        assert!(failure.controller_marked);
        assert_eq!(failure.code().as_str(), "local.sqlite_storage");
        assert!(
            failure
                .durable_detail("stage write failed")
                .contains("[failure_code=local.sqlite_storage]")
        );
    }

    #[test]
    fn typed_imap_failures_persist_source_specific_stable_codes() {
        let error = crate::imap_probe::ImapError::new(
            crate::imap_probe::ImapErrorKind::Timeout,
            "probe deadline elapsed",
        );
        let failure = super::ClassifiedFailure::imap(
            &error,
            crate::controller::rate_domains::Side::Source,
            "generic",
        );
        assert_eq!(failure.code().as_str(), "imap.timeout");
        assert!(
            failure
                .durable_detail("probe deadline elapsed")
                .contains("[failure_code=imap.timeout]")
        );
    }

    #[test]
    fn retry_event_detail_carries_stable_failure_code_and_deadline_suffix() {
        let detail =
            crate::core::retry_scheduled_detail(2, 4, "capacity", "oauth.capacity", 1_800_000_123);
        assert!(detail.contains("failure_code=oauth.capacity"));
        assert!(detail.ends_with("; not_before_unix=1800000123"));
    }

    #[test]
    fn verification_limits_are_verification_failures_with_their_own_reason() {
        let tagged = crate::core::VerificationLimit::Deadline
            .tag("message-level verification exceeded its execution deadline after a timeout");
        // Prose such as "timeout" must not turn a limit into a transport retry.
        assert_eq!(
            super::classify_failure(&tagged),
            super::FailureClass::Verification
        );
        assert!(
            super::classified_failure_detail(&tagged).starts_with(
                "[attention_reason=verification_limit_exceeded] [class=verification] "
            )
        );
        assert!(
            super::incomplete_verification_detail(&tagged)
                .starts_with("[attention_reason=verification_limit_exceeded] ")
        );
        assert!(
            super::incomplete_verification_detail("connection reset")
                .starts_with("[attention_reason=verification_incomplete] ")
        );
        let no_diagnostic = super::completed_without_verification_detail(None);
        assert!(no_diagnostic.starts_with("[attention_reason=verification_incomplete] "));
        assert!(no_diagnostic.contains("produced neither evidence nor a failure detail"));
        assert!(
            super::completed_without_verification_detail(Some("  "))
                .contains("produced neither evidence nor a failure detail")
        );
        assert!(
            super::completed_without_verification_detail(Some("connection reset"))
                .contains("connection reset")
        );
        let long = format!(
            "{} {}",
            "x".repeat(4096),
            crate::core::VerificationLimit::MessageCount.tag("too many messages")
        );
        let bounded = super::bounded_verification_error(&long, 2048);
        assert_eq!(bounded.chars().count(), 2048);
        assert_eq!(
            crate::core::VerificationLimit::from_detail(&bounded),
            Some(crate::core::VerificationLimit::MessageCount)
        );
    }

    #[test]
    fn presentation_prefixes_do_not_reclassify_a_failure() {
        // Once a retryable failure exhausts its budget the worker prefixes
        // the text for the operator. Reclassifying that prose lost the
        // controller's class marker, which only counts at the start.
        let error = "[attention_reason=capacity_limited] [class=capacity] connection refused";
        let presented = format!("retry budget exhausted after 2 retries: {error}");
        assert_ne!(
            super::classify_failure(&presented),
            super::FailureClass::Capacity
        );
        let failure = super::ClassifiedFailure::new("generic", error);
        assert_eq!(
            failure.durable_detail(&presented),
            format!(
                "[attention_reason=capacity_limited] [class=capacity] [failure_code=classified.capacity] [provider=generic] {presented}"
            )
        );
    }

    #[test]
    fn terminal_provider_selection_requires_unambiguous_endpoint_attribution() {
        assert_eq!(
            super::ClassifiedFailure::for_endpoints("Host1: server busy", "gmail", "microsoft365")
                .provider(),
            "gmail"
        );
        assert_eq!(
            super::ClassifiedFailure::for_endpoints("Host2: server busy", "gmail", "microsoft365")
                .provider(),
            "microsoft365"
        );
        assert_eq!(
            super::ClassifiedFailure::for_endpoints("server busy", "gmail", "microsoft365")
                .provider(),
            crate::core::provider_intelligence::UNATTRIBUTED_PROVIDER
        );
        assert_eq!(
            super::ClassifiedFailure::for_endpoints(
                "Host1 and Host2 refused",
                "gmail",
                "microsoft365"
            )
            .provider(),
            crate::core::provider_intelligence::UNATTRIBUTED_PROVIDER
        );
    }

    #[test]
    fn a_sided_failure_uses_only_its_endpoints_signatures() {
        let error = "Host1: NO account exceeded command or bandwidth limits";
        let class = |source, destination| {
            super::ClassifiedFailure::for_endpoints(error, source, destination).class()
        };
        assert_eq!(
            class("gmail", "microsoft365"),
            super::FailureClass::Capacity
        );
        assert_ne!(
            class("microsoft365", "gmail"),
            super::FailureClass::Capacity
        );
    }

    #[test]
    fn credential_cleanup_failure_does_not_retry_a_completed_transfer() {
        let detail = "could not remove sensitive temporary files: /run/user/1000/mailswiftsync/run-test: permission denied";
        assert!(!super::should_retry_batch_error_for_provider(
            "generic", detail, 0, 2
        ));
        assert_eq!(
            super::classify_failure_for_provider("generic", detail),
            super::FailureClass::Unknown
        );
    }

    #[test]
    fn failure_detail_names_a_recognized_signal_and_its_next_step() {
        let detail =
            super::classified_failure_detail("BAD User is authenticated but not connected.");
        assert!(
            detail.starts_with("[attention_reason=authentication_failed] [class=authentication] [failure_code=classified.authentication] [signal=microsoft365:authenticated_not_connected] "),
            "{detail}"
        );
        assert!(detail.contains("Next step: Enable IMAP"), "{detail}");
        assert_eq!(
            super::classify_failure(&detail),
            super::FailureClass::Authentication
        );
        // Unrecognized failures keep the existing format.
        assert_eq!(
            super::classified_failure_detail("too many requests"),
            "[attention_reason=capacity_limited] [class=capacity] [failure_code=classified.capacity] too many requests"
        );
    }

    #[test]
    fn typed_migration_error_keeps_policy_out_of_diagnostic_prose() {
        let error = super::classify_error(
            "BAD Request is throttled. Suggested Backoff Time: 30000 milliseconds; recent output: quota",
        );
        assert_eq!(error.class(), super::FailureClass::Capacity);
        assert_eq!(
            error.retry_after(),
            Some(std::time::Duration::from_secs(30))
        );
        assert_eq!(
            error.detail(),
            "BAD Request is throttled. Suggested Backoff Time: 30000 milliseconds"
        );

        let error = super::classify_error("message too large; recent output: rate limit");
        assert_eq!(error.class(), super::FailureClass::Message);
        assert_eq!(error.retry_after(), None);
    }

    #[test]
    fn provider_context_is_preserved_in_durable_batch_failure_detail() {
        let detail = super::classified_failure_detail_for_provider(
            "gmail",
            "Too many simultaneous connections",
        );
        assert!(
            detail.starts_with(
                "[attention_reason=capacity_limited] [class=capacity] [failure_code=classified.capacity] [provider=gmail]"
            ),
            "{detail}"
        );
        assert_eq!(
            super::classify_failure(&detail),
            super::FailureClass::Capacity
        );
    }

    #[test]
    fn unattributed_batch_failure_does_not_claim_a_provider_signal() {
        let detail = super::classified_failure_detail_for_provider(
            crate::core::provider_intelligence::UNATTRIBUTED_PROVIDER,
            "Too many simultaneous connections",
        );
        assert!(!detail.contains("[provider="), "{detail}");
        assert!(!detail.contains("[signal=gmail:"), "{detail}");
        assert_eq!(
            super::classify_failure(&detail),
            super::FailureClass::Unknown
        );
    }

    #[test]
    fn server_requested_backoff_is_a_floor_for_the_retry_delay() {
        let delay = super::transient_retry_delay(
            "BAD Request is throttled. Suggested Backoff Time: 299961 milliseconds",
            0,
        );
        assert!(
            delay >= std::time::Duration::from_millis(299_961),
            "{delay:?}"
        );
        assert!(super::is_transient_batch_error(
            "* BYE [ALERT] Too many simultaneous connections. (Failure)"
        ));
        assert!(!super::is_transient_batch_error(
            "BAD User is authenticated but not connected."
        ));
    }

    use super::{FailureClass, classify_failure, should_retry_batch_error, transient_retry_delay};

    #[test]
    fn message_counts_cannot_trigger_capacity_or_http_status_retries() {
        for diagnostic in [
            "Migration failed unexpectedly\n429 messages copied before termination",
            "folder contains 401 messages",
            "processed 403 items",
        ] {
            assert_ne!(
                classify_failure(diagnostic),
                FailureClass::Capacity,
                "diagnostic: {diagnostic}"
            );
            assert!(!should_retry_batch_error(diagnostic, 0, 2), "{diagnostic}");
        }
    }

    #[test]
    fn protocol_status_lines_still_drive_the_intended_retry_classes() {
        assert_eq!(
            classify_failure("HTTP/1.1 429 Too Many Requests"),
            FailureClass::Capacity
        );
        assert!(should_retry_batch_error(
            "HTTP/1.1 429 Too Many Requests",
            0,
            2
        ));
        assert_eq!(
            classify_failure("HTTP/1.1 401 Unauthorized"),
            FailureClass::Authentication
        );
    }

    #[test]
    fn connection_capacity_precedes_generic_disconnect_for_retry_policy() {
        let error = "connection closed: too many connections";
        assert_eq!(classify_failure(error), FailureClass::Capacity);
        assert!(should_retry_batch_error(error, 0, 2));
        assert!(super::transient_retry_delay(error, 0) >= std::time::Duration::from_secs(30));
    }

    #[test]
    fn recent_engine_output_cannot_change_retry_class_or_backoff() {
        let error =
            "connection reset by peer; recent output: too many connections; rate limit exceeded";
        assert_eq!(classify_failure(error), FailureClass::Transport);
        assert!(should_retry_batch_error(error, 0, 2));
        assert!(transient_retry_delay(error, 0) < std::time::Duration::from_secs(20));

        let diagnostics_only =
            "Migration failed unexpectedly; recent output: HTTP/1.1 429 Too Many Requests";
        assert_eq!(classify_failure(diagnostics_only), FailureClass::Unknown);
        assert!(!should_retry_batch_error(diagnostics_only, 0, 2));
    }

    #[test]
    fn typed_imap_failures_are_classified_by_kind_not_text() {
        use crate::core::VerificationLimit;
        use crate::imap_probe::{ImapError, ImapErrorKind as Kind, MailSide};
        let classify = |kind, detail: &str| {
            super::ClassifiedFailure::imap(
                &ImapError::new(kind, detail),
                MailSide::Destination,
                "generic",
            )
        };
        // Each of these was "unknown" and never retried while the class came
        // from text, because none of them says "timed out".
        for detail in [
            "IMAP read deadline exceeded",
            "IMAP probe exceeded its total execution deadline",
            "mail.example.com: TLS handshake deadline exceeded",
            "IMAP response for a001 stalled for 15 seconds",
        ] {
            let failure = classify(Kind::Timeout, detail);
            assert_eq!(failure.class(), FailureClass::Transport, "{detail}");
            assert!(failure.should_retry(0, 2), "{detail}");
        }
        // The text says "missing", which used to read as configuration.
        let greeting = classify(
            Kind::Protocol,
            "mail.example.com: server greeting was missing or invalid",
        );
        assert_eq!(greeting.class(), FailureClass::Transport);
        assert!(!greeting.should_retry(0, 2));

        let connection = classify(
            Kind::Connection,
            "IMAP connection closed before a001 completed",
        );
        assert!(connection.should_retry(0, 2));
        assert_eq!(connection.sides(), [MailSide::Destination]);

        for kind in [Kind::Certificate, Kind::Configuration] {
            let failure = classify(kind, "mail.example.com: certificate is fine, really");
            assert_eq!(failure.class(), FailureClass::Configuration);
            assert!(!failure.should_retry(0, 2));
        }
        assert!(!classify(Kind::Tls, "TLS handshake failed: alert").should_retry(0, 2));
        assert_eq!(
            classify(Kind::Cancelled, "IMAP probe cancelled by operator").class(),
            FailureClass::Cancellation
        );
        assert_eq!(
            classify(
                Kind::QuotaExhausted,
                "destination INBOX-root quota exhausted"
            )
            .class(),
            FailureClass::Quota
        );
        let limit = classify(
            Kind::Limit(VerificationLimit::ResponseSize),
            "response exceeded its bound",
        );
        assert_eq!(limit.class(), FailureClass::Verification);
        assert!(
            limit
                .durable_detail("x")
                .starts_with("[attention_reason=verification_limit_exceeded]")
        );
        // A local failure that happens to mention a provider keyword is not
        // reclassified by it.
        let timeout = classify(Kind::Timeout, "IMAP read deadline exceeded: authentication");
        assert_eq!(timeout.class(), FailureClass::Transport);
    }

    #[test]
    fn a_server_reply_keeps_the_provider_vocabulary_of_its_endpoint() {
        use crate::imap_probe::{ImapError, ImapErrorKind as Kind, MailSide};
        let throttled = ImapError::new(
            Kind::Server,
            "outlook.office365.com: IMAP authentication failed: a002 BAD Request is throttled. Suggested Backoff Time: 12000 milliseconds",
        );
        let failure =
            super::ClassifiedFailure::imap(&throttled, MailSide::Destination, "microsoft365");
        assert_eq!(failure.class(), FailureClass::Capacity);
        assert_eq!(
            failure.retry_after(),
            Some(std::time::Duration::from_millis(12_000))
        );
        assert!(failure.should_retry(0, 2));

        let rejected = ImapError::new(
            Kind::Server,
            "mail.example.com: IMAP authentication failed: a002 NO [AUTHENTICATIONFAILED] Invalid credentials",
        );
        let failure = super::ClassifiedFailure::imap(&rejected, MailSide::Source, "generic");
        assert_eq!(failure.class(), FailureClass::Authentication);
        assert!(!failure.should_retry(0, 2));
    }
}
