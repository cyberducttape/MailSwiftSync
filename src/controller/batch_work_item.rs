//! Per-mailbox batch execution worker.

use super::batch::BatchExecutionMode;
use super::batch_worker::{OAuthRefreshLocks, rate_domain_path};
use super::pass_provenance::{record_pass_verification, transfer_pass_intent, verified_folders};
use super::rate_domains::{Admission, DomainKey, RateDomainLimiter, RateDomainPath, failure_sides};
use crate::{
    Event, StreamOutcome,
    bulk_import::BulkJob,
    controller::failure::{ClassifiedFailure, FailureClass},
    core,
    credentials::CleanupGuard,
    imap_probe::{SidedProbeError, fresh_dual_imaps_readiness},
    process::ProcessLaunchLimiter,
    runner::{
        MessageVerificationResult, ResolvedImapsyncIdentity, RunContext, TerminalEvidenceSource,
        message_verification_enabled, message_verification_limitation,
        persist_engine_identity_before_launch, run_dovecot_destination_preflight,
        run_dovecot_verification, run_imap_message_verification, run_streaming,
        send_reliable_event, terminal_evidence_source, validate_dovecot_checkpoint_context,
    },
    verification::ImapsyncOutputProfile,
};
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

const JOB_FINISHED_ACK_TIMEOUT: Duration = Duration::from_secs(5);

fn successful_batch_detail(
    form: &crate::Form,
    delta_required: bool,
    verification_failure: Option<&str>,
    verification_evidence_recorded: bool,
) -> String {
    if delta_required {
        "Dovecot reports that another delta pass is required".into()
    } else if form.dry_run {
        "process completed".into()
    } else if let Some(reason) = verification_failure {
        crate::controller::failure::incomplete_verification_detail(reason)
    } else if !verification_evidence_recorded {
        crate::controller::failure::completed_without_verification_detail(
            message_verification_limitation(form),
        )
    } else {
        "process completed".into()
    }
}

/// Classify an attempt failure once, against the provider of the endpoint
/// the diagnostic names. Do not guess the source provider when an engine
/// diagnostic does not identify which endpoint emitted it: provider-specific
/// signatures stay disabled until side attribution is explicit.
fn classify_attempt_failure(form: &crate::Form, error: &str) -> ClassifiedFailure {
    ClassifiedFailure::attributed(error, failure_sides(error), |side| {
        form.endpoint_provider(side)
    })
}

/// Classify a failure whose endpoint is already known.
fn classify_sided_failure(
    form: &crate::Form,
    side: crate::imap_probe::MailSide,
    error: &str,
) -> ClassifiedFailure {
    ClassifiedFailure::attributed(error, vec![side], |side| form.endpoint_provider(side))
}

fn mail_side_label(side: crate::imap_probe::MailSide) -> &'static str {
    match side {
        crate::imap_probe::MailSide::Source => "source",
        crate::imap_probe::MailSide::Destination => "destination",
    }
}

/// Redact one mailbox's secrets from controller-generated text. Errors can
/// carry upstream content (provider responses, OAuth `error_description`),
/// so nothing leaves a batch worker for the journal, the ledger, or stderr
/// without passing through this boundary.
pub(crate) fn redact_child_text(form: &crate::Form, text: &str) -> String {
    crate::ui::redact_secrets(
        text,
        [
            form.source_password.as_str(),
            form.destination_password.as_str(),
        ],
    )
}

/// Deliver a presentation line for one batch child through the redaction
/// boundary.
fn send_run_line(
    tx: &mpsc::SyncSender<Event>,
    form: &crate::Form,
    run_id: &str,
    job_id: &str,
    text: String,
) {
    let _ = tx.send(Event::RunLine {
        run_id: run_id.to_owned(),
        job_id: job_id.to_owned(),
        text: redact_child_text(form, &text),
    });
}

pub(crate) fn send_job_finished(
    tx: &mpsc::SyncSender<Event>,
    job_id: String,
    child_run_id: String,
    state: String,
    detail: String,
    credential_fingerprint: Option<String>,
) -> Result<(), String> {
    let (reply, acknowledgement) = mpsc::sync_channel(1);
    send_reliable_event(
        tx,
        Event::JobFinished {
            job_id,
            child_run_id,
            state,
            detail,
            credential_fingerprint,
            reply,
        },
    )?;
    acknowledgement
        .recv_timeout(JOB_FINISHED_ACK_TIMEOUT)
        .map_err(|error| format!("durable JobFinished acknowledgement was lost: {error}"))?
}

struct BatchTerminalTransition<'a> {
    tx: &'a mpsc::SyncSender<Event>,
    terminal_jobs: &'a Arc<Mutex<HashSet<usize>>>,
    index: usize,
    job_id: String,
    child_run_id: String,
    job_state: &'a str,
    run_state: &'a str,
    detail: String,
    credential_fingerprint: Option<String>,
}

fn persist_batch_terminal_state(transition: BatchTerminalTransition<'_>) {
    let BatchTerminalTransition {
        tx,
        terminal_jobs,
        index,
        job_id,
        child_run_id,
        job_state,
        run_state,
        detail,
        credential_fingerprint,
    } = transition;
    let _ = send_reliable_event(
        tx,
        Event::JobState {
            job_id: job_id.clone(),
            child_run_id: child_run_id.clone(),
            state: job_state.to_owned(),
        },
    );
    if let Err(error) = send_job_finished(
        tx,
        job_id,
        child_run_id,
        run_state.to_owned(),
        detail,
        credential_fingerprint,
    ) {
        eprintln!("durable batch terminal event delivery failed: {error}");
    } else if let Ok(mut terminal) = terminal_jobs.lock() {
        terminal.insert(index);
    }
}

/// Tell the operator which rate domains a capacity failure paused.
fn report_cooldowns(
    tx: &mpsc::SyncSender<Event>,
    limiter: &RateDomainLimiter,
    penalized: Vec<(DomainKey, std::time::Instant)>,
) {
    for (domain, until) in penalized {
        let (current_limit, configured_limit, consecutive_failures) =
            limiter.telemetry_snapshot(&domain).unwrap_or((1, 1, 0));
        let _ = tx.try_send(Event::ProviderCooldown {
            domain: domain.label(),
            provider: domain.provider(),
            endpoint: domain.endpoint().map(str::to_owned),
            until,
            current_limit,
            configured_limit,
            consecutive_failures,
        });
    }
}

fn adapt_launch_rate(
    limiter: &ProcessLaunchLimiter,
    penalized: &[(DomainKey, std::time::Instant)],
) {
    let domains = penalized
        .iter()
        .map(|(domain, _)| domain.clone())
        .collect::<Vec<_>>();
    limiter.observe_capacity_failure_for(&domains);
}

/// Shared, immutable inputs for running scheduled mailbox attempts.
/// Bounded pool of verification-only work. With it, a mailbox whose transfer
/// finished hands its transfer slot back before the independent verification
/// scan, so long scans do not hold transfer capacity.
pub(crate) struct VerificationGate {
    limit: usize,
    active: Mutex<usize>,
    available: std::sync::Condvar,
}

impl VerificationGate {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            active: Mutex::new(0),
            available: std::sync::Condvar::new(),
        }
    }

    fn acquire(&self, cancel: &AtomicBool) -> Result<VerificationPermit<'_>, String> {
        let unavailable = || "verification pool is unavailable".to_owned();
        let mut active = self.active.lock().map_err(|_| unavailable())?;
        while *active >= self.limit {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled by operator before verification".to_owned());
            }
            active = self
                .available
                .wait_timeout(active, Duration::from_millis(100))
                .map_err(|_| unavailable())?
                .0;
        }
        *active += 1;
        Ok(VerificationPermit { gate: self })
    }
}

struct VerificationPermit<'a> {
    gate: &'a VerificationGate,
}

impl Drop for VerificationPermit<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.gate.active.lock() {
            *active = active.saturating_sub(1);
        }
        self.gate.available.notify_one();
    }
}

/// The transfer-phase admission of one attempt, which the attempt may hand
/// back to the scheduler before verification.
struct TransferPhase {
    admission: Option<Admission>,
    limiter: Arc<RateDomainLimiter>,
    gate: Option<Arc<VerificationGate>>,
}

impl TransferPhase {
    /// With a verification pool, credit the finished transfer to the provider
    /// limiter, release its transfer slot, and wait for a verification
    /// permit. Without one, verification keeps the transfer slot (the
    /// qualified default).
    fn enter_verification(
        &mut self,
        cancel: &AtomicBool,
    ) -> Result<Option<VerificationPermit<'_>>, String> {
        let Some(gate) = self.gate.as_deref() else {
            return Ok(None);
        };
        if let Some(admission) = self.admission.take() {
            self.limiter.observe_success(&admission);
        }
        gate.acquire(cancel).map(Some)
    }
}

pub(crate) struct BatchAttemptRunner {
    pub(crate) concurrency: usize,
    pub(crate) mode: BatchExecutionMode,
    pub(crate) retry_count: usize,
    pub(crate) tx: mpsc::SyncSender<Event>,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) failed: Arc<AtomicBool>,
    pub(crate) terminal_jobs: Arc<Mutex<HashSet<usize>>>,
    pub(crate) launch_limiter: Arc<ProcessLaunchLimiter>,
    pub(crate) provider_limiter: Arc<RateDomainLimiter>,
    pub(crate) batch_project_id: String,
    pub(crate) batch_run_id: String,
    pub(crate) resolved_imapsync: Arc<std::collections::HashMap<String, ResolvedImapsyncIdentity>>,
    pub(crate) oauth_refresh_locks: OAuthRefreshLocks,
    pub(crate) verification_state_path: Option<std::path::PathBuf>,
    pub(crate) diagnostic_logger: Option<Arc<crate::DiagnosticLogger>>,
    /// Present when the batch runs verification in its own worker pool.
    pub(crate) verification_gate: Option<Arc<VerificationGate>>,
    /// Counts one account's messages after a dry run; tests replace it.
    pub(crate) capacity_probe: AccountProbe,
}

pub(crate) type AccountProbe =
    fn(&crate::Form, crate::imap_probe::MailSide) -> Result<core::ServerCapabilities, String>;

/// One mailbox job and the progress it carries between scheduled attempts.
/// The scheduler owns it while it waits; a worker owns it only while an
/// admitted attempt runs.
pub(crate) struct MailboxTask {
    pub(crate) index: usize,
    job_id: String,
    child_run_id: String,
    checkpoint: Option<String>,
    label: String,
    form: crate::Form,
    pub(crate) rate_path: RateDomainPath,
    /// Next attempt number, starting at zero.
    attempt: usize,
    /// The job banner and engine identity have been emitted.
    introduced: bool,
    imapsync_output_profile: ImapsyncOutputProfile,
    claimed: bool,
    transfer_attempt_number: u32,
    verification_failure: Option<String>,
    /// Why the job could not be prepared from its durable plan.
    preparation_error: Option<String>,
    /// A retry deadline left by an earlier run; the scheduler holds the task
    /// until then.
    pub(crate) resume_at: Option<std::time::Instant>,
}

impl MailboxTask {
    pub(crate) fn new(
        index: usize,
        job_id: String,
        child_run_id: String,
        checkpoint: Option<String>,
        job: &BulkJob,
    ) -> Self {
        let form = job.form();
        let rate_path = rate_domain_path(&form);
        Self {
            index,
            job_id,
            child_run_id,
            checkpoint,
            label: job.label.clone(),
            form,
            rate_path,
            attempt: 0,
            introduced: false,
            imapsync_output_profile: ImapsyncOutputProfile::Unknown,
            claimed: false,
            transfer_attempt_number: 0,
            verification_failure: None,
            preparation_error: None,
            resume_at: None,
        }
    }

    /// A job whose plan or credentials could not be prepared. Its first
    /// attempt settles it as failed without contacting any server.
    pub(crate) fn unpreparable(
        index: usize,
        job_id: String,
        child_run_id: String,
        error: String,
    ) -> Self {
        let form = crate::Form::default();
        let rate_path = rate_domain_path(&form);
        Self {
            index,
            job_id,
            child_run_id,
            checkpoint: None,
            label: String::new(),
            form,
            rate_path,
            attempt: 0,
            introduced: false,
            imapsync_output_profile: ImapsyncOutputProfile::Unknown,
            claimed: false,
            transfer_attempt_number: 0,
            verification_failure: None,
            preparation_error: Some(error),
            resume_at: None,
        }
    }
}

/// What one admitted attempt left for the scheduler to do.
pub(crate) enum AttemptOutcome {
    /// The job reached a terminal state, or its controller is gone.
    Finished,
    /// A transient failure: park the task until `delay` passes, then seek
    /// admission again. The attempt's rate-domain slots are already released.
    Retry {
        task: Box<MailboxTask>,
        delay: Duration,
    },
}

#[derive(Debug)]
struct CredentialRefreshFailure {
    side: crate::imap_probe::MailSide,
    message: String,
    typed: Option<crate::oauth_refresh::OAuthRefreshError>,
}

fn classify_credential_refresh_failure(
    form: &crate::migration_plan::Form,
    failure: &CredentialRefreshFailure,
) -> ClassifiedFailure {
    if let Some(error) = failure.typed.as_ref() {
        ClassifiedFailure::oauth_refresh(error, failure.side, form.endpoint_provider(failure.side))
    } else {
        classify_sided_failure(form, failure.side, &failure.message)
    }
}

fn refresh_worker_credentials(
    form: &mut crate::migration_plan::Form,
    locks: &OAuthRefreshLocks,
) -> Result<(), CredentialRefreshFailure> {
    if form.source_password.is_empty() && !form.profile.source_credential_id.trim().is_empty() {
        form.load_keyring_password(true)
            .map_err(|message| CredentialRefreshFailure {
                side: crate::imap_probe::MailSide::Source,
                message,
                typed: None,
            })?;
    }
    if form.destination_password.is_empty()
        && !form.profile.destination_credential_id.trim().is_empty()
    {
        form.load_keyring_password(false)
            .map_err(|message| CredentialRefreshFailure {
                side: crate::imap_probe::MailSide::Destination,
                message,
                typed: None,
            })?;
    }
    let refreshes = [
        (
            crate::imap_probe::MailSide::Source,
            true,
            form.profile.source_auth.clone(),
            form.profile.source_oauth_refresh_credential_id.clone(),
        ),
        (
            crate::imap_probe::MailSide::Destination,
            false,
            form.profile.destination_auth.clone(),
            form.profile.destination_oauth_refresh_credential_id.clone(),
        ),
    ];
    for (side, source, auth, refresh_id) in refreshes {
        if auth != "oauth2" || refresh_id.trim().is_empty() {
            continue;
        }
        let refresh_lock = {
            let mut lock_map = locks.lock().map_err(|_| CredentialRefreshFailure {
                side,
                message: "OAuth refresh lock registry was poisoned".to_owned(),
                typed: None,
            })?;
            lock_map
                .entry(refresh_id.trim().to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = refresh_lock.lock().map_err(|_| CredentialRefreshFailure {
            side,
            message: "OAuth refresh lock was poisoned".to_owned(),
            typed: None,
        })?;
        form.refresh_oauth_access_token_typed(source)
            .map_err(|error| CredentialRefreshFailure {
                side,
                message: error.to_string(),
                typed: Some(error),
            })?;
    }
    Ok(())
}

/// Refresh credentials immediately before authentication, but do not continue
/// into authentication if cancellation arrived while a bounded OAuth request
/// was in flight. The HTTP exchange itself has a finite request deadline; this
/// boundary prevents its completion from launching work after cancellation.
enum CancellablePreparation<T, E> {
    Ready(T),
    Failed(E),
    Cancelled { failure: Option<E> },
}

fn run_cancellable_preparation<T, E>(
    cancel: &AtomicBool,
    prepare: impl FnOnce() -> Result<T, E>,
) -> CancellablePreparation<T, E> {
    if cancel.load(Ordering::Acquire) {
        return CancellablePreparation::Cancelled { failure: None };
    }
    let result = prepare();
    if cancel.load(Ordering::Acquire) {
        return CancellablePreparation::Cancelled {
            failure: result.err(),
        };
    }
    match result {
        Ok(value) => CancellablePreparation::Ready(value),
        Err(error) => CancellablePreparation::Failed(error),
    }
}

fn refresh_credentials_before_auth(
    form: &mut crate::migration_plan::Form,
    locks: &OAuthRefreshLocks,
    cancel: &AtomicBool,
    refresh: impl FnOnce(
        &mut crate::migration_plan::Form,
        &OAuthRefreshLocks,
    ) -> Result<(), CredentialRefreshFailure>,
) -> CancellablePreparation<(), CredentialRefreshFailure> {
    run_cancellable_preparation(cancel, || refresh(form, locks))
}

enum BatchClaimError {
    Rejected(String),
    Cancelled,
    /// The project is on hold; the mailbox stays as it is.
    Held(String),
    ControllerUnavailable,
}

/// Wait for the reducer's durable claim decision before starting a process.
/// A disconnected event channel is distinct from an operator rejection: the
/// worker can no longer report a terminal transition in that case.
fn claim_batch_job(
    tx: &mpsc::SyncSender<Event>,
    project_id: &str,
    job_id: &str,
    parent_run_id: &str,
    child_run_id: &str,
    cancel: &AtomicBool,
) -> Result<(), BatchClaimError> {
    // Cancellation before dispatch must not create a durable claim. Once the
    // request is sent, always consume the reducer's acknowledgement before
    // settling cancellation: returning early could leave a committed claim
    // without an execution owner.
    if cancel.load(Ordering::Acquire) {
        return Err(BatchClaimError::Cancelled);
    }
    let (reply, response) = mpsc::sync_channel(1);
    tx.send(Event::ClaimBatch {
        project_id: project_id.to_owned(),
        job_id: job_id.to_owned(),
        parent_run_id: parent_run_id.to_owned(),
        child_run_id: child_run_id.to_owned(),
        reply,
    })
    .map_err(|_| BatchClaimError::ControllerUnavailable)?;

    loop {
        match response.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(())) if cancel.load(Ordering::Acquire) => {
                return Err(BatchClaimError::Cancelled);
            }
            Ok(Ok(())) => return Ok(()),
            Ok(Err(_)) if cancel.load(Ordering::Acquire) => {
                return Err(BatchClaimError::Cancelled);
            }
            Ok(Err(crate::controller::ClaimRefusal::Held(reason))) => {
                return Err(BatchClaimError::Held(reason));
            }
            Ok(Err(crate::controller::ClaimRefusal::Rejected(error))) => {
                return Err(BatchClaimError::Rejected(error));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(BatchClaimError::Rejected(
                    "durable claim response was lost".to_owned(),
                ));
            }
        }
    }
}

struct BatchAttemptContext<'a> {
    form: &'a crate::Form,
    checkpoint: Option<String>,
    concurrency: usize,
    live: bool,
    index: usize,
    job_id: String,
    child_run_id: String,
    project_id: String,
    tx: mpsc::SyncSender<Event>,
    cancel: Arc<AtomicBool>,
    imapsync_output_profile: ImapsyncOutputProfile,
    verification_state_path: Option<std::path::PathBuf>,
    diagnostic_logger: Option<Arc<crate::DiagnosticLogger>>,
    oauth_refresh_locks: &'a OAuthRefreshLocks,
    transfer_attempt_number: &'a mut u32,
    verification_failure: &'a mut Option<String>,
    verification_evidence_recorded: &'a mut bool,
    launch_limiter: &'a ProcessLaunchLimiter,
    launch_path: &'a RateDomainPath,
    transfer_phase: &'a mut TransferPhase,
}

/// Prepare and execute a single engine attempt, then collect engine-specific
/// evidence. Retry policy and durable job transitions deliberately stay with
/// the outer mailbox coordinator.
fn run_prepared_batch_attempt(context: BatchAttemptContext<'_>) -> Result<StreamOutcome, String> {
    let BatchAttemptContext {
        form,
        checkpoint,
        concurrency,
        live,
        index,
        job_id,
        child_run_id,
        project_id,
        tx,
        cancel,
        imapsync_output_profile,
        verification_state_path,
        diagnostic_logger,
        oauth_refresh_locks,
        transfer_attempt_number,
        verification_failure,
        verification_evidence_recorded,
        launch_limiter,
        launch_path,
        transfer_phase,
    } = context;
    let prepared = form.validated_plan().and_then(|plan| {
        plan.prepared_command_with_throttle_divisor_and_checkpoint(
            concurrency,
            checkpoint.as_deref(),
        )
    });
    match prepared {
        Ok(command) => {
            let transfer_pass = live.then(|| {
                transfer_pass_intent(
                    form,
                    &command.executable,
                    &command.args,
                    &command.cleanup,
                    checkpoint.as_deref(),
                )
            });
            let mut cleanup_guard = CleanupGuard::new(command.cleanup.clone());
            let verification = command.verification.clone();
            let prefix = format!("[{}] ", index + 1);
            let secrets = [
                form.source_password.clone(),
                form.destination_password.clone(),
            ];
            let checkpoint_validation = if !form.dry_run
                && form.engine() == core::Engine::Dovecot
                && let Some(saved_checkpoint) = checkpoint.as_deref()
            {
                match core::dovecot_checkpoint_context(saved_checkpoint) {
                    Some(context) => validate_dovecot_checkpoint_context(
                        &verification,
                        &[],
                        &form.source_password,
                        context,
                        &tx,
                        &cancel,
                        Duration::from_secs(form.profile.migration_timeout_hours * 60 * 60),
                        &prefix,
                        &child_run_id,
                        &job_id,
                    ),
                    None => Err(
                        "saved Dovecot checkpoint has no UIDVALIDITY context; refusing resume"
                            .into(),
                    ),
                }
            } else {
                Ok(())
            };
            let result = checkpoint_validation.and_then(|()| {
                *transfer_attempt_number = transfer_attempt_number.saturating_add(1);
                run_streaming(RunContext {
                    executable: &command.executable,
                    args: &command.args,
                    env: &command.env,
                    tx: &tx,
                    run_id: &child_run_id,
                    job_id: &job_id,
                    project_id: &project_id,
                    prefix: &prefix,
                    cancel: &cancel,
                    secrets: &secrets,
                    timeout: Duration::from_secs(
                        form.profile.migration_timeout_hours * 60 * 60,
                    ),
                    dovecot_exit_two_is_delta: form.engine() == core::Engine::Dovecot
                        && !form.dry_run,
                    imapsync_output_profile,
                    diagnostic_logger: diagnostic_logger.clone(),
                    attempt_number: *transfer_attempt_number,
                    transfer_pass: transfer_pass.as_ref(),
                    launch_limiter: Some((launch_limiter, launch_path)),
                    endpoint_providers: form.endpoint_providers(),
                })
            })
            .and_then(|stream| {
                let verifies = !form.dry_run
                    && (form.engine() == core::Engine::Dovecot
                        || (form.engine() == core::Engine::ImapSync
                            && message_verification_enabled(form)));
                let _verification_permit = if verifies {
                    transfer_phase.enter_verification(&cancel)?
                } else {
                    None
                };
                if !form.dry_run
                    && form.engine() == core::Engine::ImapSync
                    && message_verification_enabled(form)
                {
                    let mut verification_form = form.clone();
                    let refresh_result = refresh_worker_credentials(
                        &mut verification_form,
                        oauth_refresh_locks,
                    )
                    .map_err(|failure| {
                        crate::runner::ImapVerificationError::from(failure.message)
                    });
                    let verification_result = refresh_result.and_then(|()| {
                        run_imap_message_verification(
                            &verification_form,
                            &job_id,
                            &child_run_id,
                            &cancel,
                            verification_state_path
                                .as_deref()
                                .map(|path| core::durable_stage_path(path, &job_id))
                                .as_deref(),
                        )
                    });
                    match verification_result {
                        Ok(MessageVerificationResult {
                            evidence,
                            mismatches,
                            folders,
                        }) => {
                            record_pass_verification(
                                &tx,
                                &child_run_id,
                                &job_id,
                                *transfer_attempt_number,
                                &evidence,
                                verified_folders(&project_id, &folders),
                            )
                            .map_err(|error| format!("pass verification record failed: {error}"))?;
                            send_reliable_event(&tx, Event::BatchEvidence {
                                job_id: job_id.clone(),
                                child_run_id: child_run_id.clone(),
                                evidence,
                                mismatches,
                            })
                            .map_err(|error| format!("batch evidence delivery failed: {error}"))?;
                            *verification_evidence_recorded = true;
                        }
                        Err(error) => {
                            let error_detail = error.to_string();
                            let safe = redact_child_text(form, &error_detail);
                            eprintln!(
                                "[{}] message-level IMAP verification failed: {safe}",
                                index + 1
                            );
                            *verification_failure = Some(
                                crate::controller::failure::bounded_verification_error(&safe, 2048),
                            );
                            send_run_line(&tx, form, &child_run_id, &job_id, format!(
                                    "[{}] message-level verification unavailable; transfer succeeded and requires review: {safe}",
                                    index + 1
                                ));
                        }
                    }
                } else if !form.dry_run
                    && terminal_evidence_source(
                        form,
                        false,
                        stream.imapsync_evidence.is_some(),
                    ) == TerminalEvidenceSource::Engine
                    && let Some(evidence) = stream.imapsync_evidence
                {
                    record_pass_verification(
                        &tx,
                        &child_run_id,
                        &job_id,
                        *transfer_attempt_number,
                        &evidence,
                        Vec::new(),
                    )
                    .map_err(|error| format!("pass verification record failed: {error}"))?;
                    send_reliable_event(&tx, Event::BatchEvidence {
                        job_id: job_id.clone(),
                        child_run_id: child_run_id.clone(),
                        evidence,
                        mismatches: core::MismatchSet::default(),
                    })
                    .map_err(|error| format!("batch evidence delivery failed: {error}"))?;
                    *verification_evidence_recorded = true;
                }
                if !form.dry_run && form.engine() == core::Engine::Dovecot {
                    let verification_secret = form.source_password.clone();
                    let verification_env = Vec::new();
                    let verification_result = run_dovecot_verification(
                        &verification,
                        &verification_env,
                        std::slice::from_ref(&verification_secret),
                        &tx,
                        &cancel,
                        Duration::from_secs(form.profile.migration_timeout_hours * 60 * 60),
                        &prefix,
                        &child_run_id,
                        &job_id,
                    )?;
                    if let (Some(state), Some(context)) = (
                        stream.dovecot_checkpoint.as_deref(),
                        verification_result.checkpoint_context.as_deref(),
                    ) {
                        let value = core::encode_dovecot_checkpoint(state, context)
                            .ok_or_else(|| {
                                "Dovecot produced an invalid checkpoint context".to_owned()
                            })?;
                        send_reliable_event(
                            &tx,
                            Event::Checkpoint {
                                run_id: child_run_id.clone(),
                                job_id: job_id.clone(),
                                value,
                            },
                        )?;
                    }
                    record_pass_verification(
                        &tx,
                        &child_run_id,
                        &job_id,
                        *transfer_attempt_number,
                        &verification_result.evidence,
                        Vec::new(),
                    )
                    .map_err(|error| format!("pass verification record failed: {error}"))?;
                    send_reliable_event(
                        &tx,
                        Event::BatchEvidence {
                            job_id: job_id.clone(),
                            child_run_id: child_run_id.clone(),
                            evidence: verification_result.evidence,
                            mismatches: core::MismatchSet::default(),
                        },
                    )?;
                    *verification_evidence_recorded = true;
                }
                Ok(stream.outcome)
            });
            let result = if result.is_ok() && form.dry_run && form.engine() == core::Engine::Dovecot
            {
                result.and_then(|stream| {
                    run_dovecot_destination_preflight(
                        &form.dovecot_destination_preflight_commands(),
                        &tx,
                        &cancel,
                        Duration::from_secs(form.profile.migration_timeout_hours * 60 * 60),
                        &format!("[{}] ", index + 1),
                        &child_run_id,
                        &job_id,
                    )
                    .map(|_| stream)
                })
            } else {
                result
            };
            match cleanup_guard.cleanup_now() {
                Ok(()) => result,
                Err(cleanup_error) => Err(match result {
                    Ok(_) => cleanup_error,
                    Err(run_error) => format!("{run_error}; {cleanup_error}"),
                }),
            }
        }
        Err(error) => Err(error),
    }
}

impl BatchAttemptRunner {
    fn line(&self, task: &MailboxTask, text: String) {
        send_run_line(&self.tx, &task.form, &task.child_run_id, &task.job_id, text);
    }

    fn terminal(
        &self,
        task: &MailboxTask,
        job_state: &str,
        run_state: &str,
        detail: String,
        credential_fingerprint: Option<String>,
    ) {
        persist_batch_terminal_state(BatchTerminalTransition {
            tx: &self.tx,
            terminal_jobs: &self.terminal_jobs,
            index: task.index,
            job_id: task.job_id.clone(),
            child_run_id: task.child_run_id.clone(),
            job_state,
            run_state,
            detail,
            credential_fingerprint,
        });
    }

    /// Settle `task` as failed (or cancelled) with the class `failure` was
    /// given at the boundary; `presented` is the operator-facing text.
    fn fail(&self, task: &MailboxTask, failure: &ClassifiedFailure, presented: &str) {
        let cancelled = failure.class() == FailureClass::Cancellation;
        if !cancelled {
            self.failed.store(true, Ordering::Relaxed);
        }
        self.terminal(
            task,
            if cancelled { "Cancelled" } else { "Failed" },
            if cancelled { "cancelled" } else { "failed" },
            failure.durable_detail(&redact_child_text(&task.form, presented)),
            None,
        );
    }

    /// Count both accounts of a mailbox that passed its dry run and record
    /// the same verification capacity row a single plan shows. Returns the
    /// text that completes the mailbox's dry-run detail.
    fn record_verification_capacity(&self, task: &MailboxTask) -> String {
        if self.cancel.load(Ordering::Relaxed) {
            return String::new();
        }
        let (status, explanation) = crate::controller::preflight::batch_verification_capacity(
            &task.form,
            self.verification_state_path.is_some(),
            |side| (self.capacity_probe)(&task.form, side),
        );
        let explanation = redact_child_text(&task.form, &explanation);
        self.line(
            task,
            format!(
                "[{}] Verification capacity {}: {explanation}",
                task.index + 1,
                status.as_str()
            ),
        );
        let _ = send_reliable_event(
            &self.tx,
            Event::VerificationCapacity {
                job_id: task.job_id.clone(),
                child_run_id: task.child_run_id.clone(),
                status: status.as_str(),
                detail: explanation.clone(),
            },
        );
        format!("; verification capacity {}: {explanation}", status.as_str())
    }

    fn finish_transcript(&self, task: &MailboxTask) {
        if let Some(logger) = &self.diagnostic_logger
            && let Err(error) = logger.finish_run(&task.child_run_id)
        {
            eprintln!("could not finalize mailbox diagnostic transcript: {error}");
        }
    }

    /// Settle a task the scheduler will not run again because the batch was
    /// cancelled while it waited.
    pub(crate) fn cancel_waiting(&self, task: MailboxTask) {
        let detail = if task.introduced {
            "cancelled by operator"
        } else {
            "cancelled before worker claim"
        };
        self.terminal(&task, "Cancelled", "cancelled", detail.into(), None);
        if task.introduced {
            self.finish_transcript(&task);
        }
    }

    /// Settle a task whose rate domains can no longer be evaluated.
    pub(crate) fn fail_unschedulable(&self, task: MailboxTask, reason: &str) {
        self.line(&task, format!("[{}] {reason}", task.index + 1));
        self.fail(&task, &classify_attempt_failure(&task.form, reason), reason);
        self.finish_transcript(&task);
    }

    /// Emit the job banner and persist the engine identity once per job.
    fn introduce(&self, task: &mut MailboxTask) {
        task.introduced = true;
        self.line(
            task,
            format!("══ Job {}: {} ══", task.index + 1, task.label),
        );
        if task.form.engine() != core::Engine::ImapSync {
            return;
        }
        let identity = self.resolved_imapsync.get(&task.form.profile.imapsync_path);
        let version = identity
            .map(|identity| identity.version.clone())
            .unwrap_or_else(|| "unknown".into());
        let profile = identity
            .map(|identity| identity.output_profile)
            .unwrap_or(ImapsyncOutputProfile::Unknown);
        if let Err(error) = persist_engine_identity_before_launch(
            &self.tx,
            &task.child_run_id,
            &task.job_id,
            &version,
        ) {
            self.line(
                task,
                format!(
                    "[{}] [verification] engine identity is not durable; output evidence disabled: {error}",
                    task.index + 1
                ),
            );
            return;
        }
        if profile == ImapsyncOutputProfile::Unknown {
            self.line(
                task,
                format!(
                    "[{}] {}",
                    task.index + 1,
                    crate::verification::unqualified_imapsync_message(&version)
                ),
            );
        }
        task.imapsync_output_profile = profile;
    }

    /// Report a transient failure and hand the task back for a timed retry.
    /// The caller must already have released the attempt's admission.
    fn retry_later(
        &self,
        mut task: MailboxTask,
        failure: &ClassifiedFailure,
        error: &str,
        what: &str,
    ) -> AttemptOutcome {
        self.line(
            &task,
            format!(
                "[{}] [{}] {what}; retrying: {error}",
                task.index + 1,
                failure.class().label()
            ),
        );
        let _ = send_reliable_event(
            &self.tx,
            Event::JobState {
                job_id: task.job_id.clone(),
                child_run_id: task.child_run_id.clone(),
                state: "Retrying".into(),
            },
        );
        let delay = failure.retry_delay(task.attempt);
        // The ledger keeps the deadline so a later run still honours the
        // provider's backoff after a crash or restart.
        let not_before_unix = std::time::SystemTime::now()
            .checked_add(delay)
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_secs());
        let _ = send_reliable_event(
            &self.tx,
            Event::RetryScheduled {
                job_id: task.job_id.clone(),
                child_run_id: task.child_run_id.clone(),
                not_before_unix,
                // `attempt` is the retry ordinal (the first retry is 1), while
                // `task.attempt` counts retries already performed.
                attempt: u32::try_from(task.attempt.saturating_add(1)).unwrap_or(u32::MAX),
                max_retries: u32::try_from(self.retry_count).unwrap_or(u32::MAX),
                delay,
                failure_class: failure.class().label(),
                failure_code: failure.code().as_str(),
            },
        );
        task.attempt += 1;
        AttemptOutcome::Retry {
            task: Box::new(task),
            delay,
        }
    }

    /// Run one admitted attempt of `task`. The admission is held for exactly
    /// this attempt and is released before the outcome is returned, so the
    /// scheduler can admit other work the moment this call ends.
    pub(crate) fn run_attempt(
        &self,
        mut task: MailboxTask,
        admission: Admission,
    ) -> AttemptOutcome {
        if self.cancel.load(Ordering::Relaxed) {
            drop(admission);
            self.cancel_waiting(task);
            return AttemptOutcome::Finished;
        }
        if let Some(error) = task.preparation_error.take() {
            drop(admission);
            self.failed.store(true, Ordering::Relaxed);
            self.line(&task, format!("[{}] {error}", task.index + 1));
            self.terminal(
                &task,
                "Failed",
                "failed",
                classify_attempt_failure(&task.form, &error)
                    .durable_detail(&redact_child_text(&task.form, &error)),
                None,
            );
            return AttemptOutcome::Finished;
        }
        if !task.introduced {
            self.introduce(&mut task);
        }
        let live = self.mode.is_live();
        let attempt = task.attempt;
        if live || self.mode.is_preflight() {
            // A queue-level admission must not mint an access token for
            // every selected mailbox. Refresh in this bounded worker just
            // before authentication, so UI admission never waits on OAuth
            // and queued mailboxes do not consume expired bearer tokens.
            match refresh_credentials_before_auth(
                &mut task.form,
                &self.oauth_refresh_locks,
                &self.cancel,
                refresh_worker_credentials,
            ) {
                CancellablePreparation::Failed(error) => {
                    let failure = classify_credential_refresh_failure(&task.form, &error);
                    if failure.should_retry(attempt, self.retry_count) {
                        let penalized = self
                            .provider_limiter
                            .observe_classified(&admission, &failure);
                        adapt_launch_rate(&self.launch_limiter, &penalized);
                        report_cooldowns(&self.tx, &self.provider_limiter, penalized);
                        drop(admission);
                        return self.retry_later(
                            task,
                            &failure,
                            &error.message,
                            "transient OAuth credential refresh failure",
                        );
                    }
                    drop(admission);
                    self.failed.store(true, Ordering::Relaxed);
                    self.line(
                        &task,
                        format!(
                            "[{}] OAuth credential refresh failed before launch: {}",
                            task.index + 1,
                            error.message
                        ),
                    );
                    self.terminal(
                        &task,
                        "Failed",
                        "failed",
                        failure.durable_detail(&redact_child_text(&task.form, &error.message)),
                        None,
                    );
                    self.finish_transcript(&task);
                    return AttemptOutcome::Finished;
                }
                CancellablePreparation::Cancelled { failure } => {
                    if let Some(failure) = failure {
                        self.line(
                            &task,
                            format!(
                                "[{}] {} credential refresh returned an error while cancellation was requested: {}",
                                task.index + 1,
                                mail_side_label(failure.side),
                                redact_child_text(&task.form, &failure.message)
                            ),
                        );
                    }
                    drop(admission);
                    self.cancel_waiting(task);
                    return AttemptOutcome::Finished;
                }
                CancellablePreparation::Ready(()) => {}
            }
        }
        if live {
            match run_cancellable_preparation(&self.cancel, || {
                fresh_dual_imaps_readiness(&task.form)
            }) {
                CancellablePreparation::Cancelled { failure } => {
                    if let Some(SidedProbeError { side, error }) = failure {
                        let error = String::from(error);
                        self.line(
                            &task,
                            format!(
                                "[{}] {} endpoint readiness returned an error while cancellation was requested: {}",
                                task.index + 1,
                                mail_side_label(side),
                                redact_child_text(&task.form, &error)
                            ),
                        );
                    }
                    drop(admission);
                    self.cancel_waiting(task);
                    return AttemptOutcome::Finished;
                }
                CancellablePreparation::Ready(()) => {}
                CancellablePreparation::Failed(SidedProbeError { side, error }) => {
                    let failure =
                        ClassifiedFailure::imap(&error, side, task.form.endpoint_provider(side));
                    let error = String::from(error);
                    if failure.should_retry(attempt, self.retry_count) {
                        let penalized = self
                            .provider_limiter
                            .observe_classified(&admission, &failure);
                        adapt_launch_rate(&self.launch_limiter, &penalized);
                        report_cooldowns(&self.tx, &self.provider_limiter, penalized);
                        drop(admission);
                        return self.retry_later(
                            task,
                            &failure,
                            &error,
                            "transient fresh authentication probe failure",
                        );
                    }
                    drop(admission);
                    self.failed.store(true, Ordering::Relaxed);
                    self.line(
                        &task,
                        format!(
                            "[{}] fresh live endpoint readiness failed before launch: {error}",
                            task.index + 1,
                        ),
                    );
                    // Classify the raw probe result. Prefixing it with
                    // "authentication failed" would incorrectly mask a DNS,
                    // TCP, TLS-disconnect, or provider-capacity failure.
                    self.terminal(
                        &task,
                        "Failed",
                        "failed",
                        failure.durable_detail(&redact_child_text(&task.form, &error)),
                        None,
                    );
                    self.finish_transcript(&task);
                    return AttemptOutcome::Finished;
                }
            }
        }
        if !task.claimed {
            match claim_batch_job(
                &self.tx,
                &self.batch_project_id,
                &task.job_id,
                &self.batch_run_id,
                &task.child_run_id,
                &self.cancel,
            ) {
                Ok(()) => task.claimed = true,
                Err(BatchClaimError::ControllerUnavailable) => {
                    drop(admission);
                    self.failed.store(true, Ordering::Relaxed);
                    self.finish_transcript(&task);
                    return AttemptOutcome::Finished;
                }
                Err(BatchClaimError::Rejected(error)) => {
                    drop(admission);
                    self.line(&task, format!("[{}] {}", task.index + 1, error));
                    self.fail(&task, &classify_attempt_failure(&task.form, &error), &error);
                    self.finish_transcript(&task);
                    return AttemptOutcome::Finished;
                }
                Err(BatchClaimError::Cancelled) => {
                    drop(admission);
                    self.cancel_waiting(task);
                    return AttemptOutcome::Finished;
                }
                Err(BatchClaimError::Held(reason)) => {
                    // Not a failure: the mailbox keeps its durable state and
                    // runs again once the hold is released.
                    drop(admission);
                    self.line(&task, format!("[{}] not started: {reason}", task.index + 1));
                    self.terminal(
                        &task,
                        "Held",
                        crate::controller::HELD_CHILD_STATE,
                        reason,
                        None,
                    );
                    self.finish_transcript(&task);
                    return AttemptOutcome::Finished;
                }
            }
        }
        if self.cancel.load(Ordering::Acquire) {
            drop(admission);
            self.cancel_waiting(task);
            return AttemptOutcome::Finished;
        }
        let _ = send_reliable_event(
            &self.tx,
            Event::JobState {
                job_id: task.job_id.clone(),
                child_run_id: task.child_run_id.clone(),
                state: "Running".into(),
            },
        );
        if attempt > 0 {
            self.line(
                &task,
                format!(
                    "[{}] retry attempt {attempt}/{}",
                    task.index + 1,
                    self.retry_count
                ),
            );
        }
        let mut transfer_attempt_number = task.transfer_attempt_number;
        let mut verification_failure = task.verification_failure.take();
        let mut verification_evidence_recorded = false;
        let mut transfer_phase = TransferPhase {
            admission: Some(admission),
            limiter: Arc::clone(&self.provider_limiter),
            gate: self.verification_gate.clone(),
        };
        let result = run_prepared_batch_attempt(BatchAttemptContext {
            form: &task.form,
            checkpoint: task.checkpoint.clone(),
            concurrency: self.concurrency,
            live,
            index: task.index,
            job_id: task.job_id.clone(),
            child_run_id: task.child_run_id.clone(),
            project_id: self.batch_project_id.clone(),
            tx: self.tx.clone(),
            cancel: self.cancel.clone(),
            imapsync_output_profile: task.imapsync_output_profile,
            verification_state_path: self.verification_state_path.clone(),
            diagnostic_logger: self.diagnostic_logger.clone(),
            oauth_refresh_locks: &self.oauth_refresh_locks,
            transfer_attempt_number: &mut transfer_attempt_number,
            verification_failure: &mut verification_failure,
            verification_evidence_recorded: &mut verification_evidence_recorded,
            launch_limiter: &self.launch_limiter,
            launch_path: &task.rate_path,
            transfer_phase: &mut transfer_phase,
        });
        // `None` when the transfer slot was already released for verification.
        let admission = transfer_phase.admission.take();
        task.transfer_attempt_number = transfer_attempt_number;
        task.verification_failure = verification_failure;
        match result {
            Ok(outcome) => {
                if let Some(admission) = admission {
                    self.provider_limiter.observe_success(&admission);
                }
                let delta_required = outcome == StreamOutcome::DeltaRequired;
                if delta_required {
                    self.line(
                        &task,
                        format!(
                            "[{}] Dovecot reports an incomplete synchronization; another delta pass is required",
                            task.index + 1
                        ),
                    );
                }
                let run_state = if task.form.dry_run {
                    "ready"
                } else if delta_required {
                    "delta_required"
                } else {
                    "completed"
                };
                let mut detail = successful_batch_detail(
                    &task.form,
                    delta_required,
                    task.verification_failure.as_deref(),
                    verification_evidence_recorded,
                );
                if task.form.dry_run && !delta_required {
                    detail.push_str(&self.record_verification_capacity(&task));
                }
                let fingerprint = task
                    .form
                    .dry_run
                    .then(|| task.form.credential_binding_fingerprint());
                self.terminal(
                    &task,
                    if delta_required {
                        "DeltaRequired"
                    } else {
                        "Completed"
                    },
                    run_state,
                    detail,
                    fingerprint,
                );
                self.finish_transcript(&task);
                AttemptOutcome::Finished
            }
            Err(error) => {
                let failure = classify_attempt_failure(&task.form, &error);
                if failure.should_retry(attempt, self.retry_count) {
                    let penalized = admission.as_ref().map_or_else(Vec::new, |admission| {
                        self.provider_limiter
                            .observe_classified(admission, &failure)
                    });
                    adapt_launch_rate(&self.launch_limiter, &penalized);
                    report_cooldowns(&self.tx, &self.provider_limiter, penalized);
                    drop(admission);
                    return self.retry_later(task, &failure, &error, "transient failure");
                }
                drop(admission);
                let exhausted_retry_budget =
                    attempt >= self.retry_count && failure.should_retry(attempt, usize::MAX);
                let detail = if exhausted_retry_budget {
                    format!(
                        "retry budget exhausted after {} retries: {error}",
                        self.retry_count
                    )
                } else {
                    error.clone()
                };
                self.line(
                    &task,
                    format!(
                        "[{}] [{}] failed: {detail}",
                        task.index + 1,
                        failure.class().label()
                    ),
                );
                self.fail(&task, &failure, &detail);
                self.finish_transcript(&task);
                AttemptOutcome::Finished
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn verification_gate_bounds_concurrent_scans_and_honors_cancellation() {
        let gate = Arc::new(VerificationGate::new(1));
        let cancel = AtomicBool::new(false);
        let first = gate.acquire(&cancel).unwrap();
        let waiting_gate = Arc::clone(&gate);
        let waiter = thread::spawn(move || {
            let started = std::time::Instant::now();
            let permit = waiting_gate.acquire(&AtomicBool::new(false)).map(drop);
            (permit, started.elapsed())
        });
        thread::sleep(Duration::from_millis(150));
        drop(first);
        let (permit, waited) = waiter.join().unwrap();
        permit.unwrap();
        assert!(waited >= Duration::from_millis(100), "{waited:?}");

        let held = gate.acquire(&cancel).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert!(gate.acquire(&cancel).is_err());
        drop(held);
    }

    #[test]
    fn completed_batch_without_verification_records_the_plan_limitation() {
        let mut form = crate::Form {
            dry_run: false,
            ..Default::default()
        };
        form.profile.engine = core::Engine::ImapSync;
        form.profile.automap = true;

        let detail = successful_batch_detail(&form, false, None, false);

        assert!(
            detail.contains("[attention_reason=verification_incomplete]"),
            "{detail}"
        );
        assert!(detail.contains("automatic folder mapping"));
    }

    #[test]
    fn batch_success_detail_preserves_dry_run_and_evidence_semantics() {
        let form = crate::Form {
            dry_run: false,
            ..Default::default()
        };

        assert_eq!(
            successful_batch_detail(&form, false, None, false),
            crate::controller::failure::completed_without_verification_detail(None)
        );
        let mut dry_run = form.clone();
        dry_run.dry_run = true;
        assert_eq!(
            successful_batch_detail(&dry_run, false, None, false),
            "process completed"
        );
        assert_eq!(
            successful_batch_detail(&form, false, None, true),
            "process completed"
        );
        assert!(
            successful_batch_detail(&form, false, Some("scan timed out"), false)
                .contains("scan timed out")
        );
        assert!(
            successful_batch_detail(&form, true, None, false)
                .contains("another delta pass is required")
        );
    }

    fn test_runner(tx: mpsc::SyncSender<Event>) -> BatchAttemptRunner {
        BatchAttemptRunner {
            concurrency: 2,
            mode: BatchExecutionMode::Preflight,
            retry_count: 2,
            tx,
            cancel: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            terminal_jobs: Arc::new(Mutex::new(HashSet::new())),
            launch_limiter: Arc::new(ProcessLaunchLimiter::new(2)),
            provider_limiter: Arc::new(RateDomainLimiter::new(2)),
            batch_project_id: "project".into(),
            batch_run_id: "parent".into(),
            resolved_imapsync: Arc::new(std::collections::HashMap::new()),
            oauth_refresh_locks: Arc::new(Mutex::new(std::collections::HashMap::new())),
            verification_state_path: None,
            diagnostic_logger: None,
            verification_gate: None,
            capacity_probe: |_, _| Err("no test server".into()),
        }
    }

    #[test]
    fn a_dry_run_mailbox_records_its_capacity_row_without_secrets() {
        let (tx, rx) = mpsc::sync_channel(8);
        let mut runner = test_runner(tx);
        runner.capacity_probe = |form, side| match side {
            crate::imap_probe::MailSide::Source => {
                let mut capabilities = core::ServerCapabilities::from_inventory_summary("", 2, 0);
                capabilities.message_census.messages = Some(1_000_001);
                capabilities.message_census.folders_counted = 2;
                Ok(capabilities)
            }
            crate::imap_probe::MailSide::Destination => Err(format!(
                "login rejected for {}",
                form.destination_password.as_str()
            )),
        };
        let form = crate::Form {
            destination_password: "hunter2-secret".into(),
            ..Default::default()
        };
        let job = BulkJob::from_form("capacity".into(), form, "queued".into());
        let task = MailboxTask::new(0, "job-0".into(), "run-0".into(), None, &job);

        let suffix = runner.record_verification_capacity(&task);

        assert!(
            suffix.starts_with("; verification capacity blocked: "),
            "{suffix}"
        );
        assert!(!suffix.contains("hunter2-secret"), "{suffix}");
        let mut recorded = None;
        while let Ok(event) = rx.try_recv() {
            if let Event::VerificationCapacity {
                job_id,
                child_run_id,
                status,
                detail,
            } = event
            {
                recorded = Some((job_id, child_run_id, status, detail));
            }
        }
        let (job_id, child_run_id, status, detail) = recorded.expect("a capacity event");
        assert_eq!((job_id.as_str(), child_run_id.as_str()), ("job-0", "run-0"));
        assert_eq!(status, "blocked");
        assert!(detail.contains("1000001 messages"), "{detail}");
        assert!(!detail.contains("hunter2-secret"), "{detail}");

        // A cancelled batch does not open new connections.
        runner.cancel.store(true, Ordering::Relaxed);
        runner.capacity_probe = |_, _| panic!("cancelled batches are not probed");
        assert_eq!(runner.record_verification_capacity(&task), "");
    }

    fn test_unpreparable_task(index: usize) -> MailboxTask {
        MailboxTask::unpreparable(
            index,
            format!("job-{index}"),
            format!("run-{index}"),
            "durable plan could not be loaded".into(),
        )
    }

    fn test_refresh_task(index: usize) -> MailboxTask {
        let mut form = crate::Form {
            dry_run: false,
            ..Default::default()
        };
        form.profile.engine = core::Engine::Dovecot;
        form.profile.source_host = "imap.gmail.com".into();
        form.profile.source_user = "operator@example.test".into();
        form.profile.source_auth = "oauth2".into();
        form.profile.source_oauth_refresh_credential_id = "source-refresh".into();
        let job = BulkJob::from_form(format!("refresh-{index}"), form, "queued".into());
        MailboxTask::new(
            index,
            format!("refresh-job-{index}"),
            format!("refresh-run-{index}"),
            None,
            &job,
        )
    }

    fn test_admission(runner: &BatchAttemptRunner, task: &MailboxTask) -> Admission {
        Arc::clone(&runner.provider_limiter)
            .try_admit(&task.rate_path)
            .unwrap()
    }

    #[test]
    fn ambiguous_engine_errors_do_not_inherit_the_source_provider() {
        let mut form = crate::Form::default();
        form.profile.source_host = "imap.gmail.com".into();
        form.profile.destination_host = "outlook.office365.com".into();

        let provider = |error| classify_attempt_failure(&form, error).provider().to_owned();
        assert_eq!(provider("Host1: rate limited"), "gmail");
        assert_eq!(provider("Host2: rate limited"), "microsoft365");
        assert_eq!(
            provider("rate limited"),
            crate::core::provider_intelligence::UNATTRIBUTED_PROVIDER
        );
    }

    #[test]
    fn controller_generated_output_is_redacted_before_it_leaves_the_worker() {
        let form = crate::Form {
            source_password: String::from("source-secret-value").into(),
            destination_password: String::from("destination-secret-value").into(),
            ..Default::default()
        };
        let (tx, rx) = mpsc::sync_channel(1);
        // An upstream error (for example an OAuth error_description) that
        // echoes a credential must not reach the journal verbatim.
        let error = "invalid_grant: token source-secret-value rejected";
        send_run_line(&tx, &form, "run", "job", format!("[1] failed: {error}"));
        let Ok(Event::RunLine { text, .. }) = rx.recv() else {
            panic!("expected a RunLine event");
        };
        assert!(!text.contains("source-secret-value"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");

        let detail = crate::controller::failure::classified_failure_detail(&redact_child_text(
            &form,
            "destination-secret-value was refused",
        ));
        assert!(!detail.contains("destination-secret-value"), "{detail}");
    }

    #[test]
    fn unpreparable_task_retains_only_the_failure_needed_for_terminal_reporting() {
        let task = test_unpreparable_task(3);
        assert_eq!(task.index, 3);
        assert_eq!(task.job_id, "job-3");
        assert_eq!(task.child_run_id, "run-3");
        assert_eq!(
            task.preparation_error.as_deref(),
            Some("durable plan could not be loaded")
        );
        assert!(!task.claimed);
        assert_eq!(task.transfer_attempt_number, 0);
    }

    #[test]
    fn refresh_worker_credentials_is_a_noop_without_configured_refresh_tokens() {
        let mut form = crate::Form::default();
        let locks = Arc::new(Mutex::new(std::collections::HashMap::new()));
        refresh_worker_credentials(&mut form, &locks).unwrap();
        assert!(locks.lock().unwrap().is_empty());
    }

    #[test]
    fn cancellation_during_oauth_refresh_stops_before_authentication() {
        let mut form = crate::Form::default();
        let locks = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cancel = AtomicBool::new(false);
        let refreshed = refresh_credentials_before_auth(&mut form, &locks, &cancel, |_, _| {
            // Model an OAuth endpoint completing after the operator has
            // cancelled while the request was in flight.
            cancel.store(true, Ordering::Relaxed);
            Ok(())
        });
        assert!(matches!(
            refreshed,
            CancellablePreparation::Cancelled { failure: None }
        ));
    }

    #[test]
    fn cancellation_during_failed_oauth_refresh_preserves_error_without_retrying() {
        let mut form = crate::Form::default();
        let locks = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let cancel = AtomicBool::new(false);
        let result = refresh_credentials_before_auth(&mut form, &locks, &cancel, |_, _| {
            cancel.store(true, Ordering::Relaxed);
            Err(CredentialRefreshFailure {
                side: crate::imap_probe::MailSide::Destination,
                message: "refresh token persistence failed".into(),
                typed: None,
            })
        });
        let CancellablePreparation::Cancelled {
            failure: Some(failure),
        } = result
        else {
            panic!("a cancelled refresh failure must settle as cancellation");
        };
        assert_eq!(failure.side, crate::imap_probe::MailSide::Destination);
        assert_eq!(failure.message, "refresh token persistence failed");
    }

    #[test]
    fn cancellation_during_failed_readiness_probe_is_not_a_retryable_failure() {
        let cancel = AtomicBool::new(false);
        let result = run_cancellable_preparation::<(), SidedProbeError>(&cancel, || {
            cancel.store(true, Ordering::Relaxed);
            Err(SidedProbeError {
                side: crate::imap_probe::MailSide::Source,
                error: "source authentication failed".to_owned().into(),
            })
        });
        let CancellablePreparation::Cancelled {
            failure: Some(failure),
        } = result
        else {
            panic!("a cancelled readiness failure must settle as cancellation");
        };
        assert_eq!(failure.side, crate::imap_probe::MailSide::Source);
        assert!(
            failure
                .error
                .to_string()
                .contains("source authentication failed")
        );
    }

    #[test]
    fn worker_credential_refresh_failure_retains_the_endpoint_side() {
        let locks = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let poisoned = Arc::clone(&locks);
        assert!(
            thread::spawn(move || {
                let _guard = poisoned.lock().unwrap();
                panic!("poison refresh lock registry for test");
            })
            .join()
            .is_err()
        );

        let mut form = crate::Form::default();
        form.profile.source_auth = "oauth2".into();
        form.profile.source_oauth_refresh_credential_id = "source-refresh".into();
        let error = refresh_worker_credentials(&mut form, &locks).unwrap_err();
        assert_eq!(error.side, crate::imap_probe::MailSide::Source);
        assert!(error.message.contains("lock registry was poisoned"));
    }

    #[test]
    fn live_refresh_failure_is_classified_on_its_side_and_settled_before_claim() {
        let locks = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let poisoned = Arc::clone(&locks);
        assert!(
            thread::spawn(move || {
                let _guard = poisoned.lock().unwrap();
                panic!("poison refresh lock registry for test");
            })
            .join()
            .is_err()
        );

        let (tx, rx) = mpsc::sync_channel(5);
        let mut runner = test_runner(tx);
        runner.mode = BatchExecutionMode::Live;
        runner.oauth_refresh_locks = locks;
        let failed = Arc::clone(&runner.failed);
        let terminal_jobs = Arc::clone(&runner.terminal_jobs);
        let task = test_refresh_task(9);
        let admission = test_admission(&runner, &task);
        let worker = thread::spawn(move || runner.run_attempt(task, admission));

        assert!(
            matches!(rx.recv().unwrap(), Event::RunLine { text, .. } if text.contains("Job 10"))
        );
        assert!(
            matches!(rx.recv().unwrap(), Event::RunLine { text, .. } if text.contains("OAuth credential refresh failed before launch"))
        );
        assert!(matches!(
            rx.recv().unwrap(),
            Event::JobState { state, .. } if state == "Failed"
        ));
        let Event::JobFinished {
            state,
            reply,
            detail,
            ..
        } = rx.recv().unwrap()
        else {
            panic!("expected durable OAuth refresh failure");
        };
        assert_eq!(state, "failed");
        assert!(detail.contains("authentication") || detail.contains("unknown"));
        assert!(!terminal_jobs.lock().unwrap().contains(&9));
        reply.send(Ok(())).unwrap();
        assert!(matches!(worker.join().unwrap(), AttemptOutcome::Finished));
        assert!(failed.load(Ordering::Relaxed));
        assert!(terminal_jobs.lock().unwrap().contains(&9));
        assert!(
            rx.try_recv().is_err(),
            "refresh failure must not claim or launch"
        );
    }

    #[test]
    fn preflight_oauth_refresh_runs_in_the_worker_before_claim() {
        let locks = Arc::new(Mutex::new(std::collections::HashMap::new()));
        let poisoned = Arc::clone(&locks);
        assert!(
            thread::spawn(move || {
                let _guard = poisoned.lock().unwrap();
                panic!("poison refresh lock registry for test");
            })
            .join()
            .is_err()
        );

        let (tx, rx) = mpsc::sync_channel(5);
        let mut runner = test_runner(tx);
        runner.mode = BatchExecutionMode::Preflight;
        runner.oauth_refresh_locks = locks;
        let terminal_jobs = Arc::clone(&runner.terminal_jobs);
        let task = test_refresh_task(10);
        let admission = test_admission(&runner, &task);
        let worker = thread::spawn(move || runner.run_attempt(task, admission));

        assert!(
            matches!(rx.recv().unwrap(), Event::RunLine { text, .. } if text.contains("Job 11"))
        );
        assert!(
            matches!(rx.recv().unwrap(), Event::RunLine { text, .. } if text.contains("OAuth credential refresh failed before launch"))
        );
        assert!(matches!(
            rx.recv().unwrap(),
            Event::JobState { state, .. } if state == "Failed"
        ));
        let Event::JobFinished { reply, .. } = rx.recv().unwrap() else {
            panic!("expected terminal preflight refresh failure");
        };
        assert!(!terminal_jobs.lock().unwrap().contains(&10));
        reply.send(Ok(())).unwrap();
        assert!(matches!(worker.join().unwrap(), AttemptOutcome::Finished));
        assert!(terminal_jobs.lock().unwrap().contains(&10));
        assert!(rx.try_recv().is_err(), "preflight must not claim the job");
    }

    #[test]
    fn transient_refresh_errors_retry_by_provider_but_auth_failures_do_not() {
        let mut form = crate::Form::default();
        form.profile.destination_host = "outlook.office365.com".into();
        let throttled = CredentialRefreshFailure {
            side: crate::imap_probe::MailSide::Destination,
            message: "Request is throttled. Suggested Backoff Time: 12000 milliseconds".into(),
            typed: None,
        };
        let retryable = |failure: &CredentialRefreshFailure, attempt| {
            classify_credential_refresh_failure(&form, failure).should_retry(attempt, 2)
        };
        assert!(retryable(&throttled, 0));
        assert!(!retryable(&throttled, 2));

        let rejected = CredentialRefreshFailure {
            side: crate::imap_probe::MailSide::Destination,
            message: "invalid_grant: refresh token expired".into(),
            typed: None,
        };
        assert!(!retryable(&rejected, 0));
    }

    #[test]
    fn retry_transition_increments_attempt_and_reports_the_failure_class() {
        let (tx, rx) = mpsc::sync_channel(4);
        let runner = test_runner(tx);
        let task = test_unpreparable_task(5);
        let worker = thread::spawn(move || {
            let error = "Host2: NO [UNAVAILABLE] server busy";
            runner.retry_later(
                task,
                &ClassifiedFailure::new("generic", error),
                error,
                "transient failure",
            )
        });

        assert!(
            matches!(rx.recv().unwrap(), Event::RunLine { text, .. } if text.contains("transient failure"))
        );
        assert!(matches!(
            rx.recv().unwrap(),
            Event::JobState { state, .. } if state == "Retrying"
        ));
        let Event::RetryScheduled {
            attempt,
            max_retries,
            failure_class,
            failure_code,
            delay,
            ..
        } = rx.recv().unwrap()
        else {
            panic!("expected a durable retry schedule");
        };
        assert_eq!(attempt, 1);
        assert_eq!(max_retries, 2);
        assert_eq!(failure_class, "capacity");
        assert_eq!(failure_code, "classified.capacity");
        assert!(!delay.is_zero());
        let AttemptOutcome::Retry { task, .. } = worker.join().unwrap() else {
            panic!("transient failure must return the task to the scheduler");
        };
        assert_eq!(task.attempt, 1);
    }

    #[test]
    fn second_scheduled_retry_is_reported_as_two_of_two() {
        let (tx, rx) = mpsc::sync_channel(4);
        let runner = test_runner(tx);
        let mut task = test_unpreparable_task(5);
        task.attempt = 1;
        let worker = thread::spawn(move || {
            let error = "Host2: NO [UNAVAILABLE] server busy";
            runner.retry_later(
                task,
                &ClassifiedFailure::new("generic", error),
                error,
                "transient failure",
            )
        });

        let mut scheduled = None;
        for _ in 0..3 {
            if let Event::RetryScheduled {
                attempt,
                max_retries,
                ..
            } = rx.recv().unwrap()
            {
                scheduled = Some((attempt, max_retries));
                break;
            }
        }
        assert_eq!(scheduled, Some((2, 2)));
        assert!(matches!(
            worker.join().unwrap(),
            AttemptOutcome::Retry { .. }
        ));
    }

    #[test]
    fn introduction_of_non_imapsync_job_emits_banner_without_external_engine_lookup() {
        let (tx, rx) = mpsc::sync_channel(1);
        let runner = test_runner(tx);
        let mut task = test_unpreparable_task(6);
        task.label = "Dovecot mailbox".into();
        task.form.profile.engine = core::Engine::Dovecot;

        runner.introduce(&mut task);

        assert!(task.introduced);
        assert!(
            matches!(rx.recv().unwrap(), Event::RunLine { text, .. } if text.contains("Dovecot mailbox"))
        );
    }

    #[test]
    fn waiting_cancellation_is_durably_settled_without_marking_batch_failed() {
        let (tx, rx) = mpsc::sync_channel(4);
        let runner = test_runner(tx);
        let failed = Arc::clone(&runner.failed);
        let worker = thread::spawn(move || runner.cancel_waiting(test_unpreparable_task(0)));

        assert!(matches!(
            rx.recv().unwrap(),
            Event::JobState { state, .. } if state == "Cancelled"
        ));
        let Event::JobFinished { state, reply, .. } = rx.recv().unwrap() else {
            panic!("expected the durable cancellation transition");
        };
        assert_eq!(state, "cancelled");
        reply.send(Ok(())).unwrap();
        worker.join().unwrap();
        assert!(!failed.load(Ordering::Relaxed));
    }

    #[test]
    fn unschedulable_task_is_failed_only_after_durable_terminal_ack() {
        let (tx, rx) = mpsc::sync_channel(4);
        let runner = test_runner(tx);
        let failed = Arc::clone(&runner.failed);
        let terminal_jobs = Arc::clone(&runner.terminal_jobs);
        let worker = thread::spawn(move || {
            runner.fail_unschedulable(test_unpreparable_task(4), "rate-domain path unavailable")
        });

        assert!(
            matches!(rx.recv().unwrap(), Event::RunLine { text, .. } if text.contains("rate-domain path unavailable"))
        );
        assert!(matches!(
            rx.recv().unwrap(),
            Event::JobState { state, .. } if state == "Failed"
        ));
        let Event::JobFinished {
            state,
            reply,
            detail,
            ..
        } = rx.recv().unwrap()
        else {
            panic!("expected the durable failure transition");
        };
        assert_eq!(state, "failed");
        assert!(detail.contains("rate-domain path unavailable"));
        assert!(!terminal_jobs.lock().unwrap().contains(&4));
        reply.send(Ok(())).unwrap();
        worker.join().unwrap();
        assert!(failed.load(Ordering::Relaxed));
        assert!(terminal_jobs.lock().unwrap().contains(&4));
    }

    #[test]
    fn run_attempt_cancellation_settles_without_claiming_or_failing_batch() {
        let (tx, rx) = mpsc::sync_channel(4);
        let runner = test_runner(tx);
        let cancelled = Arc::clone(&runner.cancel);
        cancelled.store(true, Ordering::Relaxed);
        let failed = Arc::clone(&runner.failed);
        let task = test_unpreparable_task(7);
        let admission = test_admission(&runner, &task);
        let worker = thread::spawn(move || runner.run_attempt(task, admission));

        assert!(matches!(
            rx.recv().unwrap(),
            Event::JobState { state, .. } if state == "Cancelled"
        ));
        let Event::JobFinished { state, reply, .. } = rx.recv().unwrap() else {
            panic!("expected durable cancellation before claim");
        };
        assert_eq!(state, "cancelled");
        reply.send(Ok(())).unwrap();
        assert!(matches!(worker.join().unwrap(), AttemptOutcome::Finished));
        assert!(!failed.load(Ordering::Relaxed));
        assert!(rx.try_recv().is_err(), "cancelled work must not be claimed");
    }

    #[test]
    fn cancellation_after_durable_claim_is_settled_before_engine_launch() {
        let (tx, rx) = mpsc::sync_channel(8);
        let runner = test_runner(tx);
        let cancel = Arc::clone(&runner.cancel);
        let failed = Arc::clone(&runner.failed);
        let mut form = crate::Form {
            dry_run: false,
            ..Default::default()
        };
        form.profile.engine = core::Engine::Dovecot;
        let job = BulkJob::from_form("cancel-after-claim".into(), form, "queued".into());
        let task = MailboxTask::new(0, "cancel-job".into(), "cancel-run".into(), None, &job);
        let admission = test_admission(&runner, &task);
        let worker = thread::spawn(move || runner.run_attempt(task, admission));

        let reply = loop {
            match rx.recv().unwrap() {
                Event::ClaimBatch { reply, .. } => break reply,
                Event::RunLine { .. } | Event::JobState { .. } => {}
                _ => panic!("unexpected event before durable claim"),
            }
        };
        cancel.store(true, Ordering::Relaxed);
        reply.send(Ok(())).unwrap();
        assert!(matches!(
            rx.recv().unwrap(),
            Event::JobState { state, .. } if state == "Cancelled"
        ));
        let Event::JobFinished { state, reply, .. } = rx.recv().unwrap() else {
            panic!("expected durable cancellation after claim");
        };
        assert_eq!(state, "cancelled");
        reply.send(Ok(())).unwrap();
        assert!(matches!(worker.join().unwrap(), AttemptOutcome::Finished));
        assert!(!failed.load(Ordering::Relaxed));
        assert!(rx.try_recv().is_err(), "engine execution must not start");
    }

    #[test]
    fn run_attempt_preparation_failure_is_terminal_without_claiming() {
        let (tx, rx) = mpsc::sync_channel(4);
        let runner = test_runner(tx);
        let failed = Arc::clone(&runner.failed);
        let terminal_jobs = Arc::clone(&runner.terminal_jobs);
        let task = test_unpreparable_task(8);
        let admission = test_admission(&runner, &task);
        let worker = thread::spawn(move || runner.run_attempt(task, admission));

        assert!(
            matches!(rx.recv().unwrap(), Event::RunLine { text, .. } if text.contains("durable plan could not be loaded"))
        );
        assert!(matches!(
            rx.recv().unwrap(),
            Event::JobState { state, .. } if state == "Failed"
        ));
        let Event::JobFinished { state, reply, .. } = rx.recv().unwrap() else {
            panic!("expected durable preparation failure");
        };
        assert_eq!(state, "failed");
        assert!(!terminal_jobs.lock().unwrap().contains(&8));
        reply.send(Ok(())).unwrap();
        assert!(matches!(worker.join().unwrap(), AttemptOutcome::Finished));
        assert!(failed.load(Ordering::Relaxed));
        assert!(terminal_jobs.lock().unwrap().contains(&8));
        assert!(
            rx.try_recv().is_err(),
            "unpreparable work must not be claimed"
        );
    }

    #[test]
    fn durable_batch_claim_waits_for_reducer_acknowledgement() {
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = AtomicBool::new(false);
        let worker = thread::spawn(move || {
            claim_batch_job(&tx, "project", "job", "parent", "child", &cancel)
        });
        let Ok(Event::ClaimBatch {
            project_id,
            job_id,
            parent_run_id,
            child_run_id,
            reply,
        }) = rx.recv()
        else {
            panic!("expected a durable batch claim request");
        };
        assert_eq!(project_id, "project");
        assert_eq!(job_id, "job");
        assert_eq!(parent_run_id, "parent");
        assert_eq!(child_run_id, "child");
        reply.send(Ok(())).unwrap();
        assert!(worker.join().unwrap().is_ok());
    }

    #[test]
    fn durable_batch_claim_preserves_reducer_rejection() {
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = AtomicBool::new(false);
        let worker = thread::spawn(move || {
            claim_batch_job(&tx, "project", "job", "parent", "child", &cancel)
        });
        let Ok(Event::ClaimBatch { reply, .. }) = rx.recv() else {
            panic!("expected a durable batch claim request");
        };
        reply
            .send(Err(crate::controller::ClaimRefusal::Rejected(
                "stale plan".to_owned(),
            )))
            .unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(BatchClaimError::Rejected(error)) if error == "stale plan"
        ));
    }

    #[test]
    fn cancellation_during_durable_claim_waits_for_ack_and_does_not_report_failure() {
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker = thread::spawn(move || {
            claim_batch_job(&tx, "project", "job", "parent", "child", &worker_cancel)
        });
        let Ok(Event::ClaimBatch { reply, .. }) = rx.recv() else {
            panic!("expected a durable batch claim request");
        };

        // Model the reducer committing the claim while cancellation arrives
        // before its acknowledgement reaches the worker. The worker consumes
        // the acknowledgement, then settles the mailbox as cancelled.
        cancel.store(true, Ordering::Relaxed);
        reply.send(Ok(())).unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(BatchClaimError::Cancelled)
        ));
    }

    #[test]
    fn cancellation_overrides_a_reducer_refusal_during_durable_claim() {
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker = thread::spawn(move || {
            claim_batch_job(&tx, "project", "job", "parent", "child", &worker_cancel)
        });
        let Ok(Event::ClaimBatch { reply, .. }) = rx.recv() else {
            panic!("expected a durable batch claim request");
        };

        cancel.store(true, Ordering::Relaxed);
        reply
            .send(Err(crate::controller::ClaimRefusal::Rejected(
                "durable claim denied".into(),
            )))
            .unwrap();
        assert!(matches!(
            worker.join().unwrap(),
            Err(BatchClaimError::Cancelled)
        ));
    }

    #[test]
    fn batch_job_becomes_terminal_only_after_durable_acknowledgement() {
        let (tx, rx) = mpsc::sync_channel(2);
        let terminal_jobs = Arc::new(Mutex::new(HashSet::new()));
        let worker_terminal_jobs = Arc::clone(&terminal_jobs);
        let worker = thread::spawn(move || {
            persist_batch_terminal_state(BatchTerminalTransition {
                tx: &tx,
                terminal_jobs: &worker_terminal_jobs,
                index: 7,
                job_id: "job".to_owned(),
                child_run_id: "run".to_owned(),
                job_state: "Completed",
                run_state: "completed",
                detail: "done".to_owned(),
                credential_fingerprint: None,
            });
        });
        assert!(matches!(rx.recv(), Ok(Event::JobState { state, .. }) if state == "Completed"));
        let Ok(Event::JobFinished { reply, state, .. }) = rx.recv() else {
            panic!("expected a durable JobFinished event");
        };
        assert_eq!(state, "completed");
        assert!(!terminal_jobs.lock().unwrap().contains(&7));
        reply.send(Ok(())).unwrap();
        worker.join().unwrap();
        assert!(terminal_jobs.lock().unwrap().contains(&7));
    }
}
