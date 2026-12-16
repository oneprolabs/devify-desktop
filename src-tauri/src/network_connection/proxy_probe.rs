//! A single fresh connection while the public config GET is still pending. Reqwest
//! exposes a combined connect error, so time the same Hyper tunnel and Rustls
//! handshake separately on this retry. Never replay a caller's request here.
use super::{validate_response, ConnectionCheck};
use crate::{devify_http::new_request_id, diagnostics, settings::OFFICIAL_API_BASE};
use hyper::{client::conn::http1, Request, Uri};
use hyper_util::{
    client::legacy::connect::{proxy::Tunnel, HttpConnector},
    rt::TokioIo,
};
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_rustls::{
    rustls::{self, ClientConfig, RootCertStore},
    TlsConnector,
};
use tower_service::Service;

#[derive(Default)]
struct Timings {
    tunnel: Option<u64>,
    tls: Option<u64>,
    headers: Option<u64>,
}

impl Timings {
    fn timeout(&self) -> ConnectionCheck {
        if self.tunnel.is_none() {
            ConnectionCheck::ProxyTimeout
        } else if self.tls.is_none() {
            ConnectionCheck::TlsTimeout
        } else {
            ConnectionCheck::ResponseTimeout
        }
    }
}

pub(super) async fn retry(root: &Path, proxy: Uri, started: Instant) -> ConnectionCheck {
    // Reserve time to report the stage before the outer five-second UI deadline.
    let remaining = Duration::from_millis(4900).saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return ConnectionCheck::Timeout;
    }
    let id = String::from(new_request_id());
    let mut times = Timings::default();
    let result = match tokio::time::timeout(remaining, check(proxy, started, &id, &mut times)).await
    {
        Ok(Ok(value)) | Ok(Err(value)) => value,
        Err(_) => times.timeout(),
    };
    diagnostics::record_proxy_probe(root, &id, times.tunnel, times.tls, times.headers, &result);
    result
}

async fn check(
    proxy: Uri,
    started: Instant,
    id: &str,
    times: &mut Timings,
) -> Result<ConnectionCheck, ConnectionCheck> {
    let target: Uri = OFFICIAL_API_BASE
        .parse()
        .map_err(|_| ConnectionCheck::InvalidResponse)?;
    let host = target.host().ok_or(ConnectionCheck::InvalidResponse)?;
    let name = host
        .to_owned()
        .try_into()
        .map_err(|_| ConnectionCheck::InvalidResponse)?;
    let mut tunnel = Tunnel::new(proxy, HttpConnector::new());
    let start = Instant::now();
    let socket = tunnel
        .call(target.clone())
        .await
        .map_err(|_| ConnectionCheck::Proxy)?;
    times.tunnel = Some(start.elapsed().as_millis() as u64);

    let tls =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| ConnectionCheck::Tls)?
            .with_root_certificates(RootCertStore::from_iter(
                webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
            ))
            .with_no_client_auth();
    let start = Instant::now();
    let stream = TlsConnector::from(Arc::new(tls))
        .connect(name, socket.into_inner())
        .await
        .map_err(|_| ConnectionCheck::Tls)?;
    times.tls = Some(start.elapsed().as_millis() as u64);

    let request = Request::get("/api/v1/auth/desktop/config")
        .header("Host", host)
        .header("X-Request-ID", id)
        .body(reqwest::Body::from(""))
        .map_err(|_| ConnectionCheck::InvalidResponse)?;
    let start = Instant::now();
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| ConnectionCheck::Network)?;
    let read = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|_| ConnectionCheck::Network)?;
        times.headers = Some(start.elapsed().as_millis() as u64);
        Ok(validate_response(response.map(reqwest::Body::wrap).into(), started).await)
    };
    tokio::pin!(read);
    tokio::select! {
        result = &mut read => result,
        _ = connection => read.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn timeout_identifies_the_last_unfinished_stage() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                for tls in [false, true] {
                    let root = tempfile::tempdir().unwrap();
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let uri = format!("http://{}", listener.local_addr().unwrap())
                        .parse()
                        .unwrap();
                    let server = tokio::spawn(async move {
                        let (mut stream, _) = listener.accept().await.unwrap();
                        let mut header = Vec::new();
                        while !header.ends_with(b"\r\n\r\n") {
                            header.push(stream.read_u8().await.unwrap());
                            assert!(header.len() < 4096);
                        }
                        let text = String::from_utf8(header).unwrap().to_lowercase();
                        assert!(text.starts_with("connect app.aimychats.com:443 "));
                        assert!(!text.contains("authorization") && !text.contains("cookie"));
                        if tls {
                            stream
                                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                                .await
                                .unwrap();
                            assert_eq!(stream.read_u8().await.unwrap(), 22);
                        }
                        stream
                    });
                    let started = Instant::now() - Duration::from_millis(4500);
                    let result = retry(root.path(), uri, started).await;
                    assert_eq!(
                        result,
                        if tls {
                            ConnectionCheck::TlsTimeout
                        } else {
                            ConnectionCheck::ProxyTimeout
                        }
                    );
                    server.await.unwrap();
                    let log = diagnostics::snapshot(root.path(), 0).to_string();
                    assert!(
                        log.contains(if tls {
                            "reason=tls_timeout"
                        } else {
                            "reason=proxy_timeout"
                        }),
                        "{log}"
                    );
                    assert!(!log.contains("127.0.0.1"));
                }
            });
        assert_eq!(
            Timings {
                tunnel: Some(1),
                tls: Some(1),
                headers: None
            }
            .timeout(),
            ConnectionCheck::ResponseTimeout
        );
    }
}
