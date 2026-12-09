use super::*;
use diagnostics::wechat_backup::{Check, Trigger};
use task_runtime::WechatBackupRecovery::{Blocked, Resumed, Unchanged};

#[test]
fn wechat_diagnostic_identifies_the_gate_blocker_without_exporting_raw_outcomes() {
    let temp = tempfile::tempdir().unwrap();
    let account = "private-fixture-account";
    let outcome = |rel: &str, status: &str, failure| DecryptOutcome {
        account: account.into(),
        rel: rel.into(),
        status: status.into(),
        pages: 0,
        failed_page: None,
        error: Some("private-fixture-error-with-secret-key".into()),
        wal: None,
        output: Some("/private-fixture-cache-path".into()),
        failure,
    };
    let mut outcomes = vec![
        outcome("session/session.db", "ok", None),
        outcome("message/message_2.db", "cached", None),
        outcome(
            "message/message_fts.db",
            "no-key",
            Some(decrypt::ReadFailure::KeyMissing),
        ),
    ];
    let mut check = Check::new(Trigger::Background);
    assert!(matches!(
        task_runtime::verify_wechat_backup_read(account, None, &outcomes, Some(&mut check)),
        Err(task_runtime::WechatBackupReadError::Key(_))
    ));
    check.record(temp.path());

    let mut check = Check::new(Trigger::Background);
    assert!(matches!(
        task_runtime::verify_wechat_backup_read(
            account,
            Some("message/message_fts.db"),
            &outcomes[..2],
            Some(&mut check),
        ),
        Err(task_runtime::WechatBackupReadError::Read(_))
    ));
    check.record(temp.path());

    outcomes.push(outcome(
        "message/private-fixture-file.db",
        "failed",
        Some(decrypt::ReadFailure::Wal),
    ));
    let mut check = Check::new(Trigger::Background);
    assert!(matches!(
        task_runtime::verify_wechat_backup_read(account, None, &outcomes, Some(&mut check)),
        Err(task_runtime::WechatBackupReadError::Read(_))
    ));
    check.record(temp.path());

    let snapshot = diagnostics::snapshot(temp.path(), 0);
    let lines = snapshot["lines"].as_array().unwrap();
    let results: Vec<serde_json::Value> = lines
        .iter()
        .map(|line| {
            let line = line.as_str().unwrap();
            assert!(!line.contains("private-fixture"));
            assert!(!line.contains("message_fts.db"));
            let (_, body) = line.split_once("\twechat.backup_check\t").unwrap();
            serde_json::from_str(body).unwrap()
        })
        .collect();
    let index = results
        .iter()
        .find(|r| {
            r["read"]["blocker"]["reason"] == "database"
                && r["read"]["blocker"]["database"]["kind"] == "search_index"
        })
        .unwrap();
    assert_eq!(index["read"]["session_readable"], true);
    assert_eq!(index["read"]["readable_message_shards"], 1);
    assert_eq!(index["read"]["blocker"]["failure"]["reason"], "key_missing");
    let read = results
        .iter()
        .find(|r| r["read"]["blocker"]["database"]["kind"] == "other")
        .unwrap();
    assert_eq!(read["read"]["blocker"]["failure"]["reason"], "wal");
    assert_ne!(index["check_id"], read["check_id"]);
    let missing = results
        .iter()
        .find(|r| r["read"]["blocker"]["reason"] == "previous_database_missing")
        .unwrap();
    assert_eq!(
        missing["read"]["blocker"]["database"]["kind"],
        "search_index"
    );
    assert_eq!(missing["read"]["readable_message_shards"], 1);
}

#[test]
fn verified_wechat_keys_resume_only_the_affected_backup_from_its_cursor() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path();
    let owner = identity(data, 1);
    let now = Local::now();
    let last_run = now.to_rfc3339();
    let message_db = "message/message_0.db";
    let session_db = "session/session.db";
    let wa_account = "123@s.whatsapp.net";
    let cursor = settings::SyncCursor {
        time: 100,
        local_id: 2,
        boundary_count: Some(1),
    };
    let original = settings::update(data, |value| {
        value.backup.mode = "interval".into();
        value.chat.sync_interval_seconds = 1800;
        value.sync.cursors.insert(
            owner.account_id.clone(),
            HashMap::from([("chat".to_owned(), cursor)]),
        );
        value.runtime.sources.insert(
            owner.account_id.clone(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                completed: true,
                acknowledged: Some(serde_json::json!({})),
                last_run_at: Some(last_run.clone()),
                ..Default::default()
            },
        );
        value.runtime.sources.insert(
            wa_account.into(),
            config_runtime::Source {
                last_error: Some("independent source error".into()),
                ..Default::default()
            },
        );
        Ok(())
    })
    .unwrap();
    assert!(!task_runtime::source_needs_execution(
        &original, &owner, now, false
    ));

    let outcome = |rel: &str, status: &str| DecryptOutcome {
        account: owner.account_id.clone(),
        rel: rel.into(),
        status: status.into(),
        pages: 1,
        failed_page: None,
        error: None,
        wal: None,
        output: None,
        failure: None,
    };
    let verified = [
        outcome(session_db, "ok"),
        outcome(message_db, "cached"),
        outcome("message/message_resource.db", "ok"),
        outcome("head_image/head_image.db", "no-key"),
    ];
    let key_failure = Err(task_runtime::SourceTickError::WechatKey {
        database: message_db.into(),
        authorization_required: true,
        detail: "微信数据库认证失败，需要更新有效授权后才能继续完整备份。".into(),
    });
    let last_check = || {
        let snapshot = diagnostics::snapshot(data, 0);
        let payload = snapshot["lines"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .filter_map(serde_json::Value::as_str)
            .find_map(|line| {
                line.split_once("\twechat.backup_check\t")
                    .map(|(_, body)| body)
            })
            .expect("the feedback snapshot should explain the persisted backup decision");
        serde_json::from_str::<serde_json::Value>(payload).unwrap()
    };
    let record = |result: &Result<(), task_runtime::SourceTickError>| {
        task_runtime::record_source_result(
            data,
            &owner,
            original.user_settings_revision,
            false,
            result,
            Some(Check::new(Trigger::Background)),
        )
        .unwrap();
        settings::load(data).unwrap()
    };
    let first = record(&key_failure);
    let source = &first.runtime.sources[&owner.account_id];
    assert_eq!(last_check()["state_after"]["pause"], "observed");
    assert!(!task_runtime::wechat_backup_needs_keys(
        &owner.account_id,
        source
    ));
    assert!(source.retry_after.is_some());
    assert!(
        task_runtime::source_needs_execution(&first, &owner, now, false),
        "retry without waiting for the regular interval"
    );
    assert!(
        matches!(
            task_runtime::resume_wechat_backup(data, &owner, &verified, None).unwrap(),
            Resumed
        ),
        "the next successful read should recover without user action"
    );
    settings::update(data, |value| {
        value
            .runtime
            .sources
            .get_mut(&owner.account_id)
            .unwrap()
            .key_recovery_pending = false;
        Ok(())
    })
    .unwrap();

    record(&key_failure);
    let read_failure = record(&Err(task_runtime::SourceTickError::Backup(
        "temporary read error".into(),
    )));
    assert!(!task_runtime::wechat_backup_needs_keys(
        &owner.account_id,
        &read_failure.runtime.sources[&owner.account_id]
    ));
    let first_again = record(&key_failure);
    assert!(!task_runtime::wechat_backup_needs_keys(
        &owner.account_id,
        &first_again.runtime.sources[&owner.account_id]
    ));
    let blocked = record(&key_failure);
    let source = &blocked.runtime.sources[&owner.account_id];
    let log = last_check();
    assert_eq!(log["state_before"]["pause"], "observed");
    assert_eq!(log["state_after"]["pause"], "confirmed");
    assert!(log["state_after"]["retry_at_ms"].is_i64());
    assert!(task_runtime::wechat_backup_needs_keys(
        &owner.account_id,
        source
    ));
    let blocked_after_read_error = record(&Err(task_runtime::SourceTickError::Backup(
        "temporary read error after confirmation".into(),
    )));
    let source = &blocked_after_read_error.runtime.sources[&owner.account_id];
    assert!(
        task_runtime::wechat_backup_needs_keys(&owner.account_id, source),
        "a temporary read failure must retain an already-confirmed recovery action"
    );
    let retry_after = source.retry_after.clone();
    let later_shard = "message/message_1.db";
    for invalid in [
        vec![],
        vec![outcome(message_db, "ok")],
        vec![
            outcome(session_db, "ok"),
            outcome(message_db, "ok"),
            outcome(later_shard, "no-key"),
        ],
        vec![outcome(session_db, "ok"), outcome(message_db, "failed")],
        vec![
            outcome(session_db, "ok"),
            outcome(message_db, "ok"),
            outcome("message/media_0.db", "failed"),
        ],
    ] {
        assert!(matches!(
            task_runtime::resume_wechat_backup(data, &owner, &invalid, None).unwrap(),
            Blocked(_)
        ));
    }
    let mixed = [
        outcome(session_db, "ok"),
        outcome(message_db, "no-key"),
        outcome(later_shard, "failed"),
    ];
    assert!(matches!(
        task_runtime::verify_wechat_backup_read(&owner.account_id, Some(message_db), &mixed, None),
        Err(task_runtime::WechatBackupReadError::Read(_))
    ));
    assert_eq!(
        settings::load(data).unwrap().runtime.sources[&owner.account_id].retry_after,
        retry_after
    );
    assert_eq!(
        serde_json::to_value(&settings::load(data).unwrap().sync.cursors).unwrap(),
        serde_json::to_value(&original.sync.cursors).unwrap()
    );
    let other = settings::UploadOwner {
        user_id: 2,
        ..owner.clone()
    };
    assert!(matches!(
        task_runtime::resume_wechat_backup(data, &other, &verified, None).unwrap(),
        Unchanged
    ));
    let mut check = Check::new(Trigger::Refresh);
    assert!(matches!(
        task_runtime::resume_wechat_backup(data, &owner, &verified, Some(&mut check)).unwrap(),
        Resumed
    ));
    check.record(data);
    assert_eq!(last_check()["state_after"]["pause"], "none");
    assert!(matches!(
        task_runtime::resume_wechat_backup(data, &owner, &verified, None).unwrap(),
        Unchanged
    ));

    // An error from a scan that started before key recovery must not reapply backoff.
    record(&key_failure);
    assert_eq!(last_check()["state_write"], "unchanged");
    assert!(last_check()["state_after"].is_null());
    let mut resumed = settings::load(data).unwrap();
    let source = &resumed.runtime.sources[&owner.account_id];
    assert!(source.key_recovery_pending);
    assert_eq!(source.failures, 0);
    assert!(source.retry_after.is_none());
    assert!(source.last_error.is_none());
    assert_eq!(source.last_run_at.as_deref(), Some(last_run.as_str()));
    assert_eq!(
        resumed.runtime.sources[wa_account].last_error.as_deref(),
        Some("independent source error")
    );
    assert_eq!(
        serde_json::to_value(&resumed.sync.cursors).unwrap(),
        serde_json::to_value(&original.sync.cursors).unwrap()
    );
    assert!(task_runtime::source_needs_execution(
        &resumed, &owner, now, false
    ));
    let cache = decrypt::cache_dir(data, &owner.account_id);
    fs::create_dir_all(cache.join("message")).unwrap();
    let conn = rusqlite::Connection::open(cache.join("message/message_0.db")).unwrap();
    let table = format!("Msg_{}", query::md5_hex("chat"));
    conn.execute_batch(&format!(
        "CREATE TABLE {table}(local_id INTEGER,server_id INTEGER,create_time INTEGER,message_content TEXT,local_type INTEGER);
         INSERT INTO {table} VALUES(2,2,100,'already uploaded',1),(3,3,101,'still pending',1);"
    ))
    .unwrap();
    let job = plan_automatic_batch(data, &resumed, &owner, &["chat".into()])
        .unwrap()
        .unwrap();
    let messages = &job.scope.as_ref().unwrap().message_selection["chat"];
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].local_id, 3);

    resumed.backup.window_enabled = true;
    resumed.backup.days.clear();
    assert!(!task_runtime::source_needs_execution(
        &resumed, &owner, now, false
    ));
    resumed.backup.window_enabled = false;
    resumed.backup.mode = "manual".into();
    assert!(!task_runtime::source_needs_execution(
        &resumed, &owner, now, false
    ));
}

#[test]
fn previously_failed_shard_must_reappear_before_backup_can_resume() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path();
    let owner = identity(data, 1);
    let missing = "message/message_1.db";
    let original = settings::update(data, |value| {
        value.runtime.sources.insert(
            owner.account_id.clone(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                completed: true,
                acknowledged: Some(serde_json::json!({})),
                wechat_key_failure: Some(config_runtime::WechatKeyFailure {
                    database: missing.into(),
                    confirmed: true,
                    interrupted: false,
                    authorization_required: true,
                }),
                ..Default::default()
            },
        );
        Ok(())
    })
    .unwrap();
    let outcome = |rel: &str| DecryptOutcome {
        account: owner.account_id.clone(),
        rel: rel.into(),
        status: "ok".into(),
        pages: 1,
        failed_page: None,
        error: None,
        wal: None,
        output: None,
        failure: None,
    };
    let partial = [
        outcome("session/session.db"),
        outcome("message/message_0.db"),
    ];
    // This is the read gate used before the scheduler plans a new batch.
    let result =
        task_runtime::verify_wechat_backup_read(&owner.account_id, Some(missing), &partial, None);
    let Err(task_runtime::WechatBackupReadError::Read(error)) = result else {
        panic!("partial discovery must not be accepted as recovered");
    };
    task_runtime::record_source_result(
        data,
        &owner,
        original.user_settings_revision,
        false,
        &Err(task_runtime::SourceTickError::Backup(error)),
        None,
    )
    .unwrap();
    let stored = settings::load(data).unwrap();
    let source = &stored.runtime.sources[&owner.account_id];
    assert_eq!(
        source.wechat_key_failure.as_ref().unwrap().database,
        missing
    );
    assert!(
        task_runtime::wechat_backup_needs_keys(&owner.account_id, source),
        "the recovery action stays available while a required shard is missing"
    );
    let blocked = || task_runtime::resume_wechat_backup(data, &owner, &partial, None).unwrap();
    assert!(matches!(
        blocked(),
        Blocked(task_runtime::WechatBackupReadError::Read(_))
    ));
    assert!(
        matches!(blocked(), Blocked(_)),
        "the next retry must not forget the missing shard"
    );
    assert!(!settings::load(data).unwrap().runtime.sources[&owner.account_id].key_recovery_pending);

    assert_eq!(
        settings::load(data).unwrap().settings_revision,
        stored.settings_revision
    );
    let complete = [
        partial[0].clone(),
        partial[1].clone(),
        outcome(missing),
        outcome("message/message_resource.db"),
    ];
    assert!(matches!(
        task_runtime::resume_wechat_backup(data, &owner, &complete, None).unwrap(),
        Resumed
    ));
}

#[test]
fn attachment_index_stays_required_and_a_long_pause_can_still_resume() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path();
    let owner = identity(data, 1);
    let cursor = settings::SyncCursor {
        time: 100,
        local_id: 2,
        boundary_count: Some(1),
    };
    let resource = "message/message_resource.db";
    settings::update(data, |value| {
        value.runtime.sources.insert(
            owner.account_id.clone(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                completed: true,
                acknowledged: Some(serde_json::json!({})),
                wechat_key_failure: Some(config_runtime::WechatKeyFailure {
                    database: resource.into(),
                    confirmed: true,
                    interrupted: false,
                    authorization_required: true,
                }),
                failures: 62,
                last_error: Some("paused".into()),
                retry_after: Some("2099-01-01T00:00:00Z".into()),
                ..Default::default()
            },
        );
        value
            .sync
            .cursors
            .insert(owner.account_id.clone(), HashMap::from([("chat".into(), cursor)]));
        Ok(())
    })
    .unwrap();
    let outcome = |rel: &str, status: &str| DecryptOutcome {
        account: owner.account_id.clone(),
        rel: rel.into(),
        status: status.into(),
        pages: 1,
        failed_page: None,
        error: None,
        wal: None,
        output: None,
        failure: None,
    };
    let blocked = [
        outcome("session/session.db", "ok"),
        outcome("message/message_0.db", "cached"),
        outcome(resource, "no-key"),
    ];
    assert!(matches!(
        task_runtime::verify_wechat_backup_read(&owner.account_id, Some(resource), &blocked, None),
        Err(task_runtime::WechatBackupReadError::Key(_))
    ));
    assert!(matches!(
        task_runtime::resume_wechat_backup(data, &owner, &blocked, None).unwrap(),
        Blocked(_)
    ));
    let paused = settings::load(data).unwrap();
    let source = &paused.runtime.sources[&owner.account_id];
    assert!(task_runtime::wechat_backup_needs_keys(&owner.account_id, source));
    assert_eq!(source.failures, 62);
    assert!(task_runtime::legacy_review_due(&owner.account_id, source));
    assert_eq!(paused.sync.cursors[&owner.account_id]["chat"].time, cursor.time);
    assert_eq!(task_runtime::retry_delay_seconds(62, true), 1800);
    assert_eq!(task_runtime::retry_delay_seconds(0, false), 5);
    assert_eq!(task_runtime::retry_delay_seconds(8, false), 300);

    let readable = [
        outcome("session/session.db", "ok"),
        outcome("message/message_0.db", "ok"),
        outcome(resource, "ok"),
    ];
    assert!(matches!(
        task_runtime::resume_wechat_backup(data, &owner, &readable, None).unwrap(),
        Resumed
    ));
    let resumed = settings::load(data).unwrap();
    let source = &resumed.runtime.sources[&owner.account_id];
    assert!(source.wechat_key_failure.is_none());
    assert_eq!(source.failures, 0);
    assert!(source.retry_after.is_none());
    assert_eq!(resumed.sync.cursors[&owner.account_id]["chat"].time, cursor.time);
}

#[test]
fn recovery_policy_matches_the_six_failure_classes() {
    use crate::wechat::decrypt::ReadFailure;
    use crate::wechat::resource_recovery::RecoveryReject;
    let temporary = [
        ReadFailure::FileMissing,
        ReadFailure::ShortRead,
        ReadFailure::ReadIo,
        ReadFailure::SourceChanged,
        ReadFailure::SnapshotIo,
        ReadFailure::Wal,
        ReadFailure::RecoveryKeyWrite,
    ];
    for failure in temporary {
        assert!(!task_runtime::retry_needs_authorization(Some(failure)));
        assert!(task_runtime::retry_delay_seconds(1, false) <= 300);
    }
    let invalid = [
        RecoveryReject::AuthorizationMissing,
        RecoveryReject::AuthorizationPermission,
        RecoveryReject::AuthorizationOwner,
        RecoveryReject::AuthorizationInvalid,
        RecoveryReject::AuthorizationMismatch,
        RecoveryReject::PageAuthFailed,
    ];
    for reason in invalid {
        let failure = ReadFailure::PageOneAuth {
            salt_changed: Some(true),
            recovery: Some(reason),
        };
        assert!(task_runtime::retry_needs_authorization(Some(failure)));
        assert_eq!(task_runtime::retry_delay_seconds(62, true), 1800);
    }
    let unreadable = ReadFailure::PageOneAuth {
        salt_changed: Some(true),
        recovery: Some(RecoveryReject::AuthorizationUnreadable),
    };
    assert!(!task_runtime::retry_needs_authorization(Some(unreadable)));
    assert_eq!(
        task_runtime::classify_recovery(Some(ReadFailure::PageOneAuth {
            salt_changed: Some(true),
            recovery: None,
        })),
        task_runtime::RecoveryKind::PersistentAuth
    );
    assert_eq!(
        task_runtime::classify_recovery(Some(ReadFailure::RecoveryKeyChanged)),
        task_runtime::RecoveryKind::Concurrent
    );
    assert_eq!(
        task_runtime::classify_recovery(Some(ReadFailure::PermissionDenied)),
        task_runtime::RecoveryKind::Read
    );
    assert!(task_runtime::retry_needs_authorization(Some(
        ReadFailure::KeyMissing
    )));
}

#[test]
fn saved_pause_without_new_fields_still_enters_recovery() {
    let raw = r#"{"failures":62,"retry_after":"2099-01-01T00:00:00Z","wechat_key_failure":{"database":"message/message_resource.db","confirmed":true}}"#;
    let source: config_runtime::Source = serde_json::from_str(raw).unwrap();
    assert_eq!(source.failures, 62);
    assert_eq!(source.recovery_review, 0);
    assert!(!source.recovery_requested);
    assert!(!source.full_backup_resumed);
    assert!(!source.wechat_key_failure.as_ref().unwrap().authorization_required);
    assert!(task_runtime::legacy_review_due("wxid_fixture", &source));
    assert!(task_runtime::recovery_check_due(
        "wxid_fixture",
        &source,
        chrono::Utc::now()
    ));
}

#[test]
fn immediate_retry_checks_the_database_while_upload_is_deferred() {
    let owner = settings::UploadOwner {
        account_id: "wxid_retry".into(),
        user_id: 1,
        device_id: "device".into(),
        space_id: "space".into(),
        base_url: "https://example.invalid".into(),
    };
    let mut source = config_runtime::Source {
        owner: Some(owner.clone()),
        completed: true,
        acknowledged: Some(serde_json::json!({})),
        wechat_key_failure: Some(config_runtime::WechatKeyFailure {
            database: "message/message_resource.db".into(),
            confirmed: true,
            interrupted: false,
            authorization_required: true,
        }),
        failures: 62,
        recovery_requested: true,
        retry_after: Some("2099-01-01T00:00:00Z".into()),
        ..Default::default()
    };
    let now = Local::now();
    let mut value = settings::AppSettings::default();
    value.backup.mode = "interval".into();
    value.backup.window_enabled = true;
    value.backup.days.clear();
    value.runtime.sources.insert(owner.account_id.clone(), source.clone());
    value.upload_queue.push(settings::UploadJob {
        id: "older-batch".into(),
        owner: Some(owner.clone()),
        account_id: owner.account_id.clone(),
        status: "processing".into(),
        message: "服务端处理中".into(),
        batch_id: Some(9),
        ..Default::default()
    });
    assert!(task_runtime::recovery_check_due(
        &owner.account_id,
        &source,
        chrono::Utc::now()
    ));
    assert!(
        !task_runtime::source_needs_execution(&value, &owner, now, false),
        "an older batch and a closed window defer upload, not the database check"
    );
    source.recovery_requested = false;
    source.recovery_review = task_runtime::RECOVERY_REVIEW;
    assert!(!task_runtime::recovery_check_due(
        &owner.account_id,
        &source,
        chrono::Utc::now()
    ));
}

#[test]
fn scheduler_follows_the_saved_retry_instead_of_waiting_thirty_seconds() {
    use std::collections::BTreeMap;
    use std::time::Duration;
    let now = chrono::Utc::now();
    let mut source = config_runtime::Source {
        wechat_key_failure: Some(config_runtime::WechatKeyFailure {
            database: "message/message_resource.db".into(),
            confirmed: true,
            interrupted: false,
            authorization_required: false,
        }),
        recovery_review: task_runtime::RECOVERY_REVIEW,
        ..Default::default()
    };
    let mut sources = BTreeMap::new();
    source.retry_after = Some((now + chrono::Duration::seconds(5)).to_rfc3339());
    sources.insert("wxid_delay".into(), source.clone());
    let five = task_runtime::scheduler_delay(&sources, now);
    assert!(five >= Duration::from_secs(4) && five <= Duration::from_secs(6));
    source.retry_after = Some((now + chrono::Duration::seconds(10)).to_rfc3339());
    sources.insert("wxid_delay".into(), source.clone());
    let ten = task_runtime::scheduler_delay(&sources, now);
    assert!(ten >= Duration::from_secs(9) && ten <= Duration::from_secs(11));
    source.retry_after = Some((now + chrono::Duration::seconds(1800)).to_rfc3339());
    sources.insert("wxid_delay".into(), source);
    let capped = task_runtime::scheduler_delay(&sources, now);
    assert!(capped <= Duration::from_secs(15));
    assert!(capped >= Duration::from_secs(14));
}

#[test]
fn database_replacement_wakes_once_until_the_debounce_window_passes() {
    use std::time::{Duration, Instant};
    let account = "wxid_replacement_fixture";
    let start = Instant::now();
    let current = |inode, salt: &str| {
        vec![("message/message_resource.db".into(), inode, salt.into())]
    };
    assert!(!task_runtime::note_database_replacement(
        account,
        &current(1, "salt-a"),
        start
    ));
    assert!(!task_runtime::note_database_replacement(
        account,
        &current(1, "salt-a"),
        start + Duration::from_secs(1)
    ));
    assert!(task_runtime::note_database_replacement(
        account,
        &current(2, "salt-b"),
        start + Duration::from_secs(1)
    ));
    assert!(!task_runtime::note_database_replacement(
        account,
        &current(3, "salt-c"),
        start + Duration::from_secs(2)
    ));
    assert!(task_runtime::note_database_replacement(
        account,
        &current(3, "salt-c"),
        start + Duration::from_secs(17)
    ));
}

#[test]
fn missing_attachment_index_keeps_the_pause_and_the_cursor() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path();
    let owner = identity(data, 4);
    let cursor = settings::SyncCursor {
        time: 80,
        local_id: 4,
        boundary_count: Some(1),
    };
    settings::update(data, |value| {
        value.runtime.sources.insert(
            owner.account_id.clone(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                completed: true,
                acknowledged: Some(serde_json::json!({})),
                wechat_key_failure: Some(config_runtime::WechatKeyFailure {
                    database: "message/message_resource.db".into(),
                    confirmed: true,
                    interrupted: false,
                    authorization_required: false,
                }),
                failures: 62,
                ..Default::default()
            },
        );
        value
            .sync
            .cursors
            .insert(owner.account_id.clone(), HashMap::from([("chat".into(), cursor)]));
        Ok(())
    })
    .unwrap();
    let outcome = |rel: &str| DecryptOutcome {
        account: owner.account_id.clone(),
        rel: rel.into(),
        status: "ok".into(),
        pages: 1,
        failed_page: None,
        error: None,
        wal: None,
        output: None,
        failure: None,
    };
    let without_index = [
        outcome("session/session.db"),
        outcome("message/message_0.db"),
    ];
    assert!(matches!(
        task_runtime::verify_wechat_backup_read(
            &owner.account_id,
            Some("message/message_resource.db"),
            &without_index,
            None
        ),
        Err(task_runtime::WechatBackupReadError::Read(_))
    ));
    assert!(matches!(
        task_runtime::resume_wechat_backup(data, &owner, &without_index, None).unwrap(),
        Blocked(_)
    ));
    let paused = settings::load(data).unwrap();
    let source = &paused.runtime.sources[&owner.account_id];
    assert!(source.wechat_key_failure.is_some());
    assert_eq!(source.failures, 62);
    assert_eq!(paused.sync.cursors[&owner.account_id]["chat"].local_id, 4);
    let mut indexed = without_index.to_vec();
    indexed.push(outcome("message/message_resource.db"));
    assert!(matches!(
        task_runtime::resume_wechat_backup(data, &owner, &indexed, None).unwrap(),
        Resumed
    ));
    let resumed = settings::load(data).unwrap();
    assert!(resumed.runtime.sources[&owner.account_id]
        .wechat_key_failure
        .is_none());
    assert!(resumed.runtime.sources[&owner.account_id].key_recovery_pending);
    assert_eq!(resumed.sync.cursors[&owner.account_id]["chat"].local_id, 4);
}

#[test]
fn undiscovered_attachment_index_does_not_block_readable_chats() {
    let account = "wxid_index";
    let outcome = |rel: &str, status: &str| DecryptOutcome {
        account: account.into(),
        rel: rel.into(),
        status: status.into(),
        pages: 1,
        failed_page: None,
        error: None,
        wal: None,
        output: None,
        failure: None,
    };
    let chats = [
        outcome("session/session.db", "ok"),
        outcome("message/message_0.db", "cached"),
    ];
    assert!(task_runtime::verify_wechat_backup_read(account, None, &chats, None).is_ok());
    let mut missing_key = chats.to_vec();
    missing_key.push(outcome("message/message_resource.db", "no-key"));
    assert!(matches!(
        task_runtime::verify_wechat_backup_read(account, None, &missing_key, None),
        Err(task_runtime::WechatBackupReadError::Key(_))
    ));
    let mut unreadable = chats.to_vec();
    unreadable.push(outcome("message/message_resource.db", "failed"));
    assert!(matches!(
        task_runtime::verify_wechat_backup_read(account, None, &unreadable, None),
        Err(task_runtime::WechatBackupReadError::Read(_))
    ));
}

#[test]
fn recovered_database_is_not_a_completed_backup_until_the_server_stores_it() {
    let mut source = config_runtime::Source {
        recovery_hold: true,
        ..Default::default()
    };
    assert_eq!(task_runtime::recovery_phase("wx", &source), "recovered");
    task_runtime::note_confirmed_backup(&mut source, "text", 3);
    assert!(!source.full_backup_resumed);
    assert_eq!(task_runtime::recovery_phase("wx", &source), "idle");
    source.recovery_hold = true;
    task_runtime::note_confirmed_backup(&mut source, "images", 0);
    assert!(!source.full_backup_resumed);
    source.recovery_hold = true;
    task_runtime::note_confirmed_backup(&mut source, "images", 4);
    assert!(source.full_backup_resumed);
    assert_eq!(task_runtime::recovery_phase("wx", &source), "backup_succeeded");
    source.full_backup_resumed = false;
    task_runtime::note_confirmed_backup(&mut source, "all", 9);
    assert!(!source.full_backup_resumed);
}

#[test]
fn paused_backup_can_still_request_a_database_check() {
    let owner = settings::UploadOwner {
        account_id: "wxid_paused".into(),
        user_id: 1,
        device_id: "device".into(),
        space_id: "space".into(),
        base_url: "https://example.invalid".into(),
    };
    let mut value = settings::AppSettings::default();
    value.runtime.paused = true;
    value.runtime.pending.push(config_runtime::Mutation {
        owner: owner.clone(),
        body: serde_json::json!({}),
    });
    value.runtime.sources.insert(
        owner.account_id.clone(),
        config_runtime::Source {
            owner: Some(owner.clone()),
            completed: true,
            acknowledged: Some(serde_json::json!({})),
            wechat_key_failure: Some(config_runtime::WechatKeyFailure {
                database: "message/message_resource.db".into(),
                confirmed: true,
                interrupted: false,
                authorization_required: true,
            }),
            recovery_requested: true,
            ..Default::default()
        },
    );
    assert!(config_runtime::database_check_allowed(&value, &owner));
    assert!(!config_runtime::ready(&value, &owner));
    let source = &value.runtime.sources[&owner.account_id];
    assert!(task_runtime::recovery_check_due(
        &owner.account_id,
        source,
        chrono::Utc::now()
    ));
}

#[test]
fn acceptance_checklist_covers_replacement_retry_backlog_and_normal_backup() {
    use crate::wechat::decrypt::ReadFailure;
    use crate::wechat::resource_recovery::RecoveryReject;
    use std::time::{Duration, Instant};
    let salt_auth = ReadFailure::PageOneAuth {
        salt_changed: Some(true),
        recovery: Some(RecoveryReject::PageAuthFailed),
    };
    assert_eq!(
        task_runtime::classify_recovery(Some(salt_auth)),
        task_runtime::RecoveryKind::Authorization
    );
    assert_eq!(
        task_runtime::recovery_detail(task_runtime::RecoveryKind::Authorization),
        "微信数据库认证失败，需要更新有效授权后才能继续完整备份。"
    );
    let file_change = task_runtime::recovery_detail(task_runtime::classify_recovery(Some(
        ReadFailure::SourceChanged,
    )));
    assert_eq!(file_change, "微信数据库文件正在变化，将自动重试。");
    assert_ne!(
        file_change,
        task_runtime::recovery_detail(task_runtime::RecoveryKind::Authorization)
    );

    let temp = tempfile::tempdir().unwrap();
    let data = temp.path();
    let owner = identity(data, 1);
    let neighbor = settings::UploadOwner {
        account_id: "wxid_neighbor".into(),
        ..owner.clone()
    };
    let whatsapp = "123@s.whatsapp.net";
    let resource = "message/message_resource.db";
    let cursor = settings::SyncCursor {
        time: 100,
        local_id: 2,
        boundary_count: Some(1),
    };
    let now = Local::now();
    settings::update(data, |value| {
        value.backup.mode = "interval".into();
        value.chat.sync_interval_seconds = 1800;
        value.runtime.sources.insert(
            owner.account_id.clone(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                completed: true,
                acknowledged: Some(serde_json::json!({})),
                wechat_key_failure: Some(config_runtime::WechatKeyFailure {
                    database: resource.into(),
                    confirmed: true,
                    interrupted: false,
                    authorization_required: true,
                }),
                failures: 62,
                last_error: Some("paused".into()),
                retry_after: Some("2099-01-01T00:00:00Z".into()),
                ..Default::default()
            },
        );
        value.runtime.sources.insert(
            neighbor.account_id.clone(),
            config_runtime::Source {
                owner: Some(neighbor.clone()),
                completed: true,
                acknowledged: Some(serde_json::json!({})),
                last_run_at: Some(now.to_rfc3339()),
                ..Default::default()
            },
        );
        value.runtime.sources.insert(
            whatsapp.into(),
            config_runtime::Source {
                last_error: Some("independent source error".into()),
                ..Default::default()
            },
        );
        value.sync.cursors.insert(
            owner.account_id.clone(),
            HashMap::from([("chat".into(), cursor)]),
        );
        value.sync.cursors.insert(
            neighbor.account_id.clone(),
            HashMap::from([("chat".into(), cursor)]),
        );
        Ok(())
    })
    .unwrap();
    let outcome = |rel: &str, status: &str| DecryptOutcome {
        account: owner.account_id.clone(),
        rel: rel.into(),
        status: status.into(),
        pages: 1,
        failed_page: None,
        error: None,
        wal: None,
        output: None,
        failure: None,
    };
    let blocked = [
        outcome("session/session.db", "ok"),
        outcome("message/message_0.db", "ok"),
        outcome(resource, "no-key"),
    ];
    let paused = settings::load(data).unwrap();
    let source = &paused.runtime.sources[&owner.account_id];
    assert!(task_runtime::legacy_review_due(&owner.account_id, source));
    assert!(task_runtime::recovery_check_due(
        &owner.account_id,
        source,
        chrono::Utc::now()
    ));
    assert!(matches!(
        task_runtime::resume_wechat_backup(data, &owner, &blocked, None).unwrap(),
        Blocked(_)
    ));
    let still = settings::load(data).unwrap();
    assert_eq!(still.runtime.sources[&owner.account_id].failures, 62);
    assert_eq!(still.sync.cursors[&owner.account_id]["chat"].local_id, 2);

    let revision = still.user_settings_revision;
    let auth = task_runtime::SourceTickError::WechatKey {
        database: resource.into(),
        authorization_required: true,
        detail: task_runtime::recovery_detail(task_runtime::RecoveryKind::Authorization).into(),
    };
    task_runtime::record_source_result(data, &owner, revision, false, &Err(auth), None).unwrap();
    let changed = task_runtime::SourceTickError::WechatKey {
        database: resource.into(),
        authorization_required: false,
        detail: file_change.into(),
    };
    let revision = settings::load(data).unwrap().user_settings_revision;
    task_runtime::record_source_result(data, &owner, revision, false, &Err(changed), None).unwrap();
    let recorded = settings::load(data).unwrap();
    assert_eq!(
        recorded.runtime.sources[&owner.account_id].last_error.as_deref(),
        Some(file_change)
    );
    assert!(recorded.runtime.sources[&owner.account_id]
        .wechat_key_failure
        .is_some());
    assert_eq!(
        recorded.runtime.sources[whatsapp].last_error.as_deref(),
        Some("independent source error")
    );
    assert!(recorded.runtime.sources[&neighbor.account_id]
        .wechat_key_failure
        .is_none());
    assert!(!task_runtime::source_needs_execution(
        &recorded, &neighbor, now, false
    ));

    let watch = "wxid_accept_replace";
    let start = Instant::now();
    let files = |inode, salt: &str| vec![(resource.to_string(), inode, salt.to_string())];
    assert!(!task_runtime::note_database_replacement(
        watch,
        &files(7, "salt-old"),
        start
    ));
    assert!(task_runtime::note_database_replacement(
        watch,
        &files(8, "salt-new"),
        start + Duration::from_secs(1)
    ));
    settings::update(data, |value| {
        let source = value.runtime.sources.get_mut(&owner.account_id).unwrap();
        task_runtime::request_replacement_recheck(source);
        Ok(())
    })
    .unwrap();
    let replaced = settings::load(data).unwrap();
    let source = &replaced.runtime.sources[&owner.account_id];
    assert!(source.recovery_requested);
    assert!(source.retry_after.is_none());
    assert!(source.wechat_key_failure.is_some());
    assert!(task_runtime::recovery_check_due(
        &owner.account_id,
        source,
        chrono::Utc::now()
    ));

    settings::update(data, |value| {
        let source = value.runtime.sources.get_mut(&owner.account_id).unwrap();
        source.retry_after = Some("2099-01-01T00:00:00Z".into());
        source.recovery_requested = false;
        source.full_backup_resumed = true;
        task_runtime::request_user_retry(source)?;
        assert!(task_runtime::request_user_retry(
            value.runtime.sources.get_mut(&neighbor.account_id).unwrap()
        )
        .is_err());
        Ok(())
    })
    .unwrap();
    let mut asked = settings::load(data).unwrap();
    let source = &asked.runtime.sources[&owner.account_id];
    assert_eq!(task_runtime::recovery_phase(&owner.account_id, source), "submitted");
    assert!(source.wechat_key_failure.is_some());
    assert!(!source.full_backup_resumed);
    assert!(source.retry_after.is_none());
    assert!(task_runtime::recovery_check_due(
        &owner.account_id,
        source,
        chrono::Utc::now()
    ));
    asked.backup.window_enabled = true;
    asked.backup.days.clear();
    assert!(!task_runtime::source_needs_execution(
        &asked, &owner, now, false
    ));

    let readable = [
        outcome("session/session.db", "ok"),
        outcome("message/message_0.db", "ok"),
        outcome(resource, "ok"),
    ];
    assert!(matches!(
        task_runtime::resume_wechat_backup(data, &owner, &readable, None).unwrap(),
        Resumed
    ));
    settings::update(data, |value| {
        task_runtime::finish_recovery_request(
            value.runtime.sources.get_mut(&owner.account_id).unwrap(),
        );
        Ok(())
    })
    .unwrap();
    let resumed = settings::load(data).unwrap();
    let source = &resumed.runtime.sources[&owner.account_id];
    assert!(source.wechat_key_failure.is_none());
    assert_eq!(source.failures, 0);
    assert!(source.key_recovery_pending);
    assert!(!source.full_backup_resumed);
    assert_eq!(task_runtime::recovery_phase(&owner.account_id, source), "recovered");
    assert_eq!(resumed.sync.cursors[&owner.account_id]["chat"].local_id, 2);
    assert_eq!(resumed.sync.cursors[&neighbor.account_id]["chat"].local_id, 2);
    assert!(task_runtime::source_needs_execution(
        &resumed, &owner, now, false
    ));
    assert!(!task_runtime::source_needs_execution(
        &resumed, &neighbor, now, false
    ));

    let cache = decrypt::cache_dir(data, &owner.account_id);
    fs::create_dir_all(cache.join("message")).unwrap();
    let conn = rusqlite::Connection::open(cache.join("message/message_0.db")).unwrap();
    let table = format!("Msg_{}", query::md5_hex("chat"));
    conn.execute_batch(&format!(
        "CREATE TABLE {table}(local_id INTEGER,server_id INTEGER,create_time INTEGER,message_content TEXT,local_type INTEGER);
         INSERT INTO {table} VALUES(2,2,100,'already uploaded',1),(3,3,101,'pending text',1),(4,4,102,'pending image',3),(5,5,103,'pending file',49);"
    ))
    .unwrap();
    let job = plan_automatic_batch(data, &resumed, &owner, &["chat".into()])
        .unwrap()
        .unwrap();
    let messages = &job.scope.as_ref().unwrap().message_selection["chat"];
    assert_eq!(
        messages.iter().map(|item| item.local_id).collect::<Vec<_>>(),
        vec![3, 4, 5]
    );
    let mut succeeded = source.clone();
    task_runtime::note_confirmed_backup(&mut succeeded, &resumed.backup.attachments, 3);
    assert!(succeeded.full_backup_resumed);
    assert_eq!(
        task_runtime::recovery_phase(&owner.account_id, &succeeded),
        "backup_succeeded"
    );
    let neighbor_chats = [
        DecryptOutcome {
            account: neighbor.account_id.clone(),
            ..outcome("session/session.db", "ok")
        },
        DecryptOutcome {
            account: neighbor.account_id.clone(),
            ..outcome("message/message_0.db", "ok")
        },
    ];
    assert!(task_runtime::verify_wechat_backup_read(
        &neighbor.account_id,
        None,
        &neighbor_chats,
        None
    )
    .is_ok());
}
