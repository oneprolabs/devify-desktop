//! Disposable scheduling observations. They cannot establish server coverage.
use crate::settings::{InitialChunk, InitialRange, SyncCursor, UploadOwner};
use crate::{chat::backup_heads::BackupHead, task_store};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path};

pub(crate) type Fingerprint = [u8; 16];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub position: Option<SyncCursor>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    recent: bool,
}

impl Window {
    pub fn new(
        cursor: Option<SyncCursor>,
        progress: Option<&InitialChunk>,
        range: Option<&InitialRange>,
    ) -> Self {
        let position = progress.map(|chunk| chunk.position).or(cursor);
        Self {
            position,
            since: position
                .map(|pos| pos.time)
                .or_else(|| range.and_then(|r| r.since)),
            until: if cursor.is_some() {
                None
            } else {
                progress
                    .and_then(|chunk| chunk.until)
                    .or_else(|| range.and_then(|r| r.until))
                    .or_else(|| progress.map(|chunk| chunk.baseline.time.saturating_add(1)))
            },
            recent: position.is_none() && range.is_none(),
        }
    }

    pub fn since(self, now: i64) -> Option<i64> {
        self.since
            .or_else(|| self.recent.then(|| now.saturating_sub(7 * 86_400)))
    }
}

/// Scope fingerprints match across launches; version changes invalidate hints, not progress.
pub(crate) fn fingerprint(
    head: Option<&BackupHead>,
    stamp: Option<&str>,
    range: Option<&InitialRange>,
    cursor: Option<&SyncCursor>,
    progress: Option<&InitialChunk>,
) -> Fingerprint {
    // Without a position hint, invalidate on a source revision change rather
    // than treating a missing summary row as permanent absence of messages.
    let absence_stamp = head.is_none().then_some(stamp).flatten();
    let serialized = serde_json::to_vec(&(head, absence_stamp, range, cursor, progress))
        .expect("only primitive backup checkpoint fields");
    let mut hash = Sha256::new();
    hash.update(b"desktop-backup-check-v1\0");
    hash.update(serialized);
    hash.finalize()[..16].try_into().unwrap()
}

fn scope(owner: &UploadOwner) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(owner).expect("only primitive owner fields")).into()
}

fn check_table(conn: &Connection) -> Result<bool, String> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name='backup_empty_checks'",
        [],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map(|row| row.is_some())
    .map_err(|error| error.to_string())
}

pub(crate) fn load(
    data: &Path,
    owner: &UploadOwner,
) -> Result<HashMap<String, Fingerprint>, String> {
    let conn = task_store::open(data)?;
    if !check_table(&conn)? {
        return Ok(HashMap::new());
    }
    let mut stmt = conn
        .prepare("SELECT username,fingerprint FROM backup_empty_checks WHERE scope=?1")
        .map_err(|error| error.to_string())?;
    let rows = stmt
        .query_map([scope(owner).as_slice()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<_, _>>()
        .map_err(|error| error.to_string())
}

/// Called after a successful bounded planner commit. A crash before this write just
/// repeats a harmless local probe. Never save a check for a message waiting for upload.
pub(crate) fn save_empty(
    data: &Path,
    owner: &UploadOwner,
    empty: &[(String, Fingerprint)],
) -> Result<(), String> {
    if empty.is_empty() {
        return Ok(());
    }
    let mut conn = task_store::open(data)?;
    let tx = conn.transaction().map_err(|error| error.to_string())?;
    let has_state: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='state')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    if !has_state {
        return Err("任务数据库尚未初始化。".into());
    }
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS backup_empty_checks(
        scope BLOB NOT NULL, username TEXT NOT NULL, fingerprint BLOB NOT NULL,
        checked_at INTEGER NOT NULL, PRIMARY KEY(scope, username)) WITHOUT ROWID",
    )
    .map_err(|error| error.to_string())?;
    let scope = scope(owner);
    let now = chrono::Utc::now().timestamp();
    {
        let mut write = tx.prepare("INSERT INTO backup_empty_checks VALUES(?1,?2,?3,?4)
            ON CONFLICT(scope,username) DO UPDATE SET fingerprint=excluded.fingerprint,checked_at=excluded.checked_at
            WHERE fingerprint<>excluded.fingerprint").map_err(|error| error.to_string())?;
        for (name, key) in empty {
            write
                .execute(params![scope.as_slice(), name, key.as_slice(), now])
                .map_err(|error| error.to_string())?;
        }
    }
    tx.commit().map_err(|error| error.to_string())
}
