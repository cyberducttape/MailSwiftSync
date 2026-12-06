//! Background readiness probes shared by the GUI controller.
//!
//! The egui shell prepares an immutable request and receives only a bounded
//! result. Network I/O and secret-bearing worker ownership stay outside the
//! application update path.

use super::{CapabilityProbeResult, LiveAuthProof};
use crate::core;
use crate::credentials::SecretString;
use crate::imap_probe::{
    probe_tls_authentication_with_transport, probe_tls_capabilities_with_transport,
    probe_tls_live_readiness_with_transport,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};

/// Account tests running at once across the process. Each holds a thread,
/// sockets, and credentials until its network deadline, and a superseded
/// request keeps running until then, so admission is capped rather than
/// left to how often the operator clicks.
const MAX_ACTIVE_PROBES: usize = 4;
static ACTIVE_PROBES: AtomicUsize = AtomicUsize::new(0);
const PROBES_BUSY: &str =
    "Too many account tests are already running; wait for one to finish and try again.";

/// One admitted probe; dropping it frees the slot.
struct ProbeSlot(&'static AtomicUsize);

impl ProbeSlot {
    fn acquire() -> Option<Self> {
        Self::acquire_in(&ACTIVE_PROBES)
    }

    fn acquire_in(active: &'static AtomicUsize) -> Option<Self> {
        active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |running| {
                (running < MAX_ACTIVE_PROBES).then_some(running + 1)
            })
            .ok()
            .map(|_| Self(active))
    }
}

impl Drop for ProbeSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) struct ImapProbeEndpoint {
    pub(crate) endpoint: String,
    pub(crate) user: String,
    pub(crate) password: SecretString,
    pub(crate) auth: String,
    pub(crate) tls: String,
    pub(crate) ca_bundle: String,
    pub(crate) certificate_pin_sha256: String,
}

pub(crate) struct CapabilityProbeSpec {
    pub(crate) request_id: String,
    pub(crate) plan_fingerprint: String,
    pub(crate) source: ImapProbeEndpoint,
    pub(crate) destination: ImapProbeEndpoint,
    pub(crate) source_provider: crate::ProviderPreset,
    pub(crate) destination_provider: crate::ProviderPreset,
    /// See `imap_probe::body_hash_bound`.
    pub(crate) body_hash_bound: Option<u64>,
    /// Credential retrieval and OAuth refresh run in this same worker as the
    /// endpoint probes, so the UI never waits on the OS keyring or network.
    pub(crate) credential_form: Option<(crate::Form, bool)>,
    pub(crate) cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) fn spawn_capability_probe(spec: CapabilityProbeSpec) -> Receiver<CapabilityProbeResult> {
    spawn_capability_probe_in(ProbeSlot::acquire(), spec)
}

fn spawn_capability_probe_in(
    slot: Option<ProbeSlot>,
    spec: CapabilityProbeSpec,
) -> Receiver<CapabilityProbeResult> {
    let (tx, rx) = mpsc::channel();
    let Some(slot) = slot else {
        let _ = tx.send(CapabilityProbeResult {
            request_id: spec.request_id,
            plan_fingerprint: spec.plan_fingerprint,
            result: Err(super::AccountProbeError {
                side: None,
                provider: crate::ProviderPreset::GenericImap,
                auth_method: "unknown".into(),
                classification: super::failure::FailureClass::Unknown,
                detail: PROBES_BUSY.into(),
            }),
        });
        return rx;
    };
    std::thread::spawn(move || {
        let _slot = slot;
        let mut source = spec.source;
        let mut destination = spec.destination;
        if let Some((mut form, reload)) = spec.credential_form {
            let loaded = if reload {
                form.reload_configured_keyring_credentials()
            } else {
                form.load_configured_keyring_credentials()
            };
            if let Err(error) = loaded {
                let _ = tx.send(CapabilityProbeResult {
                    request_id: spec.request_id,
                    plan_fingerprint: spec.plan_fingerprint,
                    result: Err(super::AccountProbeError {
                        side: None,
                        provider: crate::ProviderPreset::GenericImap,
                        auth_method: "unknown".into(),
                        classification: super::failure::FailureClass::Unknown,
                        detail: format!("Could not load account credentials: {error}"),
                    }),
                });
                return;
            }
            if spec.cancel.load(Ordering::Acquire) {
                let _ = tx.send(cancelled_probe_result(
                    spec.request_id,
                    spec.plan_fingerprint,
                ));
                return;
            }
            source.password = form.source_password;
            destination.password = form.destination_password;
        }
        if spec.cancel.load(Ordering::Acquire) {
            let _ = tx.send(cancelled_probe_result(
                spec.request_id,
                spec.plan_fingerprint,
            ));
            return;
        }
        let result = probe_endpoint(&source, spec.body_hash_bound)
            .map_err(|error| account_probe_error(true, &source, spec.source_provider, error))
            .and_then(|source_caps| {
                if spec.cancel.load(Ordering::Acquire) {
                    return Err(super::AccountProbeError {
                        side: None,
                        provider: crate::ProviderPreset::GenericImap,
                        auth_method: "unknown".into(),
                        classification: super::failure::FailureClass::Unknown,
                        detail: "Account test cancelled.".into(),
                    });
                }
                probe_endpoint(&destination, spec.body_hash_bound)
                    .map(|destination_caps| (source_caps, destination_caps))
                    .map_err(|error| {
                        account_probe_error(false, &destination, spec.destination_provider, error)
                    })
            });
        let result = if spec.cancel.load(Ordering::Acquire) {
            Err(super::AccountProbeError {
                side: None,
                provider: crate::ProviderPreset::GenericImap,
                auth_method: "unknown".into(),
                classification: super::failure::FailureClass::Unknown,
                detail: "Account test cancelled.".into(),
            })
        } else {
            result
        };
        let _ = tx.send(CapabilityProbeResult {
            request_id: spec.request_id,
            plan_fingerprint: spec.plan_fingerprint,
            result,
        });
    });
    rx
}

fn cancelled_probe_result(request_id: String, plan_fingerprint: String) -> CapabilityProbeResult {
    CapabilityProbeResult {
        request_id,
        plan_fingerprint,
        result: Err(super::AccountProbeError {
            side: None,
            provider: crate::ProviderPreset::GenericImap,
            auth_method: "unknown".into(),
            classification: super::failure::FailureClass::Unknown,
            detail: "Account test cancelled.".into(),
        }),
    }
}

fn account_probe_error(
    source: bool,
    endpoint: &ImapProbeEndpoint,
    provider: crate::ProviderPreset,
    detail: String,
) -> super::AccountProbeError {
    let classification =
        super::failure::classify_error_for_provider(provider.qualification_id(), &detail).class();
    super::AccountProbeError {
        side: Some(source),
        provider,
        auth_method: endpoint.auth.clone(),
        classification,
        detail,
    }
}

pub(crate) struct LiveAuthProbeSpec {
    pub(crate) plan_fingerprint: String,
    pub(crate) credential_fingerprint: String,
    pub(crate) source: ImapProbeEndpoint,
    pub(crate) destination: ImapProbeEndpoint,
}

pub(crate) fn spawn_live_auth_probe(
    spec: LiveAuthProbeSpec,
) -> Receiver<Result<LiveAuthProof, String>> {
    spawn_live_auth_probe_in(ProbeSlot::acquire(), spec)
}

fn spawn_live_auth_probe_in(
    slot: Option<ProbeSlot>,
    spec: LiveAuthProbeSpec,
) -> Receiver<Result<LiveAuthProof, String>> {
    let (tx, rx) = mpsc::channel();
    let Some(slot) = slot else {
        let _ = tx.send(Err(PROBES_BUSY.into()));
        return rx;
    };
    std::thread::spawn(move || {
        let _slot = slot;
        let result = probe_auth_endpoint(&spec.source).and_then(|_| {
            let endpoint = &spec.destination;
            probe_tls_live_readiness_with_transport(
                &endpoint.endpoint,
                &endpoint.user,
                endpoint.password.as_str(),
                &endpoint.auth,
                &endpoint.tls,
                &endpoint.ca_bundle,
                &endpoint.certificate_pin_sha256,
            )
            .map(|destination_quota| LiveAuthProof {
                plan_fingerprint: spec.plan_fingerprint,
                credential_fingerprint: spec.credential_fingerprint,
                destination_quota,
            })
            .map_err(String::from)
        });
        let _ = tx.send(result);
    });
    rx
}

fn probe_endpoint(
    endpoint: &ImapProbeEndpoint,
    body_hash_bound: Option<u64>,
) -> Result<core::ServerCapabilities, String> {
    probe_tls_capabilities_with_transport(
        &endpoint.endpoint,
        &endpoint.user,
        endpoint.password.as_str(),
        &endpoint.auth,
        &endpoint.tls,
        &endpoint.ca_bundle,
        &endpoint.certificate_pin_sha256,
        body_hash_bound,
    )
}

fn probe_auth_endpoint(endpoint: &ImapProbeEndpoint) -> Result<(), String> {
    probe_tls_authentication_with_transport(
        &endpoint.endpoint,
        &endpoint.user,
        endpoint.password.as_str(),
        &endpoint.auth,
        &endpoint.tls,
        &endpoint.ca_bundle,
        &endpoint.certificate_pin_sha256,
    )
    .map_err(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unreachable_endpoint() -> ImapProbeEndpoint {
        ImapProbeEndpoint {
            endpoint: "probe-cap.invalid".into(),
            user: "user@example.test".into(),
            password: "secret".into(),
            auth: "password".into(),
            tls: "imaps".into(),
            ca_bundle: String::new(),
            certificate_pin_sha256: String::new(),
        }
    }

    #[test]
    fn probes_beyond_the_cap_are_refused_without_a_thread() {
        // A private counter, so probes started by other tests cannot take
        // these slots.
        static ACTIVE: AtomicUsize = AtomicUsize::new(0);
        let held = (0..MAX_ACTIVE_PROBES)
            .map(|_| ProbeSlot::acquire_in(&ACTIVE).expect("a free slot"))
            .collect::<Vec<_>>();
        assert!(ProbeSlot::acquire_in(&ACTIVE).is_none());

        let result = spawn_capability_probe_in(
            ProbeSlot::acquire_in(&ACTIVE),
            CapabilityProbeSpec {
                request_id: "busy".into(),
                plan_fingerprint: "plan".into(),
                source: unreachable_endpoint(),
                destination: unreachable_endpoint(),
                source_provider: crate::ProviderPreset::GenericImap,
                destination_provider: crate::ProviderPreset::GenericImap,
                body_hash_bound: None,
                credential_form: None,
                cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        )
        .recv()
        .unwrap();
        assert_eq!(result.request_id, "busy");
        assert_eq!(result.result.unwrap_err().detail, PROBES_BUSY);
        let auth = spawn_live_auth_probe_in(
            ProbeSlot::acquire_in(&ACTIVE),
            LiveAuthProbeSpec {
                plan_fingerprint: "plan".into(),
                credential_fingerprint: "credential".into(),
                source: unreachable_endpoint(),
                destination: unreachable_endpoint(),
            },
        )
        .recv()
        .unwrap();
        assert_eq!(auth.err().as_deref(), Some(PROBES_BUSY));

        drop(held);
        assert_eq!(ACTIVE.load(Ordering::Acquire), 0, "slots are released");
        let slot = ProbeSlot::acquire_in(&ACTIVE).expect("a slot frees up");
        drop(slot);
    }
}
