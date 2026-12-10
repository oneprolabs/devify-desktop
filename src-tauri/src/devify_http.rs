//! Correlate Devify requests using content-free local diagnostics, and retry the
//! failures that are safe to repeat.
use crate::diagnostics::{self, Code, EventInput, Module, Operation};
use crate::http_client::{self, DevifyRequest, PreparedRequest, REQUEST_TIMEOUT};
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
}

impl RetryPolicy {
    /// Reads: retry connect failures, timeouts and transient gateway statuses.
    pub const READ: Self = Self {
        attempts: 3,
        idempotent: true,
        attempt_timeout: REQUEST_TIMEOUT,
    };

    /// Writes: retry only when the connection could not be established at all.
    pub const WRITE: Self = Self {
        attempts: 2,
        idempotent: false,
        attempt_timeout: REQUEST_TIMEOUT,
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
    route: Option<(crate::network_connection::Mode, &'static str)>,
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
    let _ = diagnostics::record_http(root, event.clone(), flow_id, attempt, route, None);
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
            matches!(response.status().as_u16(), 502 | 504).then_some("gateway_status")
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
    let _ = diagnostics::record_http(root, completed, flow_id, attempt, route, reason);
    result
}

impl DevifyRequest {
    /// Send a request that previously did not emit diagnostic events.
    pub(crate) async fn send(self, root: &Path) -> Result<reqwest::Response, reqwest::Error> {
        send_attempts(self.prepare(root)?, root, None, None, None).await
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
            Some(flow),
        ).await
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
    flow_id: Option<&RequestId>,
) -> Result<reqwest::Response, reqwest::Error> {
    let started = Instant::now();
    let PreparedRequest {
        first: mut pending,
        mut fallback,
        route,
    } = prepared;
    let attempts = policy.map_or(1 + u32::from(fallback.is_some()), |policy| {
        policy.attempts.max(1)
    });
    let mut using_fallback = false;
    let route = flow_id.and(route);
    let flow_id = flow_id.cloned().unwrap_or_else(new_request_id);

    for attempt in 1..=attempts {
        // A multipart or streamed body cannot be replayed.
        let next = policy
            .filter(|_| attempt < attempts)
            .and_then(|_| pending.try_clone());
        if let Some(policy) = policy {
            let remaining = RETRY_BUDGET.saturating_sub(started.elapsed());
            pending = pending.timeout(remaining.min(policy.attempt_timeout));
        }
        let (module, hint) = trace.clone().unwrap_or((Module::Api, None));
        let selected_route = route.map(|(mode, direct)| (mode, if using_fallback {
            "fallback_system"
        } else if direct {
            "direct"
        } else {
            "system"
        }));
        let result = traced_send(pending, root, module, hint, &flow_id, attempt, selected_route).await;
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
        if RETRY_BUDGET.saturating_sub(started.elapsed()) <= delay + RETRY_MIN_WINDOW {
            return result;
        }
        if let Some((builder, _)) = fallback.take_if(|(_, original)| {
            result
                .as_ref()
                .is_err_and(|error| error.is_connect() && error.url() == Some(original))
        }) {
            using_fallback = true;
            pending = builder;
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
            fallback: None,
            route: None,
        };
        send_attempts(prepared, root, Some((module, None)), Some(policy), None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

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
        assert!(runtime().block_on(client.get("https://fixture.invalid/")
            .send_traced(root.path(), Module::Auth)).unwrap_err().is_connect());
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
        });
        let logs = diagnostics::snapshot(root.path(), 0).to_string();
        assert!(logs.contains("reason=tls_certificate"), "{logs}");
        assert!(!logs.contains("status=") && !logs.contains("private-tls-query"), "{logs}");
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
            fallback: Some((fallback, url)),
            route: Some((crate::network_connection::Mode::Auto, true)),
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

        let response = runtime()
            .block_on(send_attempts(
                request,
                root.path(),
                Some((Module::Auth, None)),
                Some(RetryPolicy::READ),
                Some(&new_request_id()),
            ))
            .unwrap();

        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(server.join().unwrap().len(), 1);
        let logs = diagnostics::snapshot(root.path(), 0);
        let lines = logs["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 4);
        assert!(lines[1].as_str().unwrap().contains("code=NETWORK_CONNECT"));
        assert!(lines[1].as_str().unwrap().contains("mode=auto route=direct"));
        assert!(lines[3].as_str().unwrap().contains("mode=auto route=fallback_system"));
        assert_ne!(
            request_id_of(lines[0].as_str().unwrap()),
            request_id_of(lines[2].as_str().unwrap())
        );
        http_client::forget_proxy_route(root.path());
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
            let mut request = request_with_proxy_fallback(
                reqwest::Method::POST,
                url,
                proxy.local_addr().unwrap(),
            );
            request.first = request.first.timeout(Duration::from_millis(400));
            let server = tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = [0; 1024];
                assert!(stream.read(&mut bytes).await.unwrap() > 0);
                // The server received the request but never replies.
                std::future::pending::<()>().await;
            });
            let error = send_attempts(request, root.path(), None, None, None)
                .await
                .unwrap_err();
            assert!(error.is_timeout() && !error.is_connect());
            server.abort();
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
