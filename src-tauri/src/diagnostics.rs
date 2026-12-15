//! Deliberately typed, greppable diagnostics. Every record is one text line:
//!
//! ```text
//! 2026-11-18T10:12:33.123+08:00	ERROR	upload.failure	method=POST url=https://host/api/v1/... status=503 duration_ms=1200 code=HTTP_ERROR request_id=...
//! ```
//!
//! Read only diagnostic files. HTTP traces keep a scrubbed route and omit request bodies.
use crate::{http_client::ProxyUse, network_connection::Mode};
use chrono::{DateTime, Duration, Local, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{LazyLock, Mutex};

pub(crate) mod flow;
pub(crate) mod wechat_backup;

static LOG_LOCK: LazyLock<Mutex<std::collections::HashMap<std::path::PathBuf, chrono::NaiveDate>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

pub(crate) const SNAPSHOT_MAX_BYTES: usize = 400 * 1024;
const SNAPSHOT_MAX_LINES: usize = 1000;
const WECHAT_BACKUP_SNAPSHOT_LINES: usize = 200;
const EVENT_LOG: &str = "events";
const INCIDENT_LOG: &str = "incidents";
const INCIDENT_SNAPSHOT_LINES: usize = 450;
const WECHAT_BACKUP_LOG: &str = "wechat-backup";
const BROWSER_AUTH_LOG: &str = "browser-auth";
const BROWSER_AUTH_SNAPSHOT_LINES: usize = 120;
/// One text line; the server accepts at most 4000 characters per line.
const LINE_MAX: usize = 3800;
/// Captured URL budget.
const URL_MAX: usize = 512;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Module {
    App,
    Api,
    Auth,
    Upload,
    Wechat,
    Feedback,
    Ui,
}

impl Module {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Api => "api",
            Self::Auth => "auth",
            Self::Upload => "upload",
            Self::Wechat => "wechat",
            Self::Feedback => "feedback",
            Self::Ui => "ui",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Start,
    Open,
    Submit,
    Success,
    Failure,
    Exception,
    Panic,
}

impl Operation {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Open => "open",
            Self::Submit => "submit",
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Exception => "exception",
            Self::Panic => "panic",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Code {
    CommandFailed,
    RenderError,
    UnhandledRejection,
    RustPanic,
    HttpError,
    NetworkConnectTimeout,
    NetworkTimeout,
    NetworkConnect,
    NetworkRequest,
}

impl Code {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CommandFailed => "COMMAND_FAILED",
            Self::RenderError => "RENDER_ERROR",
            Self::UnhandledRejection => "UNHANDLED_REJECTION",
            Self::RustPanic => "RUST_PANIC",
            Self::HttpError => "HTTP_ERROR",
            Self::NetworkConnectTimeout => "NETWORK_CONNECT_TIMEOUT",
            Self::NetworkTimeout => "NETWORK_TIMEOUT",
            Self::NetworkConnect => "NETWORK_CONNECT",
            Self::NetworkRequest => "NETWORK_REQUEST",
        }
    }
}

/// What was sent, already safe to persist. Built by [`capture_request`].
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RequestInfo {
    pub method: String,
    pub url: String,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EventInput {
    pub module: Module,
    pub operation: Operation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<Code>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<crate::devify_http::RequestId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_request_id: Option<crate::devify_http::RequestId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestInfo>,
}

/// Legacy on-disk shape (schema version 1), still readable so drafts and log
/// files written before the text format keep working.
#[derive(Clone, Deserialize, Serialize)]
pub struct Event {
    pub at: String,
    #[serde(flatten)]
    pub input: EventInput,
}

#[derive(Deserialize)]
struct LegacyEventRow {
    at: String,
    module: Module,
    operation: Operation,
    #[serde(default)]
    code: Option<Code>,
    #[serde(default)]
    batch_id: Option<u64>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    request_id: Option<crate::devify_http::RequestId>,
    #[serde(default)]
    server_request_id: Option<crate::devify_http::RequestId>,
    #[serde(default)]
    http_status: Option<u16>,
}

impl From<LegacyEventRow> for Event {
    fn from(row: LegacyEventRow) -> Self {
        Self {
            at: row.at,
            input: EventInput {
                module: row.module,
                operation: row.operation,
                code: row.code,
                batch_id: row.batch_id,
                duration_ms: row.duration_ms,
                request_id: row.request_id,
                server_request_id: row.server_request_id,
                http_status: row.http_status,
                request: None,
            },
        }
    }
}

/// Severity of one record. A 4xx is a warning (the request reached the server
/// and was understood); timeouts, connect failures, 5xx and panics are errors.
fn level(event: &EventInput) -> &'static str {
    match event.operation {
        Operation::Start | Operation::Open | Operation::Submit | Operation::Success => "INFO",
        Operation::Failure => match (event.http_status, &event.code) {
            (Some(status), _) if (400..500).contains(&status) => "WARN",
            _ => "ERROR",
        },
        Operation::Exception | Operation::Panic => "ERROR",
    }
}

fn content(event: &EventInput) -> String {
    let mut fields: Vec<String> = Vec::new();
    if let Some(request) = &event.request {
        fields.push(format!("method={}", request.method));
        let url = reqwest::Url::parse(&request.url)
            .map(|url| sanitize_url(&url))
            .unwrap_or_default();
        fields.push(format!("url={url}"));
    }
    if let Some(status) = event.http_status {
        fields.push(format!("status={status}"));
    }
    if let Some(duration) = event.duration_ms {
        fields.push(format!("duration_ms={duration}"));
    }
    if let Some(code) = &event.code {
        fields.push(format!("code={}", code.as_str()));
    }
    if let Some(id) = &event.request_id {
        fields.push(format!("request_id={}", String::from(id.clone())));
    }
    if let Some(id) = &event.server_request_id {
        fields.push(format!("server_request_id={}", String::from(id.clone())));
    }
    if let Some(batch_id) = event.batch_id {
        fields.push(format!("batch_id={batch_id}"));
    }
    let content = if fields.is_empty() {
        "-".to_string()
    } else {
        fields.join(" ")
    };
    one_line(&content)
}

fn one_line(value: &str) -> String {
    truncate(
        &value.replace(['\t', '\n', '\r'], " ").trim().to_string(),
        LINE_MAX,
    )
}

/// Format one record as `time<TAB>level<TAB>module.operation<TAB>content`.
pub fn text_line(at: &str, event: &EventInput) -> String {
    format!(
        "{at}\t{}\t{}.{}\t{}",
        level(event),
        event.module.as_str(),
        event.operation.as_str(),
        content(event)
    )
}

pub fn record(root: &Path, event: EventInput) -> Result<(), String> {
    let stream = if matches!(
        event.operation,
        Operation::Failure | Operation::Panic | Operation::Exception
    ) {
        INCIDENT_LOG
    } else {
        EVENT_LOG
    };
    append(root, stream, |at| text_line(at, &event))
}

#[derive(Clone, Copy)]
pub(crate) struct HttpAttempt<'a> {
    pub browser_flow_id: Option<&'a str>,
    pub mode: Mode,
    pub route: &'static str,
    pub proxy: ProxyUse,
    pub proxy_generation: Option<u64>,
}

pub(crate) fn record_http(
    root: &Path,
    event: EventInput,
    flow: &crate::devify_http::RequestId,
    attempt: u32,
    http_attempt: Option<HttpAttempt<'_>>,
    reason: Option<&'static str>,
) -> Result<(), String> {
    let flow = String::from(flow.clone());
    let stream = if http_attempt.is_some_and(|http| http.browser_flow_id.is_some()) {
        BROWSER_AUTH_LOG
    } else if matches!(event.operation, Operation::Failure) || attempt > 1 {
        INCIDENT_LOG
    } else {
        EVENT_LOG
    };
    append(root, stream, |at| {
        let mut line = format!("{} flow_id={flow} attempt={attempt}", text_line(at, &event));
        if let Some(http) = http_attempt {
            let mode = match http.mode {
                Mode::Auto => "auto",
                Mode::SystemProxy => "system_proxy",
                Mode::Direct => "direct",
            };
            if let Some(id) = http.browser_flow_id {
                line.push_str(&format!(" browser_flow_id={id}"));
            }
            line.push_str(&format!(
                " mode={mode} route={} proxy={}",
                http.route,
                http.proxy.as_str()
            ));
            if let Some(generation) = http.proxy_generation {
                line.push_str(&format!(" proxy_generation={generation}"));
            }
        }
        if let Some(reason) = reason {
            line.push_str(&format!(" reason={reason}"));
        }
        line
    })
}

/// Only fixed fields and a generated request ID. Never include the proxy address,
/// authorization headers, certificate details or an upstream error string.
pub(crate) fn record_proxy_probe(
    root: &Path,
    id: &str,
    tunnel: Option<u64>,
    tls: Option<u64>,
    headers: Option<u64>,
    result: &crate::network_connection::ConnectionCheck,
) {
    use crate::network_connection::ConnectionCheck::*;
    let outcome = match result {
        Connected { .. } => "connected",
        ProxyTimeout => "proxy_timeout",
        Proxy => "proxy_failed",
        TlsTimeout => "tls_timeout",
        Tls => "tls_failed",
        ResponseTimeout => "response_timeout",
        Timeout => "timeout",
        Http { .. } => "http_error",
        Network => "network_error",
        InvalidResponse => "invalid_response",
    };
    let _ = append(root, INCIDENT_LOG, |at| {
        let mut line =
            format!("{at}\tINFO\tapp.proxy_probe request_id={id} attempt=2 reason={outcome}");
        for (key, value) in [
            ("tunnel_ms", tunnel),
            ("tls_ms", tls),
            ("headers_ms", headers),
        ] {
            if let Some(ms) = value {
                line.push_str(&format!(" {key}={ms}"));
            }
        }
        line
    });
}

fn append(root: &Path, stream: &str, line: impl FnOnce(&str) -> String) -> Result<(), String> {
    let mut cleanup = LOG_LOCK.lock().map_err(|_| "无法写入诊断日志。")?;
    let dir = root.join("diagnostics");
    fs::create_dir_all(&dir).map_err(|_| "无法创建诊断目录。")?;
    let now = Local::now();
    if cleanup.get(&dir) != Some(&now.date_naive()) {
        remove_expired(&dir);
        if cleanup.len() >= 128 {
            cleanup.clear();
        }
        cleanup.insert(dir.clone(), now.date_naive());
    }
    let path = dir.join(format!("{stream}-{}.log", now.format("%Y-%m-%d")));
    if fs::metadata(&path)
        .map(|m| m.len() > 512 * 1024)
        .unwrap_or(false)
    {
        let previous = path.with_extension("previous.log");
        if previous.exists() {
            fs::remove_file(&previous).map_err(|_| "无法轮换诊断日志。")?;
        }
        fs::rename(&path, previous).map_err(|_| "无法轮换诊断日志。")?;
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|_| "无法写入诊断日志。")?;
    let at = now.to_rfc3339_opts(SecondsFormat::Micros, false);
    writeln!(file, "{}", line(&at)).map_err(|_| "无法保存诊断日志。".to_string())
}

/// Drop both the current `.log` files and the legacy `.jsonl` files after seven days.
fn remove_expired(dir: &Path) {
    // Fixed names only, bounded to seven days per stream.
    let cutoff = (Utc::now() - Duration::days(6))
        .format("%Y-%m-%d")
        .to_string();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if let Some(name) = entry.file_name().to_str() {
            let Some(date) = [EVENT_LOG, INCIDENT_LOG, WECHAT_BACKUP_LOG, BROWSER_AUTH_LOG]
                .iter()
                .find_map(|stream| {
                    let date = name.strip_prefix(stream)?.strip_prefix('-')?;
                    date.strip_suffix(".previous.log")
                        .or_else(|| date.strip_suffix(".log"))
                })
                .or_else(|| name.strip_prefix("events-")?.strip_suffix(".jsonl"))
            else {
                continue;
            };
            if date < cutoff.as_str() {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Snapshot for the feedback form. Schema version 2 carries plain text lines;
/// legacy `.jsonl` rows are converted with the same formatter so an upgrade does
/// not hide the last few hours of history.
pub fn snapshot(root: &Path, hours: u32) -> serde_json::Value {
    let cutoff = Utc::now() - Duration::minutes(if hours == 24 { 1440 } else { 30 });
    let mut lines: Vec<(DateTime<Utc>, String)> = Vec::new();
    let mut browser_auth_lines = Vec::new();
    let mut backup_lines = Vec::new();
    let mut incidents = Vec::new();
    let mut rotated = false;
    let dir = root.join("diagnostics");
    let mut day = cutoff.with_timezone(&Local).date_naive();
    let today = Local::now().date_naive();
    while day <= today {
        let date = day.format("%Y-%m-%d");
        day += Duration::days(1);
        for (stream, output) in [
            (EVENT_LOG, &mut lines),
            (INCIDENT_LOG, &mut incidents),
            (WECHAT_BACKUP_LOG, &mut backup_lines),
            (BROWSER_AUTH_LOG, &mut browser_auth_lines),
        ] {
            for suffix in ["previous.log", "log"] {
                let Ok(raw) = fs::read_to_string(dir.join(format!("{stream}-{date}.{suffix}")))
                else {
                    continue;
                };
                rotated |= suffix == "previous.log";
                for line in raw.lines().filter(|line| !line.trim().is_empty()) {
                    let Some(at) = line
                        .split_once('\t')
                        .and_then(|(at, _)| DateTime::parse_from_rfc3339(at).ok())
                        .map(|at| at.with_timezone(&Utc))
                    else {
                        continue;
                    };
                    if at > cutoff {
                        let line = line.split_once(" body=").map_or(line, |(safe, _)| safe);
                        let line = if let Some((before, rest)) = line.split_once(" url=") {
                            let (url, after) = rest.split_once(' ').unwrap_or((rest, ""));
                            let safe = reqwest::Url::parse(url)
                                .map(|url| sanitize_url(&url))
                                .unwrap_or_default();
                            format!("{before} url={safe} {after}")
                        } else {
                            line.to_owned()
                        };
                        output.push((at, truncate(&line, LINE_MAX)));
                    }
                }
            }
        }
        if let Ok(raw) = fs::read_to_string(dir.join(format!("events-{date}.jsonl"))) {
            for row in raw
                .lines()
                .filter_map(|line| serde_json::from_str::<LegacyEventRow>(line).ok())
            {
                let event = Event::from(row);
                let at = DateTime::parse_from_rfc3339(&event.at)
                    .map(|at| at.with_timezone(&Utc))
                    .unwrap_or_else(|_| Utc::now());
                if at > cutoff {
                    let line = text_line(
                        &at.with_timezone(&Local)
                            .to_rfc3339_opts(SecondsFormat::Millis, false),
                        &event.input,
                    );
                    lines.push((at, line));
                }
            }
        }
    }
    lines.sort_by_key(|(at, _)| *at);
    browser_auth_lines.sort_by_key(|(at, _)| *at);
    backup_lines.sort_by_key(|(at, _)| *at);
    incidents.sort_by_key(|(at, _)| *at);
    let total = lines.len() + browser_auth_lines.len() + backup_lines.len() + incidents.len();
    let mut snapshot = serde_json::json!({
        "schema_version": 2,
        "generated_at": Utc::now().to_rfc3339(),
        "lines": [],
    });
    // Feedback validates the encoded JSON size, including escaped quotes and tabs.
    let mut remaining = SNAPSHOT_MAX_BYTES - snapshot.to_string().len() - 256;
    let mut latest = Vec::new();
    // Reserve space for browser sign-in and backup even when background failures fill the export.
    let newest = browser_auth_lines
        .into_iter()
        .rev()
        .take(BROWSER_AUTH_SNAPSHOT_LINES)
        .chain(backup_lines.into_iter().rev().take(WECHAT_BACKUP_SNAPSHOT_LINES))
        .chain(incidents.into_iter().rev().take(INCIDENT_SNAPSHOT_LINES))
        .chain(lines.into_iter().rev());
    for (at, line) in newest.take(SNAPSHOT_MAX_LINES - 1) {
        let line = serde_json::Value::String(line);
        let bytes = line.to_string().len() + usize::from(!latest.is_empty());
        if bytes > remaining {
            break;
        }
        remaining -= bytes;
        latest.push((at, line));
    }
    // Reverse before the stable sort to restore write order for equal timestamps.
    latest.reverse();
    latest.sort_by_key(|(at, _)| *at);
    let exported = latest.len();
    let mut output: Vec<_> = latest.into_iter().map(|(_, line)| line).collect();
    if rotated || exported < total {
        output.push(serde_json::Value::String(format!(
            "{}\tINFO\tdiagnostics.coverage\tretained={exported} omitted={} rotated={rotated}",
            Utc::now().to_rfc3339(),
            total - exported,
        )));
    }
    snapshot["lines"] = serde_json::Value::Array(output);
    snapshot
}

/// Capture the method and scrubbed route without consuming the builder.
///
/// `None` when the body cannot be cloned (multipart/streaming); those call sites
/// pass an explicit hint with [`request_hint`].
pub fn capture_request(builder: &reqwest::RequestBuilder) -> Option<RequestInfo> {
    let request = builder.try_clone()?.build().ok()?;
    Some(RequestInfo {
        method: request.method().as_str().to_string(),
        url: sanitize_url(request.url()),
    })
}

/// Explicit request summary for a request whose body cannot be inspected.
pub fn request_hint(method: &str, url: &str) -> RequestInfo {
    RequestInfo {
        method: method.to_string(),
        url: reqwest::Url::parse(url)
            .map(|url| sanitize_url(&url))
            .unwrap_or_default(),
    }
}

fn sanitize_url(url: &reqwest::Url) -> String {
    let mut clean = url.clone();
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    clean.set_fragment(None);
    clean.set_query(None);
    if clean.path() == "/api/v1/auth/desktop/config" {
        return truncate(clean.as_str(), URL_MAX);
    }
    let path = clean
        .path_segments()
        .into_iter()
        .flatten()
        .map(|segment| match segment {
            "" | "api" | "v1" | "v2" | "desktop" | "auth" | "token" | "login" | "logout"
            | "refresh" | "device" | "devices" | "register" | "spaces" | "users" | "me"
            | "upload" | "uploads" | "batches" | "complete" | "retry" | "status" | "verify"
            | "conversations" | "messages" | "chat" | "analysis" | "analyze" | "events"
            | "reports" | "topics" | "notes" | "feedbacks" | "questions" | "summaries"
            | "summary" | "chat-summary" | "account" | "accounts" | "preferences"
            | "entitlements" | "sync" | "source" | "sources" | "bot" | "bootstrap" | "data"
            | "raw" | "processing" | "report-plans" | "daily-plan" | "chat-sync" | "callback"
            | "archive" | "session" | "media" | "attachments" | "poll" | "tickets"
            | "permissions" | "capabilities" | "conflicts" | "payload" | "schedule" | "task"
            | "tasks" => segment,
            _ => "_",
        })
        .collect::<Vec<_>>()
        .join("/");
    clean.set_path(&path);
    truncate(clean.as_str(), URL_MAX)
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    let mut out: String = value.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_reject_content_and_do_not_read_sensitive_files() {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("devify-credentials.json"),
            "secret credential",
        )
        .unwrap();
        assert!(serde_json::from_value::<EventInput>(
            serde_json::json!({"module":"ui","operation":"failure","message":"private chat"})
        )
        .is_err());
        record(
            root.path(),
            EventInput {
                module: Module::Upload,
                operation: Operation::Failure,
                code: Some(Code::CommandFailed),
                batch_id: Some(42),
                duration_ms: Some(10),
                request_id: None,
                server_request_id: None,
                http_status: None,
                request: None,
            },
        )
        .unwrap();
        let value = snapshot(root.path(), 0);
        assert_eq!(value["schema_version"], 2);
        let lines = value["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1);
        let line = lines[0].as_str().unwrap();
        assert!(line.contains("\tERROR\tupload.failure\t"));
        assert!(line.contains("batch_id=42"));
        assert!(!value.to_string().contains("secret credential"));
    }

    #[test]
    fn request_summaries_redact_credentials_and_stay_bounded() {
        let info = capture_request(
            &reqwest::Client::new()
                .post("https://user:pass@example.test/api/v1/login?token=abc&page=2&search=private+chat")
                .json(&serde_json::json!({
                    "username": "alice",
                    "password": "hunter2",
                    "refresh": "r-1",
                    "title": "private note",
                    "content": "chat text that must not travel",
                    "instructions": "private custom summary requirements",
                    "messages": [{"sender":"private sender","text":"private transcript"}],
                    "nested": {"access_token": "a-1", "note": "x".repeat(400)},
                    "items": (0..80).collect::<Vec<_>>(),
                })),
        )
        .unwrap();
        assert_eq!(info.method, "POST");
        assert_eq!(info.url, "https://example.test/api/v1/login");
        assert!(!serde_json::to_string(&info).unwrap().contains("body"));
        let info = request_hint(
            "POST",
            "https://example.test/api/v1/spaces/private-space/messages?email=user@example.test",
        );
        assert_eq!(info.url, "https://example.test/api/v1/spaces/_/messages");
        assert!(!serde_json::to_string(&info).unwrap().contains("body"));
    }

    #[test]
    fn busy_feedback_keeps_browser_auth_failure_and_recovery_in_the_selected_window() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("diagnostics");
        fs::create_dir_all(&dir).unwrap();
        let now = Local::now();
        let earlier = now - Duration::minutes(40);
        let browser_rows = [
            "INFO\tflow.auth_config.start\tsource=browser_auth flow_id=login-test",
            "INFO\tauth.start\tbrowser_flow_id=login-test attempt=1",
            "ERROR\tauth.failure\tbrowser_flow_id=login-test attempt=1 code=NETWORK_CONNECT_TIMEOUT",
            "INFO\tauth.start\tbrowser_flow_id=login-test attempt=2",
            "INFO\tauth.success\tbrowser_flow_id=login-test attempt=2 status=200",
            "INFO\tflow.auth_config.success\tsource=browser_auth flow_id=login-test",
        ];
        let browser_log: String = browser_rows.iter()
            .map(|line| format!("{}\t{line}\n", earlier.to_rfc3339()))
            .collect();
        fs::write(dir.join(format!("{BROWSER_AUTH_LOG}-{}.log", earlier.format("%Y-%m-%d"))), browser_log).unwrap();
        for (stream, record) in [
            (INCIDENT_LOG, "ERROR\tauth.failure\tcode=NETWORK_CONNECT method=POST url=https://example.test/api/v1/auth/desktop/devices"),
            (EVENT_LOG, "INFO\tapp.success\tpoll"),
        ] {
            fs::write(dir.join(format!("{stream}-{}.log", now.format("%Y-%m-%d"))),
                format!("{}\t{record}\n", now.to_rfc3339()).repeat(1_100)).unwrap();
        }

        assert!(!snapshot(root.path(), 0).to_string().contains("login-test"));
        let value = snapshot(root.path(), 24);
        let lines = value["lines"].as_array().unwrap();
        assert_eq!(lines.len(), SNAPSHOT_MAX_LINES);
        assert!(value.to_string().len() <= SNAPSHOT_MAX_BYTES);
        assert!(lines.last().unwrap().as_str().unwrap().contains("diagnostics.coverage"));
        for (line, expected) in lines.iter().zip(browser_rows) {
            assert!(line.as_str().unwrap().ends_with(expected));
        }
    }

    #[test]
    fn legacy_jsonl_rows_are_still_readable() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("diagnostics");
        fs::create_dir_all(&dir).unwrap();
        let at = Local::now().to_rfc3339();
        fs::write(
            dir.join(format!("events-{}.jsonl", Local::now().format("%Y-%m-%d"))),
            format!(r#"{{"at":"{at}","module":"upload","operation":"failure","code":"COMMAND_FAILED","batch_id":7}}"#),
        )
        .unwrap();
        let value = snapshot(root.path(), 0);
        let lines = value["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].as_str().unwrap().contains("batch_id=7"));
    }
}
