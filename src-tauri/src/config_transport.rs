//! #221 wire proposal. Only an exact capability advertisement enables it.
use super::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const LEGACY_BODY_BYTES: usize = 2 * 1024 * 1024;
// A compatibility boundary for v1 servers, not a local selection limit.
const LEGACY_USERNAME_LIMIT: usize = 1000;
const UPGRADE: &str = "当前服务端不支持此大小的备份配置，请升级服务端或缩小选择范围。";
const UNCONFIRMED: &str = "服务端未确认本次设置，请重试。";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Staging {
    base_revision: u64,
    part_bytes: usize,
}

#[derive(Debug)]
pub(super) struct Failure {
    pub message: String,
    pub blocked: bool,
}
impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            blocked: false,
        }
    }
}
fn blocked(message: &str) -> Failure {
    Failure {
        message: message.into(),
        blocked: true,
    }
}

#[derive(Deserialize)]
struct Capabilities {
    protocol: String,
    unlimited_usernames: bool,
    config_revision: u64,
    inline_bytes: usize,
    part_bytes: usize,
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
    if let Some((_, message)) = devify_http::http_failure(status).filter(|_| status.as_u16() != 501)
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
    Ok((status, body))
}

fn require_ok((status, body): (reqwest::StatusCode, Value)) -> Result<Value, Failure> {
    match (status.as_u16(), body["code"].as_str()) {
        (200..=299, _) => Ok(body),
        (409, Some("VERSION_CONFLICT" | "PART_CONFLICT" | "UPLOAD_EXPIRED")) => {
            Err(blocked("备份配置版本已改变，请重新确认选择并保存。"))
        }
        (413, _) => Err(blocked(UPGRADE)),
        _ => Err(format!("无法读取云端数据：HTTP {}。", status.as_u16()).into()),
    }
}

async fn capabilities(
    data: &Path,
    owner: &settings::UploadOwner,
    token: &str,
) -> Result<Capabilities, Failure> {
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
        return Err(blocked(UPGRADE));
    }
    let caps: Capabilities =
        serde_json::from_value(require_ok((status, body))?).map_err(|_| blocked(UPGRADE))?;
    if caps.protocol != "desktop-sync-config/staged-v1" || !caps.unlimited_usernames {
        return Err(blocked(UPGRADE));
    }
    Ok(caps)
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
            .map_err(|e| e.message)?;
        if bytes > caps.inline_bytes.min(LEGACY_BODY_BYTES) {
            parts(&body, caps.part_bytes.min(LEGACY_BODY_BYTES)).map_err(|e| e.message)?;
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
            return Err(blocked(UPGRADE));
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

fn saved_receipt(response: &Value, mutation: &config_runtime::Mutation) -> bool {
    response["saved"] == true
        && !mutation.id().is_empty()
        && ["mutation_id", "local_revision", "target"]
            .iter()
            .all(|field| response.get(field) == mutation.body.get(field))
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
    let bytes = serde_json::to_vec(&mutation.body).map_err(|_| blocked(UNCONFIRMED))?;
    let frozen = settings::load(data)?.runtime.staging.get(id).cloned();
    let staging = match frozen {
        Some(plan) => Some(plan),
        None if needs_capabilities(&mutation.body, bytes.len()) => {
            let caps = capabilities(data, owner, token).await?;
            // Zero means the negotiated v1 path. Do not switch protocol under a
            // previously sent key if a capability response changes after a timeout.
            let part_bytes = if bytes.len() <= caps.inline_bytes.min(LEGACY_BODY_BYTES) {
                0
            } else {
                if caps.part_bytes == 0 {
                    return Err(blocked(UPGRADE));
                }
                caps.part_bytes.min(LEGACY_BODY_BYTES)
            };
            let plan = Staging {
                base_revision: caps.config_revision,
                part_bytes,
            };
            settings::update(data, |state| {
                if !state
                    .runtime
                    .pending
                    .iter()
                    .any(|m| m.id() == id && config_runtime::same_principal(&m.owner, owner))
                {
                    return Err(UNCONFIRMED.into());
                }
                state.runtime.staging.insert(id.to_string(), plan.clone());
                Ok(())
            })?;
            Some(plan)
        }
        None => None,
    };
    if let Some(staging) = staging.filter(|plan| plan.part_bytes > 0) {
        submit_staged(data, mutation, token, staging).await?;
    } else {
        let response =
            require_ok(request(data, owner, token, Method::PUT, &path(owner), Some(bytes)).await?)?;
        if !saved_receipt(&response, mutation) {
            return Err(UNCONFIRMED.to_string().into());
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
    let parts = parts(&mutation.body, staging.part_bytes)?;
    let mut header = mutation.body.clone();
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
    let receipt = |v: &Value| saved_receipt(v, mutation) && v["sha256"] == digest;
    let status = request(data, owner, token, Method::GET, &scoped(""), None).await?;
    let status = if status.0.as_u16() == 404 {
        let manifest = json!({"header_json":header,"base_revision":staging.base_revision,"parts":parts.len(),"sha256":digest});
        require_ok(
            request(
                data,
                owner,
                token,
                Method::PUT,
                &scoped(""),
                Some(manifest.to_string().into_bytes()),
            )
            .await?,
        )?
    } else {
        require_ok(status)?
    };
    if receipt(&status) {
        return Ok(());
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
    Ok(())
}

#[cfg(test)]
mod tests;
