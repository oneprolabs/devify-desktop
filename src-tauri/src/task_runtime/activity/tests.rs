use super::*;

#[test]
fn cold_start_probes_the_first_message_without_an_upload_cursor() {
    for account in ["wx_fixture", "10000000208@s.whatsapp.net"] {
        let mut owner = owner();
        owner.account_id = account.into();
        let mut restarted = Activity::default();
        restarted.bind(&owner, 8, 3);
        restarted.observe(
            &["newly-active".into()],
            HashMap::from([(
                "newly-active".into(),
                BackupHead::new(100, Some(1), None, b""),
            )]),
            None,
            None,
            None,
            Some("new"),
        );
        assert_eq!(
            restarted.live_batch(false),
            ["newly-active"],
            "an empty process-local baseline is not evidence that nothing changed"
        );
    }
}

fn owner() -> settings::UploadOwner {
    settings::UploadOwner {
        account_id: "synthetic".into(),
        user_id: 1,
        space_id: "test".into(),
        device_id: "test".into(),
        base_url: "http://localhost".into(),
    }
}

#[test]
fn a_verified_empty_check_survives_restart_but_not_a_new_head_or_range() {
    let root = tempfile::tempdir().unwrap();
    settings::save(root.path(), &settings::AppSettings::default()).unwrap();
    for account in ["wx_fixture", "10000000208@s.whatsapp.net"] {
        let mut owner = owner();
        owner.account_id = account.into();
        let names = ["no-history".to_owned()];
        let old = HashMap::from([(names[0].clone(), BackupHead::new(100, Some(1), None, b""))]);
        let mut initial = Activity::default();
        initial.bind(&owner, 1, 1);
        initial.restore_checks(root.path(), &owner);
        initial.observe(&names, old.clone(), None, None, None, Some("first"));
        let batch = initial.live_batch(false);
        assert_eq!(batch, names);
        // An interruption after observation but before the successful plan cannot hide work.
        let mut interrupted = Activity::default();
        interrupted.bind(&owner, 1, 1);
        interrupted.restore_checks(root.path(), &owner);
        interrupted.observe(&names, old.clone(), None, None, None, Some("first"));
        assert_eq!(interrupted.live_batch(false), names);
        initial.checked(Instant::now(), Some("first".into()));
        initial
            .remember_empty(
                root.path(),
                &owner,
                &settings::AppSettings::default(),
                &batch,
                None,
            )
            .unwrap();

        let mut restarted = Activity::default();
        restarted.bind(&owner, 2, 1);
        restarted.restore_checks(root.path(), &owner);
        restarted.observe(&names, old.clone(), None, None, None, Some("first"));
        assert!(restarted.live_batch(false).is_empty());
        // Same timestamp, different message ID; default/configured age does not cover it.
        let new = HashMap::from([(names[0].clone(), BackupHead::new(100, Some(2), None, b""))]);
        restarted.observe(&names, new, None, None, None, Some("second"));
        assert_eq!(restarted.live_batch(false), names);
        restarted.bind(&owner, 3, 2);
        restarted.restore_checks(root.path(), &owner);
        let ranges = HashMap::from([(
            names[0].clone(),
            settings::InitialRange {
                since: None,
                until: None,
            },
        )]);
        restarted.observe(
            &names,
            old.clone(),
            None,
            None,
            Some(&ranges),
            Some("first"),
        );
        assert_eq!(restarted.live_batch(false), names);

        for other in [
            settings::UploadOwner {
                user_id: 2,
                ..owner.clone()
            },
            settings::UploadOwner {
                device_id: "other".into(),
                ..owner.clone()
            },
            settings::UploadOwner {
                space_id: "other".into(),
                ..owner.clone()
            },
            settings::UploadOwner {
                account_id: "other".into(),
                ..owner.clone()
            },
            settings::UploadOwner {
                base_url: "http://127.0.0.1:8".into(),
                ..owner.clone()
            },
        ] {
            assert!(backup_checks::load(root.path(), &other).unwrap().is_empty());
        }
    }
}

#[test]
fn changed_tail_outranks_unknown_initialization_without_discarding_it() {
    let mut activity = Activity::default();
    let names: Vec<_> = (0..=20).map(|i| format!("new-{i:02}")).collect();
    activity.observe(&names, HashMap::new(), None, None, None, Some("first"));
    activity.checked(Instant::now(), Some("first".into()));
    let last = names.last().unwrap();
    let heads = HashMap::from([(last.clone(), BackupHead::new(100, Some(1), None, b""))]);
    activity.observe(&names, heads, None, None, None, Some("second"));
    let batch = activity.live_batch(false);
    assert_eq!(batch[0], *last);
    assert_eq!(batch.len(), 8);
    activity.committed(true, &batch, None, None);
    assert_eq!(activity.live_batch(false)[0], names[7]);
}

#[test]
fn both_local_readers_plan_only_the_first_eligible_message_after_restart() {
    use rusqlite::{params, Connection};
    let now = chrono::Utc::now().timestamp();
    let old = now - 8 * 86_400;
    for wa in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let wa_fixture = wa.then(crate::runtime_tests::WhatsappBackupFixture::new);
        let data = wa_fixture
            .as_ref()
            .map_or(root.path(), |fixture| fixture.data.as_path());
        let owner = wa_fixture
            .as_ref()
            .map_or_else(owner, |fixture| fixture.owner.clone());
        let name = if wa { "chat@g.us" } else { "wx_eligible" };
        let selected = [name.to_owned()];
        let cache = decrypt::cache_dir(data, &owner.account_id);
        let wx = if wa {
            None
        } else {
            std::fs::create_dir_all(cache.join("session")).unwrap();
            std::fs::create_dir_all(cache.join("message")).unwrap();
            let sessions = Connection::open(cache.join("session/session.db")).unwrap();
            sessions.execute_batch("CREATE TABLE Session(username TEXT, last_timestamp INTEGER, last_msg_local_id INTEGER);").unwrap();
            sessions
                .execute("INSERT INTO Session VALUES(?1, ?2, 1)", params![name, old])
                .unwrap();
            let messages = Connection::open(cache.join("message/message_0.db")).unwrap();
            let table = format!("Msg_{}", query::md5_hex(name));
            messages.execute_batch(&format!("CREATE TABLE {table}(local_id INTEGER, server_id INTEGER, create_time INTEGER, message_content TEXT, local_type INTEGER);")).unwrap();
            messages
                .execute(
                    &format!("INSERT INTO {table} VALUES(1, 1, ?1, 'old synthetic', 1)"),
                    [old],
                )
                .unwrap();
            Some((sessions, messages, table))
        };
        let wa_source = wa.then(|| {
            let src = Connection::open(std::env::var_os("WECHATIFY_WHATSAPP_DB").unwrap()).unwrap();
            src.execute_batch("ALTER TABLE ZWACHATSESSION ADD COLUMN ZLASTMESSAGE INTEGER;")
                .unwrap();
            src.execute(
                "UPDATE ZWACHATSESSION SET ZLASTMESSAGEDATE=?1, ZLASTMESSAGE=1 WHERE Z_PK=1",
                [old - 978_307_200],
            )
            .unwrap();
            wa_fixture
                .as_ref()
                .unwrap()
                .message(1, old, "old synthetic");
            src
        });
        let heads = || {
            if wa {
                whatsapp::backup_heads(data, &selected)
            } else {
                query::backup_heads(&cache, &selected)
            }
        };
        let value = settings::load(data).unwrap();
        settings::save(data, &value).unwrap();
        let value = settings::load(data).unwrap();
        let mut old_activity = Activity::default();
        old_activity.bind(&owner, 1, 1);
        old_activity.restore_checks(data, &owner);
        old_activity.observe(&selected, heads().unwrap(), None, None, None, Some("old"));
        old_activity.checked(Instant::now(), Some("old".into()));
        let batch = old_activity.live_batch(false);
        assert_eq!(batch, selected);
        assert!(plan_automatic_batch(data, &value, &owner, &batch)
            .unwrap()
            .is_none());
        old_activity
            .remember_empty(data, &owner, &value, &batch, None)
            .unwrap();
        drop(old_activity);
        if let Some((sessions, messages, table)) = &wx {
            sessions
                .execute(
                    "UPDATE Session SET last_timestamp=?1,last_msg_local_id=2",
                    [now],
                )
                .unwrap();
            messages
                .execute(
                    &format!("INSERT INTO {table} VALUES(2, 2, ?1, 'new synthetic', 1)"),
                    [now],
                )
                .unwrap();
        } else {
            wa_source
                .as_ref()
                .unwrap()
                .execute(
                    "UPDATE ZWACHATSESSION SET ZLASTMESSAGEDATE=?1,ZLASTMESSAGE=2 WHERE Z_PK=1",
                    [now - 978_307_200],
                )
                .unwrap();
            wa_fixture
                .as_ref()
                .unwrap()
                .message(2, now, "new synthetic");
        }
        let mut restarted = Activity::default();
        restarted.bind(&owner, 2, 1);
        restarted.restore_checks(data, &owner);
        restarted.observe(&selected, heads().unwrap(), None, None, None, Some("new"));
        let job = plan_automatic_batch(data, &value, &owner, &restarted.live_batch(false))
            .unwrap()
            .unwrap();
        let scope = job.scope.unwrap();
        assert_eq!(scope.usernames, selected);
        assert_eq!(
            scope.message_selection[name]
                .iter()
                .map(|m| m.local_id)
                .collect::<Vec<_>>(),
            [2]
        );
        assert!(settings::load(data).unwrap().sync.cursors.is_empty());
    }
}

#[test]
fn activity_only_prioritizes_changed_heads_and_does_not_write_cursors() {
    for (total, active) in [(1000, 100), (10000, 100), (30000, 300)] {
        let mut state = Activity::default();
        state.bind(&owner(), 1, 1);
        let names: Vec<_> = (0..total).map(|i| format!("synthetic-{i:05}")).collect();
        let old = BackupHead::new(100, Some(10), Some(1), b"same synthetic text");
        let newer = BackupHead::new(100, Some(11), Some(1), b"same synthetic text");
        let heads: HashMap<_, _> = names.iter().cloned().map(|name| (name, old)).collect();
        let cursor = settings::SyncCursor {
            time: 100,
            local_id: 10,
            boundary_count: Some(1),
        };
        let cursors: HashMap<_, _> = names.iter().cloned().map(|name| (name, cursor)).collect();
        let now = Instant::now();
        state.observe(
            &names,
            heads.clone(),
            Some(&cursors),
            None,
            None,
            Some("original"),
        );
        state.checked(now, Some("original".into()));
        assert!(!state.pending());
        assert!(!state.probe_due(now + Duration::from_secs(10)));
        assert!(state.probe_due(now + Duration::from_secs(31)));
        let mut changed = heads;
        for name in &names[total - active..] {
            changed.insert(name.clone(), newer);
        }
        state.observe(&names, changed, Some(&cursors), None, None, Some("changed"));
        assert_eq!(state.waiting.len(), active);
        let mut processed = Vec::new();
        while state.pending() {
            let names = state.live_batch(false);
            assert!(names.len() <= 8);
            processed.extend(names.clone());
            state.committed(true, &names, None, Some(&cursors));
        }
        assert_eq!(processed, names[total - active..]);
        assert_eq!(cursors[&names[total - 1]], cursor);
    }
}

#[test]
fn history_gets_a_turn_and_failed_live_plans_are_not_consumed() {
    let mut state = Activity::default();
    let owner = owner();
    state.bind(&owner, 1, 1);
    state
        .waiting
        .extend((0..40).map(|i| format!("chat-{i:02}")));
    let first = state.live_batch(true);
    assert_eq!(
        first,
        state.live_batch(true),
        "a failed/aborted plan cannot retire hints"
    );
    for _ in 0..3 {
        let live = state.live_batch(true);
        assert_eq!(live.len(), 8);
        state.committed(true, &live, None, None);
    }
    assert!(state.live_batch(true).is_empty());
    state.committed(false, &["history".into()], None, None);
    assert_eq!(state.live_batch(true)[0], "chat-24");
    state.bind(&owner, 1, 2);
    assert!(!state.pending());
    assert!(state.stamp.is_none());
}

#[test]
fn verification_is_due_after_a_day_and_on_recovery() {
    let mut state = config_runtime::Source {
        last_full_scan_at: Some(100),
        ..Default::default()
    };
    assert!(!full_scan_due(&state, 100 + FULL_CHECK_SECONDS - 1));
    assert!(full_scan_due(&state, 100 + FULL_CHECK_SECONDS));
    state.key_recovery_pending = true;
    assert!(full_scan_due(&state, 101));
}

#[test]
fn device_pressure_reduces_history_without_removing_its_turn() {
    assert_eq!(batch_budget(false, true), (2, 40));
    assert_eq!(batch_budget(false, false), (8, 200));
    assert_eq!(batch_budget(true, true), (8, 200));
}
