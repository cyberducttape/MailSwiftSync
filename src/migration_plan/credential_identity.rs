//! Credential identity used to authorize promotion from preflight to live.
//!
//! Access tokens from automatic OAuth refresh are intentionally treated as
//! rotating material. The stable binding covers the approved account and
//! refresh configuration; static credentials continue to bind by material.

use super::{Form, auth_method_is_oauth};
use crate::credentials::SecretString;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

static OAUTH_IDENTITY_SNAPSHOT: OnceLock<Mutex<HashMap<String, (String, String)>>> =
    OnceLock::new();

fn oauth_identity_snapshot() -> &'static Mutex<HashMap<String, (String, String)>> {
    OAUTH_IDENTITY_SNAPSHOT.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn remember_oauth_identity(id: &str, token_endpoint: &str, client_id: &str) {
    if let Ok(mut cache) = oauth_identity_snapshot().lock() {
        cache.insert(
            id.to_owned(),
            (token_endpoint.to_owned(), client_id.to_owned()),
        );
    }
}

pub(crate) fn forget_oauth_identity(id: &str) {
    if let Ok(mut cache) = oauth_identity_snapshot().lock() {
        cache.remove(id);
    }
}

fn cached_oauth_identity(id: &str) -> Option<(String, String)> {
    oauth_identity_snapshot().lock().ok()?.get(id).cloned()
}

impl Form {
    /// A process-local comparison value for credential material. It is never
    /// persisted or included in a plan snapshot and is used only to bind the
    /// immediate live authentication probe to the bytes it actually tested.
    pub(crate) fn credential_fingerprint(&self) -> String {
        let mut digest = Sha256::new();
        digest.update(self.source_password.as_bytes());
        digest.update([0]);
        digest.update(self.destination_password.as_bytes());
        let result = digest.finalize();
        result
            .iter()
            .map(|byte| format!("{:02x}", byte))
            .collect::<String>()
    }

    /// A process-local identity for the credentials approved during
    /// preflight. Automatic OAuth refresh deliberately excludes the bearer
    /// token because it is expected to rotate.
    pub(crate) fn credential_binding_fingerprint(&self) -> String {
        let mut digest = Sha256::new();
        let mut update = |value: &str| {
            digest.update(value.len().to_string().as_bytes());
            digest.update([0]);
            digest.update(value.as_bytes());
            digest.update([0xff]);
        };
        let mut update_side = |side: &str,
                               host: &str,
                               user: &str,
                               auth: &str,
                               credential_id: &str,
                               refresh_id: &str,
                               password: &SecretString| {
            update(side);
            update(host);
            update(user);
            update(auth);
            update(credential_id);
            if auth_method_is_oauth(auth) && !refresh_id.trim().is_empty() {
                update("automatic-oauth-refresh");
                update(refresh_id.trim());
                if let Some((token_endpoint, client_id)) = cached_oauth_identity(refresh_id.trim())
                {
                    update(&token_endpoint);
                    update(&client_id);
                } else {
                    update("oauth-refresh-config-unavailable");
                }
            } else {
                update("static-credential-material");
                update(&self.material_fingerprint(password));
            }
        };
        update_side(
            "source",
            &self.profile.source_host,
            &self.profile.source_user,
            &self.profile.source_auth,
            &self.profile.source_credential_id,
            &self.profile.source_oauth_refresh_credential_id,
            &self.source_password,
        );
        update_side(
            "destination",
            &self.profile.destination_host,
            &self.profile.destination_user,
            &self.profile.destination_auth,
            &self.profile.destination_credential_id,
            &self.profile.destination_oauth_refresh_credential_id,
            &self.destination_password,
        );
        let result = digest.finalize();
        result
            .iter()
            .map(|byte| format!("{:02x}", byte))
            .collect::<String>()
    }

    fn material_fingerprint(&self, password: &SecretString) -> String {
        let mut digest = Sha256::new();
        digest.update(password.as_bytes());
        let result = digest.finalize();
        result
            .iter()
            .map(|byte| format!("{:02x}", byte))
            .collect::<String>()
    }
}
