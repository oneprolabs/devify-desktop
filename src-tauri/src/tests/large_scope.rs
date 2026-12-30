use super::*;

pub(super) fn large_scope(
    owner: &settings::UploadOwner,
    names: Vec<String>,
    at: i64,
) -> settings::AppSettings {
    let mut s = settings::AppSettings::default();
    s.devify.base_url = owner.base_url.clone();
    s.devify.active_space_id = Some(owner.space_id.clone());
    s.devify.device_id = owner.device_id.clone();
    s.sync
        .owners
        .insert(owner.account_id.clone(), owner.clone());
    s.chat.initial_ranges.insert(
        owner.account_id.clone(),
        names
            .iter()
            .cloned()
            .map(|name| {
                (
                    name,
                    settings::InitialRange {
                        since: Some(at - 60),
                        until: None,
                    },
                )
            })
            .collect(),
    );
    s.sync.cursors.insert(
        owner.account_id.clone(),
        names
            .iter()
            .cloned()
            .map(|name| {
                (
                    name,
                    settings::SyncCursor {
                        time: at,
                        local_id: 1,
                        boundary_count: Some(1),
                    },
                )
            })
            .collect(),
    );
    s.chat
        .allowed_usernames
        .insert(owner.account_id.clone(), names);
    let active = config_runtime::payload(&s, &owner.account_id, false);
    s.runtime.sources.insert(
        owner.account_id.clone(),
        config_runtime::Source {
            completed: true,
            owner: Some(owner.clone()),
            acknowledged: Some(active.clone()),
            active: Some(active),
            ..Default::default()
        },
    );
    s
}

#[test]
fn legacy_and_sqlite_keep_large_scopes_and_owned_progress() {
    let temp = tempfile::tempdir().unwrap();
    for account in ["wechat_fixture", "123456789@s.whatsapp.net"] {
        let owner = settings::UploadOwner {
            account_id: account.into(),
            base_url: "http://localhost".into(),
            space_id: "fixture".into(),
            user_id: 1,
            device_id: "fixture".into(),
        };
        let data = temp.path().join(account);
        fs::create_dir(&data).unwrap();
        let names: Vec<_> = (0..30000).map(|i| format!("chat-{i:05}")).collect();
        let mut s = large_scope(&owner, names.clone(), 500);
        s.sync.initial_progress.insert(
            account.into(),
            names
                .iter()
                .cloned()
                .map(|name| {
                    (
                        name,
                        settings::InitialChunk {
                            since: Some(440),
                            until: Some(500),
                            baseline: s.sync.cursors[account][&names[0]],
                            position: settings::SyncCursor {
                                time: 450,
                                local_id: 2,
                                boundary_count: None,
                            },
                            final_chunk: false,
                            space_id: owner.space_id.clone(),
                            base_url: owner.base_url.clone(),
                        },
                    )
                })
                .collect(),
        );
        fs::write(settings::path(&data), serde_json::to_vec(&s).unwrap()).unwrap();
        let imported = settings::load(&data).unwrap();
        settings::save(&data, &imported).unwrap();
        let reopened = settings::load(&data).unwrap();
        assert_eq!(reopened.chat.allowed_usernames[account], names);
        assert_eq!(reopened.sync.owners[account], owner);
        assert_eq!(reopened.sync.cursors[account].len(), 30000);
        assert_eq!(
            reopened.chat.initial_ranges[account][&names[29999]].since,
            Some(440)
        );
        assert_eq!(
            reopened.sync.initial_progress[account][&names[1000]]
                .position
                .local_id,
            2
        );
        assert_eq!(reopened.sync.initial_progress[account].len(), 30000);
    }
}

#[test]
fn pending_edit_only_allows_the_confirmed_intersection_and_keeps_checkpoint_scope() {
    let owner = settings::UploadOwner {
        account_id: "wechat_fixture".into(),
        base_url: "http://localhost".into(),
        space_id: "fixture".into(),
        user_id: 1,
        device_id: "fixture".into(),
    };
    let mut s = large_scope(
        &owner,
        vec!["keep".into(), "removed".into(), "range_changed".into()],
        500,
    );
    let account = &owner.account_id;
    s.chat.allowed_usernames.insert(
        account.clone(),
        vec!["keep".into(), "range_changed".into(), "new".into()],
    );
    s.chat
        .initial_ranges
        .get_mut(account)
        .unwrap()
        .get_mut("range_changed")
        .unwrap()
        .since = Some(1);
    config_runtime::enqueue(&mut s, owner.clone()).unwrap();
    assert_eq!(
        config_runtime::upload_names(&s, &owner).collect::<Vec<_>>(),
        ["keep"]
    );
    assert!(config_runtime::ready(&s, &owner));
    assert!(validate_upload_scope(&s, account, &owner.space_id, &["removed".into()]).is_err());
    assert!(!config_runtime::upload_scope_confirmed(
        &s,
        &owner,
        &["new".into()]
    ));
    let other = settings::UploadOwner {
        space_id: "other".into(),
        ..owner.clone()
    };
    assert_eq!(config_runtime::upload_names(&s, &other).count(), 0);
    assert!(!config_runtime::ready(&s, &other));
    s.chat.allowed_usernames.get_mut(account).unwrap().clear();
    assert_eq!(config_runtime::upload_names(&s, &owner).count(), 0);
    assert_eq!(s.sync.cursors[account].len(), 3);
}

#[test]
fn wechat_tail_can_plan_incremental_messages_after_restart() {
    let temp = tempfile::tempdir().unwrap();
    let owner = settings::UploadOwner {
        account_id: "wechat_fixture".into(),
        base_url: "http://localhost".into(),
        space_id: "fixture".into(),
        user_id: 1,
        device_id: "fixture".into(),
    };
    let names: Vec<_> = (0..30000).map(|i| format!("chat-{i:05}")).collect();
    let state = large_scope(&owner, names.clone(), 500);
    settings::save(temp.path(), &state).unwrap();
    let cache = decrypt::cache_dir(temp.path(), &owner.account_id);
    fs::create_dir_all(cache.join("message")).unwrap();
    let db = rusqlite::Connection::open(cache.join("message/message_0.db")).unwrap();
    let wanted = [names[1000].clone(), names[29999].clone()];
    for name in &wanted {
        let table = format!("Msg_{}", query::md5_hex(name));
        db.execute_batch(&format!("CREATE TABLE {table}(local_id INTEGER PRIMARY KEY,server_id INTEGER,create_time INTEGER,message_content TEXT,local_type INTEGER); INSERT INTO {table} VALUES(1,1,500,'confirmed',1),(2,2,500,'same second',1),(3,3,501,'new',1);")).unwrap();
    }
    let restored = settings::load(temp.path()).unwrap();
    let confirmed: HashSet<_> = config_runtime::upload_names(&restored, &owner).collect();
    assert!(wanted.iter().all(|name| confirmed.contains(name)));
    let job = plan_automatic_batch(temp.path(), &restored, &owner, &wanted)
        .unwrap()
        .unwrap();
    let selected = &job.scope.as_ref().unwrap().message_selection;
    for name in &wanted {
        assert_eq!(
            selected[name]
                .iter()
                .map(|m| m.local_id)
                .collect::<Vec<_>>(),
            [1, 2, 3],
            "existing same-second boundary overlap is passed to the usual deduplication stage"
        );
        assert_eq!(
            settings::load(temp.path()).unwrap().sync.cursors[&owner.account_id][name].local_id,
            1
        );
    }
}

#[test]
fn completion_of_an_old_range_does_not_consume_new_history() {
    let mut value = settings::AppSettings::default();
    let old_range = settings::InitialRange {
        since: Some(200),
        until: None,
    };
    let new_range = settings::InitialRange {
        since: Some(100),
        until: None,
    };
    value.chat.initial_ranges.insert(
        "source".into(),
        HashMap::from([("chat".into(), new_range.clone())]),
    );
    let chunk = settings::InitialChunk {
        since: Some(200),
        until: Some(400),
        baseline: settings::SyncCursor {
            time: 399,
            local_id: 5,
            boundary_count: Some(1),
        },
        position: settings::SyncCursor {
            time: 399,
            local_id: 5,
            boundary_count: Some(1),
        },
        final_chunk: true,
        space_id: "test".into(),
        base_url: "http://localhost".into(),
    };
    value.upload_queue.push(settings::UploadJob {
        account_id: "source".into(),
        status: "completed".into(),
        initial_chunks: BTreeMap::from([("chat".into(), chunk.clone())]),
        initial_policies: BTreeMap::from([("chat".into(), Some(old_range))]),
        ..Default::default()
    });
    assert!(value.upload_queue[0].initial_policy_changed(&value));
    apply_completed_uploads(&mut value);
    assert!(value.sync.cursors.is_empty());
    assert_eq!(value.chat.initial_ranges["source"]["chat"], new_range);
    value.upload_queue[0]
        .initial_chunks
        .insert("chat".into(), chunk);
    value.upload_queue[0]
        .initial_policies
        .insert("chat".into(), Some(new_range));
    apply_completed_uploads(&mut value);
    assert_eq!(value.sync.cursors["source"]["chat"].local_id, 5);
}
