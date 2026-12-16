//! Fixed cloud reads and one event-completion action. Server credentials stay in the desktop.
use crate::{
    devify_http::{RequestTrace, RetryPolicy},
    entitlements, http_client,
    summary_config::Scope,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::broadcast;

pub(super) const COMPLETE_EVENT_TOOL: &str = "aimychats_complete_event";
static EVENT_COMPLETION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug)]
pub(super) struct Error {
    pub status: u16,
    pub message: String,
    code: Option<&'static str>,
}
impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::new(400, message)
    }
}
impl From<&str> for Error {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}
impl Error {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
        }
    }

    fn coded(mut self, code: &'static str) -> Self {
        self.code = Some(code);
        self
    }

    pub(super) fn not_submitted(mut self) -> Self {
        self.message = format!("本次未提交事件修改。{}", self.message);
        if self.code.is_none() {
            self.code = Some("completion_not_submitted");
        }
        self
    }

    pub fn json(&self) -> Value {
        let mut value = json!({"error":self.message,"status":self.status});
        if let Some(code) = self.code {
            value["code"] = json!(code);
        }
        value
    }
}
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    pub space_id: Option<String>,
    pub id: Option<i64>,
    pub page: Option<u32>,
    pub page_size: Option<u32>,
    pub viewer_relevance: Option<String>,
    pub status: Option<String>,
    pub q: Option<String>,
    pub completion_ref: Option<String>,
}
impl Args {
    fn path(&self, operation: &str, space: &str) -> Result<String, Error> {
        if self.page == Some(0) || self.page_size.is_some_and(|s| !(1..=100).contains(&s)) {
            return Err("page 必须大于 0；page_size 范围为 1–100。".into());
        }
        let list = matches!(operation, "todos" | "reports" | "topics");
        let detail = matches!(operation, "todo" | "report" | "topic" | "topic-reports");
        if !list && !detail {
            return Err("不支持的云端只读操作。".into());
        }
        if (list && self.id.is_some()) || (detail && self.id.is_none_or(|id| id <= 0)) {
            return Err("详情需要正整数 id；列表不接受 id。".into());
        }
        if detail && (self.page.is_some() || self.page_size.is_some()) {
            return Err("该详情入口不支持分页；主题报告最多返回最近 50 份。".into());
        }
        if operation != "todos" && (self.viewer_relevance.is_some() || self.q.is_some()) {
            return Err("个人分类和关键词仅支持待办列表。".into());
        }
        if operation != "todo" && self.completion_ref.is_some() {
            return Err("completion_ref 仅用于核验原事件的待办详情。".into());
        }
        if self.status.is_some() && !matches!(operation, "todos" | "reports") {
            return Err("该入口不支持状态筛选。".into());
        }
        if self
            .viewer_relevance
            .as_deref()
            .is_some_and(|v| !matches!(v, "my_todo" | "related" | "other"))
        {
            return Err("个人分类无效。".into());
        }
        if let Some(status) = self.status.as_deref() {
            let valid = if operation == "todos" {
                matches!(status, "unfinished" | "done")
            } else {
                matches!(status, "queued" | "ready" | "partial" | "failed")
            };
            if !valid {
                return Err("状态筛选无效；全部状态请省略 status。".into());
            }
        }
        if self.q.as_ref().is_some_and(|q| q.chars().count() > 200) {
            return Err("搜索内容最多 200 个字符。".into());
        }
        if detail {
            let resource = match operation {
                "todo" => "events",
                "report" => "reports",
                _ => "topics",
            };
            let suffix = if operation == "topic-reports" {
                "/reports"
            } else {
                ""
            };
            return Ok(format!("/api/v1/{resource}/{}{suffix}", self.id.unwrap()));
        }
        let resource = match operation {
            "todos" => "events",
            _ => operation,
        };
        let path = format!("/api/v1/spaces/{space}/{resource}");
        // Topics currently return an unpaginated array. Page it locally, never invent server filters.
        if operation == "topics" {
            return Ok(path);
        }
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("page", &self.page.unwrap_or(1).to_string())
            .append_pair("page_size", &self.page_size.unwrap_or(25).to_string());
        if let Some(v) = self.viewer_relevance.as_deref() {
            query.append_pair("viewer_relevance", v);
        }
        if let Some(v) = self.status.as_deref() {
            query.append_pair("status", v);
        }
        if let Some(v) = self.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            query.append_pair("q", v);
        }
        if operation == "todos" {
            query.append_pair("include_relevance_counts", "true");
        }
        Ok(format!("{path}?{}", query.finish()))
    }
}

fn scope(data: &Path) -> Result<Scope, Error> {
    let scope = crate::summary_config::scope(data)
        .map_err(|_| Error::new(401, "请先登录并选择空间，确认账号权限已初始化。"))?;
    if !entitlements::grants(data, &scope.server, crate::capabilities::BRIDGE_MCP)
        && !entitlements::agent_access(data, &scope.server)
    {
        return Err(Error::new(403, "当前账户未开通本机智能体读取能力。"));
    }
    Ok(scope)
}
fn ensure_current(
    data: &Path,
    expected: &Scope,
    token: &str,
    generation: u64,
) -> Result<(), Error> {
    if scope(data).is_ok_and(|s| s == *expected)
        && crate::request_generation(data, &expected.server, token).ok() == Some(generation)
    {
        Ok(())
    } else {
        Err("登录账号、服务、权限或空间已改变，已丢弃旧结果。".into())
    }
}
async fn authenticate(data: &Path, scope: &Scope) -> Result<(String, u64), Error> {
    let token = crate::devify_access_token_async(data, &scope.server)
        .await
        .map_err(|_| Error::new(401, "登录已失效，请在客户端重新登录。"))?;
    let generation = crate::request_generation(data, &scope.server, &token)?;
    ensure_current(data, scope, &token, generation)?;
    Ok((token, generation))
}

async fn get(
    data: &Path,
    scope: &Scope,
    path: &str,
    token: &str,
    generation: u64,
) -> Result<Value, Error> {
    let response = http_client::strict()
        .get(format!("{}{path}", scope.server))
        .bearer_auth(token)
        .send_traced_retrying(data, crate::diagnostics::Module::App, RetryPolicy::READ)
        .await
        .map_err(|_| Error::new(502, "无法读取云端结果，请检查客户端连接设置后重试。"))?;
    let result = response_json(response).await;
    ensure_current(data, scope, token, generation)?;
    result
}

async fn response_json(mut response: reqwest::Response) -> Result<Value, Error> {
    let status = response.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| Error::from("读取云端响应失败。"))?
    {
        if bytes.len().saturating_add(chunk.len()) > 2 * 1024 * 1024 {
            return Err("云端响应超过 2 MiB，请缩小查询范围。".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    if !(200..300).contains(&status) {
        return Err(Error::new(status, match status {
            401 => "云端登录已失效，请在客户端重新登录。",
            403 => "无权读取该云端资源。",
            404 => "资源不存在、无权访问或当前服务尚不支持此读取入口。",
            _ => "云端读取失败，请稍后重试。",
        }));
    }
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| Error::from("云端响应不是有效 JSON。"))?;
    Ok(value.get("data").cloned().unwrap_or(value))
}
fn check_space(item: &Value, space: &str) -> Result<(), Error> {
    if item["space_id"].as_str() != Some(space) {
        return Err(Error::new(403, "无法确认资源属于当前空间。"));
    }
    Ok(())
}

fn check_detail(item: &Value, space: &str, id: i64) -> Result<(), Error> {
    check_space(item, space)?;
    if item["id"].as_i64() != Some(id) {
        return Err("云端详情标识不匹配。".into());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CompleteEventArgs {
    space_id: String,
    id: i64,
    completion_ref: String,
}

#[derive(Default)]
pub(super) struct CompletionAttempt<'a> {
    session: Option<&'a broadcast::Sender<String>>,
    patch_started: bool,
}

impl<'a> CompletionAttempt<'a> {
    pub(super) fn for_session(sender: &'a broadcast::Sender<String>) -> Self {
        Self {
            session: Some(sender),
            ..Self::default()
        }
    }

    pub(super) fn disconnected(&self) -> Error {
        if self.patch_started {
            completion_unconfirmed(410)
        } else {
            Error::new(410, "MCP 的 SSE 会话已断开或失效。").not_submitted()
        }
    }
}

fn can_complete_event(data: &Path, scope: &Scope) -> bool {
    // Do not extend the old service's read-only fallback to Agent writes.
    // Event editing itself uses the desktop login and is authorized by Devify per event.
    super::bridge_listen_allowed(data)
        && entitlements::effective(data, &scope.server).is_some_and(|snapshot| snapshot.source == "server")
        && entitlements::require(data, &scope.server, "cloud.events").is_ok()
}

fn completion_hash(value: &str) -> String {
    static INSTANCE: OnceLock<String> = OnceLock::new();
    let instance = INSTANCE.get_or_init(|| crate::devify_http::new_request_id().into());
    hex::encode(Sha256::digest(format!("{instance}\0{value}")))
}

fn completion_scope_ref(scope: &Scope, generation: u64, id: i64) -> String {
    completion_hash(&format!(
        "scope\0{generation}\0{}\0{}\0{}\0{id}",
        scope.server, scope.account_id, scope.space_id
    ))
}

fn event_identity_ref(scope_ref: &str, event: &Value) -> Option<String> {
    let uuid = event["uuid"].as_str().filter(|value| {
        value.len() == 36
            && value.bytes().enumerate().all(|(i, byte)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
    })?;
    Some(completion_hash(&format!("identity\0{scope_ref}\0{}", uuid.to_ascii_lowercase())))
}

fn event_version_ref(identity: &str, event: &Value) -> Option<String> {
    let updated_at = chrono::DateTime::parse_from_rfc3339(event["updated_at"].as_str()?).ok()?;
    let status = event.get("status")?;
    if !status.is_null() && !matches!(status.as_str(), Some("open" | "in_progress" | "done")) {
        return None;
    }
    // Include the displayed content and progress links, even if the timestamp did not advance.
    let fields = json!([
        identity,
        updated_at.to_utc().to_rfc3339(),
        event["title"].as_str()?,
        event["content"].as_str()?,
        status,
        event["last_activity_at"],
        event["note_ids"]
    ]);
    Some(completion_hash(&format!("version\0{fields}")))
}

fn split_completion_ref(reference: &str) -> Result<(&str, &str, &str), Error> {
    if let Some((scope, rest)) = reference.split_once('.') {
        if let Some((identity, version)) = rest.split_once('.') {
            if [scope, identity, version]
                .iter()
                .all(|part| part.len() == 64 && part.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                return Ok((scope, identity, version));
            }
        }
    }
    Err("需要使用该事件详情返回的有效 completion_ref。".into())
}

fn check_event_identity(event: &Value, scope_ref: &str, expected: &str) -> Result<(), Error> {
    let identity = event_identity_ref(scope_ref, event).ok_or_else(event_version_unavailable)?;
    if identity != expected {
        return Err(Error::new(409, "事件身份已改变，不能使用原事件的确认引用。")
            .coded("event_identity_changed"));
    }
    Ok(())
}

fn event_version_unavailable() -> Error {
    Error::new(409, "事件标识、更新时间或内容字段缺失或无效，无法可靠确认版本。")
        .coded("event_version_unavailable")
}

fn completion_scope_changed() -> Error {
    Error::new(409, "事件确认不再有效，或客户端的账号、服务、空间已改变。")
}

fn completion_unconfirmed(status: u16) -> Error {
    Error::new(status, "结果未确认。请使用原服务、账号、空间和事件 ID，只读查询一次事件状态，不要再次提交关闭请求。")
        .coded("completion_unconfirmed")
}

fn require_completion_permission(data: &Path, scope: &Scope) -> Result<(), Error> {
    if can_complete_event(data, scope) {
        Ok(())
    } else {
        Err(Error::new(403, "当前接入状态不允许请求完成事件。请检查本机智能体接入、事件读取权限和服务版本。"))
    }
}

pub(super) async fn complete_event(
    data: &Path,
    args: CompleteEventArgs,
    attempt: &mut CompletionAttempt<'_>,
) -> Result<Value, Error> {
    // Finish or stop the bridge operation before the CLI's receive deadline (30 s).
    let session = attempt.session;
    let result = tokio::select! {
        biased;
        _ = async {
            match session {
                Some(sender) => sender.closed().await,
                None => std::future::pending().await,
            }
        } => None,
        result = tokio::time::timeout(
            Duration::from_secs(20),
            complete_event_inner(data, args, session, &mut attempt.patch_started),
        ) => Some(result),
    };
    match result {
        None => Err(attempt.disconnected()),
        Some(Err(_)) if attempt.patch_started => Err(completion_unconfirmed(504)),
        Some(Err(_)) => Err(Error::new(504, "准备事件完成请求超时。").not_submitted()),
        Some(Ok(Err(error))) if !attempt.patch_started => Err(error.not_submitted()),
        Some(Ok(result)) => result,
    }
}

async fn complete_event_inner(
    data: &Path,
    args: CompleteEventArgs,
    session: Option<&broadcast::Sender<String>>,
    patch_started: &mut bool,
) -> Result<Value, Error> {
    if args.id <= 0 {
        return Err("事件 ID 必须为正整数。".into());
    }
    let (scope_ref, identity_ref, version_ref) = split_completion_ref(&args.completion_ref)?;
    let _single = EVENT_COMPLETION.try_lock()
        .map_err(|_| Error::new(409, "已有事件完成操作在进行，请先读取事件状态。"))?;
    let context = scope(data)?;
    require_completion_permission(data, &context)?;
    let generation = crate::desktop_credentials::generation()?;
    if args.space_id != context.space_id
        || scope_ref != completion_scope_ref(&context, generation, args.id)
    {
        return Err(completion_scope_changed());
    }
    let (token, current_generation) = authenticate(data, &context).await?;
    if current_generation != generation {
        return Err(completion_scope_changed());
    }
    let path = format!("/api/v1/events/{}", args.id);
    let event = get(data, &context, &path, &token, generation).await.map_err(|error| {
        if error.status >= 500 || error.status == 408 {
            Error::new(error.status, "未能读取事件详情以核对版本。")
        } else {
            error
        }
    })?;
    check_detail(&event, &context.space_id, args.id)?;
    check_event_identity(&event, scope_ref, identity_ref)?;
    let receipt = |outcome, item: Value| {
        json!({
            "source":"remote", "space_id":context.space_id, "outcome":outcome,
            "item":{"id":args.id,"title":item["title"],"status":"done"}
        })
    };
    if event["status"] == "done" {
        return Ok(receipt("already_done", event));
    }
    // The server does not support conditional PATCH; another update can still race this GET.
    if event_version_ref(identity_ref, &event).ok_or_else(event_version_unavailable)? != version_ref {
        return Err(Error::new(409, "事件已有新进展或内容已变更，需要用户重新确认是否关闭。")
            .coded("event_changed"));
    }

    // Hold the existing identity lease only during the write; do not refresh credentials under it.
    let _identity = crate::UPLOAD_IDENTITY_LOCK
        .try_read()
        .map_err(|_| completion_scope_changed())?;
    ensure_current(data, &context, &token, generation).map_err(|_| completion_scope_changed())?;
    require_completion_permission(data, &context)?;
    if session.is_some_and(|sender| sender.receiver_count() == 0) {
        return Err(Error::new(410, "MCP 的 SSE 会话已断开或失效。"));
    }
    *patch_started = true; // Once sending starts, a lost response cannot prove that nothing was written.
    let response = match http_client::strict()
        .request(reqwest::Method::PATCH, format!("{}{path}", context.server))
        .bearer_auth(&token)
        .json(&json!({"status":"done"}))
        .send_traced(data, crate::diagnostics::Module::App)
        .await
    {
        Ok(response) => response,
        Err(error) if error.is_connect() || error.is_builder() => {
            *patch_started = false;
            return Err(Error::new(502, "无法连接云端或构造事件完成请求。"));
        }
        Err(error) => return Err(completion_unconfirmed(if error.is_timeout() { 504 } else { 502 })),
    };
    let status = response.status().as_u16();
    match status {
        200..=299 => {}
        408 => return Err(completion_unconfirmed(504)),
        400..=499 => {
            let message = match status {
                401 => "服务端登录已失效，请在客户端重新登录。",
                403 => "无权编辑该事件。",
                404 => "事件不存在或无权访问。",
                _ => "服务端拒绝将事件标记为完成。",
            };
            return Err(Error::new(status, message).coded("completion_rejected"));
        }
        500..=599 => return Err(completion_unconfirmed(status)),
        _ => return Err(completion_unconfirmed(502)),
    }
    let updated = response_json(response)
        .await
        .map_err(|_| completion_unconfirmed(502))?;
    ensure_current(data, &context, &token, generation).map_err(|_| completion_unconfirmed(409))?;
    if check_detail(&updated, &context.space_id, args.id).is_err()
        || check_event_identity(&updated, scope_ref, identity_ref).is_err()
        || updated["status"] != "done"
    {
        return Err(completion_unconfirmed(502));
    }
    Ok(receipt("completed", updated))
}

fn output(operation: &str, args: &Args, space: &str, mut value: Value) -> Result<Value, Error> {
    if matches!(operation, "todo" | "report" | "topic") {
        check_detail(&value, space, args.id.ok_or("缺少详情标识。")?)?;
        return Ok(json!({"source":"remote","space_id":space,"item":value}));
    }
    if matches!(operation, "topics" | "topic-reports") {
        let rows = value.as_array().ok_or("云端列表格式无效。")?;
        for item in rows {
            check_space(item, space)?;
            if operation == "topic-reports"
                && item["source_info"]["subscription_id"].as_i64() != args.id
            {
                return Err("无法确认报告所属主题。".into());
            }
        }
        if operation == "topic-reports" {
            if rows.len() > 50 {
                return Err("主题报告超出已知接口边界，请确认服务端契约。".into());
            }
            return Ok(
                json!({"source":"remote","space_id":space,"topic_id":args.id,"list":rows,"server_limit":50,
                "history_complete":rows.len()<50,"pagination_supported":false,
                "limitation":"此入口最多返回最近 50 份主题报告；更早历史请逐页浏览 reports 并核对 source_info.subscription_id。"}),
            );
        }
        let size = args.page_size.unwrap_or(25) as usize;
        let page = args.page.unwrap_or(1);
        let start = (page as usize - 1).saturating_mul(size);
        return Ok(
            json!({"source":"remote","space_id":space,"list":rows.iter().skip(start).take(size).collect::<Vec<_>>(),
            "pagination":{"page":page,"page_size":size,"total":rows.len()},
            "next_page":if start.saturating_add(size)<rows.len() {page.checked_add(1)} else {None},
            "pagination_mode":"local_over_server_array"}),
        );
    }
    let rows = value["list"].as_array().ok_or("云端分页列表格式无效。")?;
    if rows.len() > args.page_size.unwrap_or(25) as usize {
        return Err("服务端未遵守单页数量限制。".into());
    }
    for item in rows {
        check_space(item, space)?;
    }
    if operation == "todos" {
        if args.viewer_relevance.is_some()
            && ["my_todo", "related", "other"]
                .iter()
                .any(|key| value["relevance_counts"][*key].as_u64().is_none())
        {
            return Err("服务端未确认个人分类统计，请检查接口契约。".into());
        }
        if args.status.is_some() && value["completion_filter_supported"] != true {
            return Err("当前服务未确认支持完成状态筛选，请更新服务端或省略筛选。".into());
        }
        if args.q.as_ref().is_some_and(|q| !q.trim().is_empty())
            && value["search_supported"] != true
        {
            return Err("当前服务未确认支持待办搜索。".into());
        }
        if args.viewer_relevance.is_some()
            && rows
                .iter()
                .any(|item| item["viewer_relevance"].as_str() != args.viewer_relevance.as_deref())
        {
            return Err("服务端未确认个人分类筛选，请检查接口契约。".into());
        }
    }
    let pagination = value
        .get("pagination")
        .and_then(Value::as_object)
        .ok_or("云端缺少分页信息。")?;
    let page = args.page.unwrap_or(1);
    if pagination.get("page").and_then(Value::as_u64) != Some(page as u64) {
        return Err("服务端分页与请求不一致。".into());
    }
    let next = match pagination.get("next") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(_)) => page.checked_add(1),
        _ => return Err("云端下一页信息无效。".into()),
    };
    // Never follow server-returned URLs; clients request the next numeric page on this fixed resource.
    value["next_page"] = json!(next);
    value["source"] = json!("remote");
    value["space_id"] = json!(space);
    Ok(value)
}

pub(super) async fn read(data: &Path, operation: &str, args: Args) -> Result<Value, Error> {
    let context = scope(data)?;
    if operation == "context" {
        if serde_json::to_value(&args)
            .unwrap()
            .as_object()
            .unwrap()
            .values()
            .any(|v| !v.is_null())
        {
            return Err("context 不接受查询参数。".into());
        }
        let can_complete = can_complete_event(data, &context);
        return Ok(
            json!({"source":"remote","service_url":context.server,"space_id":context.space_id,
            "page_size_max":100,"topic_reports_limit":50,"read_only":!can_complete,"can_complete_event":can_complete,
            "report_filters":["status"],"todo_filters":["viewer_relevance","status","q"],
            "note":"云端查询只读。can_complete_event 仅表示当前桌面入口允许发起单条事件完成请求。最终编辑权限由服务端按登录账号和具体事件校验。"}),
        );
    }
    if args.space_id.as_deref() != Some(context.space_id.as_str()) {
        return Err("请先读取 cloud-context，并传入当前 space_id；空间可能已改变。".into());
    }
    let capability = match operation {
        "todos" | "todo" => "cloud.events",
        "reports" | "report" => "cloud.reports",
        "topics" | "topic" | "topic-reports" => "cloud.topics",
        _ => return Err("不支持的只读操作。".into()),
    };
    entitlements::require(data, &context.server, capability)
        .map_err(|message| Error::new(403, message))?;
    if operation == "topic-reports" {
        entitlements::require(data, &context.server, "cloud.reports")
            .map_err(|message| Error::new(403, message))?;
    }
    let path = args.path(operation, &context.space_id)?;
    let reviewed = if let Some(reference) = args.completion_ref.as_deref() {
        let (scope_ref, identity, _) = split_completion_ref(reference)?;
        let generation = crate::desktop_credentials::generation()?;
        if scope_ref != completion_scope_ref(&context, generation, args.id.ok_or("缺少事件 ID。")?) {
            return Err(completion_scope_changed());
        }
        Some((generation, scope_ref, identity))
    } else {
        None
    };
    let (token, generation) = authenticate(data, &context).await?;
    if reviewed.is_some_and(|(original, _, _)| original != generation) {
        return Err(completion_scope_changed());
    }
    let value = get(data, &context, &path, &token, generation).await?;
    let mut result = output(operation, &args, &context.space_id, value)?;
    if let Some((_, scope_ref, identity)) = reviewed {
        // A successful PATCH advances the version; a readback must match identity, not version.
        check_event_identity(&result["item"], scope_ref, identity)?;
    } else if let Some(id) = args.id.filter(|_| operation == "todo" && can_complete_event(data, &context)) {
        let scope_ref = completion_scope_ref(&context, generation, id);
        let item = &result["item"];
        let reference = event_identity_ref(&scope_ref, item).and_then(|identity| {
            event_version_ref(&identity, item).map(|version| format!("{scope_ref}.{identity}.{version}"))
        });
        if let Some(reference) = reference {
            result["completion_ref"] = json!(reference);
        } else {
            result["completion_error"] = event_version_unavailable().json();
        }
    }
    Ok(result)
}

pub(super) fn operation(name: &str) -> Option<&'static str> {
    match name {
        "aimychats_get_cloud_context" => Some("context"),
        "aimychats_list_todos" => Some("todos"),
        "aimychats_get_todo" => Some("todo"),
        "aimychats_list_reports" => Some("reports"),
        "aimychats_get_report" => Some("report"),
        "aimychats_list_topics" => Some("topics"),
        "aimychats_get_topic" => Some("topic"),
        "aimychats_list_topic_reports" => Some("topic-reports"),
        _ => None,
    }
}
pub(super) fn tools() -> Vec<Value> {
    let mut tools = Vec::new();
    for (name,description,fields) in [
        ("aimychats_get_cloud_context","发现当前桌面空间及是否允许发起完成请求；不表示某条事件可编辑，不返回凭据。",vec![]),
        ("aimychats_list_todos","分页读取已有待办（不是 digest 规则素材），保留个人分类、进度和证据引用。",vec!["space_id","page","page_size","viewer_relevance","status","q"]),
        ("aimychats_get_todo","只读获取待办详情；有完成权限及有效版本时返回 completion_ref。传入原 completion_ref 时只核验原账号、空间、服务和事件身份，不要求版本相同，也不签发新引用。",vec!["space_id","id","completion_ref"]),
        ("aimychats_list_reports","分页读取已有报告，保留标题、周期、状态和 source_info；只支持 status 筛选，不触发生成。",vec!["space_id","page","page_size","status"]),
        ("aimychats_get_report","获取已有报告完整正文和 sections，不触发生成；保留 queued/failed 等状态。",vec!["space_id","id"]),
        ("aimychats_list_topics","读取主题订阅配置；服务端返回数组，本机分页，不是报告正文。",vec!["space_id","page","page_size"]),
        ("aimychats_get_topic","读取一个主题订阅配置，不创建或修改主题。",vec!["space_id","id"]),
        ("aimychats_list_topic_reports","只读获取指定主题最近最多 50 份已有报告，检查主题关联；history_complete=false 时不代表完整历史。",vec!["space_id","id"]),
    ] {
        let mut properties=serde_json::Map::new();
        for field in &fields {
            let schema=match *field {
                "page"|"id"=>json!({"type":"integer","minimum":1}),
                "page_size"=>json!({"type":"integer","minimum":1,"maximum":100,"default":25}),
                "viewer_relevance"=>json!({"type":"string","enum":["my_todo","related","other"]}),
                "status" if name=="aimychats_list_todos"=>json!({"type":"string","enum":["unfinished","done"]}),
                "status"=>json!({"type":"string","enum":["queued","ready","partial","failed"]}),
                "q"=>json!({"type":"string","maxLength":200}),_=>json!({"type":"string"}),
            };properties.insert(field.to_string(),schema);
        }
        let required:Vec<_>=fields.iter().filter(|f|matches!(**f,"space_id"|"id")).collect();
        tools.push(json!({"name":name,"description":format!("{description} 云端远程只读，复用桌面登录。"),"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}));
    }
    tools.push(json!({
        "name": COMPLETE_EVENT_TOOL,
        "description": "写入：仅当用户明确要求时，将当前空间确认的单条事件标记为完成。复用桌面登录，最终编辑权限由服务端校验。使用 aimychats_get_todo 返回的 completion_ref；event_changed 必须请用户重新确认，completion_unconfirmed 只核验同一事件一次，不再关闭。",
        "inputSchema":{
            "type":"object",
            "properties":{
                "space_id":{"type":"string"},
                "id":{"type":"integer","minimum":1},
                "completion_ref":{"type":"string","pattern":"^[0-9a-f]{64}[.][0-9a-f]{64}[.][0-9a-f]{64}$"}
            },
            "required":["space_id","id","completion_ref"],
            "additionalProperties":false
        },
        "annotations":{"readOnlyHint":false,"idempotentHint":false}
    }));
    tools
}

#[cfg(test)]
#[path = "cloud_tests.rs"]
mod tests;
