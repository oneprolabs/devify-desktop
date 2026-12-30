//! Manual macOS benchmark. Run this ignored test by its exact name, by itself:
//! cargo test --offline --locked --manifest-path src-tauri/Cargo.toml --lib \
//!   task_store::storage_bench::actual_settings_updates -- --ignored --exact --nocapture
use super::{open, FILE};
use crate::{
    config_runtime,
    settings::{self, AppSettings, InitialChunk, InitialRange, SyncCursor, UploadJob, UploadOwner},
};
use mach2::mach_time::{mach_timebase_info, mach_timebase_info_data_t};
use rusqlite::ffi;
use serde_json::json;
use std::{
    cell::Cell,
    ffi::{c_char, c_int, CStr, OsStr},
    fs,
    mem::MaybeUninit,
    os::unix::ffi::OsStrExt,
    ptr,
    time::Instant,
};

thread_local! {
    static JOURNAL_LEN: Cell<Option<u64>> = const { Cell::new(None) };
}

// Observe file length just before DELETE-mode unlink. Delegate every operation
// to the same default VFS; do not change journal mode or sample by polling.
struct JournalProbe {
    original: *mut ffi::sqlite3_vfs,
    observed: Box<ffi::sqlite3_vfs>,
}

impl JournalProbe {
    fn install() -> Self {
        // This ignored benchmark must be the sole test because default VFS is global.
        unsafe {
            let original = ffi::sqlite3_vfs_find(ptr::null());
            assert!(!original.is_null());
            let mut observed = Box::new(*original);
            observed.zName = c"task-store-storage-bench".as_ptr();
            observed.pNext = ptr::null_mut();
            observed.xDelete = Some(observe_delete);
            assert_eq!(ffi::sqlite3_vfs_register(&mut *observed, 1), ffi::SQLITE_OK);
            Self { original, observed }
        }
    }
}

impl Drop for JournalProbe {
    fn drop(&mut self) {
        // All benchmark connections have closed before this probe is dropped.
        unsafe {
            ffi::sqlite3_vfs_unregister(&mut *self.observed);
            ffi::sqlite3_vfs_register(self.original, 1);
        }
    }
}

unsafe extern "C" fn observe_delete(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    sync_dir: c_int,
) -> c_int {
    if let Ok(len) = JOURNAL_LEN.try_with(|len| {
        (len.get().is_some()
            && CStr::from_ptr(name)
                .to_bytes()
                .ends_with(b"/client-tasks.sqlite-journal"))
        .then(|| fs::metadata(OsStr::from_bytes(CStr::from_ptr(name).to_bytes())).ok())
        .flatten()
        .map(|meta| meta.len())
    }) {
        if let Some(len) = len {
            let _ = JOURNAL_LEN.try_with(|total| total.set(Some(total.get().unwrap_or(0) + len)));
        }
    }
    // Registering as default linked the original immediately after our copy.
    let original = (*vfs).pNext;
    match original.as_ref().and_then(|v| v.xDelete) {
        Some(delete) => delete(original, name, sync_dir),
        None => ffi::SQLITE_IOERR_DELETE,
    }
}

fn usage() -> libc::rusage_info_v4 {
    let mut info = MaybeUninit::<libc::rusage_info_v4>::uninit();
    assert_eq!(
        unsafe {
            libc::proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V4,
                info.as_mut_ptr().cast(),
            )
        },
        0
    );
    unsafe { info.assume_init() }
}

fn name(index: usize) -> String {
    format!("fixture-{index:05}@g.us")
}

fn seed(s: &mut AppSettings, total: usize) {
    let account = "wechat-synthetic".to_string();
    let owner = UploadOwner {
        account_id: account.clone(),
        base_url: "https://fixture.example".into(),
        space_id: "fixture-space".into(),
        user_id: 1,
        device_id: "fixture-device".into(),
    };
    s.sync.activate_owner(&owner);
    s.sync.enabled = true;
    s.chat
        .allowed_usernames
        .insert(account.clone(), (0..total).map(name).collect());
    s.chat.initial_ranges.insert(
        account.clone(),
        (0..total)
            .map(|i| {
                (
                    name(i),
                    InitialRange {
                        since: Some(1_700_000_000),
                        until: None,
                    },
                )
            })
            .collect(),
    );
    let payload = config_runtime::payload(s, &account, false);
    s.runtime.sources.insert(
        account.clone(),
        config_runtime::Source {
            owner: Some(owner.clone()),
            completed: true,
            active: Some(payload.clone()),
            acknowledged: Some(payload),
            ..Default::default()
        },
    );
    let baseline = SyncCursor {
        time: 1_700_020_000,
        local_id: 10,
        boundary_count: Some(2),
    };
    for i in 0..total {
        if i % 2 == 0 {
            s.sync
                .cursors
                .entry(account.clone())
                .or_default()
                .insert(name(i), baseline);
        } else {
            s.sync
                .initial_progress
                .entry(account.clone())
                .or_default()
                .insert(
                    name(i),
                    InitialChunk {
                        since: Some(1_700_000_000),
                        until: Some(1_700_020_000),
                        baseline,
                        position: SyncCursor {
                            time: 1_700_010_000,
                            ..baseline
                        },
                        final_chunk: false,
                        space_id: owner.space_id.clone(),
                        base_url: owner.base_url.clone(),
                    },
                );
        }
    }
    s.upload_queue.push(UploadJob {
        id: "synthetic-job".into(),
        account_id: account,
        space_id: owner.space_id.clone(),
        owner: Some(owner),
        status: "processing".into(),
        ..Default::default()
    });
}

fn update_rows(s: &mut AppSettings, total: usize, changed: usize) {
    let account = "wechat-synthetic";
    for i in 0..changed {
        let index = i * total / changed + i % 2;
        let key = name(index);
        if index % 2 == 0 {
            s.sync
                .cursors
                .get_mut(account)
                .unwrap()
                .get_mut(&key)
                .unwrap()
                .local_id += 1;
        } else {
            s.sync
                .initial_progress
                .get_mut(account)
                .unwrap()
                .get_mut(&key)
                .unwrap()
                .position
                .local_id += 1;
        }
    }
    s.sync.last_message_count += 1;
    s.upload_queue[0].message = format!("synthetic update {}", s.sync.last_message_count);
}

fn changed_pages(before: &[u8], after: &[u8], page_size: usize) -> usize {
    before
        .chunks(page_size)
        .zip(after.chunks(page_size))
        .filter(|(a, b)| a != b)
        .count()
        + before.len().abs_diff(after.len()) / page_size
}

#[test]
#[ignore = "manual isolated benchmark: synthetic temporary databases only"]
fn actual_settings_updates() {
    let _probe = JournalProbe::install();
    let mut timebase = MaybeUninit::<mach_timebase_info_data_t>::uninit();
    assert_eq!(unsafe { mach_timebase_info(timebase.as_mut_ptr()) }, 0);
    let timebase = unsafe { timebase.assume_init() };
    let label =
        std::env::var("AIMYCHATS_STORAGE_BENCH_LABEL").unwrap_or_else(|_| "unlabeled".into());
    let focused = std::env::var_os("AIMYCHATS_STORAGE_BENCH_FOCUSED").is_some();
    println!();
    for total in [1_000, 5_000, 10_000, 30_000] {
        for changed in [0, 1, 8, 100] {
            if focused && (changed != 8 || total == 5_000) {
                continue;
            }
            let data = tempfile::tempdir().unwrap();
            settings::update(data.path(), |s| {
                seed(s, total);
                if focused {
                    let template = s.upload_queue[0].clone();
                    for index in 0..500 {
                        let mut job = template.clone();
                        job.id = format!("confirmed-fixture-{index:03}");
                        job.status = "completed".into();
                        job.covered = (0..64).map(|session| {
                            (name(session), SyncCursor { time: 1_700_020_000, local_id: index, boundary_count: Some(2) })
                        }).collect();
                        s.upload_queue.push(job);
                    }
                }
                Ok(())
            })
            .unwrap();
            let conn = open(data.path()).unwrap();
            let journal: String = conn
                .pragma_query_value(None, "journal_mode", |r| r.get(0))
                .unwrap();
            let synchronous: i64 = conn
                .pragma_query_value(None, "synchronous", |r| r.get(0))
                .unwrap();
            assert_eq!((journal.as_str(), synchronous), ("delete", 2));
            let page_size: usize = conn
                .pragma_query_value(None, "page_size", |r| r.get(0))
                .unwrap();
            for _ in 0..2 {
                settings::update(data.path(), |s| {
                    update_rows(s, total, changed);
                    Ok(())
                })
                .unwrap();
            }
            for sample in 1..=7 {
                let before = fs::read(data.path().join(FILE)).unwrap();
                JOURNAL_LEN.set(Some(0));
                let io_before = usage();
                let start = Instant::now();
                let result = settings::update(data.path(), |s| {
                    update_rows(s, total, changed);
                    Ok(())
                })
                .unwrap();
                let wall_us = start.elapsed().as_micros() as u64;
                let io_after = usage();
                let journal_len = JOURNAL_LEN.replace(None).unwrap();
                assert!(journal_len > 0, "no rollback journal unlink observed");
                let cpu_ticks = (io_after.ri_user_time - io_before.ri_user_time)
                    + (io_after.ri_system_time - io_before.ri_system_time);
                let cpu_us =
                    cpu_ticks * u64::from(timebase.numer) / (1_000 * u64::from(timebase.denom));
                assert_eq!(result.sync.last_message_count, sample + 2);
                drop(result);
                let after = fs::read(data.path().join(FILE)).unwrap();
                println!(
                    "{}",
                    json!({
                        "variant": label, "sessions": total, "changed_progress_rows": changed, "sample": sample,
                    "wall_us": wall_us, "cpu_us": cpu_us, "cpu_mach_ticks": cpu_ticks,
                        "rollback_journal_len_at_unlink": journal_len,
                        "page_size": page_size, "main_changed_pages": changed_pages(&before, &after, page_size),
                        "main_pages": after.len() / page_size,
                        "os_diskio_bytes_read": io_after.ri_diskio_bytesread - io_before.ri_diskio_bytesread,
                        "os_diskio_bytes_written": io_after.ri_diskio_byteswritten - io_before.ri_diskio_byteswritten,
                        "os_logical_writes": io_after.ri_logical_writes - io_before.ri_logical_writes,
                    })
                );
            }
            let state_size: usize = conn
                .query_row("SELECT length(CAST(body AS BLOB)) FROM state", [], |r| {
                    r.get(0)
                })
                .unwrap();
            let free: usize = conn
                .pragma_query_value(None, "freelist_count", |r| r.get(0))
                .unwrap();
            let reopened = settings::load(data.path()).unwrap();
            let account = "wechat-synthetic";
            assert_eq!(reopened.sync.cursors[account].len(), total / 2);
            assert_eq!(reopened.sync.initial_progress[account].len(), total / 2);
            for i in 0..changed {
                let index = i * total / changed + i % 2;
                let key = name(index);
                let id = if index % 2 == 0 {
                    reopened.sync.cursors[account][&key].local_id
                } else {
                    reopened.sync.initial_progress[account][&key]
                        .position
                        .local_id
                };
                assert_eq!(id, 19);
            }
            println!(
                "{}",
                json!({
                    "variant": label, "sessions": total, "changed_progress_rows": changed,
                    "state_body_bytes_after": state_size, "main_free_pages_after": free,
                })
            );
        }
    }
    let mut peak = MaybeUninit::<libc::rusage>::uninit();
    assert_eq!(
        unsafe { libc::getrusage(libc::RUSAGE_SELF, peak.as_mut_ptr()) },
        0
    );
    println!(
        "{}",
        json!({
            "variant": label, "process_peak_rss_bytes": unsafe { peak.assume_init().ru_maxrss },
        })
    );
}
