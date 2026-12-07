//! Headless migration and cutover orchestration commands.

use super::*;

impl HeadlessMode {
    pub(super) fn parse(value: &std::ffi::OsStr) -> Option<Self> {
        match value.to_str()? {
            "preflight" => Some(Self::Preflight),
            "live" => Some(Self::Live),
            "batch-preflight" => Some(Self::BatchPreflight),
            "batch-live" => Some(Self::BatchLive),
            _ => None,
        }
    }

    fn is_batch(self) -> bool {
        matches!(self, Self::BatchPreflight | Self::BatchLive)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HeadlessMode {
    Preflight,
    Live,
    BatchPreflight,
    BatchLive,
}

pub(super) fn parse_cutover_text_arguments(arguments: &[OsString]) -> Result<Vec<String>, usize> {
    arguments
        .iter()
        .enumerate()
        .skip(1)
        .map(|(index, value)| value.clone().into_string().map_err(|_| index))
        .collect()
}

pub(super) fn cutover_command(arguments: std::env::ArgsOs) -> eframe::Result<()> {
    let values = arguments.collect::<Vec<_>>();
    let usage = "Usage: mailswiftsync cutover <state.db> <create|approve|attest-source-quiescence|advance|status|run> <project-id> [...] [--acknowledge-destination-loss] [--acknowledge-ambiguous-mailbox-identity] [--acknowledge-ambiguous-destination-case]";
    if values.len() < 3 {
        eprintln!("{usage}");
        std::process::exit(2);
    }
    let text_arguments = match parse_cutover_text_arguments(&values) {
        Ok(arguments) => arguments,
        Err(index) => {
            eprintln!("{usage}\nCutover control argument {index} must be valid UTF-8.");
            std::process::exit(2);
        }
    };
    let state = &values[0];
    let operation = &text_arguments[0];
    let project_id = &text_arguments[1];
    let _instance_lock = if matches!(
        operation.as_str(),
        "create" | "approve" | "attest-source-quiescence" | "advance"
    ) {
        Some(
            crate::process::acquire_instance_lock(std::path::Path::new(state)).unwrap_or_else(
                |error| {
                    eprintln!("Cutover workflow unavailable: {error}");
                    std::process::exit(1);
                },
            ),
        )
    } else {
        None
    };
    let store_result = if matches!(operation.as_str(), "run" | "status") {
        core::StateStore::open_readonly(state)
    } else {
        core::StateStore::open(state)
    };
    let store = match store_result {
        Ok(store) => store,
        Err(error) => {
            eprintln!("Cutover workflow unavailable: {error}");
            std::process::exit(1);
        }
    };
    let result = match operation.as_str() {
        "create" if (4..=5).contains(&values.len()) => store
            .create_cutover_workflow(
                project_id,
                &text_arguments[2],
                text_arguments.get(3).map(String::as_str),
            )
            .map(|()| {
                "Cutover workflow created; explicit approval is required before execution."
                    .to_owned()
            })
            .map_err(|error| error.to_string()),
        "approve" if values.len() == 4 => store
            .approve_cutover(project_id, &text_arguments[2])
            .map(|()| "Cutover approved; Seed is now the active lifecycle stage.".to_owned())
            .map_err(|error| error.to_string()),
        "attest-source-quiescence" if values.len() == 5 => store
            .attest_cutover_source_quiescence(project_id, &text_arguments[2], &text_arguments[3])
            .map(|()| "Source-quiescence attestation recorded/refreshed. It is an operator assertion, not automatic IMAP source revalidation; keep it fresh when advancing from Final Delta to Verification and before external cutover completion, and keep source delivery paused throughout.".to_owned())
            .map_err(|error| error.to_string()),
        "advance" if (3..=4).contains(&values.len()) => store
            .advance_cutover(project_id, text_arguments.get(2).map(String::as_str))
            .map(|stage| format!("Cutover advanced to {}.", stage.as_str()))
            .map_err(|error| error.to_string()),
        "run" if (3..=5).contains(&values.len()) => {
            let mut acknowledge_destination_loss = false;
            let mut acknowledge_ambiguous_mailbox_identity = false;
            let mut acknowledge_ambiguous_destination_case = false;
            for option in &values[3..] {
                if option == std::ffi::OsStr::new(ACKNOWLEDGE_DESTINATION_LOSS)
                    && !acknowledge_destination_loss
                {
                    acknowledge_destination_loss = true;
                } else if option
                    == std::ffi::OsStr::new("--acknowledge-ambiguous-mailbox-identity")
                    && !acknowledge_ambiguous_mailbox_identity
                {
                    acknowledge_ambiguous_mailbox_identity = true;
                } else if option
                    == std::ffi::OsStr::new("--acknowledge-ambiguous-destination-case")
                    && !acknowledge_ambiguous_destination_case
                {
                    acknowledge_ambiguous_destination_case = true;
                } else {
                    eprintln!("{usage}");
                    std::process::exit(2);
                }
            }
            let workflow = match store.cutover_workflow(project_id) {
                Ok(Some(workflow)) => workflow,
                Ok(None) => {
                    eprintln!("Cutover run refused: no workflow exists for this project");
                    std::process::exit(1);
                }
                Err(error) => {
                    eprintln!("Cutover run refused: could not read workflow: {error}");
                    std::process::exit(1);
                }
            };
            if let Err(error) = crate::headless::validate_cutover_run_admission(
                &workflow,
                workflow.stage,
            ) {
                eprintln!("Cutover run refused: {error}");
                std::process::exit(1);
            }
            crate::headless::headless_cutover_batch_execute(
                std::path::Path::new(state),
                acknowledge_destination_loss,
                acknowledge_ambiguous_mailbox_identity,
                acknowledge_ambiguous_destination_case,
                project_id,
                workflow.stage,
            )
            .map_err(|error| error.to_string())
            .map(|message| format!("{} Cutover stage: {}.", message, workflow.stage.as_str()))
        }
        "status" if values.len() == 3 => store.cutover_workflow(project_id).and_then(|workflow| {
            serde_json::to_string_pretty(&workflow)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
        }).map_err(|error| error.to_string()),
        _ => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    match result {
        Ok(message) => {
            out!("{message}");
            Ok(())
        }
        Err(error) => {
            eprintln!("Cutover operation refused: {error}");
            std::process::exit(1);
        }
    }
}

pub(super) fn headless_command(mut arguments: std::env::ArgsOs) -> eframe::Result<()> {
    let (Some(state), Some(mode)) = (arguments.next(), arguments.next()) else {
        eprintln!(
            "Usage: mailswiftsync headless <state.db> preflight|live|batch-preflight|batch-live [--mailboxes <job-id,...>] [--source-secret-file <path>] [--destination-secret-file <path>] [--diagnostic-log <directory>] [--reopen-reason <reason>] [--acknowledge-destination-loss] [--acknowledge-ambiguous-mailbox-identity] [--acknowledge-ambiguous-destination-case]"
        );
        std::process::exit(2);
    };
    let mode = match HeadlessMode::parse(&mode) {
        Some(mode) => mode,
        None => {
            eprintln!(
                "Usage: mailswiftsync headless <state.db> preflight|live|batch-preflight|batch-live [--mailboxes <job-id,...>] [--source-secret-file <path>] [--destination-secret-file <path>] [--diagnostic-log <directory>] [--reopen-reason <reason>] [--acknowledge-destination-loss] [--acknowledge-ambiguous-mailbox-identity] [--acknowledge-ambiguous-destination-case]"
            );
            std::process::exit(2);
        }
    };
    let mut source_secret_file = None;
    let mut destination_secret_file = None;
    let mut diagnostic_log = None;
    let mut reopen_reason = None;
    let mut mailbox_ids: Option<HashSet<String>> = None;
    let mut acknowledge_destination_loss = false;
    let mut acknowledge_ambiguous_mailbox_identity = false;
    let mut acknowledge_ambiguous_destination_case = false;
    while let Some(option) = arguments.next() {
        let Some(option) = option.to_str() else {
            eprintln!("Headless migration refused: option must be valid UTF-8");
            std::process::exit(2);
        };
        let target = match option {
            ACKNOWLEDGE_DESTINATION_LOSS => {
                if std::mem::replace(&mut acknowledge_destination_loss, true) {
                    eprintln!("Headless {ACKNOWLEDGE_DESTINATION_LOSS} may appear only once");
                    std::process::exit(2);
                }
                continue;
            }
            "--acknowledge-ambiguous-mailbox-identity" => {
                if std::mem::replace(&mut acknowledge_ambiguous_mailbox_identity, true) {
                    eprintln!(
                        "Headless --acknowledge-ambiguous-mailbox-identity may appear only once"
                    );
                    std::process::exit(2);
                }
                continue;
            }
            "--acknowledge-ambiguous-destination-case" => {
                if std::mem::replace(&mut acknowledge_ambiguous_destination_case, true) {
                    eprintln!(
                        "Headless --acknowledge-ambiguous-destination-case may appear only once"
                    );
                    std::process::exit(2);
                }
                continue;
            }
            "--reopen-reason" => {
                let Some(value) = arguments.next() else {
                    eprintln!("Headless --reopen-reason option requires a reason");
                    std::process::exit(2);
                };
                let reason = value.to_string_lossy().into_owned();
                if reason.trim().is_empty() || reopen_reason.replace(reason).is_some() {
                    eprintln!("Headless --reopen-reason requires one non-empty reason");
                    std::process::exit(2);
                }
                continue;
            }
            "--mailboxes" => {
                let Some(value) = arguments.next() else {
                    eprintln!("Headless --mailboxes option requires a comma-separated value");
                    std::process::exit(2);
                };
                let ids = value
                    .to_string_lossy()
                    .split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect::<HashSet<_>>();
                if ids.is_empty() || mailbox_ids.replace(ids).is_some() {
                    eprintln!(
                        "Headless --mailboxes requires one or more unique job IDs and may appear only once"
                    );
                    std::process::exit(2);
                }
                continue;
            }
            "--source-secret-file" => &mut source_secret_file,
            "--destination-secret-file" => &mut destination_secret_file,
            "--diagnostic-log" => &mut diagnostic_log,
            _ => {
                eprintln!("Unknown headless option: {option}");
                std::process::exit(2);
            }
        };
        let Some(path) = arguments.next() else {
            eprintln!("Headless {option} option requires a path");
            std::process::exit(2);
        };
        if target.replace(std::path::PathBuf::from(path)).is_some() {
            eprintln!("Headless {option} may appear only once");
            std::process::exit(2);
        }
    }
    if mode.is_batch()
        && (source_secret_file.is_some()
            || destination_secret_file.is_some()
            || reopen_reason.is_some())
    {
        eprintln!("Secret files and reopen reasons are single-mailbox-only headless options.");
        std::process::exit(2);
    }
    if !mode.is_batch() && mailbox_ids.is_some() {
        eprintln!("Headless --mailboxes is supported only for batch execution.");
        std::process::exit(2);
    }
    if acknowledge_destination_loss && !matches!(mode, HeadlessMode::Live | HeadlessMode::BatchLive)
    {
        eprintln!("Headless {ACKNOWLEDGE_DESTINATION_LOSS} applies only to live and batch-live.");
        std::process::exit(2);
    }
    if acknowledge_ambiguous_mailbox_identity
        && !matches!(mode, HeadlessMode::Live | HeadlessMode::BatchLive)
    {
        eprintln!(
            "Headless --acknowledge-ambiguous-mailbox-identity applies only to live and batch-live."
        );
        std::process::exit(2);
    }
    if acknowledge_ambiguous_destination_case && mode != HeadlessMode::BatchLive {
        eprintln!("Headless --acknowledge-ambiguous-destination-case applies only to batch-live.");
        std::process::exit(2);
    }
    if reopen_reason.is_some() && mode != HeadlessMode::Live {
        eprintln!("Headless --reopen-reason is supported only for live execution.");
        std::process::exit(2);
    }
    let credentials = match (source_secret_file, destination_secret_file) {
        (None, None) => None,
        (Some(source), Some(destination)) => Some(HeadlessCredentials {
            source: match read_secret_file(&source) {
                Ok(secret) => secret,
                Err(error) => {
                    eprintln!("Headless migration refused: source secret file: {error}");
                    std::process::exit(1);
                }
            },
            destination: match read_secret_file(&destination) {
                Ok(secret) => secret,
                Err(error) => {
                    eprintln!("Headless migration refused: destination secret file: {error}");
                    std::process::exit(1);
                }
            },
        }),
        _ => {
            eprintln!(
                "Both --source-secret-file and --destination-secret-file are required together."
            );
            std::process::exit(2);
        }
    };
    let state = std::path::PathBuf::from(state);
    let result = match mode {
        HeadlessMode::Preflight => headless_execute_with_credentials(
            &state,
            false,
            credentials,
            diagnostic_log.as_deref(),
            None,
            false,
            false,
        ),
        HeadlessMode::Live => headless_execute_with_credentials(
            &state,
            true,
            credentials,
            diagnostic_log.as_deref(),
            reopen_reason.as_deref(),
            acknowledge_destination_loss,
            acknowledge_ambiguous_mailbox_identity,
        ),
        HeadlessMode::BatchPreflight => headless_batch_execute_selected(
            &state,
            false,
            mailbox_ids.as_ref(),
            false,
            false,
            false,
            diagnostic_log.as_deref(),
        )
        .map_err(crate::headless::HeadlessFailure::from),
        HeadlessMode::BatchLive => headless_batch_execute_selected(
            &state,
            true,
            mailbox_ids.as_ref(),
            acknowledge_destination_loss,
            acknowledge_ambiguous_mailbox_identity,
            acknowledge_ambiguous_destination_case,
            diagnostic_log.as_deref(),
        )
        .map_err(crate::headless::HeadlessFailure::from),
    };
    match result {
        Ok(message) => {
            out!("{message}");
            Ok(())
        }
        Err(failure) => {
            eprintln!("Headless migration failed: {}", failure.message);
            // 3 delta required, 4 verification difference, 5 attention.
            std::process::exit(failure.code);
        }
    }
}

const WAVE_USAGE: &str = "Usage: mailswiftsync wave <state.db> list <project-id> | wave <state.db> approve <wave-id> <approver>";

pub(super) fn wave_list_json(summaries: &[core::WaveSummary]) -> Result<String, String> {
    let waves = summaries
        .iter()
        .map(|summary| {
            serde_json::json!({
                "id": summary.wave.id,
                "position": summary.wave.position + 1,
                "name": summary.wave.settings.name,
                "status": summary.status().as_str(),
                "scheduled_at": summary.wave.settings.scheduled_at,
                "maintenance_window": summary.wave.settings.maintenance_window,
                "concurrency": summary.wave.settings.concurrency,
                "approved_by": summary.wave.approved_by,
                "approved_at": summary.wave.approved_at,
                "mailboxes": summary.members,
                "verified": summary.verified,
                "accepted_exceptions": summary.accepted_exceptions,
                "completed": summary.completed,
                "migrating": summary.migrating,
                "needs_attention": summary.needs_attention,
                "catch_up_pending": summary.catch_up_pending,
                "waiting": summary.waiting,
                "with_evidence": summary.evidenced,
            })
        })
        .collect::<Vec<_>>();
    serde_json::to_string_pretty(&serde_json::json!({
        "format": "mailswiftsync-wave-list",
        "format_version": 2,
        "waves": waves
    }))
    .map_err(|error| error.to_string())
}

/// List a project's migration waves with derived status, or approve one.
/// Approval from automation lets a separate approver gate live migration
/// without opening the GUI.
pub(super) fn wave_command(arguments: std::env::ArgsOs) -> eframe::Result<()> {
    let values = arguments.collect::<Vec<_>>();
    let Some(state) = values.first() else {
        eprintln!("{WAVE_USAGE}");
        std::process::exit(2);
    };
    let Some(text) = values[1..]
        .iter()
        .map(|value| value.to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
    else {
        eprintln!("{WAVE_USAGE}\nWave arguments must be valid UTF-8.");
        std::process::exit(2);
    };
    // Validate the request shape before touching (or creating) a ledger.
    let shape = text.iter().map(String::as_str).collect::<Vec<_>>();
    if !matches!(shape.as_slice(), ["list", _] | ["approve", _, _]) {
        eprintln!("{WAVE_USAGE}");
        std::process::exit(2);
    }
    let _instance_lock = if matches!(shape.as_slice(), ["approve", _, _]) {
        Some(
            crate::process::acquire_instance_lock(std::path::Path::new(state)).unwrap_or_else(
                |error| {
                    eprintln!("Migration wave operation failed: {error}");
                    std::process::exit(1);
                },
            ),
        )
    } else {
        None
    };
    let store_result = match text[0].as_str() {
        "list" => core::StateStore::open_readonly(state),
        "approve" => core::StateStore::open(state),
        _ => unreachable!("request shape validated above"),
    };
    let store = match store_result {
        Ok(store) => store,
        Err(error) => {
            eprintln!("Migration waves unavailable: {error}");
            std::process::exit(1);
        }
    };
    let result = match text
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["list", project_id] => store
            .wave_summaries(project_id)
            .map_err(|error| error.to_string())
            .and_then(|waves| wave_list_json(&waves)),
        ["approve", wave_id, approver] => match store.wave(wave_id) {
            Ok(Some(wave)) => store
                .approve_wave(wave_id, approver)
                .map(|()| {
                    format!(
                        "Wave \"{}\" approved; its mailboxes may now migrate live.",
                        wave.settings.name
                    )
                })
                .map_err(|error| error.to_string()),
            Ok(None) => Err("no wave with that ID exists in this ledger".to_owned()),
            Err(error) => Err(error.to_string()),
        },
        _ => unreachable!("request shape validated above"),
    };
    match result {
        Ok(message) => {
            out!("{message}");
            Ok(())
        }
        Err(error) => {
            eprintln!("Migration wave operation failed: {error}");
            std::process::exit(1);
        }
    }
}
