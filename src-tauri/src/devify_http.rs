//! Correlate Devify requests using content-free local diagnostics, and retry the
//! failures that are safe to repeat.
use crate::diagnostics::{self, BrowserAuthAttempt, Code, EventInput, Module, Operation};
use crate::http_client::{self, DevifyRequest, PreparedRequest, REQUEST_TIMEOUT};
#[cfg(test)]
use crate::http_client::ProxyUse;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, Instant};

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
/// Only idempotent reads may be repeated after a timeout or a 5xx: the server may
/// already have applied a write, and repeating it would duplicate a device, topic
/// or upload. For writes, a connect failure is the only proof that nothing arrived.
#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    /// Total attempts, including the first one.
    attempts: u32,
    /// Reads are safe to repeat; writes are only repeated when nothing was sent.
    idempotent: bool,
    /// Upper bound for one attempt, so `attempts` cannot stretch the deadline.
    attempt_timeout: Duration,
    budget: Duration,
    /// Browser config reads can switch routes even after the request was sent.
    proxy_fallback_on_timeout: bool,
}

impl RetryPolicy {
    /// Reads: retry connect failures, timeouts and transient gateway statuses.
    pub const READ: Self = Self {
        attempts: 3,
        idempotent: true,
        attempt_timeout: REQUEST_TIMEOUT,
        budget: RETRY_BUDGET,
        proxy_fallback_on_timeout: false,
    };

    /// Writes: retry only when the connection could not be established at all.
    pub const WRITE: Self = Self {
        attempts: 2,
        idempotent: false,
        attempt_timeout: REQUEST_TIMEOUT,
        budget: RETRY_BUDGET,
        proxy_fallback_on_timeout: false,
    };

    /// Leave time for a second connection before giving the login dialog back.
    pub(crate) const BROWSER_CONFIG: Self = Self {
        attempts: 2,
        attempt_timeout: Duration::from_secs(12),
        budget: Duration::from_secs(25),
        proxy_fallback_on_timeout: true,
        ..Self::READ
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
const RETRY_BASE_DELAY: Duration = Duration::from_millis(300);
/// Do not start an attempt with less time than this left in the budget.
const RETRY_MIN_WINDOW: Duration = Duration::from_secs(2);

/// Gateway and rate-limit answers that mean "try again", not "the request is wrong".
fn transient_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 429 | 502 | 503 | 504)
}

fn retry_delay(attempt: u32) -> Duration {
    RETRY_BASE_DELAY * 2u32.pow(attempt.saturating_sub(1).min(3))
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
    browser_auth: Option<BrowserAuthAttempt<'_>>,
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
    let _ = diagnostics::record_http(root, event.clone(), flow_id, attempt, browser_auth);
    let result = builder.header("X-Request-ID", id.0.as_str()).send().await;
    let mut completed = event;
    completed.duration_ms = Some(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
    completed.operation = Operation::Success;
    match &result {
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
        }
    }
    let _ = diagnostics::record_http(root, completed, flow_id, attempt, browser_auth);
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
            Some(browser_flow_id),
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

async fn send_attempts(
    prepared: PreparedRequest,
    root: &Path,
    trace: Option<(Module, Option<diagnostics::RequestInfo>)>,
    policy: Option<RetryPolicy>,
    browser_flow_id: Option<&str>,
) -> Result<reqwest::Response, reqwest::Error> {
    let started = Instant::now();
    let PreparedRequest {
        first: mut pending,
        first_proxy: mut proxy,
        mut fallback,
        mode,
        system_first,
    } = prepared;
    let attempts = policy.map_or(1 + u32::from(fallback.is_some()), |policy| {
        policy.attempts.max(1)
    });
    let budget = policy.map_or(RETRY_BUDGET, |policy| policy.budget);
    let mut using_fallback = false;
    let flow_id = new_request_id();

    for attempt in 1..=attempts {
        // A multipart or streamed body cannot be replayed.
        let next = policy
            .filter(|_| attempt < attempts)
            .and_then(|_| pending.try_clone());
        if let Some(policy) = policy {
            let remaining = budget.saturating_sub(started.elapsed());
            pending = pending.timeout(remaining.min(policy.attempt_timeout));
        }
        let (module, hint) = trace.clone().unwrap_or((Module::Api, None));
        let browser_auth = browser_flow_id.map(|id| BrowserAuthAttempt {
            id,
            mode,
            proxy,
            route: if using_fallback {
                "fallback_system"
            } else if system_first {
                "system"
            } else {
                "direct"
            },
        });
        let result = traced_send(pending, root, module, hint, &flow_id, attempt, browser_auth).await;
        if using_fallback
            && result.as_ref().is_ok_and(|response| {
                response.status().is_success()
                    || response.status() == reqwest::StatusCode::NOT_MODIFIED
            })
        {
            http_client::remember_proxy_route(root);
        }
        if attempt == attempts {
            return result;
        }
        let delay = retry_delay(attempt);
        if budget.saturating_sub(started.elapsed()) <= delay + RETRY_MIN_WINDOW {
            return result;
        }
        if let Some((builder, _, fallback_proxy)) = fallback.take_if(|(_, original, _)| {
            result.as_ref().is_err_and(|error| {
                error.url() == Some(original)
                    && (error.is_connect()
                        || (error.is_timeout()
                            && policy.is_some_and(|policy| policy.proxy_fallback_on_timeout)))
            })
        }) {
            using_fallback = true;
            pending = builder;
            proxy = fallback_proxy;
            continue;
        }
        let retryable = policy.is_some_and(|policy| match &result {
            Ok(response) => policy.idempotent && transient_status(response.status()),
            Err(error) => error.is_connect() || (policy.idempotent && error.is_timeout()),
        });
        let Some(next) = next.filter(|_| retryable) else {
            return result;
        };
        drop(result);
        tokio::time::sleep(delay).await;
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
        let prepared = PreparedRequest {
            first: self,
            first_proxy: ProxyUse::Unknown,
            fallback: None,
            mode: crate::network_connection::Mode::default(),
            system_first: false,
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
                    "HTTP/1.1 {status} Test\r\nX-Request-ID: attempt\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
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
            first,
            first_proxy: ProxyUse::None,
            fallback: Some((fallback, url, ProxyUse::Http)),
            mode: Mode::Auto,
            system_first: false,
        }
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
                Some(RetryPolicy::BROWSER_CONFIG),
                Some(&browser_flow),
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
        http_client::forget_proxy_route(root.path());
    }

    #[test]
    fn browser_config_auto_falls_back_after_direct_response_timeout() {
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
            let browser_flow = diagnostics::flow::id();
            let result = send_attempts(
                request,
                root.path(),
                Some((Module::Auth, None)),
                Some(RetryPolicy {
                    attempt_timeout: Duration::from_millis(400),
                    ..RetryPolicy::BROWSER_CONFIG
                }),
                Some(&browser_flow),
            )
            .await;
            direct_server.abort();
            let status = result
                .expect("proxy should answer after direct timeout")
                .status();
            assert_eq!(status, reqwest::StatusCode::OK);
            proxy_server.await.unwrap();
            http_client::forget_proxy_route(root.path());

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
                Some(&browser_flow),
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
        assert!(
            matches!(proxy.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn browser_config_distinguishes_a_stalled_proxy_tunnel_from_a_stalled_response() {
        let root = tempfile::tempdir().unwrap();
        let browser_flow = diagnostics::flow::id();
        let config_path = "/api/v1/auth/desktop/config";
        assert_eq!(RetryPolicy::BROWSER_CONFIG.budget, Duration::from_secs(25));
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
                    first: builder.connect_timeout(Duration::from_millis(150)).build().unwrap().get(url),
                    first_proxy: if tunnel { ProxyUse::Http } else { ProxyUse::None },
                    fallback: None,
                    mode: if tunnel { Mode::SystemProxy } else { Mode::Direct },
                    system_first: tunnel,
                };
                let result = tokio::time::timeout(
                    Duration::from_secs(2),
                    send_attempts(
                        prepared,
                        root.path(),
                        Some((Module::Auth, None)),
                        Some(RetryPolicy { budget: Duration::from_millis(500), ..RetryPolicy::BROWSER_CONFIG }),
                        Some(&browser_flow),
                    ),
                ).await;
                mock_saw_request.try_recv().expect("the mock received the request");
                server.abort();
                assert!(server.await.unwrap_err().is_cancelled(), "the mock never responded");
                let error = result.expect("the request must respect its retry budget").unwrap_err();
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
        assert_eq!(lines.len(), 4);
        let connect = lines[1].as_str().unwrap();
        let response = lines[3].as_str().unwrap();
        assert!(connect.contains("code=NETWORK_CONNECT_TIMEOUT"));
        assert!(connect.contains("mode=system_proxy route=system proxy=http"));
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
