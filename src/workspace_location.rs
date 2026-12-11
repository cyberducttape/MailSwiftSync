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

    /// The remembered choice. A missing, oversized or unreadable file means
    /// no choice: MailSwiftSync falls back to the default location rather
    /// than refusing to start.
    pub(crate) fn load(&self) -> SavedWorkspaces {
        let text = (|| {
            let file = std::fs::File::open(&self.0).ok()?;
            // One byte past the limit tells an oversized file from one that
            // is exactly at it; a truncated prefix is never parsed.
            let mut bytes = Vec::new();
            file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
            if bytes.len() as u64 > MAX_FILE_BYTES {
                return None;
            }
            String::from_utf8(bytes).ok()
        })();
        let mut saved = text
            .and_then(|text| toml::from_str::<SavedWorkspaces>(&text).ok())
            .unwrap_or_default();
        saved.current = saved.current.filter(|path| is_usable(path));
        saved.recent.retain(|path| is_usable(path));
        saved.recent.truncate(MAX_RECENT);
        saved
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
        let mut saved = self.load();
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

/// Only absolute, non-empty paths are honoured: a relative path would
/// resolve against whatever folder MailSwiftSync happened to start in.
fn is_usable(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.is_absolute()
}

/// Whether each listed workspace's ledger is there, checked on a worker
/// thread: a stale network mount can make a file check hang, and that must
/// never freeze the window. Results are refreshed every few seconds while
/// Settings asks for them.
#[derive(Default)]
pub(crate) struct AvailabilityProbe {
    results: Vec<(PathBuf, bool)>,
    receiver: Option<std::sync::mpsc::Receiver<Vec<(PathBuf, bool)>>>,
    started: Option<std::time::Instant>,
}

impl AvailabilityProbe {
    const REFRESH: std::time::Duration = std::time::Duration::from_secs(5);

    /// Collect a finished check and start the next one when due. Never
    /// blocks; a check that hangs simply keeps its entries "checking".
    pub(crate) fn refresh(&mut self, ledgers: &[PathBuf]) {
        if let Some(receiver) = &self.receiver {
            match receiver.try_recv() {
                Ok(results) => {
                    self.results = results;
                    self.receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.receiver = None,
            }
        }
        if self
            .started
            .is_some_and(|started| started.elapsed() < Self::REFRESH)
        {
            return;
        }
        let ledgers = ledgers.to_vec();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let results = ledgers
                .into_iter()
                .map(|ledger| {
                    let missing = ledger_is_missing(&ledger);
                    (ledger, !missing)
                })
                .collect();
            let _ = sender.send(results);
        });
        self.receiver = Some(receiver);
        self.started = Some(std::time::Instant::now());
    }

    /// `Some(true)` when the ledger was found, `Some(false)` when it was not,
    /// `None` while it has not been checked yet.
    pub(crate) fn available(&self, ledger: &Path) -> Option<bool> {
        self.results
            .iter()
            .find(|(path, _)| path == ledger)
            .map(|(_, available)| *available)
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
        assert_eq!(file.load(), SavedWorkspaces::default());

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

    #[test]
    fn availability_is_checked_off_the_ui_thread() {
        let (_, directory) = location();
        let present = directory.join("present.db");
        std::fs::write(&present, b"").unwrap();
        let absent = directory.join("absent/state.db");
        let ledgers = vec![present.clone(), absent.clone()];
        let mut probe = AvailabilityProbe::default();
        probe.refresh(&ledgers);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while probe.available(&present).is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
            probe.refresh(&ledgers);
        }
        assert_eq!(probe.available(&present), Some(true));
        assert_eq!(probe.available(&absent), Some(false));
        assert_eq!(probe.available(Path::new("/never/listed")), None);
        let _ = std::fs::remove_dir_all(directory);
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
