use super::*;

fn november(day: u32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(2026, 11, day)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp()
}

#[test]
fn date_limited_whatsapp_backfill_reads_behind_empty_pages_and_preserves_progress() {
    let fixture = WhatsappBackupFixture::new();
    for day in 13..=22 {
        fixture.message(day as i64, november(day), "history");
    }
    fixture.message(12, november(12), "before");
    fixture.message(23, november(23), "outside");
    fixture.db.execute_batch("BEGIN").unwrap();
    for id in 24..=1124 {
        fixture.message(id, november(24) + id, "");
    }
    fixture.db.execute_batch("COMMIT").unwrap();
    let scope = ["chat@g.us".to_string()];
    let preview = |since, until, selection: &BTreeMap<_, _>| {
        prepare_whatsapp_upload(
            &fixture.data,
            &fixture.owner.account_id,
            &fixture.owner.space_id,
            &fixture.owner.base_url,
            &scope,
            since,
            until,
            selection,
            "text",
        )
    };
    let prepared = preview(Some(november(13)), Some(november(23)), &BTreeMap::new()).unwrap();
    assert_eq!(prepared.preview.message_count, 10);
    assert_eq!(
        prepared.messages.first().unwrap()["occurred_at"],
        "2026-11-13T00:00:00+00:00"
    );
    assert_eq!(
        prepared.messages.last().unwrap()["occurred_at"],
        "2026-11-22T00:00:00+00:00"
    );
    export_archive(
        "whatsapp-backfill",
        "whatsapp",
        &fixture.owner.account_id,
        &prepared,
    );
    let baseline = preview(Some(november(23)), Some(november(24)), &BTreeMap::new()).unwrap();
    export_archive(
        "whatsapp-baseline",
        "whatsapp",
        &fixture.owner.account_id,
        &baseline,
    );
    let repeated = preview(Some(november(13)), Some(november(23)), &BTreeMap::new()).unwrap();
    verify_upload_preview(
        Some(&prepared.preview.fingerprint),
        &repeated.preview.fingerprint,
    )
    .unwrap();
    let changed = preview(Some(november(14)), Some(november(23)), &BTreeMap::new()).unwrap();
    assert!(verify_upload_preview(
        Some(&prepared.preview.fingerprint),
        &changed.preview.fingerprint
    )
    .is_err());
    assert!(
        preview(Some(november(25)), Some(november(26)), &BTreeMap::new())
            .err()
            .unwrap()
            .contains("没有可上传")
    );

    let mut value = fixture.value.clone();
    let cursor = settings::SyncCursor {
        time: november(23),
        local_id: 23,
        boundary_count: Some(1),
    };
    value
        .sync
        .cursors
        .entry(fixture.owner.account_id.clone())
        .or_default()
        .insert(scope[0].clone(), cursor);
    let before = serde_json::to_value(&value.sync).unwrap();
    value.upload_queue.push(settings::UploadJob {
        account_id: fixture.owner.account_id.clone(),
        status: "completed".into(),
        covered: prepared.covered,
        ..Default::default()
    });
    apply_completed_history_baselines(&mut value);
    apply_completed_uploads(&mut value);
    assert_eq!(serde_json::to_value(&value.sync).unwrap(), before);
    fixture.message(1125, november(27), "new");
    let increment = fixture.plan(&value).unwrap();
    let prepared = preview(
        None,
        None,
        &increment.scope.as_ref().unwrap().message_selection,
    )
    .unwrap();
    export_archive(
        "whatsapp-increment",
        "whatsapp",
        &fixture.owner.account_id,
        &prepared,
    );
    assert_eq!(whatsapp_planned_ids(increment), vec![1125]);
}

#[test]
fn automatic_repair_pages_past_empty_rows_and_stops_at_the_frozen_cursor() {
    let fixture = WhatsappBackupFixture::new();
    let day = november(13);
    fixture.message(1, day - 1, "outside lower bound");
    fixture.message(2, day, "");
    fixture.message(3, day, "");
    fixture.message(4, day + 1, "missing");
    fixture.message(5, day + 1, "last known");
    fixture.message(6, day + 1, "belongs to incremental scan");

    let upper = (day + 1, 5);
    let first = whatsapp::history_repair_page(
        &fixture.data, "chat@g.us", Some(day), None, upper, None, 2,
    ).unwrap();
    assert!(first.0.is_empty());
    assert_eq!(first.1.as_ref().unwrap().local_id, 3);
    let second = whatsapp::history_repair_page(
        &fixture.data, "chat@g.us", Some(day), None, upper, first.1, 3,
    ).unwrap();
    assert_eq!(
        second.0.iter().map(|(key, row)| (key.as_str(), row.local_id)).collect::<Vec<_>>(),
        [("srv:M4", 4), ("srv:M5", 5)],
    );
    assert!(second.1.is_none());
}


#[test]
fn removed_whatsapp_chat_does_not_block_other_backups() {
    let fixture = WhatsappBackupFixture::new();
    let time = Utc::now().timestamp() - 60;
    fixture.message(1, time, "still available");
    let names = ["deleted@g.us".into(), "chat@g.us".into()];
    let plan = plan_automatic_batch(&fixture.data, &fixture.value, &fixture.owner, &names)
        .unwrap()
        .unwrap();
    assert_eq!(plan.scope.unwrap().usernames, ["chat@g.us"]);
    let page = whatsapp::history_repair_page(
        &fixture.data, "deleted@g.us", None, None, (time, 1), None, 2,
    ).unwrap();
    assert!(page.0.is_empty());
    assert!(page.1.is_none());
}

#[test]
fn whatsapp_tail_can_plan_incremental_messages_after_restart() {
    let fixture = WhatsappBackupFixture::new();
    let at = november(23);
    let names: Vec<_> = (0..30000).map(|i| format!("{i:05}@g.us")).collect();
    let wanted = [names[1000].clone(), names[29999].clone()];
    let state = crate::large_scope_tests::large_scope(&fixture.owner, names, at);
    let revision = settings::load(&fixture.data).unwrap().settings_revision;
    settings::save(&fixture.data, &settings::AppSettings { settings_revision: revision, ..state }).unwrap();
    for (i, name) in wanted.iter().enumerate() {
        let pk = i as i64 + 3;
        fixture.db.execute("INSERT INTO ZWACHATSESSION VALUES(?1,?2,'Synthetic',0,NULL,0)", rusqlite::params![pk, name]).unwrap();
        fixture.db.execute("INSERT INTO ZWAMESSAGE VALUES(?1,?2,0,0,?3,'synthetic','new',NULL,?4)", rusqlite::params![pk, pk, at - 978307200, format!("test-{pk}")]).unwrap();
    }
    let reopened = settings::load(&fixture.data).unwrap();
    assert_eq!(config_runtime::upload_names(&reopened, &fixture.owner).count(), 30000);
    let job = plan_automatic_batch(&fixture.data, &reopened, &fixture.owner, &wanted).unwrap().unwrap();
    let selected = &job.scope.as_ref().unwrap().message_selection;
    assert_eq!(selected[&wanted[0]][0].local_id, 3);
    assert_eq!(selected[&wanted[1]][0].local_id, 4);
    assert_eq!(reopened.sync.cursors[&fixture.owner.account_id][&wanted[1]].local_id, 1);
}
