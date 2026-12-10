//! Process-wide HTTP clients for Devify.
//!
//! A `reqwest::Client` owns its connection pool, so building one per command pays
//! a fresh DNS lookup, TCP handshake and TLS handshake for every request — the
//! tasks page alone polls every 2–30 s. Each traffic profile shares its
//! connection pools across commands, one per connection route.
//!
//! The profiles differ in timeout or redirect policy:
//!
//! - [`api`] — ordinary JSON calls; redirects keep reqwest's default policy.
//! - [`strict`] — calls that carry a bearer token or a one-time code; a 3xx is
//!   reported to the caller instead of silently forwarding credentials elsewhere.
//! - [`upload`] — whole-package uploads and multipart feedback, which need the
//!   same redirect rule but may legitimately run for minutes.
//! - [`browser_auth`] — strict, with a fresh proxy snapshot for each browser sign-in.

use crate::network_connection::{self, Mode};
use crate::settings::OFFICIAL_API_BASE;
use hyper_util::client::proxy::matcher::Matcher;
use reqwest::{Client, IntoUrl, Method, Proxy, RequestBuilder, Url};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A wrong LAN address must fail the login screen quickly instead of leaving it
/// spinning until the kernel gives up.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const OFFICIAL_BROWSER_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Deadline for ordinary API calls. Also the upper bound of one retry attempt.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Chat uploads carry a whole batch and can take much longer than a JSON call.
pub const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
/// Keep below the reverse proxy's idle limit (nginx defaults to 75 s) so a pooled
/// socket is never reused after the server has already closed it.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// A page can issue a handful of concurrent reads; each needs its own socket
/// because HTTP/1.1 cannot multiplex.
const POOL_MAX_IDLE_PER_HOST: usize = 8;
/// Detect a dead peer while a socket sits idle instead of at the next request.
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);

enum ProxyConfig {
    Automatic,
    Direct,
    Explicit(Proxy),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProxyUse {
    None,
    Http,
    Https,
    Unknown,
}

impl ProxyUse {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Http => "http",
            Self::Https => "https",
            Self::Unknown => "unknown",
        }
    }
}

fn build(
    connect_timeout: Duration,
    request_timeout: Duration,
    follows_redirects: bool,
    proxy: ProxyConfig,
) -> Client {
    let redirect = if follows_redirects {
        reqwest::redirect::Policy::default()
    } else {
        reqwest::redirect::Policy::none()
    };
    let builder = Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .redirect(redirect)
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .pool_max_idle_per_host(POOL_MAX_IDLE_PER_HOST)
        .tcp_keepalive(TCP_KEEPALIVE);
    let builder = match proxy {
        ProxyConfig::Automatic => builder,
        ProxyConfig::Direct => builder.no_proxy(),
        ProxyConfig::Explicit(proxy) => builder.proxy(proxy),
    };
    builder.build().expect("initialize Devify HTTP client")
}

/// Reuse reqwest's matcher, and apply the very same match that diagnostics will report.
fn browser_proxy(matcher: &Matcher, url: &Url) -> Option<(ProxyUse, ProxyConfig)> {
    let destination = url.as_str().parse().ok()?;
    let Some(matched) = matcher.intercept(&destination) else {
        return Some((ProxyUse::None, ProxyConfig::Direct));
    };
    let endpoint = matched.uri();
    let transport = match endpoint.scheme_str()? {
        "http" => ProxyUse::Http,
        "https" => ProxyUse::Https,
        // shortcut: only HTTP(S) can be traced here; extend the adapter if other proxy types are supported.
        _ => return None,
    };
    let endpoint_url = Url::parse(&endpoint.to_string()).ok()?;
    if !endpoint_url.host_str()?.eq_ignore_ascii_case(endpoint.host()?) {
        return None; // Don't change the destination if the two URL parsers disagree.
    }
    let mut proxy = Proxy::all(endpoint_url).ok()?;
    if let Some(auth) = matched.basic_auth() {
        proxy = proxy.custom_http_auth(auth.clone());
    }
    Some((transport, ProxyConfig::Explicit(proxy)))
}

struct SystemClient {
    matcher: Option<Matcher>,
    // One cached route is enough for config and token exchange to the same service.
    pool: Option<((ProxyUse, bool), Client)>,
}

pub(crate) struct DevifyClient {
    system: Mutex<Option<SystemClient>>,
    direct: Client,
    connect_timeout: Duration,
    timeout: Duration,
    follows_redirects: bool,
    observe_proxy: bool,
}

impl DevifyClient {
    fn new(connect_timeout: Duration, timeout: Duration, follows_redirects: bool) -> Self {
        Self {
            system: Mutex::new(None),
            direct: build(connect_timeout, timeout, follows_redirects, ProxyConfig::Direct),
            connect_timeout,
            timeout,
            follows_redirects,
            observe_proxy: false,
        }
    }

    fn system_client(&self, url: &Url) -> (Client, ProxyUse) {
        let mut system = self
            .system
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let system = system.get_or_insert_with(|| SystemClient {
            // Explicit proxies are only used on strict profiles; a redirect must be re-matched.
            matcher: (self.observe_proxy && !self.follows_redirects).then(Matcher::from_system),
            pool: None,
        });
        let (proxy_use, config) = system.matcher.as_ref()
            .and_then(|matcher| browser_proxy(matcher, url))
            .unwrap_or((ProxyUse::Unknown, ProxyConfig::Automatic));
        // The system matcher can select different endpoints or credentials for HTTP and HTTPS.
        let key = (proxy_use, matches!(&config, ProxyConfig::Explicit(_)) && url.scheme() == "https");
        if let Some((cached, client)) = &system.pool {
            if *cached == key {
                return (client.clone(), proxy_use);
            }
        }
        let client = build(self.connect_timeout, self.timeout, self.follows_redirects, config);
        system.pool = Some((key, client.clone()));
        (client, proxy_use)
    }

    pub(crate) fn refresh_system_proxy(&self) {
        // Reqwest reads proxy settings at client construction, not at request time.
        *self.system.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }

    pub fn request(&'static self, method: Method, url: impl IntoUrl) -> DevifyRequest {
        DevifyRequest {
            client: self,
            builder: self.direct.request(method, url),
        }
    }

    pub fn get(&'static self, url: impl IntoUrl) -> DevifyRequest {
        self.request(Method::GET, url)
    }

    pub fn post(&'static self, url: impl IntoUrl) -> DevifyRequest {
        self.request(Method::POST, url)
    }

    pub fn put(&'static self, url: impl IntoUrl) -> DevifyRequest {
        self.request(Method::PUT, url)
    }

    pub fn delete(&'static self, url: impl IntoUrl) -> DevifyRequest {
        self.request(Method::DELETE, url)
    }
}

pub(crate) struct DevifyRequest {
    client: &'static DevifyClient,
    builder: RequestBuilder,
}

impl DevifyRequest {
    pub fn bearer_auth(mut self, token: impl std::fmt::Display) -> Self {
        self.builder = self.builder.bearer_auth(token);
        self
    }

    pub fn json(mut self, body: &(impl serde::Serialize + ?Sized)) -> Self {
        self.builder = self.builder.json(body);
        self
    }

    pub fn query(mut self, query: &(impl serde::Serialize + ?Sized)) -> Self {
        self.builder = self.builder.query(query);
        self
    }

    pub fn header(mut self, name: reqwest::header::HeaderName, value: &str) -> Self {
        self.builder = self.builder.header(name, value);
        self
    }

    pub fn multipart(mut self, form: reqwest::multipart::Form) -> Self {
        self.builder = self.builder.multipart(form);
        self
    }

    pub fn try_clone(&self) -> Option<Self> {
        Some(Self {
            client: self.client,
            builder: self.builder.try_clone()?,
        })
    }

    pub(crate) fn prepare(self, root: &Path) -> Result<PreparedRequest, reqwest::Error> {
        let request = self.builder.build()?;
        // An unreadable preference must not silently bypass a configured proxy.
        let mode = network_connection::load(root).unwrap_or(Mode::SystemProxy);
        let route = choose_route(mode, request.url(), proxy_route_recent(root));
        let use_direct = route != Route::System;
        // A write on a redirect-following client may already have reached the
        // original URL when the redirected connection fails.
        let can_fallback = route == Route::DirectThenSystem
            && (!self.client.follows_redirects
                || matches!(*request.method(), Method::GET | Method::HEAD));
        let fallback = can_fallback
            .then(|| request.try_clone())
            .flatten()
            .map(|request| {
                let url = request.url().clone();
                let (client, proxy) = self.client.system_client(&url);
                (RequestBuilder::from_parts(client, request), url, proxy)
            });
        let (client, first_proxy) = if use_direct {
            (self.client.direct.clone(), ProxyUse::None)
        } else {
            self.client.system_client(request.url())
        };
        Ok(PreparedRequest {
            first: RequestBuilder::from_parts(client, request),
            first_proxy,
            fallback,
            mode,
            system_first: !use_direct,
        })
    }
}

pub(crate) struct PreparedRequest {
    pub first: RequestBuilder,
    pub first_proxy: ProxyUse,
    pub fallback: Option<(RequestBuilder, Url, ProxyUse)>,
    pub mode: Mode,
    pub system_first: bool,
}

#[derive(Debug, Eq, PartialEq)]
enum Route {
    System,
    Direct,
    DirectThenSystem,
}

fn choose_route(mode: Mode, url: &Url, recent_proxy: bool) -> Route {
    match mode {
        Mode::Direct => Route::Direct,
        Mode::Auto if !recent_proxy && url[..url::Position::BeforePath] == *OFFICIAL_API_BASE => {
            Route::DirectThenSystem
        }
        Mode::Auto | Mode::SystemProxy => Route::System,
    }
}

// Give multipart requests (which cannot be cloned) the known working route
// during a sequence of calls, and periodically test direct connectivity again.
const PROXY_ROUTE_TTL: Duration = Duration::from_secs(60);
static RECENT_PROXY: Mutex<Option<(PathBuf, Instant)>> = Mutex::new(None);

fn proxy_route_recent(root: &Path) -> bool {
    RECENT_PROXY.lock().is_ok_and(|route| {
        route
            .as_ref()
            .is_some_and(|(path, seen)| path == root && seen.elapsed() < PROXY_ROUTE_TTL)
    })
}

pub(crate) fn remember_proxy_route(root: &Path) {
    if let Ok(mut route) = RECENT_PROXY.lock() {
        *route = Some((root.to_owned(), Instant::now()));
    }
}

pub(crate) fn forget_proxy_route(root: &Path) {
    if let Ok(mut route) = RECENT_PROXY.lock() {
        if route.as_ref().is_some_and(|(path, _)| path == root) {
            *route = None;
        }
    }
}

static API: OnceLock<DevifyClient> = OnceLock::new();
static STRICT: OnceLock<DevifyClient> = OnceLock::new();
static UPLOAD: OnceLock<DevifyClient> = OnceLock::new();
static BROWSER_AUTH_OFFICIAL: OnceLock<DevifyClient> = OnceLock::new();
static BROWSER_AUTH_SELF_HOSTED: OnceLock<DevifyClient> = OnceLock::new();

pub(crate) fn connection_mode_changed(root: &Path) {
    forget_proxy_route(root);
    // Reqwest snapshots the system proxy when creating a client. Refresh that
    // snapshot after a change in the desktop app's connection preference.
    for client in [
        API.get(),
        STRICT.get(),
        UPLOAD.get(),
        BROWSER_AUTH_OFFICIAL.get(),
        BROWSER_AUTH_SELF_HOSTED.get(),
    ]
    .into_iter()
    .flatten()
    {
        client.refresh_system_proxy();
    }
}

/// Ordinary JSON API calls. Redirects follow reqwest's default policy.
pub fn api() -> &'static DevifyClient {
    API.get_or_init(|| DevifyClient::new(CONNECT_TIMEOUT, REQUEST_TIMEOUT, true))
}

/// Requests carrying a bearer token or a one-time code: a redirect must be
/// reported to the caller rather than replayed against another host.
pub fn strict() -> &'static DevifyClient {
    STRICT.get_or_init(|| DevifyClient::new(CONNECT_TIMEOUT, REQUEST_TIMEOUT, false))
}

/// Whole-package uploads and multipart feedback: same redirect rule, long deadline.
pub fn upload() -> &'static DevifyClient {
    UPLOAD.get_or_init(|| DevifyClient::new(CONNECT_TIMEOUT, UPLOAD_TIMEOUT, false))
}

/// The official sign-in endpoint can incur a slow proxy tunnel and TLS handshake.
pub(crate) fn browser_auth(base: &str) -> &'static DevifyClient {
    let (slot, timeout) = if base == OFFICIAL_API_BASE {
        (&BROWSER_AUTH_OFFICIAL, OFFICIAL_BROWSER_CONNECT_TIMEOUT)
    } else {
        (&BROWSER_AUTH_SELF_HOSTED, CONNECT_TIMEOUT)
    };
    slot.get_or_init(|| DevifyClient {
        observe_proxy: true,
        ..DevifyClient::new(timeout, REQUEST_TIMEOUT, false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_profile_hands_out_one_shared_client() {
        // Cloning a `Client` bumps one `Arc`; a second pool would defeat the point.
        assert!(std::ptr::eq(api(), api()));
        assert!(std::ptr::eq(strict(), strict()));
        assert!(std::ptr::eq(upload(), upload()));
        assert!(!std::ptr::eq(api(), strict()));
        assert!(!std::ptr::eq(strict(), upload()));
    }

    #[test]
    fn uploads_get_a_longer_deadline_than_json_calls() {
        assert!(UPLOAD_TIMEOUT > REQUEST_TIMEOUT);
        assert!(POOL_IDLE_TIMEOUT < Duration::from_secs(75));
    }

    #[test]
    fn browser_sign_in_uses_separate_strict_clients_and_refreshes_only_its_proxy_pool() {
        let destination = Url::parse(OFFICIAL_API_BASE).unwrap();
        let official = browser_auth(OFFICIAL_API_BASE);
        let local = browser_auth("http://127.0.0.1:7000");
        assert_eq!(official.connect_timeout, Duration::from_secs(10));
        assert_eq!(local.connect_timeout, Duration::from_secs(5));
        assert_eq!(strict().connect_timeout, Duration::from_secs(5));
        assert!(!official.follows_redirects && !local.follows_redirects);
        assert!(!std::ptr::eq(official, strict()) && !std::ptr::eq(local, strict()));

        official.system_client(&destination);
        local.system_client(&destination);
        strict().system_client(&destination);
        official.refresh_system_proxy();
        assert!(official.system.lock().unwrap().is_none());
        assert!(local.system.lock().unwrap().is_some());
        assert!(strict().system.lock().unwrap().is_some());
        official.system_client(&destination);
        let root = tempfile::tempdir().unwrap();
        connection_mode_changed(root.path());
        assert!(official.system.lock().unwrap().is_none());
        assert!(local.system.lock().unwrap().is_none());
    }

    #[test]
    fn browser_proxy_match_routes_the_request_and_preserves_per_scheme_auth_and_no_proxy() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = proxy.local_addr().unwrap();
            let origin_url = format!("http://{}/config", origin.local_addr().unwrap());
            let matcher = Matcher::builder()
                .http(format!("http://http:secret@{address}"))
                .https(format!("http://tunnel:secret@{address}"))
                .no("127.0.0.1")
                .build();
            let client = browser_auth("http://127.0.0.2");
            *client.system.lock().unwrap() = Some(SystemClient { matcher: Some(matcher), pool: None });
            let root = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join("network-connection.json"), r#""system_proxy""#).unwrap();

            for (url, socket, request_line, proxy_auth) in [
                ("http://127.0.0.2/config", &proxy, "GET http://127.0.0.2/config", Some("Basic aHR0cDpzZWNyZXQ=")),
                ("https://127.0.0.2/config", &proxy, "CONNECT 127.0.0.2:443", Some("Basic dHVubmVsOnNlY3JldA==")),
                (origin_url.as_str(), &origin, "GET /config", None),
            ] {
                let request = client.get(url).prepare(root.path()).unwrap();
                assert_eq!(request.first_proxy, if proxy_auth.is_some() { ProxyUse::Http } else { ProxyUse::None });
                let mock = async {
                    let (stream, _) = socket.accept().await.unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    assert!(line.starts_with(request_line));
                    let mut seen_auth = None;
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':') {
                            if name.eq_ignore_ascii_case("proxy-authorization") {
                                seen_auth = Some(value.trim().to_string());
                            }
                        }
                    }
                    assert_eq!(seen_auth.as_deref(), proxy_auth);
                    let status = if url.starts_with("https:") { "407 Proxy Authentication Required" } else { "200 OK" };
                    reader.get_mut().write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                };
                let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                    tokio::join!(request.first.send(), mock)
                }).await.expect("the request must reach the selected endpoint");
                if url.starts_with("https:") {
                    assert!(result.unwrap_err().is_connect());
                } else {
                    assert!(result.unwrap().status().is_success());
                }
            }
            client.refresh_system_proxy();
        });
    }

    #[test]
    fn auto_routes_only_the_official_https_origin_directly() {
        let official = Url::parse("https://app.aimychats.com/api/v1/auth/desktop/config").unwrap();
        assert_eq!(
            choose_route(Mode::Auto, &official, false),
            Route::DirectThenSystem
        );
        assert_eq!(choose_route(Mode::Auto, &official, true), Route::System);
        assert_eq!(
            choose_route(Mode::SystemProxy, &official, false),
            Route::System
        );
        for address in [
            "https://app.aimychats.com:444/",
            "http://app.aimychats.com/",
            "https://app.aimychats.com.example.org/",
            "http://127.0.0.1:7000/",
        ] {
            let url = Url::parse(address).unwrap();
            assert_eq!(choose_route(Mode::Auto, &url, false), Route::System);
            assert_eq!(choose_route(Mode::Direct, &url, false), Route::Direct);
        }
    }
}
