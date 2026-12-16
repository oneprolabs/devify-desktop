use super::*;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Audit {
    pub total: usize,
    pub pending: std::collections::VecDeque<Chat>,
    pub checked: usize,
    pub missing: usize,
    pub last_job: Option<String>,
    pub failed: usize,
    #[serde(default)]
    pub limited: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Chat {
    name: String,
    bounds: (Option<i64>, Option<i64>),
    explicit: bool,
    since: Option<i64>,
    until: i64,
    after: Option<query::MessageCursor>,
    #[serde(default)]
    next_range: Option<(i64, i64)>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Window {
    bounds: (Option<i64>, Option<i64>),
    incremental_from: i64,
    limited: bool,
}

// An initial export may deliberately end before the newest local message.
// Keep that excluded interval closed even after the live cursor advances.
pub(crate) fn remember_windows(
    s: &mut AppSettings,
    owner: &UploadOwner,
    before: Option<&settings::SyncSettings>,
) {
    if whatsapp::is_account(&owner.account_id) {
        return;
    }
    let old = before.and_then(|sync| sync.cursors_for_owner(owner));
    let Some(cursors) = s.sync.cursors_for_owner(owner) else {
        return;
    };
    let mut windows = HashMap::new();
    if let Some(ranges) = s.chat.initial_ranges.get(&owner.account_id) {
        for (name, range) in ranges {
            let (Some(end), Some(cursor)) = (range.until, cursors.get(name)) else {
                continue;
            };
            let bounds = (range.since, range.until);
            let first = before.is_some() && old.is_none_or(|c| !c.contains_key(name));
            let previous = ledger(s, owner)
                .filter(|_| !first)
                .and_then(|l| l.windows.get(name))
                .filter(|w| {
                    w.bounds == bounds
                        && w.incremental_from <= end.max(cursor.time.saturating_add(1))
                });
            let anchor = old.and_then(|c| c.get(name)).unwrap_or(cursor);
            let window = previous.cloned().unwrap_or(Window {
                bounds,
                incremental_from: end.max(anchor.time.saturating_add(1)),
                limited: !first && anchor.time >= end,
            });
            windows.insert(name.clone(), window);
        }
    }
    edit(s, owner).windows = windows;
}

fn window<'a>(s: &'a AppSettings, owner: &UploadOwner, name: &str) -> Option<&'a Window> {
    ledger(s, owner)?
        .windows
        .get(name)
        .filter(|w| w.bounds == bounds(s, owner, name))
}

pub(super) fn within_window(s: &AppSettings, owner: &UploadOwner, name: &str, time: i64) -> bool {
    let (since, until) = bounds(s, owner, name);
    since.is_none_or(|t| time >= t)
        && (until.is_none_or(|t| time < t)
            || window(s, owner, name).is_some_and(|w| time >= w.incremental_from))
}

impl Audit {
    pub(super) fn start(s: &AppSettings, owner: &UploadOwner, now: i64) -> Option<Self> {
        let account = &owner.account_id;
        let cursors = s.sync.cursors_for_owner(owner)?;
        let mut limited = false;
        let mut pending = std::collections::VecDeque::new();
        for name in s.chat.allowed_usernames.get(account)? {
            let Some(cursor) = cursors.get(name) else {
                continue;
            };
            let bounds = bounds(s, owner, name);
            // A missing saved range has the same seven-day limit as a new backup.
            let explicit = s
                .chat
                .initial_ranges
                .get(account)
                .is_some_and(|r| r.contains_key(name));
            let since = if explicit {
                bounds.0
            } else {
                Some(now - 7 * 86400)
            };
            let upper = cursor.time.saturating_add(1);
            let mut until = bounds.1.unwrap_or(upper).min(upper);
            let mut next_range = None;
            if let Some(w) = window(s, owner, name) {
                limited |= w.limited;
                if w.incremental_from <= until {
                    until = upper;
                } else if w.incremental_from < upper {
                    next_range = Some((w.incremental_from, upper));
                }
            }
            if since.is_some_and(|start| start >= until) {
                continue;
            }
            pending.push_back(Chat {
                name: name.clone(),
                bounds,
                explicit,
                since,
                until,
                after: None,
                next_range,
            });
        }
        if pending.is_empty() {
            return None;
        }
        Some(Self {
            total: pending.len(),
            pending,
            checked: 0,
            missing: 0,
            last_job: None,
            failed: 0,
            limited,
        })
    }
}

fn stable(m: &query::MessageItem) -> String {
    if m.server_id != 0 {
        format!("srv:{}", m.server_id)
    } else {
        format!("local:{}:{}:{}", m.source_shard, m.local_id, m.time)
    }
}

fn absent(
    response: &serde_json::Value,
    name: &str,
    rows: &[query::MessageItem],
    inventory: &HashMap<i64, HashMap<i64, usize>>,
    counts: &HashMap<i64, usize>,
) -> Result<Vec<MessageRef>, String> {
    let invalid = "云端消息核对响应不完整。";
    let [entry] = response["list"].as_array().ok_or(invalid)?.as_slice() else {
        return Err(invalid.into());
    };
    if entry["username"] != name {
        return Err(invalid.into());
    }
    let mut keys = ExistingUploadKeys::default();
    let found = entry["keys"].as_array().ok_or(invalid)?;
    collect_existing_keys(found, &mut keys)?;
    if keys.legacy.len() + keys.stable.len() != found.len() {
        return Err(invalid.into());
    }
    let mut missing = Vec::new();
    for m in rows {
        if m.server_id != 0 && counts.get(&m.server_id) != Some(&1) {
            return Err("微信服务端消息编号存在重复，无法核对。".into());
        }
        if keys.stable.contains(&stable(m)) {
            continue;
        }
        match keys.legacy.get(&m.local_id) {
            Some(Some(time)) if *time == m.time => {
                if inventory
                    .get(&m.local_id)
                    .and_then(|times| times.get(&m.time))
                    != Some(&1)
                {
                    return Err("同秒消息标识冲突，无法确认完整性。".into());
                }
                continue;
            }
            Some(None) => return Err(invalid.into()),
            _ => missing.push(MessageRef {
                local_id: m.local_id,
                time: m.time,
                source_shard: m.source_shard.clone(),
            }),
        }
    }
    Ok(missing)
}

pub(super) async fn page(
    data: &Path,
    s: &AppSettings,
    owner: &UploadOwner,
    token: &str,
    state: &mut Ledger,
) -> Result<Option<UploadJob>, String> {
    let Some(audit) = state.audit.as_mut() else {
        return Ok(None);
    };
    let Some(chat) = audit.pending.front().cloned() else {
        return Ok(None);
    };
    let name = &chat.name;
    if !permitted(s, owner, name)
        || bounds(s, owner, name) != chat.bounds
        || chat.explicit
            != s.chat
                .initial_ranges
                .get(&owner.account_id)
                .is_some_and(|r| r.contains_key(name))
    {
        audit.pending.pop_front();
        audit.failed += 1;
        audit.last_job = None;
        audit.missing = 0;
        return Ok(None);
    }
    let cache = decrypt::cache_dir(data, &owner.account_id);
    let read = chat.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        if !query::chat_present(&cache, &read.name)? {
            return Err("核对范围内的消息分库暂时不可用。".to_string());
        }
        let rows = query::upload_page(
            &cache,
            &read.name,
            read.since,
            Some(read.until),
            read.after,
            PAGE + 1,
        )?;
        let ids: Vec<_> = rows.iter().take(PAGE).map(|m| m.local_id).collect();
        let servers: Vec<_> = rows.iter().take(PAGE).map(|m| m.server_id).collect();
        let inventory = query::local_id_inventory_for(&cache, &read.name, Some(&ids))?;
        let counts = query::server_id_counts_for(&cache, &read.name, Some(&servers))?;
        Ok((rows, inventory, counts))
    })
    .await
    .map_err(|e| e.to_string())?;
    let (rows, inventory, counts) = match result {
        Ok(data) => data,
        Err(error) => {
            audit.pending.pop_front();
            audit.failed += 1;
            audit.last_job = None;
            audit.missing = 0;
            state.error = Some(error);
            return Ok(None);
        }
    };
    let page = &rows[..rows.len().min(PAGE)];
    if page.iter().any(|m| !within_window(s, owner, name, m.time)) {
        return Err("历史核对范围已变化，请重新核对。".into());
    }
    let missing = if page.is_empty() {
        vec![]
    } else {
        let mut keys: Vec<_> = page
            .iter()
            .flat_map(|m| [format!("src:{}", m.local_id), stable(m)])
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let payload = serde_json::json!({"source_account_id":owner.account_id,"queries":[{"username":name,"keys":keys}]});
        let live = settings::load(data)?;
        validate_owner_state(&live, owner, token)?;
        if !due(&live, owner, Local::now())
            || shared_backup_changed(s, &live)
            || account_backup_changed(s, &live, &owner.account_id)
            || desktop_credentials::load(data, &owner.base_url)?.access != token
        {
            return Err("核对范围或登录状态已改变。".into());
        }
        let response = fixed_identity_json(
            data,
            &owner.base_url,
            token,
            reqwest::Method::POST,
            &format!("/api/v1/spaces/{}/desktop/message-keys", owner.space_id),
            Some(&payload),
        )
        .await?;
        absent(&response, name, page, &inventory, &counts)?
    };
    if let Some(id) = audit.last_job.as_ref() {
        let previous = s
            .upload_queue
            .iter()
            .find(|j| j.id == *id && j.owner.as_ref() == Some(owner))
            .ok_or("历史补传记录缺失，请重新核对。")?;
        if previous.status != "cancelled" {
            if !upload_completion_is_verified(previous) {
                return Err("历史补传尚未解析成功。".into());
            }
            if previous
                .scope
                .as_ref()
                .and_then(|scope| scope.message_selection.get(name))
                .is_none_or(|refs| {
                    refs.iter().any(|r| {
                        missing.contains(r)
                            || !page.iter().any(|m| {
                                r.local_id == m.local_id
                                    && r.time == m.time
                                    && r.source_shard == m.source_shard
                            })
                    })
                })
            {
                return Err("历史补传已解析，仍有消息未确认入库。".into());
            }
        }
    }
    if !missing.is_empty() {
        audit.missing = missing.len();
        let work = Work::History {
            policy: s.backup.attachments.clone(),
            explicit: chat.explicit,
            since: chat.bounds.0,
            until: chat.bounds.1,
        };
        let job = make_job(owner, name, missing, chat.since, Some(chat.until), work)?;
        audit.last_job = Some(job.id.clone());
        return Ok(Some(job));
    }
    audit.last_job = None;
    audit.missing = 0;
    audit.checked += page.len();
    audit.pending.pop_front();
    if rows.len() > PAGE {
        let mut continuation = chat;
        continuation.after = page.last().map(query::MessageCursor::from_message);
        audit.pending.push_back(continuation);
    } else if let Some((since, until)) = chat.next_range {
        audit.pending.push_back(Chat {
            since: Some(since),
            until,
            after: None,
            next_range: None,
            ..chat
        });
    }
    if audit.pending.is_empty() {
        state.last_check = Some(Utc::now().timestamp());
    }
    Ok(None)
}
