//! Strict position-only reads for the bounded pending conversation census.
use super::*;
use crate::chat::backup_checks::Window;
use rusqlite::OptionalExtension;
use std::hash::{DefaultHasher, Hash, Hasher};

pub(crate) fn stamp(cache: &Path) -> Result<String, String> {
    let session = cache.join("session/session.db");
    if !session.is_file() {
        return Err("会话数据库尚不可读。".into());
    }
    let mut hash = DefaultHasher::new();
    for path in std::iter::once(session).chain(upload_message_shards(cache)?) {
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        for file in [&path, &PathBuf::from(wal)] {
            file.hash(&mut hash);
            match std::fs::metadata(file) {
                Ok(meta) => {
                    meta.len().hash(&mut hash);
                    meta.modified().map_err(|e| e.to_string())?.hash(&mut hash);
                    #[cfg(unix)]
                    std::os::unix::fs::MetadataExt::ino(&meta).hash(&mut hash);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    Ok(format!("{:016x}", hash.finish()))
}

pub(crate) struct Reader(Vec<(Connection, HashSet<String>)>);

impl Reader {
    pub fn open(cache: &Path) -> Result<Self, String> {
        let mut shards = Vec::new();
        for path in upload_message_shards(cache)? {
            let conn = open_readonly(&path)?;
            let names = {
                let mut stmt = conn
                    .prepare("SELECT name FROM sqlite_master WHERE type='table'")
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |row| row.get(0))
                    .map_err(|e| e.to_string())?;
                rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
            };
            shards.push((conn, names));
        }
        if shards.is_empty() {
            return Err("消息数据库尚不可读。".into());
        }
        Ok(Self(shards))
    }

    pub fn probe(&self, name: &str, window: Window, now: i64) -> Result<Option<i64>, String> {
        let table = format!("Msg_{}", md5_hex(name));
        let mut latest = None;
        let mut boundary = 0usize;
        for (conn, names) in &self.0 {
            if !names.contains(&table) {
                continue;
            }
            let cols = columns(conn, &table);
            let time = quote(
                pick(&cols, &["create_time", "createTime", "timestamp"])
                    .ok_or("消息库缺少时间字段。")?,
            );
            let id = quote(pick(&cols, &["local_id", "localId", "id"]).unwrap_or("rowid"));
            let table = quote(&table);
            let mut sql = format!("SELECT {time}, {id} FROM {table} WHERE {time} IS NOT NULL");
            // These are typed local timestamps, not identifiers or user input.
            if let Some(since) = window.since(now) {
                sql.push_str(&format!(" AND {time} >= {since}"));
            }
            if let Some(until) = window.until {
                sql.push_str(&format!(" AND {time} < {until}"));
            }
            sql.push_str(&format!(" ORDER BY {time} DESC, {id} DESC LIMIT 1"));
            let pos: Option<(i64, i64)> = conn
                .query_row(&sql, [], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()
                .map_err(|e| e.to_string())?;
            latest = latest.max(pos);
            if let (Some(cursor), Some((second, _))) = (window.position, pos) {
                if second == cursor.time {
                    let count: usize = conn
                        .query_row(
                            &format!("SELECT COUNT(*) FROM {table} WHERE {time} = ?1"),
                            [second],
                            |row| row.get(0),
                        )
                        .map_err(|e| e.to_string())?;
                    boundary = boundary.saturating_add(count);
                }
            }
        }
        Ok(latest
            .filter(|&pos| {
                window
                    .position
                    .is_none_or(|cursor| !cursor.covers_boundary(pos, boundary))
            })
            .map(|pos| pos.0))
    }
}
