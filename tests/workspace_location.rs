//! A workspace chosen through startup recovery must be the one a later,
//! separate launch opens. These tests start the real binary in a fresh
//! process with a private home, so nothing is carried over in memory: the
//! choice can only come from what the earlier session saved on disk.
//!
//! `mailswiftsync doctor` resolves the ledger exactly as a normal desktop
//! launch does and reports it, so it shows which workspace would open.
//! Windows resolves per-user folders through the shell API rather than
//! environment variables, so these process tests run on Linux and macOS;
//! the resolution itself is unit-tested on every platform.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        // Tests run in parallel threads of one process and may read the
        // same clock tick, so a counter keeps every home separate.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "mailswiftsync-workspace-launch-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    /// Where the desktop app keeps its preferences under this home.
    fn config_directory(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.0.join("Library/Application Support")
        } else {
            self.0.join("config")
        }
    }

    fn data_directory(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.0.join("Library/Application Support")
        } else {
            self.0.join("data")
        }
    }

    /// What an earlier session wrote after the person chose `ledger`.
    fn remember(&self, ledger: &Path) {
        let file = self.config_directory().join("mailswiftsync/workspace.toml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            file,
            format!("current = {:?}\nrecent = [{:?}]\n", ledger, ledger),
        )
        .unwrap();
    }

    fn ledger(&self, folder: &str) -> PathBuf {
        let path = self.0.join(folder).join("MailSwiftSync/state.db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"").unwrap();
        path
    }

    /// The ledger a normal launch in this home would open.
    fn launch_opens(&self, state_override: Option<&Path>) -> String {
        self.doctor(state_override)["state_path"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    fn doctor(&self, state_override: Option<&Path>) -> serde_json::Value {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mailswiftsync"));
        command
            .args(["doctor", "--json"])
            .env("HOME", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env_remove("MAILSWIFTSYNC_STATE_PATH");
        if let Some(path) = state_override {
            command.env("MAILSWIFTSYNC_STATE_PATH", path);
        }
        let output = command.output().expect("mailswiftsync binary must launch");
        let report: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
                panic!(
                    "doctor --json must print a report ({error}): {}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                )
            });
        report
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_new_launch_opens_the_workspace_chosen_earlier() {
    let home = Home::new();
    let default = home.data_directory().join("mailswiftsync/state.db");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(&default, b"").unwrap();
    assert_eq!(home.launch_opens(None), default.display().to_string());

    let chosen = home.ledger("Chosen Folder");
    home.remember(&chosen);
    assert_eq!(home.launch_opens(None), chosen.display().to_string());
    // The original ledger is still where it was.
    assert!(default.is_file());
}

#[test]
fn the_environment_override_still_wins_over_a_chosen_workspace() {
    let home = Home::new();
    let chosen = home.ledger("Chosen");
    let explicit = home.ledger("Explicit");
    home.remember(&chosen);
    assert_eq!(
        home.launch_opens(Some(&explicit)),
        explicit.display().to_string()
    );
}

/// MSS-1211-04: a damaged saved choice is not the same as no choice. A
/// command reports it as blocked rather than quietly using the default
/// ledger, where the person's migration history is not.
#[test]
fn a_damaged_choice_is_reported_instead_of_opening_the_default_workspace() {
    let home = Home::new();
    let default = home.data_directory().join("mailswiftsync/state.db");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(&default, b"").unwrap();
    let file = home.config_directory().join("mailswiftsync/workspace.toml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "current = [damaged").unwrap();
    let report = home.doctor(None);
    assert!(report["state_path"].is_null(), "{report}");
    assert_eq!(report["overall"], "blocked", "{report}");
    let database = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "database")
        .expect("a database check");
    assert!(
        database["detail"].as_str().unwrap().contains("damaged"),
        "{database}"
    );
    // The environment override still works without touching the file.
    assert_eq!(
        home.launch_opens(Some(&default)),
        default.display().to_string()
    );
}

/// MSS-1210-09: the remembered workspace's drive is unmounted. A command
/// must report it as blocked and create nothing where it was, rather than
/// fall back to, or create, another ledger.
#[test]
fn a_missing_remembered_workspace_is_reported_and_not_recreated() {
    let home = Home::new();
    let gone = home.ledger("External Drive");
    home.remember(&gone);
    std::fs::remove_dir_all(home.0.join("External Drive")).unwrap();

    let report = home.doctor(None);
    assert!(report["state_path"].is_null(), "{report}");
    assert_eq!(report["overall"], "blocked", "{report}");
    let database = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["name"] == "database")
        .expect("a database check");
    assert_eq!(database["status"], "blocked");
    assert!(
        database["detail"]
            .as_str()
            .unwrap()
            .contains(&gone.display().to_string()),
        "{database}"
    );
    assert!(
        !home.0.join("External Drive").exists(),
        "nothing is created where the drive was"
    );
    assert!(
        !home
            .data_directory()
            .join("mailswiftsync/state.db")
            .exists(),
        "it does not silently fall back to the default workspace either"
    );
}
