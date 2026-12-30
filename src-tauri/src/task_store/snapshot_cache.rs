//! Reuse at most one immutable settings snapshot; SQLite remains authoritative.
//! The monitor connection detects every committed write, including writes from
//! another process that did not increment the application's settings revision.
use super::{open, read_snapshot, AppSettings, FILE};
use rusqlite::Connection;
use std::{
    fs,
    io::ErrorKind,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

static CACHE: Mutex<Option<Entry>> = Mutex::new(None);

type Identity = (u64, u64);

struct Entry {
    data: PathBuf,
    identity: Identity,
    monitor: Connection,
    generation: i64,
    full: Option<Arc<AppSettings>>,
    policy: Option<Arc<AppSettings>>,
}

fn identity(data: &Path) -> Result<Option<Identity>, String> {
    match fs::metadata(data.join(FILE)) {
        Ok(m) => Ok(Some((m.dev(), m.ino()))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn generation(connection: &Connection) -> Result<i64, String> {
    connection
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .map_err(|e| format!("读取任务数据库版本失败：{e}"))
}

pub(super) fn load(data: &Path, policy_only: bool) -> Result<Option<Arc<AppSettings>>, String> {
    let mut cache = CACHE.lock().map_err(|_| "无法锁定任务快照。")?;
    let Some(file) = identity(data)? else {
        if cache.as_ref().is_some_and(|old| old.data == data) {
            *cache = None;
        }
        return Ok(None);
    };
    if cache
        .as_ref()
        .is_none_or(|old| old.data != data || old.identity != file)
    {
        let monitor = open(data)?;
        if identity(data)? != Some(file) {
            return Err("任务数据库已更换，请重新读取。".into());
        }
        *cache = Some(Entry {
            data: data.to_owned(),
            identity: file,
            generation: generation(&monitor)?,
            monitor,
            full: None,
            policy: None,
        });
    }
    let entry = cache.as_mut().expect("cache entry just initialized");
    let revision = generation(&entry.monitor)?;
    if entry.generation != revision {
        entry.full = None;
        entry.policy = None;
        entry.generation = revision;
    }
    if let Some(value) = entry.full.as_ref().or_else(|| {
        if policy_only {
            entry.policy.as_ref()
        } else {
            None
        }
    }) {
        return Ok(Some(value.clone()));
    }
    let value = read_snapshot(&mut entry.monitor, policy_only)?.map(Arc::new);
    // If a writer committed during the read, the returned snapshot was still
    // valid for that transaction but cannot be cached for future readers.
    if generation(&entry.monitor)? == revision && identity(data)? == Some(file) {
        if policy_only {
            entry.policy = value.clone();
        } else {
            entry.full = value.clone();
            entry.policy = None;
        }
    }
    Ok(value)
}

pub(super) fn invalidate(data: &Path) {
    // Called after commit, never while a SQLite transaction or network lock is held.
    if let Ok(mut cache) = CACHE.lock() {
        if let Some(entry) = cache.as_mut().filter(|entry| entry.data == data) {
            entry.full = None;
            entry.policy = None;
        }
    }
}
