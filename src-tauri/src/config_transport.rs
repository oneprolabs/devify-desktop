//! #221 wire proposal. Only an exact capability advertisement enables it.
use super::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const LEGACY_BODY_BYTES: usize = 2 * 1024 * 1024;
// A compatibility boundary for v1 servers, not a local selection limit.
const LEGACY_USERNAME_LIMIT: usize = 1000;
const UPGRADE: &str = "当前服务端不支持此大小的备份配置，请升级服务端或缩小选择范围。";
const TOO_LARGE: &str = "备份配置超过服务端暂存容量，请缩小选择范围。";
const BODY_LIMIT: &str = "备份配置请求超过服务端单次大小限制，请缩小选择范围。";
const QUOTA_BUSY: &str = "服务端备份配置暂存空间暂满，稍后自动重试。";
const ROLLBACK: &str = "服务端暂不支持已受保护的备份配置，请恢复兼容版本后再保存。";
const UNCONFIRMED: &str = "服务端未确认本次设置，请重试。";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Staging {
    base_revision: u64,
    part_bytes: usize,
    #[serde(default)]
    legacy: bool,
    #[serde(default)]
    staging_bytes: Option<usize>,
    #[serde(default)]
    max_parts: Option<usize>,
}
impl Staging {
    pub(crate) fn is_multipart(&self) -> bool {
        self.part_bytes > 0
    }
}

#[derive(Debug)]
pub(super) struct Failure {
    pub message: String,
    pub blocked: bool,
    pub retry_until: Option<i64>,
}
impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            blocked: false,
            retry_until: None,
        }
    }
}
fn blocked(message: &str) -> Failure {
    Failure {
        message: message.into(),
        blocked: true,
        retry_until: None,
    }
}

#[derive(Deserialize)]
struct Capabilities {
    protocol: String,
    unlimited_usernames: bool,
    config_revision: u64,
    inline_bytes: usize,
    part_bytes: usize,
    #[serde(default)]
    requires_revision: bool,
    #[serde(default)]
    staging_bytes: Option<usize>,
    #[serde(default)]
    max_parts: Option<usize>,
    #[serde(default, rename = "max_uploads")]
    _max_uploads: Option<usize>,
    #[serde(default, rename = "ttl_seconds")]
    _ttl_seconds: Option<i64>,
}

/// Delay is a lower bound from the server, plus a small positive jitter.
/// Never retry before a valid server delay; use a fallback for malformed values.
pub(crate) fn retry_deadline(
    headers: &reqwest::header::HeaderMap,
    fallback: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> i64 {
    let seconds = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .parse::<u64>()
                .ok()
                .map(|seconds| i64::try_from(seconds).unwrap_or(i64::MAX))
                .or_else(|| {
                    chrono::DateTime::parse_from_rfc2822(value)
                        .ok()
                        .map(|time| time.timestamp().saturating_sub(now.timestamp()))
                })
        })
        .unwrap_or(if fallback < 0 { 30 } else { fallback })
        .max(1);
    now.timestamp()
        .saturating_add(seconds)
        .saturating_add(i64::from(now.timestamp_subsec_millis() % 11))
}

fn retry_failure(message: &str, deadline: i64) -> Failure {
    Failure {
        message: message.into(),
        blocked: false,
        retry_until: Some(deadline),
    }
}

pub(crate) fn record_upload_backpressure(
    data: &Path,
    owner: &settings::UploadOwner,
    token: &str,
    headers: &reqwest::header::HeaderMap,
) -> Result<(), String> {
    let deadline = retry_deadline(headers, 30, chrono::Utc::now());
    settings::update(data, |s| {
        validate_owner_state(s, owner, token)?;
        if desktop_credentials::load(data, &owner.base_url)?.access != token
            || !config_runtime::same_principal(
                &config_runtime::local_owner(data, s, &owner.account_id)?,
                owner,
            )
        {
            return Err("登录状态已改变。".into());
        }
        let source = s
            .runtime
            .sources
            .get_mut(&owner.account_id)
            .filter(|source| {
                source
                    .owner
                    .as_ref()
                    .is_some_and(|old| config_runtime::same_principal(old, owner))
            })
            .ok_or("来源已移除。")?;
        source.upload_retry_until = source.upload_retry_until.max(deadline);
        Ok(())
    })?;
    Ok(())
}

pub(crate) fn ensure_upload_backoff(
    data: &Path,
    owner: &settings::UploadOwner,
) -> Result<(), String> {
    let s = settings::load(data)?;
    if s.runtime
        .sources
        .get(&owner.account_id)
        .is_some_and(|source| {
            source
                .owner
                .as_ref()
                .is_some_and(|live| config_runtime::same_principal(live, owner))
                && source.upload_retry_until > chrono::Utc::now().timestamp()
        })
    {
        return Err("服务端上传队列繁忙，稍后自动重试。".into());
    }
    Ok(())
}

fn needs_capabilities(body: &Value, bytes: usize) -> bool {
    bytes > LEGACY_BODY_BYTES
        || body["payload"]["usernames"]
            .as_array()
            .is_some_and(|names| names.len() > LEGACY_USERNAME_LIMIT)
}

fn path(owner: &settings::UploadOwner) -> String {
    format!("/api/v1/spaces/{}/desktop/sync-config", owner.space_id)
}

fn query(owner: &settings::UploadOwner) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("device_id", &owner.device_id)
        .append_pair("platform", expected_source_type(&owner.account_id))
        .append_pair("source_account_id", &owner.account_id)
        .finish()
}

async fn request(
    data: &Path,
    owner: &settings::UploadOwner,
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<(reqwest::StatusCode, Value), Failure> {
    let settings = settings::load(data)?;
    validate_owner_state(&settings, owner, token)?;
    if !config_runtime::same_principal(
        &config_runtime::local_owner(data, &settings, &owner.account_id)?,
        owner,
    ) || desktop_credentials::load(data, &owner.base_url)?.access != token
    {
        return Err("登录状态已改变。".to_string().into());
    }
    let policy = RetryPolicy::for_method(&method);
    let mut request = http_client::strict()
        .request(method, format!("{}{path}", owner.base_url))
        .bearer_auth(token);
    if let Some(body) = body {
        if body.len() > LEGACY_BODY_BYTES {
            return Err(blocked(UPGRADE));
        }
        request = request.json_bytes(body);
    }
    let mut response = request
        .send_traced_retrying(data, diagnostics::Module::Upload, policy)
        .await
        .map_err(|e| devify_network_message("读取云端数据失败", &e))?;
    let status = response.status();
    let headers = response.headers().clone();
    if let Some((_, message)) =
        devify_http::http_failure(status).filter(|_| !matches!(status.as_u16(), 429 | 501))
    {
        return Err(message.to_string().into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| devify_network_message("读取云端数据失败", &e))?
    {
        append_retry_identity_body(&mut bytes, &chunk)?;
    }
    let mut body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if let Some(value) = body.get_mut("data") {
        body = value.take();
    }
    if status.as_u16() == 429 {
        let retry_until = retry_deadline(
            &headers,
            body["retry_after"].as_i64().unwrap_or(30),
            chrono::Utc::now(),
        );
        return Err(retry_failure(
            if body["code"] == "UPLOAD_LIMIT" {
                QUOTA_BUSY
            } else {
                "服务端请求限流，稍后自动重试。"
            },
            retry_until,
        ));
    }
    Ok((status, body))
}

fn require_ok((status, body): (reqwest::StatusCode, Value)) -> Result<Value, Failure> {
    match (status.as_u16(), body["code"].as_str()) {
        (200..=299, _) => Ok(body),
        (409, Some("VERSION_CONFLICT" | "PART_CONFLICT" | "UPLOAD_EXPIRED")) => {
            Err(blocked("备份配置版本已改变，请重新确认选择并保存。"))
        }
        (413, Some("UPLOAD_LIMIT")) => Err(retry_failure(
            QUOTA_BUSY,
            retry_deadline(&reqwest::header::HeaderMap::new(), 30, chrono::Utc::now()),
        )),
        (413, Some("CONFIG_TOO_LARGE")) => Err(blocked(TOO_LARGE)),
        (413, Some("BODY_LIMIT")) => Err(blocked(BODY_LIMIT)),
        (413, _) => Err(blocked(UPGRADE)),
        (400 | 422, _) => Err(blocked("备份配置不符合服务端要求，请重新确认选择并保存。")),
        _ => Err(format!("无法读取云端数据：HTTP {}。", status.as_u16()).into()),
    }
}

async fn capabilities(
    data: &Path,
    owner: &settings::UploadOwner,
    token: &str,
) -> Result<Option<Capabilities>, Failure> {
    let (status, body) = request(
        data,
        owner,
        token,
        reqwest::Method::GET,
        &format!("{}/capabilities?{}", path(owner), query(owner)),
        None,
    )
    .await?;
    if matches!(status.as_u16(), 404 | 405 | 501) {
        return Ok(None);
    }
    let caps: Capabilities =
        serde_json::from_value(require_ok((status, body))?).map_err(|_| blocked(UPGRADE))?;
    if caps.protocol != "desktop-sync-config/staged-v1" || !caps.unlimited_usernames {
        return Err(blocked(UPGRADE));
    }
    Ok(Some(caps))
}

/// A reduction in local consent must not depend on an online capability check.
pub(crate) fn restricts_consent(
    previous: &settings::AppSettings,
    proposed: &settings::AppSettings,
) -> bool {
    (config_runtime::backup_enabled(previous) && !proposed.sync.enabled)
        || (previous.connectors.wechat_enabled && !proposed.connectors.wechat_enabled)
        || (previous.connectors.whatsapp_enabled && !proposed.connectors.whatsapp_enabled)
        || previous
            .chat
            .allowed_usernames
            .iter()
            .any(|(account, old)| {
                let desired: HashSet<_> = proposed
                    .chat
                    .allowed_usernames
                    .get(account)
                    .into_iter()
                    .flatten()
                    .collect();
                old.iter().any(|name| {
                    !desired.contains(name)
                        || previous
                            .chat
                            .initial_ranges
                            .get(account)
                            .and_then(|ranges| ranges.get(name))
                            != proposed
                                .chat
                                .initial_ranges
                                .get(account)
                                .and_then(|ranges| ranges.get(name))
                })
            })
}

/// Prevent a knowingly unsupported edit from becoming a queued full overwrite.
/// Ordinary small saves do not need an extra request.
pub(super) async fn preflight(data: &Path, proposed: &settings::AppSettings) -> Result<(), String> {
    let previous = settings::load(data)?;
    if previous.user_settings_revision != proposed.user_settings_revision {
        return Err("SETTINGS_CONFLICT: 设置已在其他位置更改，请重新加载后重试。".into());
    }
    if !settings::same_service_url(&previous.devify.base_url, &proposed.devify.base_url)
        || previous.devify.active_space_id != proposed.devify.active_space_id
        || previous.devify.device_id != proposed.devify.device_id
    {
        return Ok(());
    }
    // Persist revocation first even when the same edit contains additions. The
    // upload intersection excludes additions until remote confirmation.
    if restricts_consent(&previous, proposed) {
        return Ok(());
    }
    for (account, names) in &proposed.chat.allowed_usernames {
        // A small list may still need negotiation near the body boundary. Measure
        // the entire frozen envelope, not the character count or a per-ID estimate.
        if names.is_empty() || !account_backup_changed(&previous, proposed, account) {
            continue;
        }
        let payload = config_runtime::payload(proposed, account, false);
        let body = config_runtime::envelope(
            &previous.devify.device_id,
            account,
            &"0".repeat(32),
            u64::MAX,
            payload,
        );
        let bytes = serde_json::to_vec(&body).map_err(|_| UNCONFIRMED)?.len();
        if !needs_capabilities(&body, bytes) {
            continue;
        }
        let owner = config_runtime::local_owner(data, &previous, account)?;
        let token = devify_access_token_async(data, &owner.base_url).await?;
        let caps = capabilities(data, &owner, &token)
            .await
            .map_err(|e| e.message)?
            .ok_or(UPGRADE)?;
        let mut negotiated = body.clone();
        negotiated["base_revision"] = json!(caps.config_revision);
        if serde_json::to_vec(&negotiated)
            .map_err(|_| UNCONFIRMED)?
            .len()
            > caps.inline_bytes.min(LEGACY_BODY_BYTES)
        {
            staged_parts(
                &body,
                caps.config_revision,
                caps.part_bytes.min(LEGACY_BODY_BYTES),
                caps.staging_bytes,
                caps.max_parts,
            )
            .map_err(|e| e.message)?;
        }
    }
    Ok(())
}

struct Part {
    bytes: Vec<u8>,
    digest: String,
}

fn parts(body: &Value, budget: usize) -> Result<Vec<Part>, Failure> {
    let names = body["payload"]["usernames"]
        .as_array()
        .ok_or_else(|| blocked(UNCONFIRMED))?;
    let ranges = &body["payload"]["initial_ranges"];
    // Each part carries its own digest. The exact body counts escaping and UTF-8,
    // including the envelope; the digest is always 64 ASCII bytes.
    let prefix = b"{\"sha256\":\"";
    let suffix = b"\",\"sessions\":";
    let overhead = prefix.len() + 64 + suffix.len() + 1;
    let mut parts = Vec::new();
    let mut entries = vec![b'['];
    let finish = |entries: &mut Vec<u8>| {
        entries.push(b']');
        let digest = hex::encode(Sha256::digest(&*entries));
        let mut bytes = Vec::with_capacity(overhead + entries.len());
        bytes.extend_from_slice(prefix);
        bytes.extend_from_slice(digest.as_bytes());
        bytes.extend_from_slice(suffix);
        bytes.extend_from_slice(entries);
        bytes.push(b'}');
        entries.truncate(1);
        Part { bytes, digest }
    };
    for name in names {
        let name = name.as_str().ok_or_else(|| blocked(UNCONFIRMED))?;
        let entry = serde_json::to_vec(&json!({"username":name,"range":ranges.get(name)}))
            .map_err(|_| blocked(UNCONFIRMED))?;
        if overhead + entry.len() + 2 > budget {
            return Err(blocked(BODY_LIMIT));
        }
        if entries.len() > 1 && overhead + entries.len() + 1 + entry.len() + 1 > budget {
            parts.push(finish(&mut entries));
        }
        if entries.len() > 1 {
            entries.push(b',');
        }
        entries.extend_from_slice(&entry);
    }
    if entries.len() > 1 {
        parts.push(finish(&mut entries));
    }
    Ok(parts)
}

struct StagedParts {
    parts: Vec<Part>,
    manifest: Vec<u8>,
    digest: String,
}

fn staged_parts(
    body: &Value,
    base_revision: u64,
    part_bytes: usize,
    staging_bytes: Option<usize>,
    max_parts: Option<usize>,
) -> Result<StagedParts, Failure> {
    let parts = parts(body, part_bytes)?;
    if max_parts.is_some_and(|max| parts.len() > max) {
        return Err(blocked(TOO_LARGE));
    }
    let mut header = body.clone();
    let payload = header["payload"]
        .as_object_mut()
        .ok_or_else(|| blocked(UNCONFIRMED))?;
    payload.remove("usernames");
    payload.remove("initial_ranges");
    let header = header.to_string();
    let mut digest = Sha256::new();
    digest.update(header.as_bytes());
    digest.update(b"\n");
    for part in &parts {
        digest.update(part.digest.as_bytes());
    }
    let digest = hex::encode(digest.finalize());
    let manifest = json!({"header_json":header,"base_revision":base_revision,"parts":parts.len(),"sha256":digest}).to_string().into_bytes();
    if manifest.len() > LEGACY_BODY_BYTES {
        return Err(blocked(BODY_LIMIT));
    }
    let total = parts.iter().fold(manifest.len(), |total, part| {
        total.saturating_add(part.bytes.len())
    });
    if staging_bytes.is_some_and(|max| total > max) {
        return Err(blocked(TOO_LARGE));
    }
    Ok(StagedParts {
        parts,
        manifest,
        digest,
    })
}

/// This request never enables an active config. A committed receipt merely
/// proves no staged bytes remain; do not mark a superseded mutation confirmed.
pub(super) async fn cancel_abandoned(
    data: &Path,
    owner: &settings::UploadOwner,
    id: &str,
    token: &str,
) -> Result<(), Failure> {
    use reqwest::Method;
    if settings::load(data)?
        .runtime
        .cancelled_staging
        .get(id)
        .is_none_or(|saved| !config_runtime::same_principal(saved, owner))
    {
        return Err(blocked("找不到待取消的备份配置。"));
    }
    let route = format!("{}/uploads/{id}?{}", path(owner), query(owner));
    let (status, body) = request(data, owner, token, Method::DELETE, &route, None).await?;
    if status.as_u16() == 404 {
        // A missing route on a rolled-back service cannot establish that the
        // old staged record was removed from the shared database.
        return if capabilities(data, owner, token).await?.is_some() {
            Ok(())
        } else {
            Err(retry_failure(
                ROLLBACK,
                retry_deadline(&reqwest::header::HeaderMap::new(), 30, chrono::Utc::now()),
            ))
        };
    }
    if status.as_u16() == 409 && body["code"] == "UPLOAD_EXPIRED" {
        return Ok(());
    }
    let response = require_ok((status, body))?;
    if (response["cancelled"] == true && response["upload_id"] == id)
        || (response["saved"] == true
            && response["mutation_id"] == id
            && response["target"]["source_account_id"] == owner.account_id
            && response["target"]["platform"] == expected_source_type(&owner.account_id)
            && response["sha256"].is_string())
    {
        return Ok(());
    }
    Err(UNCONFIRMED.to_string().into())
}

fn ensure_pending(data: &Path, mutation: &config_runtime::Mutation) -> Result<(), Failure> {
    if settings::load(data)?.runtime.pending.iter().any(|m| {
        m.id() == mutation.id() && config_runtime::same_principal(&m.owner, &mutation.owner)
    }) {
        Ok(())
    } else {
        Err(blocked("备份配置已被新的选择替换。"))
    }
}

fn saved_receipt(response: &Value, mutation: &config_runtime::Mutation) -> bool {
    response["saved"] == true
        && !mutation.id().is_empty()
        && ["mutation_id", "local_revision", "target"]
            .iter()
            .all(|field| response.get(field) == mutation.body.get(field))
}

async fn verify_current_receipt(
    data: &Path,
    owner: &settings::UploadOwner,
    token: &str,
    receipt: &Value,
) -> Result<(), Failure> {
    let confirmed = receipt["config_revision"]
        .as_u64()
        .ok_or_else(|| blocked("备份配置版本已改变，请重新确认选择并保存。"))?;
    let current = capabilities(data, owner, token)
        .await?
        .ok_or_else(|| blocked(UPGRADE))?;
    if current.config_revision != confirmed {
        return Err(blocked("备份配置版本已改变，请重新确认选择并保存。"));
    }
    Ok(())
}

pub(super) async fn submit(
    data: &Path,
    mutation: &config_runtime::Mutation,
    token: &str,
) -> Result<(), Failure> {
    use reqwest::Method;
    let owner = &mutation.owner;
    let id = mutation.id();
    if id.len() != 32
        || !id.bytes().all(|byte| byte.is_ascii_hexdigit())
        || mutation.body["device_id"].as_str() != Some(&owner.device_id)
        || mutation.body["target"]["source_account_id"].as_str() != Some(&owner.account_id)
        || mutation.body["target"]["platform"] != expected_source_type(&owner.account_id)
    {
        return Err(blocked(UNCONFIRMED));
    }
    ensure_pending(data, mutation)?;
    let bytes = serde_json::to_vec(&mutation.body).map_err(|_| blocked(UNCONFIRMED))?;
    let state = settings::load(data)?;
    let protected = config_runtime::protected_config(&state, owner);
    let frozen = state.runtime.staging.get(id).cloned();
    let staging = match frozen {
        Some(plan) => {
            if !plan.legacy && protected && capabilities(data, owner, token).await?.is_none() {
                return Err(retry_failure(
                    ROLLBACK,
                    retry_deadline(&reqwest::header::HeaderMap::new(), 30, chrono::Utc::now()),
                ));
            }
            plan
        }
        None => {
            // A formerly large target can be reduced to a small payload; still
            // negotiate its active version before writing. Only an explicit
            // unsupported route permits ordinary v1 fallback.
            let mut server_protected = false;
            let plan = match capabilities(data, owner, token).await? {
                Some(caps) => {
                    server_protected = caps.requires_revision;
                    let mut inline = mutation.body.clone();
                    inline["base_revision"] = json!(caps.config_revision);
                    let inline_len = serde_json::to_vec(&inline)
                        .map_err(|_| blocked(UNCONFIRMED))?
                        .len();
                    let part_bytes = if inline_len <= caps.inline_bytes.min(LEGACY_BODY_BYTES) {
                        0
                    } else {
                        if caps.part_bytes == 0 {
                            return Err(blocked(UPGRADE));
                        }
                        caps.part_bytes.min(LEGACY_BODY_BYTES)
                    };
                    Staging {
                        base_revision: caps.config_revision,
                        part_bytes,
                        legacy: false,
                        staging_bytes: caps.staging_bytes,
                        max_parts: caps.max_parts,
                    }
                }
                None if protected => {
                    return Err(retry_failure(
                        ROLLBACK,
                        retry_deadline(&reqwest::header::HeaderMap::new(), 30, chrono::Utc::now()),
                    ))
                }
                None if !needs_capabilities(&mutation.body, bytes.len()) => Staging {
                    base_revision: 0,
                    part_bytes: 0,
                    legacy: true,
                    staging_bytes: None,
                    max_parts: None,
                },
                None => return Err(blocked(UPGRADE)),
            };
            settings::update(data, |state| {
                if !config_runtime::same_principal(
                    &config_runtime::local_owner(data, state, &owner.account_id)?,
                    owner,
                ) || desktop_credentials::load(data, &owner.base_url)?.access != token
                {
                    return Err("登录状态已改变。".into());
                }
                if !state
                    .runtime
                    .pending
                    .iter()
                    .any(|m| m.id() == id && config_runtime::same_principal(&m.owner, owner))
                {
                    return Err(UNCONFIRMED.into());
                }
                // Persist the protected transition before an ambiguous write.
                // A small ordinary target does not lose its legacy compatibility.
                if !plan.legacy
                    && (protected
                        || server_protected
                        || plan.is_multipart()
                        || needs_capabilities(&mutation.body, bytes.len()))
                {
                    if let Some(source) =
                        state
                            .runtime
                            .sources
                            .get_mut(&owner.account_id)
                            .filter(|source| {
                                source
                                    .owner
                                    .as_ref()
                                    .is_some_and(|old| config_runtime::same_principal(old, owner))
                            })
                    {
                        source.protected_config = true;
                    }
                }
                state.runtime.staging.insert(id.to_string(), plan.clone());
                Ok(())
            })?;
            plan
        }
    };
    if staging.legacy && protected {
        return Err(blocked(ROLLBACK));
    }
    if staging.part_bytes > 0 {
        submit_staged(data, mutation, token, staging).await?;
    } else {
        let bytes = if staging.legacy {
            bytes
        } else {
            let mut inline = mutation.body.clone();
            inline["base_revision"] = json!(staging.base_revision);
            serde_json::to_vec(&inline).map_err(|_| blocked(UNCONFIRMED))?
        };
        let response =
            require_ok(request(data, owner, token, Method::PUT, &path(owner), Some(bytes)).await?)?;
        if !saved_receipt(&response, mutation) {
            return Err(UNCONFIRMED.to_string().into());
        }
        if !staging.legacy {
            verify_current_receipt(data, owner, token, &response).await?;
        }
    }
    Ok(())
}

async fn submit_staged(
    data: &Path,
    mutation: &config_runtime::Mutation,
    token: &str,
    staging: Staging,
) -> Result<(), Failure> {
    use reqwest::Method;
    let owner = &mutation.owner;
    let id = mutation.id();
    let root = format!("{}/uploads/{id}", path(owner));
    let scoped = |suffix: &str| format!("{root}{suffix}?{}", query(owner));
    let StagedParts {
        parts,
        manifest,
        digest,
    } = staged_parts(
        &mutation.body,
        staging.base_revision,
        staging.part_bytes,
        staging.staging_bytes,
        staging.max_parts,
    )?;
    let receipt = |v: &Value| saved_receipt(v, mutation) && v["sha256"] == digest;
    ensure_pending(data, mutation)?;
    let status = request(data, owner, token, Method::GET, &scoped(""), None).await?;
    let status = if status.0.as_u16() == 404 {
        ensure_pending(data, mutation)?;
        require_ok(request(data, owner, token, Method::PUT, &scoped(""), Some(manifest)).await?)?
    } else {
        require_ok(status)?
    };
    if receipt(&status) {
        return verify_current_receipt(data, owner, token, &status).await;
    }
    if status["upload_id"] != id
        || status["sha256"] != digest
        || status["base_revision"] != staging.base_revision
    {
        return Err(UNCONFIRMED.to_string().into());
    }
    let received = status["received"]
        .as_object()
        .ok_or(UNCONFIRMED.to_string())?;
    for (index, checksum) in received {
        let slot = index
            .parse::<usize>()
            .ok()
            .filter(|i| i.to_string() == *index)
            .and_then(|i| parts.get(i));
        if slot.is_none_or(|part| checksum.as_str() != Some(&part.digest)) {
            return Err(blocked("备份配置版本已改变，请重新确认选择并保存。"));
        }
    }
    for (index, part) in parts.into_iter().enumerate() {
        if received.contains_key(&index.to_string()) {
            continue;
        }
        ensure_pending(data, mutation)?;
        let response = require_ok(
            request(
                data,
                owner,
                token,
                Method::PUT,
                &scoped(&format!("/parts/{index}")),
                Some(part.bytes),
            )
            .await?,
        )?;
        if response["upload_id"] != id
            || response["index"] != index
            || response["sha256"] != part.digest
        {
            return Err(UNCONFIRMED.to_string().into());
        }
    }
    ensure_pending(data, mutation)?;
    let response = require_ok(
        request(
            data,
            owner,
            token,
            Method::POST,
            &scoped("/commit"),
            Some(json!({"sha256":digest}).to_string().into_bytes()),
        )
        .await?,
    )?;
    if !receipt(&response) {
        return Err(UNCONFIRMED.to_string().into());
    }
    verify_current_receipt(data, owner, token, &response).await
}

#[cfg(test)]
mod tests;
