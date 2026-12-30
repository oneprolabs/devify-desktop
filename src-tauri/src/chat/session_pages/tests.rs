use super::*;
use rusqlite::Connection;

fn scope() -> Scope {
    Scope {
        data: PathBuf::from("synthetic-data"),
        owner: UploadOwner {
            base_url: "http://localhost".into(),
            space_id: "test-space".into(),
            account_id: "wx_local".into(),
            user_id: 1,
            device_id: "test-device".into(),
        },
        revision: (1, 2),
        search: String::new(),
    }
}

fn session(username: impl Into<String>, last_time: Option<i64>) -> SessionItem {
    SessionItem {
        username: username.into(),
        display: "Synthetic conversation".into(),
        last_time,
        is_group: false,
        member_count: None,
        preview: None,
        unread: None,
        community: None,
    }
}

fn catalog(count: usize) -> Vec<SessionItem> {
    (0..count)
        .map(|i| session(format!("wxid_{i:012x}"), Some((count - i) as i64)))
        .collect()
}

fn token(n: usize) -> String {
    format!("aaaaaaaa-bbbb-cccc-dddd-{n:012x}")
}

fn no_catalog() -> Result<Vec<SessionItem>, String> {
    panic!("a live or stale continuation must not read a new catalog")
}

fn at(
    cache: &Mutex<Cache>,
    scope: &Scope,
    number: usize,
    offset: usize,
    limit: usize,
    now: Instant,
    read: impl FnOnce() -> Result<Vec<SessionItem>, String>,
) -> Result<Vec<String>, String> {
    page_in(
        cache,
        scope.clone(),
        &token(number),
        offset,
        limit,
        || now,
        read,
    )
}

#[test]
fn fifty_same_directory_refreshes_share_one_measured_id_roster() {
    const COUNT: usize = 50_003;
    let scope = scope();
    let cache = Mutex::new(Cache::new(MEMORY_BUDGET, SPILL_BUDGET));
    let now = Instant::now();
    let rows = catalog(COUNT);
    let old_roster_bytes = rows.capacity() * size_of::<SessionItem>()
        + rows
            .iter()
            .map(|row| row.username.capacity() + row.display.capacity())
            .sum::<usize>();
    let expected_payload =
        (COUNT + 1) * size_of::<u32>() + rows.iter().map(|row| row.username.len()).sum::<usize>();
    let empty = cache.lock().unwrap().usage().memory;

    let first = at(&cache, &scope, 0, 0, 100, now, || Ok(rows.clone())).unwrap();
    let one = cache.lock().unwrap().usage().memory;
    for refresh in 1..=50 {
        let head = at(&cache, &scope, refresh, 0, 100, now, || {
            let mut refreshed = rows.clone();
            refreshed[0].display = format!("Presentation refresh {refresh}");
            refreshed[0].last_time = Some(COUNT as i64 + refresh as i64);
            Ok(refreshed)
        })
        .unwrap();
        assert_eq!(head, first);
    }

    {
        let cache = cache.lock().unwrap();
        let usage = cache.usage();
        assert_eq!(cache.entries.len(), 51);
        let shared = &cache.entries[0].roster;
        assert!(cache
            .entries
            .iter()
            .all(|entry| Arc::ptr_eq(&entry.roster, shared)));
        assert_eq!(shared.layout.bytes, expected_payload);
        assert_eq!(usage.memory, one);
        assert_eq!(usage.spill, 0);
        assert!((empty + expected_payload..empty + expected_payload + 1024).contains(&one));
        assert!(one < MEMORY_BUDGET);
        eprintln!(
            "{COUNT} synthetic sessions: old 40 roster payloads = {} logical bytes; \
             new cache after 50 refreshes = {} logical bytes ({} packed roster bytes)",
            old_roster_bytes * 40,
            usage.memory,
            expected_payload,
        );
    }

    for number in [0, 50] {
        let tail = at(&cache, &scope, number, COUNT - 2, 100, now, no_catalog).unwrap();
        assert_eq!(
            tail,
            [
                rows[COUNT - 2].username.clone(),
                rows[COUNT - 1].username.clone()
            ]
        );
        assert!(at(&cache, &scope, number, usize::MAX, 100, now, no_catalog)
            .unwrap()
            .is_empty());
    }
}

#[test]
fn repeated_token_keeps_the_first_published_order_even_if_opens_overlap() {
    let scope = scope();
    let cache = Mutex::new(Cache::new(MEMORY_BUDGET, SPILL_BUDGET));
    let now = Instant::now();
    let before = || vec![session("alpha", Some(3)), session("beta", Some(2))];
    let after = || {
        vec![
            session("beta", Some(3)),
            session("alpha", Some(2)),
            session("beta", Some(1)),
            session("aardvark", Some(2)),
        ]
    };

    let first = at(&cache, &scope, 0, 0, 1, now, || {
        // A refresh wins admission while an earlier first-page catalog read is in flight.
        assert!(
            cache.try_lock().is_ok(),
            "catalog reads must be outside the cache lock"
        );
        assert_eq!(
            at(&cache, &scope, 0, 0, 1, now, || Ok(after())).unwrap(),
            ["beta"]
        );
        Ok(before())
    })
    .unwrap();
    assert_eq!(first, ["beta"]);
    assert_eq!(at(&cache, &scope, 0, 0, 1, now, no_catalog).unwrap(), first);
    assert_eq!(
        at(&cache, &scope, 0, 1, 100, now, no_catalog).unwrap(),
        ["aardvark", "alpha"]
    );
    assert_eq!(
        at(&cache, &scope, 1, 0, 100, now, || Ok(before())).unwrap(),
        ["alpha", "beta"]
    );
    assert_eq!(
        at(&cache, &scope, 0, 1, 100, now, no_catalog).unwrap(),
        ["aardvark", "alpha"]
    );
    assert_eq!(cache.lock().unwrap().entries.len(), 2);
}

#[test]
fn token_lookup_and_roster_sharing_require_the_exact_scope() {
    let original = scope();
    let cache = Mutex::new(Cache::new(MEMORY_BUDGET, SPILL_BUDGET));
    let now = Instant::now();
    let rows = catalog(3);
    at(&cache, &original, 0, 0, 1, now, || Ok(rows.clone())).unwrap();

    let mut variants = Vec::new();
    macro_rules! change {
        ($($field:ident).+ = $value:expr) => {{
            let mut scope = original.clone();
            scope.$($field).+ = $value;
            variants.push(scope);
        }};
    }
    change!(data = PathBuf::from("other-data"));
    change!(search = "other query".into());
    change!(owner.account_id = "other-account".into());
    change!(owner.base_url = "https://other.invalid".into());
    change!(owner.space_id = "other-space".into());
    change!(owner.user_id = 2);
    change!(owner.device_id = "other-device".into());
    variants.push(Scope {
        revision: (3, 2),
        ..original.clone()
    });
    variants.push(Scope {
        revision: (1, 3),
        ..original.clone()
    });

    for variant in &variants {
        assert_eq!(
            at(&cache, variant, 0, 1, 1, now, no_catalog).unwrap_err(),
            EXPIRED
        );
        at(&cache, variant, 0, 0, 1, now, || Ok(rows.clone())).unwrap();
    }
    assert_eq!(
        at(&cache, &original, 0, 1, 100, now, no_catalog).unwrap(),
        [rows[1].username.clone(), rows[2].username.clone()]
    );
    let cache = cache.lock().unwrap();
    let unique: HashSet<_> = cache
        .entries
        .iter()
        .map(|entry| Arc::as_ptr(&entry.roster))
        .collect();
    assert_eq!(
        unique.len(),
        1 + variants.len(),
        "other scopes must not share even identical IDs"
    );
}

#[test]
fn idle_expiry_is_per_token_and_a_stale_continuation_does_not_revive_it() {
    let scope = scope();
    let cache = Mutex::new(Cache::new(MEMORY_BUDGET, SPILL_BUDGET));
    let now = Instant::now();
    let before_expiry = now + IDLE_TTL - Duration::from_secs(1);
    let expires = now + IDLE_TTL;
    for number in [0, 1] {
        at(&cache, &scope, number, 0, 1, now, || Ok(catalog(2))).unwrap();
    }
    at(&cache, &scope, 1, 1, 1, before_expiry, no_catalog).unwrap();
    assert_eq!(
        at(&cache, &scope, 0, 1, 1, expires, no_catalog).unwrap_err(),
        EXPIRED
    );
    at(&cache, &scope, 1, 1, 1, expires, no_catalog).unwrap();
    assert_eq!(
        at(&cache, &scope, 1, 1, 1, expires + IDLE_TTL, no_catalog).unwrap_err(),
        EXPIRED
    );
    assert!(cache.lock().unwrap().entries.is_empty());
    at(&cache, &scope, 2, 0, 1, expires + IDLE_TTL, || {
        Ok(catalog(2))
    })
    .unwrap();
}

#[test]
fn total_memory_budget_evicts_the_least_recently_used_token() {
    let scope = scope();
    let base = Cache::new(MEMORY_BUDGET, SPILL_BUDGET).usage().memory;
    let budget = base + 3_600; // Two of these rosters fit, but three do not.
    let cache = Mutex::new(Cache::new(budget, SPILL_BUDGET));
    let now = Instant::now();
    let rows = |n| {
        vec![
            session(format!("{}{n}", "x".repeat(1400)), Some(2)),
            session(format!("tail-{n}"), Some(1)),
        ]
    };
    for number in [0, 1] {
        at(&cache, &scope, number, 0, 1, now, || Ok(rows(number))).unwrap();
    }
    assert_eq!(
        at(&cache, &scope, 0, 1, 1, now, no_catalog).unwrap(),
        ["tail-0"]
    );
    at(&cache, &scope, 2, 0, 1, now, || Ok(rows(2))).unwrap();

    assert_eq!(
        at(&cache, &scope, 1, 1, 1, now, no_catalog).unwrap_err(),
        EXPIRED
    );
    for number in [0, 2] {
        assert_eq!(
            at(&cache, &scope, number, 1, 1, now, no_catalog).unwrap(),
            [format!("tail-{number}")]
        );
    }
    let usage = cache.lock().unwrap().usage();
    assert!(usage.memory <= budget);
    assert_eq!(usage.spill, 0);
}

#[test]
fn oversized_roster_spills_shares_and_keeps_its_exact_tail() {
    let scope = scope();
    let base = Cache::new(MEMORY_BUDGET, SPILL_BUDGET).usage().memory;
    const COUNT: usize = 30_101;
    let mut rows = catalog(COUNT);
    rows[COUNT - 2].username = "合成会话@chatroom".into();
    let packed_bytes = (rows.len() + 1) * size_of::<u32>()
        + rows.iter().map(|row| row.username.len()).sum::<usize>();
    let cache = Mutex::new(Cache::new(base + 4_096, packed_bytes));
    let now = Instant::now();
    for number in [0, 1] {
        at(&cache, &scope, number, 0, 100, now, || Ok(rows.clone())).unwrap();
        assert_eq!(
            at(&cache, &scope, number, rows.len() - 2, 100, now, no_catalog).unwrap(),
            [
                rows[rows.len() - 2].username.clone(),
                rows.last().unwrap().username.clone()
            ]
        );
    }
    {
        let cache = cache.lock().unwrap();
        let usage = cache.usage();
        assert!(usage.memory <= base + 4_096);
        assert_eq!(usage.spill, packed_bytes);
        assert!(Arc::ptr_eq(
            &cache.entries[0].roster,
            &cache.entries[1].roster
        ));
        let StoredIds::Spill(file) = &cache.entries[0].roster.ids else {
            panic!("roster exceeds the configured RAM budget");
        };
        assert_eq!(
            file.lock().unwrap().metadata().unwrap().len(),
            packed_bytes as u64
        );
    }

    assert_eq!(
        at(&cache, &scope, 2, 0, 100, now, || {
            let mut oversized = rows.clone();
            oversized.push(session("cannot-fit", None));
            Ok(oversized)
        })
        .unwrap_err(),
        TOO_LARGE
    );
    // Failure to admit a new snapshot must not remove the existing continuations.
    assert_eq!(
        at(&cache, &scope, 2, 100, 100, now, no_catalog).unwrap_err(),
        EXPIRED
    );
    assert_eq!(
        at(&cache, &scope, 0, rows.len() - 1, 100, now, no_catalog).unwrap(),
        [rows.last().unwrap().username.clone()]
    );

    // Same IDs and size, different order: a second distinct spill must evict
    // both aliases of the first one to fit the byte budget.
    let old_tail = rows[rows.len() - 2].username.clone();
    at(&cache, &scope, 3, 0, 100, now, || {
        let mut moved = rows;
        let count = moved.len() as i64;
        moved.last_mut().unwrap().last_time = Some(count + 1);
        Ok(moved)
    })
    .unwrap();
    for number in [0, 1] {
        assert_eq!(
            at(&cache, &scope, number, 100, 100, now, no_catalog).unwrap_err(),
            EXPIRED
        );
    }
    assert_eq!(
        at(&cache, &scope, 3, COUNT - 1, 100, now, no_catalog).unwrap(),
        [old_tail]
    );
    assert_eq!(cache.lock().unwrap().usage().spill, packed_bytes);
}

#[test]
fn missing_details_get_bounded_placeholders_in_frozen_order() {
    let missing = format!("{}@chatroom", "群".repeat(180));
    let ids = vec!["alpha".into(), missing.clone(), "beta".into()];
    let mut current = session("beta", Some(99));
    current.display = "Current beta".into();
    current.preview = Some("Current preview".into());
    let rows = present(
        ids.clone(),
        vec![
            current,
            session("not-in-roster", Some(100)),
            session("alpha", None),
        ],
        false,
    );
    assert_eq!(
        rows.iter()
            .map(|row| row.username.clone())
            .collect::<Vec<_>>(),
        ids
    );
    let placeholder = &rows[1];
    assert_eq!(placeholder.username, missing);
    assert!(placeholder.is_group);
    assert!(placeholder.display.chars().count() <= 121);
    assert_eq!(placeholder.last_time, None);
    assert_eq!(placeholder.preview, None);
    assert_eq!(rows[2].display, "Current beta");
    assert_eq!(rows[2].preview.as_deref(), Some("Current preview"));
    assert!(present(vec!["123@g.us".into()], Vec::new(), true)[0].is_group);
}

#[test]
fn both_rosters_keep_the_tail_when_activity_moves_across_pages() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("session")).unwrap();
    let wx = Connection::open(dir.path().join("session/session.db")).unwrap();
    wx.execute_batch("CREATE TABLE Session(username TEXT PRIMARY KEY, last_timestamp INTEGER, display_name TEXT);").unwrap();
    let wa_path = dir.path().join("synthetic-wa.sqlite");
    let wa = Connection::open(&wa_path).unwrap();
    wa.execute_batch("CREATE TABLE ZWACHATSESSION(Z_PK INTEGER PRIMARY KEY,ZCONTACTJID TEXT,ZLASTMESSAGEDATE REAL,ZPARTNERNAME TEXT);").unwrap();
    let old_db = std::env::var_os("WECHATIFY_WHATSAPP_DB");
    std::env::set_var("WECHATIFY_WHATSAPP_DB", &wa_path);
    struct Restore(Option<std::ffi::OsString>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(old) = &self.0 {
                std::env::set_var("WECHATIFY_WHATSAPP_DB", old);
            } else {
                std::env::remove_var("WECHATIFY_WHATSAPP_DB");
            }
        }
    }
    let _restore = Restore(old_db);
    let cache = Mutex::new(Cache::new(MEMORY_BUDGET, SPILL_BUDGET));
    let now = Instant::now();
    for count in [999, 1000, 1001, 3000, 5000, 10000, 30000, 30101] {
        wx.execute("DELETE FROM Session", []).unwrap();
        wa.execute("DELETE FROM ZWACHATSESSION", []).unwrap();
        wx.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1) INSERT INTO Session SELECT printf('wx%05d',i), ?1-i, 'Synthetic' FROM n", [count]).unwrap();
        wa.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<?1) INSERT INTO ZWACHATSESSION SELECT i,printf('%05d@s.whatsapp.net',i), ?1-i, 'Synthetic' FROM n", [count]).unwrap();
        for whatsapp in [false, true] {
            let mut scope = scope();
            scope.data = dir.path().to_owned();
            if whatsapp {
                scope.owner.account_id = "12345678@s.whatsapp.net".into();
            }
            let load = || {
                if whatsapp {
                    crate::whatsapp::session_catalog(dir.path())
                } else {
                    crate::wechat::query::session_catalog(dir.path())
                }
            };
            let baseline: Vec<_> = load()
                .unwrap()
                .into_iter()
                .map(|row| row.username)
                .collect();
            let mut seen = at(&cache, &scope, count as usize, 0, 100, now, load).unwrap();
            // The last unloaded session jumps to the front of a live list.
            if whatsapp {
                wa.execute(
                    "UPDATE ZWACHATSESSION SET ZLASTMESSAGEDATE=999999 WHERE Z_PK=?1",
                    [count],
                )
                .unwrap();
            } else {
                wx.execute(
                    "UPDATE Session SET last_timestamp=999999 WHERE username=?1",
                    [baseline.last().unwrap()],
                )
                .unwrap();
            }
            let fresh = at(&cache, &scope, count as usize + 100_000, 0, 100, now, load).unwrap();
            assert_eq!(fresh.first(), baseline.last());
            for offset in (100..=count as usize).step_by(100) {
                seen.extend(
                    at(&cache, &scope, count as usize, offset, 100, now, no_catalog).unwrap(),
                );
            }
            assert_eq!(seen, baseline);
            assert_eq!(seen.len(), count as usize);
        }
    }
}
