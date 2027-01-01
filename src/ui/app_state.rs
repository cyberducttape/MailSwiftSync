//! Application-state helpers used by the workspace UI.

use crate::controller::{BatchActionPlan, BatchConfirmationIdentity};
use crate::*;
use std::path::PathBuf;

/// Owns the cancellation lifetime of an admission worker. Dropping an App
/// before admission finishes cancels the work; successful admission disarms
/// this guard because the same token then belongs to the execution worker.
pub(crate) struct BatchAdmissionCancel {
    token: Arc<AtomicBool>,
    cancel_on_drop: bool,
}

impl BatchAdmissionCancel {
    pub(crate) fn new(token: Arc<AtomicBool>) -> Self {
        Self {
            token,
            cancel_on_drop: true,
        }
    }

    pub(crate) fn cancel(&self) {
        self.token.store(true, Ordering::Release);
    }

    pub(crate) fn disarm(&mut self) {
        self.cancel_on_drop = false;
    }
}

impl Drop for BatchAdmissionCancel {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            self.cancel();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CredentialDeleteTarget {
    Password { source: bool },
    OAuthRefresh { source: bool },
}

pub(crate) struct ManualOAuthRefreshResult {
    pub(crate) source: bool,
    pub(crate) marker: String,
    pub(crate) result: Result<
        (
            crate::migration_plan::OAuthRefreshOutcome,
            crate::credentials::SecretString,
        ),
        String,
    >,
}

pub(crate) struct OAuthAuthorizationResult {
    pub(crate) request_id: String,
    pub(crate) source: bool,
    pub(crate) marker: String,
    pub(crate) provider: String,
    pub(crate) tenant: String,
    pub(crate) mailbox: String,
    pub(crate) checked_at: String,
    pub(crate) stored: bool,
    pub(crate) refresh_tested: bool,
    pub(crate) imap_authenticated: bool,
    pub(crate) cancelled: bool,
    pub(crate) detail: Option<String>,
    /// Held only in process memory until the UI accepts a current, fully
    /// validated result, then written to the OS keyring.
    pub(crate) pending_config: Option<crate::oauth_refresh::OAuthRefreshConfig>,
    pub(crate) stored_credential_id: Option<String>,
}

pub(crate) struct KeyringCredentialCheck {
    pub(crate) identity: String,
    pub(crate) exists: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OAuthAuthorizationStage {
    WaitingForBrowser,
    ExchangingCode,
    TestingRefresh,
    VerifyingImap,
    SavingCredential,
}

pub(crate) struct OAuthAuthorizationPersisted {
    pub(crate) result: OAuthAuthorizationResult,
    pub(crate) credential_id: String,
    pub(crate) cleanup_ledger_path: PathBuf,
    /// True only for the UUID-scoped credential created by this authorization
    /// request, so stale cleanup can never delete a pre-existing entry.
    pub(crate) cleanup_if_unattached: bool,
    pub(crate) keyring_result: Result<(), String>,
    pub(crate) registrations: crate::oauth_onboarding::ClientRegistrations,
}

pub(crate) enum OAuthAuthorizationMessage {
    Progress(OAuthAuthorizationStage),
    Finished(OAuthAuthorizationResult),
    Persisted(OAuthAuthorizationPersisted),
}

pub(crate) struct OAuthCleanupFailure {
    pub(crate) detail: String,
    pub(crate) severity: StatusSeverity,
    pub(crate) credential_id: Option<String>,
    pub(crate) resolved: bool,
}

pub(crate) struct ProfileSaveResult {
    pub(crate) attached_ids: Vec<String>,
    pub(crate) repair_backup: Option<PathBuf>,
    pub(crate) profile_revision: crate::migration_plan::SavedProfileRevision,
}

/// Keeps the UI polling while cleanup runs and tracks diagnostics until they
/// are drained. The worker handle is owned by App and joined during shutdown.
pub(crate) struct OAuthCleanupWorkerActivity(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl OAuthCleanupWorkerActivity {
    pub(crate) fn new(activity: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Self {
        activity.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self(activity)
    }
}

impl Drop for OAuthCleanupWorkerActivity {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Reserve cleanup activity before spawning so a workspace switch cannot slip
/// between `spawn()` and the worker's first instruction.
pub(crate) fn spawn_oauth_cleanup_worker(
    name: &str,
    activity: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    task: impl FnOnce() + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let activity_guard = OAuthCleanupWorkerActivity::new(activity);
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let _activity = activity_guard;
            task();
        })
}

pub(crate) fn report_oauth_cleanup_failure(
    sender: &std::sync::mpsc::Sender<OAuthCleanupFailure>,
    activity: &std::sync::atomic::AtomicUsize,
    detail: String,
) {
    activity.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    if sender
        .send(OAuthCleanupFailure {
            detail,
            severity: StatusSeverity::Warning,
            credential_id: None,
            resolved: false,
        })
        .is_err()
    {
        activity.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

pub(crate) fn report_oauth_cleanup_review(
    sender: &std::sync::mpsc::Sender<OAuthCleanupFailure>,
    activity: &std::sync::atomic::AtomicUsize,
    credential_id: String,
    detail: String,
) {
    activity.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    if sender
        .send(OAuthCleanupFailure {
            detail,
            severity: StatusSeverity::Warning,
            credential_id: Some(credential_id),
            resolved: false,
        })
        .is_err()
    {
        activity.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

pub(crate) fn report_oauth_cleanup_resolved(
    sender: &std::sync::mpsc::Sender<OAuthCleanupFailure>,
    activity: &std::sync::atomic::AtomicUsize,
    credential_id: String,
    detail: String,
) {
    activity.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    if sender
        .send(OAuthCleanupFailure {
            detail,
            severity: StatusSeverity::Success,
            credential_id: Some(credential_id),
            resolved: true,
        })
        .is_err()
    {
        activity.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// The application's full in-memory state. This struct lives in `ui` (rather
/// than the crate root) because it is fundamentally UI/controller shared
/// state: the fields are read and mutated across `ui::*` render code,
/// `controller::*` admission/completion logic, and `bootstrap`, which
/// constructs it. Fields are `pub(crate)` rather than private because that
/// crate-wide access is exactly what callers outside this module already
/// need.
pub(crate) struct App {
    pub(crate) form: Form,
    pub(crate) output: BoundedLineBuffer,
    pub(crate) receiver: Option<Receiver<Event>>,
    pub(crate) status: StatusMessage,
    pub(crate) preview: bool,
    /// The batch queue: durable rows in SQLite, read through a bounded
    /// presentation model.
    pub(crate) queue: crate::ui::queue_model::MailboxQueue,
    /// SQL-backed mailbox filtering, paging, and row reads run away from egui.
    pub(crate) queue_read_worker: Option<crate::ui::queue_read_worker::QueueReadWorker>,
    pub(crate) queue_read_error: Option<String>,
    pub(crate) queue_read_worker_required: bool,
    /// Recovery workspace view state (groups, open group, page).
    pub(crate) recovery: crate::ui::recovery::RecoveryState,
    pub(crate) waves: crate::ui::waves::WaveUi,
    pub(crate) settings_open: bool,
    pub(crate) bulk_search: String,
    pub(crate) bulk_state_filter: String,
    /// The wave whose members were selected with "Select wave", with that
    /// member set. Its concurrency and maintenance window apply only while
    /// the explicit selection is still exactly those members.
    pub(crate) bulk_wave: Option<(crate::core::Wave, std::collections::HashSet<String>)>,
    pub(crate) bulk_selected_ids: HashSet<String>,
    /// Compact representation for selecting the entire loaded queue. In this
    /// mode `bulk_selected_ids` is not populated; it stores only exclusions.
    pub(crate) bulk_all_selected: bool,
    /// The selection inspector is operator-opened; it never consumes table
    /// width merely because the queue has selected rows.
    pub(crate) bulk_inspector_open: bool,
    /// Set by the shell for the current frame so the mailbox page knows
    /// whether the inspector is already being rendered in a right panel.
    pub(crate) bulk_inspector_side_panel: bool,
    /// Per-frame selection projection shared by the drawer and page counts.
    pub(crate) bulk_selection_view: crate::ui::batch::SelectionView,
    /// Rebuild the selected-row projection only after queue/state/selection changes.
    pub(crate) bulk_selection_view_dirty: bool,
    /// A failed projection read retains the last good view and retries after
    /// this bounded delay.
    pub(crate) bulk_selection_retry_at: Option<std::time::Instant>,
    /// Error from the most recent selection projection refresh.
    pub(crate) bulk_selection_error: Option<String>,
    /// Table positions drawn last frame, used to prefetch the next frame's
    /// rows from the ledger.
    pub(crate) bulk_rendered_range: (usize, usize),
    /// Selected-review rows drawn last frame, prefetched independently from
    /// the mailbox table viewport.
    pub(crate) bulk_selection_rendered_range: (usize, usize),
    pub(crate) bulk_message: String,
    /// OS-keyring IDs typed on the Mailboxes page for rows without credentials.
    pub(crate) bulk_source_keyring_apply: String,
    pub(crate) bulk_destination_keyring_apply: String,
    pub(crate) advanced_open: bool,
    /// Draft fields for the typed exact folder-mapping editor.
    pub(crate) folder_mapping_source: String,
    pub(crate) folder_mapping_destination: String,
    pub(crate) folder_mapping_exclude: bool,
    /// Background read of both accounts' special-folder roles.
    pub(crate) folder_role_receiver: Option<
        Receiver<Result<crate::migration_plan::folder_roles::SpecialFolderProposal, String>>,
    >,
    pub(crate) folder_role_proposal:
        Option<crate::migration_plan::folder_roles::SpecialFolderProposal>,
    pub(crate) folder_role_error: Option<String>,
    pub(crate) engine_open: bool,
    pub(crate) store: core::StateStore,
    /// Persistent ledger path used to place interrupted verification stages
    /// beside the private state database. None means the session is already
    /// in-memory and cannot promise restartable staging.
    pub(crate) state_path: Option<PathBuf>,
    /// Held for the lifetime of the application. An advisory OS lock is
    /// released automatically if the process crashes, so a later instance
    /// can safely perform orphan recovery without killing a live sibling.
    pub(crate) _instance_lock: Option<InstanceLock>,
    /// Startup could not prove that every recorded process identity was
    /// gone or owned by this application. No new execution is allowed until
    /// the operator confirms the host has been checked.
    pub(crate) process_review_required: bool,
    pub(crate) persistence_available: bool,
    /// Set from the temporary-workspace warning or Settings: reopen the
    /// workspace this way, honoured only when switching is safe.
    pub(crate) workspace_restart_request: Option<crate::workspace_location::WorkspaceAction>,
    /// Open workspace folder that has not reported back yet, with the
    /// ledger whose folder it shows.
    pub(crate) folder_opening: Option<(PathBuf, crate::ui::bootstrap_failure::FolderOpening)>,
    /// Where chosen workspaces are remembered (`None` in unit tests), so an
    /// entry can be taken off the list from Settings.
    pub(crate) workspace_location: Option<crate::workspace_location::WorkspaceLocationFile>,
    /// Whether the listed workspaces' ledgers are there, for Settings.
    pub(crate) workspace_availability: crate::workspace_location::AvailabilityProbe,
    /// Where this workspace's location came from, for Settings.
    pub(crate) workspace_source: crate::workspace_location::WorkspaceSource,
    /// Other workspaces the person can switch to: the remembered recent
    /// ones and the default location, without the open one.
    pub(crate) workspace_choices: Vec<PathBuf>,
    /// Why durable state was unavailable at startup, for the diagnostic
    /// report; the status line is overwritten by later messages.
    pub(crate) persistence_detail: Option<String>,
    /// True only when the durable ledger is owned by another process. Kept
    /// typed so supervisors do not infer retry policy from diagnostics text.
    pub(crate) instance_lock_busy: bool,
    pub(crate) profile_available: bool,
    pub(crate) profile_revision: Option<crate::migration_plan::SavedProfileRevision>,
    /// The project currently selected by the operator for views and exports.
    /// This is deliberately separate from `active_run`, which is execution
    /// ownership and must never be inferred from UI selection.
    pub(crate) selected_project_id: Option<String>,
    /// Incremented whenever the selected project/workspace changes, including
    /// leaving a project and later selecting it again.
    pub(crate) workspace_generation: u64,
    /// The project browser normally keeps a compact recent index. This flag
    /// is set only when the operator explicitly asks for the searchable full
    /// project index.
    pub(crate) ui_all_projects_loaded: bool,
    /// A selected project that is not the current editable execution context
    /// is a historical read-only view. Keeping this explicit prevents the
    /// header/project browser from implying that the visible plan is safe to
    /// mutate or execute for that project.
    pub(crate) workspace_read_only: bool,
    pub(crate) projects_open: bool,
    pub(crate) project_search: String,
    /// Cached project-browser matches. The browser is repainted frequently;
    /// filtering by index avoids cloning every project on every frame.
    pub(crate) project_filter_query: String,
    pub(crate) project_filter_source_revision: u64,
    pub(crate) project_visible_indices: Vec<usize>,
    pub(crate) project_id: Option<String>,
    pub(crate) job_id: Option<String>,
    /// Process-local credential material used by the last successful dry
    /// preflight. Missing after restart intentionally requires revalidation.
    pub(crate) preflight_credential_fingerprint: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) active_run: Option<ActiveRunContext>,
    /// Optional operator-selected diagnostic transcript. Disabled by default
    /// because engine output may contain mailbox and folder metadata.
    pub(crate) diagnostic_logger: Option<Arc<DiagnosticLogger>>,
    /// Non-secret plan values captured for the active execution. The egui
    /// form remains visible while a run is active, but edits must not mutate
    /// the plan presented to the operator or the next retry.
    pub(crate) locked_profile: Option<Profile>,
    pub(crate) cancel_requested: Option<Arc<AtomicBool>>,
    pub(crate) preflight: Vec<(String, String, crate::controller::PreflightCheckStatus)>,
    pub(crate) capability_receiver: Option<Receiver<CapabilityProbeResult>>,
    pub(crate) capability_probe_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub(crate) capability_probe_request_id: Option<String>,
    pub(crate) capability_probe_fingerprint: Option<String>,
    /// Process-local digest of the two credential-bound account identities
    /// captured when the probe started. It is never persisted.
    pub(crate) capability_probe_credential_fingerprint: Option<String>,
    pub(crate) capability_observation_fingerprint: Option<String>,
    /// Credential identity used by the latest successful account test.
    pub(crate) capability_observation_credential_fingerprint: Option<String>,
    /// Last per-frame readiness staleness check; see `poll`.
    pub(crate) capability_staleness_checked_at: Option<std::time::Instant>,
    /// Organization-policy assurance minimum shown on the Plan view, with
    /// when it was read. The view renders every frame; the policy file is
    /// re-read at most once a second rather than on each repaint.
    pub(crate) policy_assurance_cache: Option<(
        std::time::Instant,
        Result<Option<core::AssuranceLevel>, String>,
    )>,
    /// Fresh authentication completed immediately before an IMAPS live run.
    /// Both digests are captured at probe launch and must still match when
    /// the run is admitted.
    pub(crate) live_auth_receiver: Option<Receiver<Result<LiveAuthProof, String>>>,
    pub(crate) manual_oauth_refresh_receiver: Option<Receiver<ManualOAuthRefreshResult>>,
    /// A streamed report export running on its own read-only connection:
    /// the artifact name and the export result.
    pub(crate) report_export_receiver: Option<Receiver<(&'static str, Result<(), String>)>>,
    /// Profile persistence may wait on cross-process OAuth locks or the OS
    /// keyring. Keep that work off the rendering thread and own the worker
    /// until its result has been applied.
    pub(crate) profile_save_receiver: Option<Receiver<Result<ProfileSaveResult, String>>>,
    pub(crate) profile_save_worker: Option<std::thread::JoinHandle<()>>,
    pub(crate) profile_repair_confirmation_open: bool,
    /// Whether the user [0] and server [1] fields of the source [0] and
    /// destination [1] account cards have been edited or left, so empty
    /// "required" fields are flagged only after the operator used them.
    pub(crate) account_fields_touched: [[bool; 2]; 2],
    /// The first-run action should land the operator in the first field they
    /// need to fill, rather than making them locate it on the Plan page.
    pub(crate) focus_source_user_after_navigation: bool,
    /// Opt-in lookup of a domain's published IMAP settings, one per account
    /// (0 = source), so one slow domain never blocks the other account.
    pub(crate) autoconfig_receivers: [Option<Receiver<AutoconfigLookup>>; 2],
    /// The account identity each pending lookup was started for, including
    /// its normalized mail domains and generation. Results from an earlier
    /// edit are stale even when the account is later changed back. A lookup
    /// is pending exactly while its request is set.
    pub(crate) autoconfig_requests: [Option<AutoconfigRequest>; 2],
    /// A server or user-name change waiting for review because the account
    /// already has credentials (0 = source).
    pub(crate) endpoint_reviews: [Option<EndpointReview>; 2],
    /// Each account's most recent lookup worker, kept after Cancel until the
    /// worker has really ended so a new lookup waits for it.
    pub(crate) autoconfig_controls: [Option<crate::mail_autoconfig::LookupControl>; 2],
    /// Bounds how many lookup workers run at once.
    pub(crate) autoconfig_slots: crate::mail_autoconfig::LookupSlots,
    /// Keyring IDs created by the account card's "Remember" button (0 =
    /// source) while their store is pending, so a failed store can remove
    /// the reference again and say the password is kept for this session.
    pub(crate) remember_credential_ids: [Option<String>; 2],
    /// Published login names awaiting explicit confirmation, scoped to the
    /// account identity and project for which discovery completed.
    pub(crate) autoconfig_username_suggestions: [Option<UsernameSuggestion>; 2],
    /// The last account test outcome per account (0 = source), bound to the
    /// account identity it tested. Editing the account makes it inapplicable.
    pub(crate) account_checks: [Option<AccountCheck>; 2],
    /// Account identities captured when "Test both accounts" started.
    pub(crate) account_check_pending: Option<[String; 2]>,
    /// Engine install/check worker for the engine dialog.
    pub(crate) engine_setup_receiver: Option<Receiver<crate::ui::engine::EngineSetupMessage>>,
    pub(crate) engine_setup_cancel: Option<Arc<AtomicBool>>,
    pub(crate) engine_setup_progress: Option<crate::engine_install::InstallProgress>,
    pub(crate) engine_setup_status: Option<(String, StatusSeverity)>,
    pub(crate) engine_configuration_generation: u64,
    pub(crate) engine_configuration_path: Option<String>,
    pub(crate) engine_check_identity: Option<crate::ui::engine::EngineCheckIdentity>,
    pub(crate) engine_presence_identity: Option<crate::ui::engine::EngineCheckIdentity>,
    /// What the automatic engine check found; drives the setup banner on
    /// Overview and Plan so a missing engine is visible before preflight.
    pub(crate) engine_presence: crate::ui::engine::EnginePresence,
    pub(crate) keyring_operation_receiver:
        Option<Receiver<crate::ui::keyring_ops::KeyringOperationResult>>,
    pub(crate) keyring_credential_checks: [Option<KeyringCredentialCheck>; 2],
    pub(crate) keyring_credential_check_pending: [Option<String>; 2],
    pub(crate) oauth_authorization_receiver: Option<Receiver<OAuthAuthorizationMessage>>,
    pub(crate) oauth_authorization_active_request: Option<(String, bool, String)>,
    pub(crate) oauth_authorization_cancel: Option<Arc<AtomicBool>>,
    pub(crate) oauth_authorization_stage: Option<OAuthAuthorizationStage>,
    pub(crate) oauth_cleanup_sender: std::sync::mpsc::Sender<OAuthCleanupFailure>,
    pub(crate) oauth_cleanup_receiver: std::sync::mpsc::Receiver<OAuthCleanupFailure>,
    pub(crate) oauth_cleanup_activity: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) oauth_cleanup_workers: Vec<std::thread::JoinHandle<()>>,
    pub(crate) oauth_cleanup_review_ids: Vec<String>,
    pub(crate) oauth_cleanup_confirmation: Option<String>,
    pub(crate) oauth_authorization_provider: String,
    pub(crate) oauth_authorization_tenant: String,
    pub(crate) oauth_authorization_client_id: String,
    /// Client IDs and tenants of earlier successful sign-ins (no secrets).
    pub(crate) oauth_registrations: crate::oauth_onboarding::ClientRegistrations,
    pub(crate) oauth_authorization_client_secret: SecretString,
    pub(crate) oauth_authorization_login_hint: String,
    /// Last manually selected OAuth login hint per account, bound to the
    /// account identity so an address edit cannot revive an old hint.
    pub(crate) oauth_authorization_login_hints: [Option<(String, String)>; 2],
    /// Account identity the login hint was filled for. When any part of
    /// that identity changes, the hint is refilled from the mailbox user.
    pub(crate) oauth_authorization_hint_account: Option<(bool, String)>,
    /// Incremented whenever an account identity is invalidated. OAuth
    /// requests cannot become current again after an edit-and-revert cycle.
    pub(crate) account_generations: [u64; 2],
    pub(crate) oauth_authorization_source: bool,
    pub(crate) oauth_authorization_redirect_uri: String,
    pub(crate) oauth_authorization_result: Option<OAuthAuthorizationResult>,
    /// Account card (true = source) whose inline browser sign-in is open.
    pub(crate) plan_oauth_connect_side: Option<bool>,
    /// Keyring ID each card proposed; it is not a saved sign-in
    /// until an authorization is stored under it.
    pub(crate) oauth_keyring_draft: [Option<String>; 2],
    /// Loading an OS-keyring credential can involve IPC and must not block an
    /// egui frame. The cloned form is returned only after the worker has
    /// completed the load.
    pub(crate) start_credentials_receiver: Option<Receiver<Result<Form, String>>>,
    pub(crate) start_credentials_plan: Option<String>,
    pub(crate) credentials_ready_for_start: bool,
    pub(crate) live_auth_proof: Option<LiveAuthProof>,
    pub(crate) source_capabilities: Option<core::ServerCapabilities>,
    pub(crate) destination_capabilities: Option<core::ServerCapabilities>,
    pub(crate) live_confirm_open: bool,
    pub(crate) live_confirm_focus_requested: bool,
    pub(crate) live_confirmed: bool,
    pub(crate) live_confirmation_plan: Option<String>,
    /// Extra acknowledgement when mailbox logins or authenticated INBOX
    /// identity indicate the two endpoints may reach one physical mailbox.
    pub(crate) mailbox_identity_acknowledged: bool,
    pub(crate) durability_error: bool,
    pub(crate) durability_recovery_pending: bool,
    pub(crate) stop_confirm_open: bool,
    pub(crate) stop_confirm_focus_requested: bool,
    /// Reason being typed in the hold dialog; `Some` while it is open.
    pub(crate) hold_draft: Option<String>,
    pub(crate) hold_focus_requested: bool,
    /// Outcome of the last hold or resume, shown in the banner area.
    pub(crate) hold_message: Option<(bool, String)>,
    /// Closing the desktop would terminate its controller and interrupt the
    /// engine; require the operator to acknowledge that boundary first.
    pub(crate) close_during_run_confirm_open: bool,
    pub(crate) keyring_open: bool,
    pub(crate) credential_delete_confirmation: Option<CredentialDeleteTarget>,
    pub(crate) credential_delete_focus_requested: bool,
    /// Session-only editor buffers for an automatic OAuth refresh
    /// configuration. Populated by the operator, then written into the OS
    /// keyring by `store_oauth_refresh_config`; never persisted to the
    /// profile or the durable ledger.
    pub(crate) oauth_refresh_editor_endpoint: String,
    pub(crate) oauth_refresh_editor_client_id: String,
    pub(crate) oauth_refresh_editor_client_secret: SecretString,
    pub(crate) oauth_refresh_editor_refresh_token: SecretString,
    pub(crate) active_view: WorkspaceView,
    pub(crate) pending_evidence: Option<core::MailboxEvidence>,
    /// Why the current run's post-transfer verification produced no
    /// evidence, recorded as the terminal run detail.
    pub(crate) pending_verification_failure: Option<String>,
    pub(crate) pending_mismatches: core::MismatchSet,
    pub(crate) pending_batch_evidence: HashMap<String, core::MailboxEvidence>,
    pub(crate) pending_batch_mismatches: HashMap<String, core::MismatchSet>,
    pub(crate) pending_checkpoint: Option<String>,
    pub(crate) pending_batch_checkpoints: HashMap<String, String>,
    /// Execution diagnostics that could not yet be committed. These remain
    /// in memory and are retried before later terminal events are handled.
    pub(crate) pending_db_events: Vec<PendingDbEvent>,
    /// Events deferred because their durable predecessor could not be
    /// committed. Keeping them here prevents a child completion from being
    /// silently lost when SQLite is temporarily unavailable.
    pub(crate) deferred_events: VecDeque<Event>,
    pub(crate) run_started_at: Option<std::time::Instant>,
    pub(crate) dark_mode: bool,
    pub(crate) theme: ThemeKind,
    pub(crate) ui_scale: f32,
    pub(crate) language: UiLanguage,
    /// The person hid the guided first-migration steps on Overview.
    pub(crate) first_migration_guide_hidden: bool,
    /// Operator/agency name and contact line applied to customer-proof
    /// exports. Independent of the migration plan/profile; see
    /// `branding::OperatorBranding`.
    pub(crate) branding: crate::branding::OperatorBranding,
    pub(crate) bulk_live_confirm_open: bool,
    pub(crate) bulk_live_confirm_focus_requested: bool,
    pub(crate) bulk_live_confirmed: bool,
    /// Explicit acknowledgement, inside the open confirmation, that the
    /// plan may remove destination-only state. Reset whenever it closes.
    pub(crate) bulk_destination_loss_acknowledged: bool,
    /// Case-folded destination collisions are ambiguous for generic IMAP
    /// endpoints and require acknowledgement inside the live confirmation.
    pub(crate) bulk_destination_case_acknowledged: bool,
    /// Source/destination identity review is independent from destination
    /// name case-folding acknowledgement.
    pub(crate) bulk_mailbox_identity_acknowledged: bool,
    pub(crate) live_destination_loss_acknowledged: bool,
    pub(crate) bulk_confirmation_summary: Option<BatchActionPlan>,
    /// Proof of what the operator saw when they opened the confirmation dialog.
    /// Must match exactly when they click "Confirm" or the dialog re-opens.
    pub(crate) bulk_confirmation_identity: Option<BatchConfirmationIdentity>,
    pub(crate) bulk_mode: BatchExecutionMode,
    pub(crate) bulk_clear_confirm_open: bool,
    pub(crate) pending_bulk_import: Option<std::path::PathBuf>,
    pub(crate) pending_plaintext_import: Option<std::path::PathBuf>,
    pub(crate) bulk_plaintext_import_acknowledged: bool,
    pub(crate) plaintext_import_dialog_acknowledged: bool,
    pub(crate) pending_sheet_import: Option<PendingSheetImport>,
    pub(crate) bulk_sheet_index: usize,
    pub(crate) bulk_import_receiver: Option<Receiver<Result<BulkImportResult, String>>>,
    /// Full queue admission runs away from the render thread; the token is
    /// honoured before durable admission and by the execution worker after it.
    pub(crate) batch_admission_receiver:
        Option<Receiver<Result<crate::controller::BatchAdmissionCompletion, String>>>,
    pub(crate) batch_admission_cancel: Option<BatchAdmissionCancel>,
    pub(crate) bulk_live_run: bool,
    /// Live retry scope defaults to unresolved rows and is process-local UI
    /// state; durable child/run IDs remain the execution identity.
    pub(crate) bulk_retry_scope: BulkRetryScope,
    pub(crate) verification_exception_operator: String,
    pub(crate) verification_exception_reason: String,
    pub(crate) verification_search: String,
    pub(crate) verification_filter: String,
    pub(crate) verification_attention_reason: Option<core::AttentionReason>,
    pub(crate) verification_visible_indices: Vec<usize>,
    pub(crate) verification_filter_cache_search: String,
    pub(crate) verification_filter_cache_state: String,
    pub(crate) verification_filter_cache_reason: Option<core::AttentionReason>,
    pub(crate) verification_filter_cache_offset: u32,
    pub(crate) verification_filter_cache_revision: Option<i64>,
    pub(crate) verification_filter_cache_project: Option<String>,
    pub(crate) verification_filter_cache_rows: usize,
    pub(crate) activity_show_all: bool,
    pub(crate) activity_search: String,
    pub(crate) activity_status_filter: String,
    pub(crate) reopen_reason: String,
    /// Database-backed UI read model. Rendering consumes this cache instead
    /// of issuing SQLite queries on every egui repaint.
    pub(crate) ui_snapshot: WorkspaceSnapshot,
    /// Presentation-only telemetry for the current run (Activity view).
    pub(crate) run_telemetry: crate::controller::telemetry::RunTelemetry,
    /// Maintenance window for the ETA check, `HH:MM-HH:MM[@days]`.
    pub(crate) activity_window_spec: String,
    /// GUI-only read-model worker; `None` keeps the synchronous refresh path.
    pub(crate) snapshot_worker: Option<crate::ui::snapshot_worker::SnapshotWorker>,
    pub(crate) historical_mailbox_offset: u32,
    pub(crate) historical_mailbox_cursor: Option<i64>,
    pub(crate) historical_mailbox_cursor_stack: Vec<Option<i64>>,
    pub(crate) verification_offset: u32,
    pub(crate) verification_cursor: Option<i64>,
    pub(crate) verification_cursor_stack: Vec<Option<i64>>,
    pub(crate) mismatch_inspector: super::mismatch_inspector::MismatchInspector,
    /// Folder names behind mismatch folder digests, as observed by
    /// verifications in this process. Never persisted.
    pub(crate) observed_folder_names: super::mismatch_inspector::ObservedFolderNames,
    pub(crate) source_provider: ProviderPreset,
    pub(crate) destination_provider: ProviderPreset,
}

impl Drop for App {
    fn drop(&mut self) {
        // Close the read-only SQLite connections and join their workers while
        // the owning StateStore and workspace lock are still alive. This is
        // an explicit shutdown acknowledgement: callers may remove or move
        // workspace storage as soon as dropping App returns.
        drop(self.queue_read_worker.take());
        drop(self.snapshot_worker.take());
        if let Some(worker) = self.profile_save_worker.take() {
            let _ = worker.join();
        }
        for worker in self.oauth_cleanup_workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Pre-live readiness and quota checks remain in `imap_probe`; this root module
/// only wires the shared result into the application controller.
impl App {
    /// Save an immutable form snapshot without holding up the GUI while the
    /// OAuth lock or operating-system keyring responds.
    pub(crate) fn start_profile_save(&mut self) {
        if !self.workspace_switch_allowed() {
            self.set_status(
                self.language
                    .message("ui.profile-save-waits-for-background-work"),
                StatusSeverity::Warning,
            );
            return;
        }
        if self.profile_save_receiver.is_some() {
            return;
        }
        let form = self.form.clone();
        let Some(expected_revision) = self.profile_revision.clone() else {
            self.set_status(
                self.language.message("ui.profile-save-reload-before-retry"),
                StatusSeverity::Warning,
            );
            return;
        };
        let attached_ids: Vec<String> = [
            form.profile.source_oauth_refresh_credential_id.trim(),
            form.profile.destination_oauth_refresh_credential_id.trim(),
        ]
        .into_iter()
        .filter(|id| crate::oauth_authorize::is_generated_refresh_credential_id(id))
        .map(str::to_owned)
        .collect();
        self.start_profile_save_task(move || {
            form.save_with_revision(&expected_revision)
                .map(|profile_revision| ProfileSaveResult {
                    attached_ids,
                    repair_backup: None,
                    profile_revision,
                })
        });
    }

    pub(crate) fn start_profile_repair(&mut self) {
        if !self.workspace_switch_allowed() {
            self.set_status(
                self.language
                    .message("ui.profile-save-waits-for-background-work"),
                StatusSeverity::Warning,
            );
            return;
        }
        if self.profile_save_receiver.is_some() {
            return;
        }
        let form = self.form.clone();
        let Some(expected_revision) = self.profile_revision.clone() else {
            self.set_status(
                self.language.message("ui.profile-save-reload-before-retry"),
                StatusSeverity::Warning,
            );
            return;
        };
        let attached_ids = generated_profile_oauth_ids(&form);
        self.start_profile_save_task(move || {
            form.replace_unreadable_saved_profile(&expected_revision)
                .map(|(backup, profile_revision)| ProfileSaveResult {
                    attached_ids,
                    repair_backup: Some(backup),
                    profile_revision,
                })
        });
    }

    fn start_profile_save_task(
        &mut self,
        task: impl FnOnce() -> Result<ProfileSaveResult, String> + Send + 'static,
    ) {
        if self.profile_save_receiver.is_some() {
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        match std::thread::Builder::new()
            .name("mailswiftsync-profile-save".into())
            .spawn(move || {
                let _ = sender.send(task());
            }) {
            Ok(worker) => {
                self.profile_save_worker = Some(worker);
                self.profile_save_receiver = Some(receiver);
                self.set_status(
                    self.language.message("ui.saving-profile"),
                    StatusSeverity::Info,
                );
            }
            Err(error) => self.set_status(
                format!("Could not start profile save: {error}"),
                StatusSeverity::Error,
            ),
        }
    }

    pub(crate) fn bulk_selection_count(&self) -> usize {
        if self.bulk_all_selected {
            self.queue
                .len()
                .saturating_sub(self.bulk_selected_ids.len())
        } else {
            self.bulk_selected_ids.len()
        }
    }

    pub(crate) fn bulk_selection_is_empty(&self) -> bool {
        self.bulk_selection_count() == 0
    }

    pub(crate) fn queue_read_request(&self) -> crate::ui::queue_model::QueueReadRequest {
        let same_filter = self.queue.current_filter_matches(
            &self.bulk_search,
            &self.bulk_state_filter,
            self.bulk_selection_is_empty(),
        );
        let (start, end) = if same_filter {
            self.bulk_rendered_range
        } else {
            (0, 0)
        };
        let visible_count = self.queue.visible_count();
        let start = start.saturating_sub(64).min(visible_count);
        let end = end
            .saturating_add(64)
            .max(start.saturating_add(64))
            .min(visible_count.max(start.saturating_add(64)));
        let selection_summary_requested = self.bulk_selection_view_dirty || !same_filter;
        let mut selected_ids = if selection_summary_requested {
            self.bulk_selected_ids.iter().cloned().collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        selected_ids.sort();
        let (selected_start, selected_end) = self.bulk_selection_rendered_range;
        let selected_len = self.bulk_selection_view.rows.len();
        let selected_start = if selected_start >= selected_len {
            0
        } else {
            selected_start.saturating_sub(16)
        };
        let selected_end = selected_end
            .saturating_add(16)
            .max(selected_start.saturating_add(32))
            .min(selected_len);
        let load_rowids = self
            .bulk_selection_view
            .rows
            .get(selected_start..selected_end)
            .unwrap_or_default()
            .to_vec();
        let mut load_job_ids = Vec::new();
        if self.queue.project_id().is_some()
            && self.active_view == crate::ui::WorkspaceView::Activity
        {
            let mut seen = std::collections::HashSet::new();
            let mut include = |job_id: &str| {
                if load_job_ids.len() < crate::ui::queue_model::MAX_ACTIVITY_LABEL_ROWS
                    && seen.insert(job_id.to_owned())
                {
                    load_job_ids.push(job_id.to_owned());
                }
            };
            for (job_id, _) in self.run_telemetry.active_jobs() {
                include(job_id);
            }
            let now = std::time::Instant::now();
            for (job_id, _) in self.run_telemetry.pending_retries(now) {
                include(job_id);
            }
            if let Some(job_id) = self
                .run_telemetry
                .latest_failure()
                .and_then(|failure| failure.job_id.as_deref())
            {
                include(job_id);
            }
        }
        // active_jobs() is ordered by most recent progress, which can change
        // between frames even when the set of visible jobs does not. Keep the
        // queue worker request stable so progress events do not cause extra
        // SQLite label lookups.
        load_job_ids.sort_unstable();
        crate::ui::queue_model::QueueReadRequest {
            project_id: self.queue.project_id().map(str::to_owned),
            len: self.queue.len(),
            generation: self.queue.generation(),
            search: self.bulk_search.clone(),
            state_filter: self.bulk_state_filter.clone(),
            page_matches: self.bulk_selection_is_empty(),
            page_range: start..end,
            load_rowids,
            load_job_ids,
            transient: self.queue.transient_snapshot(),
            selected_ids,
            all_selected: self.bulk_all_selected,
            selection_summary_requested,
            force_filter: false,
        }
    }

    pub(crate) fn bulk_is_selected(&self, job_id: &str) -> bool {
        if self.bulk_all_selected {
            !self.bulk_selected_ids.contains(job_id)
        } else {
            self.bulk_selected_ids.contains(job_id)
        }
    }

    /// The selected wave, if the current selection is still exactly its
    /// members (an edited selection no longer runs as that wave).
    pub(crate) fn selected_wave(&self) -> Option<&crate::core::Wave> {
        let (wave, members) = self.bulk_wave.as_ref()?;
        (!self.bulk_all_selected && self.bulk_selected_ids == *members).then_some(wave)
    }

    /// The plan a batch runs with: selected-wave concurrency and aggregate
    /// throughput limits both cap the configured worker count. Used for the
    /// confirmed action plan, admission, the job loader, and worker count.
    pub(crate) fn effective_batch_profile(&self) -> crate::Profile {
        let mut profile = self.form.profile.clone();
        if let Some(limit) = self
            .selected_wave()
            .and_then(|wave| wave.settings.concurrency)
        {
            let current =
                crate::migration_plan::effective_batch_concurrency(profile.batch_concurrency);
            profile.batch_concurrency = current.min(limit as usize);
        }
        if profile.effective_engine() == crate::core::Engine::ImapSync {
            profile.batch_concurrency =
                crate::migration_plan::effective_batch_concurrency_for_limits(
                    profile.batch_concurrency,
                    profile.max_messages_per_second,
                    profile.max_bytes_per_second,
                );
        }
        profile
    }

    pub(crate) fn clear_bulk_selection(&mut self) {
        self.bulk_selected_ids.clear();
        self.bulk_all_selected = false;
        self.bulk_selection_view_dirty = true;
    }

    pub(crate) fn select_all_bulk_rows(&mut self) {
        self.bulk_selected_ids.clear();
        self.bulk_all_selected = true;
        self.bulk_selection_view_dirty = true;
    }

    pub(crate) fn bulk_selection_scope(&self) -> crate::controller::SelectionScope {
        if self.bulk_all_selected {
            crate::controller::SelectionScope::AllMatching {
                filter: String::new(),
                state: "all".to_owned(),
                excluded_ids: self.bulk_selected_ids.clone(),
            }
        } else {
            crate::controller::SelectionScope::Explicit(self.bulk_selected_ids.clone())
        }
    }

    pub(crate) fn set_status(&mut self, message: impl Into<String>, severity: StatusSeverity) {
        self.status = StatusMessage::new(message, severity);
    }

    /// Text to paste into a request for help. It names the build, platform,
    /// engine, and how far the plan got, and nothing that identifies an
    /// account, server, or message.
    pub(crate) fn support_summary(&self) -> String {
        use crate::ui::engine::EnginePresence;
        let engine = match &self.engine_presence {
            EnginePresence::Unchecked => "not checked".to_owned(),
            EnginePresence::Checking => "checking".to_owned(),
            EnginePresence::Qualified => "imapsync, qualified version".to_owned(),
            EnginePresence::Unqualified(version) => {
                format!("imapsync {version}, not the qualified version")
            }
            EnginePresence::Missing => "imapsync not found".to_owned(),
        };
        let method = match self.form.engine() {
            core::Engine::Dovecot => "Dovecot (doveadm)",
            _ => "imapsync",
        };
        let step = match self.current_plan_workflow_step() {
            crate::ui::app::PlanWorkflowStep::Assess => "assess configuration",
            crate::ui::app::PlanWorkflowStep::TestAccounts => "test accounts",
            crate::ui::app::PlanWorkflowStep::DryPreflight => "run preflight",
            crate::ui::app::PlanWorkflowStep::StartLive => "start live migration",
        };
        format!(
            "MailSwiftSync support summary\nVersion: {} ({})\nPlatform: {} {}\nMigration method: {method}\nEngine: {engine}\nNext plan step: {step}\nRun active: {}\nStatus severity: {:?}\nRetained diagnostic lines: {}\n\nAccounts, servers, passwords, and engine output are intentionally omitted; use the sanitized support-bundle command for durable diagnostics.",
            env!("CARGO_PKG_VERSION"),
            option_env!("MAILSWIFTSYNC_GIT_SHA").unwrap_or("git unknown"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            self.running(),
            self.status.severity,
            self.output.len(),
        )
    }

    pub(crate) fn theme_colors(&self) -> ThemeColors {
        ThemeColors::for_theme(self.theme, self.dark_mode)
    }

    pub(crate) fn cached_report_mailbox(
        &self,
        job_id: &str,
    ) -> Option<&core::ReportMailboxSnapshot> {
        self.ui_snapshot
            .verification_rows
            .iter()
            .find(|mailbox| mailbox.job.id == job_id)
    }

    pub(crate) fn snapshot_refresh_options(&self) -> crate::ui::OwnedRefreshOptions {
        crate::ui::OwnedRefreshOptions {
            active_project_id: self.active_project_id().map(str::to_owned),
            all_projects_loaded: self.ui_all_projects_loaded,
            mailbox_offset: if self.workspace_read_only {
                self.historical_mailbox_offset
            } else {
                0
            },
            mailbox_cursor: if self.workspace_read_only {
                self.historical_mailbox_cursor
            } else {
                None
            },
            verification_offset: self.verification_offset,
            verification_cursor: self.verification_cursor,
            verification_attention_reason: self.verification_attention_reason,
            load_report: matches!(
                self.active_view,
                WorkspaceView::Overview
                    | WorkspaceView::Mailboxes
                    | WorkspaceView::Activity
                    | WorkspaceView::Verification
            ),
            load_runs: self.active_view == WorkspaceView::Activity,
        }
    }

    /// Move read-model refreshes onto a worker with its own read-only
    /// connection, so SQLite contention cannot stall egui frames. Returns
    /// whether the worker started; without one, refresh stays synchronous.
    pub(crate) fn enable_snapshot_worker(&mut self) -> bool {
        if self.snapshot_worker.is_some() {
            return true;
        }
        let Some(path) = self
            .state_path
            .clone()
            .filter(|_| self.persistence_available)
        else {
            return false;
        };
        match crate::ui::snapshot_worker::SnapshotWorker::spawn(path) {
            Ok(worker) => {
                self.snapshot_worker = Some(worker);
                true
            }
            Err(error) => {
                push_visible_output(
                    &mut self.output,
                    format!(
                        "[read-model] worker unavailable; refreshing on the UI thread: {error}"
                    ),
                );
                false
            }
        }
    }

    pub(crate) fn enable_queue_read_worker(&mut self) -> bool {
        if self.queue_read_worker.is_some() {
            return true;
        }
        let Some(path) = self
            .state_path
            .clone()
            .filter(|_| self.persistence_available)
        else {
            return false;
        };
        self.queue_read_worker_required = true;
        match crate::ui::queue_read_worker::QueueReadWorker::spawn(path) {
            Ok(worker) => {
                self.queue_read_worker = Some(worker);
                true
            }
            Err(error) => {
                self.queue_read_error = Some(format!(
                    "Could not start mailbox queue read worker: {error}"
                ));
                false
            }
        }
    }

    /// Refresh the database-backed UI read model at a low frequency. egui may
    /// repaint many times per second while a process is producing output;
    /// those repaints must not turn into repeated SQLite reads.
    pub(crate) fn refresh_ui_snapshot(&mut self) {
        let options = self.snapshot_refresh_options();
        if let Some(worker) = self.snapshot_worker.as_mut() {
            match worker.poll(&mut self.ui_snapshot, &options) {
                crate::ui::snapshot_worker::SnapshotPoll::Failed(error) => {
                    self.snapshot_worker = None;
                    push_visible_output(
                        &mut self.output,
                        format!("[read-model] {error}; refreshing on the UI thread"),
                    );
                }
                _ => return,
            }
        }
        self.ui_snapshot.refresh(&self.store, options.borrowed());
    }

    pub(crate) fn refresh_ui_snapshot_now(&mut self) {
        match self.snapshot_worker.as_mut() {
            Some(worker) => worker.request_invalidation(),
            None => self.ui_snapshot.invalidate(),
        }
        self.refresh_ui_snapshot();
    }

    pub(crate) fn apply_provider_preset(&mut self, source: bool, preset: ProviderPreset) {
        self.apply_provider_preset_with_auth(source, preset, None);
    }

    /// Fill one account's settings from a provider preset. A provider, server
    /// or sign-in change invalidates its credentials and test results.
    pub(crate) fn apply_provider_preset_with_auth(
        &mut self,
        source: bool,
        preset: ProviderPreset,
        auth_override: Option<&str>,
    ) {
        let defaults = preset.defaults();
        let new_auth = auth_override.unwrap_or(defaults.auth);
        let provider_changed = self.effective_provider(source) != preset;
        let (host, port, tls, auth) = if source {
            (
                &mut self.form.profile.source_host,
                &mut self.form.profile.source_port,
                &mut self.form.profile.source_tls,
                &mut self.form.profile.source_auth,
            )
        } else {
            (
                &mut self.form.profile.destination_host,
                &mut self.form.profile.destination_port,
                &mut self.form.profile.destination_tls,
                &mut self.form.profile.destination_auth,
            )
        };
        let identity_changed = provider_changed
            || account_endpoint_changed(host, auth, defaults.host, new_auth)
            || (!host.trim().is_empty() && (port != defaults.port || tls != defaults.tls));
        *host = defaults.host.into();
        *port = defaults.port.into();
        *tls = defaults.tls.into();
        *auth = new_auth.into();
        if identity_changed {
            self.forget_account_credentials(source);
        }
        if source {
            self.source_provider = preset;
        } else {
            self.destination_provider = preset;
        }
    }

    pub(crate) fn current_editable_project_id(&self) -> Option<&str> {
        self.active_run
            .as_ref()
            .map(|run| run.project_id.as_str())
            .or(self.queue.project_id())
            .or(self.project_id.as_deref())
    }

    pub(crate) fn select_workspace_project(&mut self, project_id: String) {
        if self.running() {
            self.set_status(
                "Project switching is disabled while a migration is running.",
                StatusSeverity::Warning,
            );
            return;
        }
        let editable_id = self.current_editable_project_id().map(str::to_owned);
        self.workspace_read_only = editable_id.as_deref() != Some(project_id.as_str());
        self.set_selected_project_id(Some(project_id));
        self.historical_mailbox_offset = 0;
        self.historical_mailbox_cursor = None;
        self.historical_mailbox_cursor_stack.clear();
        self.verification_offset = 0;
        self.verification_cursor = None;
        self.verification_cursor_stack.clear();
        self.active_view = WorkspaceView::Overview;
        if let Some(cancel) = &self.capability_probe_cancel {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
        self.capability_receiver = None;
        self.capability_probe_cancel = None;
        self.capability_probe_request_id = None;
        self.capability_probe_fingerprint = None;
        self.capability_probe_credential_fingerprint = None;
        self.capability_observation_fingerprint = None;
        self.capability_observation_credential_fingerprint = None;
        // Selection changes must invalidate the throttled read-model refresh
        // immediately. Otherwise the header can render the new selection
        // while still holding the previous project's cached rows.
        self.refresh_ui_snapshot_now();
        if self.workspace_read_only {
            self.preflight.clear();
            self.source_capabilities = None;
            self.destination_capabilities = None;
            self.set_status(
                "Viewing a historical project read-only. Start a new migration to edit or execute a plan.",
                StatusSeverity::Info,
            );
        }
    }

    pub(crate) fn set_selected_project_id(&mut self, project_id: Option<String>) {
        if self.selected_project_id != project_id {
            self.workspace_generation = self.workspace_generation.wrapping_add(1);
            self.selected_project_id = project_id;
        }
    }

    pub(crate) fn active_project_id(&self) -> Option<&str> {
        preferred_project_id(
            self.active_run.as_ref().map(|run| run.project_id.as_str()),
            self.selected_project_id.as_deref(),
            self.queue.project_id(),
            self.project_id.as_deref(),
        )
    }

    pub(crate) fn running(&self) -> bool {
        self.receiver.is_some() || self.batch_admission_receiver.is_some()
    }

    pub(crate) fn oauth_cleanup_active(&self) -> bool {
        self.oauth_cleanup_activity
            .load(std::sync::atomic::Ordering::Acquire)
            > 0
    }

    /// Whether the workspace can be replaced now without losing work.
    ///
    /// Replacing it drops this application state, and with it every result
    /// channel. Work whose result or side effect matters must have ended:
    /// a migration, an account sign-in or connection test, a folder check,
    /// browser sign-in or token refresh, saving or reading credentials in
    /// the system store, engine setup, a bulk import, or a report export.
    /// Passive work does not block: the snapshot and queue readers only read
    /// the ledger and stop once their requests end, retry countdowns are
    /// display only, and a mail settings lookup is discarded exactly as if
    /// it had been cancelled.
    pub(crate) fn workspace_switch_allowed(&self) -> bool {
        !(self.running()
            || self.capability_receiver.is_some()
            || self.live_auth_receiver.is_some()
            || self.manual_oauth_refresh_receiver.is_some()
            || self.report_export_receiver.is_some()
            || self.profile_save_receiver.is_some()
            || self.folder_role_receiver.is_some()
            || self.keyring_operation_receiver.is_some()
            || self.engine_setup_receiver.is_some()
            || self.oauth_authorization_receiver.is_some()
            || self.oauth_cleanup_active()
            || self.start_credentials_receiver.is_some()
            || self.bulk_import_receiver.is_some())
    }

    /// A pending request to reopen the workspace. It is consumed either
    /// way: when switching is not safe it is refused with a status message,
    /// never kept to fire later when the person no longer expects it.
    pub(crate) fn take_workspace_restart_request(
        &mut self,
    ) -> Option<crate::workspace_location::WorkspaceAction> {
        let request = self.workspace_restart_request.take()?;
        if !self.workspace_switch_allowed() {
            let message = self.language.message("ui.workspace-switch-wait").to_owned();
            self.set_status(message, crate::StatusSeverity::Warning);
            return None;
        }
        Some(request)
    }

    /// Any background channel that `poll` must keep draining.
    pub(crate) fn background_work_pending(&self) -> bool {
        self.running()
            || self.capability_receiver.is_some()
            || self.live_auth_receiver.is_some()
            || self.manual_oauth_refresh_receiver.is_some()
            || self.report_export_receiver.is_some()
            || self.profile_save_receiver.is_some()
            || self.folder_role_receiver.is_some()
            || self
                .snapshot_worker
                .as_ref()
                .is_some_and(crate::ui::snapshot_worker::SnapshotWorker::in_flight)
            || self
                .queue_read_worker
                .as_ref()
                .is_some_and(crate::ui::queue_read_worker::QueueReadWorker::in_flight)
            || self.keyring_operation_receiver.is_some()
            || self.engine_setup_receiver.is_some()
            || self.autoconfig_receivers.iter().any(Option::is_some)
            || self.autoconfig_stopping(true)
            || self.autoconfig_stopping(false)
            || self
                .run_telemetry
                .has_live_countdowns(std::time::Instant::now())
            || self.oauth_authorization_receiver.is_some()
            || self
                .oauth_cleanup_activity
                .load(std::sync::atomic::Ordering::Acquire)
                > 0
            || self.start_credentials_receiver.is_some()
            || self.bulk_import_receiver.is_some()
            || self.folder_opening.is_some()
    }

    /// Report a folder opener's failure once it is known.
    pub(crate) fn poll_folder_opening(&mut self) {
        let Some((path, opening)) = &self.folder_opening else {
            return;
        };
        let Some(result) = opening.poll() else {
            return;
        };
        let path = path.clone();
        self.folder_opening = None;
        if let Err(error) = result {
            let message =
                crate::ui::bootstrap_failure::folder_open_failure(self.language, &path, &error);
            self.set_status(message, crate::StatusSeverity::Warning);
        }
    }
    pub(crate) fn report_store_error<E: Display>(
        &mut self,
        operation: &str,
        result: Result<(), E>,
    ) {
        if let Err(error) = result {
            self.durability_error = true;
            push_visible_output(
                &mut self.output,
                format!("[durability] {operation} failed: {error}"),
            );
            self.set_status(
                format!("Durability error: {operation}"),
                StatusSeverity::Error,
            );
        }
    }

    pub(crate) fn report_export_result(&mut self, artifact: &str, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.set_status(
                    format!("{artifact} exported successfully."),
                    StatusSeverity::Success,
                );
                push_visible_output(&mut self.output, self.status.text.clone());
            }
            Err(error) => {
                self.set_status(
                    format!("{artifact} was not exported: {error}"),
                    StatusSeverity::Error,
                );
                push_visible_output(&mut self.output, format!("[export] {}", self.status.text));
            }
        }
    }

    pub(crate) fn start_requires_keyring_load(&self) -> bool {
        !self.form.profile.source_credential_id.trim().is_empty()
            || !self
                .form
                .profile
                .destination_credential_id
                .trim()
                .is_empty()
            || !self
                .form
                .profile
                .source_oauth_refresh_credential_id
                .trim()
                .is_empty()
            || !self
                .form
                .profile
                .destination_oauth_refresh_credential_id
                .trim()
                .is_empty()
    }

    /// Cheap marker used only to discard a keyring result if the operator
    /// edits the form while the IPC call is in flight. The authoritative plan
    /// fingerprint is still computed later, after the credentials are loaded;
    /// this marker deliberately avoids hashing large executable/CA files on
    /// the UI thread.
    pub(crate) fn start_credentials_plan_marker(&self) -> String {
        format!(
            "dry-run={}\n{}",
            self.form.dry_run,
            toml::to_string(&self.form.profile).unwrap_or_default()
        )
    }
}

fn generated_profile_oauth_ids(form: &Form) -> Vec<String> {
    [
        form.profile.source_oauth_refresh_credential_id.trim(),
        form.profile.destination_oauth_refresh_credential_id.trim(),
    ]
    .into_iter()
    .filter(|id| crate::oauth_authorize::is_generated_refresh_credential_id(id))
    .map(str::to_owned)
    .collect()
}

/// Whether moving an account from one server and sign-in method to another
/// changes which account its credentials belong to. Credentials entered
/// before any server was chosen are not yet bound to a server.
pub(crate) fn account_endpoint_changed(
    old_host: &str,
    old_auth: &str,
    new_host: &str,
    new_auth: &str,
) -> bool {
    let normalize = |host: &str| host.trim().trim_end_matches('.').to_ascii_lowercase();
    let host_changed = !old_host.trim().is_empty() && normalize(old_host) != normalize(new_host);
    host_changed || old_auth.trim() != new_auth.trim()
}

/// Who an autoconfig lookup was started for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AutoconfigRequest {
    pub(crate) request_id: String,
    pub(crate) project_id: Option<String>,
    pub(crate) account_configuration_fingerprint: String,
    pub(crate) source: bool,
    pub(crate) user: String,
    pub(crate) provider: ProviderPreset,
    pub(crate) email_domain: String,
    pub(crate) lookup_domain: String,
    pub(crate) account_generation: u64,
}

/// A change to an account's server or user name that would sign the account
/// out, held until the person reviews it on the account card. Credentials
/// are never carried over to a changed endpoint, so the review says that
/// using the change means signing in again.
#[derive(Clone, Debug)]
pub(crate) struct EndpointReview {
    pub(crate) change: EndpointChange,
    /// The account as it was when the change was proposed; any edit since
    /// then makes the proposal stale.
    pub(crate) account_generation: u64,
    pub(crate) account_fingerprint: String,
}

#[derive(Clone, Debug)]
pub(crate) enum EndpointChange {
    /// Settings the domain published, found by the mail settings lookup.
    Discovered {
        domain: String,
        found: crate::mail_autoconfig::DiscoveredImap,
        project_id: Option<String>,
        address: String,
    },
    /// The `imap.<domain>` server suggested from the address.
    Host(String),
    /// A known provider's settings suggested from the address.
    Preset {
        preset: crate::ProviderPreset,
        auth: Option<&'static str>,
    },
    /// The login name the provider's settings suggest.
    Username(String),
}

/// A discovered login name that can only be applied to the account identity
/// and project that requested it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UsernameSuggestion {
    pub(crate) account_generation: u64,
    pub(crate) account_fingerprint: String,
    pub(crate) project_id: Option<String>,
    pub(crate) original_address: String,
    pub(crate) suggested_username: String,
}

/// What testing an account established, for the exact identity it tested.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AccountCheck {
    pub(crate) identity: String,
    pub(crate) verified: bool,
}

/// A finished autoconfig lookup: which account it fills and what was found.
pub(crate) type AutoconfigLookup = (
    String,
    bool,
    String,
    Result<crate::mail_autoconfig::DiscoveredImap, String>,
);

#[cfg(test)]
mod oauth_cleanup_worker_tests {
    use super::{App, ProfileSaveResult, spawn_oauth_cleanup_worker};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    };

    #[test]
    fn cleanup_activity_is_reserved_before_worker_starts_and_released_after_join() {
        let activity = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let worker = spawn_oauth_cleanup_worker(
            "oauth-cleanup-lifecycle-test",
            Arc::clone(&activity),
            move || {
                started_tx.send(()).unwrap();
                finish_rx.recv().unwrap();
            },
        )
        .unwrap();

        assert_eq!(activity.load(Ordering::Acquire), 1);
        started_rx.recv().unwrap();
        assert_eq!(activity.load(Ordering::Acquire), 1);
        finish_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(activity.load(Ordering::Acquire), 0);
    }

    #[test]
    fn profile_save_wait_does_not_block_poll_and_blocks_workspace_switch() {
        let directory = std::env::temp_dir().join(format!(
            "mailswiftsync-profile-save-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir(&directory).unwrap();
        crate::credentials::restrict_directory_permissions(&directory).unwrap();
        let path = directory.join("state.db");
        let mut app = App::from_state_path(Some(&path));
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        app.start_profile_save_task(move || {
            started_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
            Ok(ProfileSaveResult {
                attached_ids: Vec::new(),
                repair_backup: None,
                profile_revision: crate::migration_plan::SavedProfileRevision {
                    path: None,
                    sha256: None,
                },
            })
        });
        started_rx.recv().unwrap();
        assert!(app.background_work_pending());
        assert!(!app.workspace_switch_allowed());
        app.poll();
        assert!(app.profile_save_receiver.is_some());
        finish_tx.send(()).unwrap();
        app.profile_save_worker.take().unwrap().join().unwrap();
        app.poll();
        assert!(app.profile_save_receiver.is_none());
        assert!(app.workspace_switch_allowed());
        drop(app);
        let _ = std::fs::remove_dir_all(directory);
    }
}
