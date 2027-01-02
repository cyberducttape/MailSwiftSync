//! Saved progress of a `reverify-batch`, so an interrupted batch continues
//! instead of verifying every mailbox again.
//!
//! The file is JSON Lines: a header naming the project, mode and manifest,
//! then one result per completed mailbox, synced before the next mailbox
//! starts. It is a report cache, never evidence: a saved result counts only
//! while the ledger still holds the verification run it came from.

use super::core;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

const FORMAT: &str = "mailswiftsync.reverify_batch_progress";
const MAX_PROGRESS_BYTES: u64 = 512 * 1024 * 1024;

pub(super) struct ReverifyProgress {
    /// `None` after a write failed: a later line must never follow a torn one.
    file: Option<std::fs::File>,
    saved: HashMap<String, Value>,
}

impl ReverifyProgress {
    /// Create the file, or read it back if it belongs to this same batch.
    pub(super) fn open(
        path: &Path,
        project_id: &str,
        mode: &str,
        manifest: &[u8],
    ) -> Result<Self, String> {
        let header = json!({
            "format": FORMAT,
            "format_version": 1,
            "project_id": project_id,
            "mode": mode,
            "manifest_sha256": core::sha256_hex(manifest),
        });
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        let describe = |error: std::io::Error| format!("could not open the progress file: {error}");
        let mut file = match options.clone().create_new(true).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                options.open(path).map_err(describe)?
            }
            Err(error) => return Err(describe(error)),
        };
        fs2::FileExt::try_lock_exclusive(&file)
            .map_err(|error| format!("the progress file is already in use: {error}"))?;
        let metadata = file.metadata().map_err(describe)?;
        if !metadata.is_file() {
            return Err("the progress file must be a regular file".to_owned());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.uid() != unsafe { libc::geteuid() } {
                return Err("the progress file must be owned by the effective user".to_owned());
            }
            if metadata.nlink() != 1 {
                return Err("the progress file must not be hard-linked".to_owned());
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes()
                & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                != 0
            {
                return Err("the progress file must not be a reparse point".to_owned());
            }
        }
        crate::credentials::restrict_open_file_permissions(&file)
            .map_err(|error| format!("could not protect the progress file: {error}"))?;
        if metadata.len() > MAX_PROGRESS_BYTES {
            return Err(format!(
                "the progress file exceeds the {} MiB safety limit",
                MAX_PROGRESS_BYTES / (1024 * 1024)
            ));
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        Read::by_ref(&mut file)
            .take(MAX_PROGRESS_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(describe)?;
        if bytes.len() as u64 > MAX_PROGRESS_BYTES {
            return Err(format!(
                "the progress file exceeds the {} MiB safety limit",
                MAX_PROGRESS_BYTES / (1024 * 1024)
            ));
        }
        // A crash can only tear the last line. Drop it: its mailbox is
        // verified again.
        let complete = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        if complete == 0 && !bytes.is_empty() && !header.to_string().as_bytes().starts_with(&bytes)
        {
            return Err("the progress file was not written by reverify-batch".to_owned());
        }
        let mut lines = bytes[..complete]
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty());
        let mut saved = HashMap::new();
        if let Some(first) = lines.next() {
            let found: Value = serde_json::from_slice(first)
                .map_err(|_| "the progress file was not written by reverify-batch".to_owned())?;
            if found != header {
                return Err(
                    "the progress file belongs to another project, mode or manifest; use a new file"
                        .to_owned(),
                );
            }
            for (index, line) in lines.enumerate() {
                let mut entry: Value = serde_json::from_slice(line)
                    .map_err(|_| format!("progress file line {} is damaged", index + 2))?;
                let Some(mailbox) = entry["mailbox_id"].as_str().map(str::to_owned) else {
                    return Err(format!("progress file line {} is damaged", index + 2));
                };
                saved.insert(mailbox, entry["result"].take());
            }
        }
        file.set_len(complete as u64)
            .and_then(|()| file.seek(SeekFrom::End(0)))
            .map_err(describe)?;
        let mut progress = Self {
            file: Some(file),
            saved,
        };
        if complete == 0 {
            progress.append(&header).map_err(describe)?;
        }
        Ok(progress)
    }

    /// The saved result of a mailbox and when it was verified, if the ledger
    /// still has that completed run and no newer transfer has replaced the
    /// one it checked.
    pub(super) fn reusable(
        &self,
        store: &core::StateStore,
        project_id: &str,
        job_id: &str,
        baseline_run_id: &str,
    ) -> Result<Option<(Value, String)>, String> {
        let Some(result) = self.saved.get(job_id) else {
            return Ok(None);
        };
        let Some(run_id) = result["run_id"].as_str() else {
            return Ok(None);
        };
        if result["based_on_transfer_run_id"].as_str() != Some(baseline_run_id) {
            return Ok(None);
        }
        let verified_at = store
            .completed_verification_run_time(project_id, job_id, run_id, baseline_run_id)
            .map_err(|error| format!("could not check a saved result: {error}"))?;
        Ok(verified_at.map(|time| (result.clone(), time)))
    }

    /// Save one completed mailbox. Its evidence is already in the ledger, so
    /// a failure only costs a repeat of later mailboxes after a restart.
    pub(super) fn record(&mut self, job_id: &str, result: &Value) {
        if let Err(error) = self.append(&json!({ "mailbox_id": job_id, "result": result })) {
            self.file = None;
            eprintln!(
                "WARNING: batch progress can no longer be saved ({error}); verification continues, but a restart repeats the remaining mailboxes."
            );
        }
    }

    fn append(&mut self, line: &Value) -> std::io::Result<()> {
        self.append_with_limit(line, MAX_PROGRESS_BYTES)
    }

    fn append_with_limit(&mut self, line: &Value, limit: u64) -> std::io::Result<()> {
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        let line = format!("{line}\n");
        let current_len = file.metadata()?.len();
        if current_len.saturating_add(line.len() as u64) > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "progress file exceeds the configured size limit",
            ));
        }
        file.write_all(line.as_bytes())?;
        file.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        directory: std::path::PathBuf,
        store: core::StateStore,
        project: String,
        job: String,
    }

    impl Fixture {
        /// A mailbox with a completed transfer `t1`, verified by run `v1`.
        fn new() -> Self {
            let store = core::StateStore::in_memory().unwrap();
            let project = store
                .create_project("batch", "source", "destination")
                .unwrap()
                .id;
            let job = store.add_mailbox(&project, "alice", "alice").unwrap();
            let fixture = Self {
                directory: crate::credentials::create_secret_directory().unwrap(),
                store,
                project,
                job,
            };
            fixture.transfer("t1");
            fixture
                .store
                .begin_verification_run_from_transfer(
                    &fixture.project,
                    &fixture.job,
                    "v1",
                    "t1",
                    "snapshot",
                )
                .unwrap();
            fixture
        }

        fn transfer(&self, run: &str) {
            self.store
                .insert_run_for_test(&self.project, Some(&self.job), run, "imapsync")
                .unwrap();
            self.store.finish_run(run, "completed", "done").unwrap();
        }

        fn finish_verification(&self) {
            self.store
                .finish_verification_only_run(
                    &self.project,
                    &self.job,
                    "v1",
                    core::VerificationOnlyRun {
                        evidence: &core::MailboxEvidence {
                            verification_outcome: Some(core::VerificationOutcome::Incomplete),
                            ..crate::cli::evidence::tests::exact_metadata_evidence()
                        },
                        mismatches: &[],
                        folders: &[],
                        detail: "audit",
                    },
                )
                .unwrap();
        }

        fn path(&self) -> std::path::PathBuf {
            self.directory.join("progress.jsonl")
        }

        fn open(&self, mode: &str, manifest: &[u8]) -> Result<ReverifyProgress, String> {
            ReverifyProgress::open(&self.path(), &self.project, mode, manifest)
        }

        fn reusable(&self, progress: &ReverifyProgress, baseline: &str) -> Option<Value> {
            progress
                .reusable(&self.store, &self.project, &self.job, baseline)
                .unwrap()
                .map(|(result, _)| result)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    fn result() -> Value {
        json!({ "run_id": "v1", "based_on_transfer_run_id": "t1", "missing_messages": 0 })
    }

    #[test]
    fn a_restarted_batch_reuses_only_results_the_ledger_still_backs() {
        let fixture = Fixture::new();
        fixture
            .open("metadata", b"manifest")
            .unwrap()
            .record(&fixture.job, &result());

        let progress = fixture.open("metadata", b"manifest").unwrap();
        assert_eq!(
            fixture.reusable(&progress, "t1"),
            None,
            "the run never completed"
        );
        fixture.finish_verification();
        assert_eq!(fixture.reusable(&progress, "t1"), Some(result()));
        fixture.transfer("t2");
        assert_eq!(
            fixture.reusable(&progress, "t2"),
            None,
            "a newer transfer needs a new check"
        );
        assert!(
            progress
                .reusable(&fixture.store, &fixture.project, "another", "t1")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_line_torn_by_a_crash_is_dropped_and_appending_continues() {
        let fixture = Fixture::new();
        fixture.finish_verification();
        fixture
            .open("metadata", b"manifest")
            .unwrap()
            .record("first", &result());
        let mut bytes = std::fs::read(fixture.path()).unwrap();
        let intact = bytes.len();
        bytes.extend_from_slice(br#"{"mailbox_id":"torn","res"#);
        std::fs::write(fixture.path(), &bytes).unwrap();

        let mut progress = fixture.open("metadata", b"manifest").unwrap();
        assert_eq!(
            std::fs::metadata(fixture.path()).unwrap().len(),
            intact as u64
        );
        progress.record(&fixture.job, &result());
        drop(progress);
        let progress = fixture.open("metadata", b"manifest").unwrap();
        assert_eq!(progress.saved.len(), 2);
        assert_eq!(fixture.reusable(&progress, "t1"), Some(result()));
    }

    #[test]
    fn a_header_torn_by_a_crash_starts_the_batch_again() {
        let fixture = Fixture::new();
        drop(fixture.open("metadata", b"manifest").unwrap());
        let header = std::fs::read(fixture.path()).unwrap();
        std::fs::write(fixture.path(), &header[..header.len() / 2]).unwrap();
        drop(fixture.open("metadata", b"manifest").unwrap());
        assert_eq!(std::fs::read(fixture.path()).unwrap(), header);
    }

    #[test]
    fn a_file_of_another_batch_or_another_kind_is_refused_unchanged() {
        let fixture = Fixture::new();
        drop(fixture.open("metadata", b"manifest").unwrap());
        for (mode, manifest) in [("content", &b"manifest"[..]), ("metadata", b"edited")] {
            let error = fixture.open(mode, manifest).err().unwrap();
            assert!(
                error.contains("another project, mode or manifest"),
                "{error}"
            );
        }
        for content in ["notes without a newline", "notes\n"] {
            std::fs::write(fixture.path(), content).unwrap();
            let error = fixture.open("metadata", b"manifest").err().unwrap();
            assert!(error.contains("not written by reverify-batch"), "{error}");
            assert_eq!(std::fs::read_to_string(fixture.path()).unwrap(), content);
        }
    }

    #[cfg(unix)]
    #[test]
    fn progress_file_is_owner_only_and_symlinks_are_not_followed() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let fixture = Fixture::new();
        let path = fixture.path();
        drop(fixture.open("metadata", b"manifest").unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        drop(fixture.open("metadata", b"manifest").unwrap());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let target = fixture.directory.join("target.jsonl");
        std::fs::write(&target, b"keep this file unchanged\n").unwrap();
        let link = fixture.directory.join("link.jsonl");
        symlink(&target, &link).unwrap();
        assert!(ReverifyProgress::open(&link, &fixture.project, "metadata", b"manifest").is_err());
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"keep this file unchanged\n"
        );
    }

    #[test]
    fn appending_past_the_size_limit_leaves_the_progress_file_reopenable() {
        let fixture = Fixture::new();
        let mut progress = fixture.open("metadata", b"manifest").unwrap();
        let path = fixture.path();
        let original_len = std::fs::metadata(&path).unwrap().len();
        let error = progress
            .append_with_limit(
                &json!({ "mailbox_id": fixture.job, "result": result() }),
                original_len,
            )
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), original_len);
        drop(progress);
        assert!(fixture.open("metadata", b"manifest").is_ok());
    }

    #[test]
    fn one_progress_file_cannot_be_used_by_two_batches_at_once() {
        let fixture = Fixture::new();
        let first = fixture.open("metadata", b"manifest").unwrap();
        assert!(fixture.open("metadata", b"manifest").is_err());
        drop(first);
        assert!(fixture.open("metadata", b"manifest").is_ok());
    }
}
