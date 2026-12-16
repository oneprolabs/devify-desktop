use crate::devify_http::{transport_reason, RequestTrace, RetryPolicy};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::time::{Duration, Instant};
use std::{fs, io, path::Path};
use tauri::AppHandle;

mod proxy_probe;

const FILE: &str = "network-connection.json";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Auto,
    SystemProxy,
    Direct,
}

pub(crate) fn load(root: &Path) -> io::Result<Mode> {
    match fs::read(root.join(FILE)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Mode::Auto),
        Err(error) => Err(error),
    }
}

fn save(root: &Path, mode: Mode) -> io::Result<()> {
    fs::create_dir_all(root)?;
    let mut file = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut file, &mode).map_err(io::Error::other)?;
    file.as_file().sync_all()?;
    file.persist(root.join(FILE)).map_err(|error| error.error)?;
    Ok(())
}

#[tauri::command]
pub(crate) fn network_connection_get(app: AppHandle) -> Result<Mode, String> {
    load(&crate::app_data(&app)).map_err(|error| format!("无法读取网络连接设置：{error}"))
}

#[tauri::command]
pub(crate) fn network_connection_set(app: AppHandle, mode: Mode) -> Result<Mode, String> {
    let root = crate::app_data(&app);
    save(&root, mode).map_err(|error| error.to_string())?;
    crate::http_client::connection_mode_changed();
    Ok(mode)
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum ConnectionCheck {
    Connected { elapsed_ms: u64 },
    Http { code: u16 },
    Timeout,
    ProxyTimeout,
    TlsTimeout,
    Tls,
    ResponseTimeout,
    Proxy,
    Network,
    InvalidResponse,
}

fn check_error(error: reqwest::Error) -> ConnectionCheck {
    match transport_reason(&error) {
        "connect_timeout" | "request_timeout" => ConnectionCheck::Timeout,
        "proxy_auth" | "proxy_tunnel" => ConnectionCheck::Proxy,
        _ => ConnectionCheck::Network,
    }
}

pub(crate) async fn probe(root: &Path, base: &str) -> ConnectionCheck {
    // Public, non-redirecting config read. Never send credentials or start a login.
    let started = Instant::now();
    let proxy = if base == crate::settings::OFFICIAL_API_BASE
        && matches!(load(root), Ok(Mode::SystemProxy))
    {
        crate::http_client::local_probe_proxy()
    } else {
        None
    };
    let policy = if proxy.is_some() {
        RetryPolicy::PROXY_PROBE
    } else {
        RetryPolicy::PROBE
    };
    let request = crate::http_client::strict()
        .get(format!("{base}/api/v1/auth/desktop/config"))
        .send_traced_retrying(root, crate::diagnostics::Module::App, policy);
    let Some(proxy) = proxy else {
        return check_response(request.await, started).await;
    };

    // Only the unauthenticated config GET can have a second in-flight connection.
    check_with_backup(request, started, Duration::from_millis(1500), async {
        if !matches!(load(root), Ok(Mode::SystemProxy))
            || crate::http_client::local_probe_proxy().as_ref() != Some(&proxy)
        {
            return ConnectionCheck::Timeout;
        }
        proxy_probe::retry(root, proxy, started).await
    })
    .await
}

async fn check_with_backup(
    request: impl Future<Output = Result<reqwest::Response, reqwest::Error>>,
    started: Instant,
    delay: Duration,
    backup: impl Future<Output = ConnectionCheck>,
) -> ConnectionCheck {
    // Receiving response headers is not enough: the body can stall or be invalid.
    let primary = async { check_response(request.await, started).await };
    tokio::pin!(primary);
    tokio::select! {
        result = &mut primary => return result,
        _ = tokio::time::sleep(delay) => {}
    }
    tokio::pin!(backup);
    let (primary, backup) = tokio::select! {
        result = &mut primary => {
            if matches!(result, ConnectionCheck::Connected { .. }) {
                return result;
            }
            (result, backup.await)
        }
        result = &mut backup => {
            if matches!(result, ConnectionCheck::Connected { .. }) {
                return result;
            }
            (primary.await, result)
        }
    };
    if matches!(backup, ConnectionCheck::Connected { .. })
        || matches!(primary, ConnectionCheck::Timeout | ConnectionCheck::Network)
    {
        backup
    } else {
        primary
    }
}

async fn check_response(
    response: Result<reqwest::Response, reqwest::Error>,
    started: Instant,
) -> ConnectionCheck {
    match response {
        Ok(response) => validate_response(response, started).await,
        Err(error) => check_error(error),
    }
}

async fn validate_response(mut response: reqwest::Response, started: Instant) -> ConnectionCheck {
    let status = response.status();
    if status.as_u16() == 407 {
        return ConnectionCheck::Proxy;
    }
    if !status.is_success() {
        return ConnectionCheck::Http {
            code: status.as_u16(),
        };
    }
    // A captive portal can reply 200 with HTML. Only accept a desktop config.
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= 64 * 1024 => {
                body.extend_from_slice(&chunk)
            }
            Ok(Some(_)) => return ConnectionCheck::InvalidResponse,
            Ok(None) => break,
            Err(error) => return check_error(error),
        }
    }
    let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return ConnectionCheck::InvalidResponse;
    };
    if crate::DevifyAuthConfig::deserialize(payload.get("data").unwrap_or(&payload)).is_err() {
        return ConnectionCheck::InvalidResponse;
    }
    ConnectionCheck::Connected {
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

#[tauri::command]
pub(crate) async fn network_connection_check(
    app: AppHandle,
    reset: bool,
) -> Result<ConnectionCheck, String> {
    let root = crate::app_data(&app);
    let base = crate::settings::load(&root)?.devify.resolved_base_url()?;
    if reset {
        crate::http_client::connection_mode_changed();
    }
    Ok(
        tokio::time::timeout(Duration::from_secs(5), probe(&root, &base))
            .await
            .unwrap_or(ConnectionCheck::Timeout),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_install_defaults_to_auto_and_each_mode_persists() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(load(root.path()).unwrap(), Mode::Auto);
        for mode in [Mode::Direct, Mode::SystemProxy, Mode::Auto] {
            save(root.path(), mode).unwrap();
            assert_eq!(load(root.path()).unwrap(), mode);
        }
    }

    #[test]
    fn backup_can_win_after_primary_headers_when_the_body_stalls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(socket.read_u8().await.unwrap());
                        assert!(request.len() < 4096);
                    }
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 120\r\n\r\n{")
                        .await
                        .unwrap();
                    std::future::pending::<()>().await;
                });
                let client = reqwest::Client::builder().no_proxy().build().unwrap();
                let (headers_received, wait_for_headers) = tokio::sync::oneshot::channel();
                let request = async {
                    let response = client.get(url).send().await;
                    assert_eq!(response.as_ref().unwrap().status(), reqwest::StatusCode::OK);
                    headers_received.send(()).unwrap();
                    response
                };
                let started = Instant::now();
                let backup = async {
                    wait_for_headers.await.unwrap();
                    let response = hyper::Response::new(reqwest::Body::from(VALID_CONFIG));
                    validate_response(response.into(), started).await
                };
                let outcome = tokio::time::timeout(
                    Duration::from_secs(2),
                    check_with_backup(request, started, Duration::ZERO, backup),
                )
                .await;
                server.abort();
                assert!(matches!(outcome, Ok(ConnectionCheck::Connected { .. })));
            });
    }

    #[test]
    fn a_failed_backup_does_not_cancel_a_valid_primary() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let (release_primary, wait_for_backup) = tokio::sync::oneshot::channel();
                let primary = async {
                    wait_for_backup.await.unwrap();
                    Ok(hyper::Response::new(reqwest::Body::from(VALID_CONFIG)).into())
                };
                let backup = async {
                    release_primary.send(()).unwrap();
                    ConnectionCheck::TlsTimeout
                };
                let outcome = tokio::time::timeout(
                    Duration::from_secs(2),
                    check_with_backup(primary, Instant::now(), Duration::ZERO, backup),
                )
                .await;
                assert!(matches!(outcome, Ok(ConnectionCheck::Connected { .. })));
            });
    }

    const VALID_CONFIG: &str = r#"{"data":{
        "client_id":"example", "browser_authorize_path":"/authorize",
        "token_path":"/token", "redirect_uri":"http://localhost/"
    }}"#;

    #[test]
    fn probe_checks_the_public_response_without_credentials_or_status_retries() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let root = tempfile::tempdir().unwrap();
        save(root.path(), Mode::Direct).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let valid = VALID_CONFIG;
            for (status, body) in [
                (200, valid),
                (200, "<html>portal</html>"),
                (407, ""),
                (503, ""),
            ] {
                let server = async {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(socket.read_u8().await.unwrap());
                        assert!(request.len() < 4096);
                    }
                    let text = String::from_utf8(request).unwrap().to_lowercase();
                    assert!(text.starts_with("get /api/v1/auth/desktop/config http/1.1"));
                    assert!(!text.contains("authorization:") && !text.contains("cookie:"));
                    let headers = format!(
                        "HTTP/1.1 {status} Test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    socket.write_all(headers.as_bytes()).await.unwrap();
                    socket.write_all(body.as_bytes()).await.unwrap();
                };
                let (value, _) = tokio::time::timeout(Duration::from_secs(2), async {
                    tokio::join!(probe(root.path(), &base), server)
                })
                .await
                .unwrap();
                match status {
                    407 => assert_eq!(value, ConnectionCheck::Proxy),
                    503 => assert_eq!(value, ConnectionCheck::Http { code: 503 }),
                    _ if body == valid => {
                        assert!(matches!(value, ConnectionCheck::Connected { .. }))
                    }
                    _ => assert_eq!(value, ConnectionCheck::InvalidResponse),
                }
            }
        });
    }
}
