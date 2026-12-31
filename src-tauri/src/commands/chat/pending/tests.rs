use super::*;
use crate::settings::SyncCursor;

#[test]
fn pending_census_is_independent_of_the_loaded_pages_and_restores_by_owner() {
    for account in ["wx", "10000000208@s.whatsapp.net"] {
        let owner = owner(account);
        let selected = (1..=5000)
            .map(|i| format!("chat-{i:05}"))
            .collect::<Vec<_>>();
        let nonempty: HashSet<_> = [1, 50, 201, 1001, 3000, 5000]
            .into_iter()
            .map(|i| format!("chat-{i:05}"))
            .collect();
        let heads: HashMap<_, _> = selected
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    BackupHead::new(
                        if nonempty.contains(name) { NOW } else { 1 },
                        Some(1),
                        None,
                        b"",
                    ),
                )
            })
            .collect();
        let mut value = AppSettings::default();
        value.sync.owners.insert(account.into(), owner.clone());
        let mut index = Index::default();
        index.refresh(&selected, Vec::new(), heads.clone());
        let probe = |name: &str, range: Window, _| {
            Ok(Probe::Checked(
                (nonempty.contains(name) && range.position.is_none()).then_some(NOW),
            ))
        };
        let first = index.report(&value, &owner, "", 0, 2, NOW, Some(probe));
        assert_eq!((first.selected_count, first.pending_count), (5000, 6));
        assert!(!first.complete);
        assert!(first.unchecked_count > 0);
        assert_eq!(first.next_offset, Some(2));
        let mut all: Vec<_> = first
            .list
            .into_iter()
            .map(|item| item.session.username)
            .collect();
        let mut offset = first.next_offset;
        while let Some(next) = offset {
            let page = index.report(&value, &owner, "", next, 2, NOW, None::<TestProbe>);
            assert_eq!(page.revision, first.revision);
            offset = page.next_offset;
            all.extend(page.list.into_iter().map(|item| item.session.username));
        }
        assert_eq!(all.iter().cloned().collect::<HashSet<_>>(), nonempty);
        assert_eq!(all.len(), 6);
        for _ in 0..5000usize.div_ceil(PROBE_BUDGET) {
            index.report(&value, &owner, "", 0, 0, NOW, Some(probe));
        }
        let tail = index.report(&value, &owner, "05000", 0, 100, NOW, None::<TestProbe>);
        assert!(tail.complete);
        assert_eq!(tail.list[0].session.username, "chat-05000");

        let mut frozen = job(&owner, "chat-00100", "failed");
        // Duplicate observations of one conversation never add a second item.
        value
            .upload_queue
            .extend([frozen.clone(), job(&owner, "chat-05000", "processing")]);
        frozen.id = "second".into();
        value.upload_queue.push(frozen.clone());
        assert_eq!(
            index
                .report(&value, &owner, "", 0, 100, NOW, Some(probe))
                .pending_count,
            7
        );
        value.upload_queue.clear();
        value.sync.cursors.insert(
            account.into(),
            ["chat-00001", "chat-00050"]
                .into_iter()
                .map(|name| {
                    (
                        name.into(),
                        SyncCursor {
                            time: NOW,
                            local_id: 1,
                            boundary_count: Some(1),
                        },
                    )
                })
                .collect(),
        );
        assert_eq!(
            index
                .report(&value, &owner, "", 0, 100, NOW, Some(probe))
                .pending_count,
            4
        );

        let mut restarted = Index::default();
        restarted.refresh(&selected, Vec::new(), heads);
        assert_eq!(
            restarted
                .report(&value, &owner, "", 0, 100, NOW, Some(probe))
                .pending_count,
            4
        );
        let different_space = UploadOwner {
            space_id: "other".into(),
            ..owner.clone()
        };
        value.upload_queue.push(frozen);
        let mut other = Index::default();
        other.refresh(&[], Vec::new(), HashMap::new());
        assert_eq!(
            other
                .report(&value, &different_space, "", 0, 100, NOW, Some(probe))
                .pending_count,
            0
        );
    }
}

const NOW: i64 = 1_800_000_000;
type TestProbe = fn(&str, Window, Option<Continuation>) -> Result<Probe, String>;

fn owner(account: &str) -> UploadOwner {
    UploadOwner {
        account_id: account.into(),
        user_id: 7,
        space_id: "s".into(),
        base_url: "http://localhost".into(),
        device_id: "test".into(),
    }
}

fn job(owner: &UploadOwner, name: &str, status: &str) -> settings::UploadJob {
    settings::UploadJob {
        id: name.into(),
        account_id: owner.account_id.clone(),
        space_id: owner.space_id.clone(),
        owner: Some(owner.clone()),
        status: status.into(),
        scope: Some(settings::UploadScope {
            usernames: vec![name.into()],
            base_url: owner.base_url.clone(),
            since: None,
            until: None,
            message_selection: [(
                name.into(),
                vec![settings::MessageRef {
                    time: NOW,
                    local_id: 1,
                    source_shard: "synthetic".into(),
                }],
            )]
            .into(),
        }),
        ..Default::default()
    }
}
