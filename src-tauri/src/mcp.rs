pub(crate) mod runtime;
mod chat;
mod cloud;
mod diagnostics;
use crate::diagnostics::flow::{self, Outcome};
use chat::{accounts_json, policy_json, sessions_json, messages_json, search_json, digest_json};

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;
use crate::settings;
use crate::access;
use crate::entitlements;

const PROTOCOL_VERSION: &str = "2024-11-05";
pub const DEFAULT_BIND: &str = crate::build_flavor::AGENT_BIND;
/// Per-install bearer token. Every request needs it, including loopback ones: another
/// local user can reach 127.0.0.1 too, so "bound to loopback" is not authentication.
pub const TOKEN_FILE: &str = "agent-token";

/// Where the CLI and the install script look for the token this app generated.
pub fn token_path(app_data: &Path) -> PathBuf {
    app_data.join(TOKEN_FILE)
}

/// Read the per-install token, generating it on first run. The file is 0600 so other local
/// accounts cannot read it; `aimychats-cli` and the installer pick it up automatically.
pub fn load_or_create_token(app_data: &Path) -> Result<String, String> {
    let path = token_path(app_data);
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let value = raw.trim();
        if !value.is_empty() {
            return Ok(value.to_string());
        }
    }
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|error| format!("无法生成本机访问 Token：{error}"))?;
    let token = hex::encode(bytes);
    std::fs::create_dir_all(app_data)
        .map_err(|error| format!("无法创建应用数据目录：{error}"))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .map_err(|error| format!("无法写入本机访问 Token：{error}"))?;
    std::io::Write::write_all(&mut file, token.as_bytes())
        .map_err(|error| format!("无法写入本机访问 Token：{error}"))?;
    let _ = file.sync_all();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(token)
}

/// Whether the loopback listener may exist at all.
///
/// The port is opened for a signed-in account whose plan carries a bridge capability, and
/// only while at least one connector is on. A missing snapshot means "no": the app must not
/// expose a port before login or before the server has answered. An unenforced snapshot
/// still counts as granted so self-hosted servers without `/me/entitlements` keep working.
pub fn bridge_listen_allowed(app_data: &Path) -> bool {
    let Ok(settings) = settings::load(app_data) else {
        return false;
    };
    if !settings.connectors.wechat_enabled && !settings.connectors.whatsapp_enabled {
        return false;
    }
    let Ok(base_url) = settings.devify.resolved_base_url() else {
        return false;
    };
    if crate::desktop_credentials::load(app_data, &base_url).is_err() {
        return false;
    }
    entitlements::grants(app_data, &base_url, crate::capabilities::BRIDGE_MCP)
        || entitlements::agent_access(app_data, &base_url)
}

type Sessions = Arc<Mutex<HashMap<String, broadcast::Sender<String>>>>;

#[derive(Clone)]
struct AppState {
    app_data: PathBuf,
    token: Option<String>,
    base_url: String,
    next_session: Arc<AtomicU64>,
    sessions: Sessions,
}

struct SessionRegistration {
    id: String,
    sessions: Sessions,
}

impl Drop for SessionRegistration {
    fn drop(&mut self) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(&self.id);
        }
    }
}

#[derive(Deserialize)]
struct SessionQuery {
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

#[derive(Deserialize, Default)]
struct AccountArgs {
    account_id: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

#[derive(Deserialize)]
struct MessagesArgs {
    account_id: Option<String>,
    username: String,
    limit: Option<usize>,
    /// Timestamp of the oldest message already read; pair it with `before_id`.
    before: Option<i64>,
    /// Local id of that same message, so pages never skip a shared timestamp.
    before_id: Option<i64>,
    before_shard: Option<String>,
}

#[derive(Deserialize)]
struct SearchArgs {
    account_id: Option<String>,
    keyword: String,
    groups_only: Option<bool>,
    max_sessions: Option<usize>,
}

#[derive(Deserialize)]
struct DigestArgs {
    account_id: Option<String>,
    usernames: Vec<String>,
    since: Option<i64>,
    until: Option<i64>,
}

fn app_data_dir() -> Result<PathBuf, String> {
    env::var_os("WECHAT_DEVIFY_APP_DATA_DIR")
        .or_else(|| env::var_os("WECHAT_MCP_APP_DATA_DIR"))
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
        .ok_or_else(|| "请设置 WECHAT_DEVIFY_APP_DATA_DIR，指向应用数据目录。".into())
}

pub fn configured_token() -> Option<String> {
    ["WECHAT_AGENT_TOKEN", "WECHAT_MCP_TOKEN"]
        .iter()
        .find_map(|key| env::var(key).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Listener address. `WECHAT_AGENT_BIND` is the current name; the MCP-era variable stays
/// as a compatibility alias for existing scripts.
pub fn configured_bind() -> String {
    ["WECHAT_AGENT_BIND", "WECHAT_MCP_BIND"]
        .iter()
        .find_map(|key| env::var(key).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_BIND.into())
}

fn authorized(headers: &HeaderMap, expected: &Option<String>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| value == expected)
}

fn safe_account_id(account_id: &str) -> Result<(), String> {
    if account_id.is_empty()
        || account_id.len() > 256
        || account_id == "."
        || account_id == ".."
        || account_id.contains('/')
        || account_id.contains('\\')
    {
        return Err("账号标识无效。".into());
    }
    Ok(())
}

fn tools() -> Value {
    let mut value = json!({
        "tools": [
            {"name":"aimychats_list_accounts", "description":"列出当前 AIMyChats 中允许读取的平台和账号，后续读取传入 account_id。", "inputSchema":{"type":"object","properties":{}}},
            {
                "name": "aimychats_get_policy",
                "description": "读取当前账号和白名单会话。只返回群聊和单聊，不返回公众号、服务号或系统会话。",
                "inputSchema": {"type": "object", "properties": {"account_id": {"type": "string"}}}
            },
            {
                "name": "aimychats_list_sessions",
                "description": "分页列出当前账号允许读取的聊天会话。next_offset 非空时继续翻页。",
                "inputSchema": {"type": "object", "properties": {"account_id": {"type": "string"}, "limit":{"type":"integer","minimum":1,"maximum":500,"default":100},"offset":{"type":"integer","minimum":0,"default":0}}}
            },
            {
                "name": "aimychats_get_messages",
                "description": "读取一个白名单会话的消息。支持分页读取更早消息。",
                "inputSchema": {
                    "type": "object",
                    "required": ["username"],
                    "properties": {
                        "account_id": {"type": "string"},
                        "username": {"type": "string"},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 500, "default": 100},
                        "before": {"type": "integer", "description": "只返回这个时间戳之前的消息；与 before_id 一起使用时从上一页最后一条之后继续"},
                        "before_id": {"type": "integer", "description": "上一页最后一条消息的 local_id"},
                        "before_shard": {"type": "string", "description": "上一页最后一条消息的来源分片；与 before 和 before_id 一起传入"}
                    }
                }
            },
            {
                "name": "aimychats_search_messages",
                "description": "在白名单会话中搜索消息。搜索范围最多 200 个会话。",
                "inputSchema": {
                    "type": "object",
                    "required": ["keyword"],
                    "properties": {
                        "account_id": {"type": "string"},
                        "keyword": {"type": "string"},
                        "groups_only": {"type": "boolean", "default": false},
                        "max_sessions": {"type": "integer", "minimum": 1, "maximum": 200, "default": 200}
                    }
                }
            },
            {
                "name": "aimychats_digest",
                "description": "对指定白名单会话做确定性规则整理，输出可能的待办等素材；不是应用已生成的“我的待办”，也不是 AI 结论。查询已有待办请用 aimychats_list_todos。",
                "inputSchema": {
                    "type": "object",
                    "required": ["usernames"],
                    "properties": {
                        "account_id": {"type": "string"},
                        "usernames": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 100},
                        "since": {"type": "integer"},
                        "until": {"type": "integer"}
                    }
                }
            }
        ]
    });
    value["tools"].as_array_mut().unwrap().extend(cloud::tools());
    value
}

fn result(value: Value) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into());
    json!({"content": [{"type": "text", "text": text}]})
}

fn tool_error(message: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": message.into()}], "isError": true})
}

fn arguments<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, String> {
    serde_json::from_value(params.get("arguments").cloned().unwrap_or_else(|| json!({})))
        .map_err(|error| format!("工具参数无效：{error}"))
}

async fn call_tool(
    app_data: &Path,
    name: &str,
    params: &Value,
    completion: &mut cloud::CompletionAttempt<'_>,
) -> Value {
    let started = std::time::Instant::now();
    let response = tool_response(app_data, name, params, completion).await;
    let (outcome, reason) = if response["isError"] == true {
        (Outcome::Failure, "tool_failed")
    } else {
        (Outcome::Success, "none")
    };
    let stage = if name == cloud::COMPLETE_EVENT_TOOL {
        "mcp_event_complete"
    } else if cloud::operation(name).is_some() {
        "mcp_cloud_query"
    } else {
        "mcp_chat_query"
    };
    let _ = flow::record(app_data, stage, "mcp", &flow::id(), outcome, reason, Some(flow::elapsed(started)));
    response
}

async fn tool_response(
    app_data: &Path,
    name: &str,
    params: &Value,
    completion: &mut cloud::CompletionAttempt<'_>,
) -> Value {
    let response = if name == cloud::COMPLETE_EVENT_TOOL {
        match arguments::<cloud::CompleteEventArgs>(params) {
            Ok(args) => cloud::complete_event(app_data, args, completion).await,
            Err(error) => Err(cloud::Error::from(error).not_submitted()),
        }
    } else if let Some(operation) = cloud::operation(name) {
        let args = match arguments::<cloud::Args>(params) {
            Ok(args) => args,
            Err(error) => return tool_error(error),
        };
        cloud::read(app_data, operation, args).await
    } else {
        let data = app_data.to_path_buf();
        let name = name.to_owned();
        let params = params.clone();
        return tokio::task::spawn_blocking(move || call_chat_tool(&data, &name, &params))
            .await
            .unwrap_or_else(|_| tool_error("内部读取任务失败。"));
    };
    match response {
        Ok(value) => result(value),
        Err(error) => {
            let mut value = result(error.json());
            value["isError"] = json!(true);
            value
        }
    }
}

fn call_chat_tool(app_data: &Path, name: &str, params: &Value) -> Value {
    let output = match name {
        "aimychats_list_accounts" => accounts_json(app_data),
        "aimychats_get_policy" | "wechat_get_policy" => arguments::<AccountArgs>(params).and_then(|args| policy_json(app_data, args)),
        "aimychats_list_sessions" | "wechat_list_sessions" => arguments::<AccountArgs>(params).and_then(|args| sessions_json(app_data, args)),
        "aimychats_get_messages" | "wechat_get_messages" => arguments::<MessagesArgs>(params).and_then(|args| messages_json(app_data, args)),
        "aimychats_search_messages" | "wechat_search_messages" => arguments::<SearchArgs>(params).and_then(|args| search_json(app_data, args)),
        "aimychats_digest" | "wechat_digest" => arguments::<DigestArgs>(params).and_then(|args| digest_json(app_data, args)),
        _ => Err(format!("未知工具：{name}")),
    };
    match output {
        Ok(value) => result(value),
        Err(error) => tool_error(error),
    }
}

fn rpc_response(request: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": request.get("id").cloned().unwrap_or(Value::Null), "result": result})
}

fn rpc_error(request: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": request.get("id").cloned().unwrap_or(Value::Null), "error": {"code": code, "message": message}})
}

async fn handle_rpc(
    app_data: &Path,
    request: Value,
    completion: &mut cloud::CompletionAttempt<'_>,
) -> Option<Value> {
    let method = request.get("method")?.as_str()?;
    let has_id = request.get("id").is_some();
    if method == "notifications/initialized" || method == "notifications/cancelled" {
        return None;
    }
    let response = match method {
        "initialize" => rpc_response(
            &request,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "wechat-devify-bridge", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "聊天与云端查询只读。唯一的写入工具 aimychats_complete_event 只在用户明确要求时，将当前桌面登录空间内已确认的单条事件标记为完成；不删除或触发生成。"
            }),
        ),
        "ping" => rpc_response(&request, json!({})),
        "tools/list" => rpc_response(&request, tools()),
        "tools/call" => {
            let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(rpc_error(&request, -32602, "tools/call 缺少 name。"));
            };
            if name == cloud::COMPLETE_EVENT_TOOL && request.get("id").is_none_or(Value::is_null) {
                return None; // The mutation must have a response, not a notification.
            }
            rpc_response(&request, call_tool(app_data, name, &params, completion).await)
        }
        "shutdown" => rpc_response(&request, Value::Null),
        _ => rpc_error(&request, -32601, "方法不存在。"),
    };
    has_id.then_some(response)
}

async fn sse(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !authorized(&headers, &state.token) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    let session_id = state.next_session.fetch_add(1, Ordering::Relaxed).to_string();
    let (sender, receiver) = broadcast::channel(32);
    if let Ok(mut sessions) = state.sessions.lock() {
        sessions.insert(session_id.clone(), sender);
    } else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "无法注册 SSE 会话。").into_response();
    }
    let endpoint = format!("/messages?sessionId={session_id}");
    let registration = SessionRegistration {
        id: session_id,
        sessions: state.sessions,
    };
    let initial = tokio_stream::once(Ok::<Event, Infallible>(
        Event::default().event("endpoint").data(endpoint),
    ));
    let messages = BroadcastStream::new(receiver)
        .filter_map(|message| message.ok())
        .map(move |message| {
            let _registration = &registration; // Keep the registration until the response stream drops.
            Ok::<Event, Infallible>(Event::default().event("message").data(message))
        });
    Sse::new(initial.chain(messages))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("keep-alive"))
        .into_response()
}

async fn messages(
    State(state): State<AppState>,
    Query(query): Query<SessionQuery>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    if !authorized(&headers, &state.token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "Unauthorized"}))).into_response();
    }
    let Some(session_id) = query.session_id else {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": "缺少 sessionId。"}))).into_response();
    };
    let is_completion =
        request["method"] == "tools/call" && request["params"]["name"] == cloud::COMPLETE_EVENT_TOOL;
    let sender = state.sessions.lock().ok().and_then(|sessions| sessions.get(&session_id).cloned());
    let Some(sender) = sender else {
        if is_completion {
            return cloud_response(Err(cloud::CompletionAttempt::default().disconnected()));
        }
        return (StatusCode::NOT_FOUND, Json(json!({"error": "SSE 会话不存在或已过期。"}))).into_response();
    };
    let mut completion = cloud::CompletionAttempt::for_session(&sender);
    if is_completion && sender.receiver_count() == 0 {
        return cloud_response(Err(completion.disconnected()));
    }
    let app_data = state.app_data.clone();
    let response = handle_rpc(&app_data, request, &mut completion).await
        .map(|value| serde_json::to_string(&value).unwrap_or_else(|_| "{}".into()));
    if let Some(response) = response {
        if sender.send(response).is_err() {
            if is_completion {
                return cloud_response(Err(completion.disconnected()));
            }
            return (StatusCode::GONE, Json(json!({"error": "SSE 客户端已断开。"}))).into_response();
        }
    }
    StatusCode::ACCEPTED.into_response()
}

async fn health(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.token) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "Unauthorized"}))).into_response();
    }
    Json(json!({"ok": true, "service": "wechat-devify-bridge", "protocol": "mcp-sse"})).into_response()
}

/* ── local REST adapter ─────────────────────────────────────────────────────── */
//
// Same read and completion handlers as MCP, exposed as plain HTTP for the CLI.
// Loopback by default; the same whitelist/token checks apply.

fn api_ok(result: Result<Value, String>) -> Response {
    match result {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({"error": error}))).into_response(),
    }
}

fn api_unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"error": "Unauthorized"}))).into_response()
}

async fn api_task<F>(f: F) -> Response
where
    F: FnOnce() -> Result<Value, String> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => api_ok(result),
        Err(_) => api_ok(Err("内部任务失败。".into())),
    }
}

async fn api_policy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(args): Query<AccountArgs>,
) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    let app_data = state.app_data.clone();
    api_task(move || policy_json(&app_data, args)).await
}

async fn api_accounts(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.token) { return api_unauthorized(); }
    let app_data = state.app_data.clone();
    api_task(move || accounts_json(&app_data)).await
}

async fn api_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(args): Query<AccountArgs>,
) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    let app_data = state.app_data.clone();
    api_task(move || sessions_json(&app_data, args)).await
}

async fn api_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(args): Query<MessagesArgs>,
) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    let app_data = state.app_data.clone();
    api_task(move || messages_json(&app_data, args)).await
}

async fn api_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(args): Query<SearchArgs>,
) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    let app_data = state.app_data.clone();
    api_task(move || search_json(&app_data, args)).await
}

async fn api_digest(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(args): Json<DigestArgs>,
) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    let app_data = state.app_data.clone();
    api_task(move || digest_json(&app_data, args)).await
}

async fn api_cloud(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(operation): AxumPath<String>,
    Query(args): Query<cloud::Args>,
) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    cloud_response(cloud::read(&state.app_data, &operation, args).await)
}

async fn api_cloud_complete_event(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(args): Json<cloud::CompleteEventArgs>,
) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    let mut completion = cloud::CompletionAttempt::default();
    cloud_response(cloud::complete_event(&state.app_data, args, &mut completion).await)
}

fn cloud_response(response: Result<Value, cloud::Error>) -> Response {
    match response {
        Ok(value) => ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response(),
        Err(error) => (
            StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_GATEWAY),
            [(header::CACHE_CONTROL, "no-store")],
            Json(error.json()),
        )
            .into_response(),
    }
}

/* ── agent access kit ───────────────────────────────────────────────────────── */
//
// The Agent 集成 → 工具接入 prompt downloads the CLI and the SKILL.md documents from
// these routes. They never expose chat data; the token rule is the same as `/api/*`.

#[derive(Deserialize, Default)]
struct InstallArgs {
    bin: Option<String>,
    skills: Option<String>,
}

fn agent_unavailable(message: &str) -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": message }))).into_response()
}

fn agent_forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "「工具接入」仅对内部账号开放，请联系管理员。" })),
    )
        .into_response()
}

/// The access kit is reserved for accounts on the internal plan, so the loopback routes
/// enforce the same rule as the Tauri commands instead of relying on the UI hiding them.
///
/// The entitlement snapshot belongs to the configured service, not to this loopback server,
/// so the check reads the service address from the settings file — the same value the
/// `agent_access_status` command uses. Comparing against `state.base_url` would compare
/// `127.0.0.1:18765` with the service URL and always answer "no".
fn internal_agent_allowed(state: &AppState) -> bool {
    let Ok(settings) = crate::settings::load(&state.app_data) else {
        return false;
    };
    let Ok(base_url) = settings.devify.resolved_base_url() else {
        return false;
    };
    entitlements::agent_access(&state.app_data, &base_url)
}

async fn agent_manifest(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    if !internal_agent_allowed(&state) {
        return agent_forbidden();
    }
    let cli = access::resolve_cli(&state.app_data);
    let skills: Vec<Value> = access::SKILLS
        .iter()
        .map(|skill| {
            json!({
                "name": skill.name,
                "description": access::skill_description(skill.content),
                "url": format!("/agent/skills/{}", skill.name),
                "path": format!("{}/SKILL.md", skill.name),
            })
        })
        .collect();
    let size = cli.as_ref().and_then(|path| std::fs::metadata(path).ok()).map(|meta| meta.len());
    Json(json!({
        "service": "wechat-devify-bridge",
        "version": env!("CARGO_PKG_VERSION"),
        "base_url": state.base_url,
        "cli": {
            "name": access::LEGACY_CLI_NAME,
            "available": cli.is_some(),
            "url": access::LEGACY_CLI_DOWNLOAD,
            "size": size,
        },
        "canonical_cli": {
            "name": access::CLI_NAME,
            "available": cli.is_some(),
            "url": access::CLI_DOWNLOAD,
            "size": size,
        },
        "skills": skills,
        "install": {
            "url": "/agent/install.sh",
            "query": "?bin=<dir>&skills=<dir>",
        }
    }))
    .into_response()
}

async fn agent_cli(State(state): State<AppState>, headers: HeaderMap, uri: axum::http::Uri) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    if !internal_agent_allowed(&state) {
        return agent_forbidden();
    }
    let name = if uri.path() == access::LEGACY_CLI_DOWNLOAD {
        access::LEGACY_CLI_NAME
    } else {
        access::CLI_NAME
    };
    let Some(path) = access::resolve_cli(&state.app_data) else {
        return agent_unavailable("没有可下载的 aimychats-cli。请在 AIMyChats 源码目录构建后重启应用。");
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
                (header::CACHE_CONTROL, "no-store".to_string()),
            ],
            bytes,
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("读取 aimychats-cli 失败：{error}") })),
        )
            .into_response(),
    }
}

async fn agent_skills(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    if !internal_agent_allowed(&state) {
        return agent_forbidden();
    }
    let skills: Vec<Value> = access::SKILLS
        .iter()
        .map(|skill| {
            json!({
                "name": skill.name,
                "description": access::skill_description(skill.content),
                "url": format!("/agent/skills/{}", skill.name),
            })
        })
        .collect();
    Json(json!({ "skills": skills })).into_response()
}

async fn agent_skill(
    AxumPath(name): AxumPath<String>,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    if !internal_agent_allowed(&state) {
        return agent_forbidden();
    }
    let Some(skill) = access::skill_by_name(&name) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "未知的 Skill。" }))).into_response();
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/markdown; charset=utf-8".to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        if skill.legacy_names.contains(&name.as_str()) {
            skill.content.replacen(&format!("name: {}", skill.name), &format!("name: {}", name), 1)
                .replace(access::CLI_NAME, access::LEGACY_CLI_NAME)
        } else {
            skill.content.to_string()
        },
    )
        .into_response()
}

async fn agent_install_script(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(args): Query<InstallArgs>,
) -> Response {
    if !authorized(&headers, &state.token) {
        return api_unauthorized();
    }
    if !internal_agent_allowed(&state) {
        return agent_forbidden();
    }
    if crate::build_flavor::DEVELOPMENT {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"开发版请在智能体集成页面安装 Skills。"}))).into_response();
    }
    let Some(bin_dir) = access::expand_path(args.bin.as_deref().unwrap_or("~/.local/bin")) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "bin 必须是绝对路径或以 ~/ 开头。" })),
        )
            .into_response();
    };
    let Some(skills_dir) = access::expand_path(args.skills.as_deref().unwrap_or("~/.agents/skills")) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "skills 必须是绝对路径或以 ~/ 开头。" })),
        )
            .into_response();
    };
    let script = match access::build_install_script(
        &bin_dir,
        &skills_dir,
        &state.base_url,
        &token_path(&state.app_data),
    ) {
        Ok(script) => script,
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": error})),
            )
                .into_response();
        }
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8".to_string()),
            (header::CONTENT_DISPOSITION, "inline; filename=\"install.sh\"".to_string()),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        script,
    )
        .into_response()
}

pub fn requires_token_for_ui(bind: &str) -> bool {
    let host = bind.rsplit_once(':').map(|(host, _)| host).unwrap_or(bind);
    !matches!(host.trim_matches(['[', ']']), "127.0.0.1" | "localhost" | "::1")
}

pub async fn start(
    app_data: PathBuf,
    bind: String,
    token: Option<String>,
    ready: Option<oneshot::Sender<Result<(), String>>>,
    shutdown: Option<oneshot::Receiver<()>>,
) -> Result<(), String> {
    if requires_token_for_ui(&bind) && token.is_none() {
        let error = "非本机绑定必须设置 WECHAT_AGENT_TOKEN。".to_string();
        if let Some(ready) = ready {
            let _ = ready.send(Err(error.clone()));
        }
        return Err(error);
    }
    // Loopback is not authentication: every local account can reach 127.0.0.1. Fall back
    // to the per-install token so no code path can start an unauthenticated listener.
    let token = match token {
        Some(token) => Some(token),
        None => match load_or_create_token(&app_data) {
            Ok(token) => Some(token),
            Err(error) => {
                if let Some(ready) = ready {
                    let _ = ready.send(Err(error.clone()));
                }
                return Err(error);
            }
        },
    };
    let diagnostic_root = app_data.clone();
    let listener_id = flow::id();
    let state = AppState {
        app_data,
        token,
        base_url: access::client_base(&bind),
        next_session: Arc::new(AtomicU64::new(1)),
        sessions: Arc::new(Mutex::new(HashMap::new())),
    };
    let app = Router::new()
        .route("/sse", get(sse))
        .route("/messages", post(messages))
        .route("/health", get(health))
        .route("/api/policy", get(api_policy))
        .route("/api/accounts", get(api_accounts))
        .route("/api/sessions", get(api_sessions))
        .route("/api/messages", get(api_messages))
        .route("/api/search", get(api_search))
        .route("/api/digest", post(api_digest))
        .route("/api/cloud/:operation", get(api_cloud))
        .route("/api/cloud/event-complete", post(api_cloud_complete_event))
        .route("/agent/manifest", get(agent_manifest))
        .route(access::CLI_DOWNLOAD, get(agent_cli))
        .route(access::LEGACY_CLI_DOWNLOAD, get(agent_cli))
        .route("/agent/skills", get(agent_skills))
        .route("/agent/skills/:name", get(agent_skill))
        .route("/agent/install.sh", get(agent_install_script))
        .route_layer(axum::middleware::from_fn_with_state(diagnostic_root.clone(), diagnostics::observe))
        .with_state(state);
    let listener = match TcpListener::bind(&bind).await {
        Ok(listener) => listener,
        Err(error) => {
            let _ = flow::record(&diagnostic_root, "agent_listener", "desktop", &listener_id, Outcome::Failure, "bind_failed", None);
            let error = format!("本机 Agent 服务监听失败：{error}");
            if let Some(ready) = ready {
                let _ = ready.send(Err(error.clone()));
            }
            return Err(error);
        }
    };
    if let Some(ready) = ready {
        let _ = ready.send(Ok(()));
    }
    let _ = flow::record(&diagnostic_root, "agent_listener", "desktop", &listener_id, Outcome::Success, "listening", None);
    eprintln!("AIMyChats Agent service listening on http://{bind}");
    let served = match shutdown {
        Some(stop) => {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stop.await;
                })
                .await
        }
        None => axum::serve(listener, app).await,
    };
    served.map_err(|error| format!("本机 Agent 服务退出：{error}"))
}

pub async fn run_from_env() -> Result<(), String> {
    let app_data = app_data_dir().map_err(|error| error.to_string())?;
    let bind = configured_bind();
    start(app_data, bind, configured_token(), None, None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::AppSettings;

    #[test]
    fn cloud_tools_are_discoverable_with_the_existing_chat_tools() {
        let list = tools();
        let names: Vec<_> = list["tools"].as_array().unwrap().iter()
            .map(|tool| tool["name"].as_str().unwrap()).collect();
        for name in ["aimychats_get_cloud_context", "aimychats_list_todos", "aimychats_get_todo",
            "aimychats_list_reports", "aimychats_get_report", "aimychats_list_topics",
            "aimychats_get_topic", "aimychats_list_topic_reports", "aimychats_get_messages"] {
            assert!(names.contains(&name), "missing tool {name}");
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wcd-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn state(app_data: PathBuf) -> AppState {
        AppState {
            app_data,
            token: None,
            base_url: client_base_for_test(),
            next_session: Arc::new(AtomicU64::new(1)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn client_base_for_test() -> String {
        access::client_base(DEFAULT_BIND)
    }

    fn service_dir(name: &str) -> PathBuf {
        let dir = temp_dir(name);
        let mut settings = AppSettings::default();
        settings.devify.base_url = "http://127.0.0.1:8010".into();
        settings::save(&dir, &settings).unwrap();
        dir
    }

    fn internal_snapshot(base_url: &str) -> entitlements::Snapshot {
        entitlements::Snapshot {
            internal: true,
            base_url: base_url.into(),
            fetched_at: chrono::Utc::now().timestamp(),
            source: "server".into(),
            ..entitlements::Snapshot::default()
        }
    }

    /// The snapshot is keyed by the service the account is signed into, so the loopback
    /// check must compare against that address instead of this server's own bind address.
    #[test]
    fn the_agent_gate_reads_the_service_url() {
        let dir = service_dir("agent-gate-open");
        entitlements::write_snapshot(&dir, &internal_snapshot("http://127.0.0.1:8010"));
        assert_ne!(client_base_for_test(), "http://127.0.0.1:8010");
        assert!(internal_agent_allowed(&state(dir)));
    }

    #[test]
    fn the_agent_gate_stays_closed_without_an_internal_snapshot() {
        let dir = service_dir("agent-gate-closed");
        assert!(!internal_agent_allowed(&state(dir)));
    }

    #[test]
    fn another_service_never_unlocks_the_agent_gate() {
        let dir = service_dir("agent-gate-other-service");
        entitlements::write_snapshot(&dir, &internal_snapshot("https://other.test"));
        assert!(!internal_agent_allowed(&state(dir)));
    }

    fn bridge_snapshot(base_url: &str, features: &[&str]) -> entitlements::Snapshot {
        entitlements::Snapshot {
            enforced: true,
            features: features.iter().map(|item| item.to_string()).collect(),
            base_url: base_url.into(),
            fetched_at: chrono::Utc::now().timestamp(),
            source: "server".into(),
            ..entitlements::Snapshot::default()
        }
    }

    fn sign_in(dir: &Path) {
        crate::desktop_credentials::save(
            dir,
            &crate::desktop_credentials::Credentials {
                base_url: "http://127.0.0.1:8010".into(),
                access: "access".into(),
                refresh: "refresh".into(),
                device_session: None,
                session_device_id: None,
            },
        )
        .unwrap();
    }

    /// The port may only open for a signed-in account whose plan carries a bridge capability.
    #[test]
    fn the_listener_waits_for_a_login_and_a_bridge_capability() {
        let dir = service_dir("listen-gate");
        assert!(!bridge_listen_allowed(&dir), "no credentials");

        sign_in(&dir);
        assert!(!bridge_listen_allowed(&dir), "no snapshot");

        entitlements::write_snapshot(&dir, &bridge_snapshot("http://127.0.0.1:8010", &[]));
        assert!(!bridge_listen_allowed(&dir), "plan without a bridge capability");

        entitlements::write_snapshot(&dir, &bridge_snapshot("http://127.0.0.1:8010", &["bridge.mcp"]));
        assert!(bridge_listen_allowed(&dir));

        let mut settings = settings::load(&dir).unwrap();
        settings.connectors.wechat_enabled = false;
        settings.connectors.whatsapp_enabled = false;
        settings::save(&dir, &settings).unwrap();
        assert!(!bridge_listen_allowed(&dir), "connector off");
    }

    /// The access kit alone is enough to open the listener, but only for internal accounts.
    #[test]
    fn the_listener_opens_for_the_internal_access_kit() {
        let dir = service_dir("listen-internal");
        sign_in(&dir);
        let mut snapshot = bridge_snapshot("http://127.0.0.1:8010", &["bridge.agent_cli"]);
        entitlements::write_snapshot(&dir, &snapshot);
        assert!(!bridge_listen_allowed(&dir), "bridge.agent_cli without internal");

        snapshot.internal = true;
        entitlements::write_snapshot(&dir, &snapshot);
        assert!(bridge_listen_allowed(&dir));
        assert!(internal_agent_allowed(&state(dir)));
    }

    #[cfg(unix)]
    #[test]
    fn cli_download_names_share_auth_and_bytes_and_keep_legacy_manifest() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let mut settings = AppSettings::default();
        settings.devify.base_url = "http://127.0.0.1:8010".into();
        settings::save(dir, &settings).unwrap();
        let bin = dir.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let fixture = bin.join(access::CLI_NAME);
        std::fs::write(&fixture, b"synthetic CLI").unwrap();
        std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut app = state(dir.to_path_buf());
        app.token = Some("fixture-token".into());
        let mut auth = HeaderMap::new();
        auth.insert(header::AUTHORIZATION, "Bearer fixture-token".parse().unwrap());

        tauri::async_runtime::block_on(async {
            let names = [(access::CLI_DOWNLOAD, access::CLI_NAME),
                (access::LEGACY_CLI_DOWNLOAD, access::LEGACY_CLI_NAME)];
            for (path, _) in names {
                assert_eq!(agent_cli(State(app.clone()), HeaderMap::new(), path.parse().unwrap()).await.status(), StatusCode::UNAUTHORIZED);
                assert_eq!(agent_cli(State(app.clone()), auth.clone(), path.parse().unwrap()).await.status(), StatusCode::FORBIDDEN);
            }
            entitlements::write_snapshot(dir, &internal_snapshot(&settings.devify.base_url));
            for (path, name) in names {
                let response = agent_cli(State(app.clone()), auth.clone(), path.parse().unwrap()).await;
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.headers()[header::CONTENT_DISPOSITION].to_str().unwrap(), format!("attachment; filename=\"{name}\""));
                assert_eq!(axum::body::to_bytes(response.into_body(), 1024).await.unwrap().as_ref(), b"synthetic CLI");
            }
            let response = agent_manifest(State(app), auth).await;
            let bytes = axum::body::to_bytes(response.into_body(), 32 * 1024).await.unwrap();
            let manifest: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(manifest["cli"]["name"], "wxq");
            assert_eq!(manifest["cli"]["url"], "/agent/wxq");
            assert_eq!(manifest["canonical_cli"]["name"], "aimychats-cli");
            assert_eq!(manifest["canonical_cli"]["url"], "/agent/aimychats-cli");
        });
    }

    #[test]
    fn the_install_token_is_stable_and_private() {
        let dir = temp_dir("token");
        let first = load_or_create_token(&dir).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(load_or_create_token(&dir).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(token_path(&dir)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    /// Signing out must release the port: the shutdown channel has to end `axum::serve`.
    #[test]
    fn shutdown_stops_the_listener() {
        let dir = service_dir("listen-shutdown");
        tauri::async_runtime::block_on(async move {
            let (ready_tx, ready_rx) = oneshot::channel();
            let (stop_tx, stop_rx) = oneshot::channel();
            let handle = tokio::spawn(async move {
                start(dir, "127.0.0.1:0".into(), Some("token".into()), Some(ready_tx), Some(stop_rx)).await
            });
            assert_eq!(ready_rx.await.unwrap(), Ok(()));
            stop_tx.send(()).unwrap();
            let stopped = tokio::time::timeout(Duration::from_secs(5), handle).await;
            assert!(stopped.is_ok(), "listener did not stop after shutdown");
        });
    }
}
