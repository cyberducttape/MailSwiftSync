//! `mailswiftsync control worker`: the agent that executes control-plane
//! leases on the host that holds the mailbox credentials.
//!
//! The control plane never sees credentials or the local plans themselves.
//! Approval is bound to local execution through a plan document: `worker
//! plan` exports the ledger project ID and a SHA-256 of each durable batch
//! row's effective plan, keyed by job ID. The operator stores that document
//! as the project plan, so a second person approves exactly those digests.
//! Before running a leased mailbox, the agent recomputes the row's digest
//! and refuses (reporting a failed assignment) unless it still matches.
//!
//! A run renews its lease in the background. If renewal is refused, the
//! lease is gone (expired, revoked, reassigned, or the plan approval
//! changed): the agent cancels the local run and reports nothing, because a
//! fenced completion would be refused anyway.

use crate::controller::batch_admission::row_plan_sha256;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub(super) const PLAN_FORMAT: &str = "mailswiftsync.worker-plan";
pub(super) const PLAN_FORMAT_VERSION: u64 = 1;
const DEFAULT_POLL_SECONDS: u64 = 30;
const MAX_POLL_SECONDS: u64 = 3_600;
const MAX_ERROR_BACKOFF: Duration = Duration::from_secs(300);
const MAX_DETAIL_BYTES: usize = 4_096;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const RENEWAL_RESPONSE_MARGIN: Duration = Duration::from_secs(1);
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

pub(super) const USAGE: &str = "Usage:
  mailswiftsync control worker plan <state.db> [--project <ledger-project-id>]
  mailswiftsync control worker enroll --server <url> --enrollment-token-file <file> --credential-out <file> [--capability <name>]... [--ca-cert <pem>]
  mailswiftsync control worker run <state.db> --server <url> --credential-file <file> [--ca-cert <pem>] [--lease-seconds 300] [--poll-seconds 30] [--once] [--acknowledge-destination-loss] [--acknowledge-ambiguous-mailbox-identity] [--acknowledge-ambiguous-destination-case]";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Command {
    Plan {
        state: PathBuf,
        project: Option<String>,
    },
    Enroll {
        server: url::Url,
        token_file: PathBuf,
        credential_out: PathBuf,
        capabilities: Vec<String>,
        ca_cert: Option<PathBuf>,
    },
    Run {
        state: PathBuf,
        server: url::Url,
        credential_file: PathBuf,
        ca_cert: Option<PathBuf>,
        lease_seconds: i64,
        poll: Duration,
        once: bool,
        acknowledge_destination_loss: bool,
        acknowledge_ambiguous_mailbox_identity: bool,
        acknowledge_ambiguous_destination_case: bool,
    },
}

pub(super) fn parse(arguments: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut arguments = arguments.peekable();
    let action = arguments.next().ok_or(USAGE)?;
    let mut state = None;
    let mut options = std::collections::BTreeMap::<String, String>::new();
    let mut capabilities = Vec::new();
    let mut once = false;
    let mut acknowledge_destination_loss = false;
    let mut acknowledge_ambiguous_mailbox_identity = false;
    let mut acknowledge_ambiguous_destination_case = false;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--once" if !once => once = true,
            "--acknowledge-destination-loss" if !acknowledge_destination_loss => {
                acknowledge_destination_loss = true;
            }
            "--acknowledge-ambiguous-mailbox-identity"
                if !acknowledge_ambiguous_mailbox_identity =>
            {
                acknowledge_ambiguous_mailbox_identity = true;
            }
            "--acknowledge-ambiguous-destination-case"
                if !acknowledge_ambiguous_destination_case =>
            {
                acknowledge_ambiguous_destination_case = true;
            }
            "--capability" => capabilities.push(arguments.next().ok_or(USAGE)?),
            flag @ ("--project"
            | "--server"
            | "--enrollment-token-file"
            | "--credential-out"
            | "--credential-file"
            | "--ca-cert"
            | "--lease-seconds"
            | "--poll-seconds") => {
                let value = arguments.next().ok_or(USAGE)?;
                if options.insert(flag.to_owned(), value).is_some() {
                    return Err(format!("{flag} was given more than once"));
                }
            }
            flag if flag.starts_with("--") => {
                return Err(format!("unknown or repeated option {flag}\n{USAGE}"));
            }
            _ if state.is_none() => state = Some(PathBuf::from(argument)),
            _ => return Err(USAGE.into()),
        }
    }
    let allowed = |names: &[&str], flags_ok: bool| {
        let options_ok = options.keys().all(|key| names.contains(&key.as_str()));
        let flags_used = once
            || acknowledge_destination_loss
            || acknowledge_ambiguous_mailbox_identity
            || acknowledge_ambiguous_destination_case
            || !capabilities.is_empty();
        (options_ok && (flags_ok || !flags_used))
            .then_some(())
            .ok_or_else(|| {
                format!("an option does not apply to `control worker {action}`\n{USAGE}")
            })
    };
    match action.as_str() {
        "plan" => {
            allowed(&["--project"], false)?;
            Ok(Command::Plan {
                state: state.ok_or(USAGE)?,
                project: options.remove("--project"),
            })
        }
        "enroll" => {
            if state.is_some()
                || once
                || acknowledge_destination_loss
                || acknowledge_ambiguous_mailbox_identity
                || acknowledge_ambiguous_destination_case
            {
                return Err(USAGE.into());
            }
            allowed(
                &[
                    "--server",
                    "--enrollment-token-file",
                    "--credential-out",
                    "--ca-cert",
                ],
                true,
            )?;
            Ok(Command::Enroll {
                server: server_url(&options.remove("--server").ok_or(USAGE)?)?,
                token_file: options
                    .remove("--enrollment-token-file")
                    .ok_or(USAGE)?
                    .into(),
                credential_out: options.remove("--credential-out").ok_or(USAGE)?.into(),
                capabilities,
                ca_cert: options.remove("--ca-cert").map(PathBuf::from),
            })
        }
        "run" => {
            if !capabilities.is_empty() {
                return Err(USAGE.into());
            }
            allowed(
                &[
                    "--server",
                    "--credential-file",
                    "--ca-cert",
                    "--lease-seconds",
                    "--poll-seconds",
                ],
                true,
            )?;
            let lease_seconds = match options.remove("--lease-seconds") {
                None => super::workers::DEFAULT_LEASE_SECONDS,
                Some(value) => value
                    .parse::<i64>()
                    .ok()
                    .filter(|seconds| (30..=super::workers::MAX_LEASE_SECONDS).contains(seconds))
                    .ok_or_else(|| {
                        format!(
                            "--lease-seconds must be 30 to {}",
                            super::workers::MAX_LEASE_SECONDS
                        )
                    })?,
            };
            let poll_seconds = match options.remove("--poll-seconds") {
                None => DEFAULT_POLL_SECONDS,
                Some(value) => value
                    .parse::<u64>()
                    .ok()
                    .filter(|seconds| (1..=MAX_POLL_SECONDS).contains(seconds))
                    .ok_or_else(|| format!("--poll-seconds must be 1 to {MAX_POLL_SECONDS}"))?,
            };
            Ok(Command::Run {
                state: state.ok_or(USAGE)?,
                server: server_url(&options.remove("--server").ok_or(USAGE)?)?,
                credential_file: options.remove("--credential-file").ok_or(USAGE)?.into(),
                ca_cert: options.remove("--ca-cert").map(PathBuf::from),
                lease_seconds,
                poll: Duration::from_secs(poll_seconds),
                once,
                acknowledge_destination_loss,
                acknowledge_ambiguous_mailbox_identity,
                acknowledge_ambiguous_destination_case,
            })
        }
        _ => Err(USAGE.into()),
    }
}

/// The control-plane base URL. Bearer credentials cross it, so plain HTTP
/// is accepted only to a loopback address.
pub(super) fn server_url(value: &str) -> Result<url::Url, String> {
    let mut url =
        url::Url::parse(value).map_err(|_| format!("--server is not a valid URL: {value}"))?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => {
            return Err(
                "--server must use https: worker credentials would cross the network in plain text"
                    .into(),
            );
        }
        _ => return Err("--server must be an http(s) URL".into()),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("--server must not embed credentials".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("--server must not carry a query or fragment".into());
    }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

pub(super) fn run(command: Command) -> Result<(), String> {
    match command {
        Command::Plan { state, project } => {
            let plan = export_plan(&state, project.as_deref())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&plan).map_err(|error| error.to_string())?
            );
            Ok(())
        }
        Command::Enroll {
            server,
            token_file,
            credential_out,
            capabilities,
            ca_cert,
        } => {
            let token = crate::credentials::read_secret_file(&token_file)
                .map_err(|error| format!("enrollment token file refused: {error}"))?;
            let client = HttpControl::new(server, token.as_str().trim(), ca_cert.as_deref())?;
            let (worker_id, credential) = client.enroll(&capabilities)?;
            crate::credentials::write_secret_file(&credential_out, &credential).map_err(
                |error| {
                    format!(
                        "could not create {} (it must not exist yet): {error}",
                        credential_out.display()
                    )
                },
            )?;
            println!(
                "Enrolled worker {worker_id}; its credential is in {}",
                credential_out.display()
            );
            Ok(())
        }
        Command::Run {
            state,
            server,
            credential_file,
            ca_cert,
            lease_seconds,
            poll,
            once,
            acknowledge_destination_loss,
            acknowledge_ambiguous_mailbox_identity,
            acknowledge_ambiguous_destination_case,
        } => {
            let credential = crate::credentials::read_secret_file(&credential_file)
                .map_err(|error| format!("worker credential file refused: {error}"))?;
            let credential = credential.as_str().trim();
            if super::authn::TokenKind::of(credential) != Some(super::authn::TokenKind::Worker) {
                return Err("the credential file does not hold a worker credential".into());
            }
            let control = HttpControl::new(server, credential, ca_cert.as_deref())?;
            let executor = LedgerExecutor {
                state,
                acknowledge_destination_loss,
                acknowledge_ambiguous_mailbox_identity,
                acknowledge_ambiguous_destination_case,
            };
            let config = AgentConfig::new(lease_seconds);
            run_loop(&control, &executor, &config, poll, once)
        }
    }
}

/// The plan document for one ledger project's durable batch.
pub(super) fn export_plan(state: &Path, project: Option<&str>) -> Result<Value, String> {
    let store = crate::core::StateStore::open_readonly(state)
        .map_err(|error| format!("could not open {}: {error}", state.display()))?;
    let project = match project {
        Some(id) => store.project(id),
        None => store.latest_project(),
    }
    .map_err(|error| error.to_string())?
    .ok_or("the ledger has no such project")?;
    let mut mailboxes = serde_json::Map::new();
    store.queue_plan_scan(&project.id, |row| {
        mailboxes.insert(
            row.id,
            json!({
                "label": row.label,
                "plan_sha256": row_plan_sha256(row.config.as_deref(), row.row_overrides.as_deref()),
            }),
        );
        Ok(())
    })?;
    if mailboxes.is_empty() {
        return Err(format!(
            "project {} has no durable batch mailboxes; import and validate a batch first",
            project.id
        ));
    }
    Ok(json!({
        "format": PLAN_FORMAT,
        "format_version": PLAN_FORMAT_VERSION,
        "ledger_project_id": project.id,
        "ledger_project_name": project.name,
        "mailboxes": mailboxes,
    }))
}

/// What the approved plan says about one leased mailbox.
fn approved_digest<'a>(plan: &'a Value, job_id: &str) -> Result<(&'a str, &'a str), String> {
    if plan.get("format").and_then(Value::as_str) != Some(PLAN_FORMAT)
        || plan.get("format_version").and_then(Value::as_u64) != Some(PLAN_FORMAT_VERSION)
    {
        return Err(format!(
            "the approved plan is not a {PLAN_FORMAT} v{PLAN_FORMAT_VERSION} document; export it with `control worker plan`"
        ));
    }
    let project = plan
        .get("ledger_project_id")
        .and_then(Value::as_str)
        .ok_or("the approved plan names no ledger project")?;
    let digest = plan
        .get("mailboxes")
        .and_then(|mailboxes| mailboxes.get(job_id))
        .and_then(|mailbox| mailbox.get("plan_sha256"))
        .and_then(Value::as_str)
        .ok_or("the approved plan does not include this mailbox")?;
    Ok((project, digest))
}

/// One leased assignment, as the service sends it.
#[derive(Debug, Clone, Deserialize)]
pub(super) struct Leased {
    pub(super) assignment_id: String,
    pub(super) fencing_token: i64,
    pub(super) plan_revision: i64,
    pub(super) plan: Value,
    pub(super) mailbox: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ControlError {
    /// 409: this worker no longer holds the lease.
    LeaseLost,
    /// 401: the worker credential was refused (revoked or unknown).
    Unauthorized,
    Other(String),
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LeaseLost => formatter.write_str("the lease is no longer held"),
            Self::Unauthorized => formatter
                .write_str("the control plane refused the worker credential (revoked or unknown)"),
            Self::Other(message) => formatter.write_str(message),
        }
    }
}

/// The worker endpoints of the control plane.
pub(super) trait Control: Sync {
    fn lease(&self, seconds: i64) -> Result<Option<Leased>, ControlError>;
    fn renew(
        &self,
        assignment: &str,
        fencing_token: i64,
        seconds: i64,
        timeout: Duration,
    ) -> Result<(), ControlError>;
    fn complete(
        &self,
        assignment: &str,
        fencing_token: i64,
        outcome: &str,
        result: &Value,
    ) -> Result<(), ControlError>;
}

/// Local execution against the worker's ledger.
pub(super) trait Executor: Sync {
    /// Run one row to a verified terminal state. The executor rechecks this
    /// approved digest under the ledger lock before starting any migration.
    /// Raising `stop` cancels it; `safe_deadline` is before lease expiry by
    /// the termination margin.
    fn execute(
        &self,
        project: &str,
        job_id: &str,
        expected_plan_sha256: &str,
        safe_deadline: Instant,
        stop: &AtomicBool,
    ) -> Result<String, String>;
    /// Why the ledger cannot run a mailbox right now, if it cannot. Checked
    /// before leasing, so work this worker cannot start stays queued for
    /// another worker instead of being leased and reported as failed.
    fn unavailable(&self) -> Option<String> {
        None
    }
}

struct LedgerExecutor {
    state: PathBuf,
    acknowledge_destination_loss: bool,
    acknowledge_ambiguous_mailbox_identity: bool,
    acknowledge_ambiguous_destination_case: bool,
}

impl Executor for LedgerExecutor {
    fn unavailable(&self) -> Option<String> {
        // Probe and release at once; the run takes the lock for itself.
        match crate::process::acquire_instance_lock_classified(&self.state) {
            Ok(_lock) => None,
            Err(crate::process::InstanceLockError::Busy(_)) => Some(
                "another MailSwiftSync controller owns this ledger; run one worker agent per ledger"
                    .into(),
            ),
            Err(error) => Some(error.to_string()),
        }
    }

    fn execute(
        &self,
        project: &str,
        job_id: &str,
        expected_plan_sha256: &str,
        safe_deadline: Instant,
        stop: &AtomicBool,
    ) -> Result<String, String> {
        crate::headless::headless_worker_execute(
            &self.state,
            project,
            job_id,
            expected_plan_sha256,
            safe_deadline,
            self.acknowledge_destination_loss,
            self.acknowledge_ambiguous_mailbox_identity,
            self.acknowledge_ambiguous_destination_case,
            stop,
        )
    }
}

pub(super) struct AgentConfig {
    lease_seconds: i64,
    renew_every: Duration,
    completion_retries: u32,
    completion_backoff: Duration,
}

impl AgentConfig {
    pub(super) fn new(lease_seconds: i64) -> Self {
        Self {
            lease_seconds,
            // Three chances to renew before the lease runs out.
            renew_every: Duration::from_secs((lease_seconds / 3).max(1) as u64),
            completion_retries: 3,
            completion_backoff: Duration::from_secs(2),
        }
    }
}

/// What happened to one lease attempt.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Handled {
    Idle,
    /// The local ledger could not run work, so nothing was leased.
    Unavailable {
        reason: String,
    },
    Completed {
        assignment: String,
    },
    Failed {
        assignment: String,
        reason: String,
    },
    /// The lease was lost mid-run; the local run was cancelled and nothing
    /// was reported.
    LeaseLost {
        assignment: String,
    },
}

/// Lease one assignment, run it, and report the outcome.
pub(super) fn handle_one(
    control: &impl Control,
    executor: &impl Executor,
    config: &AgentConfig,
) -> Result<Handled, ControlError> {
    // The service starts the lease when it handles the request, so the
    // local clock starts before sending it. The local deadline can then only
    // fall before the service's, never after.
    if let Some(reason) = executor.unavailable() {
        return Ok(Handled::Unavailable { reason });
    }
    let requested = Instant::now();
    let Some(lease) = control.lease(config.lease_seconds)? else {
        return Ok(Handled::Idle);
    };
    let base = |detail: &str| {
        json!({
            "job_id": lease.mailbox,
            "plan_revision": lease.plan_revision,
            "detail": crate::truncate_utf8(detail, MAX_DETAIL_BYTES),
        })
    };
    // A transient failure here would discard a finished run's result and
    // leave the mailbox to run again after the lease expires, so retry a
    // few times; fencing makes a repeated completion harmless.
    let finish = |outcome: &str, detail: &str| -> Result<(), ControlError> {
        let result = base(detail);
        let mut attempt = 0;
        loop {
            match control.complete(&lease.assignment_id, lease.fencing_token, outcome, &result) {
                Err(ControlError::Other(message)) if attempt < config.completion_retries => {
                    attempt += 1;
                    eprintln!(
                        "Worker: could not report assignment {} ({message}); retrying",
                        lease.assignment_id
                    );
                    std::thread::sleep(config.completion_backoff * attempt);
                }
                answer => return answer,
            }
        }
    };
    let lost = || Handled::LeaseLost {
        assignment: lease.assignment_id.clone(),
    };
    let (project, approved_plan_sha256) = match check_binding(&lease) {
        Ok(binding) => binding,
        Err(reason) => {
            return match finish("failed", &format!("refused before starting: {reason}")) {
                Ok(()) => Ok(Handled::Failed {
                    assignment: lease.assignment_id.clone(),
                    reason,
                }),
                Err(ControlError::LeaseLost) => Ok(lost()),
                Err(error) => Err(error),
            };
        }
    };

    let safe_deadline = lease_safe_deadline(requested, config.lease_seconds);
    if Instant::now() >= safe_deadline {
        let reason = "the lease's safe execution window was consumed before the worker could start";
        return match finish("failed", &format!("refused before starting: {reason}")) {
            Ok(()) => Ok(Handled::Failed {
                assignment: lease.assignment_id.clone(),
                reason: reason.into(),
            }),
            Err(ControlError::LeaseLost) => Ok(lost()),
            Err(error) => Err(error),
        };
    }

    let stop = AtomicBool::new(false);
    let lease_lost = AtomicBool::new(false);
    let (done, finished) = crossbeam_channel::bounded::<()>(0);
    let (deadline_updates, deadline_rx) = crossbeam_channel::unbounded::<Instant>();
    let (outcome, reported) = std::thread::scope(|scope| {
        scope.spawn(|| {
            watch_lease_deadline(
                safe_deadline,
                &deadline_rx,
                &finished,
                &stop,
                &lease_lost,
                &lease.assignment_id,
            )
        });
        scope.spawn(|| {
            keep_renewing(
                control,
                config,
                &lease,
                safe_deadline,
                &deadline_updates,
                &finished,
                &stop,
                &lease_lost,
            )
        });
        let outcome = executor.execute(
            &project,
            &lease.mailbox,
            &approved_plan_sha256,
            safe_deadline,
            &stop,
        );
        // Keep the lease alive until the service acknowledges the result:
        // completion retries must not outlast a lease that stopped renewing
        // when the run ended, or a finished run becomes an expired lease.
        let reported = (!lease_lost.load(Ordering::SeqCst)).then(|| match &outcome {
            Ok(detail) => finish("completed", detail),
            Err(detail) => finish("failed", detail),
        });
        drop(done);
        (outcome, reported)
    });
    // An acknowledged completion settles the assignment even if a renewal
    // raced it and was refused because the lease had just ended.
    let Some(reported) = reported else {
        return Ok(lost());
    };
    match reported {
        Ok(()) => Ok(match outcome {
            Ok(_) => Handled::Completed {
                assignment: lease.assignment_id.clone(),
            },
            Err(reason) => Handled::Failed {
                assignment: lease.assignment_id.clone(),
                reason,
            },
        }),
        Err(ControlError::LeaseLost) => Ok(lost()),
        Err(error) => Err(error),
    }
}

/// Extract the approved binding. The local digest check happens later, under
/// the exclusive ledger lock held by the executor, immediately before work.
fn check_binding(lease: &Leased) -> Result<(String, String), String> {
    let (project, approved) = approved_digest(&lease.plan, &lease.mailbox)?;
    Ok((project.to_owned(), approved.to_owned()))
}

/// Leave time for the executor to stop its engine before the service lease
/// expires. Longer leases retain at most five seconds; short test leases keep
/// one sixth of their duration as the termination margin.
fn lease_termination_margin(lease_seconds: i64) -> Duration {
    Duration::from_secs((lease_seconds.max(0) as u64 / 6).clamp(1, 5))
}

fn lease_safe_deadline(requested: Instant, lease_seconds: i64) -> Instant {
    let lease = Duration::from_secs(lease_seconds.max(0) as u64);
    requested + lease.saturating_sub(lease_termination_margin(lease_seconds))
}

/// Renew the lease until the run finishes. A refused renewal, or failing to
/// renew before the lease would have expired, raises `stop`.
// This thread entrypoint intentionally receives its control channels and
// atomics separately so the deadline watchdog and renewal worker share them.
#[allow(clippy::too_many_arguments)]
fn keep_renewing(
    control: &impl Control,
    config: &AgentConfig,
    lease: &Leased,
    mut safe_deadline: Instant,
    deadline_updates: &crossbeam_channel::Sender<Instant>,
    finished: &crossbeam_channel::Receiver<()>,
    stop: &AtomicBool,
    lease_lost: &AtomicBool,
) {
    let give_up = |reason: &str| {
        eprintln!(
            "Worker: stopping assignment {}: {reason}",
            lease.assignment_id
        );
        lease_lost.store(true, Ordering::SeqCst);
        stop.store(true, Ordering::SeqCst);
    };
    loop {
        match finished.recv_timeout(config.renew_every) {
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
        }
        let attempted = Instant::now();
        let timeout = safe_deadline
            .saturating_duration_since(attempted)
            .saturating_sub(RENEWAL_RESPONSE_MARGIN);
        if timeout.is_zero() {
            return give_up("the lease reached its safe-stop deadline");
        }
        match control.renew(
            &lease.assignment_id,
            lease.fencing_token,
            config.lease_seconds,
            timeout,
        ) {
            Ok(()) => {
                safe_deadline = lease_safe_deadline(attempted, config.lease_seconds);
                let _ = deadline_updates.send(safe_deadline);
            }
            Err(error @ (ControlError::LeaseLost | ControlError::Unauthorized)) => {
                return give_up(&error.to_string());
            }
            Err(ControlError::Other(message)) => {
                eprintln!(
                    "Worker: could not renew assignment {} ({message}); retrying",
                    lease.assignment_id
                );
                if Instant::now() + config.renew_every >= safe_deadline {
                    return give_up("the lease could not be renewed before the safe-stop deadline");
                }
            }
        }
    }
}

/// Independent monotonic watchdog. It can raise `stop` while the renewal
/// thread is blocked in DNS, TLS, or the HTTP response body.
fn watch_lease_deadline(
    mut deadline: Instant,
    updates: &crossbeam_channel::Receiver<Instant>,
    finished: &crossbeam_channel::Receiver<()>,
    stop: &AtomicBool,
    lease_lost: &AtomicBool,
    assignment: &str,
) {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            eprintln!("Worker: stopping assignment {assignment}: lease safe-stop deadline reached");
            lease_lost.store(true, Ordering::SeqCst);
            stop.store(true, Ordering::SeqCst);
            return;
        }
        crossbeam_channel::select! {
            recv(finished) -> _ => return,
            recv(updates) -> update => match update {
                Ok(next) if Instant::now() < deadline => deadline = next,
                Ok(_) => {
                    eprintln!("Worker: stopping assignment {assignment}: lease safe-stop deadline reached");
                    lease_lost.store(true, Ordering::SeqCst);
                    stop.store(true, Ordering::SeqCst);
                    return;
                }
                Err(_) => return,
            },
            default(remaining) => {
                eprintln!("Worker: stopping assignment {assignment}: lease safe-stop deadline reached");
                lease_lost.store(true, Ordering::SeqCst);
                stop.store(true, Ordering::SeqCst);
                return;
            }
        }
    }
}

fn run_loop(
    control: &impl Control,
    executor: &impl Executor,
    config: &AgentConfig,
    poll: Duration,
    once: bool,
) -> Result<(), String> {
    let mut failures = 0_u32;
    loop {
        let wait = match handle_one(control, executor, config) {
            Ok(handled) => {
                failures = 0;
                match &handled {
                    Handled::Idle => {}
                    Handled::Unavailable { reason } => {
                        eprintln!("Worker: not leasing: {reason}");
                    }
                    Handled::Completed { assignment } => {
                        eprintln!("Worker: assignment {assignment} completed");
                    }
                    Handled::Failed { assignment, reason } => {
                        eprintln!("Worker: assignment {assignment} failed: {reason}");
                    }
                    Handled::LeaseLost { assignment } => {
                        eprintln!(
                            "Worker: lost the lease on assignment {assignment}; the local run was cancelled and not reported"
                        );
                    }
                }
                if once {
                    return Ok(());
                }
                match handled {
                    Handled::Idle | Handled::Unavailable { .. } => poll,
                    _ => Duration::ZERO,
                }
            }
            Err(ControlError::Unauthorized) => {
                return Err(ControlError::Unauthorized.to_string());
            }
            Err(error) => {
                if once {
                    return Err(error.to_string());
                }
                failures = failures.saturating_add(1);
                let backoff = poll
                    .saturating_mul(1 << failures.min(8))
                    .min(MAX_ERROR_BACKOFF);
                eprintln!(
                    "Worker: control plane request failed ({error}); retrying in {}s",
                    backoff.as_secs()
                );
                backoff
            }
        };
        std::thread::sleep(wait);
    }
}

/// The control plane over HTTP(S).
struct HttpControl {
    client: reqwest::blocking::Client,
    base: url::Url,
    bearer: Zeroizing<String>,
}

/// An HTTP client for the control plane. The bearer credential goes only
/// to the configured service: no ambient proxy and no redirects.
pub(super) fn http_client(ca_cert: Option<&Path>) -> Result<reqwest::blocking::Client, String> {
    let mut builder = reqwest::blocking::Client::builder()
        .use_rustls_tls()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(HTTP_TIMEOUT)
        .timeout(HTTP_TIMEOUT)
        .user_agent(concat!("MailSwiftSync-worker/", env!("CARGO_PKG_VERSION")));
    if let Some(path) = ca_cert {
        let pem = std::fs::read(path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        let certificate = reqwest::Certificate::from_pem(&pem)
            .map_err(|error| format!("{} is not a PEM certificate: {error}", path.display()))?;
        builder = builder.add_root_certificate(certificate);
    }
    builder
        .build()
        .map_err(|error| format!("could not prepare the HTTP client: {error}"))
}

impl HttpControl {
    fn new(base: url::Url, bearer: &str, ca_cert: Option<&Path>) -> Result<Self, String> {
        Ok(Self {
            client: http_client(ca_cert)?,
            base,
            bearer: Zeroizing::new(bearer.to_owned()),
        })
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value, ControlError> {
        self.post_with_timeout(path, body, HTTP_TIMEOUT)
    }

    fn post_with_timeout(
        &self,
        path: &str,
        body: &Value,
        timeout: Duration,
    ) -> Result<Value, ControlError> {
        let url = self
            .base
            .join(path)
            .map_err(|error| ControlError::Other(error.to_string()))?;
        let response = self
            .client
            .post(url)
            .timeout(timeout.max(Duration::from_millis(1)))
            .bearer_auth(self.bearer.as_str())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .map_err(|error| ControlError::Other(format!("request failed: {error}")))?;
        let status = response.status().as_u16();
        // Responses are small JSON documents; bound the read regardless.
        let mut text = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(response, MAX_RESPONSE_BYTES),
            &mut text,
        )
        .map_err(|error| ControlError::Other(format!("could not read the response: {error}")))?;
        let body: Value = serde_json::from_slice(&text).unwrap_or(Value::Null);
        match status {
            200..=299 => Ok(body),
            401 => Err(ControlError::Unauthorized),
            409 => Err(ControlError::LeaseLost),
            _ => Err(ControlError::Other(format!(
                "the control plane answered {status}: {}",
                body.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no detail")
            ))),
        }
    }

    fn enroll(&self, capabilities: &[String]) -> Result<(String, Zeroizing<String>), String> {
        let body = match self.post("v1/worker/enroll", &json!({ "capabilities": capabilities })) {
            Ok(body) => body,
            Err(ControlError::Unauthorized) => {
                return Err(
                    "the enrollment token was refused (already used, expired, or unknown)".into(),
                );
            }
            Err(error) => return Err(error.to_string()),
        };
        let credential = body
            .get("credential")
            .and_then(Value::as_str)
            .ok_or("the control plane returned no worker credential")?;
        let worker = body
            .pointer("/worker/id")
            .and_then(Value::as_str)
            .unwrap_or("(unknown)");
        Ok((worker.to_owned(), Zeroizing::new(credential.to_owned())))
    }
}

impl Control for HttpControl {
    fn lease(&self, seconds: i64) -> Result<Option<Leased>, ControlError> {
        let body = self.post("v1/worker/lease", &json!({ "lease_seconds": seconds }))?;
        match body.get("lease") {
            None | Some(Value::Null) => Ok(None),
            Some(lease) => serde_json::from_value(lease.clone())
                .map(Some)
                .map_err(|error| ControlError::Other(format!("malformed lease: {error}"))),
        }
    }

    fn renew(
        &self,
        assignment: &str,
        fencing_token: i64,
        seconds: i64,
        timeout: Duration,
    ) -> Result<(), ControlError> {
        self.post_with_timeout(
            &format!("v1/worker/assignments/{assignment}/renew"),
            &json!({ "fencing_token": fencing_token, "lease_seconds": seconds }),
            timeout,
        )
        .map(drop)
    }

    fn complete(
        &self,
        assignment: &str,
        fencing_token: i64,
        outcome: &str,
        result: &Value,
    ) -> Result<(), ControlError> {
        self.post(
            &format!("v1/worker/assignments/{assignment}/complete"),
            &json!({ "fencing_token": fencing_token, "outcome": outcome, "result": result }),
        )
        .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::super::store::{Actor, Store};
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    fn strings(values: &[&str]) -> impl Iterator<Item = String> {
        values
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn parses_worker_commands_and_refuses_plain_http_off_loopback() {
        assert_eq!(
            parse(strings(&["plan", "s.db"])).unwrap(),
            Command::Plan {
                state: "s.db".into(),
                project: None
            }
        );
        let Command::Run {
            server,
            lease_seconds,
            poll,
            once,
            acknowledge_ambiguous_mailbox_identity,
            acknowledge_ambiguous_destination_case,
            ..
        } = parse(strings(&[
            "run",
            "s.db",
            "--server",
            "http://127.0.0.1:9470",
            "--credential-file",
            "c",
            "--once",
            "--acknowledge-ambiguous-mailbox-identity",
            "--acknowledge-ambiguous-destination-case",
        ]))
        .unwrap()
        else {
            panic!("expected run");
        };
        assert_eq!(server.as_str(), "http://127.0.0.1:9470/");
        assert_eq!(lease_seconds, super::super::workers::DEFAULT_LEASE_SECONDS);
        assert_eq!(poll, Duration::from_secs(DEFAULT_POLL_SECONDS));
        assert!(once);
        assert!(acknowledge_ambiguous_mailbox_identity);
        assert!(acknowledge_ambiguous_destination_case);
        assert!(
            parse(strings(&[
                "run",
                "s.db",
                "--server",
                "https://control.msp.example/base",
                "--credential-file",
                "c",
            ]))
            .is_ok()
        );
        for refused in [
            &[
                "run",
                "s.db",
                "--server",
                "http://control.msp.example",
                "--credential-file",
                "c",
            ][..],
            &[
                "run",
                "s.db",
                "--server",
                "https://u:p@control.msp.example",
                "--credential-file",
                "c",
            ],
            &[
                "run",
                "s.db",
                "--server",
                "ftp://127.0.0.1",
                "--credential-file",
                "c",
            ],
            &[
                "run",
                "s.db",
                "--server",
                "https://h.example",
                "--credential-file",
                "c",
                "--lease-seconds",
                "10",
            ],
            &[
                "run",
                "s.db",
                "--server",
                "https://h.example",
                "--credential-file",
                "c",
                "--capability",
                "x",
            ],
            &["run", "s.db", "--credential-file", "c"],
            &["plan", "s.db", "--once"],
            &["plan", "s.db", "--server", "https://h.example"],
            &[
                "enroll",
                "s.db",
                "--server",
                "https://h.example",
                "--enrollment-token-file",
                "t",
                "--credential-out",
                "c",
            ],
            &["bogus", "s.db"],
        ] {
            assert!(parse(strings(refused)).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn row_digests_cover_both_fields_unambiguously() {
        let digests = [
            row_plan_sha256(Some("ab"), Some("c")),
            row_plan_sha256(Some("a"), Some("bc")),
            row_plan_sha256(Some("abc"), None),
            row_plan_sha256(Some("abc"), Some("")),
            row_plan_sha256(None, Some("abc")),
        ];
        let distinct = digests.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(distinct.len(), digests.len());
        assert_eq!(digests[0], row_plan_sha256(Some("ab"), Some("c")));
        assert_eq!(digests[0].len(), 64);
    }

    fn batch_ledger() -> (PathBuf, String, Vec<String>) {
        let directory = std::env::temp_dir().join(format!("mss-agent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let path = directory.join("state.db");
        let store = crate::core::StateStore::open(&path).unwrap();
        let rows = (0..2)
            .map(|index| {
                let user = format!("user{index}@example.test");
                let config =
                    format!("destination_host = \"new.example\"\ndestination_user = \"{user}\"\n");
                crate::core::QueueInsert {
                    source_mailbox: user.clone(),
                    destination_mailbox: user.clone(),
                    destination_identity: crate::core::destination_identity_from_parts(
                        &user,
                        &user,
                        "new.example",
                        "",
                        "",
                    ),
                    config,
                    batch_plan_config: None,
                    row_overrides: None,
                    facts: crate::core::QueueRowFacts {
                        label: format!("Row {index}"),
                        ..Default::default()
                    },
                }
            })
            .collect::<Vec<_>>();
        let (project, ids) = store
            .create_batch_queue("queue", "old.example", "new.example", &rows)
            .unwrap();
        (path, project.id, ids)
    }

    #[test]
    fn plan_documents_bind_each_local_row_and_detect_changes() {
        let (path, project, ids) = batch_ledger();
        let plan = export_plan(&path, None).unwrap();
        assert_eq!(plan["format"], PLAN_FORMAT);
        assert_eq!(plan["ledger_project_id"], project.as_str());
        assert_eq!(plan["mailboxes"][&ids[1]]["label"], "Row 1");
        // The control plane accepts it: no credential-like field names.
        super::super::store::validate_plan(&plan).unwrap();
        assert_eq!(export_plan(&path, Some(&project)).unwrap(), plan);
        assert!(export_plan(&path, Some("missing")).is_err());

        let lease = |mailbox: &str, plan: Value| Leased {
            assignment_id: "asg_1".into(),
            fencing_token: 1,
            plan_revision: 1,
            plan,
            mailbox: mailbox.into(),
        };
        assert_eq!(
            check_binding(&lease(&ids[0], plan.clone())).unwrap().0,
            project
        );
        assert!(check_binding(&lease("not-a-row", plan.clone())).is_err());
        let mut other_project = plan.clone();
        other_project["ledger_project_id"] = json!("elsewhere");
        assert_eq!(
            check_binding(&lease(&ids[0], other_project)).unwrap().0,
            "elsewhere",
            "the lock-held local ledger check rejects projects absent from this worker"
        );
        let mut old_format = plan.clone();
        old_format["format_version"] = json!(0);
        assert!(check_binding(&lease(&ids[0], old_format)).is_err());

        // The approved digest is passed into the lock-held execution check.
        let approved = check_binding(&lease(&ids[0], plan.clone())).unwrap().1;
        let rows = crate::core::StateStore::open_readonly(&path)
            .unwrap()
            .queue_plans(&project, &[ids[0].clone()])
            .unwrap();
        assert_eq!(
            row_plan_sha256(rows[0].config.as_deref(), rows[0].row_overrides.as_deref()),
            approved
        );
        // A local plan edit after approval is detected by the locked
        // execution check (headless::verify_worker_plan_digest).
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE mailbox_jobs SET row_overrides='changed' WHERE id=?1",
                [&ids[0]],
            )
            .unwrap();
        let refused = crate::headless::verify_worker_plan_digest(
            &crate::core::StateStore::open_readonly(&path).unwrap(),
            &project,
            &ids[0],
            &approved,
        )
        .unwrap_err();
        assert!(
            refused.contains("differs from the approved plan"),
            "{refused}"
        );
        assert!(check_binding(&lease(&ids[1], plan)).is_ok());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// A scripted control plane recording what the agent sent.
    #[derive(Default)]
    struct FakeControl {
        lease: Mutex<Option<Leased>>,
        renew_answer: Mutex<Option<ControlError>>,
        renewals: AtomicUsize,
        renew_timeout: Mutex<Option<Duration>>,
        completions: Mutex<Vec<(String, Value)>>,
        failing_completions: AtomicUsize,
        /// Hold the successful report until this many renewals happened,
        /// so a renewal test does not depend on scheduler timing.
        renewals_before_success: AtomicUsize,
    }

    impl Control for FakeControl {
        fn lease(&self, _: i64) -> Result<Option<Leased>, ControlError> {
            Ok(self.lease.lock().unwrap().take())
        }
        fn renew(&self, _: &str, _: i64, _: i64, timeout: Duration) -> Result<(), ControlError> {
            self.renewals.fetch_add(1, Ordering::SeqCst);
            *self.renew_timeout.lock().unwrap() = Some(timeout);
            match self.renew_answer.lock().unwrap().take() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }
        fn complete(
            &self,
            _: &str,
            _: i64,
            outcome: &str,
            result: &Value,
        ) -> Result<(), ControlError> {
            if self
                .failing_completions
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                return Err(ControlError::Other("connection reset".into()));
            }
            let wanted = self.renewals_before_success.load(Ordering::SeqCst);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while self.renewals.load(Ordering::SeqCst) < wanted
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.completions
                .lock()
                .unwrap()
                .push((outcome.to_owned(), result.clone()));
            Ok(())
        }
    }

    /// Runs until stopped (or returns at once), recording what it ran.
    struct FakeExecutor {
        digest: Option<String>,
        runs: AtomicUsize,
        wait_for_stop: bool,
        outcome: Result<String, String>,
    }

    impl Executor for FakeExecutor {
        fn execute(
            &self,
            _: &str,
            _: &str,
            expected_digest: &str,
            safe_deadline: Instant,
            stop: &AtomicBool,
        ) -> Result<String, String> {
            if self.digest.as_deref() != Some(expected_digest) {
                return Err("the local plan differs from the approved plan".into());
            }
            if Instant::now() >= safe_deadline {
                return Err("the safe execution window expired".into());
            }
            if stop.load(Ordering::SeqCst) {
                return Err(crate::headless::STOPPED_BEFORE_COMPLETION.into());
            }
            self.runs.fetch_add(1, Ordering::SeqCst);
            if self.wait_for_stop {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !stop.load(Ordering::SeqCst) {
                    assert!(Instant::now() < deadline, "the agent never raised stop");
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Err(crate::headless::STOPPED_BEFORE_COMPLETION.into());
            }
            self.outcome.clone()
        }
    }

    fn approved_plan(digest: &str) -> Value {
        json!({
            "format": PLAN_FORMAT,
            "format_version": PLAN_FORMAT_VERSION,
            "ledger_project_id": "local-project",
            "ledger_project_name": "Move",
            "mailboxes": { "job-1": { "label": "Mailbox 1", "plan_sha256": digest } },
        })
    }

    fn leased(digest: &str) -> Leased {
        Leased {
            assignment_id: "asg_1".into(),
            fencing_token: 7,
            plan_revision: 2,
            plan: approved_plan(digest),
            mailbox: "job-1".into(),
        }
    }

    fn fast() -> AgentConfig {
        AgentConfig {
            lease_seconds: 300,
            renew_every: Duration::from_millis(10),
            completion_retries: 3,
            completion_backoff: Duration::from_millis(1),
        }
    }

    #[test]
    fn a_worker_whose_ledger_is_owned_elsewhere_leases_nothing() {
        struct Busy;
        impl Executor for Busy {
            fn execute(
                &self,
                _: &str,
                _: &str,
                _: &str,
                _: Instant,
                _: &AtomicBool,
            ) -> Result<String, String> {
                panic!("nothing is leased, so nothing runs")
            }
            fn unavailable(&self) -> Option<String> {
                Some("owned elsewhere".into())
            }
        }
        let control = FakeControl::default();
        *control.lease.lock().unwrap() = Some(leased("d1"));
        assert_eq!(
            handle_one(&control, &Busy, &fast()).unwrap(),
            Handled::Unavailable {
                reason: "owned elsewhere".into()
            }
        );
        assert!(
            control.lease.lock().unwrap().is_some(),
            "the assignment stays queued for another worker"
        );
        assert!(control.completions.lock().unwrap().is_empty());
    }

    #[test]
    fn the_ledger_executor_reports_a_ledger_another_controller_holds() {
        let directory =
            std::env::temp_dir().join(format!("mss-agent-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let executor = LedgerExecutor {
            state: directory.join("state.db"),
            acknowledge_destination_loss: false,
            acknowledge_ambiguous_mailbox_identity: false,
            acknowledge_ambiguous_destination_case: false,
        };
        assert_eq!(executor.unavailable(), None);
        let held = crate::process::acquire_instance_lock(&executor.state).unwrap();
        let reason = executor.unavailable().unwrap();
        assert!(reason.contains("one worker agent per ledger"), "{reason}");
        drop(held);
        assert_eq!(executor.unavailable(), None, "the probe released its lock");
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn the_lease_is_renewed_until_the_completion_is_acknowledged() {
        let control = FakeControl::default();
        *control.lease.lock().unwrap() = Some(leased("d1"));
        // Two refused reports with 40 ms and 80 ms backoffs, then a report
        // that is accepted only once three renewals have happened (bounded
        // at 10 s). A slow CI scheduler can stretch the backoffs but cannot
        // make renewal stop while the agent is still reporting.
        control.failing_completions.store(2, Ordering::SeqCst);
        control.renewals_before_success.store(3, Ordering::SeqCst);
        let executor = FakeExecutor {
            digest: Some("d1".into()),
            runs: AtomicUsize::new(0),
            wait_for_stop: false,
            outcome: Ok("verified".into()),
        };
        let config = AgentConfig {
            completion_backoff: Duration::from_millis(40),
            ..fast()
        };
        assert!(matches!(
            handle_one(&control, &executor, &config).unwrap(),
            Handled::Completed { .. }
        ));
        assert_eq!(control.completions.lock().unwrap().len(), 1);
        // The run itself returns at once, so these renewals all happened
        // while the agent was still reporting.
        let renewals = control.renewals.load(Ordering::SeqCst);
        assert!(renewals >= 3, "only {renewals} renewals while reporting");
        assert!(
            control.renew_timeout.lock().unwrap().unwrap() < Duration::from_secs(300),
            "renewal request timeout must end before the lease's safe-stop deadline"
        );
    }

    #[test]
    fn a_matching_assignment_runs_and_reports_its_outcome() {
        for (outcome, reported) in [
            (Ok::<_, String>("verified".to_owned()), "completed"),
            (Err("engine failed".to_owned()), "failed"),
        ] {
            let control = FakeControl::default();
            *control.lease.lock().unwrap() = Some(leased("d1"));
            let executor = FakeExecutor {
                digest: Some("d1".into()),
                runs: AtomicUsize::new(0),
                wait_for_stop: false,
                outcome,
            };
            let handled = handle_one(&control, &executor, &fast()).unwrap();
            assert!(matches!(
                (&handled, reported),
                (Handled::Completed { .. }, "completed") | (Handled::Failed { .. }, "failed")
            ));
            assert_eq!(executor.runs.load(Ordering::SeqCst), 1);
            let completions = control.completions.lock().unwrap();
            assert_eq!(completions.len(), 1);
            assert_eq!(completions[0].0, reported);
            assert_eq!(completions[0].1["job_id"], "job-1");
            assert_eq!(completions[0].1["plan_revision"], 2);
        }
        let control = FakeControl::default();
        let idle = FakeExecutor {
            digest: None,
            runs: AtomicUsize::new(0),
            wait_for_stop: false,
            outcome: Ok(String::new()),
        };
        assert_eq!(handle_one(&control, &idle, &fast()).unwrap(), Handled::Idle);
    }

    #[test]
    fn a_transient_reporting_failure_is_retried() {
        let control = FakeControl::default();
        *control.lease.lock().unwrap() = Some(leased("d1"));
        control.failing_completions.store(2, Ordering::SeqCst);
        let executor = FakeExecutor {
            digest: Some("d1".into()),
            runs: AtomicUsize::new(0),
            wait_for_stop: false,
            outcome: Ok("verified".into()),
        };
        assert!(matches!(
            handle_one(&control, &executor, &fast()).unwrap(),
            Handled::Completed { .. }
        ));
        assert_eq!(control.completions.lock().unwrap().len(), 1);

        *control.lease.lock().unwrap() = Some(leased("d1"));
        control.failing_completions.store(10, Ordering::SeqCst);
        assert!(matches!(
            handle_one(&control, &executor, &fast()),
            Err(ControlError::Other(_))
        ));
    }

    #[test]
    fn a_plan_changed_after_approval_read_is_rejected_before_engine_start() {
        for local in [Some("other".to_owned()), None] {
            let control = FakeControl::default();
            *control.lease.lock().unwrap() = Some(leased("approved"));
            let executor = FakeExecutor {
                digest: local,
                runs: AtomicUsize::new(0),
                wait_for_stop: false,
                outcome: Ok(String::new()),
            };
            assert!(matches!(
                handle_one(&control, &executor, &fast()).unwrap(),
                Handled::Failed { .. }
            ));
            assert_eq!(executor.runs.load(Ordering::SeqCst), 0);
            let completions = control.completions.lock().unwrap();
            assert_eq!(completions[0].0, "failed");
            assert!(
                completions[0].1["detail"]
                    .as_str()
                    .unwrap()
                    .contains("local plan differs from the approved plan")
            );
        }
    }

    #[test]
    fn losing_the_lease_stops_the_run_and_reports_nothing() {
        for refusal in [ControlError::LeaseLost, ControlError::Unauthorized] {
            let control = FakeControl::default();
            *control.lease.lock().unwrap() = Some(leased("d1"));
            *control.renew_answer.lock().unwrap() = Some(refusal);
            let executor = FakeExecutor {
                digest: Some("d1".into()),
                runs: AtomicUsize::new(0),
                wait_for_stop: true,
                outcome: Ok(String::new()),
            };
            assert_eq!(
                handle_one(&control, &executor, &fast()).unwrap(),
                Handled::LeaseLost {
                    assignment: "asg_1".into()
                }
            );
            assert!(control.completions.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn deadline_watchdog_stops_while_the_renewal_call_is_blocked() {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let lease_lost = std::sync::Arc::new(AtomicBool::new(false));
        let (finished_tx, finished_rx) = crossbeam_channel::bounded::<()>(0);
        let (updates_tx, updates_rx) = crossbeam_channel::unbounded::<Instant>();
        let (renew_started_tx, renew_started_rx) = crossbeam_channel::bounded::<()>(0);
        let (release_renewal_tx, release_renewal_rx) = crossbeam_channel::bounded::<()>(0);
        let renewal = std::thread::spawn(move || {
            renew_started_tx.send(()).unwrap();
            release_renewal_rx.recv().unwrap();
        });
        renew_started_rx.recv().unwrap();
        let safe_deadline = Instant::now() + Duration::from_millis(80);
        let stop_watch = std::sync::Arc::clone(&stop);
        let lost_watch = std::sync::Arc::clone(&lease_lost);
        let watchdog = std::thread::spawn({
            let assignment = "asg-watchdog".to_owned();
            move || {
                watch_lease_deadline(
                    safe_deadline,
                    &updates_rx,
                    &finished_rx,
                    &stop_watch,
                    &lost_watch,
                    &assignment,
                )
            }
        });
        let wait_until = safe_deadline + Duration::from_millis(200);
        while !stop.load(Ordering::SeqCst) && Instant::now() < wait_until {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            stop.load(Ordering::SeqCst),
            "watchdog failed to stop the run"
        );
        assert!(lease_lost.load(Ordering::SeqCst));
        release_renewal_tx.send(()).unwrap();
        drop(finished_tx);
        drop(updates_tx);
        renewal.join().unwrap();
        watchdog.join().unwrap();
    }

    #[test]
    fn a_slow_lease_request_cannot_start_engine_after_safe_window() {
        struct SlowLease(FakeControl);
        impl Control for SlowLease {
            fn lease(&self, seconds: i64) -> Result<Option<Leased>, ControlError> {
                std::thread::sleep(Duration::from_millis(1_100));
                self.0.lease(seconds)
            }
            fn renew(
                &self,
                assignment: &str,
                fencing_token: i64,
                seconds: i64,
                timeout: Duration,
            ) -> Result<(), ControlError> {
                self.0.renew(assignment, fencing_token, seconds, timeout)
            }
            fn complete(
                &self,
                assignment: &str,
                fencing_token: i64,
                outcome: &str,
                result: &Value,
            ) -> Result<(), ControlError> {
                self.0.complete(assignment, fencing_token, outcome, result)
            }
        }
        let control = SlowLease(FakeControl::default());
        *control.0.lease.lock().unwrap() = Some(leased("approved"));
        let executor = FakeExecutor {
            digest: Some("approved".into()),
            runs: AtomicUsize::new(0),
            wait_for_stop: false,
            outcome: Ok("verified".into()),
        };
        let config = AgentConfig {
            lease_seconds: 2,
            renew_every: Duration::from_millis(100),
            ..fast()
        };
        assert!(matches!(
            handle_one(&control, &executor, &config).unwrap(),
            Handled::Failed { .. }
        ));
        assert_eq!(executor.runs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unreachable_renewals_stop_the_run_before_the_lease_expires() {
        struct Unreachable(FakeControl);
        impl Control for Unreachable {
            fn lease(&self, seconds: i64) -> Result<Option<Leased>, ControlError> {
                self.0.lease(seconds)
            }
            fn renew(&self, _: &str, _: i64, _: i64, _: Duration) -> Result<(), ControlError> {
                Err(ControlError::Other("connection refused".into()))
            }
            fn complete(&self, a: &str, f: i64, o: &str, r: &Value) -> Result<(), ControlError> {
                self.0.complete(a, f, o, r)
            }
        }
        let control = Unreachable(FakeControl::default());
        *control.0.lease.lock().unwrap() = Some(leased("d1"));
        let executor = FakeExecutor {
            digest: Some("d1".into()),
            runs: AtomicUsize::new(0),
            wait_for_stop: true,
            outcome: Ok(String::new()),
        };
        // A short test lease retains a one-second termination margin. The
        // failed renewal is abandoned before the safe-stop deadline.
        let config = AgentConfig {
            lease_seconds: 3,
            renew_every: Duration::from_secs(1),
            ..fast()
        };
        let started = Instant::now();
        assert!(matches!(
            handle_one(&control, &executor, &config).unwrap(),
            Handled::LeaseLost { .. }
        ));
        let stopped = started.elapsed();
        assert!(stopped >= Duration::from_secs(1), "{stopped:?}");
        assert!(stopped < Duration::from_secs(2), "{stopped:?}");
        assert!(control.0.completions.lock().unwrap().is_empty());
    }

    #[test]
    fn the_agent_completes_a_real_lease_over_http() {
        let store = Store::in_memory();
        let password = super::super::authn::test_secret();
        let admin_id = store
            .bootstrap_administrator("admin@msp.example", "Admin", &password)
            .unwrap();
        let admin = Actor {
            request_id: "test",
            label: format!("user:{admin_id}"),
        };
        let editor = Actor {
            request_id: "test",
            label: "user:usr_editor".into(),
        };
        let tenant = store.create_tenant("Acme", &admin).unwrap().id;
        // The service only stores plans with a well-formed SHA-256 digest.
        let digest = "d1".repeat(32);
        let project = store
            .create_project(&tenant, "Move", &approved_plan(&digest), &editor)
            .unwrap();
        store
            .approve_project(
                &tenant,
                &project.id,
                project.plan_revision,
                &admin_id,
                &admin,
            )
            .unwrap();
        store
            .create_assignments(&tenant, &project.id, &["job-1".into()], &admin)
            .unwrap();
        let (enrollment, _) = store
            .create_enrollment(&tenant, "agent-1", 10, &admin)
            .unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let context = std::sync::Arc::new(super::super::api::Context { store, oidc: None });
        let server_context = std::sync::Arc::clone(&context);
        std::thread::spawn(move || {
            super::super::server::serve(
                listener,
                server_context,
                None,
                super::super::server::DEFAULT_MAX_CONNECTIONS,
            )
        });
        let base = server_url(&format!("http://{address}")).unwrap();

        let (_, credential) = HttpControl::new(base.clone(), &enrollment, None)
            .unwrap()
            .enroll(&["imapsync".into()])
            .unwrap();
        let control = HttpControl::new(base.clone(), &credential, None).unwrap();
        let executor = FakeExecutor {
            digest: Some(digest),
            runs: AtomicUsize::new(0),
            wait_for_stop: false,
            outcome: Ok("verified".into()),
        };
        assert!(matches!(
            handle_one(&control, &executor, &fast()).unwrap(),
            Handled::Completed { .. }
        ));
        assert_eq!(
            handle_one(&control, &executor, &fast()).unwrap(),
            Handled::Idle
        );
        let [assignment] = &context
            .store
            .assignments(&tenant, &project.id, None, 10)
            .unwrap()[..]
        else {
            panic!("one assignment");
        };
        assert_eq!(assignment.state, "completed");
        assert_eq!(assignment.result.as_ref().unwrap()["detail"], "verified");

        // A user credential is not a worker credential.
        let refused = HttpControl::new(base, "mss_w_unknown", None).unwrap();
        assert!(matches!(
            refused.lease(300),
            Err(ControlError::Unauthorized)
        ));
    }

    /// The stand-in for a transfer in the lease-loss drill: a real child
    /// process that runs until the agent stops it, as the engine would.
    #[cfg(unix)]
    struct StandInEngine {
        digest: String,
        pid_file: PathBuf,
    }

    #[cfg(unix)]
    impl Executor for StandInEngine {
        fn execute(
            &self,
            _: &str,
            _: &str,
            expected_digest: &str,
            safe_deadline: Instant,
            stop: &AtomicBool,
        ) -> Result<String, String> {
            if self.digest != expected_digest || Instant::now() >= safe_deadline {
                return Err("the approved plan or safe execution window changed".into());
            }
            let mut engine = std::process::Command::new("sleep")
                .arg("600")
                .spawn()
                .map_err(|error| error.to_string())?;
            std::fs::write(&self.pid_file, engine.id().to_string())
                .map_err(|error| error.to_string())?;
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = engine.kill();
            let _ = engine.wait();
            Err(crate::headless::STOPPED_BEFORE_COMPLETION.into())
        }
    }

    /// Kills what the drill started even when an assertion fails, so a
    /// failing run leaves no agent or engine behind.
    #[cfg(unix)]
    struct DrillProcesses {
        agent: std::process::Child,
        pid_file: PathBuf,
    }

    #[cfg(unix)]
    impl Drop for DrillProcesses {
        fn drop(&mut self) {
            let _ = self.agent.kill();
            let _ = self.agent.wait();
            if let Some(pid) = std::fs::read_to_string(&self.pid_file)
                .ok()
                .and_then(|pid| pid.trim().parse::<libc::pid_t>().ok())
            {
                // SAFETY: the pid is the stand-in engine this drill started.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            if let Some(directory) = self.pid_file.parent() {
                let _ = std::fs::remove_dir_all(directory);
            }
        }
    }

    /// Subprocess half of the lease-loss drill below: the real agent loop,
    /// over HTTP, running the stand-in engine until the parent kills it.
    /// Without the parent's settings it does nothing.
    #[cfg(unix)]
    #[test]
    fn lease_drill_child_agent() {
        let Ok(server) = std::env::var("MAILSWIFTSYNC_LEASE_DRILL_SERVER") else {
            return;
        };
        let setting =
            |name: &str| std::env::var(name).expect("the drill parent supplies its settings");
        let control = HttpControl::new(
            server_url(&server).unwrap(),
            &setting("MAILSWIFTSYNC_LEASE_DRILL_CREDENTIAL"),
            None,
        )
        .unwrap();
        let executor = StandInEngine {
            digest: setting("MAILSWIFTSYNC_LEASE_DRILL_DIGEST"),
            pid_file: setting("MAILSWIFTSYNC_LEASE_DRILL_ENGINE_PID").into(),
        };
        // Renew every second so the parent sees renewals stop promptly.
        let config = AgentConfig {
            lease_seconds: 30,
            renew_every: Duration::from_secs(1),
            completion_retries: 3,
            completion_backoff: Duration::from_millis(100),
        };
        let outcome = run_loop(
            &control,
            &executor,
            &config,
            Duration::from_millis(200),
            true,
        );
        panic!("the drill parent kills this agent mid-run, but it returned {outcome:?}");
    }

    /// Lease-loss drill with real processes: the control service over HTTP,
    /// the agent loop in a child process, and an engine that outlives it.
    /// The agent is SIGKILLed mid-run, as when its host crashes. The lease
    /// must stay with the dead worker until it expires, then wait for an
    /// operator; the dead worker's token must stay refused, and only a
    /// requeue hands the mailbox to another worker, under a higher token.
    #[cfg(unix)]
    #[test]
    fn a_killed_worker_leaves_its_lease_for_reconciliation() {
        let store = Store::in_memory();
        let password = super::super::authn::test_secret();
        let admin_id = store
            .bootstrap_administrator("admin@msp.example", "Admin", &password)
            .unwrap();
        let admin = Actor {
            request_id: "drill",
            label: format!("user:{admin_id}"),
        };
        let editor = Actor {
            request_id: "drill",
            label: "user:usr_editor".into(),
        };
        let tenant = store.create_tenant("Acme", &admin).unwrap().id;
        let digest = "d1".repeat(32);
        let project = store
            .create_project(&tenant, "Move", &approved_plan(&digest), &editor)
            .unwrap();
        store
            .approve_project(
                &tenant,
                &project.id,
                project.plan_revision,
                &admin_id,
                &admin,
            )
            .unwrap();
        store
            .create_assignments(&tenant, &project.id, &["job-1".into()], &admin)
            .unwrap();
        let (dead_enrollment, _) = store
            .create_enrollment(&tenant, "crashes", 10, &admin)
            .unwrap();
        let (spare_enrollment, _) = store
            .create_enrollment(&tenant, "takes-over", 10, &admin)
            .unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let context = std::sync::Arc::new(super::super::api::Context { store, oidc: None });
        let server_context = std::sync::Arc::clone(&context);
        std::thread::spawn(move || {
            super::super::server::serve(
                listener,
                server_context,
                None,
                super::super::server::DEFAULT_MAX_CONNECTIONS,
            )
        });
        let base = server_url(&format!("http://{address}")).unwrap();
        let enroll = |token: &str| {
            HttpControl::new(base.clone(), token, None)
                .unwrap()
                .enroll(&["imapsync".into()])
                .unwrap()
                .1
        };
        let dead_credential = enroll(&dead_enrollment);
        let spare = HttpControl::new(base.clone(), &enroll(&spare_enrollment), None).unwrap();
        let assignment = || {
            let [assignment] = &context
                .store
                .assignments(&tenant, &project.id, None, 10)
                .unwrap()[..]
            else {
                panic!("one assignment");
            };
            assignment.clone()
        };

        let directory =
            std::env::temp_dir().join(format!("mss-lease-drill-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let pid_file = directory.join("engine.pid");
        let agent = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli::control::agent::tests::lease_drill_child_agent",
                "--nocapture",
            ])
            .env("MAILSWIFTSYNC_LEASE_DRILL_SERVER", base.as_str())
            .env(
                "MAILSWIFTSYNC_LEASE_DRILL_CREDENTIAL",
                dead_credential.as_str(),
            )
            .env("MAILSWIFTSYNC_LEASE_DRILL_DIGEST", &digest)
            .env("MAILSWIFTSYNC_LEASE_DRILL_ENGINE_PID", &pid_file)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut processes = DrillProcesses {
            agent,
            pid_file: pid_file.clone(),
        };
        let wait_for = |what: &str, condition: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !condition() {
                assert!(Instant::now() < deadline, "timed out waiting until {what}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        let engine_pid = || {
            std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|pid| pid.trim().parse::<libc::pid_t>().ok())
        };
        // SAFETY: signal 0 only checks that the process exists.
        let alive = |pid: libc::pid_t| unsafe { libc::kill(pid, 0) } == 0;

        // The agent leases the mailbox, starts its engine, and renews.
        wait_for("the agent started its engine", &|| engine_pid().is_some());
        let leased = assignment();
        assert_eq!(leased.state, "leased");
        let first_expiry = leased.lease_expires_at.unwrap();
        wait_for("the agent renewed its lease", &|| {
            assignment().lease_expires_at.unwrap() > first_expiry
        });

        // The host crashes: the agent dies, its engine keeps running.
        processes.agent.kill().unwrap();
        processes.agent.wait().unwrap();
        let engine = engine_pid().unwrap();
        std::thread::sleep(Duration::from_millis(1_500));
        let last_expiry = assignment().lease_expires_at.unwrap();
        std::thread::sleep(Duration::from_secs(3));
        let orphaned = assignment();
        assert_eq!(orphaned.state, "leased");
        assert_eq!(
            orphaned.lease_expires_at,
            Some(last_expiry),
            "nothing renews a dead worker's lease"
        );
        assert!(alive(engine), "the stand-in engine outlives its agent");
        // A live lease is never handed out, whatever became of its worker.
        assert!(spare.lease(30).unwrap().is_none());

        // The 30-second lease and the 60-second grace pass.
        context
            .store
            .lock()
            .execute(
                "UPDATE assignments SET lease_expires_at=?2 WHERE id=?1",
                rusqlite::params![
                    orphaned.id,
                    super::super::store::now() - super::super::workers::REASSIGN_GRACE_SECONDS - 1
                ],
            )
            .unwrap();
        // Nothing hands an expired lease to another worker either: the
        // dead worker's engine may still be writing.
        assert!(spare.lease(30).unwrap().is_none());
        assert_eq!(assignment().state, "needs_reconciliation");
        let dead = HttpControl::new(base.clone(), &dead_credential, None).unwrap();
        let late =
            json!({ "job_id": "job-1", "plan_revision": orphaned.plan_revision, "detail": "late" });
        assert!(matches!(
            dead.complete(&orphaned.id, orphaned.fencing_token, "completed", &late),
            Err(ControlError::LeaseLost)
        ));
        assert!(matches!(
            dead.renew(
                &orphaned.id,
                orphaned.fencing_token,
                30,
                Duration::from_secs(1),
            ),
            Err(ControlError::LeaseLost)
        ));

        // The operator stops the old engine, then requeues the mailbox.
        // SAFETY: `engine` is the stand-in engine this test started.
        unsafe { libc::kill(engine, libc::SIGKILL) };
        wait_for("the old engine stopped", &|| !alive(engine));
        context
            .store
            .requeue_assignment(
                &tenant,
                &project.id,
                &orphaned.id,
                "crashed worker's engine confirmed stopped",
                &admin,
            )
            .unwrap();
        let handed_over = spare
            .lease(30)
            .unwrap()
            .expect("the requeued mailbox is leased");
        assert_eq!(handed_over.assignment_id, orphaned.id);
        assert!(handed_over.fencing_token > orphaned.fencing_token);
        let result = json!({ "job_id": "job-1", "plan_revision": orphaned.plan_revision, "detail": "verified" });
        spare
            .complete(
                &handed_over.assignment_id,
                handed_over.fencing_token,
                "completed",
                &result,
            )
            .unwrap();
        assert!(matches!(
            dead.complete(&orphaned.id, orphaned.fencing_token, "failed", &late),
            Err(ControlError::LeaseLost)
        ));
        let finished = assignment();
        assert_eq!(finished.state, "completed");
        assert_eq!(finished.result.unwrap()["detail"], "verified");
        drop(processes);
    }
}
