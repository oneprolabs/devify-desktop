use super::*;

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
        state.observe(heads.clone(), Some(&cursors), None);
        state.checked(now, Some("original".into()));
        assert!(!state.pending());
        assert!(!state.probe_due(now + Duration::from_secs(10)));
        assert!(state.probe_due(now + Duration::from_secs(31)));
        let mut changed = heads;
        for name in &names[total - active..] {
            changed.insert(name.clone(), newer);
        }
        state.observe(changed, Some(&cursors), None);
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
