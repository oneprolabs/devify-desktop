//! History reconciliation needs only identity columns. Avoid opening contacts,
//! mapping senders, or decoding message bodies on each background page.
use super::*;

pub(crate) struct Key {
    pub cursor: MessageCursor,
    pub server_id: i64,
}

pub(crate) fn page(
    cache: &Path,
    username: &str,
    since: Option<i64>,
    until: i64,
    after: Option<&MessageCursor>,
    limit: usize,
) -> Result<Vec<Key>, String> {
    let table = format!("Msg_{}", md5_hex(username));
    let mut rows = Vec::new();
    let mut found = false;
    let shards = upload_message_shards(cache)?;
    if shards.len() > 64 {
        return Err("本地消息分片过多，请缩小读取范围。".into());
    }
    for path in shards {
        let db = open_readonly(&path)?;
        if !db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                [&table],
                |r| r.get::<_, bool>(0),
            )
            .map_err(|e| e.to_string())?
        {
            continue;
        }
        found = true;
        let cols = columns(&db, &table);
        let time = quote(
            pick(&cols, &["create_time", "createTime", "timestamp"])
                .ok_or("消息库缺少时间字段。")?,
        );
        let local = quote(pick(&cols, &["local_id", "localId", "id"]).unwrap_or("rowid"));
        let server = pick(&cols, &["server_id", "serverId"])
            .map(quote)
            .unwrap_or_else(|| "0".to_owned());
        let shard = path.file_name().ok_or("缺少分片名称。")?.to_string_lossy();
        let mut filter = format!("FROM {} WHERE {time} < {until}", quote(&table));
        if let Some(start) = since {
            filter.push_str(&format!(" AND {time} >= {start}"));
        }
        if let Some(cursor) = after {
            let cmp = if shard.as_ref() > cursor.source_shard.as_str() {
                ">="
            } else {
                ">"
            };
            filter.push_str(&format!(
                " AND ({time}, {local}) {cmp} ({}, {})",
                cursor.time, cursor.local_id
            ));
        }
        let sql = format!(
            "SELECT {time}, {local}, {server} {filter} ORDER BY {time}, {local} LIMIT {limit}"
        );
        let mut stmt = db.prepare(&sql).map_err(|e| e.to_string())?;
        let keys = stmt
            .query_map([], |r| {
                Ok(Key {
                    cursor: MessageCursor {
                        time: r.get(0)?,
                        local_id: r.get(1)?,
                        source_shard: shard.to_string(),
                    },
                    server_id: r.get::<_, Option<i64>>(2)?.unwrap_or_default(),
                })
            })
            .map_err(|e| e.to_string())?;
        for key in keys {
            rows.push(key.map_err(|e| e.to_string())?);
        }
        rows.sort_unstable_by(|a, b| {
            let (a, b) = (&a.cursor, &b.cursor);
            (a.time, a.local_id, &a.source_shard).cmp(&(b.time, b.local_id, &b.source_shard))
        });
        rows.truncate(limit);
    }
    if !found {
        return Err("核对范围内的消息分库暂时不可用。".into());
    }
    Ok(rows)
}
