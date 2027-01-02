use super::*;

fn create_private_test_directory(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions).unwrap();
    }
}

#[test]
fn oauth_cleanup_records_persist_only_generated_reference_and_recovery_phase() {
    let store = StateStore::in_memory().unwrap();
    let credential_id = format!("mailswiftsync-source-test-{}", uuid::Uuid::new_v4());

    for phase in ["pending", "stored", "cleanup_required"] {
        store
            .set_oauth_cleanup_phase(&credential_id, phase)
            .unwrap();
        assert_eq!(
            store.pending_oauth_cleanup().unwrap(),
            vec![(credential_id.clone(), phase.to_owned())]
        );
    }

    let mut statement = store
        .connection
        .prepare("PRAGMA table_info(oauth_credential_cleanup)")
        .unwrap();
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(columns, ["credential_id", "phase", "created_at"]);

    store.clear_oauth_cleanup_record(&credential_id).unwrap();
    assert!(store.pending_oauth_cleanup().unwrap().is_empty());
}

#[test]
fn oauth_cleanup_detects_references_in_durable_mailbox_overrides() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth cleanup reference", "source", "destination")
        .unwrap();
    let credential_id = format!(
        "mailswiftsync-source-alice@example.org-{}",
        uuid::Uuid::new_v4()
    );
    let uuid_suffix = &credential_id[credential_id.len() - 36..];
    let row_overrides = format!(
        "source_oauth_refresh_credential_id = \"mailswiftsync-source-alice@example.org-{uuid_suffix}\""
    );
    store
        .connection
        .execute(
            "INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,destination_identity,state,row_overrides) VALUES(?1,?2,'alice@example.org','alice@example.net','alice@example.net','queued',?3)",
            rusqlite::params![uuid::Uuid::new_v4().to_string(), project.id, row_overrides],
        )
        .unwrap();

    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&credential_id)
            .unwrap()
    );
    let unrelated = format!(
        "mailswiftsync-source-bob@example.org-{}",
        uuid::Uuid::new_v4()
    );
    assert!(
        !store
            .oauth_credential_is_referenced_by_queue(&unrelated)
            .unwrap()
    );
}

#[test]
fn oauth_cleanup_detects_references_in_historical_run_snapshots() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth historical snapshot", "source", "destination")
        .unwrap();
    let job = store
        .add_mailbox(&project.id, "alice@example.org", "alice@example.net")
        .unwrap();
    let credential_id = format!(
        "mailswiftsync-source-alice@example.org-{}",
        uuid::Uuid::new_v4()
    );
    let mut form = crate::migration_plan::Form::default();
    form.profile.source_credential_id = credential_id.clone();
    store
        .begin_run_with_snapshot(
            &project.id,
            &job,
            &uuid::Uuid::new_v4().to_string(),
            "imapsync",
            &form.plan_snapshot(),
        )
        .unwrap();

    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&credential_id)
            .unwrap()
    );
    let query_plan = store
        .connection
        .prepare(
            "EXPLAIN QUERY PLAN SELECT EXISTS(SELECT 1 FROM run_oauth_credential_refs WHERE credential_id=?1)",
        )
        .unwrap()
        .query_map([credential_id], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join(" ");
    assert!(query_plan.contains("idx_run_oauth_credential_refs_credential"));
}

#[test]
fn oauth_cleanup_repairs_a_missing_snapshot_index_row_before_deciding_ownership() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth missing snapshot index", "source", "destination")
        .unwrap();
    let job = store
        .add_mailbox(&project.id, "alice@example.org", "alice@example.net")
        .unwrap();
    let credential_id = format!(
        "mailswiftsync-source-alice@example.org-{}",
        uuid::Uuid::new_v4()
    );
    let mut form = crate::migration_plan::Form::default();
    form.profile.source_oauth_refresh_credential_id = credential_id.clone();
    store
        .begin_run_with_snapshot(
            &project.id,
            &job,
            "missing-index-run",
            "imapsync",
            &form.plan_snapshot(),
        )
        .unwrap();
    store
        .connection
        .execute(
            "DELETE FROM run_oauth_snapshot_index WHERE run_id='missing-index-run'",
            [],
        )
        .unwrap();

    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&credential_id)
            .unwrap()
    );
    store.validate_internal_invariants().unwrap();
}

#[test]
fn oauth_cleanup_rebuilds_snapshot_references_after_a_broken_update_trigger() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth broken update index trigger", "source", "destination")
        .unwrap();
    let job = store
        .add_mailbox(&project.id, "alice@example.org", "alice@example.net")
        .unwrap();
    let old_credential = format!(
        "mailswiftsync-source-before@example.org-{}",
        uuid::Uuid::new_v4()
    );
    let new_credential = format!(
        "mailswiftsync-source-after@example.org-{}",
        uuid::Uuid::new_v4()
    );
    let snapshot = |credential: &str| {
        let mut form = crate::migration_plan::Form::default();
        form.profile.source_oauth_refresh_credential_id = credential.to_owned();
        form.plan_snapshot()
    };
    store
        .begin_run_with_snapshot(
            &project.id,
            &job,
            "broken-trigger-run",
            "imapsync",
            &snapshot(&old_credential),
        )
        .unwrap();
    store
        .connection
        .execute_batch(
            "DROP TRIGGER run_oauth_snapshot_index_update;
             CREATE TRIGGER run_oauth_snapshot_index_update
             AFTER UPDATE OF plan_snapshot ON runs BEGIN SELECT 1; END;",
        )
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE runs SET plan_snapshot=?1 WHERE id='broken-trigger-run'",
            [snapshot(&new_credential)],
        )
        .unwrap();

    store.migrate().unwrap();
    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&new_credential)
            .unwrap()
    );
    assert!(
        !store
            .oauth_credential_is_referenced_by_queue(&old_credential)
            .unwrap()
    );
}

#[test]
fn oauth_cleanup_rebuilds_snapshot_references_after_a_broken_insert_trigger() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth broken insert index trigger", "source", "destination")
        .unwrap();
    let job = store
        .add_mailbox(&project.id, "alice@example.org", "alice@example.net")
        .unwrap();
    let credential_id = format!(
        "mailswiftsync-source-alice@example.org-{}",
        uuid::Uuid::new_v4()
    );
    store
        .connection
        .execute_batch(
            "DROP TRIGGER run_oauth_snapshot_index_insert;
             CREATE TRIGGER run_oauth_snapshot_index_insert
             AFTER INSERT ON runs BEGIN SELECT 1; END;",
        )
        .unwrap();
    let mut form = crate::migration_plan::Form::default();
    form.profile.source_oauth_refresh_credential_id = credential_id.clone();
    store
        .begin_run_with_snapshot(
            &project.id,
            &job,
            "broken-insert-trigger-run",
            "imapsync",
            &form.plan_snapshot(),
        )
        .unwrap();

    store.migrate().unwrap();
    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&credential_id)
            .unwrap()
    );
}

#[test]
fn oversized_historical_snapshot_stays_uncertain_without_loading_it_for_cleanup() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("Oversized OAuth snapshot", "source", "destination")
        .unwrap();
    let oversized = "x".repeat(crate::core::policy::MAX_PERSISTED_PROFILE_BYTES + 1);
    store
        .connection
        .execute(
            "INSERT INTO runs(id,project_id,engine,phase_at_start,plan_snapshot,status) VALUES('oversized-oauth-snapshot',?1,'imapsync','migration',?2,'completed')",
            rusqlite::params![project.id, oversized],
        )
        .unwrap();
    let candidate = format!(
        "mailswiftsync-source-alice@example.org-{}",
        uuid::Uuid::new_v4()
    );

    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&candidate)
            .is_err()
    );
    let status: i64 = store
        .connection
        .query_row(
            "SELECT parse_status FROM run_oauth_snapshot_index WHERE run_id='oversized-oauth-snapshot'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, 2);
}

#[test]
fn invalid_utf8_historical_snapshot_stays_uncertain_without_aborting_migration() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("Damaged OAuth snapshot", "source", "destination")
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO runs(id,project_id,engine,phase_at_start,plan_snapshot,status) VALUES('damaged-oauth-snapshot',?1,'imapsync','migration',CAST(x'70ff' AS TEXT),'completed')",
            [&project.id],
        )
        .unwrap();
    store
        .connection
        .pragma_update(None, "user_version", 42)
        .unwrap();

    store.migrate().unwrap();

    let status: i64 = store
        .connection
        .query_row(
            "SELECT parse_status FROM run_oauth_snapshot_index WHERE run_id='damaged-oauth-snapshot'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, 2);
    let candidate = format!("mailswiftsync-source-alice-{}", uuid::Uuid::new_v4());
    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&candidate)
            .is_err()
    );
}

#[test]
fn weakened_oauth_index_trigger_is_refused_for_control_and_repaired_on_open() {
    let directory =
        std::env::temp_dir().join(format!("mss-oauth-trigger-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    crate::credentials::restrict_directory_permissions(&directory).unwrap();
    let path = directory.join("state.db");
    let store = StateStore::open(&path).unwrap();
    // Every expected clause is present, but the trigger can never fire.
    store
        .connection
        .execute_batch(
            "DROP TRIGGER run_oauth_snapshot_index_update;
             CREATE TRIGGER run_oauth_snapshot_index_update AFTER UPDATE OF plan_snapshot ON runs WHEN OLD.plan_snapshot<>NEW.plan_snapshot AND 0 BEGIN DELETE FROM run_oauth_credential_refs WHERE run_id=NEW.id; INSERT INTO run_oauth_snapshot_index(run_id,parse_status) VALUES(NEW.id,0) ON CONFLICT(run_id) DO UPDATE SET parse_status=0; END;",
        )
        .unwrap();
    drop(store);

    assert!(StateStore::open_for_control(&path).is_err());
    drop(StateStore::open(&path).unwrap());
    drop(StateStore::open_for_control(&path).unwrap());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn oauth_snapshot_backfill_crosses_byte_bounded_batches_without_missing_references() {
    const RUNS: usize = 160;
    const PADDING_BYTES: usize = 64 * 1024;
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth bounded snapshot backfill", "source", "destination")
        .unwrap();
    let candidate = format!(
        "mailswiftsync-source-alice@example.org-{}",
        uuid::Uuid::new_v4()
    );
    let mut form = crate::migration_plan::Form::default();
    form.profile.source_oauth_refresh_credential_id = candidate.clone();
    let snapshot = format!("{}\n#{}\n", form.plan_snapshot(), "x".repeat(PADDING_BYTES));
    let tx = store.connection.unchecked_transaction().unwrap();
    {
        let mut insert = tx
            .prepare(
                "INSERT INTO runs(id,project_id,engine,phase_at_start,plan_snapshot,status) VALUES(?1,?2,'imapsync','migration',?3,'completed')",
            )
            .unwrap();
        for index in 0..RUNS {
            insert
                .execute(rusqlite::params![
                    format!("bounded-oauth-snapshot-{index:04}"),
                    project.id,
                    snapshot
                ])
                .unwrap();
        }
    }
    tx.commit().unwrap();

    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&candidate)
            .unwrap()
    );
    let indexed: i64 = store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM run_oauth_snapshot_index WHERE parse_status=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(indexed, RUNS as i64);
}

#[test]
fn a_mixed_snapshot_batch_gives_every_run_its_own_references() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth mixed batch", "source", "destination")
        .unwrap();
    // More rows than one batch, so several threads each parse a share.
    const RUNS: usize = 300;
    let credential = |index: usize| {
        format!(
            "mailswiftsync-source-u{index}@example.org-{}",
            uuid::Uuid::from_u128((4 << 76) | (8 << 60) | index as u128)
        )
    };
    let tx = store.connection.unchecked_transaction().unwrap();
    for index in 0..RUNS {
        let snapshot = match index % 10 {
            3 => b"not = [toml".to_vec(),
            7 => b"p\xff".to_vec(),
            _ => format!(
                "[profile]\nsource_credential_id = \"{}\"\ndestination_credential_id = \"\"\n",
                credential(index)
            )
            .into_bytes(),
        };
        tx.execute(
            "INSERT INTO runs(id,project_id,engine,phase_at_start,plan_snapshot,status) VALUES(?1,?2,'imapsync','migration',CAST(?3 AS TEXT),'completed')",
            rusqlite::params![format!("run-{index:04}"), project.id, snapshot],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    store
        .refresh_pending_run_oauth_snapshot_references()
        .unwrap();

    for index in 0..RUNS {
        let (status, reference): (i64, Option<String>) = store
            .connection
            .query_row(
                "SELECT i.parse_status,c.credential_id FROM run_oauth_snapshot_index i LEFT JOIN run_oauth_credential_refs c ON c.run_id=i.run_id WHERE i.run_id=?1",
                [format!("run-{index:04}")],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        if matches!(index % 10, 3 | 7) {
            assert_eq!((status, reference), (2, None), "run {index}");
        } else {
            assert_eq!(
                (status, reference),
                (1, Some(credential(index))),
                "run {index}"
            );
        }
    }
}

#[test]
fn oauth_snapshot_reference_migration_backfills_legacy_runs() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth legacy snapshot", "source", "destination")
        .unwrap();
    let credential_id = format!(
        "mailswiftsync-source-alice@example.org-{}",
        uuid::Uuid::new_v4()
    );
    store
        .connection
        .execute_batch(
            "DROP TRIGGER run_oauth_snapshot_index_insert;
             DROP TRIGGER run_oauth_snapshot_index_update;
             DROP TABLE run_oauth_credential_refs;
             DROP TABLE run_oauth_snapshot_index;
             PRAGMA user_version=41;",
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO runs(id,project_id,engine,phase_at_start,plan_snapshot,status) VALUES('legacy-oauth-snapshot',?1,'imapsync','migration',?2,'completed')",
            rusqlite::params![
                project.id,
                format!(
                    "[profile]\nsource_credential_id = \"{credential_id}\"\ndestination_credential_id = \"\"\n"
                )
            ],
        )
        .unwrap();

    store.migrate().unwrap();
    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&credential_id)
            .unwrap()
    );
}

#[test]
fn schema_v42_oauth_index_migrates_oversized_snapshots_to_uncertain_state() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth v42 index migration", "source", "destination")
        .unwrap();
    store
        .connection
        .execute_batch(
            "DROP TRIGGER run_oauth_snapshot_index_insert;
             DROP TRIGGER run_oauth_snapshot_index_update;
             DROP TABLE run_oauth_credential_refs;
             DROP TABLE run_oauth_snapshot_index;
             CREATE TABLE run_oauth_snapshot_index (run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE, parse_status INTEGER NOT NULL CHECK(parse_status IN (0,1)));
             CREATE TABLE run_oauth_credential_refs (run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE, credential_id TEXT NOT NULL, PRIMARY KEY(run_id,credential_id));
             CREATE TRIGGER run_oauth_snapshot_index_insert AFTER INSERT ON runs BEGIN INSERT INTO run_oauth_snapshot_index(run_id,parse_status) VALUES(NEW.id,0); END;
             CREATE TRIGGER run_oauth_snapshot_index_update AFTER UPDATE OF plan_snapshot ON runs WHEN OLD.plan_snapshot<>NEW.plan_snapshot BEGIN DELETE FROM run_oauth_credential_refs WHERE run_id=NEW.id; INSERT INTO run_oauth_snapshot_index(run_id,parse_status) VALUES(NEW.id,0) ON CONFLICT(run_id) DO UPDATE SET parse_status=0; END;
             PRAGMA user_version=42;",
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO runs(id,project_id,engine,phase_at_start,plan_snapshot,status) VALUES('oversized-v42-snapshot',?1,'imapsync','migration',?2,'completed')",
            rusqlite::params![project.id, "x".repeat(1024 * 1024 + 1)],
        )
        .unwrap();

    store.migrate().unwrap();

    let status: i64 = store
        .connection
        .query_row(
            "SELECT parse_status FROM run_oauth_snapshot_index WHERE run_id='oversized-v42-snapshot'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, 2);
    let version: i64 = store
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    let check_sql: String = store
        .connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='run_oauth_snapshot_index'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(check_sql.contains("parse_status IN (0,1,2)"));
}

#[test]
fn oauth_run_reference_lookup_remains_indexed_at_100k_records() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth scale references", "source", "destination")
        .unwrap();
    let run_id = "oauth-reference-scale-run";
    store
        .connection
        .execute(
            "INSERT INTO runs(id,project_id,engine,phase_at_start,plan_snapshot,status) VALUES(?1,?2,'imapsync','migration','','completed')",
            rusqlite::params![run_id, project.id],
        )
        .unwrap();
    store
        .refresh_pending_run_oauth_snapshot_references()
        .unwrap();
    let candidate = format!(
        "mailswiftsync-source-alice@example.org-{}",
        uuid::Uuid::new_v4()
    );
    let tx = store.connection.unchecked_transaction().unwrap();
    {
        let mut insert = tx
            .prepare("INSERT INTO run_oauth_credential_refs(run_id,credential_id) VALUES(?1,?2)")
            .unwrap();
        for sequence in 0..100_000 {
            insert
                .execute(rusqlite::params![run_id, format!("synthetic-{sequence}")])
                .unwrap();
        }
        insert
            .execute(rusqlite::params![run_id, candidate])
            .unwrap();
    }
    tx.commit().unwrap();

    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&candidate)
            .unwrap()
    );
}

#[test]
fn oauth_cleanup_fails_closed_on_unreadable_run_snapshot() {
    let store = StateStore::in_memory().unwrap();
    let project = store
        .create_project("OAuth unreadable snapshot", "source", "destination")
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO runs(id,project_id,engine,phase_at_start,plan_snapshot,status) VALUES('unreadable-snapshot',?1,'imapsync','migration','not valid TOML [', 'completed')",
            [&project.id],
        )
        .unwrap();
    let credential_id = format!(
        "mailswiftsync-source-alice@example.org-{}",
        uuid::Uuid::new_v4()
    );

    assert!(
        store
            .oauth_credential_is_referenced_by_queue(&credential_id)
            .is_err()
    );
}

#[test]
fn mailbox_state_wire_values_and_policy_are_centralized() {
    let states = [
        MailboxState::Queued,
        MailboxState::Preflight,
        MailboxState::Ready,
        MailboxState::Running,
        MailboxState::Completed,
        MailboxState::Verified,
        MailboxState::VerifiedWithExceptions,
        MailboxState::Failed,
        MailboxState::Cancelled,
        MailboxState::Attention,
        MailboxState::DeltaRequired,
        MailboxState::VerificationDifference,
    ];
    for state in states {
        assert_eq!(MailboxState::parse(state.as_str()), Some(state));
    }
    assert!(MailboxState::Verified.is_verified());
    assert!(MailboxState::VerifiedWithExceptions.is_verified());
    assert!(MailboxState::VerificationDifference.needs_operator_review());
    assert!(!MailboxState::Ready.needs_operator_review());
    assert_eq!(MailboxState::parse("unknown"), None);
}

#[test]
fn capability_parser_selects_modern_strategy() {
    let caps = ServerCapabilities::parse(
        "* CAPABILITY IMAP4rev1 UIDPLUS CONDSTORE QRESYNC SPECIAL-USE APPENDLIMIT=52428800\r\na1 OK",
    );
    assert!(caps.supports("qresync"));
    assert!(caps.detected_capabilities().contains(&"QRESYNC advertised"));
    assert_eq!(caps.append_limit_bytes, Some(52_428_800));
    assert!(!caps.inventory_complete);
}

#[test]
fn capability_parser_keeps_invalid_append_limit_unknown() {
    let caps = ServerCapabilities::parse("* CAPABILITY IMAP4rev1 APPENDLIMIT=unknown\r\na1 OK");
    assert!(caps.append_limit_bytes.is_none());
}

#[test]
fn capability_parser_requires_and_counts_authenticated_inventory() {
    let caps = ServerCapabilities::parse_with_inventory(
        "* CAPABILITY IMAP4rev1 SPECIAL-USE\r\na1 OK",
        "* LIST (\\HasNoChildren \\iNbOx) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren \\aRcHiVe) \"/\" \"Archive\"\r\n* LIST (\\HasNoChildren \\fLaGgEd) \"/\" \"Flagged\"\r\n* LIST (\\HasNoChildren) \"/\" \"\\Sent\"\r\na2 OK LIST completed",
    );
    assert!(caps.inventory_complete);
    assert_eq!(caps.mailbox_count, 4);
    assert_eq!(caps.special_use_mailboxes, 2);
}

#[test]
fn capability_parser_does_not_treat_tagged_list_ok_as_inventory() {
    let caps = ServerCapabilities::parse_with_inventory(
        "* CAPABILITY IMAP4rev1\r\na1 OK",
        "a2 OK LIST completed",
    );
    assert!(!caps.inventory_complete);
    assert_eq!(caps.mailbox_count, 0);
}

#[test]
fn quota_parser_distinguishes_unknown_from_exhausted_capacity() {
    let mut caps = ServerCapabilities::parse_with_inventory(
        "* CAPABILITY IMAP4rev1 QUOTA\r\na1 OK",
        "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\na2 OK",
    );
    caps.record_quota_response("* QUOTAROOT \"\" \"\"\r\na3 OK");
    assert!(!caps.quota_observed);
    assert!(!caps.quota_exceeded);

    caps.record_quota_response(
        "* QUOTA \"\" (STORAGE 100 100 MESSAGE 5 10)\r\na4 OK GETQUOTAROOT completed",
    );
    assert!(caps.quota_observed);
    assert!(caps.quota_exceeded);
    assert_eq!(
        caps.quota_resources.get("STORAGE"),
        Some(&capabilities::QuotaResource {
            used: 100,
            limit: 100
        })
    );
    assert_eq!(
        caps.quota_resources.get("MESSAGE"),
        Some(&capabilities::QuotaResource { used: 5, limit: 10 })
    );
}

#[test]
fn quota_parser_does_not_treat_zero_limit_as_exhausted() {
    let mut caps = ServerCapabilities::parse_with_inventory(
        "* CAPABILITY IMAP4rev1 QUOTA\r\na1 OK",
        "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\na2 OK",
    );
    caps.record_quota_response("* QUOTA \"\" (STORAGE 999 0 MESSAGE 999 0)");
    assert!(caps.quota_observed);
    assert!(!caps.quota_exceeded);
}

#[test]
fn quota_parser_keeps_malformed_usage_unknown() {
    let mut caps = ServerCapabilities::parse_with_inventory(
        "* CAPABILITY IMAP4rev1 QUOTA\r\na1 OK",
        "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\na2 OK",
    );
    caps.record_quota_response("* QUOTA \"\" (STORAGE unknown 100)");
    assert!(!caps.quota_observed);
    assert!(!caps.quota_exceeded);
}
#[test]
fn evidence_is_durable_and_explainable() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("pilot", "old.example", "new.example")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "a@example", "a@example")
        .unwrap();
    let e = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 8,
        destination_messages: 8,
        source_bytes: 10,
        destination_bytes: 10,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    db.record_evidence(&job, &e).unwrap();
    assert_eq!(
        db.evidence(&job).unwrap().unwrap().confidence_percent(),
        100
    );
    assert_eq!(
        db.evidence(&job).unwrap().unwrap().evidence_scope(),
        EvidenceScope::EngineConfirmed
    );
    db.transition(&project.id, Phase::Preflight).unwrap();
    db.transition(&project.id, Phase::Verification).unwrap();
    assert_eq!(
        db.project(&project.id).unwrap().unwrap().phase,
        Phase::Verification
    );
}

#[test]
fn sqlite_rejects_negative_evidence_counters_and_readers_fail_closed() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("counter-integrity", "old.example", "new.example")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "a@example", "a@example")
        .unwrap();

    let error = db
            .connection
            .execute(
                "INSERT INTO evidence(job_id,source_messages,destination_messages,source_bytes,destination_bytes,failed_messages) VALUES(?1,-1,0,0,0,0)",
                [&job],
            )
            .unwrap_err();
    assert!(matches!(error, rusqlite::Error::SqliteFailure(_, _)));

    // Exercise the deserialization boundary independently of SQLite's
    // CHECK constraint. This models a malformed legacy/manual ledger.
    db.connection
        .execute_batch("PRAGMA ignore_check_constraints=ON;")
        .unwrap();
    db.connection
            .execute(
                "INSERT INTO evidence(job_id,source_messages,destination_messages,source_bytes,destination_bytes,failed_messages) VALUES(?1,-1,0,0,0,0)",
                [&job],
            )
            .unwrap();
    assert!(db.evidence(&job).is_err());
}

#[test]
fn message_level_evidence_counts_round_trip_through_the_ledger() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("message-counts", "old.example", "new.example")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "a@example", "a@example")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: Some(VerificationOutcome::Missing),
        source_messages: 10,
        destination_messages: 9,
        source_bytes: 100,
        destination_bytes: 90,
        unmatched_messages: Some(3),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 3,
        extra_messages: 2,
        modified_messages: 1,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };

    db.record_evidence(&job, &evidence).unwrap();

    assert_eq!(db.evidence(&job).unwrap(), Some(evidence));
}

#[test]
fn probable_message_evidence_round_trips_without_becoming_exact() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("probable-counts", "old.example", "new.example")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "a@example", "a@example")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::MetadataReconciliation,
        verification_outcome: Some(VerificationOutcome::ProbableMatch),
        source_messages: 100,
        destination_messages: 100,
        source_bytes: 1_000,
        destination_bytes: 1_000,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 1,
        rfc_message_id_matches: 7,
        synthetic_identity_matches: 1,
        flag_verification: None,
    };

    db.record_evidence(&job, &evidence).unwrap();

    let loaded = db.evidence(&job).unwrap().unwrap();
    let loaded_history = db.latest_evidence_for_run(&job).unwrap().unwrap().1;
    assert_eq!(loaded_history.rfc_message_id_matches, 7);
    assert_eq!(loaded_history.synthetic_identity_matches, 1);
    assert_eq!(loaded.probable_count(), 1);
    assert_eq!(
        loaded.verification_outcome(),
        VerificationOutcome::ProbableMatch
    );
    assert!(!loaded.is_exact_match());
}

#[test]
fn schema_v30_migration_adds_identity_match_counters_to_current_and_history() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("identity-counter-migration", "source", "dest")
        .unwrap();
    let job = db.add_mailbox(&project.id, "source", "dest").unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::MetadataReconciliation,
        verification_outcome: Some(VerificationOutcome::ProbableMatch),
        source_messages: 1,
        destination_messages: 1,
        source_bytes: 8,
        destination_bytes: 8,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 1,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 1,
        flag_verification: None,
    };
    db.record_evidence(&job, &evidence).unwrap();
    db.connection
        .execute_batch(
            "ALTER TABLE evidence DROP COLUMN rfc_message_id_matches;
             ALTER TABLE evidence DROP COLUMN synthetic_identity_matches;
             ALTER TABLE evidence_history DROP COLUMN rfc_message_id_matches;
             ALTER TABLE evidence_history DROP COLUMN synthetic_identity_matches;
             PRAGMA user_version=30;",
        )
        .unwrap();

    db.migrate().unwrap();

    let migrated = db.evidence(&job).unwrap().unwrap();
    assert_eq!(migrated.rfc_message_id_matches, 0);
    assert_eq!(migrated.synthetic_identity_matches, 0);
    let historical = db.latest_evidence_for_run(&job).unwrap().unwrap().1;
    assert_eq!(historical.rfc_message_id_matches, 0);
    assert_eq!(historical.synthetic_identity_matches, 0);
}

#[test]
fn message_mismatch_details_commit_atomically_with_terminal_evidence() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("message-details", "old.example", "new.example")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "a@example", "a@example")
        .unwrap();
    let run_id = "message-detail-run";
    db.begin_run(&project.id, &job, run_id, "imapsync").unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 1,
        destination_messages: 0,
        source_bytes: 42,
        destination_bytes: 0,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 1,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    let mismatch = MessageMismatch {
        id: "message-detail-mismatch".into(),
        job_id: std::sync::Arc::from(job.clone()),
        run_id: std::sync::Arc::from(run_id),
        mismatch_type: message_verification::MismatchType::Missing,
        source_folder: Some("INBOX".into()),
        destination_folder: None,
        source_uidvalidity: Some(7),
        destination_uidvalidity: None,
        source_uid: Some("12".into()),
        dest_uid: None,
        source_message_id: Some("<missing@example>".into()),
        dest_message_id: None,
        source_size_bytes: Some(42),
        dest_size_bytes: None,
        source_date: Some("2026-01-01T00:00:00Z".into()),
        dest_date: None,
        source_fingerprint: None,
        destination_fingerprint: None,
    };

    db.finish_run_for_mailbox_with_evidence_and_mismatches_and_checkpoint(
        &project.id,
        &job,
        run_id,
        "completed",
        "verification_difference",
        "message mismatch",
        &evidence,
        &[mismatch],
        None,
    )
    .unwrap();

    // Privacy boundary: message_id is not persisted in the durable ledger for
    // privacy reasons. Test verifies mismatch is recorded atomically with evidence.
    let stored: (i64, String, Option<String>) = db
            .connection
            .query_row(
                "SELECT COUNT(*),mismatch_type,source_message_id FROM message_mismatches WHERE job_id=?1 AND run_id=?2",
                rusqlite::params![job, run_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
    assert_eq!(stored.0, 1);
    assert_eq!(stored.1, "missing");
    assert_eq!(stored.2, None); // message_id omitted for privacy
    assert_eq!(db.run_status(run_id).unwrap().as_deref(), Some("completed"));
}

#[test]
fn sqlite_full_rolls_back_terminal_evidence_and_allows_retry() {
    const MISMATCH_COUNT: usize = 4_000;
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("evidence-full", "old.example", "new.example")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "a@example", "a@example")
        .unwrap();
    let run_id = "evidence-full-run";
    db.begin_run(&project.id, &job, run_id, "imapsync").unwrap();

    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::MetadataReconciliation,
        verification_outcome: Some(VerificationOutcome::Missing),
        source_messages: MISMATCH_COUNT as u64,
        destination_messages: 0,
        source_bytes: MISMATCH_COUNT as u64,
        destination_bytes: 0,
        unmatched_messages: Some(MISMATCH_COUNT as u64),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: true,
        missing_messages: MISMATCH_COUNT as u64,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    let wide_value = "x".repeat(240);
    let mismatches = (0..MISMATCH_COUNT)
        .map(|index| MessageMismatch {
            id: format!("evidence-full-{index}"),
            job_id: std::sync::Arc::from(job.clone()),
            run_id: std::sync::Arc::from(run_id),
            mismatch_type: message_verification::MismatchType::Missing,
            source_folder: Some("INBOX".into()),
            destination_folder: None,
            source_uidvalidity: Some(7),
            destination_uidvalidity: None,
            source_uid: Some(format!("{index:0240}")),
            dest_uid: None,
            source_message_id: None,
            dest_message_id: None,
            source_size_bytes: Some(1),
            dest_size_bytes: None,
            source_date: Some(wide_value.clone()),
            dest_date: None,
            source_fingerprint: Some("a".repeat(128)),
            destination_fingerprint: None,
        })
        .collect::<Vec<_>>();

    db.connection.execute_batch("VACUUM").unwrap();
    let page_count: i64 = db
        .connection
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();
    let maximum = page_count + 2;
    let configured_maximum: i64 = db
        .connection
        .query_row(&format!("PRAGMA max_page_count={maximum}"), [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(configured_maximum, maximum);

    let error = db
        .finish_run_for_mailbox_with_evidence_and_mismatches_and_checkpoint(
            &project.id,
            &job,
            run_id,
            "completed",
            "verification_difference",
            "evidence commit storage fault",
            &evidence,
            &mismatches,
            None,
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("database or disk is full"),
        "{error}"
    );

    let run_status: String = db
        .connection
        .query_row("SELECT status FROM runs WHERE id=?1", [run_id], |row| {
            row.get(0)
        })
        .unwrap();
    let mailbox_state: String = db
        .connection
        .query_row(
            "SELECT state FROM mailbox_jobs WHERE id=?1",
            [&job],
            |row| row.get(0),
        )
        .unwrap();
    let evidence_history_rows: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM evidence_history WHERE run_id=?1",
            [run_id],
            |row| row.get(0),
        )
        .unwrap();
    let mismatch_rows: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM message_mismatches WHERE run_id=?1",
            [run_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(run_status, "running");
    assert_eq!(mailbox_state, "running");
    assert_eq!(evidence_history_rows, 0);
    assert_eq!(mismatch_rows, 0);

    db.connection
        .query_row("PRAGMA max_page_count=2147483646", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    db.finish_run_for_mailbox_with_evidence_and_mismatches_and_checkpoint(
        &project.id,
        &job,
        run_id,
        "completed",
        "verification_difference",
        "evidence commit retried after storage recovery",
        &evidence,
        &mismatches,
        None,
    )
    .unwrap();
    assert_eq!(db.run_status(run_id).unwrap().as_deref(), Some("completed"));
    assert_eq!(
        db.mailbox_state(&job).unwrap().as_deref(),
        Some("verification_difference")
    );
    assert_eq!(
        db.latest_evidence_for_run(&job)
            .unwrap()
            .unwrap()
            .1
            .missing_messages,
        MISMATCH_COUNT as u64
    );
    assert_eq!(
        db.connection
            .query_row(
                "SELECT COUNT(*) FROM message_mismatches WHERE run_id=?1",
                [run_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
        MISMATCH_COUNT as i64
    );
}

#[test]
fn mismatch_storage_rejects_negative_unsigned_fields() {
    let db = StateStore::in_memory().unwrap();
    db.connection
            .execute(
                "INSERT INTO projects(id,name,source_endpoint,destination_endpoint,phase) VALUES('p','p','s','d','planning')",
                [],
            )
            .unwrap();
    db.connection
            .execute(
                "INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,destination_identity,state) VALUES('j','p','INBOX','INBOX','INBOX','queued')",
                [],
            )
            .unwrap();
    db.connection
            .execute(
                "INSERT INTO runs(id,project_id,job_id,engine,phase_at_start,plan_snapshot,status) VALUES('r','p','j','test','discovery','','completed')",
                [],
            )
            .unwrap();
    let insert = db.connection
            .execute(
                "INSERT INTO message_mismatches(id,job_id,run_id,mismatch_type,source_uidvalidity) VALUES('m','j','r','missing',-1)",
                [],
            )
            .unwrap_err();
    assert!(matches!(insert, rusqlite::Error::SqliteFailure(_, _)));
}

#[test]
fn project_and_mailbox_creation_are_recorded_in_the_audit_ledger() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("audit", "old.example", "new.example")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source@example", "destination@example")
        .unwrap();

    let events = db
        .connection
        .prepare("SELECT kind, detail FROM events WHERE project_id=?1 ORDER BY id")
        .unwrap()
        .query_map([&project.id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].0, "project_created");
    assert_eq!(events[1].0, "mailbox_added");
    assert!(events[1].1.contains("destination@example"));
    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("queued"));
}

#[test]
fn batch_admission_state_is_read_once_and_returned_in_request_order() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("batch", "old.example", "new.example")
        .unwrap();
    let first = db
        .add_mailbox(&project.id, "first-source", "first-destination")
        .unwrap();
    let second = db
        .add_mailbox(&project.id, "second-source", "second-destination")
        .unwrap();
    db.connection
            .execute(
                "UPDATE mailbox_jobs SET state='ready', preflight_plan='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', checkpoint='checkpoint-2' WHERE id=?1",
                [&second],
            )
            .unwrap();
    db.connection
            .execute(
                "UPDATE mailbox_jobs SET state='failed', preflight_plan='bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb' WHERE id=?1",
                [&first],
            )
            .unwrap();

    let rows = db
        .batch_admission_states(&project.id, &[second.clone(), first.clone()])
        .unwrap();
    assert_eq!(rows[0].job_id, second);
    assert_eq!(rows[0].state, "ready");
    assert!(!rows[0].verified_terminal);
    assert_eq!(rows[0].checkpoint.as_deref(), Some("checkpoint-2"));
    assert_eq!(rows[1].job_id, first);
    assert_eq!(rows[1].state, "failed");
    assert!(!rows[1].verified_terminal);
    assert_eq!(rows[1].checkpoint, None);
    assert!(
        db.batch_admission_states(&project.id, &["missing".into()])
            .is_err()
    );
}

#[test]
fn batch_admission_state_handles_more_ids_than_one_sqlite_query_chunk() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("large batch", "old.example", "new.example")
        .unwrap();
    let mut job_ids = Vec::with_capacity(501);
    for index in 0..501 {
        job_ids.push(
            db.add_mailbox(
                &project.id,
                &format!("source-{index}@example.com"),
                &format!("destination-{index}@example.com"),
            )
            .unwrap(),
        );
    }

    let rows = db.batch_admission_states(&project.id, &job_ids).unwrap();
    assert_eq!(rows.len(), job_ids.len());
    assert_eq!(
        rows.first().map(|row| row.job_id.as_str()),
        job_ids.first().map(String::as_str)
    );
    assert_eq!(
        rows.last().map(|row| row.job_id.as_str()),
        job_ids.last().map(String::as_str)
    );
}

#[test]
fn dovecot_checkpoint_commits_with_terminal_mailbox_state() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("checkpoint", "old.example", "new.example")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source@example", "destination@example")
        .unwrap();
    db.begin_run(&project.id, &job, "checkpoint-run", "dovecot")
        .unwrap();

    db.finish_run_for_mailbox_with_checkpoint(
        &project.id,
        &job,
        "checkpoint-run",
        "completed",
        "completed",
        "",
        Some("AQAAAHm4+Jk="),
    )
    .unwrap();

    assert_eq!(
        db.mailbox_checkpoint(&job).unwrap().as_deref(),
        Some("AQAAAHm4+Jk=")
    );
    assert_eq!(
        db.run_status("checkpoint-run").unwrap().as_deref(),
        Some("completed")
    );
}

#[test]
fn malformed_dovecot_checkpoint_is_rejected_before_terminal_commit() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("checkpoint-validation", "old.example", "new.example")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source@example", "destination@example")
        .unwrap();
    db.begin_run(&project.id, &job, "checkpoint-invalid", "dovecot")
        .unwrap();

    assert!(
        db.finish_run_for_mailbox_with_checkpoint(
            &project.id,
            &job,
            "checkpoint-invalid",
            "completed",
            "completed",
            "",
            Some("state with whitespace"),
        )
        .is_err()
    );
    assert_eq!(
        db.run_status("checkpoint-invalid").unwrap().as_deref(),
        Some("running")
    );
    assert_eq!(db.mailbox_checkpoint(&job).unwrap(), None);
}

#[test]
fn failed_run_cannot_replace_previous_dovecot_checkpoint() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("checkpoint-failure", "old.example", "new.example")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source@example", "destination@example")
        .unwrap();
    db.begin_run(&project.id, &job, "checkpoint-failure-run", "dovecot")
        .unwrap();

    assert!(
        db.finish_run_for_mailbox_with_checkpoint(
            &project.id,
            &job,
            "checkpoint-failure-run",
            "failed",
            "failed",
            "verification failed",
            Some("AQAAAHm4+Jk="),
        )
        .is_err()
    );
    assert_eq!(
        db.run_status("checkpoint-failure-run").unwrap().as_deref(),
        Some("running")
    );
    assert_eq!(db.mailbox_checkpoint(&job).unwrap(), None);
}

#[test]
fn folder_mismatch_cannot_claim_full_confidence() {
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 10,
        destination_messages: 10,
        source_bytes: 100,
        destination_bytes: 100,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 4,
        destination_folders: 3,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    assert_eq!(evidence.confidence_percent(), 0);
    assert_eq!(evidence.evidence_level(), "Aggregate mismatch");
    assert_eq!(
        evidence.verification_level(),
        "Level 1 — Aggregate evidence — individual messages not compared"
    );
    assert!(!evidence.is_exact_match());
}

#[test]
fn balanced_aggregate_totals_cannot_hide_message_level_mismatches() {
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 10_000,
        destination_messages: 10_000,
        source_bytes: 50_000_000,
        destination_bytes: 50_000_000,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 12,
        destination_folders: 12,
        authoritative: true,
        missing_messages: 1,
        extra_messages: 1,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };

    assert_eq!(evidence.evidence_level(), "Message-level mismatch");
    assert_eq!(evidence.confidence_percent(), 0);
    assert!(!evidence.is_exact_match());

    let modified = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 1,
        ..evidence
    };
    assert_eq!(modified.evidence_level(), "Message-level mismatch");
    assert_eq!(modified.confidence_percent(), 0);
    assert!(!modified.is_exact_match());
}

#[test]
fn empty_mailbox_with_failures_is_not_verified() {
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 0,
        destination_messages: 0,
        source_bytes: 0,
        destination_bytes: 0,
        unmatched_messages: Some(0),
        failed_messages: 1,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    assert_eq!(evidence.confidence_percent(), 0);
    assert_eq!(evidence.evidence_level(), "Incomplete evidence");
    assert_eq!(
        evidence.verification_level(),
        "Incomplete evidence — no verification level"
    );
}

#[test]
fn aggregate_match_has_bounded_but_nonmisleading_score() {
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 12,
        destination_messages: 12,
        source_bytes: 100,
        destination_bytes: 100,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 2,
        destination_folders: 2,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    assert_eq!(evidence.confidence_percent(), 85);
    assert!(evidence.is_exact_match());
    assert_eq!(
        evidence.evidence_level(),
        "Aggregate match — not message-body proof"
    );
    assert_eq!(
        evidence.evidence_scope(),
        EvidenceScope::AggregateReconciled
    );
    assert_eq!(evidence.evidence_scope().label(), "aggregate-reconciled");
    assert_eq!(
        evidence.verification_level(),
        "Level 1 — Aggregate evidence — individual messages not compared"
    );
    assert_eq!(
        MailboxEvidence {
            verification_method: VerificationMethod::MetadataReconciliation,
            ..evidence.clone()
        }
        .verification_level(),
        "Level 2 — Per-message metadata reconciliation — bodies not compared"
    );
    assert_eq!(
        MailboxEvidence {
            verification_method: VerificationMethod::MetadataReconciliation,
            flag_verification: Some(FlagVerification {
                compared_messages: 12,
                mismatched_messages: 0,
                excepted_messages: 0,
            }),
            ..evidence.clone()
        }
        .evidence_level(),
        "Metadata match — message bodies not compared"
    );
    assert_eq!(
        MailboxEvidence {
            verification_method: VerificationMethod::BodyHash,
            ..evidence.clone()
        }
        .verification_level(),
        "Level 3 — Bounded content fingerprints — not full byte-for-byte proof"
    );
    assert_eq!(
        MailboxEvidence {
            verification_method: VerificationMethod::AggregateEngine,
            ..evidence
        }
        .evidence_level(),
        "Aggregate match — not message-body proof"
    );
}

#[test]
fn mailbox_state_machine_allows_retry_but_rejects_backwards_moves() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    assert!(db.set_mailbox_state(&job, "running").is_err());
    db.set_mailbox_state_for_test(&job, "running").unwrap();
    db.set_mailbox_state(&job, "failed").unwrap();
    db.set_mailbox_state_for_test(&job, "running").unwrap();
    assert!(db.set_mailbox_state(&job, "queued").is_err());
}

#[test]
fn mailbox_state_machine_has_an_exhaustive_transition_matrix() {
    let states = [
        "queued",
        "preflight",
        "ready",
        "running",
        "completed",
        "delta_required",
        "verification_difference",
        "failed",
        "cancelled",
        "verified",
        "attention",
    ];
    let allowed = [
        (
            "queued",
            &[
                "preflight",
                "ready",
                "running",
                "failed",
                "cancelled",
                "attention",
            ] as &[&str],
        ),
        ("preflight", &["ready", "running", "failed", "cancelled"]),
        ("ready", &["running", "failed", "cancelled"]),
        (
            "running",
            &[
                "ready",
                "completed",
                "delta_required",
                "verification_difference",
                "failed",
                "cancelled",
                "attention",
            ],
        ),
        (
            "completed",
            &[
                "verified",
                "delta_required",
                "verification_difference",
                "running",
                "attention",
            ],
        ),
        (
            "delta_required",
            &["running", "failed", "cancelled", "attention"],
        ),
        (
            "verification_difference",
            &["running", "failed", "cancelled", "attention"],
        ),
        ("failed", &["running", "attention"]),
        ("cancelled", &["running", "attention"]),
        (
            "verified",
            &["ready", "delta_required", "running", "attention"],
        ),
        (
            "verified_with_exceptions",
            &["ready", "delta_required", "running", "attention"],
        ),
        ("attention", &["running"]),
    ];
    for current in states {
        for next in states {
            let expected = allowed
                .iter()
                .find(|(state, _)| *state == current)
                .is_some_and(|(_, targets)| targets.contains(&next));
            assert_eq!(
                valid_mailbox_transition(current, next),
                expected,
                "unexpected mailbox transition {current} -> {next}"
            );
        }
    }
    assert!(!valid_mailbox_transition("unknown", "running"));
    assert!(!valid_mailbox_transition("ready", "unknown"));
}

#[test]
fn mailbox_cannot_start_two_runs_or_be_verified_without_evidence() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-owner", "test")
        .unwrap();
    assert!(
        db.begin_run(&project.id, &job, "run-second", "test")
            .is_err()
    );
    assert!(db.set_mailbox_state(&job, "verified").is_err());
    assert!(
        db.finish_run_for_mailbox(
            &project.id,
            &job,
            "run-owner",
            "completed",
            "verified",
            "without evidence",
        )
        .is_err()
    );
}

#[test]
fn terminal_run_and_mailbox_states_must_agree() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("terminal-pair", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-terminal-pair", "test")
        .unwrap();

    assert!(
        db.finish_run_for_mailbox(
            &project.id,
            &job,
            "run-terminal-pair",
            "failed",
            "completed",
            "contradictory terminal state",
        )
        .is_err()
    );
    assert_eq!(
        db.run_status("run-terminal-pair").unwrap().as_deref(),
        Some("running")
    );
    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("running"));
}

#[test]
fn newer_run_cannot_reuse_older_evidence_for_verified_state() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("evidence-age", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 1,
        destination_messages: 1,
        source_bytes: 10,
        destination_bytes: 10,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    db.begin_run(&project.id, &job, "run-with-evidence", "test")
        .unwrap();
    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "run-with-evidence",
        "completed",
        "verified",
        "",
        &evidence,
    )
    .unwrap();
    db.begin_run(&project.id, &job, "run-without-evidence", "test")
        .unwrap();
    db.finish_run_for_mailbox(
        &project.id,
        &job,
        "run-without-evidence",
        "completed",
        "completed",
        "verification unavailable",
    )
    .unwrap();
    assert!(db.set_mailbox_state(&job, "verified").is_err());
}

#[test]
fn generic_terminal_completion_cannot_reuse_stale_evidence_for_verified() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("stale-terminal-evidence", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 1,
        destination_messages: 1,
        source_bytes: 10,
        destination_bytes: 10,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    db.begin_run(&project.id, &job, "run-old-evidence", "imapsync")
        .unwrap();
    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "run-old-evidence",
        "completed",
        "verified",
        "",
        &evidence,
    )
    .unwrap();

    db.begin_run(&project.id, &job, "run-no-evidence", "imapsync")
        .unwrap();
    assert!(
        db.finish_run_for_mailbox(
            &project.id,
            &job,
            "run-no-evidence",
            "completed",
            "verified",
            "stale evidence must not be reused",
        )
        .is_err()
    );
    assert_eq!(
        db.run_status("run-no-evidence").unwrap().as_deref(),
        Some("running")
    );
    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("running"));
}

#[test]
fn database_rejects_two_running_runs_for_one_mailbox() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-one", "test").unwrap();
    let result = db.connection.execute(
            "INSERT INTO runs(id,project_id,job_id,engine,plan_snapshot,status) VALUES(?1,?2,?3,'test','','running')",
            rusqlite::params!["run-two", project.id, job],
        );
    assert!(result.is_err());
}

#[test]
fn project_cannot_complete_without_verified_mailboxes() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.transition(&project.id, Phase::Preflight).unwrap();
    db.transition(&project.id, Phase::Verification).unwrap();
    assert!(!db.all_mailboxes_verified(&project.id).unwrap());
    assert!(db.transition(&project.id, Phase::Complete).is_err());
    db.set_mailbox_state_for_test(&job, "running").unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "run-project-complete", "test")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 1,
        destination_messages: 1,
        source_bytes: 10,
        destination_bytes: 10,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "run-project-complete",
        "completed",
        "verified",
        "verified",
        &evidence,
    )
    .unwrap();
    assert!(db.all_mailboxes_verified(&project.id).unwrap());
    db.transition(&project.id, Phase::Complete).unwrap();

    // Complete is a durable terminal project state. Reopening must be an
    // explicit, separately audited operation rather than an incidental
    // consequence of editing the queue or starting another run.
    assert!(
        db.add_mailbox(&project.id, "new-source", "new-destination")
            .is_err()
    );
    assert!(
        db.begin_run(&project.id, &job, "run-after-complete", "test")
            .is_err()
    );
    assert!(db.set_mailbox_state(&job, "attention").is_err());
    assert!(
        db.set_preflight_plan(
            &job,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        )
        .is_err()
    );
    assert!(
        db.reopen_project(&project.id, "approved\nproject_reopened")
            .is_err()
    );
    assert!(
        db.reopen_project(&project.id, "approved\u{2028}project_reopened")
            .is_err()
    );
    assert!(
        db.reopen_project(&project.id, "approved\u{2029}project_reopened")
            .is_err()
    );
    db.reopen_project(&project.id, "customer requested a post-cutover correction")
        .unwrap();
    assert_eq!(
        db.project(&project.id).unwrap().unwrap().phase,
        Phase::Attention
    );
    assert_eq!(
        db.mailbox_state(&job).unwrap().as_deref(),
        Some("attention")
    );
    assert!(!db.all_mailboxes_verified(&project.id).unwrap());
    db.transition(&project.id, Phase::Verification).unwrap();
    assert!(db.transition(&project.id, Phase::Complete).is_err());
    let reopened_job = db
        .add_mailbox(&project.id, "new-source", "new-destination")
        .unwrap();
    assert_eq!(
        db.mailbox_state(&reopened_job).unwrap().as_deref(),
        Some("queued")
    );
    assert!(db.reopen_project(&project.id, "").is_err());
}

#[test]
fn attention_phase_can_return_to_reviewable_work() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();

    db.transition(&project.id, Phase::Attention).unwrap();
    db.transition(&project.id, Phase::Preflight).unwrap();
    db.transition(&project.id, Phase::Verification).unwrap();

    assert_eq!(
        db.project(&project.id).unwrap().unwrap().phase,
        Phase::Verification
    );
}

#[test]
fn completed_project_cannot_be_reopened_without_verified_mailboxes() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let refused = db
        .reopen_project(&project.id, "incremental sync requested")
        .unwrap_err();
    // A named policy refusal, not SQLite's "Query is not read-only".
    assert!(super::is_ledger_rejection(&refused));
    assert!(
        refused
            .to_string()
            .contains("only a completed project can be reopened"),
        "{refused}"
    );
    let refused = db.transition(&project.id, Phase::Verification).unwrap_err();
    assert!(
        refused.to_string().contains("requires a preflight first"),
        "{refused}"
    );
}

#[test]
fn running_jobs_are_recovered_for_operator_review() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.set_mailbox_state_for_test(&job, "running").unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "run-1", "test")
        .unwrap();
    assert_eq!(db.recover_abandoned_jobs().unwrap(), 1);
    assert!(db.set_mailbox_state(&job, "queued").is_err());
    assert_eq!(
        db.run_status("run-1").unwrap().as_deref(),
        Some("abandoned")
    );
    assert_eq!(
        db.mailbox_attention_reason(&job).unwrap(),
        Some(AttentionReason::ProcessIdentityUnverified)
    );
}

#[test]
fn active_process_identity_is_durable_and_cleared_on_recovery() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-process", "test")
        .unwrap();
    db.register_process(&ActiveProcess {
        run_id: "run-process".into(),
        job_id: job.clone(),
        pid: 4242,
        start_ticks: Some(7),
        process_group: Some(4242),
        session_id: Some(4242),
        executable: "test".into(),
    })
    .unwrap();
    assert_eq!(
        db.active_processes().unwrap(),
        vec![ActiveProcess {
            run_id: "run-process".into(),
            job_id: job,
            pid: 4242,
            start_ticks: Some(7),
            process_group: Some(4242),
            session_id: Some(4242),
            executable: "test".into(),
        }]
    );
    db.recover_abandoned_jobs().unwrap();
    assert!(db.active_processes().unwrap().is_empty());
}

#[test]
fn active_process_rejects_run_and_mailbox_from_different_projects() {
    let db = StateStore::in_memory().unwrap();
    let first = db
        .create_project("first", "source-a", "destination-a")
        .unwrap();
    let first_job = db
        .add_mailbox(&first.id, "source-a", "destination-a")
        .unwrap();
    let second = db
        .create_project("second", "source-b", "destination-b")
        .unwrap();
    let second_job = db
        .add_mailbox(&second.id, "source-b", "destination-b")
        .unwrap();
    db.begin_run(&first.id, &first_job, "run-first", "test")
        .unwrap();

    let result = db.register_process(&ActiveProcess {
        run_id: "run-first".into(),
        job_id: second_job,
        pid: 4242,
        start_ticks: Some(7),
        process_group: Some(4242),
        session_id: Some(4242),
        executable: "test".into(),
    });
    assert!(result.is_err());
    assert!(db.active_processes().unwrap().is_empty());
}

#[test]
fn active_destination_lock_blocks_case_variant_account_in_another_project() {
    let db = StateStore::in_memory().unwrap();
    let first = db
        .create_project("first-case-lock", "source-a", "destination")
        .unwrap();
    let first_job = db
        .add_mailbox(&first.id, "source-a", "User@example.test")
        .unwrap();
    let second = db
        .create_project("second-case-lock", "source-b", "destination")
        .unwrap();
    let second_job = db
        .add_mailbox(&second.id, "source-b", "user@example.test")
        .unwrap();
    for (job_id, mailbox) in [
        (&first_job, "User@example.test"),
        (&second_job, "user@example.test"),
    ] {
        db.connection
            .execute(
                "UPDATE mailbox_jobs SET config=?1 WHERE id=?2",
                params![
                    format!(
                        "destination_host = \"mail.customer.example\"\ndestination_user = \"{mailbox}\"\ndestination_tls = \"imaps\"\ndestination_port = \"993\""
                    ),
                    job_id
                ],
            )
            .unwrap();
    }
    db.begin_run(&first.id, &first_job, "run-case-lock-one", "test")
        .unwrap();
    assert!(
        db.begin_run(&second.id, &second_job, "run-case-lock-two", "test")
            .is_err()
    );
}

#[test]
fn verification_admission_blocks_an_active_conflicting_destination_in_another_project() {
    let db = StateStore::in_memory().unwrap();
    let first = db
        .create_project("verification-owner", "source-a", "destination")
        .unwrap();
    let first_job = db
        .add_mailbox(&first.id, "source-a", "User@example.test")
        .unwrap();
    let second = db
        .create_project("verification-audit", "source-b", "destination")
        .unwrap();
    let second_job = db
        .add_mailbox(&second.id, "source-b", "user@example.test")
        .unwrap();
    for (job_id, mailbox) in [
        (&first_job, "User@example.test"),
        (&second_job, "user@example.test"),
    ] {
        db.connection
            .execute(
                "UPDATE mailbox_jobs SET config=?1 WHERE id=?2",
                params![
                    format!(
                        "destination_host = \"mail.customer.example\"\ndestination_user = \"{mailbox}\"\ndestination_tls = \"imaps\"\ndestination_port = \"993\""
                    ),
                    job_id
                ],
            )
            .unwrap();
    }
    db.begin_run(&first.id, &first_job, "run-verification-owner", "test")
        .unwrap();

    assert!(
        db.begin_verification_run(
            &second.id,
            &second_job,
            "run-conflicting-verification",
            "snapshot"
        )
        .is_err()
    );
    assert!(db.run("run-conflicting-verification").unwrap().is_none());
}

#[test]
fn active_process_rejects_wrong_mailbox_for_single_mailbox_run() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("same-project", "source", "destination")
        .unwrap();
    let first_job = db
        .add_mailbox(&project.id, "source-one", "destination-one")
        .unwrap();
    let second_job = db
        .add_mailbox(&project.id, "source-two", "destination-two")
        .unwrap();
    db.begin_run(&project.id, &first_job, "run-single", "test")
        .unwrap();

    let result = db.register_process(&ActiveProcess {
        run_id: "run-single".into(),
        job_id: second_job,
        pid: 4242,
        start_ticks: Some(7),
        process_group: Some(4242),
        session_id: Some(4242),
        executable: "test".into(),
    });
    assert!(result.is_err());
    assert!(db.active_processes().unwrap().is_empty());
}

#[test]
fn active_process_requires_a_mailbox_specific_child_run() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("batch-process", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source-user", "destination-user")
        .unwrap();
    let child_runs = db
        .begin_batch_run_with_children(
            &project.id,
            std::slice::from_ref(&job),
            "run-parent-process",
            "test",
            &[],
            "batch snapshot",
            &[],
        )
        .unwrap();

    assert!(
        db.register_process(&ActiveProcess {
            run_id: "run-parent-process".into(),
            job_id: job.clone(),
            pid: 4242,
            start_ticks: Some(7),
            process_group: Some(4242),
            session_id: Some(4242),
            executable: "test".into(),
        })
        .is_err()
    );
    db.claim_batch_mailbox_for_child(&project.id, &job, "run-parent-process", &child_runs[0])
        .unwrap();
    db.register_process(&ActiveProcess {
        run_id: child_runs[0].clone(),
        job_id: job,
        pid: 4243,
        start_ticks: Some(8),
        process_group: Some(4243),
        session_id: Some(4243),
        executable: "test".into(),
    })
    .unwrap();
}

#[test]
fn late_process_registration_after_terminal_run_is_rejected() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("late-process", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source-user", "destination-user")
        .unwrap();
    db.begin_run(&project.id, &job, "run-late-process", "test")
        .unwrap();
    db.finish_run(
        "run-late-process",
        "failed",
        "cancelled before process registration",
    )
    .unwrap();

    let result = db.register_process(&ActiveProcess {
        run_id: "run-late-process".into(),
        job_id: job,
        pid: 4242,
        start_ticks: Some(7),
        process_group: Some(4242),
        session_id: Some(4242),
        executable: "test".into(),
    });
    assert!(result.is_err());
    assert!(db.active_processes().unwrap().is_empty());
}

#[test]
fn terminal_batch_run_clears_process_identity_atomically() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-process-finish", "test")
        .unwrap();
    db.register_process(&ActiveProcess {
        run_id: "run-process-finish".into(),
        job_id: job,
        pid: 4242,
        start_ticks: Some(7),
        process_group: Some(4242),
        session_id: Some(4242),
        executable: "test".into(),
    })
    .unwrap();
    db.finish_run("run-process-finish", "failed", "test failure")
        .unwrap();
    assert!(db.active_processes().unwrap().is_empty());
    assert_eq!(
        db.run_status("run-process-finish").unwrap().as_deref(),
        Some("failed")
    );
    assert!(
        db.finish_run("run-process-finish", "failed", "duplicate")
            .is_err()
    );
}

#[test]
fn terminal_failure_code_is_queryable_and_backfilled_from_legacy_detail() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("failure-code", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source-user", "destination-user")
        .unwrap();
    db.begin_run(&project.id, &job, "run-failure-code", "imapsync")
        .unwrap();
    db.finish_run(
        "run-failure-code",
        "failed",
        "[class=transport] [failure_code=imap.timeout] connection timed out",
    )
    .unwrap();

    assert_eq!(
        db.latest_run(&job)
            .unwrap()
            .unwrap()
            .failure_code
            .as_deref(),
        Some("imap.timeout")
    );
    assert_eq!(
        db.recent_run_list(&project.id, 10).unwrap()[0]
            .failure_code
            .as_deref(),
        Some("imap.timeout")
    );
    assert_eq!(
        db.project_report_snapshot(&project.id)
            .unwrap()
            .unwrap()
            .runs[0]
            .run
            .failure_code
            .as_deref(),
        Some("imap.timeout")
    );

    let invalid_job = db
        .add_mailbox(&project.id, "invalid-source", "invalid-destination")
        .unwrap();
    db.begin_run(
        &project.id,
        &invalid_job,
        "run-invalid-failure-code",
        "imapsync",
    )
    .unwrap();
    db.finish_run(
        "run-invalid-failure-code",
        "failed",
        "[failure_code=Upper.Case] invalid legacy marker",
    )
    .unwrap();

    // Model a v39 ledger: terminal diagnostic markers existed, but the
    // structured column did not. Migration should preserve the stable code.
    db.connection
        .execute("ALTER TABLE runs DROP COLUMN failure_code", [])
        .unwrap();
    db.connection
        .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION - 1)
        .unwrap();
    db.migrate().unwrap();

    assert_eq!(
        db.latest_run(&job)
            .unwrap()
            .unwrap()
            .failure_code
            .as_deref(),
        Some("imap.timeout")
    );
    assert_eq!(
        db.latest_run(&invalid_job)
            .unwrap()
            .unwrap()
            .failure_code
            .as_deref(),
        None
    );
}

#[test]
fn terminal_run_and_mailbox_state_are_committed_together() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-atomic", "imapsync")
        .unwrap();
    db.set_mailbox_state(&job, "completed").unwrap();

    db.finish_run_for_mailbox(
        &project.id,
        &job,
        "run-atomic",
        "completed",
        "completed",
        "",
    )
    .unwrap();

    assert_eq!(
        db.mailbox_state(&job).unwrap().as_deref(),
        Some("completed")
    );
    assert_eq!(
        db.run_status("run-atomic").unwrap().as_deref(),
        Some("completed")
    );
    assert!(
        db.finish_run_for_mailbox(
            &project.id,
            &job,
            "run-atomic",
            "completed",
            "completed",
            "duplicate completion",
        )
        .is_err()
    );
}

#[test]
fn evidence_terminal_completion_allows_running_to_verified_atomically() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-evidence", "imapsync")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: Some(VerificationOutcome::ExactMetadataMatch),
        source_messages: 3,
        destination_messages: 3,
        source_bytes: 300,
        destination_bytes: 300,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 2,
        destination_folders: 2,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    db.register_process(&ActiveProcess {
        run_id: "run-evidence".into(),
        job_id: job.clone(),
        pid: 4242,
        start_ticks: Some(7),
        process_group: Some(4242),
        session_id: Some(4242),
        executable: "test".into(),
    })
    .unwrap();

    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "run-evidence",
        "completed",
        "verified",
        "",
        &evidence,
    )
    .unwrap();

    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("verified"));
    assert_eq!(
        db.run_status("run-evidence").unwrap().as_deref(),
        Some("completed")
    );
    assert_eq!(db.evidence(&job).unwrap(), Some(evidence));
    assert!(db.active_processes().unwrap().is_empty());
}

#[test]
fn preflight_evidence_and_plan_commit_atomically_without_certifying_mailbox() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("preflight-evidence", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    let run_id = "run-preflight-evidence";
    let digest = "abcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd";
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: Some(VerificationOutcome::ExactMetadataMatch),
        source_messages: 16,
        destination_messages: 16,
        source_bytes: 4153,
        destination_bytes: 4153,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 3,
        destination_folders: 3,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    db.begin_run(&project.id, &job, run_id, "imapsync").unwrap();

    assert!(
        db.finish_run_for_mailbox_with_evidence_and_mismatches_and_preflight_plan_and_checkpoint(
            &project.id,
            &job,
            run_id,
            "completed",
            "ready",
            "",
            &evidence,
            &[],
            None,
            None,
        )
        .is_err()
    );
    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("running"));

    db.finish_run_for_mailbox_with_evidence_and_mismatches_and_preflight_plan_and_checkpoint(
        &project.id,
        &job,
        run_id,
        "completed",
        "ready",
        "",
        &evidence,
        &[],
        Some(digest),
        None,
    )
    .unwrap();

    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("ready"));
    assert_eq!(db.run_status(run_id).unwrap().as_deref(), Some("completed"));
    assert_eq!(db.preflight_plan(&job).unwrap().as_deref(), Some(digest));
    let stored_evidence = db.evidence(&job).unwrap().unwrap();
    assert_eq!(
        stored_evidence.verification_outcome,
        Some(VerificationOutcome::Incomplete)
    );
    assert!(!stored_evidence.authoritative);
    assert_eq!(stored_evidence.source_messages, evidence.source_messages);
    assert!(!db.all_mailboxes_verified(&project.id).unwrap());
}

#[test]
fn evidence_difference_is_not_promoted_to_verified_or_complete() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("difference", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-difference", "imapsync")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 10,
        destination_messages: 9,
        source_bytes: 100,
        destination_bytes: 90,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 2,
        destination_folders: 2,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    assert!(
        db.finish_run_for_mailbox_with_evidence(
            &project.id,
            &job,
            "run-difference",
            "completed",
            "verified",
            "mismatching evidence",
            &evidence,
        )
        .is_err()
    );
    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("running"));
    assert_eq!(
        db.run_status("run-difference").unwrap().as_deref(),
        Some("running")
    );
    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "run-difference",
        "completed",
        "verification_difference",
        "aggregate totals differ",
        &evidence,
    )
    .unwrap();
    assert_eq!(
        db.mailbox_state(&job).unwrap().as_deref(),
        Some("verification_difference")
    );
    assert!(db.transition(&project.id, Phase::Complete).is_err());
}

#[test]
fn latest_evidence_resolves_to_its_own_run() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("test", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-evidence-one", "imapsync")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: Some(VerificationOutcome::ExactMetadataMatch),
        source_messages: 1,
        destination_messages: 1,
        source_bytes: 10,
        destination_bytes: 10,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "run-evidence-one",
        "completed",
        "verified",
        "",
        &evidence,
    )
    .unwrap();
    db.begin_run(&project.id, &job, "run-evidence-two", "imapsync")
        .unwrap();
    db.finish_run_for_mailbox(
        &project.id,
        &job,
        "run-evidence-two",
        "failed",
        "attention",
        "later failure",
    )
    .unwrap();

    let (run_id, latest) = db.latest_evidence_for_run(&job).unwrap().unwrap();
    assert_eq!(run_id, "run-evidence-one");
    assert_eq!(latest, evidence);
    assert_eq!(db.run(&run_id).unwrap().unwrap().status, "completed");
    let projected_run: String = db
        .connection
        .query_row(
            "SELECT run_id FROM evidence WHERE job_id=?1",
            [&job],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(projected_run, run_id);
    let report = db.project_report_snapshot(&project.id).unwrap().unwrap();
    assert_eq!(
        report.mailboxes[0].evidence.as_ref().unwrap().0,
        "run-evidence-one"
    );
}

#[test]
fn evidence_projection_migration_backfills_its_latest_history_run() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("projection-migration", "source", "dest")
        .unwrap();
    let job = db.add_mailbox(&project.id, "source", "dest").unwrap();
    db.begin_run(&project.id, &job, "projection-run", "imapsync")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::MetadataReconciliation,
        verification_outcome: Some(VerificationOutcome::ExactMetadataMatch),
        source_messages: 1,
        destination_messages: 1,
        source_bytes: 42,
        destination_bytes: 42,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: Some(FlagVerification {
            compared_messages: 1,
            mismatched_messages: 0,
            excepted_messages: 0,
        }),
    };
    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "projection-run",
        "completed",
        "verified",
        "",
        &evidence,
    )
    .unwrap();
    db.connection
        .execute("ALTER TABLE evidence DROP COLUMN run_id", [])
        .unwrap();
    db.connection
        .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION - 1)
        .unwrap();
    db.migrate().unwrap();
    let migrated_run: String = db
        .connection
        .query_row(
            "SELECT run_id FROM evidence WHERE job_id=?1",
            [&job],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(migrated_run, "projection-run");
}

#[test]
fn batch_project_creation_is_atomic() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    assert_eq!(jobs.len(), 2);
    assert_eq!(
        db.first_mailbox(&project.id).unwrap(),
        Some(jobs[0].clone())
    );
    assert_eq!(
        db.mailbox_state(&jobs[1]).unwrap().as_deref(),
        Some("queued")
    );
    assert_eq!(
        db.mailbox_identity(&jobs[0]).unwrap().unwrap(),
        ("one".into(), "one".into(), "queued".into())
    );
}

#[cfg(unix)]
#[test]
fn state_store_does_not_change_parent_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let directory = std::env::temp_dir().join(format!("mailswiftsync-db-{}", Uuid::new_v4()));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let mut permissions = std::fs::metadata(&directory).unwrap().permissions();
    permissions.set_mode(0o750);
    std::fs::set_permissions(&directory, permissions).unwrap();
    let _store = StateStore::open(&path).unwrap();
    assert_eq!(
        std::fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
        0o750
    );
    drop(_store);
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn state_store_rejects_a_symlinked_parent_directory() {
    use std::os::unix::fs::symlink;

    let suffix = Uuid::new_v4();
    let victim = std::env::temp_dir().join(format!("mailswiftsync-db-victim-{suffix}"));
    let link = std::env::temp_dir().join(format!("mailswiftsync-db-link-{suffix}"));
    std::fs::create_dir(&victim).unwrap();
    symlink(&victim, &link).unwrap();

    let error = StateStore::open(link.join("state.db"));

    assert!(error.is_err());
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(victim.read_dir().unwrap().next().is_none());
    std::fs::remove_file(link).unwrap();
    std::fs::remove_dir(victim).unwrap();
}

#[test]
fn schema_version_is_recorded_and_future_versions_are_rejected() {
    let db = StateStore::in_memory().unwrap();
    let version: i64 = db
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    let subject_columns: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('message_mismatches') WHERE name='subject'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(subject_columns, 0);
    drop(db);

    let directory = std::env::temp_dir().join(format!("mailswiftsync-schema-{}", Uuid::new_v4()));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let connection = Connection::open(&path).unwrap();
    connection
        .pragma_update(None, "user_version", 99_i64)
        .unwrap();
    drop(connection);
    assert!(StateStore::open(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_a_current_version_database_without_application_schema() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-schema-empty-{}", Uuid::new_v4()));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let connection = Connection::open(&path).unwrap();
    connection
        .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)
        .unwrap();
    drop(connection);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn snapshot_rejects_a_structurally_valid_non_ledger() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-snapshot-invalid-{}", Uuid::new_v4()));
    create_private_test_directory(&directory);
    let source = directory.join("source.db");
    let destination = directory.join("snapshot.db");
    let connection = Connection::open(&source).unwrap();
    connection
        .execute_batch("CREATE TABLE unrelated (id INTEGER PRIMARY KEY); PRAGMA user_version=12;")
        .unwrap();
    drop(connection);

    assert!(StateStore::snapshot_to(&source, &destination).is_err());
    assert!(!destination.exists());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn snapshot_refuses_a_ledger_with_inconsistent_derived_data() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-snapshot-invariants-{}",
        Uuid::new_v4()
    ));
    create_private_test_directory(&directory);
    let source = directory.join("source.db");
    let destination = directory.join("snapshot.db");
    let store = StateStore::open(&source).unwrap();
    let row = QueueInsert {
        source_mailbox: "user@example.test".into(),
        destination_mailbox: "user@example.test".into(),
        destination_identity: "user@example.test".into(),
        config: "destination_host = \"new.example\"\n".into(),
        batch_plan_config: None,
        row_overrides: None,
        facts: QueueRowFacts {
            label: "Row".into(),
            source_host: "old.example".into(),
            destination_host: "new.example".into(),
            search_key: "row user@example.test".into(),
            destructive: false,
            policy: "additive".into(),
        },
    };
    store
        .create_batch_queue("queue", "old.example", "new.example", &[row])
        .unwrap();
    // A search index out of step with the queue is structurally valid SQLite
    // but must not be installed as a restored ledger.
    store
        .connection
        .execute("DELETE FROM mailbox_queue_facts_search", [])
        .unwrap();
    drop(store);

    let error = StateStore::snapshot_to(&source, &destination).unwrap_err();
    assert!(
        error.to_string().contains("ledger invariants violated"),
        "{error}"
    );
    assert!(!destination.exists());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn snapshot_repairs_dirty_current_schema_before_copying() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-snapshot-repair-{}", Uuid::new_v4()));
    create_private_test_directory(&directory);
    let source = directory.join("source.db");
    let destination = directory.join("snapshot.db");
    let store = StateStore::open(&source).unwrap();
    let project = store
        .create_project("snapshot-repair", "source", "destination")
        .unwrap();
    let _job = store
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO events(project_id,kind,detail) VALUES(?1,'run_output','temporary output')",
            [&project.id],
        )
        .unwrap();
    drop(store);

    StateStore::snapshot_to(&source, &destination).unwrap();
    let snapshot = Connection::open(&destination).unwrap();
    let raw_output: i64 = snapshot
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind='run_output'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(raw_output, 0);
    // Windows does not allow removing a SQLite database while its connection
    // handle remains open, even after the last query has completed.
    drop(snapshot);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_current_schema_with_missing_column_or_index() {
    for missing in [
        "column",
        "index",
        "index-columns",
        "index-table",
        "index-predicate",
    ] {
        let directory =
            std::env::temp_dir().join(format!("mailswiftsync-schema-{missing}-{}", Uuid::new_v4()));
        let path = directory.join("state.db");
        create_private_test_directory(&directory);
        let store = StateStore::open(&path).unwrap();
        if missing == "column" {
            store
                    .connection
                    .execute("ALTER TABLE mailbox_jobs RENAME COLUMN attention_reason TO old_attention_reason", [])
                    .unwrap();
        } else if missing == "index" {
            store
                .connection
                .execute("DROP INDEX one_active_run_per_job", [])
                .unwrap();
        } else if missing == "index-columns" {
            store
                .connection
                .execute("DROP INDEX idx_active_processes_pid", [])
                .unwrap();
            store
                .connection
                .execute(
                    "CREATE INDEX idx_active_processes_pid ON active_processes(run_id)",
                    [],
                )
                .unwrap();
        } else if missing == "index-predicate" {
            store
                .connection
                .execute("DROP INDEX one_active_run_per_job", [])
                .unwrap();
            store
                .connection
                .execute(
                    "CREATE UNIQUE INDEX one_active_run_per_job ON runs(job_id) WHERE job_id IS NOT NULL AND status='failed'",
                    [],
                )
                .unwrap();
        } else {
            store
                .connection
                .execute("DROP INDEX idx_active_processes_pid", [])
                .unwrap();
            store
                .connection
                .execute(
                    "CREATE INDEX idx_active_processes_pid ON events(project_id)",
                    [],
                )
                .unwrap();
        }
        drop(store);
        assert!(StateStore::open_readonly(&path).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[test]
fn writable_open_backups_and_repairs_current_schema_with_wrong_run_index_predicate() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-index-repair-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    store
        .connection
        .execute("DROP INDEX one_active_run_per_job", [])
        .unwrap();
    store
        .connection
        .execute(
            "CREATE UNIQUE INDEX one_active_run_per_job ON runs(job_id) WHERE job_id IS NOT NULL AND status='failed'",
            [],
        )
        .unwrap();
    drop(store);

    let repaired = StateStore::open(&path).unwrap();
    let index_sql: String = repaired
        .connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='index' AND name='one_active_run_per_job'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(index_sql.contains("status IN ('queued','running')"));
    drop(repaired);
    assert!(StateStore::open_readonly(&path).is_ok());
    let migration_backups = std::fs::read_dir(&directory)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains(&format!("state.db.pre-migrate-v{CURRENT_SCHEMA_VERSION}."))
        })
        .count();
    assert_eq!(migration_backups, 1);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_current_schema_required_object_that_is_not_a_table() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-object-type-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    store
            .connection
            .execute_batch(
                "ALTER TABLE projects RENAME TO projects_table;
                 CREATE VIEW projects AS SELECT id,name,source_endpoint,destination_endpoint,phase,created_at FROM projects_table;",
            )
            .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_an_oversized_persisted_batch_profile() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-profile-budget-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    let project = store
        .create_project("profile-budget", "source", "destination")
        .unwrap();
    let job = store
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    store
        .connection
        .execute(
            "UPDATE mailbox_jobs SET config=?1 WHERE id=?2",
            params!["é".repeat(MAX_PERSISTED_PROFILE_BYTES / 2 + 1), job],
        )
        .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_a_project_queue_over_the_durable_mailbox_limit() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-mailbox-limit-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    store
        .create_project("mailbox-limit", "source", "destination")
        .unwrap();
    store
        .connection
        .execute_batch(
            "WITH RECURSIVE mailbox(n) AS (
                    VALUES(1)
                    UNION ALL SELECT n + 1 FROM mailbox WHERE n < 100001
                 )
                 INSERT INTO mailbox_jobs
                    (id,project_id,source_mailbox,destination_mailbox,destination_identity,state)
                 SELECT 'job-' || n, (SELECT id FROM projects LIMIT 1),
                        'source-' || n, 'destination-' || n,
                        'destination-' || n, 'queued'
                 FROM mailbox;",
        )
        .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_current_schema_with_missing_evidence_history_foreign_key() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-history-fk-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    store
            .connection
            .execute_batch(
                "DROP INDEX idx_evidence_history_job_captured;
                 ALTER TABLE evidence_history RENAME TO evidence_history_legacy;
                 CREATE TABLE evidence_history (id INTEGER PRIMARY KEY, job_id TEXT NOT NULL, run_id TEXT NOT NULL, verification_method TEXT NOT NULL DEFAULT 'aggregate_engine', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL CHECK(source_messages >= 0), destination_messages INTEGER NOT NULL CHECK(destination_messages >= 0), source_bytes INTEGER NOT NULL CHECK(source_bytes >= 0), destination_bytes INTEGER NOT NULL CHECK(destination_bytes >= 0), unmatched_messages INTEGER CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0), failed_messages INTEGER NOT NULL CHECK(failed_messages >= 0), source_folders INTEGER NOT NULL CHECK(source_folders >= 0), destination_folders INTEGER NOT NULL CHECK(destination_folders >= 0), authoritative INTEGER NOT NULL DEFAULT 0 CHECK(authoritative IN (0,1)), missing_messages INTEGER NOT NULL DEFAULT 0 CHECK(missing_messages >= 0), extra_messages INTEGER NOT NULL DEFAULT 0 CHECK(extra_messages >= 0), modified_messages INTEGER NOT NULL DEFAULT 0 CHECK(modified_messages >= 0), probable_messages INTEGER NOT NULL DEFAULT 0 CHECK(probable_messages >= 0), captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 INSERT INTO evidence_history SELECT id,job_id,run_id,verification_method,verification_outcome,source_messages,destination_messages,source_bytes,destination_bytes,unmatched_messages,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,probable_messages,captured_at FROM evidence_history_legacy;
                 DROP TABLE evidence_history_legacy;
                 CREATE INDEX idx_evidence_history_job_captured ON evidence_history(job_id, captured_at DESC);",
            )
            .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_orphaned_evidence_history_run_reference() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-history-run-orphan-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    let project = store
        .create_project("orphan-history-run", "source", "destination")
        .unwrap();
    let job = store
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    store
        .connection
        .execute_batch("PRAGMA foreign_keys=OFF;")
        .unwrap();
    store
            .connection
            .execute(
                "INSERT INTO evidence_history(job_id,run_id,source_messages,destination_messages,source_bytes,destination_bytes,failed_messages,source_folders,destination_folders) VALUES(?1,'missing-run',0,0,0,0,0,0,0)",
                params![job],
            )
            .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_evidence_rows_linked_to_another_mailbox_run() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-cross-mailbox-run-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    let (project, jobs) = store
        .create_project_with_mailboxes(
            "cross-mailbox-evidence",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    store
        .begin_run(&project.id, &jobs[0], "cross-run-one", "test")
        .unwrap();
    store
        .begin_run(&project.id, &jobs[1], "cross-run-two", "test")
        .unwrap();
    store
            .connection
            .execute(
                "INSERT INTO evidence_history(job_id,run_id,source_messages,destination_messages,source_bytes,destination_bytes,failed_messages,source_folders,destination_folders) VALUES(?1,'cross-run-two',0,0,0,0,0,0,0)",
                params![jobs[0]],
            )
            .unwrap();
    store
            .connection
            .execute(
                "INSERT INTO message_mismatches(id,job_id,run_id,mismatch_type) VALUES('cross-mismatch',?1,'cross-run-two','extra')",
                params![jobs[0]],
            )
            .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_cross_mailbox_process_and_acceptance_links() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-cross-runtime-link-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    let (project, jobs) = store
        .create_project_with_mailboxes(
            "cross-runtime-links",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    store
        .begin_run(&project.id, &jobs[0], "runtime-run-one", "test")
        .unwrap();
    store
        .begin_run(&project.id, &jobs[1], "runtime-run-two", "test")
        .unwrap();
    store
            .connection
            .execute(
                "INSERT INTO active_processes(run_id,job_id,pid,executable) VALUES('runtime-run-two',?1,1,'test')",
                params![jobs[0]],
            )
            .unwrap();
    store
            .connection
            .execute(
                "INSERT INTO verification_acceptances(job_id,run_id,operator,reason) VALUES(?1,'runtime-run-two','operator','reason')",
                params![jobs[0]],
            )
            .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_current_schema_with_weakened_foreign_key_action() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-schema-fk-action-{}", Uuid::new_v4()));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    store
            .connection
            .execute_batch(
                "DROP INDEX idx_evidence_history_job_captured;
                 ALTER TABLE evidence_history RENAME TO evidence_history_legacy;
                 CREATE TABLE evidence_history (id INTEGER PRIMARY KEY, job_id TEXT NOT NULL REFERENCES mailbox_jobs(id) ON DELETE CASCADE, run_id TEXT NOT NULL, verification_method TEXT NOT NULL DEFAULT 'aggregate_engine', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL CHECK(source_messages >= 0), destination_messages INTEGER NOT NULL CHECK(destination_messages >= 0), source_bytes INTEGER NOT NULL CHECK(source_bytes >= 0), destination_bytes INTEGER NOT NULL CHECK(destination_bytes >= 0), unmatched_messages INTEGER CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0), failed_messages INTEGER NOT NULL CHECK(failed_messages >= 0), source_folders INTEGER NOT NULL CHECK(source_folders >= 0), destination_folders INTEGER NOT NULL CHECK(destination_folders >= 0), authoritative INTEGER NOT NULL DEFAULT 0 CHECK(authoritative IN (0,1)), missing_messages INTEGER NOT NULL DEFAULT 0 CHECK(missing_messages >= 0), extra_messages INTEGER NOT NULL DEFAULT 0 CHECK(extra_messages >= 0), modified_messages INTEGER NOT NULL DEFAULT 0 CHECK(modified_messages >= 0), probable_messages INTEGER NOT NULL DEFAULT 0 CHECK(probable_messages >= 0), captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 INSERT INTO evidence_history SELECT id,job_id,run_id,verification_method,verification_outcome,source_messages,destination_messages,source_bytes,destination_bytes,unmatched_messages,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,probable_messages,captured_at FROM evidence_history_legacy;
                 DROP TABLE evidence_history_legacy;
                 CREATE INDEX idx_evidence_history_job_captured ON evidence_history(job_id, captured_at DESC);",
            )
            .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn writable_open_repairs_unconstrained_current_schema_with_backup() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-constraints-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    store
            .connection
            .execute_batch(
                "DROP INDEX idx_evidence_history_job_captured;
                 ALTER TABLE evidence RENAME TO evidence_legacy;
                 CREATE TABLE evidence (job_id TEXT PRIMARY KEY REFERENCES mailbox_jobs(id), verification_method TEXT NOT NULL DEFAULT 'aggregate_engine CHECK(source_messages >= 0) CHECK(destination_messages >= 0) CHECK(source_bytes >= 0) CHECK(destination_bytes >= 0) CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0) CHECK(failed_messages >= 0) CHECK(source_folders >= 0) CHECK(destination_folders >= 0) CHECK(authoritative IN (0,1)) CHECK(missing_messages >= 0) CHECK(extra_messages >= 0) CHECK(modified_messages >= 0) CHECK(probable_messages >= 0)', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL, destination_messages INTEGER NOT NULL, source_bytes INTEGER NOT NULL, destination_bytes INTEGER NOT NULL, unmatched_messages INTEGER, failed_messages INTEGER NOT NULL, source_folders INTEGER NOT NULL DEFAULT 0, destination_folders INTEGER NOT NULL DEFAULT 0, authoritative INTEGER NOT NULL DEFAULT 0, missing_messages INTEGER NOT NULL DEFAULT 0, extra_messages INTEGER NOT NULL DEFAULT 0, modified_messages INTEGER NOT NULL DEFAULT 0, probable_messages INTEGER NOT NULL DEFAULT 0, captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 INSERT INTO evidence SELECT job_id,verification_method,verification_outcome,source_messages,destination_messages,source_bytes,destination_bytes,unmatched_messages,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,probable_messages,captured_at FROM evidence_legacy;
                 DROP TABLE evidence_legacy;
                 ALTER TABLE evidence_history RENAME TO evidence_history_legacy;
                 CREATE TABLE evidence_history (id INTEGER PRIMARY KEY, job_id TEXT NOT NULL REFERENCES mailbox_jobs(id), run_id TEXT NOT NULL, verification_method TEXT NOT NULL DEFAULT 'aggregate_engine CHECK(source_messages >= 0) CHECK(destination_messages >= 0) CHECK(source_bytes >= 0) CHECK(destination_bytes >= 0) CHECK(unmatched_messages IS NULL OR unmatched_messages >= 0) CHECK(failed_messages >= 0) CHECK(source_folders >= 0) CHECK(destination_folders >= 0) CHECK(authoritative IN (0,1)) CHECK(missing_messages >= 0) CHECK(extra_messages >= 0) CHECK(modified_messages >= 0) CHECK(probable_messages >= 0)', verification_outcome TEXT NOT NULL DEFAULT 'incomplete', source_messages INTEGER NOT NULL, destination_messages INTEGER NOT NULL, source_bytes INTEGER NOT NULL, destination_bytes INTEGER NOT NULL, unmatched_messages INTEGER, failed_messages INTEGER NOT NULL, source_folders INTEGER NOT NULL, destination_folders INTEGER NOT NULL, authoritative INTEGER NOT NULL DEFAULT 0, missing_messages INTEGER NOT NULL DEFAULT 0, extra_messages INTEGER NOT NULL DEFAULT 0, modified_messages INTEGER NOT NULL DEFAULT 0, probable_messages INTEGER NOT NULL DEFAULT 0, captured_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
                 INSERT INTO evidence_history SELECT id,job_id,run_id,verification_method,verification_outcome,source_messages,destination_messages,source_bytes,destination_bytes,unmatched_messages,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,probable_messages,captured_at FROM evidence_history_legacy;
                 DROP TABLE evidence_history_legacy;",
            )
            .unwrap();
    drop(store);

    let repaired = StateStore::open(&path).unwrap();
    for table in ["evidence", "evidence_history"] {
        let sql: String = repaired
            .connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        assert!(sql.contains("CHECK(source_messages >= 0)"));
    }
    let backup_count = std::fs::read_dir(&directory)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains(&format!("state.db.pre-migrate-v{CURRENT_SCHEMA_VERSION}."))
        })
        .count();
    assert_eq!(backup_count, 1);
    drop(repaired);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_negative_unsigned_evidence_values() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-schema-negative-{}", Uuid::new_v4()));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    store
            .connection
            .execute(
                "INSERT INTO projects(id,name,source_endpoint,destination_endpoint,phase) VALUES('p','p','s','d','planning')",
                [],
            )
            .unwrap();
    store
            .connection
            .execute(
                "INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,destination_identity,state) VALUES('j','p','INBOX','INBOX','INBOX','queued')",
                [],
            )
            .unwrap();
    store
        .connection
        .execute_batch("PRAGMA ignore_check_constraints=ON;")
        .unwrap();
    store
            .connection
            .execute(
                "INSERT INTO evidence(job_id,source_messages,destination_messages,source_bytes,destination_bytes,failed_messages) VALUES('j',-1,0,0,0,0)",
                [],
            )
            .unwrap();
    assert!(store.evidence("j").is_err());
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_negative_values_in_every_unsigned_ledger_column() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-negative-columns-{}",
        Uuid::new_v4()
    ));
    create_private_test_directory(&directory);
    let path = directory.join("state.db");
    let store = StateStore::open(&path).unwrap();
    let project = store
        .create_project("negative-columns", "source", "destination")
        .unwrap();
    let job = store.add_mailbox(&project.id, "INBOX", "INBOX").unwrap();
    let run_id = "negative-columns-run";
    store.begin_run(&project.id, &job, run_id, "test").unwrap();
    store
        .connection
        .execute_batch("PRAGMA ignore_check_constraints=ON;")
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO evidence(job_id, verification_method, verification_outcome, source_messages, destination_messages, source_bytes, destination_bytes, unmatched_messages, failed_messages, source_folders, destination_folders, authoritative, missing_messages, extra_messages, modified_messages, probable_messages, rfc_message_id_matches, synthetic_identity_matches, run_id) VALUES(?1, 'metadata_reconciliation', 'incomplete', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, ?2)",
            rusqlite::params![job, run_id],
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO evidence_history(job_id, run_id, source_messages, destination_messages, source_bytes, destination_bytes, unmatched_messages, failed_messages, source_folders, destination_folders) VALUES(?1, ?2, 0, 0, 0, 0, 0, 0, 0, 0)",
            rusqlite::params![job, run_id],
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO evidence_flag_verification(job_id, run_id, compared_messages, mismatched_messages, excepted_messages) VALUES(?1, ?2, 0, 0, 0)",
            rusqlite::params![job, run_id],
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO message_mismatches(id, job_id, run_id, mismatch_type, source_uidvalidity, destination_uidvalidity, source_size_bytes, dest_size_bytes) VALUES('negative-columns-mismatch', ?1, ?2, 'missing', 0, 0, 0, 0)",
            rusqlite::params![job, run_id],
        )
        .unwrap();
    store
        .connection
        .execute(
            "INSERT INTO active_processes(run_id, job_id, pid, start_ticks, process_group, session_id) VALUES(?1, ?2, 1, 1, 1, 1)",
            rusqlite::params![run_id, job],
        )
        .unwrap();
    assert!(StateStore::open_readonly(&path).is_ok());

    const GUARDED_COLUMNS: &[(&str, &str)] = &[
        ("mailbox_jobs", "attempt"),
        ("evidence", "source_messages"),
        ("evidence", "destination_messages"),
        ("evidence", "source_bytes"),
        ("evidence", "destination_bytes"),
        ("evidence", "unmatched_messages"),
        ("evidence", "failed_messages"),
        ("evidence", "source_folders"),
        ("evidence", "destination_folders"),
        ("evidence", "missing_messages"),
        ("evidence", "extra_messages"),
        ("evidence", "modified_messages"),
        ("evidence", "probable_messages"),
        ("evidence", "rfc_message_id_matches"),
        ("evidence", "synthetic_identity_matches"),
        ("evidence_history", "source_messages"),
        ("evidence_history", "destination_messages"),
        ("evidence_history", "source_bytes"),
        ("evidence_history", "destination_bytes"),
        ("evidence_history", "unmatched_messages"),
        ("evidence_history", "failed_messages"),
        ("evidence_history", "source_folders"),
        ("evidence_history", "destination_folders"),
        ("evidence_history", "missing_messages"),
        ("evidence_history", "extra_messages"),
        ("evidence_history", "modified_messages"),
        ("evidence_history", "probable_messages"),
        ("evidence_history", "rfc_message_id_matches"),
        ("evidence_history", "synthetic_identity_matches"),
        ("evidence_flag_verification", "compared_messages"),
        ("evidence_flag_verification", "mismatched_messages"),
        ("evidence_flag_verification", "excepted_messages"),
        ("message_mismatches", "source_uidvalidity"),
        ("message_mismatches", "destination_uidvalidity"),
        ("message_mismatches", "source_size_bytes"),
        ("message_mismatches", "dest_size_bytes"),
        ("active_processes", "pid"),
        ("active_processes", "start_ticks"),
        ("active_processes", "process_group"),
        ("active_processes", "session_id"),
    ];
    for (table, column) in GUARDED_COLUMNS {
        let corrupt = format!("UPDATE {table} SET {column}=-1");
        store.connection.execute(&corrupt, []).unwrap();
        assert!(
            StateStore::open_readonly(&path).is_err(),
            "read-only open accepted a negative {table}.{column}"
        );
        let repair = format!("UPDATE {table} SET {column}=0");
        store.connection.execute(&repair, []).unwrap();
        assert!(
            StateStore::open_readonly(&path).is_ok(),
            "read-only open remained rejected after repairing {table}.{column}"
        );
    }

    drop(store);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn evidence_rejects_values_that_do_not_fit_sqlite_signed_integers() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("overflow", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-overflow", "imapsync")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: Some(VerificationOutcome::ExactMetadataMatch),
        source_messages: u64::MAX,
        destination_messages: 0,
        source_bytes: 0,
        destination_bytes: 0,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 0,
        destination_folders: 0,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    assert!(
        db.finish_run_for_mailbox_with_evidence(
            &project.id,
            &job,
            "run-overflow",
            "completed",
            "verified",
            "",
            &evidence,
        )
        .is_err()
    );
    assert_eq!(
        db.run_status("run-overflow").unwrap().as_deref(),
        Some("running")
    );
    assert!(db.evidence(&job).unwrap().is_none());
}

#[test]
fn readonly_rejects_unknown_persisted_enum_values() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-schema-enum-{}", Uuid::new_v4()));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    store
            .connection
            .execute(
                "INSERT INTO projects(id,name,source_endpoint,destination_endpoint,phase) VALUES('p','p','s','d','not-a-phase')",
                [],
            )
            .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_contradictory_exact_evidence() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-evidence-semantics-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    store
            .connection
            .execute(
                "INSERT INTO projects(id,name,source_endpoint,destination_endpoint,phase) VALUES('p','p','s','d','discovery')",
                [],
            )
            .unwrap();
    store
            .connection
            .execute(
                "INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,destination_identity,state) VALUES('j','p','INBOX','INBOX','INBOX','completed')",
                [],
            )
            .unwrap();
    store
            .connection
            .execute(
                "INSERT INTO evidence(job_id,verification_method,verification_outcome,source_messages,destination_messages,source_bytes,destination_bytes,unmatched_messages,failed_messages,source_folders,destination_folders,authoritative,missing_messages,extra_messages,modified_messages,probable_messages) VALUES('j','metadata_reconciliation','exact_metadata_match',2,1,20,10,0,0,1,1,0,0,0,0,0)",
                [],
            )
            .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn readonly_rejects_orphaned_foreign_key_rows() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-schema-orphan-{}", Uuid::new_v4()));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    store
        .connection
        .execute_batch("PRAGMA foreign_keys=OFF;")
        .unwrap();
    store
            .connection
            .execute(
                "INSERT INTO events(project_id,kind,detail) VALUES('missing-project','operator_error','orphan')",
                [],
            )
            .unwrap();
    drop(store);

    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn migration_removes_legacy_message_subject_column() {
    let db = StateStore::in_memory().unwrap();
    db.connection
        .execute("ALTER TABLE message_mismatches ADD COLUMN subject BLOB", [])
        .unwrap();
    db.connection
        .pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION - 1)
        .unwrap();

    db.migrate().unwrap();

    let subject_columns: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('message_mismatches') WHERE name='subject'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(subject_columns, 0);
}

#[test]
fn readonly_open_migrates_legacy_copy_without_rewriting_source() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-readonly-legacy-{}", Uuid::new_v4()));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE mailbox_jobs (
                    id TEXT PRIMARY KEY,
                    project_id TEXT NOT NULL,
                    source_mailbox TEXT NOT NULL,
                    destination_mailbox TEXT NOT NULL,
                    state TEXT NOT NULL,
                    attempt INTEGER NOT NULL DEFAULT 0,
                    checkpoint TEXT,
                    preflight_plan TEXT,
                    config TEXT
                );
                PRAGMA user_version=1;",
        )
        .unwrap();
    drop(connection);

    let snapshot = directory.join("legacy-snapshot.db");
    StateStore::snapshot_to(&path, &snapshot).unwrap();
    let snapshot_store = StateStore::open_readonly(&snapshot).unwrap();
    assert_eq!(
        snapshot_store
            .connection
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
            .unwrap(),
        CURRENT_SCHEMA_VERSION
    );
    drop(snapshot_store);

    let readonly = StateStore::open_readonly(&path).unwrap();
    let copied_version: i64 = readonly
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(copied_version, CURRENT_SCHEMA_VERSION);
    drop(readonly);

    let source = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let source_version: i64 = source
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(source_version, 1);
    let attention_reason_columns: i64 = source
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('mailbox_jobs') WHERE name='attention_reason'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attention_reason_columns, 0);
    drop(source);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn backup_is_consistent_private_and_non_overwriting() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("backup", "source", "destination")
        .unwrap();
    db.add_mailbox(&project.id, "source", "destination")
        .unwrap();
    let directory = std::env::temp_dir().join(format!("mailswiftsync-backup-{}", Uuid::new_v4()));
    create_private_test_directory(&directory);
    let destination = directory.join("state-backup.db");
    db.backup_to(&destination).unwrap();
    assert!(destination.is_file());
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(&destination)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(db.backup_to(&destination).is_err());
    let backup = StateStore::open(&destination).unwrap();
    assert_eq!(backup.latest_project().unwrap().unwrap().name, "backup");
    drop(backup);
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(unix)]
#[test]
fn database_copies_reject_symlinked_destinations() {
    use std::os::unix::fs::symlink;

    let db = StateStore::in_memory().unwrap();
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-copy-boundary-{}", Uuid::new_v4()));
    create_private_test_directory(&directory);
    let victim = directory.join("victim.db");
    std::fs::write(&victim, b"must remain untouched").unwrap();
    let backup_link = directory.join("backup.db");
    symlink(&victim, &backup_link).unwrap();

    assert!(db.backup_to(&backup_link).is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"must remain untouched");

    let source = directory.join("source.db");
    db.backup_to(&source).unwrap();
    let snapshot_link = directory.join("snapshot.db");
    symlink(&victim, &snapshot_link).unwrap();
    assert!(StateStore::snapshot_to(&source, &snapshot_link).is_err());
    assert_eq!(std::fs::read(&victim).unwrap(), b"must remain untouched");

    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn legacy_schema_migrates_destination_identity_column() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-schema-v1-{}", Uuid::new_v4()));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE mailbox_jobs (
                    id TEXT PRIMARY KEY,
                    project_id TEXT NOT NULL,
                    source_mailbox TEXT NOT NULL,
                    destination_mailbox TEXT NOT NULL,
                    state TEXT NOT NULL,
                    attempt INTEGER NOT NULL DEFAULT 0,
                    checkpoint TEXT,
                    preflight_plan TEXT,
                    config TEXT
                );
                PRAGMA user_version=1;",
        )
        .unwrap();
    drop(connection);

    let store = StateStore::open(&path).unwrap();
    let version: i64 = store
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    let migration_backups = std::fs::read_dir(&directory)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains("state.db.pre-migrate-v1.")
        })
        .count();
    assert_eq!(migration_backups, 1);
    let has_identity: bool = store
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('mailbox_jobs') WHERE name='destination_identity')",
                [],
                |row| row.get(0),
            )
            .unwrap();
    assert!(has_identity);
    drop(store);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn verification_difference_requires_durable_exception_acceptance() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("exceptions", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 10,
        destination_messages: 9,
        source_bytes: 100,
        destination_bytes: 90,
        unmatched_messages: Some(1),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    db.begin_run(&project.id, &job, "exception-run", "imapsync")
        .unwrap();
    db.finish_run_for_mailbox_with_evidence_and_checkpoint(
        &project.id,
        &job,
        "exception-run",
        "completed",
        "verification_difference",
        "destination-only message accepted later",
        &evidence,
        None,
    )
    .unwrap();
    db.transition(&project.id, Phase::Preflight).unwrap();
    db.transition(&project.id, Phase::Pilot).unwrap();
    db.transition(&project.id, Phase::Seed).unwrap();
    db.transition(&project.id, Phase::CatchUp).unwrap();
    db.transition(&project.id, Phase::FinalDelta).unwrap();
    db.transition(&project.id, Phase::Verification).unwrap();
    assert!(!db.all_mailboxes_verified(&project.id).unwrap());
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET state='verified_with_exceptions' WHERE id=?1",
            [&job],
        )
        .unwrap();
    assert!(!db.all_mailboxes_verified(&project.id).unwrap());
    assert_eq!(db.mailbox_state_counts(&project.id).unwrap().verified, 0);
    assert!(
        !db.batch_admission_states(&project.id, std::slice::from_ref(&job))
            .unwrap()[0]
            .verified_terminal
    );
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET state='verification_difference' WHERE id=?1",
            [&job],
        )
        .unwrap();
    let exact_recheck = MailboxEvidence {
        verification_method: VerificationMethod::MetadataReconciliation,
        verification_outcome: None,
        source_messages: 10,
        destination_messages: 10,
        source_bytes: 100,
        destination_bytes: 100,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: Some(FlagVerification {
            compared_messages: 10,
            mismatched_messages: 0,
            excepted_messages: 0,
        }),
    };
    let mut observed_folder = pass_folder(PassSide::Source, "INBOX", true);
    observed_folder.folder_digest = folder_digest(&project.id, "INBOX");
    observed_folder.source_revalidated_at = Some("2026-10-14T03:02:00.000Z".into());
    db.begin_verification_run(&project.id, &job, "exact-recheck", "snapshot")
        .unwrap();
    db.finish_verification_only_run(
        &project.id,
        &job,
        "exact-recheck",
        VerificationOnlyRun {
            evidence: &exact_recheck,
            mismatches: &[],
            folders: std::slice::from_ref(&observed_folder),
            detail: "reverification",
        },
    )
    .unwrap();
    let report = db.project_report_snapshot(&project.id).unwrap().unwrap();
    let recheck = report
        .runs
        .iter()
        .find(|run| run.run.id == "exact-recheck")
        .unwrap();
    assert_eq!(recheck.verification_folders, [observed_folder]);
    let (_, reverified) = db.latest_evidence_for_run(&job).unwrap().unwrap();
    assert!(!reverified.authoritative);
    assert!(
        db.accept_verification_difference(
            &project.id,
            &job,
            "operator@example",
            "must not accept exact recheck as the old difference",
        )
        .is_err()
    );
    db.begin_verification_run(&project.id, &job, "exception-recheck", "snapshot")
        .unwrap();
    db.finish_verification_only_run(
        &project.id,
        &job,
        "exception-recheck",
        VerificationOnlyRun {
            evidence: &evidence,
            mismatches: &[],
            folders: &[],
            detail: "reverification still found the recorded difference",
        },
    )
    .unwrap();
    assert!(
        db.accept_verification_difference(
            &project.id,
            &job,
            "operator\u{2028}forged-approval",
            "Approved in change CHG-123",
        )
        .is_err()
    );
    assert!(
        db.accept_verification_difference(
            &project.id,
            &job,
            "operator@example",
            "Approved in change CHG-123\u{2029}forged-event",
        )
        .is_err()
    );
    db.accept_verification_difference(
        &project.id,
        &job,
        "operator@example",
        "Approved in change CHG-123; destination account was active before cutover.",
    )
    .unwrap();
    assert_eq!(
        db.mailbox_state(&job).unwrap().as_deref(),
        Some("verified_with_exceptions")
    );
    let acceptance = db.latest_verification_acceptance(&job).unwrap().unwrap();
    assert_eq!(acceptance.run_id, "exception-recheck");
    assert_eq!(acceptance.operator, "operator@example");
    assert!(db.all_mailboxes_verified(&project.id).unwrap());
    assert_eq!(db.mailbox_state_counts(&project.id).unwrap().verified, 1);
    assert!(
        db.batch_admission_states(&project.id, std::slice::from_ref(&job))
            .unwrap()[0]
            .verified_terminal
    );
    assert_eq!(
        db.project(&project.id).unwrap().unwrap().phase,
        Phase::Complete
    );
    assert!(
        db.accept_verification_difference(
            &project.id,
            &job,
            "operator@example",
            "duplicate acceptance",
        )
        .is_err()
    );
}

#[test]
fn terminal_write_rejects_contradictory_exact_evidence() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("exact-write-boundary", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "exact-write-run", "imapsync")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::MetadataReconciliation,
        verification_outcome: Some(VerificationOutcome::ExactMetadataMatch),
        source_messages: 2,
        destination_messages: 1,
        source_bytes: 20,
        destination_bytes: 10,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    assert!(
        db.finish_run_for_mailbox_with_evidence_and_checkpoint(
            &project.id,
            &job,
            "exact-write-run",
            "completed",
            "verification_difference",
            "contradictory exact evidence",
            &evidence,
            None,
        )
        .is_err()
    );
    assert_eq!(
        db.run_status("exact-write-run").unwrap().as_deref(),
        Some("running")
    );
    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("running"));
}

#[test]
fn verification_only_history_rejects_contradictory_exact_evidence() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("reverify-invariant", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_verification_run(&project.id, &job, "reverify-invalid", "snapshot")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::MetadataReconciliation,
        verification_outcome: Some(VerificationOutcome::ExactMetadataMatch),
        source_messages: 2,
        destination_messages: 1,
        source_bytes: 20,
        destination_bytes: 10,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    assert!(
        db.finish_verification_only_run(
            &project.id,
            &job,
            "reverify-invalid",
            VerificationOnlyRun {
                evidence: &evidence,
                mismatches: &[],
                folders: &[],
                detail: "contradictory exact re-verification",
            },
        )
        .is_err()
    );
    assert_eq!(
        db.run_status("reverify-invalid").unwrap().as_deref(),
        Some("running")
    );
    assert!(db.latest_evidence_for_run(&job).unwrap().is_none());
}

#[test]
fn reverification_folder_observations_commit_atomically_with_evidence() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("reverify-folder-atomicity", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_verification_run(&project.id, &job, "reverify-atomic", "snapshot")
        .unwrap();
    let evidence = flag_evidence(VerificationOutcome::ExactMetadataMatch, None);
    let duplicate = pass_folder(PassSide::Source, "INBOX", true);

    assert!(
        db.finish_verification_only_run(
            &project.id,
            &job,
            "reverify-atomic",
            VerificationOnlyRun {
                evidence: &evidence,
                mismatches: &[],
                folders: &[duplicate.clone(), duplicate],
                detail: "reverification",
            },
        )
        .is_err()
    );
    assert_eq!(
        db.run_status("reverify-atomic").unwrap().as_deref(),
        Some("running")
    );
    assert!(db.latest_evidence_for_run(&job).unwrap().is_none());
    let stored: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM verification_run_folders WHERE run_id='reverify-atomic'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, 0);
}

#[test]
fn terminal_write_rejects_non_authoritative_exact_engine_evidence() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("non-authoritative-exact", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "non-authoritative-exact-run", "imapsync")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: Some(VerificationOutcome::ExactMetadataMatch),
        source_messages: 1,
        destination_messages: 1,
        source_bytes: 10,
        destination_bytes: 10,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    assert!(
        db.finish_run_for_mailbox_with_evidence_and_checkpoint(
            &project.id,
            &job,
            "non-authoritative-exact-run",
            "completed",
            "verification_difference",
            "non-authoritative exact engine evidence",
            &evidence,
            None,
        )
        .is_err()
    );
    assert_eq!(
        db.run_status("non-authoritative-exact-run")
            .unwrap()
            .as_deref(),
        Some("running")
    );
    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("running"));
}

#[test]
fn migration_clears_legacy_raw_preflight_plans() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("legacy-plan", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET preflight_plan=?1 WHERE id=?2",
            params!["--host1 source.example --password1 secret", job],
        )
        .unwrap();

    db.migrate().unwrap();

    assert_eq!(db.preflight_plan(&job).unwrap(), None);
}

#[test]
fn migration_repairs_duplicate_active_runs_before_recreating_constraints() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("legacy-active", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-newest", "test")
        .unwrap();
    db.connection
        .execute("DROP INDEX one_active_run_per_job", [])
        .unwrap();
    db.connection
        .execute("DROP INDEX one_running_run_per_job", [])
        .unwrap();
    db.connection
            .execute(
                "INSERT INTO runs(id,project_id,job_id,engine,phase_at_start,plan_snapshot,status,started_at) VALUES('run-older',?1,?2,'test','discovery','','running','2000-01-01 00:00:00')",
                params![project.id, job],
            )
            .unwrap();

    db.migrate().unwrap();

    let active: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM runs WHERE job_id=?1 AND status IN ('queued','running')",
            [&job],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(active, 1);
    assert_eq!(
        db.run_status("run-older").unwrap().as_deref(),
        Some("abandoned")
    );
    let repaired: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind='schema_repaired_duplicate_run'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(repaired, 1);
}

#[test]
fn batch_configuration_is_persisted_without_credentials() {
    let db = StateStore::in_memory().unwrap();
    let (_, jobs) = db
        .create_project_with_mailbox_configs(
            "batch",
            "source",
            "destination",
            &[("one".into(), "one".into(), "engine = \"imap\"".into())],
        )
        .unwrap();
    let restored = db
        .mailboxes(&db.latest_project().unwrap().unwrap().id)
        .unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].id, jobs[0]);
    assert_eq!(restored[0].config.as_deref(), Some("engine = \"imap\""));
}

#[test]
fn batch_classification_checks_configuration_completeness_without_loading_rows() {
    let db = StateStore::in_memory().unwrap();
    let single = db
        .create_project("single", "source", "destination")
        .unwrap();
    db.add_mailbox(&single.id, "source", "destination").unwrap();
    assert!(!db.project_has_complete_mailbox_configs(&single.id).unwrap());

    let (batch, jobs) = db
        .create_project_with_mailbox_configs(
            "batch",
            "source",
            "destination",
            &[("one".into(), "one".into(), "engine = \"imap\"".into())],
        )
        .unwrap();
    assert!(db.project_has_complete_mailbox_configs(&batch.id).unwrap());

    db.connection
        .execute(
            "UPDATE mailbox_jobs SET config=NULL WHERE id=?1",
            [&jobs[0]],
        )
        .unwrap();
    assert!(!db.project_has_complete_mailbox_configs(&batch.id).unwrap());
}

#[test]
fn automation_work_query_is_exact_without_materializing_rows() {
    let db = StateStore::in_memory().unwrap();
    let rows = (0..10_001)
        .map(|index| {
            (
                format!("source-{index}"),
                format!("destination-{index}"),
                "engine = \"imap\"".to_owned(),
            )
        })
        .collect::<Vec<_>>();
    let (project, jobs) = db
        .create_project_with_mailbox_configs("batch", "source", "destination", &rows)
        .unwrap();
    let last_job = jobs.last().unwrap();
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET state='verified' WHERE project_id=?1 AND id<>?2",
            rusqlite::params![&project.id, last_job],
        )
        .unwrap();
    assert!(
        db.project_has_automation_safe_batch_work(&project.id)
            .unwrap()
    );
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET state='verified' WHERE id=?1",
            [last_job],
        )
        .unwrap();
    assert!(
        !db.project_has_automation_safe_batch_work(&project.id)
            .unwrap()
    );
}

#[test]
fn supervisor_finds_older_actionable_projects_and_moves_on_after_completion() {
    let directory = crate::credentials::create_secret_directory().unwrap();
    let path = directory.join("supervisor.db");
    let db = StateStore::open(&path).unwrap();
    let (older, older_jobs) = db
        .create_project_with_mailbox_configs(
            "older actionable project",
            "source-a",
            "destination-a",
            &[("one".into(), "one".into(), "engine = \"imap\"".into())],
        )
        .unwrap();
    let (newer, newer_jobs) = db
        .create_project_with_mailbox_configs(
            "newer project",
            "source-b",
            "destination-b",
            &[("two".into(), "two".into(), "engine = \"imap\"".into())],
        )
        .unwrap();
    db.set_mailbox_state(&older_jobs[0], "queued").unwrap();
    db.set_mailbox_state(&newer_jobs[0], "queued").unwrap();

    assert_eq!(
        db.oldest_project_with_automation_safe_batch_work()
            .unwrap()
            .as_deref(),
        Some(older.id.as_str()),
        "a newer project must not hide older actionable work"
    );
    drop(db);

    // Selection is entirely ledger-derived, so a restart preserves the same
    // deterministic next project rather than reverting to latest_project().
    let db = StateStore::open(&path).unwrap();
    assert_eq!(
        db.oldest_project_with_automation_safe_batch_work()
            .unwrap()
            .as_deref(),
        Some(older.id.as_str()),
        "restart must not strand an older queue behind a newer idle project"
    );

    db.connection
        .execute(
            "UPDATE mailbox_jobs SET state='verified' WHERE id=?1",
            [&older_jobs[0]],
        )
        .unwrap();
    assert_eq!(
        db.oldest_project_with_automation_safe_batch_work()
            .unwrap()
            .as_deref(),
        Some(newer.id.as_str()),
        "once the older project is settled, the next eligible project is selected"
    );

    db.connection
        .execute(
            "UPDATE mailbox_jobs SET state='verified' WHERE id=?1",
            [&newer_jobs[0]],
        )
        .unwrap();
    assert_eq!(
        db.oldest_project_with_automation_safe_batch_work().unwrap(),
        None
    );
    drop(db);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn supervisor_candidate_scan_does_not_starve_projects_after_a_fixed_prefix() {
    const PROJECTS: usize = 257;
    let db = StateStore::in_memory().unwrap();
    let mut last_project = String::new();
    for index in 0..PROJECTS {
        let (project, jobs) = db
            .create_project_with_mailbox_configs(
                &format!("queued project {index:03}"),
                "source.example",
                "destination.example",
                &[(
                    "source-user".into(),
                    "destination-user".into(),
                    "engine = \"imap\"".into(),
                )],
            )
            .unwrap();
        db.set_mailbox_state(&jobs[0], "queued").unwrap();
        last_project = project.id;
    }

    let candidates = db.projects_with_automation_safe_batch_work().unwrap();
    assert_eq!(candidates.len(), PROJECTS);
    assert_eq!(candidates.last(), Some(&last_project));
}

#[test]
fn latest_run_summary_is_queryable_for_audit_reports() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("audit", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "run-audit", "test")
        .unwrap();
    db.finish_run("run-audit", "completed", "ok").unwrap();
    let run = db.latest_run(&job).unwrap().unwrap();
    assert_eq!(run.id, "run-audit");
    assert_eq!(run.status, "completed");
    assert!(run.finished_at.is_some());
}

#[test]
fn latest_completed_transfer_run_excludes_reverification_history() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("reverify-baseline", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "transfer", "imapsync")
        .unwrap();
    db.finish_run("transfer", "completed", "transfer complete")
        .unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "audit", "imap-verification")
        .unwrap();
    db.finish_run("audit", "completed", "audit complete")
        .unwrap();

    let baseline = db
        .latest_completed_transfer_run(&job, |_| true)
        .unwrap()
        .unwrap();
    assert_eq!(baseline.id, "transfer");
    assert_eq!(baseline.engine, "imapsync");
    assert_eq!(
        db.completed_transfer_run(&job, "transfer")
            .unwrap()
            .unwrap()
            .id,
        "transfer"
    );
    assert!(db.completed_transfer_run(&job, "audit").unwrap().is_none());
    assert!(
        db.completed_transfer_run("another-mailbox", "transfer")
            .unwrap()
            .is_none()
    );

    db.begin_verification_run_from_transfer(
        &project.id,
        &job,
        "audit-linked",
        &baseline.id,
        &baseline.plan_snapshot,
    )
    .unwrap();
    assert_eq!(
        db.run("audit-linked")
            .unwrap()
            .unwrap()
            .parent_run_id
            .as_deref(),
        Some("transfer")
    );
}

#[test]
fn verification_admission_rejects_an_active_conflicting_destination() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("verification-lock", "source", "destination")
        .unwrap();
    let active_job = db
        .add_mailbox(&project.id, "source-a", "Destination@example.test")
        .unwrap();
    let other_project = db
        .create_project("verification-lock-other", "source", "destination")
        .unwrap();
    let verification_job = db
        .add_mailbox(&other_project.id, "source-b", " destination@example.test ")
        .unwrap();
    db.begin_run(&project.id, &active_job, "active-transfer", "imapsync")
        .unwrap();

    assert!(
        db.begin_verification_run(
            &other_project.id,
            &verification_job,
            "blocked-verification",
            "snapshot",
        )
        .is_err()
    );
    assert_eq!(db.run_status("blocked-verification").unwrap(), None);
}

#[test]
fn verification_admission_rejects_another_active_verification_on_same_destination() {
    let db = StateStore::in_memory().unwrap();
    let first_project = db
        .create_project("verification-lock-first", "source-a", "destination")
        .unwrap();
    let first_job = db
        .add_mailbox(&first_project.id, "source-a", "User@example.test")
        .unwrap();
    let second_project = db
        .create_project("verification-lock-second", "source-b", "destination")
        .unwrap();
    let second_job = db
        .add_mailbox(&second_project.id, "source-b", "user@example.test")
        .unwrap();

    db.begin_verification_run(
        &first_project.id,
        &first_job,
        "active-verification",
        "snapshot",
    )
    .unwrap();

    assert!(
        db.begin_verification_run(
            &second_project.id,
            &second_job,
            "blocked-verification-same-destination",
            "snapshot",
        )
        .is_err()
    );
    assert_eq!(
        db.run_status("blocked-verification-same-destination")
            .unwrap(),
        None
    );
}

#[test]
fn project_report_snapshot_loads_related_rows_as_one_read_model() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("report-snapshot", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "run-report", "imapsync")
        .unwrap();
    db.record_engine_version("run-report", "imapsync 2.300")
        .unwrap();
    db.finish_run("run-report", "completed", "ok").unwrap();
    db.record_evidence(
        &job,
        &MailboxEvidence {
            verification_method: VerificationMethod::AggregateEngine,
            verification_outcome: None,
            source_messages: 10,
            destination_messages: 9,
            source_bytes: 100,
            destination_bytes: 90,
            unmatched_messages: Some(3),
            failed_messages: 0,
            source_folders: 1,
            destination_folders: 1,
            authoritative: false,
            missing_messages: 3,
            extra_messages: 2,
            modified_messages: 1,
            probable_messages: 0,
            rfc_message_id_matches: 0,
            synthetic_identity_matches: 0,
            flag_verification: None,
        },
    )
    .unwrap();

    let snapshot = db.project_report_snapshot(&project.id).unwrap().unwrap();
    assert_eq!(snapshot.mailboxes.len(), 1);
    assert_eq!(snapshot.runs.len(), 1);
    assert_eq!(
        snapshot.runs[0].engine_version.as_deref(),
        Some("imapsync 2.300")
    );
    assert_eq!(snapshot.mailboxes[0].job.id, job);
    let evidence = snapshot.mailboxes[0].evidence.as_ref().unwrap().1.clone();
    assert_eq!(evidence.missing_messages, 3);
    assert_eq!(evidence.extra_messages, 2);
    assert_eq!(evidence.modified_messages, 1);
}

#[test]
fn diagnostic_drop_accounting_survives_database_reopen_and_enters_report_snapshot() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-diagnostic-accounting-{}",
        uuid::Uuid::new_v4()
    ));
    create_private_test_directory(&directory);
    let path = directory.join("state.db");
    let (project_id, job_id) = {
        let db = StateStore::open(&path).unwrap();
        let project = db
            .create_project("accounting", "source", "destination")
            .unwrap();
        let job = db
            .add_mailbox(&project.id, "source", "destination")
            .unwrap();
        db.insert_run_for_test(&project.id, Some(&job), "run-accounting", "imapsync")
            .unwrap();
        db.record_events_for_runs_batch(&[("run-accounting", "diagnostic_lines_dropped", "3284")])
            .unwrap();
        db.record_transfer_attempt_started("run-accounting", 1, &test_pass_intent())
            .unwrap();
        db.record_transfer_attempt_finished(
            "run-accounting",
            1,
            "completed",
            &TransferPassCompletion::default(),
        )
        .unwrap();
        db.record_transfer_attempt_started("run-accounting", 2, &test_pass_intent())
            .unwrap();
        db.finish_run("run-accounting", "completed", "ok").unwrap();
        (project.id, job)
    };
    let db = StateStore::open(&path).unwrap();
    let snapshot = db.project_report_snapshot(&project_id).unwrap().unwrap();
    assert_eq!(snapshot.runs[0].run.id, "run-accounting");
    assert_eq!(snapshot.runs[0].diagnostic_lines_dropped, Some(3284));
    assert_eq!(snapshot.runs[0].transfer_attempt_count, Some(2));
    assert_eq!(snapshot.runs[0].unfinished_transfer_attempt_count, 1);
    assert_eq!(snapshot.mailboxes[0].job.id, job_id);
    drop(db);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn transfer_attempt_ledger_rejects_duplicates_and_unmatched_completions() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("attempts", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "run-attempts", "imapsync")
        .unwrap();

    assert!(
        db.record_transfer_attempt_finished(
            "run-attempts",
            1,
            "completed",
            &TransferPassCompletion::default()
        )
        .is_err()
    );
    assert!(
        db.record_transfer_attempt_started("run-attempts", 0, &test_pass_intent())
            .is_err()
    );
    db.record_transfer_attempt_started("run-attempts", 1, &test_pass_intent())
        .unwrap();
    assert!(
        db.record_transfer_attempt_started("run-attempts", 1, &test_pass_intent())
            .is_err()
    );
    assert!(
        db.record_transfer_attempt_finished(
            "run-attempts",
            1,
            "arbitrary output",
            &TransferPassCompletion::default()
        )
        .is_err()
    );
    db.record_transfer_attempt_finished(
        "run-attempts",
        1,
        "failed:capacity",
        &TransferPassCompletion::default(),
    )
    .unwrap();
    assert!(
        db.record_transfer_attempt_finished(
            "run-attempts",
            1,
            "completed",
            &TransferPassCompletion::default()
        )
        .is_err()
    );
}

#[test]
fn project_report_snapshot_rejects_unbounded_mailbox_exports() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("report-limit", "source", "destination")
        .unwrap();
    {
        let tx = db.connection.unchecked_transaction().unwrap();
        for index in 0..=100_000 {
            tx.execute(
                    "INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,destination_identity,state) VALUES(?1,?2,?3,?4,?5,'queued')",
                    rusqlite::params![
                        format!("job-{index}"),
                        project.id,
                        format!("source-{index}"),
                        format!("destination-{index}"),
                        format!("destination-{index}").to_ascii_lowercase(),
                    ],
                )
                .unwrap();
        }
        tx.commit().unwrap();
    }

    let error = db.project_report_snapshot(&project.id).unwrap_err();
    assert!(error.to_string().contains("report exports are limited"));
    let error = db.mailboxes(&project.id).unwrap_err();
    assert!(error.to_string().contains("mailbox queue exceeded"));
}

#[test]
fn paged_workspace_reads_keep_large_mailbox_projects_bounded() {
    const MAILBOX_COUNT: usize = 100_000;
    const PAGE_SIZE: u32 = 200;
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("large-workspace", "source", "destination")
        .unwrap();
    {
        let tx = db.connection.unchecked_transaction().unwrap();
        for index in 0..MAILBOX_COUNT {
            let mailbox = format!("user-{index}@source.example");
            let destination = format!("user-{index}@destination.example");
            tx.execute(
                    "INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,destination_identity,state) VALUES(?1,?2,?3,?4,?5,'queued')",
                    rusqlite::params![
                        format!("job-{index}"),
                        project.id,
                        mailbox,
                        destination,
                        destination.to_ascii_lowercase(),
                    ],
                )
                .unwrap();
        }
        tx.commit().unwrap();
    }

    let first_page = db.mailbox_page(&project.id, None, PAGE_SIZE).unwrap();
    let cursor_plan: String = db
        .connection
        .prepare("EXPLAIN QUERY PLAN SELECT id FROM mailbox_jobs WHERE project_id=?1 AND rowid>?2 ORDER BY rowid LIMIT ?3")
        .unwrap()
        .query_map(rusqlite::params![project.id, 0_i64, PAGE_SIZE], |row| row.get(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<String>>>()
        .unwrap()
        .join(" ");
    assert!(
        cursor_plan.contains("idx_mailbox_jobs_project_rowid"),
        "{cursor_plan}"
    );
    let next_page = db
        .mailbox_page(&project.id, first_page.last_rowid, PAGE_SIZE)
        .unwrap();
    assert_eq!(first_page.rows.len(), PAGE_SIZE as usize);
    assert_eq!(next_page.rows.len(), PAGE_SIZE as usize);
    assert_eq!(first_page.rows[0].source_mailbox, "user-0@source.example");
    assert_eq!(next_page.rows[0].source_mailbox, "user-200@source.example");
    assert!(first_page.last_rowid < next_page.first_rowid);

    let counts = db.mailbox_state_counts(&project.id).unwrap();
    assert_eq!(counts.total, MAILBOX_COUNT);
    assert_eq!(counts.ready, 0);
    assert_eq!(counts.running, 0);
    assert_eq!(counts.verified, 0);
    assert_eq!(counts.needs_review, 0);
}

#[test]
#[ignore = "run via scripts/benchmark-reload-scale.sh"]
fn workspace_reload_scale_benchmark() {
    const MAILBOX_COUNT: usize = 100_000;
    const PAGE_SIZE: u32 = 200;
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-reload-benchmark-{}", Uuid::new_v4()));
    create_private_test_directory(&directory);
    let database_path = directory.join("state.db");

    let seed_started = std::time::Instant::now();
    let project_id = {
        let db = StateStore::open(&database_path).unwrap();
        let project = db
            .create_project("reload-benchmark", "source", "destination")
            .unwrap();
        let tx = db.connection.unchecked_transaction().unwrap();
        for index in 0..MAILBOX_COUNT {
            let source = format!("user-{index}@source.example");
            let destination = format!("user-{index}@destination.example");
            tx.execute(
                "INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,destination_identity,state) VALUES(?1,?2,?3,?4,?5,'queued')",
                rusqlite::params![
                    format!("job-{index}"),
                    project.id,
                    source,
                    destination,
                    format!("user-{index}@destination.example"),
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        project.id
    };
    let seed_elapsed = std::time::Instant::now().duration_since(seed_started);

    let reload_started = std::time::Instant::now();
    let db = StateStore::open(&database_path).unwrap();
    let reload_elapsed = reload_started.elapsed();

    let read_started = std::time::Instant::now();
    let mut page = db.mailbox_page(&project_id, None, PAGE_SIZE).unwrap();
    let first_page_len = page.rows.len();
    let mut traversed = page.rows.len();
    while traversed + PAGE_SIZE as usize <= MAILBOX_COUNT {
        page = db
            .mailbox_page(&project_id, page.last_rowid, PAGE_SIZE)
            .unwrap();
        traversed += page.rows.len();
    }
    let status_page = db
        .mailbox_status_page(&project_id, None, PAGE_SIZE)
        .unwrap();
    let status_next = db
        .mailbox_status_page(&project_id, status_page.last_rowid, PAGE_SIZE)
        .unwrap();
    let verification_page = db.verification_rows(&project_id, None, PAGE_SIZE).unwrap();
    let verification_next = db
        .verification_rows(&project_id, verification_page.last_rowid, PAGE_SIZE)
        .unwrap();
    let counts = db.mailbox_state_counts(&project_id).unwrap();
    let read_elapsed = read_started.elapsed();

    assert_eq!(first_page_len, PAGE_SIZE as usize);
    assert_eq!(page.rows.len(), PAGE_SIZE as usize);
    assert_eq!(page.rows[0].source_mailbox, "user-99800@source.example");
    assert_eq!(status_page.rows.len(), PAGE_SIZE as usize);
    assert_eq!(
        status_next.rows[0].0.source_mailbox,
        "user-200@source.example"
    );
    assert_eq!(verification_page.rows.len(), PAGE_SIZE as usize);
    assert_eq!(
        verification_next.rows[0].job.source_mailbox,
        "user-200@source.example"
    );
    assert!(verification_page.last_rowid < verification_next.first_rowid);
    assert_eq!(counts.total, MAILBOX_COUNT);
    println!(
        "workspace reload benchmark: rows={MAILBOX_COUNT} seed_ms={} reopen_ms={} bounded_reads_ms={}",
        seed_elapsed.as_millis(),
        reload_elapsed.as_millis(),
        read_elapsed.as_millis()
    );

    drop(db);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn run_captures_project_phase_at_admission() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("phase-provenance", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.transition(&project.id, Phase::Preflight).unwrap();
    db.begin_run_with_snapshot(
        &project.id,
        &job,
        "run-phase-provenance",
        "imapsync",
        "snapshot",
    )
    .unwrap();

    let run = db.run("run-phase-provenance").unwrap().unwrap();
    assert_eq!(run.phase_at_start, "preflight");
}

#[test]
fn recent_run_list_omits_large_plan_snapshots() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("list", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run_with_snapshot(
        &project.id,
        &job,
        "run-list",
        "test",
        &"large snapshot".repeat(1024),
    )
    .unwrap();

    let list = db.recent_run_list(&project.id, 10).unwrap();

    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "run-list");
    assert_eq!(list[0].source_mailbox.as_deref(), Some("source"));
    assert_eq!(list[0].destination_mailbox.as_deref(), Some("destination"));
    assert_eq!(list[0].status, "running");
}

#[test]
fn begin_run_atomically_moves_mailbox_and_records_run() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("atomic", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.set_mailbox_state(&job, "ready").unwrap();
    db.begin_run(&project.id, &job, "run-atomic", "test")
        .unwrap();
    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("running"));
    assert_eq!(
        db.run_status("run-atomic").unwrap().as_deref(),
        Some("running")
    );
}

#[test]
fn run_plan_snapshot_is_persisted_at_start() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("snapshot", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run_with_snapshot(
        &project.id,
        &job,
        "run-snapshot",
        "imapsync fallback",
        "dry_run=false\nsource_host = \"source\"",
    )
    .unwrap();
    let run = db.run("run-snapshot").unwrap().unwrap();
    assert_eq!(run.plan_snapshot, "dry_run=false\nsource_host = \"source\"");
}

#[test]
fn begin_batch_run_leaves_children_queued_until_claimed() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-atomic",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    db.begin_batch_run(&project.id, &jobs, "run-batch-atomic", "test", &[])
        .unwrap();
    assert!(
        jobs.iter()
            .all(|job| db.mailbox_state(job).unwrap().as_deref() == Some("queued"))
    );
    assert_eq!(
        db.run_status("run-batch-atomic").unwrap().as_deref(),
        Some("running")
    );
    assert!(
        db.begin_batch_run(&project.id, &jobs, "run-batch-duplicate", "test", &[])
            .is_err()
    );
}

#[test]
fn batch_parent_cannot_finish_with_unresolved_children() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-parent-terminal",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    db.begin_batch_run(&project.id, &jobs, "run-batch-parent", "test", &[])
        .unwrap();

    assert!(
        db.finish_run("run-batch-parent", "completed", "premature completion")
            .is_err()
    );
    assert_eq!(
        db.run_status("run-batch-parent").unwrap().as_deref(),
        Some("running")
    );
    assert_eq!(
        db.mailbox_state(&jobs[0]).unwrap().as_deref(),
        Some("queued")
    );
    assert_eq!(
        db.mailbox_state(&jobs[1]).unwrap().as_deref(),
        Some("queued")
    );
}

#[test]
fn parent_run_rejects_unknown_terminal_status() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("run-status", "source", "destination")
        .unwrap();
    db.insert_run_for_test(&project.id, None, "run-status", "test")
        .unwrap();

    assert!(db.finish_run("run-status", "invented", "invalid").is_err());
    assert_eq!(
        db.run_status("run-status").unwrap().as_deref(),
        Some("running")
    );
}

#[test]
fn core_rejects_duplicate_destination_mailboxes() {
    let db = StateStore::in_memory().unwrap();
    assert!(
        db.create_project_with_mailboxes(
            "duplicate-batch",
            "source",
            "destination",
            &[
                ("one".into(), "Target@Example.test".into()),
                ("two".into(), " target@example.test ".into())
            ],
        )
        .is_err()
    );

    let project = db
        .create_project("duplicate-single", "source", "destination")
        .unwrap();
    db.add_mailbox(&project.id, "one", "Target@Example.test")
        .unwrap();
    assert!(
        db.add_mailbox(&project.id, "two", " target@example.test ")
            .is_err()
    );
}

#[test]
fn configured_batch_destination_identity_includes_endpoint() {
    let db = StateStore::in_memory().unwrap();
    let config_a = r#"
destination_host = "mail-a.example.test"
destination_user = "target@example.test"
destination_tls = "imaps"
destination_port = "993"
"#;
    let config_b = r#"
destination_host = "mail-b.example.test"
destination_user = "target@example.test"
destination_tls = "imaps"
destination_port = "993"
"#;
    let (project, jobs) = db
        .create_project_with_mailbox_configs(
            "heterogeneous-destinations",
            "source",
            "batch",
            &[
                ("one".into(), "target@example.test".into(), config_a.into()),
                ("two".into(), "target@example.test".into(), config_b.into()),
            ],
        )
        .unwrap();

    // The same mailbox name on two distinct destination endpoints is safe
    // to schedule concurrently; the endpoint-qualified identity prevents
    // the core from applying the UI's more precise check inconsistently.
    db.begin_batch_run_with_children(
        &project.id,
        &jobs,
        "heterogeneous-destination-run",
        "imapsync",
        &[],
        "batch snapshot",
        &[],
    )
    .unwrap();

    let embedded_port_config = r#"
destination_host = "mail-c.example.test:143"
destination_user = "target@example.test"
destination_tls = "starttls"
destination_port = ""
"#;
    let explicit_port_config = r#"
destination_host = "mail-c.example.test"
destination_user = "target@example.test"
destination_tls = "starttls"
destination_port = "143"
"#;
    assert!(
        db.create_project_with_mailbox_configs(
            "equivalent-endpoint-forms",
            "source",
            "batch",
            &[
                ("three".into(), "one".into(), embedded_port_config.into()),
                ("four".into(), "two".into(), explicit_port_config.into()),
            ],
        )
        .is_err()
    );
}

#[test]
fn destination_identity_repair_recomputes_existing_rows_from_config() {
    let db = StateStore::in_memory().unwrap();
    let config = r#"
destination_host = "MAIL.example.test."
destination_user = "User@example.test"
destination_tls = "imaps"
destination_port = ""
"#;
    let (project, jobs) = db
        .create_project_with_mailbox_configs(
            "identity-repair",
            "source",
            "batch",
            &[("one".into(), "ignored-row-mailbox".into(), config.into())],
        )
        .unwrap();
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET destination_identity='stale-identity' WHERE id=?1",
            [&jobs[0]],
        )
        .unwrap();
    // Simulate a pre-v13 ledger. The v13 migration must recompute identity
    // policy v2 once before marking that invariant current.
    db.connection
        .pragma_update(
            None,
            "user_version",
            DESTINATION_IDENTITY_SCHEMA_VERSION - 1,
        )
        .unwrap();
    db.connection
        .execute("DROP INDEX idx_mailbox_jobs_project_rowid", [])
        .unwrap();
    db.migrate().unwrap();
    let identity: String = db
        .connection
        .query_row(
            "SELECT destination_identity FROM mailbox_jobs WHERE project_id=?1",
            [&project.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(identity, "endpoint:mail.example.test:993:User@example.test");
    let cursor_index: i64 = db
        .connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_mailbox_jobs_project_rowid')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cursor_index, 1);
}

#[test]
fn current_destination_identity_version_avoids_startup_config_reparse() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-identity-version-{}", Uuid::new_v4()));
    create_private_test_directory(&directory);
    let database_path = directory.join("state.db");
    let config = r#"
destination_host = "MAIL.example.test."
destination_user = "User@example.test"
destination_tls = "imaps"
destination_port = ""
"#;
    let (project_id, job_id) = {
        let db = StateStore::open(&database_path).unwrap();
        let (project, jobs) = db
            .create_project_with_mailbox_configs(
                "identity-version",
                "source",
                "batch",
                &[("one".into(), "ignored-row-mailbox".into(), config.into())],
            )
            .unwrap();
        db.connection
            .execute(
                "UPDATE mailbox_jobs SET destination_identity='deliberately-stale' WHERE id=?1",
                [&jobs[0]],
            )
            .unwrap();
        (project.id, jobs[0].clone())
    };
    let reopened = StateStore::open(&database_path).unwrap();
    let identity: String = reopened
        .connection
        .query_row(
            "SELECT destination_identity FROM mailbox_jobs WHERE project_id=?1 AND id=?2",
            rusqlite::params![project_id, job_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(identity, "deliberately-stale");
    drop(reopened);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn malformed_configured_endpoint_does_not_become_an_endpoint_identity() {
    let malformed_host = r#"
destination_host = "mail.example:0"
destination_user = "target@example.test"
destination_tls = "imaps"
destination_port = ""
"#;
    assert_eq!(
        normalized_destination_identity("Target@example.test", Some(malformed_host)),
        "mailbox:target@example.test"
    );

    let malformed_port = r#"
destination_host = "mail.example"
destination_user = "target@example.test"
destination_tls = "imaps"
destination_port = "000"
"#;
    assert_eq!(
        normalized_destination_identity("Target@example.test", Some(malformed_port)),
        "mailbox:target@example.test"
    );
}

#[test]
fn successful_parent_run_rejects_unsuccessful_child() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-child-failure",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    db.begin_batch_run(&project.id, &jobs, "run-parent-failure", "test", &[])
        .unwrap();
    let child = db
        .recent_runs(&project.id, 10)
        .unwrap()
        .into_iter()
        .find(|run| run.job_id.as_deref() == Some(jobs[0].as_str()))
        .unwrap();
    db.claim_batch_mailbox_for_child(&project.id, &jobs[0], "run-parent-failure", &child.id)
        .unwrap();
    db.finish_run_for_mailbox(
        &project.id,
        &jobs[0],
        &child.id,
        "failed",
        "failed",
        "synthetic child failure",
    )
    .unwrap();
    let second_child = db
        .recent_runs(&project.id, 10)
        .unwrap()
        .into_iter()
        .find(|run| run.job_id.as_deref() == Some(jobs[1].as_str()))
        .unwrap();
    db.claim_batch_mailbox_for_child(
        &project.id,
        &jobs[1],
        "run-parent-failure",
        &second_child.id,
    )
    .unwrap();
    db.finish_run_for_mailbox(
        &project.id,
        &jobs[1],
        &second_child.id,
        "completed",
        "completed",
        "synthetic child completion",
    )
    .unwrap();

    assert!(
        db.finish_run("run-parent-failure", "completed", "incorrect success")
            .is_err()
    );
    assert_eq!(
        db.run_status("run-parent-failure").unwrap().as_deref(),
        Some("running")
    );
}

#[test]
fn batch_claim_moves_only_the_claimed_mailbox_to_running() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-claim",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    db.begin_batch_run(&project.id, &jobs, "run-batch-claim", "test", &[])
        .unwrap();
    db.claim_batch_mailbox(&project.id, &jobs[0], "run-batch-claim")
        .unwrap();
    assert_eq!(
        db.mailbox_state(&jobs[0]).unwrap().as_deref(),
        Some("running")
    );
    assert_eq!(
        db.mailbox_state(&jobs[1]).unwrap().as_deref(),
        Some("queued")
    );
    db.claim_batch_mailbox(&project.id, &jobs[0], "run-batch-claim")
        .unwrap();
    assert_eq!(
        db.mailbox_state(&jobs[0]).unwrap().as_deref(),
        Some("running")
    );
}

#[test]
fn batch_children_persist_mailbox_specific_runs_and_snapshots() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-children",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    let child_runs = db
        .begin_batch_run_with_children(
            &project.id,
            &jobs,
            "run-parent",
            "batch",
            &[],
            "parent snapshot",
            &[
                BatchChildPlan {
                    engine: "imapsync".into(),
                    plan_snapshot: "snapshot one".into(),
                    engine_version: Some("imapsync 2.300".into()),
                },
                BatchChildPlan {
                    engine: "dovecot".into(),
                    plan_snapshot: "snapshot two".into(),
                    engine_version: None,
                },
            ],
        )
        .unwrap();
    assert_eq!(child_runs.len(), 2);
    let first = db.run(&child_runs[0]).unwrap().unwrap();
    let second = db.run(&child_runs[1]).unwrap().unwrap();
    assert_eq!(first.job_id.as_deref(), Some(jobs[0].as_str()));
    assert_eq!(first.status, "queued");
    assert_eq!(first.engine, "imapsync");
    assert_eq!(first.plan_snapshot, "snapshot one");
    assert_eq!(
        db.engine_version(&child_runs[0]).unwrap().as_deref(),
        Some("imapsync 2.300")
    );
    assert_eq!(second.job_id.as_deref(), Some(jobs[1].as_str()));
    assert_eq!(second.status, "queued");
    assert_eq!(second.engine, "dovecot");
    assert_eq!(second.plan_snapshot, "snapshot two");
    assert_eq!(db.engine_version(&child_runs[1]).unwrap(), None);
    db.claim_batch_mailbox_for_child(&project.id, &jobs[0], "run-parent", &child_runs[0])
        .unwrap();
    assert!(
        db.claim_batch_mailbox_for_child(&project.id, &jobs[0], "run-parent", &child_runs[0])
            .is_err()
    );
    db.register_process(&ActiveProcess {
        run_id: child_runs[0].clone(),
        job_id: jobs[0].clone(),
        pid: 4242,
        start_ticks: Some(1),
        process_group: Some(4242),
        session_id: Some(4242),
        executable: "test-engine".into(),
    })
    .unwrap();
    db.finish_run_for_mailbox(
        &project.id,
        &jobs[0],
        &child_runs[0],
        "completed",
        "completed",
        "child complete",
    )
    .unwrap();
    assert_eq!(
        db.run_status(&child_runs[0]).unwrap().as_deref(),
        Some("completed")
    );
    assert!(db.active_processes().unwrap().is_empty());
}

#[test]
fn transient_batch_failure_releases_child_for_a_fresh_claim() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-retry-claim",
            "source",
            "destination",
            &[("one".into(), "one".into())],
        )
        .unwrap();
    let child_runs = db
        .begin_batch_run_with_children(
            &project.id,
            &jobs,
            "run-retry-parent",
            "batch",
            &[],
            "snapshot",
            &[],
        )
        .unwrap();
    db.claim_batch_mailbox_for_child(&project.id, &jobs[0], "run-retry-parent", &child_runs[0])
        .unwrap();
    db.release_batch_mailbox_for_retry(&project.id, &jobs[0], "run-retry-parent", &child_runs[0])
        .unwrap();
    assert_eq!(
        db.mailbox_state(&jobs[0]).unwrap().as_deref(),
        Some("ready")
    );
    assert_eq!(
        db.run_status(&child_runs[0]).unwrap().as_deref(),
        Some("queued")
    );

    db.claim_batch_mailbox_for_child(&project.id, &jobs[0], "run-retry-parent", &child_runs[0])
        .unwrap();
    assert_eq!(
        db.mailbox_state(&jobs[0]).unwrap().as_deref(),
        Some("running")
    );
    assert_eq!(
        db.run_status(&child_runs[0]).unwrap().as_deref(),
        Some("running")
    );
}

#[test]
fn heartbeat_age_tracks_the_stalest_running_mailbox() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "heartbeat",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    assert_eq!(
        db.project_operation_metrics(&project.id)
            .unwrap()
            .oldest_running_heartbeat_age_seconds,
        0,
        "nothing is running"
    );
    let children = db
        .begin_batch_run_with_children(&project.id, &jobs, "heartbeat-batch", "batch", &[], "", &[])
        .unwrap();
    for (job, child) in jobs.iter().zip(&children) {
        db.claim_batch_mailbox_for_child(&project.id, job, "heartbeat-batch", child)
            .unwrap();
    }
    // The first mailbox was claimed ten minutes ago and has not reported
    // since; the second was just claimed.
    db.connection
        .execute(
            "UPDATE events SET created_at=datetime('now','-600 seconds') WHERE run_id=?1",
            [&children[0]],
        )
        .unwrap();
    let age = db
        .project_operation_metrics(&project.id)
        .unwrap()
        .oldest_running_heartbeat_age_seconds;
    assert!((600..660).contains(&age), "{age}");

    // A progress checkpoint is a heartbeat.
    db.record_events_for_runs_batch(&[(
        &children[0],
        "transfer_progress_checkpoint",
        "{\"attempt\":1,\"progress\":{\"messages_copied\":1}}",
    )])
    .unwrap();
    let age = db
        .project_operation_metrics(&project.id)
        .unwrap()
        .oldest_running_heartbeat_age_seconds;
    assert!(age < 60, "{age}");
}

#[test]
fn queued_run_age_tracks_oldest_child_and_clears_after_claims() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "queue-age",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    assert_eq!(
        db.project_operation_metrics(&project.id)
            .unwrap()
            .oldest_queued_run_age_seconds,
        0,
        "mailbox rows without admitted child runs are not durable queued work"
    );

    let children = db
        .begin_batch_run_with_children(
            &project.id,
            &jobs,
            "queue-age-parent",
            "batch",
            &[],
            "",
            &[],
        )
        .unwrap();
    db.connection
        .execute(
            "UPDATE runs SET started_at=datetime('now','-600 seconds') WHERE id=?1",
            [&children[0]],
        )
        .unwrap();
    db.connection
        .execute(
            "UPDATE runs SET started_at=datetime('now','-120 seconds') WHERE id=?1",
            [&children[1]],
        )
        .unwrap();
    let age = db
        .project_operation_metrics(&project.id)
        .unwrap()
        .oldest_queued_run_age_seconds;
    assert!((600..660).contains(&age), "{age}");

    db.claim_batch_mailbox_for_child(&project.id, &jobs[0], "queue-age-parent", &children[0])
        .unwrap();
    let age = db
        .project_operation_metrics(&project.id)
        .unwrap()
        .oldest_queued_run_age_seconds;
    assert!((120..180).contains(&age), "{age}");

    db.claim_batch_mailbox_for_child(&project.id, &jobs[1], "queue-age-parent", &children[1])
        .unwrap();
    assert_eq!(
        db.project_operation_metrics(&project.id)
            .unwrap()
            .oldest_queued_run_age_seconds,
        0
    );
}

#[test]
fn claim_refuses_an_already_running_child_and_changes_nothing() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-running-child",
            "source",
            "destination",
            &[("one".into(), "one".into())],
        )
        .unwrap();
    let child_runs = db
        .begin_batch_run_with_children(
            &project.id,
            &jobs,
            "run-running-child",
            "batch",
            &[],
            "snapshot",
            &[],
        )
        .unwrap();
    // A child left running by an earlier claim while its mailbox is
    // claimable again: the claim must refuse instead of committing a running
    // mailbox next to an untouched child.
    db.connection
        .execute(
            "UPDATE runs SET status='running' WHERE id=?1",
            [&child_runs[0]],
        )
        .unwrap();
    let attempt = |db: &StateStore| -> i64 {
        db.connection
            .query_row(
                "SELECT attempt FROM mailbox_jobs WHERE id=?1",
                [&jobs[0]],
                |row| row.get(0),
            )
            .unwrap()
    };
    let before = attempt(&db);
    let state = db.mailbox_state(&jobs[0]).unwrap();
    assert_ne!(state.as_deref(), Some("running"));
    let error = db
        .claim_batch_mailbox_for_child(&project.id, &jobs[0], "run-running-child", &child_runs[0])
        .unwrap_err();
    assert!(error.to_string().contains("already running"), "{error}");
    assert_eq!(db.mailbox_state(&jobs[0]).unwrap(), state);
    assert_eq!(attempt(&db), before);
    let claims: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE kind='mailbox_claimed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(claims, 0);
}

#[test]
fn batch_dry_completion_commits_preflight_digest_with_child_terminal_state() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-preflight-terminal",
            "source",
            "destination",
            &[("one".into(), "one".into())],
        )
        .unwrap();
    let child_runs = db
        .begin_batch_run_with_children(
            &project.id,
            &jobs,
            "run-preflight-parent",
            "batch validation",
            &[],
            "snapshot",
            &[],
        )
        .unwrap();
    db.claim_batch_mailbox_for_child(
        &project.id,
        &jobs[0],
        "run-preflight-parent",
        &child_runs[0],
    )
    .unwrap();
    let digest = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    db.finish_run_for_mailbox_with_preflight_plan_and_checkpoint(
        &project.id,
        &jobs[0],
        &child_runs[0],
        "completed",
        "ready",
        "dry preflight passed",
        Some(digest),
        None,
    )
    .unwrap();
    assert_eq!(
        db.preflight_plan(&jobs[0]).unwrap().as_deref(),
        Some(digest)
    );
    assert_eq!(
        db.mailbox_state(&jobs[0]).unwrap().as_deref(),
        Some("ready")
    );
    assert_eq!(
        db.run_status(&child_runs[0]).unwrap().as_deref(),
        Some("completed")
    );
}

#[test]
fn batch_start_rejects_duplicate_mailbox_ids_atomically() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "duplicate-selection",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();

    assert!(
        db.begin_batch_run_with_children(
            &project.id,
            &[jobs[0].clone(), jobs[0].clone()],
            "run-duplicate-selection",
            "batch",
            &[],
            "snapshot",
            &[],
        )
        .is_err()
    );
    assert_eq!(db.run_status("run-duplicate-selection").unwrap(), None);
    assert_eq!(
        db.mailbox_state(&jobs[0]).unwrap().as_deref(),
        Some("queued")
    );
}

#[test]
fn batch_start_rejects_duplicate_durable_destinations() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("legacy-duplicate-target", "source", "destination")
        .unwrap();
    let first = db
        .add_mailbox(&project.id, "one", "target@example.test")
        .unwrap();
    let second = Uuid::new_v4().to_string();
    db.connection
            .execute(
                "INSERT INTO mailbox_jobs(id,project_id,source_mailbox,destination_mailbox,state) VALUES(?1,?2,?3,?4,'queued')",
                params![second, project.id, "two", " Target@Example.Test "],
            )
            .unwrap();

    assert!(
        db.begin_batch_run_with_children(
            &project.id,
            &[first, second],
            "run-legacy-duplicate-target",
            "batch",
            &[],
            "snapshot",
            &[],
        )
        .is_err()
    );
    assert_eq!(db.run_status("run-legacy-duplicate-target").unwrap(), None);
}

#[test]
fn preflight_storage_rejects_non_digest_values() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("digest", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();

    assert!(
        db.set_preflight_plan(&job, "raw command arguments")
            .is_err()
    );
    assert!(db.preflight_plan(&job).unwrap().is_none());
    let digest = "abcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd";
    assert!(db.set_preflight_plan("missing-job", digest).is_err());
    db.set_preflight_plan(&job, digest).unwrap();
    assert_eq!(db.preflight_plan(&job).unwrap().as_deref(), Some(digest));
}

#[test]
fn changing_preflight_plan_invalidates_dovecot_checkpoint() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("checkpoint-plan", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source@example", "destination@example")
        .unwrap();
    let first_plan = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let second_plan = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    db.set_preflight_plan(&job, first_plan).unwrap();
    db.begin_run(&project.id, &job, "checkpoint-plan-run", "dovecot")
        .unwrap();
    db.finish_run_for_mailbox_with_checkpoint(
        &project.id,
        &job,
        "checkpoint-plan-run",
        "completed",
        "completed",
        "",
        Some("AQAAAHm4+Jk="),
    )
    .unwrap();

    db.set_preflight_plan(&job, first_plan).unwrap();
    assert!(db.mailbox_checkpoint(&job).unwrap().is_some());
    db.set_preflight_plan(&job, second_plan).unwrap();
    assert_eq!(db.mailbox_checkpoint(&job).unwrap(), None);
    assert_eq!(
        db.preflight_plan(&job).unwrap().as_deref(),
        Some(second_plan)
    );
}

#[test]
fn recovery_abandons_unclaimed_batch_children_without_marking_them_running() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-before-claim-crash",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    let child_runs = db
        .begin_batch_run_with_children(
            &project.id,
            &jobs,
            "run-parent-before-claim",
            "test",
            &[],
            "batch snapshot",
            &[],
        )
        .unwrap();

    assert_eq!(db.recover_abandoned_jobs().unwrap(), 0);
    assert_eq!(
        db.run_status("run-parent-before-claim").unwrap().as_deref(),
        Some("abandoned")
    );
    for (job, child_run) in jobs.iter().zip(child_runs) {
        assert_eq!(db.mailbox_state(job).unwrap().as_deref(), Some("queued"));
        assert_eq!(
            db.run_status(&child_run).unwrap().as_deref(),
            Some("abandoned")
        );
    }

    db.begin_batch_run(
        &project.id,
        &jobs,
        "run-retry-after-before-claim",
        "test",
        &[],
    )
    .unwrap();
}

#[test]
fn recovery_preserves_unverified_processes_until_explicit_review() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "preserve-unverified-process",
            "source",
            "destination",
            &[("one".into(), "one".into())],
        )
        .unwrap();
    let child_runs = db
        .begin_batch_run_with_children(
            &project.id,
            &jobs,
            "run-preserve-unverified-parent",
            "test",
            &[],
            "batch snapshot",
            &[],
        )
        .unwrap();
    db.claim_batch_mailbox_for_child(
        &project.id,
        &jobs[0],
        "run-preserve-unverified-parent",
        &child_runs[0],
    )
    .unwrap();
    let process = ActiveProcess {
        run_id: child_runs[0].clone(),
        job_id: jobs[0].clone(),
        pid: 4242,
        start_ticks: None,
        process_group: None,
        session_id: None,
        executable: "test".into(),
    };
    db.register_process(&process).unwrap();

    db.recover_abandoned_jobs_preserving(std::slice::from_ref(&process))
        .unwrap();
    assert_eq!(db.active_processes().unwrap(), vec![process]);
    assert_eq!(
        db.mailbox_attention_reason(&jobs[0]).unwrap(),
        Some(AttentionReason::ProcessIdentityUnverified)
    );

    db.clear_active_processes_after_review().unwrap();
    assert!(db.active_processes().unwrap().is_empty());
}

#[test]
fn attention_reason_is_durable_and_has_safe_operator_guidance() {
    assert_eq!(
        AttentionReason::parse("verification_difference"),
        Some(AttentionReason::VerificationDifference)
    );
    assert_eq!(AttentionReason::parse("future_reason"), None);
    assert!(
        AttentionReason::VerificationDifference
            .recommended_action()
            .contains("Review")
    );

    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("attention", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.set_mailbox_state_for_test(&job, "attention").unwrap();
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET attention_reason='future_reason' WHERE id=?1",
            [&job],
        )
        .unwrap();
    assert_eq!(
        db.mailbox_attention_reason(&job).unwrap(),
        Some(AttentionReason::Unknown)
    );
}

#[test]
fn structured_attention_reason_takes_precedence_over_human_detail() {
    assert_eq!(
        attention_reason_for(
            "failed",
            "[attention_reason=message_rejected] [class=message] destination refused APPEND",
        ),
        Some(AttentionReason::MessageRejected)
    );
    assert_eq!(
        attention_reason_for(
            "failed",
            "[attention_reason=not-a-real-reason] [class=transport] connection reset",
        ),
        Some(AttentionReason::TransportFailed)
    );
    assert_eq!(
        attention_reason_for(
            "attention",
            "[attention_reason=verification_incomplete] message-level verification incomplete: IMAP metadata fetch timed out",
        ),
        Some(AttentionReason::VerificationIncomplete)
    );
}

#[test]
fn project_attention_reasons_are_loaded_as_one_read_model() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("attention-map", "source", "destination")
        .unwrap();
    let first = db
        .add_mailbox(&project.id, "source-a", "destination-a")
        .unwrap();
    let second = db
        .add_mailbox(&project.id, "source-b", "destination-b")
        .unwrap();
    db.set_mailbox_state_for_test(&first, "attention").unwrap();
    db.set_mailbox_state_for_test(&second, "failed").unwrap();
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET attention_reason='authentication_failed' WHERE id=?1",
            [&first],
        )
        .unwrap();
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET attention_reason='capacity_limited' WHERE id=?1",
            [&second],
        )
        .unwrap();

    let reasons = db.mailbox_attention_reasons(&project.id).unwrap();
    assert_eq!(
        reasons.get(&first),
        Some(&AttentionReason::AuthenticationFailed)
    );
    assert_eq!(
        reasons.get(&second),
        Some(&AttentionReason::CapacityLimited)
    );
    assert_eq!(
        db.mailbox_attention_reason_counts(&project.id).unwrap(),
        std::collections::BTreeMap::from([
            ("authentication_failed".to_owned(), 1),
            ("capacity_limited".to_owned(), 1),
        ])
    );
    let authentication_page = db
        .verification_rows_for_attention_reason(
            &project.id,
            None,
            20,
            AttentionReason::AuthenticationFailed,
        )
        .unwrap();
    assert_eq!(authentication_page.rows.len(), 1);
    assert_eq!(authentication_page.rows[0].job.id, first);
    let capacity_page = db
        .verification_rows_for_attention_reason(
            &project.id,
            None,
            20,
            AttentionReason::CapacityLimited,
        )
        .unwrap();
    assert_eq!(capacity_page.rows.len(), 1);
    assert_eq!(capacity_page.rows[0].job.id, second);
}

#[test]
fn failed_and_cancelled_runs_retain_structured_attention_reasons() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("failure-reasons", "source", "destination")
        .unwrap();
    let auth_job = db
        .add_mailbox(&project.id, "auth-source", "auth-destination")
        .unwrap();
    db.begin_run(&project.id, &auth_job, "auth-run", "imapsync")
        .unwrap();
    db.finish_run_for_mailbox_with_checkpoint(
        &project.id,
        &auth_job,
        "auth-run",
        "failed",
        "failed",
        "IMAP authentication failed",
        None,
    )
    .unwrap();
    assert_eq!(
        db.mailbox_attention_reason(&auth_job).unwrap(),
        Some(AttentionReason::AuthenticationFailed)
    );

    let cancelled_job = db
        .add_mailbox(&project.id, "cancel-source", "cancel-destination")
        .unwrap();
    db.begin_run(&project.id, &cancelled_job, "cancel-run", "imapsync")
        .unwrap();
    db.finish_run_for_mailbox_with_checkpoint(
        &project.id,
        &cancelled_job,
        "cancel-run",
        "cancelled",
        "cancelled",
        "operator cancelled migration",
        None,
    )
    .unwrap();
    assert_eq!(
        db.mailbox_attention_reason(&cancelled_job).unwrap(),
        Some(AttentionReason::Interrupted)
    );
}

#[test]
fn recovery_abandons_queued_and_claimed_batch_children_distinctly() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-partial-claim-crash",
            "source",
            "destination",
            &[
                ("one".into(), "one".into()),
                ("two".into(), "two".into()),
                ("three".into(), "three".into()),
            ],
        )
        .unwrap();
    let child_runs = db
        .begin_batch_run_with_children(
            &project.id,
            &jobs,
            "run-parent-partial-claim",
            "test",
            &[],
            "batch snapshot",
            &[],
        )
        .unwrap();
    db.claim_batch_mailbox_for_child(
        &project.id,
        &jobs[0],
        "run-parent-partial-claim",
        &child_runs[0],
    )
    .unwrap();
    db.register_process(&ActiveProcess {
        run_id: child_runs[0].clone(),
        job_id: jobs[0].clone(),
        pid: 4242,
        start_ticks: Some(7),
        process_group: Some(4242),
        session_id: Some(4242),
        executable: "test".into(),
    })
    .unwrap();

    assert_eq!(db.recover_abandoned_jobs().unwrap(), 1);
    assert_eq!(
        db.mailbox_state(&jobs[0]).unwrap().as_deref(),
        Some("attention")
    );
    assert_eq!(
        db.mailbox_state(&jobs[1]).unwrap().as_deref(),
        Some("queued")
    );
    assert_eq!(
        db.mailbox_state(&jobs[2]).unwrap().as_deref(),
        Some("queued")
    );
    assert!(jobs.iter().all(|job| {
        db.latest_run(job)
            .unwrap()
            .is_some_and(|run| run.status == "abandoned")
    }));
    assert!(db.active_processes().unwrap().is_empty());

    db.begin_batch_run(
        &project.id,
        &jobs,
        "run-retry-after-partial-claim",
        "test",
        &[],
    )
    .unwrap();
}

#[test]
fn begin_batch_run_checks_all_live_plans_in_one_boundary() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "batch-plans",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    let plan_one = "1111111111111111111111111111111111111111111111111111111111111111";
    let plan_two = "2222222222222222222222222222222222222222222222222222222222222222";
    db.set_preflight_plan(&jobs[0], plan_one).unwrap();
    db.set_preflight_plan(&jobs[1], plan_two).unwrap();
    let result = db.begin_batch_run(
        &project.id,
        &jobs,
        "run-batch-plans",
        "test",
        &[
            plan_one.into(),
            "3333333333333333333333333333333333333333333333333333333333333333".into(),
        ],
    );
    assert!(result.is_err());
    assert!(
        jobs.iter()
            .all(|job| { db.mailbox_state(job).unwrap().as_deref() == Some("queued") })
    );
    assert!(db.run_status("run-batch-plans").unwrap().is_none());
}

#[test]
fn raw_output_events_are_not_committed_to_the_ledger() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("events", "source", "destination")
        .unwrap();
    let details: Vec<String> = vec!["first".into(), "second".into(), "third".into()];
    let batch = details
        .iter()
        .map(|detail| (project.id.as_str(), "run_output", detail.as_str()))
        .collect::<Vec<_>>();
    db.record_events_batch(&batch).unwrap();
    let count: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE project_id=?1 AND kind='run_output'",
            [&project.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);

    db.connection
        .execute(
            "INSERT INTO events(project_id,kind,detail) VALUES(?1,'run_output',?2)",
            params![
                project.id,
                "Subject: confidential customer migration fixture"
            ],
        )
        .unwrap();
    db.migrate().unwrap();
    let purged: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE project_id=?1 AND kind='run_output'",
            [&project.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(purged, 0);
}

#[test]
fn run_events_are_bound_to_their_durable_run() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("run-events", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source-user", "destination-user")
        .unwrap();
    db.begin_run(&project.id, &job, "run-events-1", "test")
        .unwrap();

    db.record_run_events_batch(
        "run-events-1",
        &[
            ("run_output", "transfer output"),
            ("verification_evidence", "aggregate"),
        ],
    )
    .unwrap();

    let rows: Vec<(String, String, String)> = db
        .connection
        .prepare("SELECT project_id, run_id, detail FROM events WHERE run_id=?1 ORDER BY id")
        .unwrap()
        .query_map(["run-events-1"], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();

    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().all(|(project_id, run_id, _)| {
            project_id == &project.id && run_id == "run-events-1"
        })
    );
    assert!(rows.iter().any(|(_, _, detail)| detail == "aggregate"));
    db.finish_run_for_mailbox(
        &project.id,
        &job,
        "run-events-1",
        "failed",
        "failed",
        "terminal failure",
    )
    .unwrap();
    assert!(
        db.record_run_events_batch("run-events-1", &[("run_output", "late output")])
            .is_err()
    );
}

#[test]
fn multi_run_events_keep_child_diagnostic_ownership() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("multi-run-events", "source", "destination")
        .unwrap();
    let first = db
        .add_mailbox(&project.id, "source-one", "destination-one")
        .unwrap();
    let second = db
        .add_mailbox(&project.id, "source-two", "destination-two")
        .unwrap();
    db.begin_run(&project.id, &first, "child-run-one", "test")
        .unwrap();
    db.begin_run(&project.id, &second, "child-run-two", "test")
        .unwrap();

    db.record_events_for_runs_batch(&[
        ("child-run-one", "run_output", "one output"),
        ("child-run-two", "run_output", "two output"),
    ])
    .unwrap();

    let first_count: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE detail='one output'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let second_count: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE detail='two output'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(first_count, 0);
    assert_eq!(second_count, 0);
}

#[test]
fn multi_run_event_batch_rolls_back_when_one_run_is_not_active() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("atomic-run-events", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "active-run", "test")
        .unwrap();

    let result = db.record_events_for_runs_batch(&[
        ("active-run", "run_output", "must roll back"),
        ("missing-run", "run_output", "must never persist"),
    ]);
    assert!(result.is_err());
    let count: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE run_id='active-run' AND kind='run_output'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn retry_buffered_output_can_commit_after_child_is_released() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "retry-output",
            "source",
            "destination",
            &[("one".into(), "one".into())],
        )
        .unwrap();
    let child_runs = db
        .begin_batch_run_with_children(
            &project.id,
            &jobs,
            "retry-output-parent",
            "batch",
            &[],
            "snapshot",
            &[],
        )
        .unwrap();
    db.claim_batch_mailbox_for_child(&project.id, &jobs[0], "retry-output-parent", &child_runs[0])
        .unwrap();
    db.release_batch_mailbox_for_retry(
        &project.id,
        &jobs[0],
        "retry-output-parent",
        &child_runs[0],
    )
    .unwrap();

    db.record_events_for_runs_batch(&[(&child_runs[0], "run_output", "retry detail")])
        .unwrap();
    let stored: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE detail='retry detail'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, 0);
}

#[test]
fn durable_diagnostic_event_detail_is_bounded() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("detail-limit", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source-user", "destination-user")
        .unwrap();
    let run_id = "run-detail-limit";
    db.begin_run(&project.id, &job, run_id, "imapsync").unwrap();
    let oversized = "é".repeat(MAX_DURABLE_EVENT_DETAIL_BYTES * 2);

    db.record_run_events_batch(run_id, &[("run_output", oversized.as_str())])
        .unwrap();

    let stored_count: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM events WHERE run_id=?1 AND kind='run_output'",
            [run_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_count, 0);

    db.record_run_events_batch(run_id, &[("verification_pending", oversized.as_str())])
        .unwrap();
    let stored_error: String = db
        .connection
        .query_row(
            "SELECT detail FROM events WHERE run_id=?1 AND kind='verification_pending'",
            [run_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(stored_error.len() <= MAX_DURABLE_EVENT_DETAIL_BYTES);
    assert!(stored_error.ends_with(DURABLE_EVENT_TRUNCATION_SUFFIX));

    db.record_event(&project.id, "operator_error", oversized.as_str())
        .unwrap();
    let stored_direct: String = db
        .connection
        .query_row(
            "SELECT detail FROM events WHERE project_id=?1 AND kind='operator_error'",
            [&project.id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(stored_direct.len() <= MAX_DURABLE_EVENT_DETAIL_BYTES);
    assert!(stored_direct.ends_with(DURABLE_EVENT_TRUNCATION_SUFFIX));

    db.finish_run(run_id, "failed", oversized.as_str()).unwrap();
    let stored_run_detail: String = db
        .connection
        .query_row("SELECT detail FROM runs WHERE id=?1", [run_id], |row| {
            row.get(0)
        })
        .unwrap();
    assert!(stored_run_detail.len() <= MAX_DURABLE_EVENT_DETAIL_BYTES);
    assert!(stored_run_detail.ends_with(DURABLE_EVENT_TRUNCATION_SUFFIX));
    let stored_finished_detail: String = db
        .connection
        .query_row(
            "SELECT detail FROM events WHERE run_id=?1 AND kind='run_finished'",
            [run_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(stored_finished_detail.len() <= MAX_DURABLE_EVENT_DETAIL_BYTES);
    assert!(stored_finished_detail.ends_with(DURABLE_EVENT_TRUNCATION_SUFFIX));
}

#[test]
fn evidence_rejects_orphaned_run_ids() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("audit", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 1,
        destination_messages: 1,
        source_bytes: 1,
        destination_bytes: 1,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    assert!(
        db.record_evidence_for_run(&job, "missing", &evidence)
            .is_err()
    );
}

#[test]
fn evidence_rejects_a_run_for_a_different_mailbox() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "evidence-ownership",
            "source",
            "destination",
            &[("one".into(), "one".into()), ("two".into(), "two".into())],
        )
        .unwrap();
    db.begin_run(&project.id, &jobs[0], "evidence-run-one", "test")
        .unwrap();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: 1,
        destination_messages: 1,
        source_bytes: 1,
        destination_bytes: 1,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };

    assert!(
        db.record_evidence_for_run(&jobs[1], "evidence-run-one", &evidence)
            .is_err()
    );
    assert!(db.evidence(&jobs[1]).unwrap().is_none());
}

#[test]
fn recent_projects_returns_compact_rows_for_workspace_selection() {
    let db = StateStore::in_memory().unwrap();
    let first = db
        .create_project("First customer", "source-a", "destination-a")
        .unwrap();
    let second = db
        .create_project("Second customer", "source-b", "destination-b")
        .unwrap();

    let projects = db.recent_projects(1).unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0].id, second.id);
    assert_eq!(projects[0].name, "Second customer");
    assert_eq!(projects[0].phase, Phase::Discovery);
    assert_ne!(projects[0].id, first.id);

    let all_projects = db.recent_projects(usize::MAX).unwrap();
    assert_eq!(all_projects.len(), 2);
}

#[test]
fn read_model_revision_advances_after_durable_events() {
    let db = StateStore::in_memory().unwrap();
    let before = db.read_model_revision().unwrap();
    db.create_project("Revision test", "source", "destination")
        .unwrap();
    let after = db.read_model_revision().unwrap();
    assert!(after > before);
}

#[test]
fn project_read_model_revision_ignores_unrelated_projects() {
    let db = StateStore::in_memory().unwrap();
    let first = db
        .create_project("First revision test", "source", "destination")
        .unwrap();
    let first_revision = db.project_read_model_revision(&first.id).unwrap();
    db.create_project("Second revision test", "source", "destination")
        .unwrap();
    assert_eq!(
        db.project_read_model_revision(&first.id).unwrap(),
        first_revision
    );
}

fn test_pass_intent() -> TransferPassIntent {
    TransferPassIntent {
        mailbox_digest: sha256_hex(b"mailbox"),
        pass_kind: "imapsync_sync".into(),
        engine: "imapsync".into(),
        executable_identity: "sha256:test".into(),
        command: vec!["imapsync".into(), "--user1".into(), "alice".into()],
        folder_scope: "all_selectable_folders;mapping=identity".into(),
        source_range: "full_mailbox".into(),
    }
}

fn pass_folder(side: PassSide, name: &str, complete: bool) -> TransferPassFolder {
    TransferPassFolder {
        side,
        folder_digest: folder_digest("project", name),
        uidvalidity: 7,
        uidnext: 120,
        exists: 100,
        verified_through_uid: 119,
        staged_messages: 100,
        complete,
        scan_started_at: Some("2026-10-14T03:00:00.000Z".into()),
        scan_completed_at: complete.then(|| "2026-10-14T03:01:00.000Z".into()),
        source_revalidated_at: None,
        destination_revalidated_at: None,
    }
}

#[test]
fn transfer_pass_provenance_records_intent_completion_and_verification() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("passes", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "run-1", "imapsync")
        .unwrap();

    let intent = test_pass_intent();
    db.record_transfer_attempt_started("run-1", 1, &intent)
        .unwrap();
    db.record_transfer_attempt_finished(
        "run-1",
        1,
        "failed:transport",
        &TransferPassCompletion::default(),
    )
    .unwrap();
    // A failed attempt has no transfer to verify.
    assert!(
        db.record_transfer_pass_verified(
            "run-1",
            1,
            "metadata_reconciliation",
            "exact_metadata_match",
            &[]
        )
        .is_err()
    );
    db.record_transfer_attempt_started("run-1", 2, &intent)
        .unwrap();
    let counters = EngineCompletionCounters {
        source_folders: 2,
        destination_folders: 2,
        source_messages: 100,
        destination_messages: 100,
        source_bytes: 4096,
        destination_bytes: 4096,
        unmatched_messages: Some(0),
    };
    let state_digest = sha256_hex(b"state");
    db.record_transfer_attempt_finished(
        "run-1",
        2,
        "delta_required",
        &TransferPassCompletion {
            engine_counters: Some(counters.clone()),
            emitted_state_sha256: Some(state_digest.clone()),
        },
    )
    .unwrap();
    let folders = [
        pass_folder(PassSide::Source, "INBOX", true),
        pass_folder(PassSide::Destination, "INBOX", false),
    ];
    db.record_transfer_pass_verified(
        "run-1",
        2,
        "metadata_reconciliation",
        "incomplete",
        &folders,
    )
    .unwrap();
    // Verification attaches once.
    assert!(
        db.record_transfer_pass_verified("run-1", 2, "metadata_reconciliation", "incomplete", &[])
            .is_err()
    );

    let passes = db.transfer_passes("run-1").unwrap();
    assert_eq!(passes.len(), 2);
    // Retries inside one run are attempts of the same pass.
    assert_eq!((passes[0].pass_sequence, passes[1].pass_sequence), (1, 1));
    assert_eq!(passes[0].outcome.as_deref(), Some("failed:transport"));
    assert_eq!(passes[0].delta_required, Some(false));
    let verified = &passes[1];
    assert_eq!(verified.command, intent.command);
    assert_eq!(verified.command_sha256.len(), 64);
    assert_eq!(verified.source_range, "full_mailbox");
    assert_eq!(verified.delta_required, Some(true));
    assert_eq!(verified.engine_counters.as_ref(), Some(&counters));
    assert_eq!(
        verified.emitted_state_sha256.as_deref(),
        Some(state_digest.as_str())
    );
    assert_eq!(verified.verification_outcome.as_deref(), Some("incomplete"));
    assert!(verified.verified_at.is_some());
    assert_eq!(verified.folders.len(), 2);
    assert_eq!(verified.folders[0].side, PassSide::Source);
    assert!(!verified.folders[1].complete);
    assert!(verified.folders[0].scan_started_at.is_some());
    assert!(verified.folders[0].scan_completed_at.is_some());
    assert!(verified.folders[1].scan_started_at.is_some());
    assert_eq!(verified.folders[1].scan_completed_at, None);
    assert_eq!(
        verified.folders[0].folder_digest, verified.folders[1].folder_digest,
        "equal names on both sides share a digest"
    );

    // A later run of the same mailbox is the next pass.
    db.finish_run("run-1", "completed", "ok").unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "run-2", "imapsync")
        .unwrap();
    db.record_transfer_attempt_started("run-2", 1, &intent)
        .unwrap();
    assert_eq!(db.transfer_passes("run-2").unwrap()[0].pass_sequence, 2);

    let snapshot = db.project_report_snapshot(&project.id).unwrap().unwrap();
    let run_1 = snapshot
        .runs
        .iter()
        .find(|run| run.run.id == "run-1")
        .unwrap();
    assert_eq!(run_1.transfer_passes.len(), 2);

    // Only the newest checkpoint of each attempt is reported; attempt 1
    // must not pick up attempt 10's checkpoint.
    for (attempt, copied) in [(1, 5), (1, 7), (2, 3), (10, 99)] {
        db.connection
            .execute(
                "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,'run-1','transfer_progress_checkpoint',?2)",
                rusqlite::params![
                    project.id,
                    format!(
                        "{{\"attempt\":{attempt},\"progress\":{{\"messages_copied\":{copied},\"bytes_copied\":1}}}}"
                    )
                ],
            )
            .unwrap();
    }
    let run_1_passes = db.transfer_passes("run-1").unwrap();
    assert_eq!(
        run_1_passes
            .iter()
            .map(|pass| pass.progress.as_ref().map(|progress| progress.copied))
            .collect::<Vec<_>>(),
        [Some(7), Some(3)]
    );
    let batched = db
        .transfer_passes_for_runs(&["run-1".into(), "run-2".into()])
        .unwrap();
    assert_eq!(
        batched.get("run-1").unwrap(),
        &db.transfer_passes("run-1").unwrap()
    );
    assert_eq!(
        batched.get("run-2").unwrap(),
        &db.transfer_passes("run-2").unwrap()
    );
}

#[test]
fn schema_v31_to_v33_adds_folder_observation_storage_without_rewriting_history() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("folder scan migration", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "folder-time-run", "imapsync")
        .unwrap();
    db.record_transfer_attempt_started("folder-time-run", 1, &test_pass_intent())
        .unwrap();
    db.record_transfer_attempt_finished(
        "folder-time-run",
        1,
        "completed",
        &TransferPassCompletion::default(),
    )
    .unwrap();
    db.record_transfer_pass_verified(
        "folder-time-run",
        1,
        "metadata_reconciliation",
        "incomplete",
        &[pass_folder(PassSide::Source, "INBOX", true)],
    )
    .unwrap();
    db.connection
        .execute(
            "ALTER TABLE transfer_pass_folders DROP COLUMN scan_started_at",
            [],
        )
        .unwrap();
    db.connection
        .execute(
            "ALTER TABLE transfer_pass_folders DROP COLUMN scan_completed_at",
            [],
        )
        .unwrap();
    db.connection
        .execute("DROP TABLE verification_run_folders", [])
        .unwrap();
    db.connection
        .pragma_update(None, "user_version", 31_i64)
        .unwrap();

    db.migrate().unwrap();

    let version: i64 = db
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    let folders = db.transfer_passes("folder-time-run").unwrap();
    assert_eq!(folders[0].folders.len(), 1);
    assert_eq!(folders[0].folders[0].scan_started_at, None);
    assert_eq!(folders[0].folders[0].scan_completed_at, None);
    let observations_table_exists: bool = db
        .connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='verification_run_folders')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(observations_table_exists);
}

#[test]
fn transfer_pass_provenance_rejects_malformed_records() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("passes", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.insert_run_for_test(&project.id, Some(&job), "run-1", "imapsync")
        .unwrap();
    let mut bad = test_pass_intent();
    bad.mailbox_digest = "not-a-digest".into();
    assert!(
        db.record_transfer_attempt_started("run-1", 1, &bad)
            .is_err()
    );
    // The rejected start left neither an event nor a pass row behind.
    assert!(db.transfer_passes("run-1").unwrap().is_empty());
    db.record_transfer_attempt_started("run-1", 1, &test_pass_intent())
        .unwrap();
    assert!(
        db.record_transfer_attempt_finished(
            "run-1",
            1,
            "completed",
            &TransferPassCompletion {
                engine_counters: None,
                emitted_state_sha256: Some("raw-state-token".into()),
            },
        )
        .is_err()
    );
    db.record_transfer_attempt_finished(
        "run-1",
        1,
        "completed",
        &TransferPassCompletion::default(),
    )
    .unwrap();
    let mut raw_name = pass_folder(PassSide::Source, "INBOX", true);
    raw_name.folder_digest = "INBOX".into();
    assert!(
        db.record_transfer_pass_verified(
            "run-1",
            1,
            "metadata_reconciliation",
            "exact_metadata_match",
            &[raw_name]
        )
        .is_err()
    );
}

#[test]
fn schema_v14_ledger_upgrades_to_transfer_pass_provenance_with_backup() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-v15-upgrade-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let store = StateStore::open(&path).unwrap();
    let project = store
        .create_project("upgrade", "source", "destination")
        .unwrap();
    store
        .connection
        .execute_batch(
            "DROP TABLE transfer_pass_folders; DROP TABLE transfer_passes; PRAGMA user_version=14;",
        )
        .unwrap();
    drop(store);

    let upgraded = StateStore::open(&path).unwrap();
    let version: i64 = upgraded
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, CURRENT_SCHEMA_VERSION);
    assert!(upgraded.transfer_passes("none").unwrap().is_empty());
    assert!(
        upgraded
            .project_report_snapshot(&project.id)
            .unwrap()
            .is_some()
    );
    drop(upgraded);
    let backups = std::fs::read_dir(&directory)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains("state.db.pre-migrate-v14.")
        })
        .count();
    assert_eq!(backups, 1);
    std::fs::remove_dir_all(directory).unwrap();
}

fn flag_evidence(
    outcome: VerificationOutcome,
    flag_verification: Option<FlagVerification>,
) -> MailboxEvidence {
    MailboxEvidence {
        verification_method: VerificationMethod::MetadataReconciliation,
        verification_outcome: Some(outcome),
        source_messages: 6,
        destination_messages: 6,
        source_bytes: 600,
        destination_bytes: 600,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification,
    }
}

#[test]
fn flag_differences_round_trip_and_cannot_reach_verified() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("flags", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "flag-run", "imapsync")
        .unwrap();
    let evidence = flag_evidence(
        VerificationOutcome::FlagsChanged,
        Some(FlagVerification {
            compared_messages: 6,
            mismatched_messages: 1,
            excepted_messages: 2,
        }),
    );
    assert!(!evidence.is_exact_match());
    assert!(
        db.finish_run_for_mailbox_with_evidence(
            &project.id,
            &job,
            "flag-run",
            "completed",
            "verified",
            "",
            &evidence,
        )
        .is_err()
    );
    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "flag-run",
        "completed",
        "verification_difference",
        "",
        &evidence,
    )
    .unwrap();
    assert_eq!(db.evidence(&job).unwrap(), Some(evidence.clone()));
    let snapshot = db.project_report_snapshot(&project.id).unwrap().unwrap();
    let (_, reported, _) = snapshot.mailboxes[0].evidence.clone().unwrap();
    assert_eq!(reported, evidence);
    assert_eq!(
        db.latest_evidence_for_run(&job)
            .unwrap()
            .map(|(_, value)| value),
        Some(evidence)
    );
}

#[test]
fn terminal_write_rejects_exact_outcome_with_flag_mismatches() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("flags", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "flag-run", "imapsync")
        .unwrap();
    let evidence = flag_evidence(
        VerificationOutcome::ExactMetadataMatch,
        Some(FlagVerification {
            compared_messages: 6,
            mismatched_messages: 1,
            excepted_messages: 0,
        }),
    );
    assert!(
        db.finish_run_for_mailbox_with_evidence(
            &project.id,
            &job,
            "flag-run",
            "completed",
            "verification_difference",
            "",
            &evidence,
        )
        .is_err()
    );
    // Counters that cannot describe the compared population are refused.
    let inconsistent = flag_evidence(
        VerificationOutcome::FlagsChanged,
        Some(FlagVerification {
            compared_messages: 1,
            mismatched_messages: 1,
            excepted_messages: 1,
        }),
    );
    assert!(
        db.finish_run_for_mailbox_with_evidence(
            &project.id,
            &job,
            "flag-run",
            "completed",
            "verification_difference",
            "",
            &inconsistent,
        )
        .is_err()
    );
    assert_eq!(db.mailbox_state(&job).unwrap().as_deref(), Some("running"));
}

#[test]
fn verified_mailbox_rejects_uncompared_flags_even_without_mismatches() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("flags", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "flag-run", "imapsync")
        .unwrap();
    let evidence = flag_evidence(
        VerificationOutcome::ExactMetadataMatch,
        Some(FlagVerification {
            compared_messages: 0,
            mismatched_messages: 0,
            excepted_messages: 0,
        }),
    );
    assert!(!evidence.is_exact_match());
    assert!(
        db.finish_run_for_mailbox_with_evidence(
            &project.id,
            &job,
            "flag-run",
            "completed",
            "verified",
            "",
            &evidence,
        )
        .is_err()
    );
}

#[test]
fn readonly_rejects_exact_evidence_whose_flag_row_records_mismatches() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-schema-flag-semantics-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let db = StateStore::open(&path).unwrap();
    let project = db.create_project("flags", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "flag-run", "imapsync")
        .unwrap();
    let evidence = flag_evidence(
        VerificationOutcome::ExactMetadataMatch,
        Some(FlagVerification {
            compared_messages: 6,
            mismatched_messages: 0,
            excepted_messages: 0,
        }),
    );
    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "flag-run",
        "completed",
        "verified",
        "",
        &evidence,
    )
    .unwrap();
    drop(db);
    assert!(StateStore::open_readonly(&path).is_ok());
    let db = StateStore::open(&path).unwrap();
    db.connection
        .execute(
            "UPDATE evidence_flag_verification SET mismatched_messages=1",
            [],
        )
        .unwrap();
    drop(db);
    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn verification_limit_attention_reason_survives_validated_reopen() {
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-verification-limit-reason-{}",
        Uuid::new_v4()
    ));
    let path = directory.join("state.db");
    create_private_test_directory(&directory);
    let db = StateStore::open(&path).unwrap();
    let project = db
        .create_project("limits", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET state='attention',attention_reason='verification_limit_exceeded' WHERE id=?1",
            [&job],
        )
        .unwrap();
    drop(db);
    assert!(StateStore::open_readonly(&path).is_ok());
    let db = StateStore::open(&path).unwrap();
    db.connection
        .execute(
            "UPDATE mailbox_jobs SET attention_reason='verification_limit_bogus' WHERE id=?1",
            [&job],
        )
        .unwrap();
    drop(db);
    assert!(StateStore::open_readonly(&path).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn verification_drill_down_groups_pages_and_exports_without_storing_names() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("drill", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    let run_id = "drill-run";
    db.begin_run(&project.id, &job, run_id, "imapsync").unwrap();
    let mismatch =
        |index: usize, mismatch_type, source: Option<&str>, destination: Option<&str>| {
            MessageMismatch {
                id: format!("m{index}"),
                job_id: std::sync::Arc::from(job.as_str()),
                run_id: std::sync::Arc::from(run_id),
                mismatch_type,
                source_folder: source.map(str::to_owned),
                destination_folder: destination.map(str::to_owned),
                source_uidvalidity: source.map(|_| 7),
                destination_uidvalidity: destination.map(|_| 9),
                source_uid: source.map(|_| index.to_string()),
                dest_uid: destination.map(|_| (index + 100).to_string()),
                source_message_id: Some(format!("<{index}@example>")),
                dest_message_id: None,
                source_size_bytes: Some(10),
                dest_size_bytes: None,
                source_date: None,
                dest_date: None,
                source_fingerprint: None,
                destination_fingerprint: None,
            }
        };
    use message_verification::MismatchType;
    let mut mismatches = (0..5)
        .map(|index| mismatch(index, MismatchType::Missing, Some("INBOX"), None))
        .collect::<Vec<_>>();
    mismatches.push(mismatch(5, MismatchType::Extra, None, Some("Archive")));
    mismatches.push(mismatch(
        6,
        MismatchType::PresentWrongFolder,
        Some("INBOX"),
        Some("Archive"),
    ));
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::MetadataReconciliation,
        verification_outcome: Some(VerificationOutcome::Missing),
        source_messages: 7,
        destination_messages: 2,
        source_bytes: 70,
        destination_bytes: 20,
        unmatched_messages: Some(7),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 5,
        extra_messages: 1,
        modified_messages: 1,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    db.finish_run_for_mailbox_with_evidence_and_mismatches_and_checkpoint(
        &project.id,
        &job,
        run_id,
        "completed",
        "verification_difference",
        "differences",
        &evidence,
        &mismatches,
        None,
    )
    .unwrap();

    // Names and Message-IDs never reach the ledger; digests do.
    let names: i64 = db
        .connection
        .query_row(
            "SELECT COUNT(*) FROM message_mismatches WHERE source_folder IS NOT NULL OR destination_folder IS NOT NULL OR source_message_id IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(names, 0);
    let inbox = folder_digest(&project.id, "INBOX");
    let archive = folder_digest(&project.id, "Archive");

    let summary = db.mismatch_folder_summary(&job, run_id).unwrap();
    let count = |digest: &str, mismatch_type| {
        summary
            .iter()
            .find(|entry| entry.folder_digest == digest && entry.mismatch_type == mismatch_type)
            .map_or(0, |entry| entry.count)
    };
    assert_eq!(count(&inbox, MismatchType::Missing), 5);
    assert_eq!(count(&inbox, MismatchType::PresentWrongFolder), 1);
    assert_eq!(count(&archive, MismatchType::Extra), 1);

    let missing = MismatchFilter {
        mismatch_type: Some(MismatchType::Missing),
        folder_digest: Some(inbox.clone()),
    };
    let (first, more) = db
        .message_mismatch_page(&job, run_id, &missing, 0, 3)
        .unwrap();
    assert_eq!(first.len(), 3);
    assert!(more);
    let (second, more) = db
        .message_mismatch_page(&job, run_id, &missing, first[2].key, 3)
        .unwrap();
    assert_eq!(second.len(), 2);
    assert!(!more);
    assert!(
        first
            .iter()
            .chain(&second)
            .all(|row| row.mismatch_type == MismatchType::Missing
                && row.source_uidvalidity == Some(7))
    );
    let archive_only = MismatchFilter {
        mismatch_type: None,
        folder_digest: Some(archive.clone()),
    };
    let (rows, _) = db
        .message_mismatch_page(&job, run_id, &archive_only, 0, 50)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].dest_uid.as_deref(), Some("105"));
    let page_plan: String = db
        .connection
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            super::evidence_ops::MISMATCH_PAGE_SQL
        ))
        .unwrap()
        .query_map(
            rusqlite::params![job, run_id, 0_i64, None::<String>, None::<String>, 51_i64],
            |row| row.get(3),
        )
        .unwrap()
        .collect::<rusqlite::Result<Vec<String>>>()
        .unwrap()
        .join(" ");
    assert!(
        page_plan.contains("idx_message_mismatches_job_run_key")
            && !page_plan.contains("TEMP B-TREE"),
        "{page_plan}"
    );

    let (csv, written, truncated) = db
        .export_message_mismatches_csv(&job, run_id, &MismatchFilter::default(), 100, &|digest| {
            (digest == inbox).then(|| "INBOX".to_owned())
        })
        .unwrap();
    assert_eq!((written, truncated), (7, false));
    // Server-chosen folder names cannot inject spreadsheet formulas.
    let (hostile, _, _) = db
        .export_message_mismatches_csv(&job, run_id, &MismatchFilter::default(), 100, &|_| {
            Some("=HYPERLINK(\"http://x\")".to_owned())
        })
        .unwrap();
    assert!(hostile.contains("'=HYPERLINK"), "{hostile}");
    assert!(
        !hostile.contains(",=") && !hostile.contains(",\"="),
        "{hostile}"
    );
    assert!(
        csv.lines()
            .nth(1)
            .unwrap()
            .starts_with("missing,INBOX,,7,0,")
    );
    assert!(csv.contains(&format!("sha256:{archive}")));
    assert!(!csv.contains("@example"));
    let (_, written, truncated) = db
        .export_message_mismatches_csv(&job, run_id, &MismatchFilter::default(), 4, &|_| None)
        .unwrap();
    assert_eq!((written, truncated), (4, true));
}

#[test]
fn exact_messages_with_partial_flag_coverage_are_stored_for_review_and_acceptable() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("partial-flags", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "partial-run", "imapsync")
        .unwrap();
    // Every message matched, but flags could be compared for only five of six.
    let partial = flag_evidence(
        VerificationOutcome::ExactMetadataMatch,
        Some(FlagVerification {
            compared_messages: 5,
            mismatched_messages: 0,
            excepted_messages: 0,
        }),
    );
    assert!(!partial.is_exact_match());
    assert!(partial.message_result_is_exact());
    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "partial-run",
        "completed",
        "verification_difference",
        "",
        &partial,
    )
    .unwrap();
    assert_eq!(
        db.mailbox_state(&job).unwrap().as_deref(),
        Some("verification_difference")
    );
    db.validate_internal_invariants().unwrap();
    db.accept_verification_difference(&project.id, &job, "operator", "two unflagged duplicates")
        .unwrap();
    assert_eq!(
        db.mailbox_state(&job).unwrap().as_deref(),
        Some("verified_with_exceptions")
    );
}

#[test]
fn exact_message_label_without_flag_coverage_is_rejected_from_difference_state() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("missing-flags", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "missing-flags-run", "imapsync")
        .unwrap();
    let evidence = flag_evidence(VerificationOutcome::ExactMetadataMatch, None);

    assert!(
        db.finish_run_for_mailbox_with_evidence(
            &project.id,
            &job,
            "missing-flags-run",
            "completed",
            "verification_difference",
            "flag coverage unavailable",
            &evidence,
        )
        .is_err()
    );
    assert!(db.evidence(&job).unwrap().is_none());
}

#[test]
fn fully_exact_evidence_still_refuses_an_exception_acceptance() {
    let db = StateStore::in_memory().unwrap();
    let project = db.create_project("exact", "source", "destination").unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "difference-run", "imapsync")
        .unwrap();
    let difference = flag_evidence(
        VerificationOutcome::FlagsChanged,
        Some(FlagVerification {
            compared_messages: 6,
            mismatched_messages: 1,
            excepted_messages: 0,
        }),
    );
    db.finish_run_for_mailbox_with_evidence(
        &project.id,
        &job,
        "difference-run",
        "completed",
        "verification_difference",
        "",
        &difference,
    )
    .unwrap();
    // A later, fully exact re-verification must not be used to accept the
    // outstanding difference.
    db.insert_run_for_test(&project.id, Some(&job), "exact-rerun", "imapsync")
        .unwrap();
    let exact = flag_evidence(
        VerificationOutcome::ExactMetadataMatch,
        Some(FlagVerification {
            compared_messages: 6,
            mismatched_messages: 0,
            excepted_messages: 0,
        }),
    );
    db.record_evidence_for_run(&job, "exact-rerun", &exact)
        .unwrap();
    assert!(
        db.accept_verification_difference(&project.id, &job, "operator", "stale")
            .is_err()
    );
}

#[test]
fn project_operation_metrics_count_attempts_retries_outcomes_and_verification() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("metrics", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "metrics-run", "imapsync")
        .unwrap();
    for (attempt, outcome) in [
        (1, Some("failed:capacity")),
        (2, Some("completed")),
        (3, None),
    ] {
        db.connection
            .execute(
                "INSERT INTO transfer_passes(run_id,attempt,project_id,mailbox_digest,pass_sequence,pass_kind,engine,executable_identity,command_sha256,command,folder_scope,source_range,outcome) VALUES('metrics-run',?1,?2,'digest',1,'imapsync_sync','imapsync','identity','sha','[]','all','full_mailbox',?3)",
                params![attempt, project.id, outcome],
            )
            .unwrap();
    }
    for (attempt, copied, bytes_copied) in [(2, 100, 1_000), (3, 5, 50), (3, 7, 70)] {
        db.connection
            .execute(
                "INSERT INTO events(project_id,run_id,kind,detail) VALUES(?1,'metrics-run','transfer_progress_checkpoint',?2)",
                params![
                    project.id,
                    serde_json::json!({
                        "attempt": attempt,
                        "progress": {
                            "messages_copied": copied,
                            "bytes_copied": bytes_copied
                        }
                    })
                    .to_string()
                ],
            )
            .unwrap();
    }
    db.record_evidence_for_run(
        &job,
        "metrics-run",
        &flag_evidence(VerificationOutcome::ExactMetadataMatch, None),
    )
    .unwrap();

    let aggregate_job = db
        .add_mailbox(&project.id, "aggregate-source", "aggregate-destination")
        .unwrap();
    db.begin_run(&project.id, &aggregate_job, "metrics-aggregate", "dovecot")
        .unwrap();
    let mut aggregate_evidence = flag_evidence(VerificationOutcome::ExactMetadataMatch, None);
    aggregate_evidence.verification_method = VerificationMethod::NativeDovecot;
    aggregate_evidence.authoritative = true;
    // Native Dovecot evidence compares no individual messages, so its counts
    // must stay out of exact coverage.
    aggregate_evidence.rfc_message_id_matches = 6;
    db.record_evidence_for_run(&aggregate_job, "metrics-aggregate", &aggregate_evidence)
        .unwrap();

    let content_job = db
        .add_mailbox(&project.id, "content-source", "content-destination")
        .unwrap();
    db.begin_run(&project.id, &content_job, "metrics-content", "imapsync")
        .unwrap();
    let mut content_evidence = flag_evidence(
        VerificationOutcome::ExactBodyMatch,
        Some(FlagVerification {
            compared_messages: 6,
            mismatched_messages: 0,
            excepted_messages: 0,
        }),
    );
    content_evidence.verification_method = VerificationMethod::BodyHash;
    content_evidence.rfc_message_id_matches = 5;
    db.record_evidence_for_run(&content_job, "metrics-content", &content_evidence)
        .unwrap();

    let metrics = db.project_operation_metrics(&project.id).unwrap();
    assert_eq!(metrics.transfer_attempts, 3);
    assert_eq!(metrics.retried_attempts, 2);
    assert_eq!(metrics.unfinished_attempt_messages_copied, 7);
    assert_eq!(metrics.unfinished_attempt_bytes_copied, 70);
    assert_eq!(
        metrics.attempt_outcomes,
        std::collections::BTreeMap::from([
            ("completed".to_owned(), 1),
            ("failed:capacity".to_owned(), 1),
            ("unfinished".to_owned(), 1),
        ])
    );
    assert_eq!(
        metrics.verification_outcomes,
        std::collections::BTreeMap::from([
            ("exact_body_match".to_owned(), 1),
            ("exact_metadata_match".to_owned(), 2),
        ])
    );
    assert_eq!(
        metrics.verification_method_outcomes,
        std::collections::BTreeMap::from([
            ("body_hash:exact_body_match".to_owned(), 1),
            ("metadata_reconciliation:exact_metadata_match".to_owned(), 1),
            ("native_dovecot:exact_metadata_match".to_owned(), 1),
        ])
    );
    // Metadata and body evidence: 6 + 6 source messages, 0 + 5 exact pairs.
    assert_eq!(metrics.verification_compared_source_messages, 12);
    assert_eq!(metrics.verification_exact_message_matches, 5);
}

#[test]
fn project_operation_metrics_report_current_message_findings_separately() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("finding-metrics", "source", "destination")
        .unwrap();
    let missing_job = db
        .add_mailbox(&project.id, "missing-source", "missing-destination")
        .unwrap();
    db.begin_run(&project.id, &missing_job, "missing-run", "imapsync")
        .unwrap();
    let mut missing = flag_evidence(VerificationOutcome::Missing, None);
    missing.destination_messages = 5;
    missing.unmatched_messages = Some(1);
    missing.missing_messages = 1;
    db.record_evidence_for_run(&missing_job, "missing-run", &missing)
        .unwrap();

    let probable_job = db
        .add_mailbox(&project.id, "probable-source", "probable-destination")
        .unwrap();
    db.begin_run(&project.id, &probable_job, "probable-run", "imapsync")
        .unwrap();
    let mut probable = flag_evidence(VerificationOutcome::ProbableMatch, None);
    probable.probable_messages = 2;
    db.record_evidence_for_run(&probable_job, "probable-run", &probable)
        .unwrap();

    let metrics = db.project_operation_metrics(&project.id).unwrap();
    assert_eq!(
        metrics.verification_message_findings,
        std::collections::BTreeMap::from([
            ("extra".to_owned(), 0),
            ("missing".to_owned(), 1),
            ("modified".to_owned(), 0),
            ("probable".to_owned(), 2),
        ])
    );
}

#[test]
fn read_snapshot_keeps_status_queries_on_one_wal_commit() {
    let directory =
        std::env::temp_dir().join(format!("mailswiftsync-read-snapshot-{}", Uuid::new_v4()));
    create_private_test_directory(&directory);
    let path = directory.join("state.db");
    let writer = StateStore::open(&path).unwrap();
    let project = writer
        .create_project("snapshot", "source", "destination")
        .unwrap();
    writer
        .add_mailbox(&project.id, "one@source", "one@destination")
        .unwrap();
    let reader = StateStore::open_readonly(&path).unwrap();
    let snapshot = reader.begin_read_snapshot().unwrap();

    assert_eq!(reader.mailbox_state_counts(&project.id).unwrap().total, 1);
    writer
        .add_mailbox(&project.id, "two@source", "two@destination")
        .unwrap();
    assert_eq!(reader.mailbox_state_counts(&project.id).unwrap().total, 1);

    snapshot.commit().unwrap();
    assert_eq!(reader.mailbox_state_counts(&project.id).unwrap().total, 2);
    drop(reader);
    drop(writer);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn difference_file_export_streams_every_row_across_pages_into_a_private_file() {
    use message_verification::MismatchType;
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("export", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    let run_id = "export-run";
    db.begin_run(&project.id, &job, run_id, "imapsync").unwrap();
    // More than two ledger pages (1,000 rows each).
    let mismatches = (0..2_500)
        .map(|index| MessageMismatch {
            id: format!("m{index}"),
            job_id: std::sync::Arc::from(job.as_str()),
            run_id: std::sync::Arc::from(run_id),
            mismatch_type: MismatchType::Missing,
            source_folder: Some("INBOX".into()),
            destination_folder: None,
            source_uidvalidity: Some(7),
            destination_uidvalidity: None,
            source_uid: Some(index.to_string()),
            dest_uid: None,
            source_message_id: None,
            dest_message_id: None,
            source_size_bytes: Some(10),
            dest_size_bytes: None,
            source_date: None,
            dest_date: None,
            source_fingerprint: None,
            destination_fingerprint: None,
        })
        .collect::<Vec<_>>();
    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::MetadataReconciliation,
        verification_outcome: Some(VerificationOutcome::Missing),
        source_messages: 2_500,
        destination_messages: 0,
        source_bytes: 25_000,
        destination_bytes: 0,
        unmatched_messages: Some(2_500),
        failed_messages: 0,
        source_folders: 1,
        destination_folders: 1,
        authoritative: false,
        missing_messages: 2_500,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
        flag_verification: None,
    };
    db.finish_run_for_mailbox_with_evidence_and_mismatches_and_preflight_plan_and_checkpoint(
        &project.id,
        &job,
        run_id,
        "completed",
        "verification_difference",
        "",
        &evidence,
        &mismatches,
        None,
        None,
    )
    .unwrap();

    let (expected, rows, truncated) = db
        .export_message_mismatches_csv(
            &job,
            run_id,
            &MismatchFilter::default(),
            usize::MAX,
            &|_| None,
        )
        .unwrap();
    assert_eq!((rows, truncated), (2_500, false));
    let directory = std::env::temp_dir().join(format!(
        "mailswiftsync-differences-{}",
        uuid::Uuid::new_v4()
    ));
    create_private_test_directory(&directory);
    let path = directory.join("differences.csv");
    let written = db
        .export_message_mismatches_csv_file(
            &path,
            &job,
            run_id,
            &MismatchFilter::default(),
            &|_| None,
        )
        .unwrap();
    assert_eq!(written, 2_500);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn progress_checkpoints_keep_only_the_newest_per_attempt() {
    let db = StateStore::in_memory().unwrap();
    let project = db
        .create_project("checkpoints", "source", "destination")
        .unwrap();
    let job = db
        .add_mailbox(&project.id, "source", "destination")
        .unwrap();
    db.begin_run(&project.id, &job, "run-1", "imapsync")
        .unwrap();
    let checkpoint = |attempt: u32, copied: u64| {
        format!(
            "{{\"attempt\":{attempt},\"progress\":{{\"messages_copied\":{copied},\"bytes_copied\":1}}}}"
        )
    };
    for (attempt, copied) in [(1, 5), (1, 7), (2, 3), (1, 9), (2, 4)] {
        db.record_events_for_runs_batch(&[(
            "run-1",
            "transfer_progress_checkpoint",
            checkpoint(attempt, copied).as_str(),
        )])
        .unwrap();
    }
    let mut details = db
        .connection
        .prepare("SELECT detail FROM events WHERE run_id='run-1' AND kind='transfer_progress_checkpoint' ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    details.sort();
    assert_eq!(details, [checkpoint(1, 9), checkpoint(2, 4)]);
}

/// Sustained controller write workload against a SQLite ledger while
/// read-only connections poll it, as the GUI snapshot worker and
/// status/metrics processes do. Seeds jobs through the same batched project
/// creation path used for imported queues so setup cost does not scale as
/// individual mailbox transactions. Reports write-latency percentiles,
/// SQLITE_BUSY/locked failures, the WAL high-water mark, checkpoint time,
/// and durable bytes per migrated mailbox. Run via
/// scripts/benchmark-ledger-workload.sh.
#[test]
#[ignore = "run via scripts/benchmark-ledger-workload.sh"]
fn ledger_write_workload_benchmark() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    let mailboxes: usize = std::env::var("MAILSWIFTSYNC_LEDGER_BENCH_MAILBOXES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(2_000);
    let batches_per_run: usize = std::env::var("MAILSWIFTSYNC_LEDGER_BENCH_BATCHES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20);
    let readonly_open_samples: usize = std::env::var("MAILSWIFTSYNC_LEDGER_OPEN_SAMPLES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(101)
        .clamp(1, 1_001);
    const MESSAGES_PER_MAILBOX: u64 = 1_000;

    let directory_root = std::env::var_os("MAILSWIFTSYNC_LEDGER_BENCH_ROOT")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from))
        .unwrap_or_else(std::env::temp_dir);
    assert!(
        directory_root.is_dir(),
        "ledger benchmark root must be an existing directory: {}",
        directory_root.display()
    );
    let directory = directory_root.join(format!("mailswiftsync-ledger-bench-{}", Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    crate::credentials::restrict_directory_permissions(&directory).unwrap();
    let path = directory.join("state.db");
    let wal = directory.join("state.db-wal");
    let db = StateStore::open(&path).unwrap();
    let mailbox_specs = (0..mailboxes)
        .map(|index| {
            (
                format!("user{index}@source.example"),
                format!("user{index}@destination.example"),
            )
        })
        .collect::<Vec<_>>();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "ledger-bench",
            "source.example",
            "destination.example",
            &mailbox_specs,
        )
        .unwrap();
    let baseline_bytes = std::fs::metadata(&path).unwrap().len();

    let stop = std::sync::Arc::new(AtomicBool::new(false));
    let busy = std::sync::Arc::new(AtomicUsize::new(0));
    let readers = (0..2)
        .map(|reader| {
            let path = path.clone();
            let project_id = project.id.clone();
            let stop = std::sync::Arc::clone(&stop);
            let busy = std::sync::Arc::clone(&busy);
            std::thread::spawn(move || {
                let store = StateStore::open_readonly(&path).unwrap();
                let mut latencies = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let started = Instant::now();
                    let result = if reader == 0 {
                        store.verification_rows(&project_id, None, 200).map(drop)
                    } else {
                        store.project_operation_metrics(&project_id).map(drop)
                    };
                    match result {
                        Ok(()) => latencies.push(started.elapsed()),
                        Err(_) => {
                            busy.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                latencies
            })
        })
        .collect::<Vec<_>>();

    let evidence = MailboxEvidence {
        verification_method: VerificationMethod::AggregateEngine,
        verification_outcome: None,
        source_messages: MESSAGES_PER_MAILBOX,
        destination_messages: MESSAGES_PER_MAILBOX,
        source_bytes: MESSAGES_PER_MAILBOX * 20_000,
        destination_bytes: MESSAGES_PER_MAILBOX * 20_000,
        unmatched_messages: Some(0),
        failed_messages: 0,
        source_folders: 8,
        destination_folders: 8,
        authoritative: true,
        missing_messages: 0,
        extra_messages: 0,
        modified_messages: 0,
        probable_messages: 0,
        flag_verification: None,
        rfc_message_id_matches: 0,
        synthetic_identity_matches: 0,
    };
    let mut writes = Vec::with_capacity(mailboxes * (batches_per_run + 2));
    let mut wal_max = 0_u64;
    let mut timed = |operation: &mut dyn FnMut() -> rusqlite::Result<()>| {
        let started = Instant::now();
        let result = operation();
        writes.push(started.elapsed());
        if let Err(error) = result {
            if matches!(
                &error,
                rusqlite::Error::SqliteFailure(code, _)
                    if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            ) {
                busy.fetch_add(1, Ordering::Relaxed);
            } else {
                panic!("ledger write failed: {error}");
            }
        }
        wal_max = wal_max.max(std::fs::metadata(&wal).map_or(0, |metadata| metadata.len()));
    };
    // An operator backup (the `backup` command's own read-only connection)
    // starts once the ledger holds history and runs while the writer
    // continues. SQLite restarts a backup whenever another connection writes
    // to the source, so this measures whether it can finish under load.
    let backup_result = std::sync::Arc::new(std::sync::Mutex::new(None));
    let backup_started_at = mailboxes / 2;
    let mut backup_thread = None;
    let started = Instant::now();
    for (index, job) in jobs.iter().enumerate() {
        if index == backup_started_at {
            let source = path.clone();
            let destination = directory.join("backup.db");
            let result = std::sync::Arc::clone(&backup_result);
            backup_thread = Some(std::thread::spawn(move || {
                let started = Instant::now();
                let outcome = StateStore::open_readonly(&source)
                    .and_then(|store| store.backup_to(&destination))
                    .map(|()| started.elapsed());
                *result.lock().unwrap() = Some(outcome.map_err(|error| error.to_string()));
            }));
        }
        let run = format!("bench-run-{index}");
        timed(&mut || db.begin_run(&project.id, job, &run, "imapsync"));
        for batch in 0..batches_per_run {
            let copied = (batch as u64 + 1) * MESSAGES_PER_MAILBOX / batches_per_run as u64;
            let detail = format!(
                "{{\"attempt\":1,\"progress\":{{\"messages_copied\":{copied},\"bytes_copied\":{}}}}}",
                copied * 20_000
            );
            timed(&mut || {
                db.record_events_for_runs_batch(&[(
                    run.as_str(),
                    "transfer_progress_checkpoint",
                    detail.as_str(),
                )])
            });
        }
        timed(&mut || {
            db.finish_run_for_mailbox_with_evidence(
                &project.id,
                job,
                &run,
                "completed",
                "verified",
                "",
                &evidence,
            )
        });
    }
    let elapsed = started.elapsed();
    let backup_completed_during_writes = backup_result.lock().unwrap().is_some();
    if let Some(thread) = backup_thread {
        thread.join().unwrap();
    }
    let backup_ms = match backup_result.lock().unwrap().take() {
        Some(Ok(duration)) => duration.as_millis(),
        Some(Err(error)) => panic!("backup during the write workload failed: {error}"),
        None => panic!("backup thread produced no result"),
    };
    stop.store(true, Ordering::Relaxed);
    let mut reads = readers
        .into_iter()
        .flat_map(|reader| reader.join().unwrap())
        .collect::<Vec<_>>();
    let checkpoint_started = Instant::now();
    db.connection
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    let checkpoint_ms = checkpoint_started.elapsed().as_millis();
    let durable_bytes = std::fs::metadata(&path).unwrap().len()
        - baseline_bytes.min(std::fs::metadata(&path).unwrap().len());

    // Read-only status opens perform schema and ledger-integrity validation.
    // Measure them separately from the persistent reader query latency above:
    // the unattended supervisor currently opens the ledger on every poll.
    let mut readonly_open_latencies = Vec::with_capacity(readonly_open_samples);
    for _ in 0..readonly_open_samples {
        let open_started = Instant::now();
        let readonly = StateStore::open_readonly(&path).unwrap();
        readonly_open_latencies.push(open_started.elapsed());
        drop(readonly);
    }

    writes.sort_unstable();
    reads.sort_unstable();
    readonly_open_latencies.sort_unstable();
    let percentile = |values: &[Duration], percent: usize| {
        values
            .get((values.len().saturating_sub(1)) * percent / 100)
            .map_or(0, |value| value.as_micros())
    };
    let migrated_messages = mailboxes as u64 * MESSAGES_PER_MAILBOX;
    eprintln!(
        "ledger-workload mailboxes={mailboxes} backup_ms={backup_ms} backup_blocked_by_writes={} writes={} elapsed_ms={} write_p50_us={} write_p95_us={} write_p99_us={} write_max_us={} read_p95_us={} reads={} readonly_open_samples={} readonly_open_p50_us={} readonly_open_p95_us={} readonly_open_p99_us={} readonly_open_max_us={} busy_errors={} wal_max_kib={} checkpoint_ms={checkpoint_ms} bytes_per_mailbox={} bytes_per_million_messages={}",
        u8::from(!backup_completed_during_writes),
        writes.len(),
        elapsed.as_millis(),
        percentile(&writes, 50),
        percentile(&writes, 95),
        percentile(&writes, 99),
        writes.last().map_or(0, |value| value.as_micros()),
        percentile(&reads, 95),
        reads.len(),
        readonly_open_latencies.len(),
        percentile(&readonly_open_latencies, 50),
        percentile(&readonly_open_latencies, 95),
        percentile(&readonly_open_latencies, 99),
        readonly_open_latencies
            .last()
            .map_or(0, |value| value.as_micros()),
        busy.load(Ordering::Relaxed),
        wal_max / 1024,
        durable_bytes / mailboxes.max(1) as u64,
        durable_bytes * 1_000_000 / migrated_messages.max(1),
    );
    drop(db);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn the_latest_verification_capacity_row_per_mailbox_is_counted() {
    let db = StateStore::in_memory().unwrap();
    let (project, jobs) = db
        .create_project_with_mailboxes(
            "capacity",
            "source",
            "destination",
            &[
                ("one".into(), "one".into()),
                ("two".into(), "two".into()),
                ("three".into(), "three".into()),
            ],
        )
        .unwrap();
    assert!(
        db.project_operation_metrics(&project.id)
            .unwrap()
            .verification_capacity
            .is_empty()
    );
    let first = db
        .begin_batch_run_with_children(
            &project.id,
            &jobs,
            "first",
            "batch validation",
            &[],
            "",
            &[],
        )
        .unwrap();
    let rows = [
        (&first[0], "blocked", "source has 1000001 messages"),
        (&first[1], "unknown", "destination message count unknown"),
        (&first[2], "passed", "within limits"),
    ];
    let details = rows
        .iter()
        .map(|(run, status, text)| {
            (
                *run,
                crate::core::verification_capacity_detail(status, text),
            )
        })
        .collect::<Vec<_>>();
    db.record_events_for_runs_batch(
        &details
            .iter()
            .map(|(run, detail)| {
                (
                    run.as_str(),
                    crate::core::VERIFICATION_CAPACITY_EVENT,
                    detail.as_str(),
                )
            })
            .collect::<Vec<_>>(),
    )
    .unwrap();
    // A later row for the first mailbox replaces its earlier one.
    let passed = crate::core::verification_capacity_detail("passed", "split and recounted");
    db.record_events_for_runs_batch(&[(
        first[0].as_str(),
        crate::core::VERIFICATION_CAPACITY_EVENT,
        passed.as_str(),
    )])
    .unwrap();

    let latest = db.latest_verification_capacity(&project.id).unwrap();
    assert_eq!(
        latest[&jobs[0]],
        ("passed".to_owned(), "split and recounted".to_owned())
    );
    assert_eq!(latest[&jobs[1]].0, "unknown");
    let counts = db
        .project_operation_metrics(&project.id)
        .unwrap()
        .verification_capacity;
    assert_eq!(
        counts,
        [("passed".to_owned(), 2), ("unknown".to_owned(), 1)].into()
    );
}

#[test]
fn verification_capacity_details_are_bounded_on_a_character_boundary() {
    let long = "é".repeat(800);
    let detail = crate::core::verification_capacity_detail("unknown", &long);
    assert!(detail.starts_with("unknown: é"));
    assert!(
        detail.len() <= "unknown: ".len() + 1_000,
        "{}",
        detail.len()
    );
}
