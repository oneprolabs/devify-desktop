use super::{open, FILE};
use crate::settings::{
    self, AppSettings, InitialChunk, InitialRange, SyncCursor, UploadJob, UploadOwner, UploadScope,
};
use rusqlite::{params, Connection};
use std::{collections::HashMap, fs, path::Path};

const ACCOUNT: &str = "source";
const CHAT: &str = "group";
const HISTORY: &str = "historical-group";
const JOB: &str = "inflight-job";

fn owner(user_id: i64) -> UploadOwner {
    UploadOwner {
        base_url: "https://fixture.example".into(),
        space_id: format!("space-{user_id}"),
        account_id: ACCOUNT.into(),
        user_id,
        device_id: format!("device-{user_id}"),
    }
}

fn cursor(local_id: i64) -> SyncCursor {
    SyncCursor {
        time: 500,
        local_id,
        boundary_count: Some(4),
    }
}

fn fixture() -> AppSettings {
    let owner = owner(1);
    let mut value = AppSettings {
        active_account_id: ACCOUNT.into(),
        settings_revision: 7,
        user_settings_revision: 3,
        ..Default::default()
    };
    value.devify.base_url = owner.base_url.clone();
    value.devify.active_space_id = Some(owner.space_id.clone());
    value.devify.device_id = owner.device_id.clone();
    value
        .chat
        .allowed_usernames
        .insert(ACCOUNT.into(), vec![CHAT.into(), HISTORY.into()]);
    value.chat.allowed_usernames.insert(
        "large-fixture".into(),
        (0..1001).map(|i| format!("chat-{i}")).collect(),
    );
    value.chat.initial_ranges.insert(
        ACCOUNT.into(),
        HashMap::from([(
            HISTORY.into(),
            InitialRange {
                since: Some(200),
                until: None,
            },
        )]),
    );
    value.sync.activate_owner(&owner);
    value
        .sync
        .cursors
        .insert(ACCOUNT.into(), HashMap::from([(CHAT.into(), cursor(7))]));
    value.sync.cursors.insert("empty".into(), HashMap::new());
    let chunk = InitialChunk {
        since: Some(200),
        until: Some(500),
        baseline: cursor(7),
        position: SyncCursor {
            time: 300,
            local_id: 4,
            boundary_count: None,
        },
        final_chunk: false,
        space_id: owner.space_id.clone(),
        base_url: owner.base_url.clone(),
    };
    value.sync.initial_progress.insert(
        ACCOUNT.into(),
        HashMap::from([(HISTORY.into(), chunk.clone())]),
    );
    value.upload_queue.push(UploadJob {
        id: JOB.into(),
        status: "processing".into(),
        owner: Some(owner.clone()),
        account_id: ACCOUNT.into(),
        space_id: owner.space_id.clone(),
        scope: Some(UploadScope {
            usernames: vec![HISTORY.into()],
            since: chunk.since,
            until: chunk.until,
            base_url: owner.base_url,
            message_selection: Default::default(),
        }),
        initial_chunks: [(HISTORY.into(), chunk)].into(),
        ..Default::default()
    });
    value
}

fn v1(data: &Path, mut state: AppSettings) -> Connection {
    let conn = open(data).unwrap();
    conn.execute_batch(
        "CREATE TABLE state(id INTEGER PRIMARY KEY CHECK(id=1), revision INTEGER NOT NULL, body TEXT NOT NULL);
         CREATE TABLE uploads(id TEXT PRIMARY KEY, ordinal INTEGER NOT NULL, body TEXT NOT NULL);
         CREATE TABLE side_fixture(value TEXT NOT NULL);
         INSERT INTO side_fixture VALUES('unrelated data');
         PRAGMA user_version=1;",
    ).unwrap();
    for (ordinal, job) in std::mem::take(&mut state.upload_queue).iter().enumerate() {
        conn.execute(
            "INSERT INTO uploads VALUES(?1,?2,?3)",
            params![job.id, ordinal, serde_json::to_string(job).unwrap()],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO state VALUES(1,?1,?2)",
        params![
            state.settings_revision,
            serde_json::to_string(&state).unwrap()
        ],
    )
    .unwrap();
    conn
}

fn version(conn: &Connection) -> i64 {
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap()
}

fn assert_migrated(conn: &Connection) {
    assert_eq!(
        version(conn),
        2,
        "the settings transaction must mark the new format"
    );
    assert!(
        conn.query_row("SELECT body FROM state WHERE id=1", [], |r| r
            .get::<_, String>(0))
            .is_err(),
        "a legacy TEXT reader must not decode a state missing its inline checkpoints"
    );
    let stored: Vec<u8> = conn
        .query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))
        .unwrap();
    let stored = String::from_utf8(stored).unwrap();
    assert!(
        !stored.contains("\"boundary_count\""),
        "active checkpoint values still in state body"
    );
    let rows: usize = conn
        .query_row("SELECT count(*) FROM sync_progress", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 2);
}

fn assert_preserved(data: &Path, before: &AppSettings) {
    let mut after = settings::load(data).unwrap();
    assert_eq!(after.settings_revision, before.settings_revision + 1);
    after.settings_revision = before.settings_revision;
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(before).unwrap()
    );
}

#[test]
fn v1_load_does_not_migrate_but_next_successful_save_keeps_scope_and_progress() {
    let data = tempfile::tempdir().unwrap();
    let before = fixture();
    let conn = v1(data.path(), before.clone());
    let old = settings::load(data.path()).unwrap();
    assert_eq!(
        serde_json::to_value(&old).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
    assert_eq!(version(&conn), 1);

    settings::save(data.path(), &old).unwrap();
    assert_migrated(&conn);
    assert_preserved(data.path(), &before);
    let side: String = conn
        .query_row("SELECT value FROM side_fixture", [], |r| r.get(0))
        .unwrap();
    assert_eq!(side, "unrelated data");
}

#[test]
fn legacy_json_first_save_keeps_progress_and_jobs() {
    let data = tempfile::tempdir().unwrap();
    let before = fixture();
    fs::write(
        settings::path(data.path()),
        serde_json::to_vec(&before).unwrap(),
    )
    .unwrap();
    let legacy = settings::load(data.path()).unwrap();
    assert!(!data.path().join(FILE).exists());
    settings::save(data.path(), &legacy).unwrap();

    let conn = open(data.path()).unwrap();
    assert_migrated(&conn);
    assert_preserved(data.path(), &before);
}

#[test]
fn aborted_legacy_save_does_not_replace_the_only_copy() {
    let data = tempfile::tempdir().unwrap();
    let json = serde_json::to_vec(&fixture()).unwrap();
    fs::write(settings::path(data.path()), &json).unwrap();
    let error = settings::update(data.path(), |s| {
        s.sync
            .cursors
            .get_mut(ACCOUNT)
            .unwrap()
            .insert(CHAT.into(), cursor(8));
        s.upload_queue.push(s.upload_queue[0].clone());
        Ok(())
    })
    .unwrap_err();
    assert!(error.contains("重复"), "{error}");
    assert_eq!(fs::read(settings::path(data.path())).unwrap(), json);
    assert_eq!(version(&open(data.path()).unwrap()), 0);
    assert_eq!(
        settings::load(data.path()).unwrap().sync.cursors[ACCOUNT][CHAT],
        cursor(7)
    );
}

fn abort_upload_write(conn: &Connection) {
    conn.execute_batch(
        "CREATE TRIGGER abort_job_write BEFORE UPDATE ON uploads
         BEGIN SELECT RAISE(ABORT, 'fixture stopped job write'); END;",
    )
    .unwrap();
}

#[test]
fn failed_v1_migration_leaves_the_legacy_transaction_readable() {
    let data = tempfile::tempdir().unwrap();
    let before = fixture();
    let conn = v1(data.path(), before.clone());
    abort_upload_write(&conn);
    let error = settings::update(data.path(), |s| {
        s.sync
            .cursors
            .get_mut(ACCOUNT)
            .unwrap()
            .insert(CHAT.into(), cursor(8));
        s.upload_queue[0].status = "completed".into();
        Ok(())
    })
    .unwrap_err();
    assert!(error.contains("fixture stopped job write"), "{error}");
    assert_eq!(version(&conn), 1);
    let tables: usize = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name='sync_progress'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
    assert_eq!(
        serde_json::to_value(settings::load(data.path()).unwrap()).unwrap(),
        serde_json::to_value(&before).unwrap()
    );

    conn.execute_batch("DROP TRIGGER abort_job_write").unwrap();
    settings::save(data.path(), &before).unwrap();
    assert_migrated(&conn);
}

#[test]
fn only_changed_progress_rows_are_written_and_removals_survive_reopen() {
    let data = tempfile::tempdir().unwrap();
    fs::write(
        settings::path(data.path()),
        serde_json::to_vec(&fixture()).unwrap(),
    )
    .unwrap();
    settings::update(data.path(), |s| {
        s.sync
            .cursors
            .get_mut(ACCOUNT)
            .unwrap()
            .insert("unchanged".into(), cursor(11));
        Ok(())
    })
    .unwrap();
    let conn = open(data.path()).unwrap();
    conn.execute_batch(
        "CREATE TABLE edits(action TEXT, username TEXT);
         CREATE TRIGGER audit_insert AFTER INSERT ON sync_progress
         BEGIN INSERT INTO edits VALUES('insert',new.username); END;
         CREATE TRIGGER audit_update AFTER UPDATE ON sync_progress
         BEGIN INSERT INTO edits VALUES('update',new.username); END;
         CREATE TRIGGER audit_delete AFTER DELETE ON sync_progress
         BEGIN INSERT INTO edits VALUES('delete',old.username); END;",
    )
    .unwrap();

    settings::update(data.path(), |s| {
        s.sync
            .cursors
            .get_mut(ACCOUNT)
            .unwrap()
            .insert(CHAT.into(), cursor(8));
        s.sync
            .cursors
            .get_mut(ACCOUNT)
            .unwrap()
            .insert("new".into(), cursor(1));
        s.sync
            .initial_progress
            .get_mut(ACCOUNT)
            .unwrap()
            .remove(HISTORY);
        s.upload_queue[0].status = "completed".into();
        Ok(())
    })
    .unwrap();
    settings::update(data.path(), |s| {
        s.sync.last_message_count += 1;
        Ok(())
    })
    .unwrap();
    let mut statement = conn
        .prepare("SELECT action,username FROM edits ORDER BY action,username")
        .unwrap();
    let changes = statement
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        changes,
        [
            ("delete".into(), HISTORY.into()),
            ("insert".into(), "new".into()),
            ("update".into(), CHAT.into()),
        ]
    );
    let reopened = settings::load(data.path()).unwrap();
    assert_eq!(reopened.sync.cursors[ACCOUNT][CHAT], cursor(8));
    assert_eq!(reopened.sync.cursors[ACCOUNT]["new"], cursor(1));
    assert!(reopened.sync.initial_progress[ACCOUNT].is_empty());
    assert_eq!(reopened.upload_queue[0].status, "completed");
}

#[test]
fn owner_switch_and_jobs_commit_together_or_not_at_all() {
    let data = tempfile::tempdir().unwrap();
    let conn = v1(data.path(), fixture());
    let first = settings::update(data.path(), |s| {
        s.sync.cursors.insert(
            "neighbor".into(),
            HashMap::from([(CHAT.into(), cursor(10))]),
        );
        Ok(())
    })
    .unwrap();
    let switch = |s: &mut AppSettings| {
        s.sync.activate_owner(&owner(2));
        s.sync
            .cursors
            .entry(ACCOUNT.into())
            .or_default()
            .insert(CHAT.into(), cursor(3));
        s.upload_queue[0].status = "completed".into();
        Ok(())
    };
    abort_upload_write(&conn);
    assert!(settings::update(data.path(), switch)
        .unwrap_err()
        .contains("fixture stopped job write"));
    let unchanged = settings::load(data.path()).unwrap();
    assert_eq!(
        serde_json::to_value(unchanged).unwrap(),
        serde_json::to_value(&first).unwrap()
    );

    conn.execute_batch("DROP TRIGGER abort_job_write").unwrap();
    settings::update(data.path(), switch).unwrap();
    let reopened = settings::load(data.path()).unwrap();
    assert_eq!(reopened.sync.owners[ACCOUNT], owner(2));
    assert!(reopened.sync.initial_progress.get(ACCOUNT).is_none());
    assert_eq!(reopened.sync.cursors[ACCOUNT][CHAT], cursor(3));
    assert_eq!(reopened.sync.cursors["neighbor"][CHAT], cursor(10));
    assert_eq!(
        reopened.sync.cursors_for_owner(&owner(1)).unwrap()[CHAT],
        cursor(7)
    );
    assert_eq!(reopened.upload_queue[0].owner.as_ref(), Some(&owner(1)));
    assert_eq!(reopened.upload_queue[0].status, "completed");

    settings::update(data.path(), |s| {
        s.sync.activate_owner(&owner(1));
        Ok(())
    })
    .unwrap();
    let restored = settings::load(data.path()).unwrap();
    assert_eq!(restored.sync.cursors[ACCOUNT][CHAT], cursor(7));
    assert_eq!(
        restored.sync.initial_progress[ACCOUNT][HISTORY]
            .position
            .local_id,
        4
    );
    assert_eq!(
        restored.sync.cursors_for_owner(&owner(2)).unwrap()[CHAT],
        cursor(3)
    );
}

#[test]
fn incompatible_store_does_not_fall_back_to_legacy_json_or_reinitialize() {
    let data = tempfile::tempdir().unwrap();
    let before = fixture();
    let conn = v1(data.path(), before.clone());
    let json = serde_json::to_vec(&before).unwrap();
    fs::write(settings::path(data.path()), &json).unwrap();
    for unsupported in [99, 0] {
        conn.pragma_update(None, "user_version", unsupported)
            .unwrap();
        assert!(settings::load(data.path()).is_err());
        assert!(settings::update(data.path(), |_| panic!("must not mutate a fallback")).is_err());
        assert_eq!(version(&conn), unsupported);
        assert_eq!(fs::read(settings::path(data.path())).unwrap(), json);
    }
}

#[test]
fn missing_progress_or_a_manually_reset_version_fails_closed_even_with_a_json_mirror() {
    let data = tempfile::tempdir().unwrap();
    let conn = v1(data.path(), fixture());
    settings::update(data.path(), |_| Ok(())).unwrap();
    assert!(settings::path(data.path()).exists());
    conn.pragma_update(None, "user_version", 1).unwrap();
    assert!(settings::load(data.path()).is_err());
    assert!(settings::load_policy(data.path()).is_err());
    conn.pragma_update(None, "user_version", 2).unwrap();
    conn.execute("DELETE FROM sync_progress WHERE username=?1", [CHAT])
        .unwrap();
    assert!(settings::load(data.path()).is_err());
    assert!(settings::load_policy(data.path()).is_err());
}

#[test]
fn policy_reads_preserve_legacy_scope_and_skip_decoding_v2_progress_and_jobs() {
    let data = tempfile::tempdir().unwrap();
    let before = fixture();
    let check = || {
        let policy = settings::load_policy(data.path()).unwrap();
        assert_eq!(policy.revisions(ACCOUNT), (3, 0));
        assert_eq!(policy.bound_owner(ACCOUNT), Some(&owner(1)));
        assert!(policy.connectors().wechat_enabled);
        assert_eq!(policy.browse_names(ACCOUNT), [CHAT, HISTORY]);
    };
    fs::write(
        settings::path(data.path()),
        serde_json::to_vec(&before).unwrap(),
    )
    .unwrap();
    check();
    let conn = v1(data.path(), before);
    check();
    settings::update(data.path(), |_| Ok(())).unwrap();
    // This policy-only consumer may check presence/context, not claim coverage.
    conn.execute_batch(
        "UPDATE uploads SET body='invalid'; UPDATE sync_progress SET body='invalid';",
    )
    .unwrap();
    assert!(settings::load(data.path()).is_err());
    check();
}

#[test]
fn large_scope_display_reads_revision_and_active_upload_without_progress_hydration() {
    let data = tempfile::tempdir().unwrap();
    let mut before = fixture();
    before.chat.allowed_usernames.insert(
        "large-fixture".into(),
        (0..30_000).map(|i| format!("chat-{i}")).collect(),
    );
    let conn = v1(data.path(), before);
    settings::update(data.path(), |_| Ok(())).unwrap();
    assert_eq!(version(&conn), 2);
    conn.execute("UPDATE sync_progress SET body='invalid'", [])
        .unwrap();
    let display = super::chat_display(data.path()).unwrap().unwrap();
    assert_eq!(display["user_settings_revision"], 3);
    assert_eq!(display["has_active_uploads"], true);
    assert_eq!(
        display["chat"]["allowed_usernames"]["large-fixture"]
            .as_array()
            .unwrap()
            .len(),
        30_000
    );
    assert!(settings::load(data.path()).is_err());
    conn.execute(
        "UPDATE uploads SET body=json_set(body,'$.status','completed')",
        [],
    )
    .unwrap();
    assert_eq!(
        super::chat_display(data.path()).unwrap().unwrap()["has_active_uploads"],
        false
    );
}

#[test]
fn ordinary_profile_remains_legacy_compatible_until_large_scope_and_never_downgrades() {
    let data = tempfile::tempdir().unwrap();
    let mut ordinary = fixture();
    ordinary.chat.allowed_usernames.remove("large-fixture");
    let conn = v1(data.path(), ordinary.clone());
    settings::save(data.path(), &ordinary).unwrap();
    assert_eq!(version(&conn), 1);
    let text: String = conn
        .query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))
        .unwrap();
    let state: AppSettings = serde_json::from_str(&text).unwrap();
    assert_eq!(state.sync.cursors[ACCOUNT][CHAT], cursor(7));
    settings::update(data.path(), |s| {
        s.chat.allowed_usernames.insert(
            "large-fixture".into(),
            (0..1001).map(|i| format!("chat-{i}")).collect(),
        );
        Ok(())
    })
    .unwrap();
    assert_migrated(&conn);
    settings::update(data.path(), |s| {
        s.chat.allowed_usernames.remove("large-fixture");
        Ok(())
    })
    .unwrap();
    assert_migrated(&conn);
    assert_eq!(
        settings::load(data.path()).unwrap().sync.cursors[ACCOUNT][CHAT],
        cursor(7)
    );
}
