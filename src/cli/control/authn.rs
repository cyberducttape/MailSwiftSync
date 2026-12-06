//! Credential primitives: bearer tokens and password hashes.
//!
//! Bearer tokens are 256 random bits with a type prefix, so a leaked token is
//! recognizable in logs and secret scanners and a session token can never be
//! presented where an API key is expected. Only SHA-256 digests are stored.
//! Passwords are hashed with Argon2id at the RFC 9106 / OWASP defaults.

use argon2::{Argon2, PasswordHasher as _, PasswordVerifier as _};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use crossbeam_channel::{Sender, TrySendError, bounded};
use ring::rand::SecureRandom as _;
use sha2::Digest as _;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TokenKind {
    Session,
    ApiKey,
    Worker,
    Enrollment,
}

impl TokenKind {
    fn prefix(self) -> &'static str {
        match self {
            TokenKind::Session => "mss_s_",
            TokenKind::ApiKey => "mss_k_",
            TokenKind::Worker => "mss_w_",
            TokenKind::Enrollment => "mss_e_",
        }
    }

    /// The kind a presented token claims to be, from its prefix alone.
    pub(super) fn of(token: &str) -> Option<Self> {
        [
            TokenKind::Session,
            TokenKind::ApiKey,
            TokenKind::Worker,
            TokenKind::Enrollment,
        ]
        .into_iter()
        .find(|kind| token.starts_with(kind.prefix()))
    }
}

pub(super) const MIN_PASSWORD_CHARS: usize = 12;
const MAX_PASSWORD_BYTES: usize = 1024;

pub(super) fn random_bytes<const N: usize>() -> Result<Zeroizing<[u8; N]>, String> {
    let mut bytes = Zeroizing::new([0_u8; N]);
    ring::rand::SystemRandom::new()
        .fill(&mut *bytes)
        .map_err(|_| "the system random number generator failed".to_owned())?;
    Ok(bytes)
}

/// A new bearer token of `kind`.
pub(super) fn new_token(kind: TokenKind) -> Result<Zeroizing<String>, String> {
    let bytes = random_bytes::<32>()?;
    Ok(Zeroizing::new(format!(
        "{}{}",
        kind.prefix(),
        URL_SAFE_NO_PAD.encode(*bytes)
    )))
}

/// The stored form of a bearer token.
pub(super) fn token_hash(token: &str) -> [u8; 32] {
    // This is for uniformly random 256-bit bearer tokens, not human-chosen
    // passwords. A fast digest is appropriate for this high-entropy input.
    sha2::Sha256::digest(token.as_bytes()).into()
}

#[cfg(test)]
pub(super) fn test_secret() -> String {
    URL_SAFE_NO_PAD.encode(*random_bytes::<32>().expect("test RNG available"))
}

/// A short random identifier for rows that are named in URLs and audit
/// entries (users, tenants, keys); never a credential.
pub(super) fn new_id(prefix: &str) -> Result<String, String> {
    let bytes = random_bytes::<12>()?;
    Ok(format!("{prefix}_{}", URL_SAFE_NO_PAD.encode(*bytes)))
}

pub(super) fn validate_new_password(password: &str) -> Result<(), String> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(format!(
            "passwords need at least {MIN_PASSWORD_CHARS} characters"
        ));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(format!(
            "passwords are limited to {MAX_PASSWORD_BYTES} bytes"
        ));
    }
    Ok(())
}

pub(super) fn hash_password(password: &str) -> Result<String, String> {
    validate_new_password(password)?;
    let salt = random_bytes::<16>()?;
    Argon2::default()
        .hash_password_with_salt(password.as_bytes(), &*salt)
        .map(|hash| hash.to_string())
        .map_err(|error| format!("could not hash the password: {error}"))
}

/// Whether `password` matches the stored PHC string. Oversized input is
/// refused before hashing so it cannot be used to burn CPU.
pub(super) fn verify_password(password: &str, stored: &str) -> bool {
    password.len() <= MAX_PASSWORD_BYTES
        && Argon2::default()
            .verify_password(password.as_bytes(), stored)
            .is_ok()
}

/// Spend the same work as a real verification, so a login for an unknown
/// or password-less account takes as long as one with a wrong password.
pub(super) fn initialize_password_timing_equalizer() -> Result<(), String> {
    dummy_password_hash().map(drop)?;
    PASSWORD_POOL
        .get_or_init(create_password_pool)
        .as_ref()
        .map(|_| ())
        .map_err(Clone::clone)
}

#[cfg(test)]
pub(super) fn equalize_password_timing(password: &str) -> Result<(), String> {
    let stored = dummy_password_hash()?;
    let _ = verify_password(password, stored);
    Ok(())
}

const PASSWORD_WORKERS: usize = 2;
#[cfg(not(test))]
const PASSWORD_QUEUE: usize = 4;
// Unit and API tests intentionally exercise authentication concurrently. Keep
// the production admission bound unchanged while giving those tests a bounded
// queue large enough not to turn expected successful logins into overloads.
#[cfg(test)]
const PASSWORD_QUEUE: usize = 64;
const PASSWORD_RATE_BURST: f64 = 20.0;
const PASSWORD_RATE_PER_SECOND: f64 = 1.0 / 60.0;
// Requests behind an untrusted reverse proxy or from loopback share this
// service-wide bucket; it is deliberately larger to avoid one user starving
// all proxied users, while the fixed worker pool remains the hard CPU bound.
const UNATTRIBUTED_RATE_BURST: f64 = 300.0;
const UNATTRIBUTED_RATE_PER_SECOND: f64 = 5.0;
const MAX_PASSWORD_RATE_KEYS: usize = 4096;

struct PasswordJob {
    password: Zeroizing<String>,
    stored: String,
    result: Sender<bool>,
}

struct PasswordPool {
    sender: Sender<PasswordJob>,
}

#[derive(Clone, Copy)]
struct PasswordRateEntry {
    tokens: f64,
    updated: Instant,
}

static PASSWORD_POOL: OnceLock<Result<PasswordPool, String>> = OnceLock::new();
static PASSWORD_RATE: OnceLock<Mutex<HashMap<String, PasswordRateEntry>>> = OnceLock::new();

/// Verify a real or dummy password using the bounded Argon2 worker pool.
/// Rate limiting runs before work is queued, and a full queue fails closed
/// without allowing connection threads to create more hashing workers.
pub(super) fn verify_password_admitted(
    password: &str,
    stored: &str,
    client: Option<&str>,
) -> Result<bool, PasswordAdmissionError> {
    enforce_password_rate(client)?;
    let pool = PASSWORD_POOL
        .get_or_init(create_password_pool)
        .as_ref()
        .map_err(|error| PasswordAdmissionError::Internal(error.clone()))?;
    let (result, receiver) = bounded(1);
    pool.sender
        .try_send(PasswordJob {
            password: Zeroizing::new(password.to_owned()),
            stored: stored.to_owned(),
            result,
        })
        .map_err(|error| match error {
            TrySendError::Full(_) => PasswordAdmissionError::Busy,
            TrySendError::Disconnected(_) => PasswordAdmissionError::Internal(
                "the password verification workers stopped".to_owned(),
            ),
        })?;
    receiver.recv().map_err(|_| {
        PasswordAdmissionError::Internal(
            "a password verification worker stopped before returning its result".to_owned(),
        )
    })
}

#[derive(Debug)]
pub(super) enum PasswordAdmissionError {
    Throttled,
    Busy,
    Internal(String),
}

pub(super) fn equalize_password_timing_admitted(
    password: &str,
    client: Option<&str>,
) -> Result<(), PasswordAdmissionError> {
    let stored = dummy_password_hash().map_err(PasswordAdmissionError::Internal)?;
    let _ = verify_password_admitted(password, stored, client)?;
    Ok(())
}

fn create_password_pool() -> Result<PasswordPool, String> {
    let (sender, receiver) = bounded::<PasswordJob>(PASSWORD_QUEUE);
    for index in 0..PASSWORD_WORKERS {
        let receiver = receiver.clone();
        std::thread::Builder::new()
            .name(format!("password-verifier-{index}"))
            .spawn(move || {
                loop {
                    let job = receiver.recv();
                    let Ok(job) = job else { break };
                    let verified = verify_password(job.password.as_str(), &job.stored);
                    let _ = job.result.send(verified);
                }
            })
            .map_err(|error| format!("could not start password verification worker: {error}"))?;
    }
    Ok(PasswordPool { sender })
}

fn enforce_password_rate(client: Option<&str>) -> Result<(), PasswordAdmissionError> {
    let now = Instant::now();
    let (burst, refill) = if client.is_some() {
        (PASSWORD_RATE_BURST, PASSWORD_RATE_PER_SECOND)
    } else {
        (UNATTRIBUTED_RATE_BURST, UNATTRIBUTED_RATE_PER_SECOND)
    };
    let key = client.unwrap_or("<unattributed-client>").to_owned();
    let buckets = PASSWORD_RATE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut buckets = buckets.lock().unwrap_or_else(|poison| poison.into_inner());
    buckets.retain(|_, entry| now.duration_since(entry.updated) < Duration::from_secs(600));
    if !buckets.contains_key(&key)
        && buckets.len() >= MAX_PASSWORD_RATE_KEYS
        && let Some(oldest) = buckets
            .iter()
            .min_by_key(|(_, entry)| entry.updated)
            .map(|(key, _)| key.clone())
    {
        buckets.remove(&oldest);
    }
    let entry = buckets.entry(key).or_insert(PasswordRateEntry {
        tokens: burst,
        updated: now,
    });
    let elapsed = now.duration_since(entry.updated).as_secs_f64();
    entry.tokens = (entry.tokens + elapsed * refill).min(burst);
    entry.updated = now;
    if entry.tokens < 1.0 {
        return Err(PasswordAdmissionError::Throttled);
    }
    entry.tokens -= 1.0;
    Ok(())
}

fn dummy_password_hash() -> Result<&'static str, String> {
    static DUMMY: std::sync::OnceLock<Result<String, String>> = std::sync::OnceLock::new();
    // A random secret nobody knows, so no password can ever match it. Build
    // this before serving requests; lazy first-login work would reveal whether
    // an account exists through a one-time timing difference.
    DUMMY
        .get_or_init(|| {
            let bytes = random_bytes::<24>()?;
            hash_password(&URL_SAFE_NO_PAD.encode(*bytes))
        })
        .as_deref()
        .map_err(Clone::clone)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_typed_random_and_stored_only_as_digests() {
        let first = new_token(TokenKind::ApiKey).unwrap();
        let second = new_token(TokenKind::ApiKey).unwrap();
        assert_ne!(*first, *second);
        assert_eq!(TokenKind::of(&first), Some(TokenKind::ApiKey));
        assert_eq!(TokenKind::of("mss_s_abc"), Some(TokenKind::Session));
        assert_eq!(TokenKind::of("Bearer x"), None);
        assert_eq!(first.len(), "mss_k_".len() + 43);
        assert_ne!(token_hash(&first), token_hash(&second));
    }

    #[test]
    fn passwords_hash_with_argon2id_and_verify() {
        let password = test_secret();
        let stored = hash_password(&password).unwrap();
        assert!(stored.starts_with("$argon2id$"));
        assert!(verify_password(&password, &stored));
        let mut wrong_password = password.clone();
        wrong_password.push('x');
        assert!(!verify_password(&wrong_password, &stored));
        assert!(!verify_password(
            &"x".repeat(MAX_PASSWORD_BYTES + 1),
            &stored
        ));
        assert!(hash_password(&password[..0]).is_err());
        assert!(!verify_password(&password, "invalid"));
    }

    #[test]
    fn password_rate_admission_is_per_client_and_bounded() {
        let client = format!("test-client-{}", new_id("rate").unwrap());
        for _ in 0..20 {
            enforce_password_rate(Some(&client)).unwrap();
        }
        assert!(matches!(
            enforce_password_rate(Some(&client)),
            Err(PasswordAdmissionError::Throttled)
        ));
        // Another client receives an independent budget.
        enforce_password_rate(Some("independent-test-client")).unwrap();
    }

    #[test]
    fn password_timing_equalizer_is_initialized_and_runs() {
        initialize_password_timing_equalizer().unwrap();
        equalize_password_timing(&test_secret()).unwrap();
    }
}
