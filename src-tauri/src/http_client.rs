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
use reqwest::{Client, ClientBuilder, IntoUrl, Method, RequestBuilder, Url};
use std::ffi::OsString;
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

#[derive(Default, Eq, PartialEq)]
struct SystemProxyInputs {
    environment: [Option<OsString>; 8],
    cgi: bool,
    #[cfg(target_os = "macos")]
    macos: Option<MacProxyInputs>,
    #[cfg(test)]
    fixture: Option<tests::ProxyFixture>,
}

impl SystemProxyInputs {
    fn current() -> Self {
        #[cfg(test)]
        if let Some(fixture) = tests::PROXY_FIXTURE.with_borrow(Clone::clone) {
            return Self {
                fixture: Some(fixture),
                ..Self::default()
            };
        }
        Self {
            environment: [
                "HTTP_PROXY",
                "http_proxy",
                "HTTPS_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "all_proxy",
                "NO_PROXY",
                "no_proxy",
            ]
            .map(std::env::var_os),
            cgi: std::env::var_os("REQUEST_METHOD").is_some(),
            #[cfg(target_os = "macos")]
            macos: macos_proxy_inputs(),
            #[cfg(test)]
            fixture: None,
        }
    }

    fn matcher(&self) -> Matcher {
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            return fixture.matcher();
        }
        Matcher::from_system()
    }

    fn configure(&self, builder: ClientBuilder) -> ClientBuilder {
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            return fixture.configure(builder);
        }
        // Let Reqwest keep matching each redirect, including its exclusions and auth.
        builder
    }
}

#[cfg(target_os = "macos")]
type MacProxyInputs = [(Option<i32>, Option<String>, Option<i32>); 2];

#[cfg(target_os = "macos")]
fn macos_proxy_inputs() -> Option<MacProxyInputs> {
    use system_configuration::core_foundation::{number::CFNumber, string::CFString};
    use system_configuration::dynamic_store::SCDynamicStoreBuilder;
    use system_configuration::sys::schema_definitions::{
        kSCPropNetProxiesHTTPEnable, kSCPropNetProxiesHTTPPort, kSCPropNetProxiesHTTPProxy,
        kSCPropNetProxiesHTTPSEnable, kSCPropNetProxiesHTTPSPort, kSCPropNetProxiesHTTPSProxy,
    };

    // These are the macOS fields read by the current Reqwest/Hyper matcher, not a new routing policy.
    let proxies = SCDynamicStoreBuilder::new("AIMyChats")
        .build()?
        .get_proxies()?;
    let keys = unsafe {
        [
            (
                kSCPropNetProxiesHTTPEnable,
                kSCPropNetProxiesHTTPProxy,
                kSCPropNetProxiesHTTPPort,
            ),
            (
                kSCPropNetProxiesHTTPSEnable,
                kSCPropNetProxiesHTTPSProxy,
                kSCPropNetProxiesHTTPSPort,
            ),
        ]
    };
    Some(keys.map(|(enabled, host, port)| {
        let number = |key| {
            proxies
                .find(key)
                .and_then(|v| v.downcast::<CFNumber>())?
                .to_i32()
        };
        let host = proxies
            .find(host)
            .and_then(|v| v.downcast::<CFString>())
            .map(|v| v.to_string());
        (number(enabled), host, number(port))
    }))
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
    proxy: Option<&SystemProxyInputs>,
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
        Some(inputs) => inputs.configure(builder),
        None => builder.no_proxy(),
    };
    builder.build().expect("initialize Devify HTTP client")
}

/// Only diagnose the official service through a local, unauthenticated HTTP
/// proxy. Other proxy types and credentials remain entirely with Reqwest.
pub(crate) fn local_probe_proxy() -> Option<hyper::Uri> {
    let destination = OFFICIAL_API_BASE.parse().ok()?;
    let matched = SystemProxyInputs::current()
        .matcher()
        .intercept(&destination)?;
    let uri = matched.uri();
    if uri.scheme_str() != Some("http")
        || matched.basic_auth().is_some()
        || matched.raw_auth().is_some()
        || !matches!(uri.host()?, "127.0.0.1" | "[::1]" | "localhost")
    {
        return None;
    }
    Some(uri.clone())
}

fn proxy_use(matcher: &Matcher, url: &Url) -> ProxyUse {
    let Ok(destination) = url[..url::Position::BeforePath].parse() else {
        return ProxyUse::Unknown;
    };
    let Some(matched) = matcher.intercept(&destination) else {
        return ProxyUse::None;
    };
    match matched.uri().scheme_str() {
        Some("http") => ProxyUse::Http,
        Some("https") => ProxyUse::Https,
        _ => ProxyUse::Unknown,
    }
}

pub(crate) struct SystemClient {
    installed: Instant,
    generation: u64,
    matcher: Matcher,
    client: Client,
}

pub(crate) struct DevifyClient {
    system: Mutex<Option<SystemClient>>,
    direct: Mutex<Option<Client>>,
    connect_timeout: Duration,
    timeout: Duration,
    follows_redirects: bool,
}

impl DevifyClient {
    fn new(connect_timeout: Duration, timeout: Duration, follows_redirects: bool) -> Self {
        Self {
            system: Mutex::new(None),
            direct: Mutex::new(None),
            connect_timeout,
            timeout,
            follows_redirects,
        }
    }

    fn direct_client(&self) -> Client {
        self.direct
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(|| {
                build(
                    self.connect_timeout,
                    self.timeout,
                    self.follows_redirects,
                    None,
                )
            })
            .clone()
    }

    fn system_client(&self, url: &Url, state: &SystemProxyState) -> (Client, ProxyUse) {
        let mut system = self
            .system
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let current = system.get_or_insert_with(|| self.build_system_client(state));
        if current.generation != state.generation {
            // Request builders and responses already using the old client keep their own handles.
            *current = self.build_system_client(state);
        }
        (current.client.clone(), proxy_use(&current.matcher, url))
    }

    fn build_system_client(&self, state: &SystemProxyState) -> SystemClient {
        let inputs = state
            .inputs
            .as_ref()
            .expect("observe proxy before choosing a pool");
        SystemClient {
            installed: Instant::now(),
            generation: state.generation,
            matcher: inputs.matcher(),
            client: build(
                self.connect_timeout,
                self.timeout,
                self.follows_redirects,
                Some(inputs),
            ),
        }
    }

    /// A delayed read must not reuse the socket that triggered it or send
    /// credentials through a proxy selected after the original request.
    pub(crate) fn fresh_proxy_read(
        &self,
        builder: RequestBuilder,
        generation: u64,
        expected: ProxyUse,
    ) -> Option<(RequestBuilder, SystemClient)> {
        let request = builder.build().ok()?;
        let mut state = SYSTEM_PROXY.lock().ok()?;
        state.observe();
        if state.generation != generation {
            return None;
        }
        let fresh = self.build_system_client(&state);
        if proxy_use(&fresh.matcher, request.url()) != expected {
            return None;
        }
        let builder = RequestBuilder::from_parts(fresh.client.clone(), request);
        Some((builder, fresh))
    }

    // A losing backup must never evict working sockets. Do not undo a
    // settings refresh or a concurrent winner from the same generation.
    pub(crate) fn promote_proxy(&self, mut winner: SystemClient, started: Instant) {
        let Ok(mut state) = SYSTEM_PROXY.lock() else {
            return;
        };
        state.observe();
        if state.generation != winner.generation {
            return;
        }
        let Ok(mut pool) = self.system.lock() else {
            return;
        };
        if pool
            .as_ref()
            .is_some_and(|current| current.installed <= started)
        {
            winner.installed = Instant::now();
            *pool = Some(winner);
        }
    }

    pub(crate) fn refresh_system_proxy(&self) {
        // Reqwest reads proxy settings at client construction, not at request time.
        *self
            .system
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    pub fn request(&'static self, method: Method, url: impl IntoUrl) -> DevifyRequest {
        DevifyRequest {
            client: self,
            builder: self.direct_client().request(method, url),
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

    pub(crate) fn json_bytes(mut self, bytes: Vec<u8>) -> Self {
        self.builder = self.builder.header(reqwest::header::CONTENT_TYPE, "application/json").body(bytes);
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
        let state = (mode != Mode::Direct).then(|| {
            let mut state = SYSTEM_PROXY
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.observe();
            state
        });
        let recent = state
            .as_ref()
            .and_then(|state| state.recent.as_ref())
            .is_some_and(|route| {
                route.root == root && route.proxy && route.seen.elapsed() < PROXY_ROUTE_TTL
            });
        let route = choose_route(mode, request.url(), recent);
        let use_direct = matches!(route, Route::Direct | Route::DirectThenSystem);
        let read_only = matches!(*request.method(), Method::GET | Method::HEAD);
        let follows_redirects = self.client.follows_redirects;
        // A write on a redirect-following client may already have reached the
        // original URL when the redirected connection fails.
        let can_fallback = match route {
            Route::DirectThenSystem => !follows_redirects || read_only,
            Route::SystemThenDirect => read_only,
            _ => false,
        };
        let fallback = can_fallback
            .then(|| request.try_clone())
            .flatten()
            .and_then(|request| {
                let url = request.url().clone();
                if route == Route::SystemThenDirect {
                    return Some((
                        RequestBuilder::from_parts(self.client.direct_client(), request),
                        url,
                        ProxyUse::None,
                    ));
                }
                let (client, proxy) = self.client.system_client(&url, state.as_ref()?);
                // With no matched proxy, both routes would use the same connection path.
                matches!(proxy, ProxyUse::Http | ProxyUse::Https)
                    .then(|| (RequestBuilder::from_parts(client, request), url, proxy))
            });
        let (client, first_proxy) = if use_direct {
            (self.client.direct_client(), ProxyUse::None)
        } else {
            self.client
                .system_client(request.url(), state.as_ref().expect("system route"))
        };
        let page_profile = (request.method() == Method::GET
            && request.body().is_none()
            && crate::devify_http::is_page_read(request.url().path()))
        .then_some(self.client);
        Ok(PreparedRequest {
            page_profile,
            first: RequestBuilder::from_parts(client, request),
            first_proxy,
            fallback,
            mode,
            system_first: !use_direct,
            proxy_generation: state.as_ref().map(|state| state.generation),
            read_only,
            follows_redirects,
        })
    }
}

pub(crate) struct PreparedRequest {
    pub page_profile: Option<&'static DevifyClient>,
    pub first: RequestBuilder,
    pub first_proxy: ProxyUse,
    pub fallback: Option<(RequestBuilder, Url, ProxyUse)>,
    pub mode: Mode,
    pub system_first: bool,
    pub proxy_generation: Option<u64>,
    pub read_only: bool,
    pub follows_redirects: bool,
}

#[derive(Debug, Eq, PartialEq)]
enum Route {
    System,
    Direct,
    DirectThenSystem,
    SystemThenDirect,
}

fn choose_route(mode: Mode, url: &Url, recent_proxy: bool) -> Route {
    match mode {
        Mode::Direct => Route::Direct,
        Mode::Auto if url[..url::Position::BeforePath] == *OFFICIAL_API_BASE => {
            if recent_proxy {
                Route::SystemThenDirect
            } else {
                Route::DirectThenSystem
            }
        }
        Mode::Auto | Mode::SystemProxy => Route::System,
    }
}

// Give multipart requests (which cannot be cloned) the known working route
// during a sequence of calls, and periodically test direct connectivity again.
const PROXY_ROUTE_TTL: Duration = Duration::from_secs(60);

struct RoutePreference {
    root: PathBuf,
    seen: Instant,
    proxy: bool,
}

struct SystemProxyState {
    inputs: Option<SystemProxyInputs>,
    generation: u64,
    recent: Option<RoutePreference>,
}

static SYSTEM_PROXY: Mutex<SystemProxyState> = Mutex::new(SystemProxyState {
    inputs: None,
    generation: 0,
    recent: None,
});

impl SystemProxyState {
    fn observe(&mut self) {
        let inputs = SystemProxyInputs::current();
        if self.inputs.as_ref() != Some(&inputs) {
            self.inputs = Some(inputs);
            self.generation += 1;
            self.recent = None;
        }
    }
}

pub(crate) fn proxy_generation_matches(generation: u64) -> bool {
    let Ok(mut state) = SYSTEM_PROXY.lock() else {
        return false;
    };
    state.observe();
    state.generation == generation
}

/// Direct is the default. Keep a timestamp even for direct wins so a late
/// proxy response from an older request cannot reverse a successful switch.
pub(crate) fn remember_route(root: &Path, generation: u64, started: Instant, proxy: bool) {
    let mut state = SYSTEM_PROXY.lock().unwrap_or_else(|e| e.into_inner());
    if state.inputs.is_none() || state.generation != generation {
        return;
    }
    if proxy
        && state
            .recent
            .as_ref()
            .is_some_and(|r| r.root == root && !r.proxy && r.seen > started)
    {
        return;
    }
    state.recent = Some(RoutePreference {
        root: root.to_owned(),
        seen: Instant::now(),
        proxy,
    });
}

static API: OnceLock<DevifyClient> = OnceLock::new();
static STRICT: OnceLock<DevifyClient> = OnceLock::new();
static UPLOAD: OnceLock<DevifyClient> = OnceLock::new();
static BROWSER_AUTH_OFFICIAL: OnceLock<DevifyClient> = OnceLock::new();
static BROWSER_AUTH_SELF_HOSTED: OnceLock<DevifyClient> = OnceLock::new();

pub(crate) fn connection_mode_changed() {
    let mut state = SYSTEM_PROXY
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    // Only replace handles for future requests. In-flight transfers own their pools.
    for slot in [
        &API,
        &STRICT,
        &UPLOAD,
        &BROWSER_AUTH_OFFICIAL,
        &BROWSER_AUTH_SELF_HOSTED,
    ] {
        if let Some(client) = slot.get() {
            *client.direct.lock().unwrap_or_else(|e| e.into_inner()) = None;
            client.refresh_system_proxy();
        }
    }
    state.inputs = None;
    state.recent = None;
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
    slot.get_or_init(|| DevifyClient::new(timeout, REQUEST_TIMEOUT, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        devify_http::{RequestTrace, RetryPolicy},
        diagnostics,
    };
    use std::cell::RefCell;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    // Per-test injection avoids changing the process environment or macOS network settings.
    #[derive(Clone, Default, Eq, PartialEq)]
    pub(super) struct ProxyFixture {
        http: String,
        https: String,
        no_proxy: String,
    }

    thread_local! {
        pub(super) static PROXY_FIXTURE: RefCell<Option<ProxyFixture>> = const { RefCell::new(None) };
    }

    impl ProxyFixture {
        pub(super) fn matcher(&self) -> Matcher {
            Matcher::builder()
                .http(self.http.as_str())
                .https(self.https.as_str())
                .no(self.no_proxy.as_str())
                .build()
        }

        pub(super) fn configure(&self, mut builder: ClientBuilder) -> ClientBuilder {
            builder = builder.no_proxy();
            for proxy in [
                (!self.http.is_empty()).then(|| reqwest::Proxy::http(&self.http)),
                (!self.https.is_empty()).then(|| reqwest::Proxy::https(&self.https)),
            ]
            .into_iter()
            .flatten()
            {
                builder = builder.proxy(
                    proxy
                        .unwrap()
                        .no_proxy(reqwest::NoProxy::from_string(&self.no_proxy)),
                );
            }
            builder
        }
    }

    fn set_proxy(fixture: ProxyFixture) {
        PROXY_FIXTURE.replace(Some(fixture));
    }

    #[test]
    fn system_probe_reports_a_stalled_local_tls_handshake_within_budget() {
        use crate::network_connection::{probe, ConnectionCheck};
        let root = test_root("system_proxy");
        runtime().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            set_proxy(ProxyFixture {
                https: format!("http://{}", listener.local_addr().unwrap()),
                ..Default::default()
            });
            let server = async {
                let mut held = Vec::new();
                for _ in 0..2 {
                    let mut socket =
                        accept_request(&listener, "CONNECT app.aimychats.com:443").await;
                    socket
                        .get_mut()
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .await
                        .unwrap();
                    assert_eq!(socket.read_u8().await.unwrap(), 22);
                    held.push(socket);
                }
                held
            };
            let (result, _) = tokio::time::timeout(Duration::from_secs(6), async {
                tokio::join!(probe(root.path(), OFFICIAL_API_BASE), server)
            })
            .await
            .unwrap();
            assert_eq!(result, ConnectionCheck::TlsTimeout);
        });
    }

    #[test]
    fn healthy_pool_survives_age_and_only_a_current_winner_can_replace_it() {
        let root = test_root("system_proxy");
        let configure = |port| {
            set_proxy(ProxyFixture {
                http: format!("http://127.0.0.1:{port}"),
                ..Default::default()
            })
        };
        configure(7897);
        let url = "http://service.invalid/api/v1/spaces";
        let prepared = api().get(url).prepare(root.path()).unwrap();
        let generation = prepared.proxy_generation.unwrap();
        let pool = &api().system;
        pool.lock().unwrap().as_mut().unwrap().installed -= Duration::from_secs(90);
        let original = pool.lock().unwrap().as_ref().unwrap().installed;
        let next = api().get(url).prepare(root.path()).unwrap();
        assert_eq!(next.proxy_generation, Some(generation));
        let installed = || pool.lock().unwrap().as_ref().unwrap().installed;
        assert_eq!(installed(), original);
        let started = Instant::now();
        let candidate = || {
            api()
                .fresh_proxy_read(next.first.try_clone().unwrap(), generation, ProxyUse::Http)
                .unwrap()
                .1
        };
        let late = candidate();
        let winner = candidate();
        assert_eq!(installed(), original);
        api().promote_proxy(winner, started);
        let promoted = installed();
        assert!(promoted > original);
        api().promote_proxy(late, started);
        assert_eq!(installed(), promoted);
        let stale = candidate();
        assert!(api()
            .post(url)
            .prepare(root.path())
            .unwrap()
            .page_profile
            .is_none());
        assert!(api()
            .get(url)
            .json(&true)
            .prepare(root.path())
            .unwrap()
            .page_profile
            .is_none());
        configure(7898);
        api().promote_proxy(stale, Instant::now());
        assert_eq!(installed(), promoted);
        assert!(api()
            .fresh_proxy_read(next.first, generation, ProxyUse::Http)
            .is_none());
    }

    #[test]
    fn report_body_can_finish_after_first_route_header_deadline() {
        let root = test_root("system_proxy");
        runtime().block_on(async {
            let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
            set_proxy(ProxyFixture {
                http: format!("http://{}", proxy.local_addr().unwrap()),
                ..Default::default()
            });
            let url = "http://service.invalid/api/v1/spaces/7/reports";
            let server = async {
                let mut stream = accept_request(&proxy, &format!("GET {url}")).await;
                stream
                    .get_mut()
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[")
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(5200)).await;
                stream.get_mut().write_all(b"]").await.unwrap();
            };
            let read = async {
                api()
                    .get(url)
                    .send_traced_retrying(root.path(), diagnostics::Module::App, RetryPolicy::READ)
                    .await
                    .unwrap()
                    .bytes()
                    .await
            };
            let (_, body) = tokio::join!(server, read);
            assert_eq!(&body.unwrap()[..], b"[]");
            assert!(!diagnostics::snapshot(root.path(), 0)
                .to_string()
                .contains("attempt=2"));
        });
    }

    #[test]
    fn non_page_read_switches_only_after_header_deadline() {
        let root = test_root("system_proxy");
        runtime().block_on(async {
            let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
            set_proxy(ProxyFixture {
                http: format!("http://{}", proxy.local_addr().unwrap()),
                ..Default::default()
            });
            let url = "http://service.invalid/ordinary";
            let server = async {
                let expected = format!("GET {url}");
                let _stalled = accept_request(&proxy, &expected).await;
                let mut second = accept_request(&proxy, &expected).await;
                reply_ok(&mut second).await;
            };
            let read = api().get(url).send_traced_retrying(
                root.path(),
                diagnostics::Module::App,
                RetryPolicy::READ,
            );
            let start = Instant::now();
            let (_, response) =
                tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(server, read) })
                    .await
                    .unwrap();
            assert!(start.elapsed() >= Duration::from_secs(5));
            assert!(response.unwrap().status().is_success());
        });
    }

    #[test]
    fn losing_backup_keeps_the_original_pool() {
        let root = test_root("system_proxy");
        runtime().block_on(async {
            let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
            set_proxy(ProxyFixture {
                http: format!("http://{}", proxy.local_addr().unwrap()),
                ..Default::default()
            });
            let url = "http://service.invalid/api/v1/spaces";
            let installed = || api().system.lock().unwrap().as_ref().unwrap().installed;
            let server = async {
                let expected = format!("GET {url}");
                let mut first = accept_request(&proxy, &expected).await;
                let original = installed();
                let mut backup = accept_request(&proxy, &expected).await;
                assert_eq!(installed(), original);
                backup
                    .get_mut()
                    .write_all(b"HTTP/1.1 503 Busy\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                reply_ok(&mut first).await;
                original
            };
            let read = api().get(url).send_traced_retrying(
                root.path(),
                diagnostics::Module::App,
                RetryPolicy::READ,
            );
            let (original, response) =
                tokio::time::timeout(Duration::from_secs(4), async { tokio::join!(server, read) })
                    .await
                    .unwrap();
            assert!(response.unwrap().status().is_success());
            assert_eq!(installed(), original);
        });
    }

    #[test]
    fn slow_page_read_uses_another_connection_at_the_same_proxy_port() {
        let root = test_root("system_proxy");
        runtime().block_on(async {
            let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
            set_proxy(ProxyFixture {
                http: format!("http://{}", proxy.local_addr().unwrap()),
                ..Default::default()
            });
            let url = "http://service.invalid/api/v1/spaces/7/events";
            let server = async {
                let _stalled =
                    accept_request(&proxy, "GET http://service.invalid/api/v1/spaces/7/events")
                        .await;
                let mut fresh =
                    accept_request(&proxy, "GET http://service.invalid/api/v1/spaces/7/events")
                        .await;
                reply_ok(&mut fresh).await;
            };
            let read = api().get(url).send_traced_retrying(
                root.path(),
                diagnostics::Module::App,
                RetryPolicy::READ,
            );
            let (_, response) =
                tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(server, read) })
                    .await
                    .expect("a stalled connection should not block the page");
            assert!(response.unwrap().status().is_success());
            let logs = diagnostics::snapshot(root.path(), 0).to_string();
            assert!(logs.contains("attempt=2") && logs.contains("route=fresh_system"));
        });
    }

    #[test]
    fn staged_check_only_accepts_local_plain_proxies_without_credentials() {
        for (proxy, allowed) in [
            ("http://127.0.0.1:7897", true),
            ("http://localhost:7897", true),
            ("http://username:secret@127.0.0.1:7897", false),
            ("https://127.0.0.1:7897", false),
            ("http://proxy.example:7897", false),
        ] {
            set_proxy(ProxyFixture {
                https: proxy.to_string(),
                ..Default::default()
            });
            assert_eq!(local_probe_proxy().is_some(), allowed);
        }
        set_proxy(ProxyFixture {
            https: "http://127.0.0.1:7897".into(),
            no_proxy: "app.aimychats.com".into(),
            ..Default::default()
        });
        assert!(local_probe_proxy().is_none());
    }

    fn test_root(mode: &str) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("network-connection.json"),
            format!("\"{mode}\""),
        )
        .unwrap();
        root
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    async fn accept_request(listener: &TcpListener, expected: &str) -> BufReader<TcpStream> {
        let (stream, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.starts_with(expected), "{line:?}");
        let mut length = 0;
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
            }
        }
        assert!(length <= 4096);
        reader.read_exact(&mut vec![0; length]).await.unwrap();
        reader
    }

    async fn reply_ok(reader: &mut BufReader<TcpStream>) {
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    }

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
        let official = browser_auth(OFFICIAL_API_BASE);
        let local = browser_auth("http://127.0.0.1:7000");
        assert_eq!(official.connect_timeout, Duration::from_secs(10));
        assert_eq!(local.connect_timeout, Duration::from_secs(5));
        assert_eq!(strict().connect_timeout, Duration::from_secs(5));
        assert!(!official.follows_redirects && !local.follows_redirects);
        assert!(!std::ptr::eq(official, strict()) && !std::ptr::eq(local, strict()));

        let root = test_root("system_proxy");
        let prepare = |client: &'static DevifyClient| {
            client
                .get(OFFICIAL_API_BASE)
                .prepare(root.path())
                .unwrap()
                .proxy_generation
        };
        let generation = prepare(official);
        assert_eq!(prepare(local), generation);
        assert_eq!(prepare(strict()), generation);
        official.refresh_system_proxy();
        assert!(official.system.lock().unwrap().is_none());
        assert!(local.system.lock().unwrap().is_some());
        assert!(strict().system.lock().unwrap().is_some());
        assert_eq!(prepare(official), generation);
        connection_mode_changed();
        let new_generation = prepare(official);
        assert_ne!(generation, new_generation);
        assert_eq!(prepare(local), new_generation);
        assert_eq!(prepare(strict()), new_generation);
    }

    #[test]
    fn browser_proxy_match_routes_the_request_and_preserves_per_scheme_auth_and_no_proxy() {
        runtime().block_on(async {
            let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = proxy.local_addr().unwrap();
            let origin_url = format!("http://{}/config", origin.local_addr().unwrap());
            set_proxy(ProxyFixture {
                http: format!("http://http:secret@{address}"),
                https: format!("http://tunnel:secret@{address}"),
                no_proxy: "127.0.0.1".into(),
            });
            let client = browser_auth("http://127.0.0.2");
            let root = test_root("system_proxy");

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
        });
    }

    #[test]
    fn new_reads_refreshes_and_uploads_follow_proxy_switches_without_replaying_inflight_uploads() {
        runtime().block_on(async {
            let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/api/v1/test-route", origin.local_addr().unwrap());
            let root = test_root("system_proxy");
            let form = || reqwest::multipart::Form::new().text("test", "synthetic-attachment");
            let mut old_upload = None;

            for (listener, proxied) in [
                (&origin, false),
                (&proxy_a, true),
                (&proxy_b, true),
                (&origin, false),
            ] {
                let http = if proxied {
                    format!(
                        "http://fixture-user:fixture-secret@{}",
                        listener.local_addr().unwrap()
                    )
                } else {
                    String::new()
                };
                set_proxy(ProxyFixture {
                    http,
                    ..ProxyFixture::default()
                });
                let target = if proxied {
                    url.as_str()
                } else {
                    "/api/v1/test-route"
                };
                for profile in ["api", "refresh", "upload", "browser"] {
                    let flow = crate::devify_http::new_request_id();
                    let browser_flow = diagnostics::flow::id();
                    let mock = async {
                        let method = if profile == "api" || profile == "browser" {
                            "GET"
                        } else {
                            "POST"
                        };
                        let mut reader =
                            accept_request(listener, &format!("{method} {target} ")).await;
                        reply_ok(&mut reader).await;
                    };
                    let request =
                        async {
                            match profile {
                                "api" => {
                                    api()
                                        .get(&url)
                                        .bearer_auth("synthetic-access-token")
                                        .send_traced_retrying(
                                            root.path(),
                                            diagnostics::Module::App,
                                            RetryPolicy::READ,
                                        )
                                        .await
                                }
                                "refresh" => strict()
                                    .post(&url)
                                    .json(&serde_json::json!({"refresh":"synthetic-refresh-token"}))
                                    .send_auth_refresh(root.path(), &flow)
                                    .await,
                                "upload" => {
                                    upload()
                                        .post(&url)
                                        .multipart(form())
                                        .send_traced_hinted(
                                            root.path(),
                                            diagnostics::Module::Upload,
                                            diagnostics::request_hint("POST", &url),
                                        )
                                        .await
                                }
                                "browser" => {
                                    browser_auth(&url)
                                        .get(&url)
                                        .send_browser_auth(
                                            root.path(),
                                            RetryPolicy::READ,
                                            &browser_flow,
                                        )
                                        .await
                                }
                                _ => unreachable!(),
                            }
                        };
                    let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                        tokio::join!(request, mock)
                    })
                    .await
                    .expect("the new request must hit the selected listener");
                    assert_eq!(result.unwrap().status(), reqwest::StatusCode::OK);
                }

                if std::ptr::eq(listener, &proxy_a) {
                    let request = upload()
                        .post(&url)
                        .multipart(form())
                        .prepare(root.path())
                        .unwrap();
                    let handle = tokio::spawn(request.first.send());
                    let reader = tokio::time::timeout(
                        Duration::from_secs(3),
                        accept_request(listener, &format!("POST {url} ")),
                    )
                    .await
                    .unwrap();
                    old_upload = Some((handle, reader));
                } else if std::ptr::eq(listener, &proxy_b) {
                    let (handle, mut reader) = old_upload.take().unwrap();
                    reply_ok(&mut reader).await;
                    let response = tokio::time::timeout(Duration::from_secs(3), handle)
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                    assert_eq!(response.status(), reqwest::StatusCode::OK);
                }
            }

            let snapshot = diagnostics::snapshot(root.path(), 0);
            let successes: Vec<_> = snapshot["lines"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|line| line.contains("status=200"))
                .collect();
            assert_eq!(successes.len(), 16);
            let mut previous = 0;
            for (phase, lines) in successes.chunks_exact(4).enumerate() {
                let proxy = if phase == 1 || phase == 2 {
                    "http"
                } else {
                    "none"
                };
                let generation = |line: &str| {
                    line.split_whitespace()
                        .find_map(|field| field.strip_prefix("proxy_generation="))
                        .unwrap()
                        .parse::<u64>()
                        .unwrap()
                };
                let current = generation(lines[0]);
                assert!(current > previous);
                assert!(lines.iter().all(|line| generation(line) == current
                    && line.contains(&format!("mode=system_proxy route=system proxy={proxy}"))));
                previous = current;
            }
            let logs = snapshot.to_string();
            for secret in [
                "fixture-user",
                "fixture-secret",
                "synthetic-access-token",
                "synthetic-refresh-token",
                "synthetic-attachment",
            ] {
                assert!(!logs.contains(secret));
            }
        });
    }

    #[test]
    fn a_redirected_write_is_not_retried_when_the_next_connection_fails() {
        runtime().block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let redirected = format!("http://{}/next", closed.local_addr().unwrap());
            drop(closed);
            let root = test_root("direct");
            let url = format!("http://{}/write", listener.local_addr().unwrap());
            let mock = async {
                let mut reader = accept_request(&listener, "POST /write ").await;
                reader
                    .get_mut()
                    .write_all(
                        format!(
                            "HTTP/1.1 307 Temporary Redirect\r\nLocation: {redirected}\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            };
            let request = api()
                .post(url)
                .json(&serde_json::json!({"phase":"write"}))
                .send_traced_retrying(root.path(), diagnostics::Module::App, RetryPolicy::WRITE);
            let (response, ()) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(request, mock)
            })
            .await
            .unwrap();
            let error = response.unwrap_err();
            assert!(error.is_connect());
            // Reqwest can report the original URL even when the redirected connection failed.
            assert_eq!(
                diagnostics::snapshot(root.path(), 0)["lines"]
                    .as_array()
                    .unwrap()
                    .len(),
                2
            );
        });
    }

    #[test]
    fn auto_uses_only_a_distinct_route_and_does_not_remember_an_old_proxy_generation() {
        let root = test_root("auto");
        let prepare = || api().get(OFFICIAL_API_BASE).prepare(root.path()).unwrap();
        set_proxy(ProxyFixture::default());
        assert!(
            prepare().fallback.is_none(),
            "no proxy is the same as the direct route"
        );
        set_proxy(ProxyFixture {
            https: "http://127.0.0.1:1".into(),
            ..ProxyFixture::default()
        });
        let a = prepare();
        assert!(a.fallback.is_some());
        let old = a.proxy_generation.unwrap();
        remember_route(root.path(), old, Instant::now(), true);
        let remembered = prepare();
        assert!(remembered.system_first);
        assert_eq!(remembered.fallback.unwrap().2, ProxyUse::None);
        assert!(strict()
            .post(OFFICIAL_API_BASE)
            .prepare(root.path())
            .unwrap()
            .fallback
            .is_none());
        let stale = Instant::now();
        remember_route(root.path(), old, stale, false);
        remember_route(root.path(), old, stale, true);
        assert!(!prepare().system_first);
        remember_route(root.path(), old, Instant::now(), true);

        set_proxy(ProxyFixture {
            https: "http://127.0.0.1:2".into(),
            ..ProxyFixture::default()
        });
        let b = prepare();
        assert_ne!(b.proxy_generation, Some(old));
        assert!(!b.system_first);
        remember_route(root.path(), old, Instant::now(), true);
        assert!(
            !prepare().system_first,
            "late success from the old route is ignored"
        );

        set_proxy(ProxyFixture {
            https: "http://127.0.0.1:2".into(),
            no_proxy: "app.aimychats.com".into(),
            ..ProxyFixture::default()
        });
        assert!(
            prepare().fallback.is_none(),
            "a bypassed proxy is not a distinct route"
        );
    }

    #[test]
    fn auto_routes_only_the_official_https_origin_directly() {
        let official = Url::parse("https://app.aimychats.com/api/v1/auth/desktop/config").unwrap();
        assert_eq!(
            choose_route(Mode::Auto, &official, false),
            Route::DirectThenSystem
        );
        assert_eq!(
            choose_route(Mode::Auto, &official, true),
            Route::SystemThenDirect
        );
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
