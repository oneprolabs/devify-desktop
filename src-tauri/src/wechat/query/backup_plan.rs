//! A short-lived reader over the local cache for one scheduled backup plan.
use super::{columns, md5_hex, open_readonly, pick, quote, upload_message_shards};
use crate::settings::MessageRef;
use rusqlite::Connection;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

pub(crate) struct BackupPlanReader {
    shards: Vec<Shard>,
    streaming_paths: Vec<PathBuf>,
}

const MAX_REUSED_CONNECTIONS: usize = 64;

struct Shard {
    name: String,
    connection: Connection,
    tables: HashSet<String>,
}

struct Transcript<'a> {
    shard: &'a Shard,
    table: String,
    time: String,
    local_id: String,
}

impl Shard {
    fn open(path: &Path) -> Result<Self, String> {
        let connection = open_readonly(path)?;
        let mut statement = connection
            .prepare("SELECT name FROM sqlite_master WHERE type='table'")
            .map_err(read_error)?;
        let tables = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(read_error)?
            .collect::<Result<_, _>>()
            .map_err(read_error)?;
        drop(statement);
        Ok(Self {
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            connection,
            tables,
        })
    }

    fn transcript(&self, table: &str) -> Result<Option<Transcript<'_>>, String> {
        if !self.tables.contains(table) {
            return Ok(None);
        }
        let cols = columns(&self.connection, table);
        let time = pick(&cols, &["create_time", "createTime", "timestamp"])
            .ok_or("备份消息库缺少时间字段，请检查本机记录后重试。")?;
        // Preserve the schema check before a plan can advance coverage.
        pick(&cols, &["message_content", "content"])
            .ok_or("备份消息库缺少内容字段，请检查本机记录后重试。")?;
        Ok(Some(Transcript {
            shard: self,
            table: quote(table),
            time: quote(time),
            local_id: quote(pick(&cols, &["local_id", "localId", "id"]).unwrap_or("rowid")),
        }))
    }
}

impl BackupPlanReader {
    pub(crate) fn open(cache: &Path) -> Result<Self, String> {
        match std::fs::metadata(cache.join("message")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    shards: Vec::new(),
                    streaming_paths: Vec::new(),
                });
            }
            Err(error) => return Err(format!("本地消息目录无法读取：{error}")),
            Ok(_) => {}
        }
        let paths = upload_message_shards(cache)?;
        if paths.len() > MAX_REUSED_CONNECTIONS {
            // Bound open handles, not the user's backup scope. Older accounts
            // with more shards still get the same strict oldest-first scan.
            return Ok(Self {
                shards: Vec::new(),
                streaming_paths: paths,
            });
        }
        let shards = paths
            .iter()
            .map(|path| Shard::open(path))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            shards,
            streaming_paths: Vec::new(),
        })
    }

    fn visit_transcripts(
        &self,
        username: &str,
        mut visit: impl FnMut(Transcript<'_>) -> Result<(), String>,
    ) -> Result<(), String> {
        let table = format!("Msg_{}", md5_hex(username));
        for shard in &self.shards {
            if let Some(transcript) = shard.transcript(&table)? {
                visit(transcript)?;
            }
        }
        for path in &self.streaming_paths {
            let shard = Shard::open(path)?;
            if let Some(transcript) = shard.transcript(&table)? {
                visit(transcript)?;
            }
        }
        Ok(())
    }

    pub(crate) fn latest_position(&self, username: &str) -> Result<Option<(i64, i64)>, String> {
        use rusqlite::OptionalExtension;
        let mut latest = None;
        self.visit_transcripts(username, |t| {
            let sql = format!(
                "SELECT {time}, {id} FROM {table} WHERE {time} IS NOT NULL ORDER BY {time} DESC, {id} DESC LIMIT 1",
                time = t.time, id = t.local_id, table = t.table,
            );
            let row = t
                .shard
                .connection
                .query_row(&sql, [], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()
                .map_err(read_error)?;
            latest = latest.max(row);
            Ok(())
        })?;
        Ok(latest)
    }

    pub(crate) fn count_at_time(&self, username: &str, timestamp: i64) -> Result<usize, String> {
        let mut count = 0;
        self.visit_transcripts(username, |t| {
            let sql = format!("SELECT count(*) FROM {} WHERE {} = ?1", t.table, t.time);
            count += t
                .shard
                .connection
                .query_row(&sql, [timestamp], |row| row.get::<_, usize>(0))
                .map_err(read_error)?;
            Ok(())
        })?;
        Ok(count)
    }

    pub(crate) fn page(
        &self,
        username: &str,
        since: Option<i64>,
        until: Option<i64>,
        limit: usize,
    ) -> Result<Vec<MessageRef>, String> {
        let limit = limit.clamp(1, 5000);
        let mut messages = Vec::new();
        self.visit_transcripts(username, |t| {
            let mut sql = format!(
                "SELECT {time}, {id} FROM {table} WHERE {time} IS NOT NULL",
                time = t.time,
                id = t.local_id,
                table = t.table,
            );
            if let Some(start) = since {
                sql.push_str(&format!(" AND {} >= {start}", t.time));
            }
            if let Some(end) = until {
                sql.push_str(&format!(" AND {} <= {}", t.time, end.saturating_sub(1)));
            }
            sql.push_str(&format!(
                " ORDER BY {}, {} LIMIT {limit}",
                t.time, t.local_id
            ));
            let mut statement = t.shard.connection.prepare(&sql).map_err(read_error)?;
            let rows = statement
                .query_map([], |row| {
                    Ok(MessageRef {
                        time: row.get(0)?,
                        local_id: row.get(1)?,
                        source_shard: t.shard.name.clone(),
                    })
                })
                .map_err(read_error)?;
            for row in rows {
                messages.push(row.map_err(read_error)?);
            }
            // Each shard contributes at most limit rows. Retain the earliest
            // refs after each merge only when necessary to bound memory.
            if messages.len() > limit {
                sort_and_truncate(&mut messages, limit);
            }
            Ok(())
        })?;
        sort_and_truncate(&mut messages, limit);
        Ok(messages)
    }
}

fn sort_and_truncate(messages: &mut Vec<MessageRef>, limit: usize) {
    messages.sort_by(|a, b| {
        (a.time, a.local_id, a.source_shard.as_str()).cmp(&(
            b.time,
            b.local_id,
            b.source_shard.as_str(),
        ))
    });
    messages.truncate(limit);
}

fn read_error(error: rusqlite::Error) -> String {
    format!("读取备份消息库失败：{error}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planning_preserves_cross_shard_order_and_end_exclusion() {
        let cache = tempfile::tempdir().unwrap();
        let message = cache.path().join("message");
        std::fs::create_dir(&message).unwrap();
        let table = format!("Msg_{}", md5_hex("chat"));
        for shard in 0..2 {
            let db = Connection::open(message.join(format!("message_{shard}.db"))).unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE {table}(local_id INTEGER, create_time INTEGER, message_content TEXT);
                 INSERT INTO {table} VALUES (2, 99, 'before'), (2, 100, 'shared'), (3, 101, 'outside');"
            )).unwrap();
        }
        let reader = BackupPlanReader::open(cache.path()).unwrap();
        assert_eq!(reader.latest_position("chat").unwrap(), Some((101, 3)));
        assert_eq!(reader.count_at_time("chat", 100).unwrap(), 2);
        let lightweight = reader.page("chat", Some(100), Some(101), 2).unwrap();
        let previous: Vec<_> =
            super::super::upload_page(cache.path(), "chat", Some(100), Some(101), None, 2)
                .unwrap()
                .into_iter()
                .map(|row| MessageRef {
                    time: row.time,
                    local_id: row.local_id,
                    source_shard: row.source_shard,
                })
                .collect();
        assert_eq!(lightweight, previous);
        assert!(reader.page("missing", None, None, 2).unwrap().is_empty());
    }
    #[test]
    fn more_than_64_shards_stream_without_dropping_or_skipping_corruption() {
        let cache = tempfile::tempdir().unwrap();
        let message = cache.path().join("message");
        std::fs::create_dir(&message).unwrap();
        let table = format!("Msg_{}", md5_hex("chat"));
        for shard in 0..65 {
            let db = Connection::open(message.join(format!("message_{shard:03}.db"))).unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE {table}(local_id INTEGER, create_time INTEGER, message_content TEXT);
                 INSERT INTO {table} VALUES (1, {shard}, 'fixture');"
            ))
            .unwrap();
        }
        let reader = BackupPlanReader::open(cache.path()).unwrap();
        assert_eq!(reader.shards.len(), 0);
        assert_eq!(reader.streaming_paths.len(), 65);
        assert_eq!(reader.latest_position("chat").unwrap(), Some((64, 1)));
        assert_eq!(reader.count_at_time("chat", 64).unwrap(), 1);
        let refs = reader.page("chat", Some(0), Some(65), 65).unwrap();
        assert_eq!(refs.len(), 65);
        assert_eq!(refs.first().unwrap().time, 0);
        assert_eq!(refs.last().unwrap().time, 64);
        assert_eq!(
            reader.page("chat", Some(0), Some(65), 3).unwrap(),
            refs[..3]
        );
        std::fs::write(message.join("message_064.db"), b"not a database").unwrap();
        assert!(reader.page("chat", Some(0), Some(65), 3).is_err());
    }
}
