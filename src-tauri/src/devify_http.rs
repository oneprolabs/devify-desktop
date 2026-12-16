//! Correlate Devify requests using content-free local diagnostics, and retry the
//! failures that are safe to repeat.
use crate::diagnostics::{self, Code, EventInput, HttpAttempt, Module, Operation};
use crate::http_client::{self, DevifyRequest, PreparedRequest, ProxyUse, REQUEST_TIMEOUT};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, Instant};

mod page_read;
pub(crate) use page_read::is_page_read;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(try_from = "String", into = "String")]
pub struct RequestId(String);

impl TryFrom<String> for RequestId {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if (1..=80).contains(&value.len())
            && value.as_bytes()[0].is_ascii_alphanumeric()
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        {
            Ok(Self(value))
        } else {
            Err("请求编号格式无效。")
        }
    }
}

impl From<RequestId> for String {
    fn from(value: RequestId) -> Self {
        value.0
    }
}

pub(crate) fn new_request_id() -> RequestId {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        // Keep requests diagnosable even if OS entropy is temporarily unavailable.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        return RequestId(format!(
            "{nanos:x}-{:x}-{:x}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
    }
    RequestId(hex::encode(bytes))
}

/// How hard one request tries before its failure is reported.
///
/// Only reads may be repeated after a response timeout or a retryable status:
/// the server may already have applied a write.
#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    /// Reads are safe to repeat; writes are only repeated when nothing was sent.
    idempotent: bool,
    retry_status: bool,
    /// Upper bound for one attempt within the shared deadline.
    attempt_timeout: Duration,
    budget: Duration,
}

impl RetryPolicy {
    /// A read can change routes on a transport failure, or retry a transient HTTP response.
    pub const READ: Self = Self {
        idempotent: true,
        retry_status: true,
        attempt_timeout: REQUEST_TIMEOUT,
        budget: Duration::from_secs(25),
    };

    pub(crate) const PROBE: Self = Self {
        idempotent: true,
        retry_status: false,
        attempt_timeout: Duration::from_secs(5),
        budget: Duration::from_secs(5),
    };

    // Leave a small margin to report the diagnostic result before the UI deadline.
    pub(crate) const PROXY_PROBE: Self = Self {
        attempt_timeout: Duration::from_millis(4900),
        ..Self::PROBE
    };

    /// Writes: retry only when the connection could not be established at all.
    pub const WRITE: Self = Self {
        idempotent: false,
        retry_status: false,
        attempt_timeout: REQUEST_TIMEOUT,
        budget: RETRY_BUDGET,
    };

    pub fn for_method(method: &reqwest::Method) -> Self {
        if method == reqwest::Method::GET || method == reqwest::Method::HEAD {
            Self::READ
        } else {
            Self::WRITE
        }
    }
}

/// All attempts of one request share this deadline, so retrying an unresponsive
/// server never makes the UI wait much longer than a single request would.
const RETRY_BUDGET: Duration = Duration::from_secs(45);
const FIRST_READ_HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_BASE_DELAY: Duration = Duration::from_millis(300);
/// Do not start an attempt with less time than this left in the budget.
const RETRY_MIN_WINDOW: Duration = Duration::from_secs(2);

/// Gateway and rate-limit answers that mean "try again", not "the request is wrong".
fn transient_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 502 | 503 | 504)
}

/// Return fixed labels, never the URL or text of an upstream error.
pub(crate) fn transport_reason(error: &reqwest::Error) -> &'static str {
    use std::error::Error;
    use std::io::{Error as IoError, ErrorKind};

    let connecting = error.is_connect();
    if error.is_timeout() {
        return if connecting { "connect_timeout" } else { "request_timeout" };
    }
    if error.is_decode() {
        return "invalid_response";
    }
    let mut source = error.source();
    let mut proxy_tunnel = false;
    while let Some(cause) = source {
        if connecting {
            // Reqwest doesn't expose typed DNS, certificate or tunnel causes.
            // Match only markers from the pinned Hyper/Rustls connector, not server text.
            let message = cause.to_string();
            if message == "dns error" {
                return "dns_resolution";
            }
            if message.starts_with("invalid peer certificate: ") {
                return "tls_certificate";
            }
            if message == "tunnel error: proxy authorization required" {
                return "proxy_auth";
            }
            proxy_tunnel |= message.starts_with("tunnel error: ");
        }
        if let Some(io) = cause.downcast_ref::<IoError>() {
            match io.kind() {
                ErrorKind::ConnectionRefused => return "connection_refused",
                ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe => {
                    return "connection_interrupted";
                }
                _ => {}
            }
        }
        source = cause.source();
    }
    if proxy_tunnel {
        "proxy_tunnel"
    } else if connecting {
        "connection_failed"
    } else if error.is_body() {
        "body_transfer"
    } else {
        "request_failed"
    }
}

/// Only fixed copy crosses into IPC; a reqwest error can contain its request URL.
pub(crate) fn transport_message(reason: &str) -> &'static str {
    match reason {
        "dns_resolution" => "无法解析服务地址，请检查服务地址和网络设置后重试。",
        "tls_certificate" => "无法验证安全连接，请检查设备的日期和时间；如仍失败，请联系管理员。",
        "proxy_auth" => "代理需要身份验证，请检查代理设置后重试。",
        "proxy_tunnel" => "代理连接失败，请检查代理设置后重试。",
        "connect_timeout" => "连接服务超时，请检查网络或代理后重试。",
        "request_timeout" => "等待服务响应超时，请重试。",
        "connection_refused" | "connection_failed" => "无法连接服务，请检查网络或代理后重试。",
        "connection_interrupted" => "网络连接中断，请重试。",
        "body_transfer" => "未能完整读取服务响应，请重试。",
        "invalid_response" => "服务端响应无效，请稍后重试。",
        _ => "请求未完成，请重试。",
    }
}

/// These failures can be identified from the status alone, even for HTML or an empty body.
pub(crate) fn http_failure(status: reqwest::StatusCode) -> Option<(&'static str, &'static str)> {
    let unavailable = "服务端暂不可用，请稍后重试。";
    Some(match status.as_u16() {
        407 => ("proxy_auth", transport_message("proxy_auth")),
        408 => ("http_timeout", "服务端等待请求超时，请重试。"),
        429 => ("rate_limited", "请求过于频繁，请稍后重试。"),
        502 | 504 => ("gateway_status", unavailable),
        500..=599 => ("server_error", unavailable),
        _ => return None,
    })
}

pub trait RequestTrace {
    fn send_traced(
        self,
        root: &Path,
        module: Module,
    ) -> impl std::future::Future<Output = Result<reqwest::Response, reqwest::Error>> + Send;

    /// Same as [`RequestTrace::send_traced`], but with an explicit summary for a
    /// request that cannot be cloned (multipart/streaming), so a timeout still shows
    /// the request address and method.
    fn send_traced_hinted(
        self,
        root: &Path,
        module: Module,
        hint: diagnostics::RequestInfo,
    ) -> impl std::future::Future<Output = Result<reqwest::Response, reqwest::Error>> + Send;

    /// Send with bounded retries. Every attempt keeps its own `X-Request-ID`, so
    /// the diagnostics file shows the retry chain instead of hiding it.
    fn send_traced_retrying(
        self,
        root: &Path,
        module: Module,
        policy: RetryPolicy,
    ) -> impl std::future::Future<Output = Result<reqwest::Response, reqwest::Error>> + Send;
}

/// One traced attempt. `hint` supplies method and URL for requests that cannot be
/// cloned; otherwise the summary is read from the builder itself.
async fn traced_send(
    builder: reqwest::RequestBuilder,
    root: &Path,
    module: Module,
    hint: Option<diagnostics::RequestInfo>,
    flow_id: &RequestId,
    attempt: u32,
    http_attempt: Option<HttpAttempt<'_>>,
) -> Result<reqwest::Response, reqwest::Error> {
    let id = new_request_id();
    let started = std::time::Instant::now();
    let request = hint.or_else(|| diagnostics::capture_request(&builder));
    let event = EventInput {
        module,
        operation: Operation::Start,
        code: None,
        batch_id: None,
        duration_ms: None,
        request_id: Some(id.clone()),
        server_request_id: None,
        http_status: None,
        request,
    };
    let _ = diagnostics::record_http(root, event.clone(), flow_id, attempt, http_attempt, None);
    let result = builder.header("X-Request-ID", id.0.as_str()).send().await;
    let mut completed = event;
    completed.duration_ms = Some(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
    completed.operation = Operation::Success;
    let reason = match &result {
        Ok(response) => {
            completed.http_status = Some(response.status().as_u16());
            completed.server_request_id = response
                .headers()
                .get("X-Request-ID")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| RequestId::try_from(v.to_owned()).ok())
                .filter(|v| *v != id);
            if !response.status().is_success() && response.status() != reqwest::StatusCode::NOT_MODIFIED {
                completed.operation = Operation::Failure;
                completed.code = Some(Code::HttpError);
            }
            http_failure(response.status()).map(|(reason, _)| reason)
        }
        Err(error) => {
            completed.operation = Operation::Failure;
            completed.code = Some(if error.is_connect() && error.is_timeout() {
                Code::NetworkConnectTimeout
            } else if error.is_timeout() {
                Code::NetworkTimeout
            } else if error.is_connect() {
                Code::NetworkConnect
            } else {
                Code::NetworkRequest
            });
            Some(transport_reason(error))
        }
    };
    let _ = diagnostics::record_http(root, completed, flow_id, attempt, http_attempt, reason);
    result
}

impl DevifyRequest {
    /// Send a request that previously did not emit diagnostic events.
    pub(crate) async fn send(self, root: &Path) -> Result<reqwest::Response, reqwest::Error> {
        send_attempts(self.prepare(root)?, root, None, None, None).await
    }

    pub(crate) async fn send_browser_auth(
        self,
        root: &Path,
        policy: RetryPolicy,
        browser_flow_id: &str,
    ) -> Result<reqwest::Response, reqwest::Error> {
        send_attempts(
            self.prepare(root)?,
            root,
            Some((Module::Auth, None)),
            Some(policy),
            Some(AuthFlow::Browser(browser_flow_id)),
        )
        .await
    }

    pub(crate) async fn send_auth_refresh(
        self,
        root: &Path,
        flow: &RequestId,
    ) -> Result<reqwest::Response, reqwest::Error> {
        send_attempts(
            self.prepare(root)?,
            root,
            Some((Module::Auth, None)),
            Some(RetryPolicy::WRITE),
            Some(AuthFlow::Refresh(flow)),
        )
        .await
    }
}

impl RequestTrace for DevifyRequest {
    async fn send_traced(
        self,
        root: &Path,
        module: Module,
    ) -> Result<reqwest::Response, reqwest::Error> {
        send_attempts(self.prepare(root)?, root, Some((module, None)), None, None).await
    }

    async fn send_traced_hinted(
        self,
        root: &Path,
        module: Module,
        hint: diagnostics::RequestInfo,
    ) -> Result<reqwest::Response, reqwest::Error> {
        send_attempts(self.prepare(root)?, root, Some((module, Some(hint))), None, None).await
    }

    async fn send_traced_retrying(
        self,
        root: &Path,
        module: Module,
        policy: RetryPolicy,
    ) -> Result<reqwest::Response, reqwest::Error> {
        send_attempts(
            self.prepare(root)?,
            root,
            Some((module, None)),
            Some(policy),
            None,
        )
        .await
    }
}

#[derive(Clone, Copy)]
enum AuthFlow<'a> {
    Browser(&'a str),
    Refresh(&'a RequestId),
}

async fn send_attempts(
    prepared: PreparedRequest,
    root: &Path,
    trace: Option<(Module, Option<diagnostics::RequestInfo>)>,
    policy: Option<RetryPolicy>,
    auth_flow: Option<AuthFlow<'_>>,
) -> Result<reqwest::Response, reqwest::Error> {
    let started = Instant::now();
    let PreparedRequest {
        page_profile,
        first: mut pending,
        first_proxy: mut proxy,
        mut fallback,
        mode,
        system_first,
        proxy_generation,
        read_only,
        follows_redirects,
    } = prepared;
    let attempts = 1 + u32::from(policy.is_some() || fallback.is_some());
    let budget = policy.map_or(RETRY_BUDGET, |policy| policy.budget);
    let retry_read = read_only && policy.is_some_and(|policy| policy.idempotent);
    // An explicit proxy must stay on that route. Only repeat safe reads,
    // and leave the short public probe to its own staged retry.
    let retry_proxy_read = retry_read
        && mode == crate::network_connection::Mode::SystemProxy
        && matches!(proxy, ProxyUse::Http | ProxyUse::Https)
        && policy.is_some_and(|p| p.retry_status);
    let page = page_profile.filter(|_| {
        retry_read
            && policy.is_some_and(|p| p.retry_status)
            && (fallback.is_some() || matches!(proxy, ProxyUse::Http | ProxyUse::Https))
    });
    let retry_write_connect = !read_only && !follows_redirects;
    let mut using_fallback = false;
    let (flow_id, browser_flow_id) = match auth_flow {
        Some(AuthFlow::Browser(id)) => (new_request_id(), Some(id)),
        Some(AuthFlow::Refresh(id)) => (id.clone(), None),
        None => (new_request_id(), None),
    };

    for attempt in 1..=attempts {
        // A multipart or streamed body cannot be replayed.
        let mut next = policy
            .filter(|_| attempt < attempts)
            .and_then(|_| pending.try_clone());
        // reqwest's request timeout also covers the response body. Apply the
        // route deadline only while waiting for headers on replayable reads.
        let switch_on_delay = attempt == 1
            && retry_read
            && policy.is_some_and(|p| p.retry_status)
            && (fallback.is_some() || retry_proxy_read);
        if let Some(policy) = policy {
            let remaining = budget.saturating_sub(started.elapsed());
            let timeout = if retry_read && fallback.is_some() && !policy.retry_status {
                policy.attempt_timeout.min(budget / 2)
            } else {
                policy.attempt_timeout
            };
            pending = pending.timeout(remaining.min(timeout));
        }
        let (module, hint) = trace.clone().unwrap_or((Module::Api, None));
        let http_attempt = HttpAttempt {
            browser_flow_id,
            mode,
            proxy,
            proxy_generation,
            route: if using_fallback {
                if system_first {
                    "fallback_direct"
                } else {
                    "fallback_system"
                }
            } else if system_first {
                "system"
            } else {
                "direct"
            },
        };
        let primary = traced_send(
            pending,
            root,
            module.clone(),
            hint,
            &flow_id,
            attempt,
            Some(http_attempt),
        );
        let result = if let Some(retry) = next.take_if(|_| switch_on_delay) {
            let deadline = tokio::time::Instant::now() + FIRST_READ_HEADER_TIMEOUT;
            tokio::pin!(primary);
            let headers = if let (Some(profile), Some(generation)) = (page, proxy_generation) {
                tokio::select! {
                    biased;
                    result = &mut primary => Ok(result),
                    _ = tokio::time::sleep(page_read::delay(system_first && fallback.is_some())) => {
                        if let Some(backup) = page_read::backup(
                            profile, root, http_attempt, generation, fallback.as_ref(), &retry,
                        ) {
                            let remaining = budget.saturating_sub(started.elapsed());
                            let second = traced_send(
                                backup.builder.timeout(remaining), root, module, None, &flow_id, 2, Some(backup.attempt),
                            );
                            let (outcome, won) = page_read::race(primary, second).await;
                            if won {
                                if let Some(pool) = backup.pool {
                                    profile.promote_proxy(pool, started);
                                }
                                if fallback.is_some() {
                                    http_client::remember_route(root, generation, started, !system_first);
                                }
                            }
                            return outcome;
                        }
                        tokio::time::timeout_at(deadline, primary).await
                    }
                }
            } else {
                tokio::time::timeout_at(deadline, primary).await
            };
            match headers {
                Ok(result) => {
                    next = Some(retry);
                    result
                }
                Err(_) => {
                    if let Some((builder, _, fallback_proxy)) = fallback.take() {
                        using_fallback = true;
                        pending = builder;
                        proxy = fallback_proxy;
                    } else {
                        pending = retry;
                    }
                    continue;
                }
            }
        } else {
            primary.await
        };
        if system_first && !using_fallback && mode == crate::network_connection::Mode::Auto {
            if let Err(error) = &result {
                if (error.is_timeout() || error.is_connect())
                    && error.url().is_some_and(|url| {
                        url[..url::Position::BeforePath] == *crate::settings::OFFICIAL_API_BASE
                    })
                {
                    if let Some(generation) = proxy_generation {
                        http_client::remember_route(root, generation, started, false);
                    }
                }
            }
        }
        // A gateway response can also come from the service. Change the
        // remembered route only after the alternate path has actually worked.
        if using_fallback
            && result.as_ref().is_ok_and(|response| {
                response.status().is_success()
                    || response.status() == reqwest::StatusCode::NOT_MODIFIED
            })
        {
            if let Some(generation) = proxy_generation {
                http_client::remember_route(root, generation, started, !system_first);
            }
        }
        if attempt == attempts {
            return result;
        }
        if budget.saturating_sub(started.elapsed()) <= RETRY_BASE_DELAY + RETRY_MIN_WINDOW {
            return result;
        }
        if let Some((builder, _, fallback_proxy)) = fallback.take_if(|(_, original, _)| {
            match &result {
                // Only an official-origin Auto read can have a direct fallback.
                // Respect redirects and explicit server backoff instructions.
                Ok(response) => {
                    system_first
                        && mode == crate::network_connection::Mode::Auto
                        && retry_read
                        && response.url() == original
                        && matches!(response.status().as_u16(), 502 | 504)
                        && !response
                            .headers()
                            .contains_key(reqwest::header::RETRY_AFTER)
                }
                Err(error) => {
                    error.url() == Some(original)
                        && (retry_read && error.is_timeout()
                            || (read_only || retry_write_connect) && error.is_connect())
                }
            }
        }) {
            using_fallback = true;
            pending = builder;
            proxy = fallback_proxy;
            continue;
        }
        let retryable = match &result {
            Ok(response) => {
                retry_read
                    && policy.is_some_and(|p| p.retry_status)
                    && transient_status(response.status())
                    && !response
                        .headers()
                        .contains_key(reqwest::header::RETRY_AFTER)
            }
            Err(error) => {
                (retry_write_connect && error.is_connect())
                    || (retry_proxy_read && error.is_timeout())
            }
        };
        let Some(next) = next.filter(|_| retryable) else {
            return result;
        };
        drop(result);
        tokio::time::sleep(RETRY_BASE_DELAY).await;
        pending = next;
    }
    unreachable!("at least one request attempt always runs")
}

#[cfg(test)]
impl RequestTrace for reqwest::RequestBuilder {
    async fn send_traced(
        self,
        root: &Path,
        module: Module,
    ) -> Result<reqwest::Response, reqwest::Error> {
        traced_send(self, root, module, None, &new_request_id(), 1, None).await
    }

    async fn send_traced_hinted(
        self,
        root: &Path,
        module: Module,
        hint: diagnostics::RequestInfo,
    ) -> Result<reqwest::Response, reqwest::Error> {
        traced_send(self, root, module, Some(hint), &new_request_id(), 1, None).await
    }

    async fn send_traced_retrying(
        self,
        root: &Path,
        module: Module,
        policy: RetryPolicy,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let (client, request) = self.build_split();
        let request = request?;
        let read_only = matches!(
            *request.method(),
            reqwest::Method::GET | reqwest::Method::HEAD
        );
        let prepared = PreparedRequest {
            page_profile: None,
            first: reqwest::RequestBuilder::from_parts(client, request),
            first_proxy: ProxyUse::Unknown,
            fallback: None,
            mode: crate::network_connection::Mode::default(),
            system_first: false,
            proxy_generation: None,
            read_only,
            follows_redirects: false,
        };
        send_attempts(prepared, root, Some((module, None)), Some(policy), None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network_connection::Mode;
    use std::io::{Read, Write};
    use tokio::io::AsyncReadExt;

    #[test]
    fn request_ids_correlate_retries_and_http_failures_without_content() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut ids = Vec::new();
            for status in [200, 503, 400] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut data = Vec::new();
                let mut chunk = [0u8; 1024];
                while !data.windows(4).any(|v| v == b"\r\n\r\n") {
                    let len = stream.read(&mut chunk).unwrap();
                    assert!(len > 0);
                    data.extend_from_slice(&chunk[..len]);
                }
                let header = String::from_utf8(data).unwrap();
                let id = header
                    .lines()
                    .find_map(|line| {
                        line.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("x-request-id"))
                            .map(|(_, v)| v.trim().to_string())
                    })
                    .unwrap();
                ids.push(id.clone());
                let returned = match status {
                    503 => "gateway-456",
                    400 => "bad id",
                    _ => &id,
                };
                write!(stream, "HTTP/1.1 {status} Test\r\nX-Request-ID: {returned}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
            ids
        });
        let root = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            for expected in [200, 503, 400] {
                let response = client
                    .get(format!("http://{address}/private-account?token=secret"))
                    .bearer_auth("private-credential")
                    .send_traced(root.path(), Module::Upload)
                    .await
                    .unwrap();
                assert_eq!(response.status().as_u16(), expected);
            }
        });
        let ids = server.join().unwrap();
        assert_ne!(ids[0], ids[1]);
        let logs = diagnostics::snapshot(root.path(), 0);
        let lines: Vec<&str> = logs["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap())
            .collect();
        assert_eq!(lines.len(), 6);
        assert!(lines.iter().filter(|line| line.contains(&format!("request_id={}", ids[0]))).count() == 2);
        let gateway = lines.iter().find(|line| line.contains("status=503")).unwrap();
        assert!(gateway.contains(&format!("request_id={}", ids[1])));
        assert!(gateway.contains("code=HTTP_ERROR"));
        assert!(gateway.contains("server_request_id=gateway-456"));
        let rejected = lines.iter().find(|line| line.contains("status=400")).unwrap();
        assert!(!rejected.contains("server_request_id"));
        // Credentials never reach the log; the address and method do.
        assert!(!logs.to_string().contains("private-credential"));
        assert!(!logs.to_string().contains("secret"));
        assert!(lines[0].contains("method=GET"));
        assert!(lines[0].contains("url=http://127.0.0.1:"));
        assert!(!lines[0].contains("token="));
        assert!(!logs.to_string().contains("private-account"));
    }

    #[test]
    fn connection_failure_has_an_id_and_safe_error_code() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let root = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = runtime.block_on(
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(format!("http://{address}"))
                .send_traced(root.path(), Module::Auth),
        );
        assert!(result.is_err());
        let logs = diagnostics::snapshot(root.path(), 0);
        let lines = logs["lines"].as_array().unwrap();
        let first = lines[0].as_str().unwrap();
        let second = lines[1].as_str().unwrap();
        assert!(second.contains("code=NETWORK_CONNECT"));
        assert_eq!(request_id_of(first), request_id_of(second));
    }

    #[test]
    fn dns_failure_records_only_the_resolver_category() {
        struct FailedResolver;
        impl reqwest::dns::Resolve for FailedResolver {
            fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
                Box::pin(async { Err(std::io::Error::other("private-resolver-detail").into()) })
            }
        }
        let root = tempfile::tempdir().unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(FailedResolver))
            .build()
            .unwrap();
        let error = runtime().block_on(client.get("https://fixture.invalid/")
            .send_traced(root.path(), Module::Auth)).unwrap_err();
        assert!(error.is_connect());
        assert_eq!(crate::devify_network_message("密码登录失败", &error),
            "密码登录失败：无法解析服务地址，请检查服务地址和网络设置后重试。");
        let logs = diagnostics::snapshot(root.path(), 0).to_string();
        assert!(logs.contains("reason=dns_resolution"), "{logs}");
        assert!(!logs.contains("private-resolver-detail"));
        assert!(!logs.contains("status="));
    }

    #[test]
    fn untrusted_loopback_certificate_is_a_tls_failure_without_an_http_status() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use tokio_rustls::{rustls, TlsAcceptor};

        // Self-signed 127.0.0.1 certificate and disposable public test fixture key.
        let cert = STANDARD.decode(concat!(
            "MIIBajCCARCgAwIBAgIUUqyRJp/d47Ac3ozWzLyxeqwd/hIwCgYIKoZIzj0EAwIwFDESMBAGA1UEAwwJbG9jYWxob3N0",
            "MB4XDTI2MTIxMDA2MzUyOFoXDTM2MTIwNzA2MzUyOFowFDESMBAGA1UEAwwJbG9jYWxob3N0MFkwEwYHKoZIzj0CAQYI",
            "KoZIzj0DAQcDQgAEYhpb9nZeR4Gm9epuMiiACZeEwLE5AZNOa8W86ylxme3jeIQpgtjqnfadjUlP3vNKXhbSGw7dfS",
            "O9LcjByvTtq6NAMD4wHQYDVR0OBBYEFCW1HwTA4V3rAr3PquEWFDqxiNpSMA8GA1UdEQQIMAaHBH8AAAEwDAYDVR0T",
            "AQH/BAIwADAKBggqhkjOPQQDAgNIADBFAiEA/ipMQJrrpxH8iK+pdrZMi6Kt/Rk3uM6bdZLKjYxLKYICIF2IWmoGWh",
            "wAACvuvew8MpFagRLUgC/DPPkDNmklb8xF",
        )).unwrap();
        let key = STANDARD.decode(concat!(
            "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgUS1nljK/CNeJMX2BZDwAMZEBbR5oKxibgWZzk1HnyFeh",
            "RANCAARiGlv2dl5Hgab16m4yKIAJl4TAsTkBk05rxbzrKXGZ7eN4hCmC2Oqd9p2NSU/e80peFtIbDt19I70tyMHK9O2r",
        )).unwrap();
        let tls = rustls::ServerConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
            .with_safe_default_protocol_versions().unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.into()], rustls::pki_types::PrivatePkcs8KeyDer::from(key).into())
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("https://{}/api/v1/auth/token/refresh?fixture=private-tls-query", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                assert!(TlsAcceptor::from(std::sync::Arc::new(tls)).accept(socket).await.is_err());
            });
            let error = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap()
                .post(url).send_traced(root.path(), Module::Auth).await.unwrap_err();
            tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
            assert!(crate::login_transport_message(transport_reason(&error))
                .is_some_and(|message| message.starts_with("AUTH_REFRESH_TLS: ")), "{error:?}");
            let message = crate::saved_sign_in_request_error(&error);
            assert!(message.contains("无法验证安全连接") && !message.contains("private-tls-query"));
        });
        let logs = diagnostics::snapshot(root.path(), 0).to_string();
        assert!(logs.contains("reason=tls_certificate"), "{logs}");
        assert!(!logs.contains("status=") && !logs.contains("private-tls-query"), "{logs}");
    }

    #[test]
    fn a_rejected_proxy_tunnel_has_a_safe_actionable_message() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let root = tempfile::tempdir().unwrap();
        runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy = reqwest::Proxy::https(format!("http://proxy-user:proxy-secret@{}", listener.local_addr().unwrap())).unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert!(line.starts_with("CONNECT fixture.invalid:443"));
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" { break; }
                }
                reader.get_mut().write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n").await.unwrap();
            });
            let error = reqwest::Client::builder().proxy(proxy).timeout(Duration::from_secs(5)).build().unwrap()
                .get("https://fixture.invalid/").send_traced(root.path(), Module::Auth).await.unwrap_err();
            tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
            assert_eq!(crate::devify_network_message("密码登录失败", &error),
                "密码登录失败：代理需要身份验证，请检查代理设置后重试。");
        });
        let logs = diagnostics::snapshot(root.path(), 0).to_string();
        assert!(logs.contains("reason=proxy_auth") && !logs.contains("proxy-secret"), "{logs}");
    }

    /// The request id embedded in one text line, for correlation assertions.
    fn request_id_of(line: &str) -> &str {
        line.split('\t')
            .nth(3)
            .unwrap()
            .split_whitespace()
            .find_map(|part| part.strip_prefix("request_id="))
            .unwrap()
    }

    #[test]
    fn untrusted_ids_cannot_inject_log_content() {
        for value in ["", "bad id", "id\nsecret", "user@example.com"] {
            assert!(RequestId::try_from(value.to_string()).is_err());
        }
        assert!(RequestId::try_from("x".repeat(81)).is_err());
    }

    /// Serve `statuses` in order. Stops after the list or after five seconds, so a
    /// missing retry fails the count assertion instead of hanging the test.
    fn serve(
        listener: std::net::TcpListener,
        statuses: Vec<u16>,
    ) -> std::thread::JoinHandle<Vec<String>> {
        serve_with_headers(listener, statuses, "")
    }

    fn serve_with_headers(
        listener: std::net::TcpListener,
        statuses: Vec<u16>,
        headers: &'static str,
    ) -> std::thread::JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut ids = Vec::new();
            for status in statuses {
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                Instant::now() < deadline,
                                "attempt {} never arrived",
                                ids.len() + 1
                            );
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("accept failed: {error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut data = Vec::new();
                let mut chunk = [0u8; 1024];
                while !data.windows(4).any(|v| v == b"\r\n\r\n") {
                    let len = stream.read(&mut chunk).unwrap();
                    assert!(len > 0);
                    data.extend_from_slice(&chunk[..len]);
                }
                let header = String::from_utf8(data).unwrap();
                let id = header
                    .lines()
                    .find_map(|line| {
                        line.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("x-request-id"))
                            .map(|(_, v)| v.trim().to_string())
                    })
                    .unwrap();
                ids.push(id);
                write!(
                    stream,
                    "HTTP/1.1 {status} Test\r\n{headers}X-Request-ID: attempt\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                )
                .unwrap();
            }
            ids
        })
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    fn request_with_proxy_fallback(
        method: reqwest::Method,
        url: reqwest::Url,
        proxy: std::net::SocketAddr,
    ) -> PreparedRequest {
        let read_only = matches!(method, reqwest::Method::GET | reqwest::Method::HEAD);
        let first = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .request(method.clone(), url.clone());
        let fallback = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(format!("http://{proxy}")).unwrap())
            .build()
            .unwrap()
            .request(method, url.clone());
        PreparedRequest {
            page_profile: None,
            first,
            first_proxy: ProxyUse::None,
            fallback: Some((fallback, url, ProxyUse::Http)),
            mode: Mode::Auto,
            system_first: false,
            proxy_generation: None,
            read_only,
            follows_redirects: false,
        }
    }

    fn remembered_proxy_request(
        method: reqwest::Method,
    ) -> (
        PreparedRequest,
        std::net::TcpListener,
        std::net::TcpListener,
    ) {
        let origin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = reqwest::Url::parse(&format!("http://{}/config", origin.local_addr().unwrap()))
            .unwrap();
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut request = request_with_proxy_fallback(method, url, proxy.local_addr().unwrap());
        let (proxied, url, proxy_use) = request.fallback.take().unwrap();
        request.fallback = Some((request.first, url, ProxyUse::None));
        request.first = proxied;
        request.first_proxy = proxy_use;
        request.system_first = true;
        (request, origin, proxy)
    }

    #[test]
    fn remembered_proxy_gateway_errors_try_direct_once_for_safe_reads_only() {
        for (status, policy) in [
            (502, RetryPolicy::PROBE),
            (502, RetryPolicy::READ),
            (504, RetryPolicy::READ),
        ] {
            let (request, origin, proxy) = remembered_proxy_request(reqwest::Method::GET);
            let server = serve(origin, vec![200]);
            let gateway = serve(proxy, vec![status]);
            let root = tempfile::tempdir().unwrap();
            let response = runtime()
                .block_on(send_attempts(
                    request,
                    root.path(),
                    None,
                    Some(policy),
                    None,
                ))
                .unwrap();
            assert!(response.status().is_success(), "gateway {status}");
            assert_eq!(gateway.join().unwrap().len(), 1);
            assert_eq!(server.join().unwrap().len(), 1);
            let logs = diagnostics::snapshot(root.path(), 0);
            assert!(logs
                .to_string()
                .contains("route=fallback_direct proxy=none"));
        }
    }

    #[test]
    fn gateway_errors_do_not_replay_writes_or_ignore_retry_after() {
        for (method, headers) in [
            (reqwest::Method::POST, ""),
            (reqwest::Method::GET, "Retry-After: 30\r\n"),
        ] {
            let (request, origin, proxy) = remembered_proxy_request(method);
            let gateway = serve_with_headers(proxy, vec![502], headers);
            let root = tempfile::tempdir().unwrap();
            let response = runtime()
                .block_on(send_attempts(
                    request,
                    root.path(),
                    None,
                    Some(RetryPolicy::READ),
                    None,
                ))
                .unwrap();
            assert_eq!(response.status(), 502);
            assert_eq!(gateway.join().unwrap().len(), 1);
            origin.set_nonblocking(true).unwrap();
            assert_eq!(
                origin.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn auto_returns_to_direct_before_a_slow_remembered_proxy_times_out() {
        let root = tempfile::tempdir().unwrap();
        let (mut request, origin, _stalled) = remembered_proxy_request(reqwest::Method::GET);
        let server = serve(origin, vec![200]);
        let generation = http_client::api()
            .get(crate::settings::OFFICIAL_API_BASE)
            .prepare(root.path())
            .unwrap()
            .proxy_generation
            .unwrap();
        request.page_profile = Some(http_client::api());
        request.proxy_generation = Some(generation);
        http_client::remember_route(root.path(), generation, Instant::now(), true);
        let response = runtime().block_on(async {
            tokio::time::timeout(
                Duration::from_millis(1300),
                send_attempts(request, root.path(), None, Some(RetryPolicy::READ), None),
            )
            .await
            .unwrap()
            .unwrap()
        });
        assert!(response.status().is_success());
        assert_eq!(server.join().unwrap().len(), 1);
        let next = http_client::api()
            .get(crate::settings::OFFICIAL_API_BASE)
            .prepare(root.path())
            .unwrap();
        assert!(!next.system_first);
    }

    #[test]
    fn auto_read_recovers_from_a_dead_remembered_proxy() {
        let (request, origin, proxy) = remembered_proxy_request(reqwest::Method::GET);
        drop(proxy);
        let server = serve(origin, vec![200]);
        let root = tempfile::tempdir().unwrap();
        let response = runtime()
            .block_on(send_attempts(
                request,
                root.path(),
                None,
                Some(RetryPolicy::READ),
                None,
            ))
            .unwrap();
        assert!(response.status().is_success());
        assert_eq!(server.join().unwrap().len(), 1);
        let logs = diagnostics::snapshot(root.path(), 0);
        assert!(logs
            .to_string()
            .contains("route=fallback_direct proxy=none"));
    }

    #[test]
    fn auto_falls_back_to_proxy_after_a_connect_failure() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = reqwest::Url::parse(&format!("http://{}/config", closed.local_addr().unwrap()))
            .unwrap();
        drop(closed);
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let request =
            request_with_proxy_fallback(reqwest::Method::GET, url, proxy.local_addr().unwrap());
        let server = serve(proxy, vec![200]);
        let root = tempfile::tempdir().unwrap();
        let browser_flow = diagnostics::flow::id();

        let response = runtime()
            .block_on(send_attempts(
                request,
                root.path(),
                Some((Module::Auth, None)),
                Some(RetryPolicy::READ),
                Some(AuthFlow::Browser(&browser_flow)),
            ))
            .unwrap();

        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(server.join().unwrap().len(), 1);
        let logs = diagnostics::snapshot(root.path(), 0);
        let lines = logs["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 4);
        assert!(lines[1].as_str().unwrap().contains("code=NETWORK_CONNECT"));
        assert!(lines[1].as_str().unwrap().contains("mode=auto route=direct proxy=none"));
        assert!(lines[3].as_str().unwrap().contains("mode=auto route=fallback_system proxy=http"));
        for line in lines {
            assert!(line.as_str().unwrap().contains(&format!("browser_flow_id={browser_flow}")));
        }
        assert_ne!(
            request_id_of(lines[0].as_str().unwrap()),
            request_id_of(lines[2].as_str().unwrap())
        );
    }

    #[test]
    fn ordinary_read_auto_falls_back_after_direct_response_timeout() {
        runtime().block_on(async {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

            let direct = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = reqwest::Url::parse(&format!(
                "http://{}/api/v1/auth/desktop/config",
                direct.local_addr().unwrap()
            ))
            .unwrap();
            let request =
                request_with_proxy_fallback(reqwest::Method::GET, url, proxy.local_addr().unwrap());
            let direct_server = tokio::spawn(async move {
                let (mut stream, _) = direct.accept().await.unwrap();
                let mut method = [0; 4];
                stream.read_exact(&mut method).await.unwrap();
                assert_eq!(&method, b"GET ");
                std::future::pending::<()>().await;
            });
            let proxy_server = tokio::spawn(async move {
                let (stream, _) = proxy.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert!(line.starts_with("GET http://"));
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).await.unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
            });

            let root = tempfile::tempdir().unwrap();
            let result = send_attempts(
                request,
                root.path(),
                Some((Module::Api, None)),
                Some(RetryPolicy {
                    attempt_timeout: Duration::from_millis(400),
                    ..RetryPolicy::READ
                }),
                None,
            )
            .await;
            direct_server.abort();
            let status = result
                .expect("proxy should answer after direct timeout")
                .status();
            assert_eq!(status, reqwest::StatusCode::OK);
            proxy_server.await.unwrap();

            let logs = diagnostics::snapshot(root.path(), 0);
            let lines = logs["lines"].as_array().unwrap();
            assert_eq!(lines.len(), 4);
            assert!(lines[1].as_str().unwrap().contains("code=NETWORK_TIMEOUT"));
            assert!(lines[3]
                .as_str()
                .unwrap()
                .contains("route=fallback_system proxy=http"));
        });
    }

    #[test]
    fn auto_does_not_replay_writes_with_an_http_response_or_an_ambiguous_timeout() {
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let root = tempfile::tempdir().unwrap();
        let runtime = runtime();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = reqwest::Url::parse(&format!("http://{}/write", listener.local_addr().unwrap()))
            .unwrap();
        let server = serve(listener, vec![502]);
        let request =
            request_with_proxy_fallback(reqwest::Method::POST, url, proxy.local_addr().unwrap());
        let result = runtime
            .block_on(send_attempts(
                request,
                root.path(),
                Some((Module::Auth, None)),
                Some(RetryPolicy::WRITE),
                None,
            ))
            .unwrap();
        assert_eq!(result.status(), reqwest::StatusCode::BAD_GATEWAY);
        assert_eq!(server.join().unwrap().len(), 1);

        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url =
                reqwest::Url::parse(&format!("http://{}/write", listener.local_addr().unwrap()))
                    .unwrap();
            let request = request_with_proxy_fallback(
                reqwest::Method::POST,
                url,
                proxy.local_addr().unwrap(),
            );
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = [0; 1024];
                assert!(stream.read(&mut bytes).await.unwrap() > 0);
                // The server received the request but never replies.
                std::future::pending::<()>().await;
            });
            let browser_flow = diagnostics::flow::id();
            let error = send_attempts(
                request,
                root.path(),
                Some((Module::Auth, None)),
                Some(RetryPolicy {
                    attempt_timeout: Duration::from_millis(400),
                    ..RetryPolicy::WRITE
                }),
                Some(AuthFlow::Browser(&browser_flow)),
            )
            .await
            .unwrap_err();
            assert!(error.is_timeout() && !error.is_connect());
            server.abort();
            let logs = diagnostics::snapshot(root.path(), 0);
            let browser_lines: Vec<_> = logs["lines"].as_array().unwrap().iter()
                .filter_map(|line| line.as_str())
                .filter(|line| line.contains(&format!("browser_flow_id={browser_flow}")))
                .collect();
            assert_eq!(browser_lines.len(), 2, "a sent POST is never replayed after a timeout");
            assert!(browser_lines[1].contains("code=NETWORK_TIMEOUT"));
        });
        let logs = diagnostics::snapshot(root.path(), 0);
        let timeout = logs["lines"].as_array().unwrap().iter()
            .filter_map(serde_json::Value::as_str)
            .find(|line| line.contains("code=NETWORK_TIMEOUT")).unwrap();
        assert!(timeout.contains("reason=request_timeout"), "{timeout}");
        assert!(crate::login_transport_message("request_timeout")
            .unwrap()
            .starts_with("AUTH_REFRESH_RESPONSE_TIMEOUT: "));
        assert!(!timeout.contains("status="));
        assert!(
            matches!(proxy.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn explicit_proxy_read_retries_a_stalled_connection_on_the_same_route() {
        use tokio::io::AsyncWriteExt;
        let root = tempfile::tempdir().unwrap();
        runtime().block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let client = reqwest::Client::builder()
                .proxy(reqwest::Proxy::all(format!("http://{address}")).unwrap())
                .build()
                .unwrap();
            let request = PreparedRequest {
                page_profile: None,
                first: client.get("http://example.invalid/config"),
                first_proxy: ProxyUse::Http,
                fallback: None,
                mode: Mode::SystemProxy,
                system_first: true,
                proxy_generation: None,
                read_only: true,
                follows_redirects: false,
            };
            let server = tokio::spawn(async move {
                let (_stalled, _) = listener.accept().await.unwrap();
                let (mut next, _) = listener.accept().await.unwrap();
                let mut data = [0; 2048];
                let n = next.read(&mut data).await.unwrap();
                assert!(data[..n].starts_with(b"GET http://example.invalid/config "));
                next.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
            });
            let policy = RetryPolicy {
                attempt_timeout: Duration::from_millis(350),
                budget: Duration::from_secs(4),
                ..RetryPolicy::READ
            };
            let result = send_attempts(request, root.path(), None, Some(policy), None).await;
            assert_eq!(result.unwrap().status(), 200);
            server.await.unwrap();
        });
    }

    #[test]
    fn browser_config_distinguishes_a_stalled_proxy_tunnel_from_a_stalled_response() {
        let root = tempfile::tempdir().unwrap();
        let browser_flow = diagnostics::flow::id();
        let config_path = "/api/v1/auth/desktop/config";
        assert_eq!(RetryPolicy::READ.budget, Duration::from_secs(25));
        runtime().block_on(async {
            for tunnel in [true, false] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let (builder, url, expected) = if tunnel {
                    let proxy = reqwest::Proxy::https(format!("http://proxy-user:proxy-secret@{address}")).unwrap();
                    (
                        reqwest::Client::builder().proxy(proxy),
                        format!("https://example.invalid{config_path}?code=private-query"),
                        "CONNECT example.invalid:443",
                    )
                } else {
                    (
                        reqwest::Client::builder().no_proxy(),
                        format!("http://{address}{config_path}?code=private-query"),
                        "GET /api/v1/auth/desktop/config",
                    )
                };
                let (received, mut mock_saw_request) = tokio::sync::oneshot::channel();
                let server = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut bytes = vec![0; expected.len()];
                    stream.read_exact(&mut bytes).await.unwrap();
                    assert_eq!(bytes, expected.as_bytes());
                    received.send(()).unwrap();
                    std::future::pending::<()>().await;
                });
                let prepared = PreparedRequest {
                    page_profile: None,
                    first: builder.connect_timeout(Duration::from_millis(150)).build().unwrap().get(url),
                    first_proxy: if tunnel { ProxyUse::Http } else { ProxyUse::None },
                    fallback: None,
                    mode: if tunnel { Mode::SystemProxy } else { Mode::Direct },
                    system_first: tunnel,
                    proxy_generation: None,
                    read_only: true,
                    follows_redirects: false,
                };
                let result = tokio::time::timeout(
                    Duration::from_secs(2),
                    send_attempts(
                        prepared,
                        root.path(),
                        Some((Module::Auth, None)),
                        Some(RetryPolicy {
                            attempt_timeout: Duration::from_millis(400),
                            ..RetryPolicy::READ
                        }),
                        Some(AuthFlow::Browser(&browser_flow)),
                    ),
                )
                .await;
                mock_saw_request
                    .try_recv()
                    .expect("the mock received the request");
                server.abort();
                assert!(
                    server.await.unwrap_err().is_cancelled(),
                    "the mock never responded"
                );
                let error = result
                    .expect("the request must respect its retry budget")
                    .unwrap_err();
                assert!(error.is_timeout());
                assert_eq!(error.is_connect(), tunnel);
                assert_eq!(
                    crate::saved_sign_in_request_error(&error),
                    if tunnel {
                        "验证登录状态时连接超时，请重试。"
                    } else {
                        "验证登录状态时未及时收到服务响应，请重试。"
                    }
                );
                assert_eq!(
                    crate::browser_sign_in_exchange_error(&error),
                    if tunnel {
                        "连接登录服务超时，未能完成登录。请重新发起浏览器登录。"
                    } else {
                        "未及时收到登录服务的响应。请重新发起浏览器登录。"
                    }
                );
            }
        });
        let snapshot = diagnostics::snapshot(root.path(), 0);
        let lines = snapshot["lines"].as_array().unwrap();
        // Each proxy attempt must stay on the explicit route. Direct has one attempt.
        assert_eq!(lines.len(), 6);
        for (attempt, index) in [(1, 1), (2, 3)] {
            let connect = lines[index].as_str().unwrap();
            assert!(connect.contains("code=NETWORK_CONNECT_TIMEOUT"));
            assert!(connect.contains("mode=system_proxy route=system proxy=http"));
            assert!(connect.contains(&format!("attempt={attempt}")));
        }
        let response = lines[5].as_str().unwrap();
        assert!(response.contains("code=NETWORK_TIMEOUT"));
        assert!(response.contains("mode=direct route=direct proxy=none"));
        for line in lines {
            assert!(line.as_str().unwrap().contains(config_path));
        }
        let text = snapshot.to_string();
        assert!(!text.contains("private-query"));
        assert!(!text.contains("proxy-secret"));
    }

    #[test]
    fn transient_reads_are_retried_with_a_new_request_id() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = serve(listener, vec![503, 200]);
        let root = tempfile::tempdir().unwrap();
        let response = runtime().block_on(async {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .get(format!("http://{address}/api/v1/spaces"))
                .send_traced_retrying(root.path(), Module::App, RetryPolicy::READ)
                .await
                .unwrap()
        });
        assert_eq!(response.status().as_u16(), 200);
        let ids = server.join().unwrap();
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        // Both attempts stay visible in the diagnostics file.
        assert_eq!(
            diagnostics::snapshot(root.path(), 0)["lines"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn writes_are_not_replayed_after_a_gateway_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = serve(listener, vec![503]);
        let root = tempfile::tempdir().unwrap();
        let response = runtime().block_on(async {
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(format!("http://{address}/api/v1/auth/desktop/devices"))
                .json(&serde_json::json!({"label": "desk"}))
                .send_traced_retrying(root.path(), Module::Auth, RetryPolicy::WRITE)
                .await
                .unwrap()
        });
        assert_eq!(response.status().as_u16(), 503);
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn writes_still_retry_a_connection_that_never_opened() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let root = tempfile::tempdir().unwrap();
        let result = runtime().block_on(
            reqwest::Client::builder()
                .no_proxy()
                .build()
                .unwrap()
                .post(format!("http://{address}/api/v1/auth/login"))
                .json(&serde_json::json!({"username": "a", "password": "b"}))
                .send_traced_retrying(root.path(), Module::Auth, RetryPolicy::WRITE),
        );
        assert!(result.is_err());
        let logs = diagnostics::snapshot(root.path(), 0);
        let lines = logs["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 4);
        let failed = lines[1].as_str().unwrap();
        assert!(failed.contains("code=NETWORK_CONNECT"));
        assert!(failed.contains("method=POST"));
        assert!(failed.contains("url=http://127.0.0.1:"));
        assert!(!failed.contains("body="));
        let first = failed.split_whitespace().find(|field| field.starts_with("flow_id=")).unwrap();
        assert!(lines[3].as_str().unwrap().contains(first));
        assert!(lines[3].as_str().unwrap().contains("attempt=2"));
        assert!(!logs.to_string().contains(r#""password":"b""#));
        assert!(lines[3].as_str().unwrap().contains("code=NETWORK_CONNECT"));
    }
}
