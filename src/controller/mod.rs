//! Execution-controller domain types.

mod batch;
pub(crate) mod batch_admission;
mod batch_completion;
mod batch_scheduler;
mod batch_start;
mod batch_work_item;
mod batch_worker;
mod events;
pub(crate) mod failure;
mod operator_actions;
mod orchestrator;
pub(crate) mod pass_provenance;
pub(crate) mod poll;
mod poll_completion;
mod poll_events;
mod preflight;
pub(crate) mod probe;
pub(crate) mod queue;
pub(crate) mod rate_domains;
mod run;
mod single_admission;
mod single_start;
pub(crate) mod telemetry;

#[cfg(test)]
pub(crate) use batch::is_verified_terminal_state;
pub(crate) use batch::{
    BatchActionPlan, BatchActionPlanBuilder, BatchActionRow, BatchConfirmationIdentity,
    BatchExecutionMode, BatchStartContext, BatchStartDecision, BulkQueueSummary, BulkRetryScope,
    BulkStateSet, SelectionScope, batch_mailbox_state, batch_start_decision,
};
pub(crate) use batch::{assurance_shortfall, policy_required_assurance};
pub(crate) use batch_admission::{
    BatchLaunchRequest, admit_batch_launch, decode_persisted_batch_profile,
    durable_single_identity_matches,
};
pub(crate) use batch_completion::{BatchChildCompletion, finish_batch_child};
pub(crate) use batch_start::BatchAdmissionCompletion;
pub(crate) use batch_worker::{
    BatchExecutionContext, BatchWorkerLaunch, launch_batch_worker_with_cancel,
};
pub(crate) use events::{
    ClaimRefusal, Event, HELD_CHILD_STATE, PendingDbEvent, StreamOutcome, TransferAttemptOutcome,
    TransferAttemptStatus, persist_pending_events, process_event_is_current, run_line_is_current,
};
pub(crate) use orchestrator::{SingleRunWorkerSpec, spawn_single_run_worker};
pub(crate) use poll_events::PollEventState;
pub(crate) use preflight::{
    AccountProbeError, CapabilityProbeResult, PreflightCheckStatus, assess_plan,
    capability_observation_matches, capability_probe_result_matches,
    configuration_readiness_errors, mailbox_identity_acknowledgement_required,
};
pub(crate) use probe::{
    CapabilityProbeSpec, ImapProbeEndpoint, LiveAuthProbeSpec, spawn_capability_probe,
    spawn_live_auth_probe,
};
pub(crate) use run::{ActiveRunContext, LiveAuthProof, RunKind};
pub(crate) use single_admission::{
    SingleRunAdmission, SingleStartContext, SingleStartDecision, admit_single_run,
    single_start_decision,
};
