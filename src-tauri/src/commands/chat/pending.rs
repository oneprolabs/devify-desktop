//! An account-wide, read-only pending census. It never starts a backup.
use crate::{
    app_data,
    chat::{
        access::validate_account_id,
        backup_checks::{self, Fingerprint, Window},
        backup_heads::BackupHead,
        LOCAL_READ_BUDGET,
    },
    config_runtime, desktop_credentials,
    settings::{self, AppSettings, UploadOwner},
    wechat::{
        decrypt,
        query::{self, SessionItem},
    },
    whatsapp, SessionUploadState,
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::AppHandle;
use whatsapp::pending::{Continuation, Probe};

const PROBE_BUDGET: usize = 32;
const CENSUS_RETRY_SECONDS: i64 = 60;
const CENSUS_IDLE: Duration = Duration::from_secs(5 * 60);
const SOURCE_REFRESH: Duration = Duration::from_secs(15);
const READ_ERROR: &str = "会话备份状态正在更新，请稍后重试。";
static SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Serialize)]
struct Row {
    session: SessionItem,
    badge: SessionUploadState,
}

#[derive(Serialize)]
pub(crate) struct Overview {
    selected_count: usize,
    pending_count: usize,
    unchecked_count: usize,
    complete: bool,
    revision: String,
    list: Vec<Row>,
    next_offset: Option<usize>,
}

struct Candidate {
    row: SessionItem,
    head: Option<BackupHead>,
    checked: Option<(Window, Option<i64>)>,
    continuation: Option<(Window, Continuation)>,
    retry_after: i64,
}

#[derive(Default)]
struct Index {
    rows: Vec<Candidate>,
    empty: HashMap<String, Fingerprint>,
    stamp: Option<String>,
    last_refresh: Option<Instant>,
    revision: u64,
    visible: Vec<(usize, &'static str)>,
}

impl Index {
    fn refresh(
        &mut self,
        names: &[String],
        catalog: Vec<SessionItem>,
        mut heads: HashMap<String, BackupHead>,
    ) {
        let mut previous: HashMap<_, _> = self
            .rows
            .drain(..)
            .map(|row| (row.row.username, (row.head, row.checked)))
            .collect();
        let mut catalog: HashMap<_, _> = catalog
            .into_iter()
            .map(|row| (row.username.clone(), row))
            .collect();
        let mut seen = HashSet::with_capacity(names.len());
        self.rows = names
            .iter()
            .filter(|name| seen.insert(name.as_str()))
            .map(|name| {
                let head = heads.remove(name);
                let row = catalog.remove(name).unwrap_or_else(|| SessionItem {
                    username: name.clone(),
                    display: name.clone(),
                    last_time: head.map(|h| h.time),
                    preview: None,
                    unread: None,
                    member_count: None,
                    community: None,
                    is_group: name.ends_with("@g.us") || query::is_group_username(name),
                });
                let checked = previous.remove(name).and_then(|(old, checked)| {
                    (head.is_some() && head == old).then_some(checked).flatten()
                });
                Candidate {
                    row,
                    head,
                    checked,
                    continuation: None,
                    retry_after: 0,
                }
            })
            .collect();
        self.rows.sort_unstable_by(|a, b| {
            b.row
                .last_time
                .cmp(&a.row.last_time)
                .then_with(|| a.row.username.cmp(&b.row.username))
        });
        self.visible.clear();
        self.revision = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    }

    fn report(
        &mut self,
        value: &AppSettings,
        owner: &UploadOwner,
        search: &str,
        offset: usize,
        limit: usize,
        now: i64,
        mut probe: Option<impl FnMut(&str, Window, Option<Continuation>) -> Result<Probe, String>>,
    ) -> Overview {
        let (legacy, legacy_all) = crate::legacy_uncertain_coverage(value, owner);
        let jobs = pending_jobs(value, owner);
        let owns_progress = value.sync.owners.get(&owner.account_id) == Some(owner);
        let cursors = owns_progress
            .then(|| value.sync.cursors.get(&owner.account_id))
            .flatten();
        let progress = owns_progress
            .then(|| value.sync.initial_progress.get(&owner.account_id))
            .flatten();
        let ranges = value.chat.initial_ranges.get(&owner.account_id);
        let context = |name: &str| {
            (
                cursors.and_then(|map| map.get(name)).copied(),
                progress.and_then(|map| map.get(name)),
                ranges.and_then(|map| map.get(name)),
            )
        };
        // A subsequent page doesn't move the census itself. A concurrent update
        // returns a different revision so the UI can restart at page one.
        if let Some(read) = probe.as_mut().filter(|_| offset == 0) {
            let mut remaining = PROBE_BUDGET;
            for (priority, continuing) in
                [(true, false), (false, false), (true, true), (false, true)]
            {
                for row in &mut self.rows {
                    if remaining == 0 {
                        break;
                    }
                    let name = row.row.username.as_str();
                    if row.retry_after > now
                        || jobs.contains_key(name)
                        || legacy_all
                        || legacy.contains(name)
                    {
                        continue;
                    }
                    let (cursor, progress, range) = context(name);
                    let window = Window::new(cursor, progress, range);
                    let after = row
                        .continuation
                        .filter(|(saved, _)| *saved == window)
                        .map(|(_, resume)| resume);
                    if after.is_some() != continuing {
                        continue;
                    }
                    if row.checked.is_some_and(|(saved, _)| saved == window) {
                        continue;
                    }
                    let changed = row.head.is_some_and(|head| {
                        window.since(now).is_none_or(|start| head.time >= start)
                            && window.position.is_none_or(|pos| {
                                !pos.covers((head.time, head.local_id.unwrap_or(i64::MAX)))
                            })
                    });
                    if priority != changed {
                        continue;
                    }
                    let already_empty = self.empty.get(name).is_some_and(|key| {
                        *key == backup_checks::fingerprint(
                            row.head.as_ref(),
                            self.stamp.as_deref(),
                            range,
                            cursor.as_ref(),
                            progress,
                        )
                    });
                    if already_empty {
                        row.checked = Some((window, None));
                        row.continuation = None;
                        continue;
                    }
                    remaining -= 1;
                    match read(name, window, after) {
                        Ok(Probe::Checked(result)) => {
                            row.checked = Some((window, result));
                            row.continuation = None;
                        }
                        Ok(Probe::More(next)) => {
                            row.continuation = Some((window, next));
                            row.retry_after = now.saturating_add(1);
                        }
                        Err(_) => row.retry_after = now.saturating_add(CENSUS_RETRY_SECONDS),
                    }
                }
            }
        }
        let mut visible = Vec::new();
        let mut unchecked = 0;
        for (index, row) in self.rows.iter().enumerate() {
            let name = row.row.username.as_str();
            if let Some(status) = jobs.get(name) {
                visible.push((index, *status));
                continue;
            }
            let (cursor, progress, range) = context(name);
            let window = Window::new(cursor, progress, range);
            if legacy_all || legacy.contains(name) {
                unchecked += 1;
            } else {
                match row.checked.filter(|(saved, _)| *saved == window) {
                    Some((_, Some(time)))
                        if window.since(now).is_none_or(|since| since <= time) =>
                    {
                        visible.push((index, "pending"))
                    }
                    Some(_) => {}
                    None => unchecked += 1,
                }
            }
        }
        if visible != self.visible {
            self.visible = visible;
            self.revision = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        }
        let mut next_offset = None;
        let mut list = Vec::new();
        if limit != 0 {
            let lower = search.trim().to_lowercase();
            let mut found = self
                .visible
                .iter()
                .filter(|(index, _)| {
                    let row = &self.rows[*index].row;
                    lower.is_empty()
                        || row.display.to_lowercase().contains(&lower)
                        || row.username.to_lowercase().contains(&lower)
                })
                .skip(offset);
            for &(index, state) in found.by_ref().take(limit) {
                let session = self.rows[index].row.clone();
                let badge = SessionUploadState {
                    username: session.username.clone(),
                    state: state.to_owned(),
                    new_messages: 0,
                };
                list.push(Row { session, badge });
            }
            if found.next().is_some() {
                next_offset = offset.checked_add(list.len());
            }
        }
        Overview {
            selected_count: self.rows.len(),
            pending_count: self.visible.len(),
            unchecked_count: unchecked,
            complete: unchecked == 0,
            next_offset,
            list,
            revision: self.revision.to_string(),
        }
    }
}

fn pending_jobs<'a>(value: &'a AppSettings, owner: &UploadOwner) -> HashMap<&'a str, &'static str> {
    let mut entries = HashMap::new();
    for job in &value.upload_queue {
        let state = match job.status.as_str() {
            "failed" if !crate::job_never_blocks_sync(job) => "failed",
            "queued" | "running" | "uploading" | "processing" => "processing",
            _ => continue,
        };
        if job.owner.as_ref() != Some(owner)
            || job.account_id != owner.account_id
            || job.space_id != owner.space_id
            || job.initial_policy_changed(value)
        {
            continue;
        }
        let Some(scope) = &job.scope else {
            continue;
        };
        if !settings::same_service_url(&scope.base_url, &owner.base_url) {
            continue;
        }
        for (name, refs) in &scope.message_selection {
            if !refs.is_empty() {
                entries
                    .entry(name.as_str())
                    .and_modify(|old| {
                        if state == "processing" {
                            *old = state;
                        }
                    })
                    .or_insert(state);
            }
        }
    }
    entries
}

#[derive(PartialEq, Eq)]
struct Scope {
    data: PathBuf,
    owner: UploadOwner,
    revision: (u64, u64),
    generation: u64,
}

type IndexRef = Arc<Mutex<Index>>;
static INDICES: Mutex<Vec<(Scope, Instant, IndexRef)>> = Mutex::new(Vec::new());

pub(crate) fn clear(data: &Path) {
    if let Ok(mut indices) = INDICES.lock() {
        indices.retain(|(scope, _, _)| scope.data != data);
    }
}

fn index_for(scope: Scope, now: Instant) -> Result<IndexRef, String> {
    let mut indices = INDICES.lock().map_err(|_| READ_ERROR)?;
    indices.retain(|(key, used, _)| {
        now.saturating_duration_since(*used) < CENSUS_IDLE
            && (key.data != scope.data
                || (key.generation == scope.generation
                    && (key.owner.account_id != scope.owner.account_id || key == &scope)))
    });
    if let Some((_, used, state)) = indices.iter_mut().find(|(key, _, _)| key == &scope) {
        *used = now;
        return Ok(state.clone());
    }
    let index = IndexRef::default();
    indices.push((scope, now, index.clone()));
    Ok(index)
}

fn revision(value: &AppSettings, account: &str) -> (u64, u64) {
    (
        value.user_settings_revision,
        value
            .runtime
            .sources
            .get(account)
            .map_or(0, |s| s.confirmed_revision),
    )
}

fn read_overview(
    data: &Path,
    account: &str,
    search: &str,
    offset: usize,
    limit: usize,
) -> Result<Overview, String> {
    let generation = desktop_credentials::generation()?;
    let value = settings::load(data)?;
    let owner = config_runtime::local_owner(data, &value, account)?;
    let policy_revision = revision(&value, account);
    let wa = whatsapp::is_account(account);
    let connected = if wa {
        value.connectors.whatsapp_enabled
    } else {
        value.connectors.wechat_enabled
    };
    let check_whatsapp =
        || !connected || !wa || whatsapp::account().is_some_and(|current| current.id == account);
    if !check_whatsapp() {
        return Err("WhatsApp 登录账号已变化，请重新完成连接向导。".into());
    }
    let cache = decrypt::cache_dir(data, account);
    let moment = Instant::now();
    let time = chrono::Utc::now().timestamp();
    let handle = index_for(
        Scope {
            data: data.into(),
            owner: owner.clone(),
            revision: policy_revision,
            generation,
        },
        moment,
    )?;
    let mut index = handle.try_lock().map_err(|_| READ_ERROR)?;
    let read_stamp = || {
        if wa {
            whatsapp::backup_stamp()
        } else {
            query::pending::stamp(&cache)
        }
    };
    let mut readable = index.stamp.is_some();
    if index
        .last_refresh
        .is_none_or(|last| moment.saturating_duration_since(last) >= SOURCE_REFRESH)
    {
        index.last_refresh = Some(moment);
        let stamp = connected.then(read_stamp).and_then(Result::ok);
        if index.revision == 0 || stamp != index.stamp {
            let names: Vec<_> = if connected {
                config_runtime::upload_names(&value, &owner)
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            };
            let (catalog, heads) = if stamp.is_some() && !names.is_empty() {
                if wa {
                    (
                        whatsapp::session_catalog(data),
                        whatsapp::backup_heads(data, &names),
                    )
                } else {
                    (
                        query::session_catalog(&cache),
                        query::backup_heads(&cache, &names),
                    )
                }
            } else {
                (Ok(Vec::new()), Ok(HashMap::new()))
            };
            let verified_stamp = (catalog.is_ok() && heads.is_ok())
                .then_some(stamp)
                .flatten();
            index.refresh(
                &names,
                catalog.unwrap_or_default(),
                heads.unwrap_or_default(),
            );
            index.empty = backup_checks::load(data, &owner).unwrap_or_default();
            index.stamp = verified_stamp;
            readable = index.stamp.is_some();
        }
    }
    let mut wx_reader = None;
    let mut wa_reader = None;
    let mut result = index.report(
        &value,
        &owner,
        search,
        offset,
        limit,
        time,
        readable.then_some(|name: &str, window, after| {
            if wa {
                wa_reader
                    .get_or_insert_with(|| whatsapp::pending::Reader::open(data))
                    .as_ref()
                    .map_err(String::clone)?
                    .probe(name, window, time, after)
            } else {
                wx_reader
                    .get_or_insert_with(|| query::pending::Reader::open(&cache))
                    .as_ref()
                    .map_err(String::clone)?
                    .probe(name, window, time)
                    .map(Probe::Checked)
            }
        }),
    );
    drop(wa_reader);
    drop(wx_reader);
    if readable && read_stamp().ok() != index.stamp {
        // The previous census is not complete for the new source revision.
        // Preserve checked rows for the head diff so busy chats don't trigger
        // another cold census of every unchanged conversation.
        result.complete = false;
    }
    // Discard races with revocation, account switch or sign-out; never publish an
    // old scope to a new one even when both sources use the same conversation ID.
    if !check_whatsapp()
        || settings::load_policy(data)?.revisions(account) != policy_revision
        || desktop_credentials::generation()? != generation
    {
        return Err(READ_ERROR.into());
    }
    Ok(result)
}

#[tauri::command]
pub(crate) async fn chat_pending_sessions(
    app: AppHandle,
    account_id: String,
    search: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<Overview, String> {
    validate_account_id(&account_id)?;
    let search = search.unwrap_or_default();
    if search.chars().count() > 512 {
        return Err("搜索文字过长。".into());
    }
    let data = app_data(&app);
    let _permit = LOCAL_READ_BUDGET.try_acquire().map_err(|_| READ_ERROR)?;
    tauri::async_runtime::spawn_blocking(move || {
        read_overview(
            &data,
            &account_id,
            &search,
            offset.unwrap_or(0),
            limit.unwrap_or(50).min(100),
        )
    })
    .await
    .map_err(|_| READ_ERROR.to_string())?
}

#[cfg(test)]
mod tests;
