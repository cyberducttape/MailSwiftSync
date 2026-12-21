//! The workspace ledger the person chose through startup recovery or
//! Settings, remembered so the next normal launch opens it again.
//!
//! Only the location is stored: no ledger is ever moved, copied, reset or
//! deleted here. `MAILSWIFTSYNC_STATE_PATH` still takes precedence over the
//! remembered choice, and without a choice the default location is used.

use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_FILE_BYTES: u64 = 16 * 1024;
/// How many earlier workspaces Settings and the recovery screens offer.
pub(crate) const MAX_RECENT: usize = 5;

#[derive(serde::Serialize, serde::Deserialize, Default, Debug, PartialEq, Eq)]
pub(crate) struct SavedWorkspaces {
    /// The ledger a normal launch opens; `None` means the default location.
    #[serde(default)]
    pub(crate) current: Option<PathBuf>,
    /// Ledgers opened before, newest first, without duplicates.
    #[serde(default)]
    pub(crate) recent: Vec<PathBuf>,
}

/// Where the remembered choice is kept.
#[derive(Clone, Debug)]
pub(crate) struct WorkspaceLocationFile(PathBuf);

impl WorkspaceLocationFile {
    /// The per-user file, next to the other preferences. Unit tests get
    /// none, so they never read or change the developer's own choice; they
    /// pass an explicit file through [`WorkspaceLocationFile::at`].
    pub(crate) fn user() -> Option<Self> {
        if cfg!(test) {
            return None;
        }
        dirs_next::config_dir()
            .map(|directory| Self(directory.join("mailswiftsync/workspace.toml")))
    }

    #[cfg(test)]
    pub(crate) fn at(path: PathBuf) -> Self {
        Self(path)
    }

    /// The remembered choice; see [`WorkspaceLocationFile::load_checked`].
    pub(crate) fn load(&self) -> SavedWorkspaces {
        self.load_checked().0
    }

    /// The remembered choice, and what was wrong with the file if it could
    /// not be used. No file at all is a first launch, not a problem. A file
    /// that is unreadable, damaged or oversized yields no choice, so the
    /// default location opens, but the problem is returned so the person
    /// is told instead of finding their migrations seemingly gone.
    pub(crate) fn load_checked(&self) -> (SavedWorkspaces, Option<PreferenceProblem>) {
        let text = (|| {
            let file = match std::fs::File::open(&self.0) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(PreferenceProblem::Unreadable(error.to_string())),
            };
            // One byte past the limit tells an oversized file from one that
            // is exactly at it; a truncated prefix is never parsed.
            let mut bytes = Vec::new();
            file.take(MAX_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| PreferenceProblem::Unreadable(error.to_string()))?;
            if bytes.len() as u64 > MAX_FILE_BYTES {
                return Err(PreferenceProblem::Oversized);
            }
            String::from_utf8(bytes)
                .map(Some)
                .map_err(|_| PreferenceProblem::Invalid("not UTF-8 text".into()))
        })();
        let (mut saved, problem) = match text {
            Ok(None) => (SavedWorkspaces::default(), None),
            Ok(Some(text)) => match toml::from_str::<SavedWorkspaces>(&text) {
                Ok(saved) => (saved, None),
                Err(error) => (
                    SavedWorkspaces::default(),
                    Some(PreferenceProblem::Invalid(error.message().to_owned())),
                ),
            },
            Err(problem) => (SavedWorkspaces::default(), Some(problem)),
        };
        saved.current = saved.current.filter(|path| is_usable(path));
        saved.recent.retain(|path| is_usable(path));
        saved.recent.truncate(MAX_RECENT);
        (saved, problem)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    /// Remember that `ledger` opened durably. Choosing the default location
    /// clears the choice, so a later change of the default still applies.
    /// The file is replaced atomically.
    pub(crate) fn remember(
        &self,
        ledger: &Path,
        default_ledger: Option<&Path>,
    ) -> Result<(), String> {
        if !is_usable(ledger) {
            return Err(format!(
                "{} is not an absolute ledger path",
                ledger.display()
            ));
        }
        let (mut saved, problem) = self.load_checked();
        // A damaged file is kept next to the new one rather than silently
        // overwritten, so whatever it still held can be recovered by hand.
        if matches!(
            problem,
            Some(PreferenceProblem::Invalid(_) | PreferenceProblem::Oversized)
        ) {
            let kept = self.0.with_extension("toml.damaged");
            std::fs::rename(&self.0, &kept).map_err(|error| {
                format!(
                    "could not set aside the damaged {}: {error}",
                    self.0.display()
                )
            })?;
        }
        saved.current = (Some(ledger) != default_ledger).then(|| ledger.to_owned());
        saved.recent.retain(|path| path != ledger);
        saved.recent.insert(0, ledger.to_owned());
        saved.recent.truncate(MAX_RECENT);
        self.save(&saved)
    }

    /// Take `ledger` off the list of earlier workspaces. Only the entry is
    /// removed: the ledger and its folder are left exactly as they are. The
    /// workspace a normal launch opens is never removed this way.
    pub(crate) fn forget(&self, ledger: &Path) -> Result<(), String> {
        let mut saved = self.load();
        if saved.current.as_deref() == Some(ledger) {
            return Err(format!(
                "{} is the workspace MailSwiftSync opens at start",
                ledger.display()
            ));
        }
        let before = saved.recent.len();
        saved.recent.retain(|path| path != ledger);
        if saved.recent.len() == before {
            return Ok(());
        }
        self.save(&saved)
    }

    /// Write the file atomically, refusing content that `load` would reject
    /// as oversized, so a saved choice is always one that can be read back.
    fn save(&self, saved: &SavedWorkspaces) -> Result<(), String> {
        let content = toml::to_string_pretty(saved).map_err(|error| error.to_string())?;
        if content.len() as u64 > MAX_FILE_BYTES {
            return Err(format!(
                "the workspace list would exceed {MAX_FILE_BYTES} bytes"
            ));
        }
        if let Some(parent) = self.0.parent() {
            crate::credentials::ensure_private_directory(parent)
                .map_err(|error| error.to_string())?;
        }
        crate::atomic_artifact::write_private_atomic(&self.0, &content)
            .map_err(|error| error.to_string())
    }
}

/// Why the remembered choice could not be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PreferenceProblem {
    /// The file exists but could not be read (for example permissions).
    Unreadable(String),
    /// The file is not a valid workspace list.
    Invalid(String),
    /// The file is larger than any list MailSwiftSync writes.
    Oversized,
}

impl std::fmt::Display for PreferenceProblem {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(error) => write!(formatter, "it could not be read: {error}"),
            Self::Invalid(error) => write!(formatter, "it is damaged: {error}"),
            Self::Oversized => write!(formatter, "it is larger than {MAX_FILE_BYTES} bytes"),
        }
    }
}

/// Only absolute, non-empty paths are honoured: a relative path would
/// resolve against whatever folder MailSwiftSync happened to start in.
fn is_usable(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.is_absolute()
}

/// What is known about a listed workspace's ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Availability {
    /// Not checked yet.
    Checking,
    /// The ledger file is there.
    Available,
    /// The ledger file was not found.
    Missing,
    /// The check has not answered for a while (a stalled network share or
    /// drive); an earlier answer may no longer be true.
    NotResponding,
    /// The check failed for another reason (for example permissions).
    Unknown(String),
}

/// One listed workspace's check.
#[derive(Default)]
struct AvailabilityEntry {
    last: Option<Availability>,
    checked: Option<std::time::Instant>,
    pending: Option<(std::sync::mpsc::Receiver<Availability>, std::time::Instant)>,
}

/// Whether each listed workspace's ledger is there. Every path is checked
/// on its own worker thread and reported as soon as that check answers: a
/// stale network mount can make a file check hang, and that must neither
/// freeze the window nor hold up the other workspaces. A path whose check
/// has not answered never gets a second worker while it remains listed.
/// Abandoned checks retain one of two probe-wide slots until their filesystem
/// calls return, so retries cannot accumulate an unbounded number of threads.
#[derive(Default)]
pub(crate) struct AvailabilityProbe {
    entries: std::collections::HashMap<PathBuf, AvailabilityEntry>,
    // A worker can outlive its entry when a remembered path is removed. Keep
    // the count shared with workers so forgetting a hung path cannot free a
    // slot and allow retries to accumulate more blocked threads.
    active_checks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl AvailabilityProbe {
    const REFRESH: std::time::Duration = std::time::Duration::from_secs(5);
    const NOT_RESPONDING: std::time::Duration = std::time::Duration::from_secs(3);
    const MAX_CHECK_WORKERS: usize = 2;

    /// Collect finished checks and start the ones that are due. Never blocks.
    pub(crate) fn refresh(&mut self, ledgers: &[PathBuf]) {
        self.refresh_with(ledgers, ledger_availability);
    }

    fn refresh_with(&mut self, ledgers: &[PathBuf], check: fn(&Path) -> Availability) {
        self.entries.retain(|path, _| ledgers.contains(path));
        for ledger in ledgers {
            let entry = self.entries.entry(ledger.clone()).or_default();
            if let Some((receiver, _)) = &entry.pending {
                match receiver.try_recv() {
                    Ok(result) => {
                        entry.last = Some(result);
                        entry.checked = Some(std::time::Instant::now());
                        entry.pending = None;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => continue,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => entry.pending = None,
                }
            }
            if entry
                .checked
                .is_some_and(|checked| checked.elapsed() < Self::REFRESH)
            {
                continue;
            }
            if self
                .active_checks
                .fetch_update(
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Acquire,
                    |active| (active < Self::MAX_CHECK_WORKERS).then_some(active + 1),
                )
                .is_err()
            {
                continue;
            }
            let (sender, receiver) = std::sync::mpsc::channel();
            let path = ledger.clone();
            let active_checks = std::sync::Arc::clone(&self.active_checks);
            let spawned = std::thread::Builder::new()
                .name("mailswiftsync-workspace-check".into())
                .spawn(move || {
                    struct WorkerPermit(std::sync::Arc<std::sync::atomic::AtomicUsize>);
                    impl Drop for WorkerPermit {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                        }
                    }
                    let _permit = WorkerPermit(active_checks);
                    let _ = sender.send(check(&path));
                });
            match spawned {
                Ok(_) => entry.pending = Some((receiver, std::time::Instant::now())),
                Err(_) => {
                    self.active_checks
                        .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                }
            }
        }
    }

    /// What is known about `ledger` right now.
    pub(crate) fn availability(&self, ledger: &Path) -> Availability {
        let Some(entry) = self.entries.get(ledger) else {
            return Availability::Checking;
        };
        if let Some((_, started)) = &entry.pending
            && started.elapsed() >= Self::NOT_RESPONDING
        {
            return Availability::NotResponding;
        }
        entry.last.clone().unwrap_or(Availability::Checking)
    }
}

/// Check one ledger, telling "not found" from a check that failed.
fn ledger_availability(ledger: &Path) -> Availability {
    match std::fs::symlink_metadata(ledger) {
        Ok(_) => Availability::Available,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Availability::Missing,
        Err(error) => Availability::Unknown(error.to_string()),
    }
}

/// Whether a ledger file is known to be absent. Only "not found" counts:
/// a ledger that exists but cannot be read is left to the normal open,
/// which reports the real error.
pub(crate) fn ledger_is_missing(ledger: &Path) -> bool {
    matches!(
        std::fs::symlink_metadata(ledger),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// Where the open workspace's location came from, for Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceSource {
    /// `MAILSWIFTSYNC_STATE_PATH`.
    Environment,
    /// A folder chosen through recovery or Settings.
    Chosen,
    /// Chosen interactively while `MAILSWIFTSYNC_STATE_PATH` is set: it
    /// applies to this session only and is not remembered.
    Session,
    /// The default per-user location.
    Default,
}

impl WorkspaceSource {
    pub(crate) fn message_key(self) -> &'static str {
        match self {
            Self::Environment => "ui.workspace-source-environment",
            Self::Chosen => "ui.workspace-source-chosen",
            Self::Session => "ui.workspace-source-session",
            Self::Default => "ui.workspace-source-default",
        }
    }

    /// The workspace at the next start is set by `MAILSWIFTSYNC_STATE_PATH`.
    pub(crate) fn environment_managed(self) -> bool {
        matches!(self, Self::Environment | Self::Session)
    }
}

/// What the person asked for when the workspace is reopened. Reopening a
/// workspace used before never creates one; only `CreateNew` (a folder the
/// person picked) and the default location may start an empty ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceAction {
    /// Try the workspace this session attempted again, with the same origin.
    RetryCurrent,
    /// A workspace used before; its ledger must already exist.
    OpenExisting(PathBuf),
    /// A folder the person picked; a new ledger is created when none exists.
    CreateNew(PathBuf),
    /// The default per-user location.
    ReturnToDefault,
}

impl WorkspaceAction {
    /// The action for a listed earlier workspace: the default location is
    /// returned to, any other must still exist.
    pub(crate) fn for_choice(ledger: &Path) -> Self {
        if crate::storage_paths::default_state_path().as_deref() == Some(ledger) {
            Self::ReturnToDefault
        } else {
            Self::OpenExisting(ledger.to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location() -> (WorkspaceLocationFile, PathBuf) {
        let directory =
            std::env::temp_dir().join(format!("mailswiftsync-workspace-{}", uuid::Uuid::new_v4()));
        // Owner-only, like a real per-user configuration folder: the
        // preference folder below it is refused under a shared parent.
        std::fs::create_dir_all(&directory).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        (
            WorkspaceLocationFile::at(directory.join("config/workspace.toml")),
            directory,
        )
    }

    #[test]
    fn a_first_launch_is_told_apart_from_a_damaged_choice() {
        let (file, directory) = location();
        assert_eq!(file.load_checked(), (SavedWorkspaces::default(), None));

        std::fs::create_dir(directory.join("config")).unwrap();
        crate::credentials::restrict_directory_permissions(&directory.join("config")).unwrap();
        std::fs::write(&file.0, "current = [damaged").unwrap();
        assert!(matches!(
            file.load_checked().1,
            Some(PreferenceProblem::Invalid(_))
        ));
        std::fs::write(&file.0, [0xff, 0xfe, 0x00]).unwrap();
        assert!(matches!(
            file.load_checked().1,
            Some(PreferenceProblem::Invalid(_))
        ));

        // Remembering a new choice keeps the damaged file aside.
        let ledger = directory.join("chosen").join("state.db");
        file.remember(&ledger, None).unwrap();
        assert_eq!(file.load_checked().1, None);
        assert!(file.0.with_extension("toml.damaged").exists());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_choice_is_reported_as_such() {
        use std::os::unix::fs::PermissionsExt;
        let (file, directory) = location();
        std::fs::create_dir_all(directory.join("config")).unwrap();
        std::fs::write(&file.0, "").unwrap();
        std::fs::set_permissions(&file.0, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads anything; the check only means something otherwise.
        if std::fs::read(&file.0).is_err() {
            assert!(matches!(
                file.load_checked().1,
                Some(PreferenceProblem::Unreadable(_))
            ));
        }
        std::fs::set_permissions(&file.0, std::fs::Permissions::from_mode(0o600)).unwrap();
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn an_oversized_file_is_rejected_not_truncated() {
        let (file, directory) = location();
        std::fs::create_dir_all(directory.join("config")).unwrap();
        // A valid choice first, then padding past the limit: a truncated
        // read would still parse it. (A literal TOML string, so a Windows
        // path needs no escaping.)
        let ledger = directory.join("MailSwiftSync").join("state.db");
        let head = format!("current = '{}'\n", ledger.display());
        let mut text = head.clone();
        while text.len() as u64 <= MAX_FILE_BYTES {
            text.push_str("# padding padding padding padding padding\n");
        }
        std::fs::write(&file.0, &text).unwrap();
        assert_eq!(
            file.load_checked(),
            (
                SavedWorkspaces::default(),
                Some(PreferenceProblem::Oversized)
            )
        );

        // At exactly the limit it is still read.
        let mut exact = head.clone();
        exact.push_str(&"#".repeat(MAX_FILE_BYTES as usize - head.len() - 1));
        exact.push('\n');
        assert_eq!(exact.len() as u64, MAX_FILE_BYTES);
        std::fs::write(&file.0, &exact).unwrap();
        assert_eq!(file.load().current.as_deref(), Some(ledger.as_path()));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn a_list_too_large_to_read_back_is_not_written() {
        let (file, directory) = location();
        // Absolute on every platform, and longer than the file may be.
        let long = directory
            .join("x".repeat(MAX_FILE_BYTES as usize))
            .join("state.db");
        let error = file.remember(&long, None).unwrap_err();
        assert!(error.contains("exceed"), "{error}");
        assert!(!file.0.exists(), "nothing unreadable is left behind");
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn forgetting_an_entry_keeps_the_ledger_and_the_start_workspace() {
        let (file, directory) = location();
        let kept = directory.join("kept/state.db");
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, b"ledger").unwrap();
        let current = directory.join("current/state.db");
        file.remember(&kept, None).unwrap();
        file.remember(&current, None).unwrap();
        file.forget(&kept).unwrap();
        assert_eq!(file.load().recent, vec![current.clone()]);
        assert_eq!(
            std::fs::read(&kept).unwrap(),
            b"ledger",
            "data is never touched"
        );
        assert!(file.forget(&current).is_err());
        assert_eq!(file.load().current.as_deref(), Some(current.as_path()));
        let _ = std::fs::remove_dir_all(directory);
    }

    fn wait_for(
        probe: &mut AvailabilityProbe,
        ledgers: &[PathBuf],
        check: fn(&Path) -> Availability,
        done: impl Fn(&AvailabilityProbe) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done(probe) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
            probe.refresh_with(ledgers, check);
        }
    }

    #[test]
    fn availability_is_checked_off_the_ui_thread() {
        let (_, directory) = location();
        let present = directory.join("present.db");
        std::fs::write(&present, b"").unwrap();
        let absent = directory.join("absent/state.db");
        let ledgers = vec![present.clone(), absent.clone()];
        let mut probe = AvailabilityProbe::default();
        probe.refresh(&ledgers);
        wait_for(&mut probe, &ledgers, ledger_availability, |probe| {
            probe.availability(&absent) != Availability::Checking
                && probe.availability(&present) != Availability::Checking
        });
        assert_eq!(probe.availability(&present), Availability::Available);
        assert_eq!(probe.availability(&absent), Availability::Missing);
        assert_eq!(
            probe.availability(Path::new("/never/listed")),
            Availability::Checking
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    /// MSS-1211-05: one workspace whose check hangs (a stalled network
    /// mount) neither holds up the others nor gets a second worker, and is
    /// shown as not responding rather than with an earlier, stale answer.
    #[test]
    fn a_stalled_check_does_not_hold_up_the_other_workspaces() {
        static STARTED_FOR_STALLED: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        static RELEASE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn check(path: &Path) -> Availability {
            if path.ends_with("stalled.db") {
                STARTED_FOR_STALLED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                while !RELEASE.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                return Availability::Available;
            }
            Availability::Missing
        }
        let stalled = PathBuf::from("/network/stalled.db");
        let others = (0..3)
            .map(|index| PathBuf::from(format!("/local/{index}.db")))
            .collect::<Vec<_>>();
        let mut ledgers = vec![stalled.clone()];
        ledgers.extend(others.iter().cloned());
        let mut probe = AvailabilityProbe::default();
        probe.refresh_with(&ledgers, check);
        wait_for(&mut probe, &ledgers, check, |probe| {
            others
                .iter()
                .all(|path| probe.availability(path) == Availability::Missing)
        });
        for path in &others {
            assert_eq!(probe.availability(path), Availability::Missing);
        }
        // Past the not-responding threshold, still with one worker only.
        let started = std::time::Instant::now();
        while started.elapsed() < AvailabilityProbe::NOT_RESPONDING {
            probe.refresh_with(&ledgers, check);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(probe.availability(&stalled), Availability::NotResponding);
        assert_eq!(
            STARTED_FOR_STALLED.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a hung check is never started twice"
        );
        RELEASE.store(true, std::sync::atomic::Ordering::SeqCst);
        wait_for(&mut probe, &ledgers, check, |probe| {
            probe.availability(&stalled) == Availability::Available
        });
        assert_eq!(probe.availability(&stalled), Availability::Available);
    }

    #[test]
    fn abandoned_workspace_checks_keep_the_global_worker_limit() {
        static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        static PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        static RELEASE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        fn stalled(_: &Path) -> Availability {
            let active = ACTIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            PEAK.fetch_max(active, std::sync::atomic::Ordering::SeqCst);
            while !RELEASE.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            Availability::Available
        }

        ACTIVE.store(0, std::sync::atomic::Ordering::SeqCst);
        PEAK.store(0, std::sync::atomic::Ordering::SeqCst);
        RELEASE.store(false, std::sync::atomic::Ordering::SeqCst);
        let original = (0..8)
            .map(|index| PathBuf::from(format!("/network/original-{index}.db")))
            .collect::<Vec<_>>();
        let replacements = (0..8)
            .map(|index| PathBuf::from(format!("/network/replacement-{index}.db")))
            .collect::<Vec<_>>();
        let mut probe = AvailabilityProbe::default();
        probe.refresh_with(&original, stalled);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while ACTIVE.load(std::sync::atomic::Ordering::SeqCst) < 2
            && std::time::Instant::now() < deadline
        {
            probe.refresh_with(&original, stalled);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(ACTIVE.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Forgetting all current paths must not release permits held by the
        // still-running filesystem operations.
        probe.refresh_with(&replacements, stalled);
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert_eq!(ACTIVE.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(PEAK.load(std::sync::atomic::Ordering::SeqCst), 2);

        RELEASE.store(true, std::sync::atomic::Ordering::SeqCst);
        wait_for(&mut probe, &replacements, stalled, |probe| {
            replacements
                .iter()
                .all(|path| probe.availability(path) == Availability::Available)
        });
        assert!(
            replacements
                .iter()
                .all(|path| probe.availability(path) == Availability::Available)
        );
        assert_eq!(PEAK.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn only_a_ledger_that_is_not_found_counts_as_missing() {
        let (_, directory) = location();
        assert!(ledger_is_missing(&directory.join("absent/state.db")));
        std::fs::write(directory.join("present.db"), b"").unwrap();
        assert!(!ledger_is_missing(&directory.join("present.db")));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn nothing_saved_means_no_choice() {
        let (file, directory) = location();
        assert_eq!(file.load(), SavedWorkspaces::default());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn a_chosen_ledger_is_remembered_with_its_history() {
        let (file, directory) = location();
        let default = directory.join("data/mailswiftsync/state.db");
        let chosen = directory.join("Chosen/MailSwiftSync/state.db");
        let other = directory.join("Other/MailSwiftSync/state.db");
        file.remember(&chosen, Some(&default)).unwrap();
        file.remember(&other, Some(&default)).unwrap();
        file.remember(&chosen, Some(&default)).unwrap();
        let saved = file.load();
        assert_eq!(saved.current.as_deref(), Some(chosen.as_path()));
        assert_eq!(saved.recent, vec![chosen.clone(), other.clone()]);
        // Going back to the default forgets the choice but keeps the history.
        file.remember(&default, Some(&default)).unwrap();
        let saved = file.load();
        assert_eq!(saved.current, None);
        assert_eq!(saved.recent, vec![default, chosen, other]);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn the_history_is_bounded() {
        let (file, directory) = location();
        for index in 0..(MAX_RECENT + 3) {
            file.remember(&directory.join(format!("w{index}/state.db")), None)
                .unwrap();
        }
        let saved = file.load();
        assert_eq!(saved.recent.len(), MAX_RECENT);
        assert_eq!(
            saved.recent[0],
            directory.join(format!("w{}/state.db", MAX_RECENT + 2))
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn relative_or_damaged_entries_are_ignored() {
        let (file, directory) = location();
        std::fs::create_dir_all(directory.join("config")).unwrap();
        std::fs::write(
            &file.0,
            "current = \"relative/state.db\"\nrecent = [\"relative/state.db\", \"\"]\n",
        )
        .unwrap();
        assert_eq!(file.load(), SavedWorkspaces::default());
        std::fs::write(&file.0, "current = [not toml").unwrap();
        assert_eq!(file.load(), SavedWorkspaces::default());
        assert!(file.remember(Path::new("relative/state.db"), None).is_err());
        let _ = std::fs::remove_dir_all(directory);
    }
}
