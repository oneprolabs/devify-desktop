//! One durable transaction for settings, task intents and confirmed progress.
//! JSON is a legacy import / human-readable settings mirror, not a second task store.
use crate::settings::{AppSettings, ReadPolicy};
use rusqlite::{params, types::ValueRef, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, path::Path, sync::Arc, time::Duration};

#[cfg(unix)]
mod snapshot_cache;

mod progress;

const FILE: &str = "client-tasks.sqlite";
const VERSION: u32 = 2;

#[cfg(test)]
mod progress_tests;
#[cfg(all(test, target_os = "macos"))]
mod storage_bench;

pub(crate) fn open(data: &Path) -> Result<Connection, String> {
    fs::create_dir_all(data).map_err(|e| format!("创建任务目录失败：{e}"))?;
    let connection =
        Connection::open(data.join(FILE)).map_err(|e| format!("打开任务数据库失败：{e}"))?;
    connection
        .busy_timeout(Duration::from_secs(2))
        .map_err(|e| e.to_string())?;
    // A single, short writer and rollback journal keep this independent of WAL versions.
    connection
        .pragma_update(None, "synchronous", "FULL")
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(data.join(FILE), fs::Permissions::from_mode(0o600))
            .map_err(|e| e.to_string())?;
    }
    Ok(connection)
}

fn storage_version(connection: &Connection) -> Result<u32, String> {
    let version: u32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| e.to_string())?;
    match version {
        1 | VERSION => return Ok(version),
        0 => {
            let nonempty: bool = connection
                .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name NOT LIKE 'sqlite_%')", [], |row| row.get(0))
                .map_err(|e| e.to_string())?;
            if !nonempty {
                return Ok(0);
            }
        }
        _ => {}
    }
    Err("任务数据库版本不受支持，请保留数据后更新客户端。".into())
}

#[derive(Serialize, Deserialize)]
struct Snapshot<S> {
    settings: S,
    progress: progress::Inventory,
}

fn missing_state() -> String {
    "任务数据库缺少状态记录，请保留现场，不要清空后重传。".into()
}

fn read_state(db: &Connection, version: u32, policy_only: bool) -> Result<AppSettings, String> {
    let mut query = db
        .prepare("SELECT revision,body FROM state WHERE id=1")
        .map_err(|e| format!("读取任务数据库失败，请保留现场：{e}"))?;
    let mut rows = query.query([]).map_err(|e| e.to_string())?;
    let row = rows
        .next()
        .map_err(|e| e.to_string())?
        .ok_or_else(missing_state)?;
    let revision: u64 = row.get(0).map_err(|e| e.to_string())?;
    // Decode directly from the SQLite row without copying the large state body.
    let state: AppSettings = match (version, row.get_ref(1).map_err(|e| e.to_string())?) {
        (1, ValueRef::Text(raw)) => {
            serde_json::from_slice(raw).map_err(|e| format!("任务状态格式无效：{e}"))?
        }
        (VERSION, ValueRef::Blob(raw)) => {
            let Snapshot {
                settings: mut state,
                progress,
            } = serde_json::from_slice::<Snapshot<AppSettings>>(raw)
                .map_err(|e| format!("任务状态格式无效：{e}"))?;
            if !state.upload_queue.is_empty()
                || !state.sync.cursors.is_empty()
                || !state.sync.initial_progress.is_empty()
            {
                return Err("任务数据库包含重复的状态来源，请保留现场。".into());
            }
            if policy_only {
                progress.check_counts(db)?;
            } else {
                progress.load(db, &mut state.sync)?;
            }
            state
        }
        _ => return Err("任务数据库状态格式与版本不符，请保留现场。".into()),
    };
    if state.settings_revision != revision {
        return Err("任务数据库状态版本不一致，请保留现场。".into());
    }
    Ok(state)
}

#[cfg(test)]
pub fn load(data: &Path) -> Result<Option<AppSettings>, String> {
    Ok(load_shared(data)?.map(|value| (*value).clone()))
}

pub(crate) fn load_shared(data: &Path) -> Result<Option<Arc<AppSettings>>, String> {
    load_snapshot(data, false)
}

// Frequent display-only polls intentionally skip progress bodies and archive history.
pub fn chat_switches(data: &Path) -> Result<(bool, bool, u64), String> {
    let policy = crate::settings::load_policy(data)?;
    Ok((
        policy.connectors().wechat_enabled,
        policy.connectors().whatsapp_enabled,
        policy.chat_interval(),
    ))
}

pub(crate) fn chat_display(data: &Path) -> Result<Option<serde_json::Value>, String> {
    if !data.join(FILE).try_exists().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let mut connection = open(data)?;
    let transaction = connection.transaction().map_err(|e| e.to_string())?;
    let version = storage_version(&transaction)?;
    if version == 0 {
        return Ok(None);
    }
    let state = read_state(&transaction, version, true)?;
    let active: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM uploads WHERE json_extract(body,'$.status') IN ('queued','running','processing','uploading'))",
        [], |row| row.get(0)
    ).map_err(|e| e.to_string())?;
    Ok(Some(
        ReadPolicy::from_snapshot(Arc::new(state)).chat_display(active),
    ))
}

pub(crate) fn load_policy(data: &Path) -> Result<Option<ReadPolicy>, String> {
    Ok(load_snapshot(data, true)?.map(ReadPolicy::from_snapshot))
}

#[cfg(unix)]
fn load_snapshot(data: &Path, policy_only: bool) -> Result<Option<Arc<AppSettings>>, String> {
    snapshot_cache::load(data, policy_only)
}

#[cfg(not(unix))]
fn load_snapshot(data: &Path, policy_only: bool) -> Result<Option<Arc<AppSettings>>, String> {
    if !data.join(FILE).try_exists().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    Ok(read_snapshot(&mut open(data)?, policy_only)?.map(Arc::new))
}

fn read_snapshot(connection: &mut Connection, policy_only: bool) -> Result<Option<AppSettings>, String> {
    let transaction = connection.transaction().map_err(|e| e.to_string())?;
    // Version, state, progress and uploads must share the same read snapshot.
    let version = storage_version(&transaction)?;
    if version == 0 {
        return Ok(None);
    }
    let mut state = read_state(&transaction, version, policy_only)?;
    if policy_only {
        return Ok(Some(state));
    }
    let mut statement = transaction
        .prepare("SELECT body FROM uploads ORDER BY ordinal")
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    for row in rows {
        let raw = row.map_err(|e| e.to_string())?;
        state
            .upload_queue
            .push(serde_json::from_str(&raw).map_err(|e| format!("任务记录格式无效：{e}"))?);
    }
    Ok(Some(state))
}

pub fn save(data: &Path, previous: &AppSettings, state: &mut AppSettings) -> Result<(), String> {
    let mut connection = open(data)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let version = storage_version(&transaction)?;
    let current = if version == 0 {
        // On the first save, the previous revision came from the legacy JSON.
        previous.settings_revision
    } else {
        transaction
            .query_row("SELECT revision FROM state WHERE id=1", [], |row| row.get(0))
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(missing_state)?
    };
    if current != previous.settings_revision
        || current.checked_add(1) != Some(state.settings_revision)
    {
        return Err("应用策略已被其他操作修改，请重新加载后重试。".into());
    }
    if version == 0 {
        transaction.execute_batch(
            "CREATE TABLE state(id INTEGER PRIMARY KEY CHECK(id=1), revision INTEGER NOT NULL, body BLOB NOT NULL);
             CREATE TABLE uploads(id TEXT PRIMARY KEY, ordinal INTEGER NOT NULL, body TEXT NOT NULL);",
        ).map_err(|e| format!("初始化任务数据库失败：{e}"))?;
    }
    // Keep the legacy TEXT representation for ordinary profiles. Large
    // profiles cannot be safely written by a v1 binary regardless of storage
    // format, so migrate only then and never silently downgrade a v2 store.
    let target_version = if version == VERSION || needs_v2(state) {
        VERSION
    } else {
        1
    };
    if target_version == VERSION && version != VERSION {
        progress::create(&transaction)?;
    }
    if version != target_version {
        transaction
            .pragma_update(None, "user_version", target_version)
            .map_err(|e| e.to_string())?;
    }
    let statement = "INSERT INTO state(id,revision,body) VALUES(1,?1,?2) ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,body=excluded.body";
    if target_version == VERSION {
        let body = encode_state(state)?;
        transaction
            .execute(statement, params![state.settings_revision, body])
            .map_err(|e| e.to_string())?;
        progress::save(
            &transaction,
            (version == VERSION).then_some(&previous.sync),
            &state.sync,
        )?;
    } else {
        let queue = std::mem::take(&mut state.upload_queue);
        let body = serde_json::to_string(&*state);
        state.upload_queue = queue;
        let body = body.map_err(|error| error.to_string())?;
        transaction
            .execute(statement, params![state.settings_revision, body])
            .map_err(|e| e.to_string())?;
    }
    let mut ids = HashSet::with_capacity(state.upload_queue.len());
    {
        let mut upsert = transaction.prepare_cached(
            "INSERT INTO uploads(id,ordinal,body) VALUES(?1,?2,?3)
             ON CONFLICT(id) DO UPDATE SET ordinal=excluded.ordinal,body=excluded.body
             WHERE uploads.body<>excluded.body OR uploads.ordinal<>excluded.ordinal",
        ).map_err(|e| e.to_string())?;
        for (ordinal, job) in state.upload_queue.iter().enumerate() {
            if job.id.is_empty() || !ids.insert(job.id.as_str()) {
                return Err("任务标识为空或重复，无法保存。".into());
            }
            // The revision check above ties previous to this transaction.
            // Legacy JSON jobs still need inserting when SQLite is initialized.
            if version != 0 && previous.upload_queue.get(ordinal) == Some(job) {
                continue;
            }
            let body = serde_json::to_string(job).map_err(|e| e.to_string())?;
            upsert.execute(params![job.id, ordinal, body]).map_err(|e| e.to_string())?;
        }
    }
    let existing = {
        let mut query = transaction
            .prepare("SELECT id FROM uploads")
            .map_err(|e| e.to_string())?;
        let rows = query
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?
    };
    for id in existing {
        if !ids.contains(id.as_str()) {
            transaction
                .execute("DELETE FROM uploads WHERE id=?1", [id])
                .map_err(|e| e.to_string())?;
        }
    }
    transaction
        .commit()
        .map_err(|e| format!("提交任务状态失败：{e}"))?;
    #[cfg(unix)]
    snapshot_cache::invalidate(data);
    Ok(())
}

fn needs_v2(state: &AppSettings) -> bool {
    crate::config_runtime::exceeds_legacy_selection(&state.chat, &state.runtime.sources)
        || state.sync.exceeds_legacy_progress_limit()
        || state
            .runtime
            .profiles
            .values()
            .any(crate::config_runtime::Profile::exceeds_legacy_limit)
        || state.runtime.pending.iter().any(|mutation| {
            mutation.body["payload"]["usernames"]
                .as_array()
                .is_some_and(|rows| rows.len() > 1000)
        })
        || state
            .runtime
            .staging
            .values()
            .any(crate::config_transport::Staging::is_multipart)
}

fn encode_state(state: &mut AppSettings) -> Result<Vec<u8>, String> {
    let progress = progress::Inventory::of(&state.sync);
    let queue = std::mem::take(&mut state.upload_queue);
    let cursors = std::mem::take(&mut state.sync.cursors);
    let initial = std::mem::take(&mut state.sync.initial_progress);
    // BLOB is intentional: a v1 reader expecting TEXT fails even if it races
    // the migration between its version check and state read.
    let body = serde_json::to_vec(&Snapshot {
        settings: &*state,
        progress,
    });
    state.upload_queue = queue;
    state.sync.cursors = cursors;
    state.sync.initial_progress = initial;
    body.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::UploadJob;

    #[cfg(unix)]
    #[test]
    fn shared_snapshot_reuses_only_unchanged_database_and_invalidates() {
        use std::sync::Arc;
        let data = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let mut state = AppSettings::default();
        state.settings_revision = 1;
        state.active_account_id = "first".into();
        save(data.path(), &AppSettings::default(), &mut state).unwrap();
        let first = load_shared(data.path()).unwrap().unwrap();
        assert!(Arc::ptr_eq(&first, &load_shared(data.path()).unwrap().unwrap()));
        let mut next = (*first).clone();
        next.settings_revision = 2;
        next.active_account_id = "second".into();
        save(data.path(), &first, &mut next).unwrap();
        let latest = load_shared(data.path()).unwrap().unwrap();
        assert_eq!(latest.active_account_id, "second");
        assert!(!Arc::ptr_eq(&first, &latest));
        assert!(save(data.path(), &first, &mut next).is_err());
        // External SQLite changes must invalidate, even without a revision bump.
        open(data.path()).unwrap().execute("UPDATE state SET body='invalid'", []).unwrap();
        assert!(load_shared(data.path()).is_err());
        // A different data directory cannot inherit this account's state.
        let mut independent = AppSettings::default();
        independent.settings_revision = 1;
        independent.active_account_id = "independent".into();
        save(other.path(), &AppSettings::default(), &mut independent).unwrap();
        let other_snapshot = load_shared(other.path()).unwrap().unwrap();
        assert_eq!(other_snapshot.active_account_id, "independent");
        // Same path but a replacement file with the same revision is not the old database.
        fs::remove_file(other.path().join(FILE)).unwrap();
        assert!(load_shared(other.path()).unwrap().is_none());
        independent.active_account_id = "replacement".into();
        save(other.path(), &AppSettings::default(), &mut independent).unwrap();
        assert_eq!(load_shared(other.path()).unwrap().unwrap().active_account_id, "replacement");
    }

    #[test]
    fn chat_switches_skip_upload_history_without_changing_full_load() {
        let data = tempfile::tempdir().unwrap();
        let mut state = AppSettings {
            settings_revision: 1,
            ..Default::default()
        };
        state.connectors.wechat_enabled = false;
        state.connectors.whatsapp_enabled = true;
        state.chat.sync_interval_seconds = 300;
        state.upload_queue.push(UploadJob {
            id: "old".into(),
            ..Default::default()
        });
        save(data.path(), &AppSettings::default(), &mut state).unwrap();
        open(data.path())
            .unwrap()
            .execute("UPDATE uploads SET body='invalid'", [])
            .unwrap();
        assert_eq!(chat_switches(data.path()).unwrap(), (false, true, 300));
        assert!(load(data.path()).is_err());
    }

    #[test]
    fn tasks_and_progress_commit_together_and_survive_reopen() {
        let data = tempfile::tempdir().unwrap();
        let mut state = AppSettings::default();
        state.settings_revision = 1;
        state.upload_queue.push(UploadJob {
            id: "original".into(),
            status: "processing".into(),
            batch_id: Some(7),
            create_started: Some(true),
            ..Default::default()
        });
        save(data.path(), &AppSettings::default(), &mut state).unwrap();
        let previous = load(data.path()).unwrap().unwrap();
        let mut next = previous.clone();
        assert_eq!(next.upload_queue[0].batch_id, Some(7));
        next.settings_revision = 2;
        next.upload_queue[0].status = "completed".into();
        next.sync.last_message_count = 123;
        save(data.path(), &previous, &mut next).unwrap();
        let reopened = load(data.path()).unwrap().unwrap();
        assert_eq!(reopened.upload_queue[0].status, "completed");
        assert_eq!(reopened.sync.last_message_count, 123);
        assert!(save(data.path(), &previous, &mut state).is_err());
    }

    #[test]
    fn invalid_job_rolls_back_entire_transaction() {
        let data = tempfile::tempdir().unwrap();
        let mut state = AppSettings::default();
        state.settings_revision = 1;
        save(data.path(), &AppSettings::default(), &mut state).unwrap();
        let previous = state.clone();
        state.settings_revision = 2;
        state.sync.last_message_count = 99;
        state.upload_queue.push(UploadJob::default());
        assert!(save(data.path(), &previous, &mut state).is_err());
        let restored = load(data.path()).unwrap().unwrap();
        assert_eq!(restored.settings_revision, 1);
        assert_eq!(restored.sync.last_message_count, 0);
    }

    #[test]
    fn idle_cleanup_without_prunable_jobs_does_not_rewrite_settings() {
        let data = tempfile::tempdir().unwrap();
        let mut state = AppSettings {
            settings_revision: 1,
            ..Default::default()
        };
        save(data.path(), &AppSettings::default(), &mut state).unwrap();
        idle_maintenance(data.path()).unwrap();
        assert_eq!(load(data.path()).unwrap().unwrap().settings_revision, 1);
        assert!(!crate::settings::path(data.path()).exists());
    }
}

/// Called only between tasks. Prune confirmed history in a short transaction;
/// never delete uncertain requests or their immutable archive evidence.
pub fn idle_maintenance(data: &Path) -> Result<(), String> {
    let _archive = crate::upload_archive::lock()?;
    let state = crate::settings::load(data)?;
    if state
        .runtime
        .last_cleanup
        .as_deref()
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
        .is_some_and(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds() < 60)
    {
        return Ok(());
    }
    crate::summary_jobs::cleanup(data)?;
    let mut terminal: Vec<_> = state
        .upload_queue
        .iter()
        .filter(|j| {
            j.status == "completed"
                && crate::upload_completion_is_verified(j)
                && !crate::upload_job_has_pending_sync(j)
                && j.wechat_attachment_gap.is_none()
                && j.wechat_missing.is_empty()
                && !crate::task_runtime::wechat_repair::needs_receipt(&state.sync, &j.id)
        })
        .collect();
    terminal.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let cutoff = chrono::Utc::now() - chrono::Duration::days(30);
    let remove: HashSet<_> = terminal
        .iter()
        .enumerate()
        .filter(|(i, j)| {
            *i >= 500
                || chrono::DateTime::parse_from_rfc3339(&j.updated_at)
                    .ok()
                    .is_some_and(|t| t < cutoff)
        })
        .map(|(_, j)| j.id.clone())
        .collect();
    // The coordinator already rate-limits maintenance. Don't rewrite the
    // authoritative state and JSON mirror when there is no history to prune.
    let saved = if remove.is_empty() {
        // Re-read before deciding which archive files are safe to remove. The
        // earlier snapshot may predate a concurrent retry, without needing a write.
        crate::settings::load(data)?
    } else {
        crate::settings::update(data, |s| {
            s.upload_queue.retain(|j| {
                !remove.contains(&j.id)
                    || j.status != "completed"
                    || !crate::upload_completion_is_verified(j)
                    || crate::upload_job_has_pending_sync(j)
                    || j.wechat_attachment_gap.is_some()
                    || !j.wechat_missing.is_empty()
                    || crate::task_runtime::wechat_repair::needs_receipt(&s.sync, &j.id)
            });
            s.runtime.last_cleanup = Some(chrono::Utc::now().to_rfc3339());
            Ok(())
        })?
    };
    let referenced: HashSet<_> = saved
        .upload_queue
        .iter()
        .filter(|j| {
            j.status != "completed"
                || crate::upload_job_has_pending_sync(j)
                || !crate::upload_completion_is_verified(j)
        })
        .filter_map(|j| j.package_digest.as_deref())
        .collect();
    let completed: HashSet<_> = saved
        .upload_queue
        .iter()
        .filter(|j| {
            j.status == "completed"
                && !crate::upload_job_has_pending_sync(j)
                && crate::upload_completion_is_verified(j)
        })
        .filter_map(|j| j.package_digest.as_deref())
        .collect();
    let folder = data.join("upload-archives");
    if let Ok(entries) = fs::read_dir(&folder) {
        // Bounded cleanup. Fresh or referenced files are always retained.
        for entry in entries.take(100) {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let Some(digest) = path.file_stem().and_then(|v| v.to_str()) else {
                continue;
            };
            if path.extension().and_then(|v| v.to_str()) != Some("zip")
                || digest.len() != 64
                || !digest.bytes().all(|b| b.is_ascii_hexdigit())
                || referenced.contains(digest)
            {
                continue;
            }
            if completed.contains(digest)
                || entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age.as_secs() > 86400)
            {
                let _ = fs::remove_file(path);
            }
        }
    }
    let connection = open(data)?;
    let pages: u64 = connection
        .pragma_query_value(None, "page_count", |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let free: u64 = connection
        .pragma_query_value(None, "freelist_count", |r| r.get(0))
        .map_err(|e| e.to_string())?;
    // Compact only this small metadata database, never decrypted source databases.
    if pages > 4096 && free > pages / 4 {
        connection
            .execute_batch("VACUUM")
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn cache_connection(data: &Path) -> Result<Connection, String> {
    if !data.join(FILE).exists() {
        return Err("本地状态尚未初始化。".into());
    }
    let c = open(data)?;
    let version: u32 = c
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|e| e.to_string())?;
    if !matches!(version, 1 | VERSION) {
        return Err("缓存数据库版本不受支持。".into());
    }
    c.execute_batch("CREATE TABLE IF NOT EXISTS read_cache(key TEXT PRIMARY KEY, body TEXT NOT NULL, used_at INTEGER NOT NULL)").map_err(|e|e.to_string())?;
    Ok(c)
}
pub fn cache_get(data: &Path, key: &str) -> Option<serde_json::Value> {
    let c = cache_connection(data).ok()?;
    let raw: String = c
        .query_row("SELECT body FROM read_cache WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()
        .ok()??;
    if raw.len() > 2 * 1024 * 1024 {
        return None;
    }
    serde_json::from_str(&raw).ok()
}
pub fn cache_put(data: &Path, key: &str, value: &serde_json::Value) -> Result<(), String> {
    let raw = serde_json::to_string(value).map_err(|e| e.to_string())?;
    if raw.len() > 2 * 1024 * 1024 {
        return Ok(());
    }
    let mut c = cache_connection(data)?;
    let t = c
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    t.execute("INSERT INTO read_cache(key,body,used_at) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET body=excluded.body,used_at=excluded.used_at",params![key,raw,chrono::Utc::now().timestamp()]).map_err(|e|e.to_string())?;
    t.execute("DELETE FROM read_cache WHERE key IN (SELECT key FROM read_cache ORDER BY used_at DESC,key LIMIT -1 OFFSET 200)",[]).map_err(|e|e.to_string())?;
    // Count and byte caps apply together, independent of whether an entry was visited.
    let mut total: i64 = t
        .query_row(
            "SELECT COALESCE(SUM(length(CAST(body AS BLOB))),0) FROM read_cache",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    while total > 20 * 1024 * 1024 {
        let (old, size): (String, i64) = t
            .query_row(
                "SELECT key,length(CAST(body AS BLOB)) FROM read_cache ORDER BY used_at,key LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| e.to_string())?;
        t.execute("DELETE FROM read_cache WHERE key=?1", [old])
            .map_err(|e| e.to_string())?;
        total -= size;
    }
    t.commit().map_err(|e| e.to_string())
}

#[cfg(test)]
mod maintenance_tests {
    use super::*;
    #[test]
    fn metadata_cache_is_bounded_by_count_and_utf8_bytes() {
        let temp = tempfile::tempdir().unwrap();
        crate::settings::update(temp.path(), |_| Ok(())).unwrap();
        for i in 0..205 {
            cache_put(
                temp.path(),
                &format!("small-{i:03}"),
                &serde_json::json!({"i":i}),
            )
            .unwrap();
        }
        let c = cache_connection(temp.path()).unwrap();
        let count: i64 = c
            .query_row("SELECT count(*) FROM read_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 200);
        let value = serde_json::json!({"text":"中".repeat(500_000)});
        for i in 0..16 {
            cache_put(temp.path(), &format!("large-{i:03}"), &value).unwrap();
        }
        let bytes: i64 = c
            .query_row(
                "SELECT sum(length(CAST(body AS BLOB))) FROM read_cache",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(bytes <= 20 * 1024 * 1024);
    }
    #[test]
    fn idle_cleanup_preserves_uncertain_archive_even_when_old() {
        use sha2::Digest;
        let temp = tempfile::tempdir().unwrap();
        let referenced = hex::encode(sha2::Sha256::digest(b"request evidence"));
        let orphan = hex::encode(sha2::Sha256::digest(b"orphan"));
        crate::upload_archive::save(temp.path(), &referenced, b"request evidence").unwrap();
        crate::upload_archive::save(temp.path(), &orphan, b"orphan").unwrap();
        for digest in [&referenced, &orphan] {
            fs::File::open(
                temp.path()
                    .join("upload-archives")
                    .join(format!("{digest}.zip")),
            )
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 86400)),
            )
            .unwrap();
        }
        crate::settings::update(temp.path(), |s| {
            s.upload_queue.push(crate::settings::UploadJob {
                id: "unknown-request".into(),
                status: "failed".into(),
                create_started: Some(true),
                package_digest: Some(referenced.clone()),
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
        idle_maintenance(temp.path()).unwrap();
        assert!(crate::upload_archive::exists(
            temp.path(),
            Some(&referenced)
        ));
        assert!(!crate::upload_archive::exists(temp.path(), Some(&orphan)));
        assert_eq!(
            crate::settings::load(temp.path())
                .unwrap()
                .upload_queue
                .len(),
            1
        );
    }

    #[test]
    fn idle_cleanup_keeps_the_scope_of_an_unrepaired_attachment_gap() {
        use crate::settings::{UploadJob, UploadOwner, UploadScope};
        let temp = tempfile::tempdir().unwrap();
        let owner = UploadOwner {
            base_url: "https://example.test".into(),
            space_id: "7".into(),
            account_id: "wechat-fixture".into(),
            user_id: 1,
            device_id: "fixture-device".into(),
        };
        let mut old_jobs = Vec::new();
        for id in ["ordinary", "attachment-gap"] {
            let mut job = UploadJob {
                id: id.into(),
                account_id: owner.account_id.clone(),
                space_id: owner.space_id.clone(),
                owner: Some(owner.clone()),
                batch_id: Some(1 + old_jobs.len() as i64),
                status: "completed".into(),
                created_at: "2020-01-01T00:00:00Z".into(),
                updated_at: "2020-01-01T00:00:00Z".into(),
                scope: Some(UploadScope {
                    usernames: vec!["fixture-chat".into()],
                    since: None,
                    until: None,
                    base_url: owner.base_url.clone(),
                    message_selection: Default::default(),
                }),
                ..Default::default()
            };
            if id == "attachment-gap" {
                let mut saved = serde_json::to_value(&job).unwrap();
                saved["wechat_attachment_gap"] = serde_json::json!("authorization");
                job = serde_json::from_value(saved).unwrap();
            }
            job.verified_completion_digest = crate::upload_completion_digest(&job);
            assert!(job.verified_completion_digest.is_some());
            old_jobs.push(job);
        }
        crate::settings::update(temp.path(), |state| {
            state.upload_queue = old_jobs;
            Ok(())
        })
        .unwrap();

        idle_maintenance(temp.path()).unwrap();
        let state = crate::settings::load(temp.path()).unwrap();
        assert_eq!(state.upload_queue.len(), 1);
        assert_eq!(state.upload_queue[0].id, "attachment-gap");
        assert_eq!(
            state.upload_queue[0].scope.as_ref().unwrap().usernames,
            ["fixture-chat"]
        );
    }
}
