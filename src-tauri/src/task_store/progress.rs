//! Active account checkpoints; archived progress and upload intents stay inline
//! with their existing owner metadata.
use crate::settings::SyncSettings;
use rusqlite::{params, Connection, Row};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::HashMap;

const CURSOR: i64 = 0;
const INITIAL: i64 = 1;
type Entries<T> = HashMap<String, HashMap<String, T>>;
type Counts = HashMap<String, usize>;

pub(super) fn create(db: &Connection) -> Result<(), String> {
    db.execute_batch(
        "CREATE TABLE sync_progress(
            kind INTEGER NOT NULL CHECK(kind IN (0,1)),
            account_id TEXT NOT NULL,
            username TEXT NOT NULL,
            body TEXT NOT NULL,
            PRIMARY KEY(kind,account_id,username)
         ) WITHOUT ROWID;",
    )
    .map_err(|e| format!("初始化同步进度失败：{e}"))
}

/// Preserve empty account maps and detect missing or stray rows on load.
#[derive(Serialize, Deserialize)]
pub(super) struct Inventory {
    cursors: Counts,
    initial: Counts,
}

impl Inventory {
    pub(super) fn of(sync: &SyncSettings) -> Self {
        Self {
            cursors: counts(&sync.cursors),
            initial: counts(&sync.initial_progress),
        }
    }

    pub(super) fn load(self, db: &Connection, sync: &mut SyncSettings) -> Result<(), String> {
        sync.cursors
            .extend(self.cursors.keys().map(|id| (id.clone(), HashMap::new())));
        sync.initial_progress
            .extend(self.initial.keys().map(|id| (id.clone(), HashMap::new())));
        let mut statement = db
            .prepare("SELECT kind,account_id,username,body FROM sync_progress")
            .map_err(|e| format!("读取同步进度失败，请保留现场：{e}"))?;
        let mut rows = statement.query([]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            match row.get(0).map_err(|e| e.to_string())? {
                CURSOR => load_row(row, &mut sync.cursors)?,
                INITIAL => load_row(row, &mut sync.initial_progress)?,
                _ => return Err(incomplete()),
            }
        }
        if self
            .cursors
            .iter()
            .any(|(id, count)| sync.cursors[id].len() != *count)
            || self
                .initial
                .iter()
                .any(|(id, count)| sync.initial_progress[id].len() != *count)
        {
            return Err(incomplete());
        }
        Ok(())
    }

    /// Policy reads verify the inventory without materializing checkpoint bodies.
    pub(super) fn check_counts(&self, db: &Connection) -> Result<(), String> {
        let mut statement = db
            .prepare("SELECT kind,account_id,count(*) FROM sync_progress GROUP BY kind,account_id")
            .map_err(|e| format!("读取同步进度失败，请保留现场：{e}"))?;
        let mut rows = statement.query([]).map_err(|e| e.to_string())?;
        let mut groups = 0;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let expected = match row.get(0).map_err(|e| e.to_string())? {
                CURSOR => &self.cursors,
                INITIAL => &self.initial,
                _ => return Err(incomplete()),
            };
            let account = row.get_ref(1).map_err(|e| e.to_string())?;
            let count: usize = row.get(2).map_err(|e| e.to_string())?;
            if expected.get(account.as_str().map_err(|e| e.to_string())?) != Some(&count) {
                return Err(incomplete());
            }
            groups += 1;
        }
        if groups
            != self
                .cursors
                .values()
                .chain(self.initial.values())
                .filter(|&&n| n != 0)
                .count()
        {
            return Err(incomplete());
        }
        Ok(())
    }
}

fn counts<T>(entries: &Entries<T>) -> Counts {
    entries
        .iter()
        .map(|(id, entries)| (id.clone(), entries.len()))
        .collect()
}

fn incomplete() -> String {
    "任务数据库同步进度不完整，请保留现场，不要清空后重传。".into()
}

fn load_row<T: DeserializeOwned>(row: &Row<'_>, entries: &mut Entries<T>) -> Result<(), String> {
    let account = row.get_ref(1).map_err(|e| e.to_string())?;
    let rows = entries
        .get_mut(account.as_str().map_err(|e| e.to_string())?)
        .ok_or_else(incomplete)?;
    let username = row.get(2).map_err(|e| e.to_string())?;
    let body = row.get_ref(3).map_err(|e| e.to_string())?;
    let value = serde_json::from_str(body.as_str().map_err(|e| e.to_string())?)
        .map_err(|e| format!("同步进度格式无效，请保留现场：{e}"))?;
    if rows.insert(username, value).is_some() {
        return Err(incomplete());
    }
    Ok(())
}

pub(super) fn save(
    db: &Connection,
    previous: Option<&SyncSettings>,
    updated: &SyncSettings,
) -> Result<(), String> {
    // Only the checkpoint's current active account map is stored here. Owner
    // changes archive/restore that map in SyncSettings before this transaction.
    save_kind(db, CURSOR, previous.map(|s| &s.cursors), &updated.cursors)?;
    save_kind(
        db,
        INITIAL,
        previous.map(|s| &s.initial_progress),
        &updated.initial_progress,
    )
}

fn save_kind<T: PartialEq + Serialize>(
    db: &Connection,
    kind: i64,
    previous: Option<&Entries<T>>,
    updated: &Entries<T>,
) -> Result<(), String> {
    let mut upsert = db
        .prepare_cached(
            "INSERT INTO sync_progress(kind,account_id,username,body) VALUES(?1,?2,?3,?4)
         ON CONFLICT(kind,account_id,username) DO UPDATE SET body=excluded.body",
        )
        .map_err(|e| e.to_string())?;
    let mut remove = db
        .prepare_cached("DELETE FROM sync_progress WHERE kind=?1 AND account_id=?2 AND username=?3")
        .map_err(|e| e.to_string())?;
    for (id, items) in updated {
        let old = previous.and_then(|entries| entries.get(id));
        for (name, value) in items {
            if old.and_then(|items| items.get(name)) == Some(value) {
                continue;
            }
            let body = serde_json::to_string(value).map_err(|e| e.to_string())?;
            upsert
                .execute(params![kind, id, name, body])
                .map_err(|e| e.to_string())?;
        }
    }
    for (id, old) in previous.into_iter().flatten() {
        let current = updated.get(id);
        for name in old
            .keys()
            .filter(|name| !current.is_some_and(|items| items.contains_key(*name)))
        {
            remove
                .execute(params![kind, id, name])
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
