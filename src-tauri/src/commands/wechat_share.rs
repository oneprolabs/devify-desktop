//! Explicit, user-confirmed imports. This path never opens a local WeChat account.
mod package;

use crate::devify_http::RequestTrace;
use crate::{
    app_data, checked_upload_base_url, desktop_credentials, devify_access_token_async,
    fixed_identity_get, fixed_identity_json, request_generation, settings, upload_aborted,
    upload_epoch, UPLOAD_IDENTITY_LOCK,
};
use base64::Engine as _;
use reqwest::Method;
use serde::Serialize;
use serde_json::Value;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tauri::{AppHandle, Manager};

const EXPIRY: Duration = Duration::from_secs(3 * 24 * 60 * 60);
static SUBMIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn inbox(app: &AppHandle) -> Result<PathBuf, String> {
    let path = app
        .path()
        .data_dir()
        .map_err(|_| "无法定位分享暂存区。")?
        .join(format!("{}.share-inbox", crate::build_flavor::IDENTIFIER));
    match fs::symlink_metadata(&path) {
        Ok(meta) if !meta.is_dir() || !private(&meta) => Err("分享暂存区权限无效。".into()),
        Ok(_) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(path),
        Err(_) => Err("无法访问分享暂存区。".into()),
    }
}

#[cfg(unix)]
fn private(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.uid() == unsafe { libc::getuid() } && meta.mode() & 0o077 == 0
}

#[cfg(not(unix))]
fn private(_: &fs::Metadata) -> bool {
    false
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn expired(meta: &fs::Metadata, now: SystemTime) -> bool {
    meta.modified()
        .ok()
        .and_then(|t| now.duration_since(t).ok())
        .is_some_and(|age| age >= EXPIRY)
}

fn pending(inbox: &Path) -> Result<Option<String>, String> {
    let entries = match fs::read_dir(inbox) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("无法读取分享暂存区。".into()),
    };
    let now = SystemTime::now();
    let mut first = None;
    for item in entries.filter_map(Result::ok) {
        let name = item.file_name();
        let Some((id, ext)) = name.to_str().and_then(|name| name.rsplit_once('.')) else {
            continue;
        };
        if !valid_id(id) || !matches!(ext, "zip" | "part") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(item.path()) else {
            continue;
        };
        if !meta.is_file() || !private(&meta) {
            continue;
        }
        if expired(&meta, now) {
            let _ = fs::remove_file(item.path());
        } else if ext == "zip" {
            let age_order = (meta.modified().unwrap_or(now), id.to_string());
            if first.as_ref().is_none_or(|current| age_order < *current) {
                first = Some(age_order);
            }
        }
    }
    Ok(first.map(|(_, id)| id))
}

fn staged_path(app: &AppHandle, id: &str) -> Result<PathBuf, String> {
    if !cfg!(target_os = "macos") || !valid_id(id) {
        return Err("分享标识无效。".into());
    }
    Ok(inbox(app)?.join(format!("{id}.zip")))
}

#[cfg(unix)]
fn open_staged(path: &Path) -> Result<File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "分享文件不再可用，请重新分享。".into())
}

#[cfg(not(unix))]
fn open_staged(_: &Path) -> Result<File, String> {
    Err("此系统不支持微信分享导入。".into())
}

async fn read_share(path: PathBuf) -> Result<package::Share, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let file = open_staged(&path)?;
        let meta = file.metadata().map_err(|_| "无法读取分享文件。")?;
        if !meta.is_file() || !private(&meta) || expired(&meta, SystemTime::now()) {
            return Err("分享文件已过期或权限不正确，请重新分享。".into());
        }
        if meta.len() > package::MAX_ZIP as u64 {
            return Err("分享压缩包超过 32 MB，请分批分享。".into());
        }
        package::read_archive(file)
    })
    .await
    .map_err(|_| "无法读取分享文件。")?
}

#[derive(Serialize)]
pub(crate) struct Review {
    id: String,
    fingerprint: Option<String>,
    text: String,
    images: usize,
    skipped: usize,
    problem: Option<String>,
}

#[tauri::command]
pub(crate) async fn wechat_share_review(app: AppHandle) -> Result<Option<Review>, String> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let Some(id) = pending(&inbox(&app)?)? else {
        return Ok(None);
    };
    Ok(Some(match read_share(staged_path(&app, &id)?).await {
        Ok(share) => Review {
            id,
            fingerprint: Some(share.fingerprint()),
            text: share.text,
            images: share.images.len(),
            skipped: share.skipped,
            problem: None,
        },
        Err(error) => Review {
            id,
            fingerprint: None,
            text: String::new(),
            images: 0,
            skipped: 0,
            problem: Some(error),
        },
    }))
}

#[tauri::command]
pub(crate) async fn wechat_share_image(
    app: AppHandle,
    id: String,
    fingerprint: String,
    index: usize,
) -> Result<String, String> {
    let share = read_share(staged_path(&app, &id)?).await?;
    if share.fingerprint() != fingerprint {
        return Err("分享内容已更改，请重新打开预览。".into());
    }
    tauri::async_runtime::spawn_blocking(move || {
        let image = share.images.get(index).ok_or("没有找到该图片。")?;
        image.validate()?;
        Ok(format!(
            "data:{};base64,{}",
            image.mime(),
            base64::engine::general_purpose::STANDARD.encode(&image.bytes)
        ))
    })
    .await
    .map_err(|_| "无法读取分享图片。")?
}

#[tauri::command]
pub(crate) fn wechat_share_discard(app: AppHandle, id: String) -> Result<(), String> {
    let _lease = SUBMIT.try_lock().map_err(|_| "正在提交分享，请稍候。")?;
    remove_staged(&staged_path(&app, &id)?)
}

fn remove_staged(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("无法清理分享暂存文件。".into()),
    }
}

#[derive(Serialize)]
pub(crate) struct Targets {
    service: String,
    generation: String,
}

#[tauri::command]
pub(crate) async fn wechat_share_targets(app: AppHandle) -> Result<Targets, String> {
    let data = app_data(&app);
    let service = checked_upload_base_url(settings::load_shared(&data)?.as_ref())?;
    let token = devify_access_token_async(&data, &service).await?;
    let generation = request_generation(&data, &service, &token)?;
    Ok(Targets {
        service,
        generation: generation.to_string(),
    })
}

#[derive(Serialize)]
pub(crate) struct Submitted {
    detail_url: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_warning: Option<String>,
}

#[tauri::command]
pub(crate) async fn wechat_share_submit(
    app: AppHandle,
    id: String,
    fingerprint: String,
    generation: String,
) -> Result<Submitted, String> {
    let _one = SUBMIT.try_lock().map_err(|_| "正在提交另一批分享。")?;
    let path = staged_path(&app, &id)?;
    let share = read_share(path.clone()).await?;
    if share.fingerprint() != fingerprint {
        return Err("分享内容已更改，请重新打开预览。".into());
    }
    let share = tauri::async_runtime::spawn_blocking(move || {
        summary_text(&share)?;
        Ok::<_, String>(share)
    })
    .await
    .map_err(|_| "无法读取分享图片。")??;

    let data = app_data(&app);
    let epoch = upload_epoch();
    let _identity = UPLOAD_IDENTITY_LOCK
        .try_read()
        .map_err(|_| "登录状态正在切换，请稍后重试。")?;
    let base = checked_upload_base_url(settings::load_shared(&data)?.as_ref())?;
    let (credentials, captured) = desktop_credentials::load_with_generation(&data, &base)?;
    if generation.parse::<u64>().ok() != Some(captured) {
        return Err("登录状态已改变，请重新打开预览。".into());
    }
    let token = credentials.access.as_str();
    let checkpoint = || {
        if upload_aborted(epoch) || request_generation(&data, &base, token).ok() != Some(captured) {
            return Err("登录状态已改变，请重新打开预览。".into());
        }
        if !settings::same_service_url(
            &base,
            &checked_upload_base_url(settings::load_shared(&data)?.as_ref())?,
        ) {
            return Err("服务端地址已改变，请重新打开预览。".into());
        }
        Ok(())
    };
    checkpoint()?;
    let user = fixed_identity_get(&data, &base, token, "/api/v1/auth/user").await?;
    let user_id = user["id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or("无法确认当前登录用户。")?;
    let mut submitted = submit_share(
        &data,
        &base,
        token,
        user_id,
        &fingerprint,
        share,
        &checkpoint,
    )
    .await?;
    checkpoint()?;
    submitted.local_warning = remove_staged(&path).err();
    Ok(submitted)
}

fn summary_text(share: &package::Share) -> Result<&str, String> {
    if share.skipped > 0 {
        return Err("分享包含无法导入的附件，请重新选择文字和图片。".into());
    }
    if share.text.trim().is_empty() && share.images.is_empty() {
        return Err("这批分享没有可总结的文字。".into());
    }
    for image in &share.images {
        image.validate()?;
    }
    Ok(&share.text)
}

const THREADLINES: &str = "/api/v1/threadlines";
const WECHAT_SHARE_ENDPOINT: &str = "/api/v1/threadlines/wechat-share";
const LEGACY_ATTACHMENTS: &str = "当前服务端不支持图片分享，请联系管理员升级。内容仍保存在本机。";

fn complete_receipt(
    base: &str,
    record: &Value,
    fingerprint: &str,
    user_id: i64,
    attachment_count: usize,
) -> Result<Submitted, String> {
    if record["source"].as_str() != Some("wechat_share")
        || record["content_fingerprint"].as_str() != Some(fingerprint)
        || record["attachment_count"].as_u64() != Some(attachment_count as u64)
    {
        return Err("无法确认服务端已接收完整的分享内容，请重试。".into());
    }
    receipt(
        base,
        record,
        &format!("wechat-share-{fingerprint}@import.invalid"),
        user_id,
    )
}

fn share_http_error(status: reqwest::StatusCode, payload: &Value) -> String {
    let code = payload
        .get("error_code")
        .and_then(Value::as_str)
        .or_else(|| payload["data"]["error_code"].as_str());
    match code {
        Some("invalid_image") => "服务端未能读取分享图片，请重新分享。",
        Some("invalid_share") => "服务端拒绝了分享内容，请检查后重试。",
        Some("idempotency_conflict") => "分享内容与原提交不一致，请重新分享。",
        Some("quota") => "当前账号的总结额度不足，请检查额度后重试。",
        Some("storage_failed") => "服务端未能保存完整内容，请稍后重试。",
        _ => match status.as_u16() {
            400 | 422 => "服务端拒绝了分享内容，请检查后重试。",
            401 => "登录已失效，请重新登录。",
            403 => "当前账号没有提交总结的权限。",
            409 => "分享内容与原提交不一致，请重新分享。",
            413 => "分享内容超过服务端大小限制，请分批分享。",
            415 => "当前服务端不支持此分享格式，请联系管理员。",
            429 => "请求过于频繁或额度不足，请稍后重试。",
            500..=599 => "服务端未确认完整接收，请稍后重试。",
            _ => "提交总结失败，内容仍保存在本机，请重试。",
        },
    }
    .into()
}

async fn submit_share(
    data: &Path,
    base: &str,
    token: &str,
    user_id: i64,
    fingerprint: &str,
    share: package::Share,
    checkpoint: impl Fn() -> Result<(), String>,
) -> Result<Submitted, String> {
    use reqwest::multipart::{Form, Part};
    let count = share.images.len();
    let mut form = Form::new()
        .text("idempotency_key", fingerprint.to_string())
        .text("text_content", share.text.clone());
    for image in share.images {
        let mime = image.mime();
        form = form.part(
            "images",
            Part::bytes(image.bytes)
                .file_name(image.filename)
                .mime_str(mime)
                .map_err(|_| "无法准备分享图片。")?,
        );
    }
    checkpoint()?;
    let url = format!("{base}{WECHAT_SHARE_ENDPOINT}");
    let mut response = crate::http_client::upload()
        .post(&url)
        .bearer_auth(token)
        .multipart(form)
        .send_traced_hinted(
            data,
            crate::diagnostics::Module::Upload,
            crate::diagnostics::request_hint("POST", &url),
        )
        .await
        .map_err(|_| "提交总结连接中断，内容仍保存在本机，请重试。")?;
    let status = response.status();
    // Only a server without the dedicated route may use the legacy text-only path.
    // No fallback on ambiguous responses or attachment shares.
    if matches!(status.as_u16(), 404 | 405) {
        if count > 0 {
            return Err(LEGACY_ATTACHMENTS.into());
        }
        return submit_summary(
            data,
            base,
            token,
            user_id,
            fingerprint,
            &share.text,
            checkpoint,
        )
        .await;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "提交总结连接中断，内容仍保存在本机，请重试。")?
    {
        crate::append_retry_identity_body(&mut body, &chunk)?;
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(share_http_error(status, &payload));
    }
    if !matches!(status.as_u16(), 200 | 201) || !matches!(payload["code"].as_u64(), Some(200 | 201))
    {
        return Err("无法确认服务端已接收完整的分享内容，请重试。".into());
    }
    checkpoint()?;
    complete_receipt(base, &payload["data"], fingerprint, user_id, count)
}

fn receipt(
    base: &str,
    record: &Value,
    message_id: &str,
    user_id: i64,
) -> Result<Submitted, String> {
    let owner = record["user_id"]
        .as_i64()
        .or_else(|| record["user"]["id"].as_i64());
    if record["message_id"].as_str() != Some(message_id) || owner != Some(user_id) {
        return Err("无法确认总结记录属于本次分享。".into());
    }
    let id = record_id(record)?;
    let status = record["status"]
        .as_str()
        .filter(|status| matches!(*status, "fetched" | "processing" | "success" | "failed"))
        .ok_or("无法确认总结处理状态。")?;
    Ok(Submitted {
        detail_url: format!("{base}/chats/{id}"),
        status: status.into(),
        local_warning: None,
    })
}

fn record_id(record: &Value) -> Result<&str, String> {
    let id = record["uuid"].as_str().ok_or("未收到总结记录编号。")?;
    if id.len() != 36
        || !id.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return Err("总结记录编号无效。".into());
    }
    Ok(id)
}

async fn submit_summary(
    data: &Path,
    base: &str,
    token: &str,
    user_id: i64,
    fingerprint: &str,
    text: &str,
    checkpoint: impl Fn() -> Result<(), String>,
) -> Result<Submitted, String> {
    let marker = format!("wechat-share-{fingerprint}");
    let message_id = format!("{marker}@import.invalid");
    let lookup = format!("{THREADLINES}?search={marker}");
    checkpoint()?;
    let response = fixed_identity_get(data, base, token, &lookup).await?;
    let records = response["list"]
        .as_array()
        .ok_or("无法读取已有总结记录。")?;
    if let Some(record) = records
        .iter()
        .find(|row| row["message_id"].as_str() == Some(&message_id))
    {
        checkpoint()?;
        let detail = fixed_identity_get(
            data,
            base,
            token,
            &format!("{THREADLINES}/{}", record_id(record)?),
        )
        .await?;
        return receipt(base, &detail, &message_id, user_id);
    }
    let body = serde_json::json!({
        "user_id": user_id,
        "message_id": message_id,
        "subject": format!("微信分享 · {marker}"),
        "sender": "wechat-share@import.invalid",
        "recipients": "wechat-share@import.invalid",
        "received_at": chrono::Utc::now().to_rfc3339(),
        "text_content": text,
    });
    checkpoint()?;
    let result =
        fixed_identity_json(data, base, token, Method::POST, THREADLINES, Some(&body)).await?;
    receipt(base, &result, &message_id, user_id)
}

#[cfg(test)]
mod tests;
