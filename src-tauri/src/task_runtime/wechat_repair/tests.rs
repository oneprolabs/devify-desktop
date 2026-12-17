use super::*;
use serde_json::json;

fn fixture() -> (AppSettings, UploadOwner) {
    let owner = UploadOwner {
        base_url: "http://localhost:18999".into(),
        account_id: "wechat-fixture".into(),
        user_id: 7,
        device_id: "fixture".into(),
        space_id: "space".into(),
    };
    let mut s = AppSettings::default();
    s.devify.active_space_id = Some(owner.space_id.clone());
    s.devify.base_url = owner.base_url.clone();
    s.devify.device_id = owner.device_id.clone();
    s.connectors.wechat_enabled = true;
    config_runtime::set_backup_enabled(&mut s, true);
    s.chat
        .allowed_usernames
        .insert(owner.account_id.clone(), vec!["chat".into()]);
    s.chat
        .initial_ranges
        .entry(owner.account_id.clone())
        .or_default()
        .insert(
            "chat".into(),
            settings::InitialRange {
                since: Some(50),
                until: Some(500),
            },
        );
    s.sync.activate_owner(&owner);
    s.sync
        .cursors
        .entry(owner.account_id.clone())
        .or_default()
        .insert(
            "chat".into(),
            settings::SyncCursor {
                time: 300,
                local_id: 300,
                boundary_count: Some(1),
            },
        );
    s.runtime.sources.insert(
        owner.account_id.clone(),
        config_runtime::Source {
            completed: true,
            acknowledged: Some(json!({})),
            owner: Some(owner.clone()),
            ..Default::default()
        },
    );
    (s, owner)
}

fn gap() -> Gap {
    Gap {
        chat: "chat".into(),
        reference: MessageRef {
            source_shard: "message_0.db".into(),
            local_id: 1,
            time: 100,
        },
        server_id: 2,
        key: "srv:2".into(),
        part: "image-1".into(),
        kind: "image".into(),
        reason: RecoveryKind::Authorization,
        retry_at: 0,
        attempts: 0,
        original_until: None,
        missing: None,
        decode_failed: false,
    }
}

fn queued(owner: &UploadOwner) -> UploadJob {
    make_job(
        owner,
        "chat",
        vec![gap().reference],
        None,
        None,
        Work::Attachment(gap()),
    )
    .unwrap()
}

fn completed(mut job: UploadJob) -> UploadJob {
    job.status = "completed".into();
    job.create_started = Some(true);
    job.batch_id = Some(42);
    job.create_key = Some("original".into());
    job.package_digest = Some("archive".into());
    job.verified_completion_digest = Some(upload_completion_digest(&job).unwrap());
    job
}

#[test]
fn only_a_verified_duplicate_with_the_same_archive_can_clear_a_gap() {
    let (mut s, owner) = fixture();
    let mut original = queued(&owner);
    original.wechat_repair = None;
    original.wechat_attachment_gap = Some(RecoveryKind::Authorization);
    original.wechat_missing = vec![gap(), gap()];
    s.upload_queue.push(completed(original));
    confirm(&mut s, &owner, 0, &json!({}));
    assert_eq!(ledger(&s, &owner).unwrap().gaps.len(), 1);
    assert!(s.upload_queue[0].wechat_attachment_gap.is_none());
    let mut s: AppSettings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    assert!(due(&s, &owner, Local::now()));
    s.upload_queue.push(completed(queued(&owner)));
    let mut receipt = json!({"message_count":0,"duplicate_count":1,"archive_sha256":"wrong","idempotency_key":"original",
        "items":[{"path":format!("media/images/{}.jpg","a".repeat(64)),"size":50,"sha256":"a".repeat(64),"status":"pending"}]});
    confirm(&mut s, &owner, 1, &receipt);
    assert_eq!(snapshot(&s, &owner).unwrap()["attachments"], 1);
    on_scan(&mut s, &owner, true);
    let progress = snapshot(&s, &owner).unwrap();
    assert_eq!(progress["phase"], "failed");
    assert_eq!(progress["error"], "服务端未确认原消息的附件绑定。");
    receipt["archive_sha256"] = json!("archive");
    confirm(&mut s, &owner, 1, &receipt);
    assert_eq!(ledger(&s, &owner).unwrap().gaps.len(), 1);
    receipt["items"][0]["status"] = json!("accepted");
    confirm(&mut s, &owner, 1, &receipt);
    confirm(&mut s, &owner, 1, &receipt);
    assert_eq!(snapshot(&s, &owner).unwrap()["attachments"], 0);
    assert_eq!(snapshot(&s, &owner).unwrap()["restored"], 1);
    assert!(snapshot(&s, &owner).unwrap()["error"].is_null());
    assert_eq!(s.sync.cursors[&owner.account_id]["chat"].time, 300);
}

#[test]
fn queued_repair_cannot_expand_authorization_or_cross_a_pause() {
    let (mut s, owner) = fixture();
    edit(&mut s, &owner).gaps.push(gap());
    let job = queued(&owner);
    assert!(allowed(&s, &owner, &job));
    for mut other in [owner.clone(), owner.clone(), owner.clone()]
        .into_iter()
        .enumerate()
    {
        match other.0 {
            0 => other.1.device_id = "other".into(),
            1 => other.1.space_id = "other".into(),
            _ => other.1.user_id += 1,
        }
        assert!(!allowed(&s, &other.1, &job));
        assert!(!due(&s, &other.1, Local::now()));
    }
    s.runtime.paused = true;
    assert!(!allowed(&s, &owner, &job));
    s.runtime.paused = false;
    s.backup.attachments = "text".into();
    assert!(!allowed(&s, &owner, &job));
    s.backup.attachments = "images".into();
    s.chat
        .initial_ranges
        .get_mut(&owner.account_id)
        .unwrap()
        .get_mut("chat")
        .unwrap()
        .since = Some(101);
    assert!(!allowed(&s, &owner, &job));
    s.chat.allowed_usernames.clear();
    assert!(!allowed(&s, &owner, &job));
}

#[test]
fn missing_file_is_deferred_but_sent_tasks_keep_their_idempotency_key() {
    let (mut s, owner) = fixture();
    edit(&mut s, &owner).gaps.push(gap());
    let job = queued(&owner);
    s.upload_queue.push(job.clone());
    assert!(!due(&s, &owner, Local::now()));
    assert!(defer_unsent(&mut s, &owner, &job.id, "missing"));
    assert!(s.upload_queue.is_empty());
    assert!(!due(&s, &owner, Local::now()));
    request(&mut s, &owner);
    s.upload_queue.push(completed(job.clone()));
    assert!(!defer_unsent(&mut s, &owner, &job.id, "missing"));
    assert_eq!(s.upload_queue[0].create_key.as_deref(), Some("original"));
}

#[test]
fn late_history_is_checked_again_after_restart_without_advancing_the_live_cursor() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(reconcile_pages());
}

async fn reconcile_pages() {
    use axum::{routing::post, Json, Router};
    use std::sync::atomic::AtomicBool;
    let (mut s, mut owner) = fixture();
    let data = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let old = owner.clone();
    owner.base_url = format!("http://{}", listener.local_addr().unwrap());
    s.devify.base_url = owner.base_url.clone();
    s.sync
        .owners
        .insert(owner.account_id.clone(), owner.clone());
    s.runtime.sources.get_mut(&owner.account_id).unwrap().owner = Some(owner.clone());
    let token = format!(
        "x.{}.x",
        URL_SAFE_NO_PAD.encode(br#"{"user_id":7,"device_id":"fixture","exp":4102444800}"#)
    );
    desktop_credentials::save(
        data.path(),
        &desktop_credentials::Credentials {
            base_url: owner.base_url.clone(),
            access: token.clone(),
            refresh: "fixture".into(),
            device_session: None,
            session_device_id: None,
        },
    )
    .unwrap();
    s.runtime
        .sources
        .get_mut(&owner.account_id)
        .unwrap()
        .recovery_hold = true;
    // Initially selected [50, 150), with local messages through second 200.
    // Subsequent increments advance to 300. Never probe the excluded interval.
    s.chat
        .initial_ranges
        .get_mut(&owner.account_id)
        .unwrap()
        .get_mut("chat")
        .unwrap()
        .until = Some(150);
    s.sync
        .cursors
        .get_mut(&owner.account_id)
        .unwrap()
        .get_mut("chat")
        .unwrap()
        .time = 200;
    history::remember_windows(&mut s, &owner, Some(&settings::SyncSettings::default()));
    s.sync
        .cursors
        .get_mut(&owner.account_id)
        .unwrap()
        .get_mut("chat")
        .unwrap()
        .time = 300;
    on_scan(&mut s, &owner, true);
    settings::save(data.path(), &s).unwrap();
    let dir = decrypt::cache_dir(data.path(), &owner.account_id).join("message");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("message_resource.db"), b"corrupt index").unwrap();
    for shard in 0..2 {
        let table = format!("Msg_{}", query::md5_hex("chat"));
        let db = rusqlite::Connection::open(dir.join(format!("message_{shard}.db"))).unwrap();
        db.execute_batch(&format!("CREATE TABLE {table}(local_id INTEGER,server_id INTEGER,create_time INTEGER,message_content TEXT,local_type INTEGER);")).unwrap();
        if shard == 0 {
            for (id, time) in [(301, 150), (302, 200), (303, 201), (304, 300), (305, 301)] {
                db.execute(
                    &format!("INSERT INTO {table} VALUES(?1,?1,?2,'text',1)"),
                    [id, time],
                )
                .unwrap();
            }
        }
        for i in 1..=55 {
            db.execute(
                &format!("INSERT INTO {table} VALUES(?1,?2,100,'text',1)"),
                [i, shard * 100 + i],
            )
            .unwrap();
        }
    }
    let parsed = std::sync::Arc::new(AtomicBool::new(false));
    let available = parsed.clone();
    let late_parsed = std::sync::Arc::new(AtomicBool::new(false));
    let late_available = late_parsed.clone();
    let router = Router::new().route(
        "/api/v1/spaces/space/desktop/message-keys",
        post(move |Json(payload): Json<serde_json::Value>| async move {
            let keys: Vec<_> = payload["queries"][0]["keys"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| {
                    let k = v.as_str().unwrap();
                    assert!(!matches!(
                        k,
                        "srv:301" | "srv:302" | "srv:305" | "src:301" | "src:302" | "src:305"
                    ));
                    (k.starts_with("srv:")
                        && (k != "srv:1" || available.load(Ordering::SeqCst))
                        && (k != "srv:303" || late_available.load(Ordering::SeqCst)))
                    .then(|| json!({"message_key":k}))
                })
                .collect();
            Json(json!({"data":{"list":[{"username":"chat","keys":keys}]}}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let step = || try_tick(data.path(), &owner, &token, upload_epoch());
    step().await.unwrap();
    let saved = settings::load(data.path()).unwrap();
    assert!(ledger(&saved, &old).is_none());
    assert_eq!(saved.upload_queue.len(), 1);
    let job = &saved.upload_queue[0];
    let selected = &job.scope.as_ref().unwrap().message_selection["chat"];
    assert!(needs_receipt(&saved.sync, &job.id));
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].time, 100);
    assert_eq!(selected[0].local_id, 1);
    assert!(allowed(&saved, &owner, job));
    let mut revoked = saved.clone();
    revoked.chat.initial_ranges.clear();
    assert!(!allowed(&revoked, &owner, job));
    assert!(defer_unsent(&mut revoked, &owner, &job.id, "offline"));
    assert!(ledger(&revoked, &owner)
        .unwrap()
        .audit
        .as_ref()
        .unwrap()
        .last_job
        .is_none());
    assert!(!upload_job_has_pending_sync(job));
    assert!(step().await.is_err());
    settings::update(data.path(), |s| {
        s.upload_queue[0] = completed(s.upload_queue[0].clone());
        Ok(())
    })
    .unwrap();
    let mut incomplete = ledger(&settings::load(data.path()).unwrap(), &owner)
        .unwrap()
        .clone();
    history::page(
        data.path(),
        &settings::load(data.path()).unwrap(),
        &owner,
        &token,
        &mut incomplete,
    )
    .await
    .unwrap();
    let audit = incomplete.audit.unwrap();
    assert_eq!(audit.unconfirmed, 1);
    assert_eq!(audit.checked, 99);
    assert!(!audit.pending.is_empty());
    assert!(incomplete.last_full.is_none());
    parsed.store(true, Ordering::SeqCst);
    assert!(step().await.unwrap().is_some());
    let saved = settings::load(data.path()).unwrap();
    assert_eq!(snapshot(&saved, &owner).unwrap()["checked"], 100);
    step().await.unwrap();
    let saved = settings::load(data.path()).unwrap();
    let progress = snapshot(&saved, &owner).unwrap();
    assert!(!needs_receipt(&saved.sync, &job.id));
    assert_eq!(progress["checked"], 110);
    assert_eq!(progress["phase"], "checking");
    assert_eq!(progress["remaining"], 1);
    step().await.unwrap();
    let saved = settings::load(data.path()).unwrap();
    let late = &saved.upload_queue[1];
    assert!(allowed(&saved, &owner, late));
    let scope = late.scope.as_ref().unwrap();
    assert_eq!((scope.since, scope.until), (Some(201), Some(301)));
    assert_eq!(scope.message_selection["chat"].len(), 1);
    assert_eq!(scope.message_selection["chat"][0].time, 201);
    settings::update(data.path(), |s| {
        s.upload_queue[1] = completed(s.upload_queue[1].clone());
        Ok(())
    })
    .unwrap();
    // A parsed batch may add no rows. Finish the scan without certifying it,
    // then make sure a restart cannot downgrade the retry to a recent-only scan.
    let mut pending = settings::load(data.path()).unwrap();
    let mut round = ledger(&pending, &owner).unwrap().clone();
    history::page(data.path(), &pending, &owner, &token, &mut round)
        .await
        .unwrap();
    assert!(round.last_full.is_none());
    *edit(&mut pending, &owner) = round;
    let progress = snapshot(&pending, &owner).unwrap();
    assert_eq!(progress["phase"], "partial");
    assert_eq!(progress["remaining"], 0);
    assert_eq!(progress["missing"], 1);
    assert_eq!(progress["checked"], 111);
    assert_eq!(pending.sync.cursors[&owner.account_id]["chat"].time, 300);
    let now = Utc::now().timestamp();
    let state = edit(&mut pending, &owner);
    state.last_check = Some(now - 2 * CHECK_INTERVAL);
    state.last_full = Some(now - 3 * CHECK_INTERVAL);
    *state = serde_json::from_value(serde_json::to_value(&*state).unwrap()).unwrap();
    on_scan(&mut pending, &owner, false);
    let retry = ledger(&pending, &owner).unwrap().audit.as_ref().unwrap();
    assert!(!retry.recent);
    assert!(!retry.pending.is_empty());

    late_parsed.store(true, Ordering::SeqCst);
    step().await.unwrap();
    let saved = settings::load(data.path()).unwrap();
    let progress = snapshot(&saved, &owner).unwrap();
    assert_eq!(progress["phase"], "verified");
    assert_eq!(progress["checked"], 112);
    assert_eq!(progress["limited"], false);
    assert_eq!(saved.upload_queue.len(), 2);
    assert_eq!(saved.sync.cursors[&owner.account_id]["chat"].time, 300);
    server.abort();
}

#[test]
fn shard_replacement_and_large_size_changes_request_an_early_audit() {
    let (mut s, owner) = fixture();
    assert!(!changed(&mut s, &owner, "first".into(), 1000));
    assert!(!changed(&mut s, &owner, "first".into(), 1010));
    assert!(changed(&mut s, &owner, "new".into(), 1010));
    assert!(changed(&mut s, &owner, "new".into(), 1500));
    assert!(changed(&mut s, &owner, "new".into(), 600));
}

#[test]
fn legacy_cursor_limits_history_but_confirmed_attachment_can_be_repaired() {
    let (mut s, owner) = fixture();
    s.chat
        .initial_ranges
        .get_mut(&owner.account_id)
        .unwrap()
        .get_mut("chat")
        .unwrap()
        .until = Some(80);
    on_scan(&mut s, &owner, true);
    assert_eq!(snapshot(&s, &owner).unwrap()["limited"], true);
    assert!(!history::within_window(&s, &owner, "chat", 100));
    assert!(history::within_window(&s, &owner, "chat", 301));
    let mut missing = gap();
    missing.remember_range(&s, &owner);
    let mut original = queued(&owner);
    original.wechat_repair = None;
    original.wechat_missing = vec![missing.clone()];
    s.upload_queue.push(completed(original));
    let mut changed_in_flight = s.clone();
    changed_in_flight
        .chat
        .initial_ranges
        .get_mut(&owner.account_id)
        .unwrap()
        .get_mut("chat")
        .unwrap()
        .until = Some(70);
    confirm(&mut changed_in_flight, &owner, 0, &json!({}));
    assert_eq!(
        snapshot(&changed_in_flight, &owner).unwrap()["attachments"],
        0
    );
    confirm(&mut s, &owner, 0, &json!({}));
    let mut job = queued(&owner);
    job.wechat_repair = Some(Work::Attachment(missing));
    assert!(allowed(&s, &owner, &job));
    assert_eq!(snapshot(&s, &owner).unwrap()["attachments"], 1);
    s.chat
        .initial_ranges
        .get_mut(&owner.account_id)
        .unwrap()
        .get_mut("chat")
        .unwrap()
        .until = Some(70);
    assert!(!allowed(&s, &owner, &job));
    assert_eq!(snapshot(&s, &owner).unwrap()["attachments"], 0);
}

#[test]
fn initial_cutoff_does_not_hide_incremental_attachments_or_open_excluded_days() {
    let (mut s, owner) = fixture();
    s.chat
        .initial_ranges
        .get_mut(&owner.account_id)
        .unwrap()
        .get_mut("chat")
        .unwrap()
        .until = Some(80);
    s.sync
        .cursors
        .get_mut(&owner.account_id)
        .unwrap()
        .get_mut("chat")
        .unwrap()
        .time = 90;
    history::remember_windows(&mut s, &owner, Some(&settings::SyncSettings::default()));
    s.sync
        .cursors
        .get_mut(&owner.account_id)
        .unwrap()
        .get_mut("chat")
        .unwrap()
        .time = 300;
    on_scan(&mut s, &owner, true);
    for (time, expected) in [
        (49, false),
        (50, true),
        (79, true),
        (80, false),
        (90, false),
        (91, true),
        (100, true),
    ] {
        let mut missing = gap();
        missing.reference.time = time;
        assert_eq!(missing.allowed(&s, &owner), expected, "time {time}");
    }
    edit(&mut s, &owner).gaps.push(gap());
    assert!(allowed(&s, &owner, &queued(&owner)));
    assert_eq!(snapshot(&s, &owner).unwrap()["attachments"], 1);
}

#[test]
fn page_budget_grows_only_for_fast_checks_and_slows_down_under_load() {
    let mut pace = Pace::default();
    assert_eq!(pace.limit(), 100);
    assert_eq!(
        pace.observe(Duration::from_millis(120)),
        Duration::from_secs(3)
    );
    assert_eq!(pace.limit(), 200);
    pace.observe(Duration::from_millis(300));
    assert_eq!(pace.limit(), 400);
    assert!(pace.limit() * 2 <= 1000);
    assert_eq!(pace.observe(Duration::from_secs(1)), Duration::from_secs(6));
    assert_eq!(pace.limit(), 200);
    assert_eq!(
        pace.observe(Duration::from_secs(3)),
        Duration::from_secs(15)
    );
    assert_eq!(pace.limit(), 100);
}

#[test]
fn routine_checks_skip_old_history_but_recovery_manual_and_weekly_checks_include_it() {
    let (mut s, owner) = fixture();
    let now = Utc::now().timestamp();
    edit(&mut s, &owner).last_full = Some(now - 2 * CHECK_INTERVAL);
    on_scan(&mut s, &owner, false);
    assert!(ledger(&s, &owner).unwrap().audit.is_none());
    for mode in 0..3 {
        let mut copy = s.clone();
        edit(&mut copy, &owner).last_check = Some(now - 2 * CHECK_INTERVAL);
        match mode {
            0 => request(&mut copy, &owner),
            1 => edit(&mut copy, &owner).last_full = Some(now - 8 * CHECK_INTERVAL),
            _ => {}
        }
        on_scan(&mut copy, &owner, mode == 2);
        let audit = ledger(&copy, &owner).unwrap().audit.as_ref().unwrap();
        assert!(!audit.recent);
        assert_eq!(audit.pending.len(), 1);
    }
}

#[test]
fn identity_pages_resume_without_decoding_bodies_or_counting_excluded_rows() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("message")).unwrap();
    let table = format!("Msg_{}", query::md5_hex("chat"));
    for shard in 0..2 {
        let db = rusqlite::Connection::open(dir.path().join(format!("message/message_{shard}.db")))
            .unwrap();
        db.execute_batch(&format!("CREATE TABLE {table}(local_id INTEGER, server_id INTEGER, create_time INTEGER);
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<501)
            INSERT INTO {table} SELECT i, i+{shard}*1000, CASE WHEN i=501 THEN 101 ELSE 100 END FROM n;")).unwrap();
    }
    let mut after = None;
    let mut ids = HashSet::new();
    for expected in [1000, 600, 200] {
        let rows =
            query::audit::page(dir.path(), "chat", Some(100), 101, after.as_ref(), 401).unwrap();
        assert_eq!(rows.len(), expected.min(401));
        for row in rows.into_iter().take(400) {
            assert!(ids.insert(row.server_id));
            after = Some(row.cursor);
        }
    }
    assert_eq!(ids.len(), 1000);
}

#[test]
fn missing_image_waits_for_a_directory_change_or_weekly_recheck() {
    let data = tempfile::tempdir().unwrap();
    let cache = data.path().join("cache-db");
    let dir = cache.join("message");
    std::fs::create_dir_all(&dir).unwrap();
    let hash = query::md5_hex("chat");
    let db = rusqlite::Connection::open(dir.join("message_0.db")).unwrap();
    db.execute_batch(&format!("CREATE TABLE Msg_{hash}(local_id INTEGER,server_id INTEGER,create_time INTEGER,message_content TEXT,local_type INTEGER);
        INSERT INTO Msg_{hash} VALUES(1,2,100,'<img length=\"1000\"/>',3);")).unwrap();
    let root = data.path();
    let mut part = gap();
    let now = 2000;
    assert!(!part.probe(root, &cache, now).unwrap());
    assert!(part.missing.is_some());
    assert!(part.retry_at > now);
    let mut part: Gap = serde_json::from_slice(&serde_json::to_vec(&part).unwrap()).unwrap();
    // No lookup against the source database while directory stamps are stable.
    let offline = root.join("offline");
    assert!(!part.probe(root, &offline, now + 900).unwrap());
    assert!(part.probe(root, &offline, now + FULL_INTERVAL).is_err());
    let thumbs = root
        .join("cache")
        .join(media::month_of(100))
        .join("Message")
        .join(hash)
        .join("Thumb");
    std::fs::create_dir_all(&thumbs).unwrap();
    std::fs::write(thumbs.join("1_100_thumb.jpg"), b"\xff\xd8\xff").unwrap();
    assert!(part.probe(root, &cache, now + 1800).unwrap());
    assert!(part.missing.is_none());
}

#[test]
fn local_waits_are_silent_and_source_rechecks_keep_backoff() {
    for error in [local::UNAVAILABLE, local::DECODE] {
        let (mut s, owner) = fixture();
        let job = queued(&owner);
        edit(&mut s, &owner).gaps.push(gap());
        s.upload_queue.push(job.clone());
        assert!(defer_unsent(&mut s, &owner, &job.id, error));
        let before = ledger(&s, &owner).unwrap().gaps[0].clone();
        assert_eq!(before.attempts, 1);
        assert!(before.retry_at > Utc::now().timestamp());
        assert_eq!(before.decode_failed, error == local::DECODE);
        assert_eq!(snapshot(&s, &owner).unwrap()["phase"], "partial");
        request(&mut s, &owner);
        on_scan(&mut s, &owner, true);
        assert_eq!(ledger(&s, &owner).unwrap().gaps[0], before);
        edit(&mut s, &owner).error = Some("历史补传记录缺失，请重新核对。".into());
        assert_eq!(snapshot(&s, &owner).unwrap()["phase"], "failed");
    }
}

#[test]
fn legacy_missing_status_is_quiet_but_unconfirmed_binding_needs_explicit_retry() {
    let (mut s, owner) = fixture();
    let mut legacy = json!(gap());
    legacy.as_object_mut().unwrap().remove("missing");
    legacy.as_object_mut().unwrap().remove("decode_failed");
    let mut part: Gap = serde_json::from_value(legacy).unwrap();
    assert!(part.missing.is_none());
    assert!(!part.decode_failed);
    let state = edit(&mut s, &owner);
    state.error = Some(local::UNAVAILABLE.into());
    state.gaps.push(part.clone());
    assert_eq!(snapshot(&s, &owner).unwrap()["phase"], "partial");
    part.retry_at = i64::MAX;
    edit(&mut s, &owner).gaps[0] = part;
    let mut s: AppSettings = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
    assert_eq!(snapshot(&s, &owner).unwrap()["phase"], "failed");
    on_scan(&mut s, &owner, true);
    assert_eq!(ledger(&s, &owner).unwrap().gaps[0].retry_at, i64::MAX);
    request(&mut s, &owner);
    assert_eq!(ledger(&s, &owner).unwrap().gaps[0].retry_at, 0);
    assert_eq!(snapshot(&s, &owner).unwrap()["phase"], "waiting");
    assert!(snapshot(&s, &owner).unwrap()["error"].is_null());
}

#[test]
fn temporary_attachment_backoff_saturates_without_overflow() {
    let mut part = gap();
    for _ in 0..300 {
        part.backoff(1000);
        assert!(part.retry_at <= 1000 + CHECK_INTERVAL);
    }
    assert_eq!(part.retry_at, 1000 + CHECK_INTERVAL);
    assert_eq!(part.attempts, u8::MAX);
}

#[test]
fn retry_only_releases_held_attachments_in_scope() {
    let (mut s, owner) = fixture();
    let mut held = gap();
    held.retry_at = i64::MAX;
    let mut excluded = held.clone();
    excluded.reference.time = 49;
    let state = edit(&mut s, &owner);
    state.gaps = vec![held, excluded];
    state.error = Some(BINDING_UNCONFIRMED.into());
    let progress = snapshot(&s, &owner).unwrap();
    assert_eq!(progress["attachments"], 1);
    assert_eq!(progress["phase"], "failed");
    request(&mut s, &owner);
    let gaps = &ledger(&s, &owner).unwrap().gaps;
    assert_eq!(gaps[0].retry_at, 0);
    assert_eq!(gaps[1].retry_at, i64::MAX);
    let progress = snapshot(&s, &owner).unwrap();
    assert_eq!(progress["phase"], "waiting");
    assert!(progress["error"].is_null());
}
