//! Bounded local conversation and message reads for WeChat and WhatsApp.
use crate::chat::access::{allowed_usernames, require_whatsapp_attachment_session, validate_account_id, whatsapp_allowed_usernames};
use crate::chat::{session_pages, LOCAL_READ_BUDGET};
use crate::wechat::{
    self, decrypt,
    query::{self, DigestReport, MessageItem, SearchReport, SessionItem},
};
use crate::{app_data, config_runtime, settings, task_store, whatsapp};
use serde::Serialize;
use sha2::Digest;
use std::collections::HashSet;
use tauri::AppHandle;

// Preserve the existing flat IPC contract while adding an optional search.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub(crate) async fn chat_sessions(
    app: AppHandle,
    account_id: String,
    limit: Option<usize>,
    offset: Option<usize>,
    focus_username: Option<String>,
    focus_usernames: Option<Vec<String>>,
    page_token: Option<String>,
    search: Option<String>,
) -> Result<Vec<SessionItem>, String> {
    let _read_budget = LOCAL_READ_BUDGET
        .acquire()
        .await
        .map_err(|e| e.to_string())?;
    validate_account_id(&account_id)?;
    let search = search.unwrap_or_default().trim().to_lowercase();
    if search.chars().count() > 512 {
        return Err("搜索文字过长。".into());
    }
    if !search.is_empty() && page_token.is_none() {
        return Err(session_pages::EXPIRED.into());
    }
    let data = app_data(&app);
    let generation = crate::desktop_credentials::generation()?;
    let value = settings::load_policy(&data)?;
    let principal = value.local_owner(&data, &account_id)?;
    let offset = offset.unwrap_or(0);
    let wa = whatsapp::is_account(&account_id);
    let enabled = if wa {
        value.connectors().whatsapp_enabled
    } else {
        value.connectors().wechat_enabled
    };
    if !enabled
        || value.bound_owner(&account_id)
            .is_some_and(|old| !config_runtime::same_principal(old, &principal))
    {
        return if offset > 0 && page_token.is_some() {
            Err(session_pages::EXPIRED.into())
        } else {
            Ok(Vec::new())
        };
    }
    if wa {
        require_whatsapp_account(&account_id)?;
    }
    let cache = decrypt::cache_dir(&data, &account_id);
    let limit = limit.unwrap_or(50).clamp(1, 100);
    if let Some(token) = page_token {
        if focus_username.is_some() || focus_usernames.is_some() {
            return Err(session_pages::EXPIRED.into());
        }
        let revision = value.revisions(&account_id);
        return tauri::async_runtime::spawn_blocking(move || {
            let ids = session_pages::page(
                data.clone(),
                principal,
                token,
                revision,
                search.clone(),
                offset,
                limit,
                || {
                    let allowed: HashSet<_> = value.browse_names(&account_id)
                        .into_iter()
                        .collect();
                    if allowed.is_empty() {
                        return Ok(Vec::new());
                    }
                    let mut catalog = if wa {
                        whatsapp::session_catalog(&data)?
                    } else {
                        query::session_catalog(&cache)?
                    };
                    catalog.retain(|row| {
                        allowed.contains(&row.username)
                            && (search.is_empty()
                                || row.display.to_lowercase().contains(&search)
                                || row.username.to_lowercase().contains(&search))
                    });
                    Ok(catalog)
                },
            )?;
            // The owner and both scope revisions were checked before admitting
            // this page; no need to rebuild the full whitelist for each offset.
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let wanted: HashSet<_> = ids.iter().cloned().collect();
            // A bounded query reads the current presentation of the frozen IDs.
            let details = if wa {
                whatsapp::sessions_page(&data, &wanted, limit, 0)?
            } else if cache.join("session/session.db").exists() {
                if wanted
                    .iter()
                    .any(|name| name.ends_with("@qy_g") || name.ends_with("@qy_u"))
                {
                    let _ = decrypt::prepare_business_cache(&data, &account_id, false);
                }
                query::sessions_page(&cache, Some(&wanted), Some(limit), 0)?
            } else {
                Vec::new()
            };
            let current = settings::load_policy(&data)?;
            if current.revisions(&account_id) != revision
                || crate::desktop_credentials::generation()? != generation
                || (wa && require_whatsapp_account(&account_id).is_err())
            {
                return Err(session_pages::EXPIRED.into());
            }
            Ok(session_pages::present(ids, details, wa))
        })
        .await
        .map_err(|e| format!("读取会话失败：{e}"))?;
    }
    let mut allowed: HashSet<String> = value.browse_names(&account_id).into_iter().collect();
    if let Some(name) = focus_username {
        allowed.retain(|v| v == &name);
    }
    if let Some(names) = focus_usernames {
        if names.len() > 40 {
            return Err("一次最多读取 40 个会话名称。".into());
        }
        let names: HashSet<_> = names.into_iter().collect();
        allowed.retain(|v| names.contains(v));
    }
    let cache_key = hex::encode(sha2::Sha256::digest(
        serde_json::to_vec(&(
            "sessions-v1",
            &principal,
            limit,
            offset,
            &{
                let mut v: Vec<_> = allowed.iter().cloned().collect();
                v.sort();
                v
            },
        ))
        .map_err(|e| e.to_string())?,
    ));
    let read_data = data.clone();
    let read_key = cache_key.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if !wa
            && allowed
                .iter()
                .any(|name| name.ends_with("@qy_g") || name.ends_with("@qy_u"))
        {
            let _ = decrypt::prepare_business_cache(&data, &account_id, false);
        }
        let result = if wa {
            whatsapp::sessions_page(
                &data,
                &allowed,
                limit,
                offset,
            )
        } else {
            query::sessions_page(
                &cache,
                Some(&allowed),
                Some(limit),
                offset,
            )
        };
        match result {
            Ok(mut list) => {
                if let Some(old) = task_store::cache_get(&read_data, &read_key)
                    .and_then(|v| serde_json::from_value::<Vec<SessionItem>>(v).ok())
                {
                    for item in old {
                        if allowed.contains(&item.username)
                            && !list.iter().any(|s| s.username == item.username)
                        {
                            list.push(item);
                        }
                    }
                    list.sort_by(|a, b| b.last_time.cmp(&a.last_time).then_with(|| a.username.cmp(&b.username)));
                    list.truncate(limit);
                }
                if !list.is_empty() {
                    if let Ok(body) = serde_json::to_value(&list) {
                        let _ = task_store::cache_put(&read_data, &read_key, &body);
                    }
                }
                Ok(list)
            }
            Err(error) if !wa && !cache.join("session/session.db").exists() => {
                task_store::cache_get(&read_data, &read_key)
                    .and_then(|v| serde_json::from_value(v).ok())
                    .ok_or(error)
            }
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(|e| format!("读取会话失败：{e}"))?
}

#[derive(Serialize)]
pub(crate) struct AvatarItem {
    username: String,
    data_url: String,
}

#[derive(Serialize)]
pub(crate) struct WechatAccountProfile {
    nickname: Option<String>,
    alias: Option<String>,
    avatar: Option<String>,
}

#[tauri::command]
pub(crate) async fn wechat_account_profile(
    app: AppHandle,
    account_id: String,
) -> Option<WechatAccountProfile> {
    if whatsapp::is_account(&account_id) {
        let account = whatsapp::account()?;
        return Some(WechatAccountProfile {
            nickname: account.name.or_else(|| Some(account.phone)),
            alias: Some(account.id),
            avatar: None,
        });
    }
    let cache = decrypt::cache_dir(&app_data(&app), &account_id);
    let profile = query::account_profile(&cache, &account_id)?;
    let avatar = wechat::avatar::avatars(&cache, &[profile.username])
        .into_iter()
        .next()
        .map(|item| item.data_url);
    Some(WechatAccountProfile {
        nickname: profile.nickname,
        alias: profile.alias,
        avatar,
    })
}

/// Avatars for the given usernames, as `data:` URLs. Missing names are simply absent, so the
/// caller keeps its letter avatars; nothing here is an error worth interrupting a chat for.
#[tauri::command]
pub(crate) async fn wechat_avatars(
    app: AppHandle,
    account_id: String,
    usernames: Vec<String>,
) -> Vec<AvatarItem> {
    if whatsapp::is_account(&account_id) {
        return Vec::new();
    }
    let Ok(_budget) = LOCAL_READ_BUDGET.acquire().await else {
        return Vec::new();
    };
    let cache = decrypt::cache_dir(&app_data(&app), &account_id);
    tauri::async_runtime::spawn_blocking(move || {
        wechat::avatar::avatars(&cache, &usernames.into_iter().take(100).collect::<Vec<_>>())
            .into_iter()
            .map(|avatar| AvatarItem {
                username: avatar.username,
                data_url: avatar.data_url,
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

#[tauri::command]
pub(crate) async fn wechat_session_catalog(
    app: AppHandle,
    account_id: String,
) -> Result<Vec<SessionItem>, String> {
    let _budget = LOCAL_READ_BUDGET.acquire().await.map_err(|e| e.to_string())?;
    validate_account_id(&account_id)?;
    let data = app_data(&app);
    tauri::async_runtime::spawn_blocking(move || {
    if whatsapp::is_account(&account_id) {
        require_whatsapp_account(&account_id)?;
        whatsapp::session_catalog(&data)
    } else {
        query::session_catalog(&decrypt::cache_dir(&data, &account_id))
    }
    }).await.map_err(|e| format!("读取会话失败：{e}"))?
}

fn require_whatsapp_account(account_id: &str) -> Result<(), String> {
    if whatsapp::account().is_none_or(|account| account.id != account_id) {
        return Err("WhatsApp 登录账号已变化，请重新完成连接向导。".into());
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn wechat_messages(
    app: AppHandle,
    account_id: String,
    username: String,
    limit: Option<usize>,
    before: Option<i64>,
    before_id: Option<i64>,
    before_shard: Option<String>,
    include_attachments: Option<bool>,
    strict_history: Option<bool>,
    since: Option<i64>,
) -> Result<Vec<whatsapp::DesktopMessage>, String> {
    let strict_history = strict_history.unwrap_or(false);
    let include_attachments = include_attachments.unwrap_or(false) && !strict_history;
    let _read_budget = LOCAL_READ_BUDGET
        .acquire()
        .await
        .map_err(|e| e.to_string())?;
    if whatsapp::is_account(&account_id) {
        if !include_attachments && !whatsapp_allowed_usernames(&app, &account_id)?.contains(&username) {
            return Err("该会话不在当前策略白名单中。".into());
        }
        let cursor = before.map(|time| match before_id {
            Some(id) => query::MessageCursor {
                time,
                local_id: id,
                source_shard: before_shard.unwrap_or_default(),
            },
            None => query::MessageCursor::before_time(time),
        });
        let data = app_data(&app);
        return tauri::async_runtime::spawn_blocking(move || {
            let limit = limit.unwrap_or(100).clamp(1, 100);
            let rows = if strict_history {
                without_attachments(whatsapp::summary_messages(
                    &data, &username, limit, cursor, since,
                )?)
            } else if include_attachments {
                let authorize = || {
                    let _identity = crate::UPLOAD_IDENTITY_LOCK.blocking_read();
                    require_whatsapp_attachment_session(&app, &account_id, &username)
                };
                let principal = authorize()?;
                let rows = whatsapp::messages_with_attachments(&data, &username, limit, cursor)?;
                if !config_runtime::same_principal(&principal, &authorize()?) {
                    return Err("登录状态已变化，请重新打开聊天。".into());
                }
                rows
            } else {
                without_attachments(whatsapp::messages(&data, &username, limit, cursor)?)
            };
            if rows.is_empty() && before.is_none() && !strict_history {
                return Err("LOCAL_CHAT_MISSING: 本地没有这段聊天记录。".into());
            }
            Ok(rows)
        })
        .await
        .map_err(|error| format!("读取 WhatsApp 消息失败：{error}"))?;
    }
    let cache = decrypt::cache_dir(&app_data(&app), &account_id);
    let allowed = allowed_usernames(&app, &account_id)?;
    if !allowed.contains(&username) {
        return Err("该会话不在当前策略白名单中。".into());
    }
    // Both halves of the cursor come from the last row already on screen; without the id
    // this degrades to the old timestamp-only paging, which cannot see past a shared second.
    let cursor = before.map(|time| match before_id {
        Some(id) => query::MessageCursor {
            time,
            local_id: id,
            source_shard: before_shard.unwrap_or_default(),
        },
        None => query::MessageCursor::before_time(time),
    });
    if !query::is_visible_chat_username(&username) {
        return Err("该会话不在查看范围内。".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        if username.ends_with("@qy_g") || username.ends_with("@qy_u") {
            decrypt::prepare_business_cache(&app_data(&app), &account_id, true)?;
        }
        let limit = limit.unwrap_or(100).clamp(1, 100);
        if strict_history {
            return Ok(without_attachments(query::summary_messages(
                &cache, &username, limit, cursor, since,
            )?));
        }
        if !query::chat_present(&cache, &username)? {
            return Err("LOCAL_CHAT_MISSING: 本地没有这段聊天记录。".into());
        }
        let rows = query::messages(&cache, &username, limit, cursor)?;
        if rows.is_empty() && before.is_none() {
            return Err("LOCAL_CHAT_MISSING: 本地没有这段聊天记录。".into());
        }
        Ok(without_attachments(rows))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn without_attachments(messages: Vec<MessageItem>) -> Vec<whatsapp::DesktopMessage> {
    messages.into_iter().map(|message| whatsapp::DesktopMessage { message, attachment: None }).collect()
}

/// Bounded keyword search over decrypted message content.
///
/// `max_sessions` caps how many conversations are scanned; the report tells the UI how
/// many were actually scanned and how many were skipped, so results are never presented
/// as exhaustive when they are not.
#[tauri::command]
pub(crate) async fn wechat_search(
    app: AppHandle,
    account_id: String,
    keyword: String,
    groups_only: Option<bool>,
    max_sessions: Option<usize>,
) -> Result<SearchReport, String> {
    if whatsapp::is_account(&account_id) {
        let allowed = whatsapp_allowed_usernames(&app, &account_id)?;
        let data = app_data(&app);
        return tauri::async_runtime::spawn_blocking(move || {
            let mut report =
                whatsapp::search(&data, &keyword, max_sessions.unwrap_or(200), Some(&allowed))?;
            // Rust enforces the whitelist even though the search only ever returns names.
            report.hits.retain(|hit| allowed.contains(&hit.username));
            if !groups_only.unwrap_or(false) {
                return Ok(report);
            }
            report.hits.retain(|hit| hit.is_group);
            Ok(report)
        })
        .await
        .map_err(|error| format!("搜索失败：{error}"))?;
    }
    let cache = decrypt::cache_dir(&app_data(&app), &account_id);
    let allowed = allowed_usernames(&app, &account_id)?;
    query::search_filtered(
        &cache,
        &keyword,
        groups_only.unwrap_or(false),
        max_sessions.unwrap_or(200),
        Some(&allowed),
    )
}

#[tauri::command]
pub(crate) async fn wechat_digest(
    app: AppHandle,
    account_id: String,
    usernames: Vec<String>,
    since: Option<i64>,
    until: Option<i64>,
) -> Result<DigestReport, String> {
    let cache = decrypt::cache_dir(&app_data(&app), &account_id);
    let allowed = allowed_usernames(&app, &account_id)?;
    if usernames.iter().any(|username| !allowed.contains(username)) {
        return Err("整理内容包含不在当前策略白名单中的会话。".into());
    }
    query::digest_filtered(&cache, &usernames, since, until, Some(&allowed))
}
