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
            let mut text = String::new();
            file.take(MAX_FILE_BYTES).read_to_string(&mut text).ok()?;
            Some(text)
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
        if let Some(parent) = self.0.parent() {
            crate::credentials::ensure_private_directory(parent)
                .map_err(|error| error.to_string())?;
        }
        let content = toml::to_string_pretty(&saved).map_err(|error| error.to_string())?;
        crate::atomic_artifact::write_private_atomic(&self.0, &content)
            .map_err(|error| error.to_string())
    }
}

/// Only absolute, non-empty paths are honoured: a relative path would
/// resolve against whatever folder MailSwiftSync happened to start in.
fn is_usable(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.is_absolute()
}

/// Where the open workspace's location came from, for Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceSource {
    /// `MAILSWIFTSYNC_STATE_PATH`.
    Environment,
    /// A folder chosen through recovery or Settings.
    Chosen,
    /// The default per-user location.
    Default,
}

impl WorkspaceSource {
    pub(crate) fn message_key(self) -> &'static str {
        match self {
            Self::Environment => "ui.workspace-source-environment",
            Self::Chosen => "ui.workspace-source-chosen",
            Self::Default => "ui.workspace-source-default",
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
