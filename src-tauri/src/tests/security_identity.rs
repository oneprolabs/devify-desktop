//! Identity race regressions. Register from lib.rs with `#[cfg(test)] mod security_identity_tests;`.
//! Run with `--test-threads=1`: credential generation and the identity lock are process-global.

use super::*;
use std::io::{Read, Write};
use std::net::TcpListener as StdTcpListener;
use std::thread;

fn credentials(base: &str, access: &str) -> desktop_credentials::Credentials {
    desktop_credentials::Credentials { base_url: base.into(), access: access.into(), refresh: "synthetic-refresh".into(), device_session: None, session_device_id: None }
}

fn settings_for(data: &Path, base: &str) -> settings::AppSettings {
    settings::update(data, |value| {
        value.devify.base_url = base.into();
        value.devify.active_space_id = Some("7".into());
        value.devify.device_id = "device-1".into();
        value.active_account_id = "account-1".into();
        value.automation.enabled = true;
        value.automation.daily_summary_enabled = true;
        value.automation.daily_time = "08:30".into();
        Ok(())
    }).unwrap()
}

fn daily_identity(data: &Path, base: &str, value: &settings::AppSettings) -> DailyIdentity {
    let (credentials, generation) = desktop_credentials::load_with_generation(data, base).unwrap();
    DailyIdentity {
        data: data.to_path_buf(), base: base.into(), credentials, generation,
        space_id: value.devify.active_space_id.clone().unwrap(), account_id: value.active_account_id.clone(),
        device_id: value.devify.device_id.clone(), enabled: value.automation.enabled && value.automation.daily_summary_enabled,
        time_local: value.automation.daily_time.trim().into(), topic_id: value.automation.daily_topic_id,
        topic_space_id: value.automation.daily_topic_space_id.clone(),
    }
}

#[test]
fn old_auth_refresh_and_401_responses_cannot_replace_or_clear_new_login() {
    let dir = tempfile::tempdir().unwrap();
    let base = "https://example.invalid";
    settings_for(dir.path(), base);
    let old_attempt = desktop_credentials::begin_auth_attempt().unwrap();
    let old = credentials(base, "same-synthetic-token");
    let new_attempt = desktop_credentials::begin_auth_attempt().unwrap();
    settings::with_identity(dir.path(), |_| {
        assert!(desktop_credentials::save_if_generation_locked(dir.path(), new_attempt, &old)?);
        assert!(!desktop_credentials::save_if_generation_locked(dir.path(), old_attempt, &credentials(base, "old-response"))?);
        Ok(())
    }).unwrap();
    let (_, old_request_generation) = desktop_credentials::load_with_generation(dir.path(), base).unwrap();
    // The same token can be issued again, so byte comparison alone is insufficient.
    desktop_credentials::save(dir.path(), &old).unwrap();
    assert!(!desktop_credentials::clear_if_current(dir.path(), old_request_generation, &old).unwrap());
    assert!(!desktop_credentials::save_if_current(dir.path(), old_request_generation, &old, &credentials(base, "stale-refresh")).unwrap());
    assert!(desktop_credentials::load(dir.path(), base).unwrap() == old);
    let pending = desktop_credentials::begin_auth_attempt().unwrap();
    desktop_credentials::clear(dir.path()).unwrap();
    settings::with_identity(dir.path(), |_| {
        assert!(!desktop_credentials::save_if_generation_locked(dir.path(), pending, &old)?);
        Ok(())
    }).unwrap();
    assert!(desktop_credentials::load(dir.path(), base).is_err());
}

#[test]
fn refresh_401_returns_logged_out_only_when_its_cas_still_owns_absence() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    settings_for(dir.path(), &base);
    desktop_credentials::save(dir.path(), &credentials(&base, "synthetic-expired")).unwrap();
    let before = desktop_credentials::generation().unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut request = [0u8; 4096];
        let size = socket.read(&mut request).unwrap();
        assert!(String::from_utf8_lossy(&request[..size]).starts_with("POST /api/v1/auth/token/refresh "));
        socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut cleared_generation = None;
    assert!(runtime.block_on(devify_access_token_with_cleanup(dir.path(), &base, &mut cleared_generation)).is_err());
    server.join().unwrap();
    assert_eq!(cleared_generation, Some(before.wrapping_add(1)));
    let status = auth_status_after_token_failure(dir.path(), &base, before, cleared_generation).unwrap();
    assert!(!status.authenticated);
    assert!(!status.unavailable);
    assert!(status.error.starts_with("AUTH_SESSION_EXPIRED: "));

    // A new attempt invalidates the old status result even before it saves a credential.
    desktop_credentials::begin_auth_attempt().unwrap();
    assert!(auth_status_after_token_failure(dir.path(), &base, before, cleared_generation).is_err());
    desktop_credentials::save(dir.path(), &credentials(&base, "new-login")).unwrap();
    assert!(auth_status_after_token_failure(dir.path(), &base, before, cleared_generation).is_err());
    assert_eq!(desktop_credentials::load(dir.path(), &base).unwrap().access, "new-login");
    settings::update(dir.path(), |s| { s.devify.base_url = "https://other.invalid".into(); Ok(()) }).unwrap();
    assert!(auth_status_after_token_failure(dir.path(), &base, before, cleared_generation).is_err());
}

#[test]
fn background_refresh_expiry_is_visible_to_later_reads_of_the_same_session() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        settings_for(dir.path(), &base);
        std::fs::write(dir.path().join("network-connection.json"), "\"direct\"").unwrap();
        desktop_credentials::save(dir.path(), &credentials(&base, "synthetic-expired")).unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
            let mut request = [0u8; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });

        // The background caller can discard its result before the event list runs.
        assert!(devify_access_token_async(dir.path(), &base).await.unwrap_err().to_string().starts_with("AUTH_SESSION_EXPIRED: "));
        server.await.unwrap();
        let before = desktop_credentials::generation().unwrap();
        let mut cleared = None;
        let failure = devify_access_token_with_cleanup(dir.path(), &base, &mut cleared).await.unwrap_err();
        assert!(failure.to_string().starts_with("AUTH_SESSION_EXPIRED: "), "{failure}");
        let status = auth_status_after_token_failure(dir.path(), &base, before, cleared).unwrap();
        assert!(!status.authenticated && !status.unavailable && status.error.starts_with("AUTH_SESSION_EXPIRED: "));

        let other_dir = tempfile::tempdir().unwrap();
        for (data, service) in [(other_dir.path(), base.as_str()), (dir.path(), "https://other.invalid")] {
            let error = devify_access_token_async(data, service).await.unwrap_err();
            assert!(!error.to_string().starts_with("AUTH_SESSION_EXPIRED: "));
        }
        desktop_credentials::begin_auth_attempt().unwrap();
        let error = devify_access_token_async(dir.path(), &base).await.unwrap_err();
        assert!(!error.to_string().starts_with("AUTH_SESSION_EXPIRED: "));
    });
}

#[test]
fn stale_refresh_401_cannot_report_new_credentials_as_logged_out() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    settings_for(dir.path(), &base);
    desktop_credentials::save(dir.path(), &credentials(&base, "synthetic-expired")).unwrap();
    let before = desktop_credentials::generation().unwrap();
    let data = dir.path().to_path_buf();
    let server_base = base.clone();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut request = [0u8; 4096];
        assert!(socket.read(&mut request).unwrap() > 0);
        desktop_credentials::save(&data, &credentials(&server_base, "new-login")).unwrap();
        socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut cleared_generation = None;
    assert!(runtime.block_on(devify_access_token_with_cleanup(dir.path(), &base, &mut cleared_generation)).is_err());
    server.join().unwrap();
    assert_eq!(cleared_generation, None);
    assert!(auth_status_after_token_failure(dir.path(), &base, before, cleared_generation).is_err());
    assert_eq!(desktop_credentials::load(dir.path(), &base).unwrap().access, "new-login");
}

#[test]
fn identity_changes_invalidate_pending_auth_even_after_aba() {
    let dir = tempfile::tempdir().unwrap();
    let base = "https://example.invalid";
    settings_for(dir.path(), base);
    for field in ["base", "space", "device", "account"] {
        let generation = desktop_credentials::begin_auth_attempt().unwrap();
        settings::update(dir.path(), |s| {
            match field {
                "base" => s.devify.base_url = "https://other.invalid".into(),
                "space" => s.devify.active_space_id = Some("8".into()),
                "device" => s.devify.device_id = "device-2".into(),
                _ => s.active_account_id = "account-2".into(),
            }
            Ok(())
        }).unwrap();
        settings_for(dir.path(), base);
        settings::with_identity(dir.path(), |_| {
            assert!(!desktop_credentials::save_if_generation_locked(dir.path(), generation, &credentials(base, "old-response"))?);
            Ok(())
        }).unwrap();
    }
}

#[test]
fn matching_browser_callback_without_a_code_is_diagnosed_without_consuming_the_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let browser_flow_id = diagnostics::flow::id();
    let state = DevifyAuthState {
        pending: Mutex::new(Some(PendingDevifyAuth {
            state: "fixture-state".into(),
            verifier: "fixture-verifier".into(),
            base_url: "https://example.invalid".into(),
            generation: 0,
            config: DevifyAuthConfig {
                client_id: "fixture-client".into(),
                browser_authorize_path: "/authorize".into(),
                token_path: "/token".into(),
                redirect_uri: "http://127.0.0.1:47832/auth/callback".into(),
            },
            browser_flow_id: browser_flow_id.clone(),
        })),
        ..Default::default()
    };
    let callback = "http://127.0.0.1:47832/auth/callback";
    for query in ["state=fixture-state&error=fixture-private-error", "state=fixture-state&code="] {
        let result = take_browser_callback(dir.path(), &state, &format!("{callback}?{query}"));
        assert_eq!(
            result.err().as_deref(),
            Some("浏览器未返回完整的登录结果。请重新发起浏览器登录。")
        );
        assert!(state.pending.lock().unwrap().is_some());
    }
    let stale = take_browser_callback(dir.path(), &state, &format!("{callback}?state=stale&code=fixture-code"));
    assert_eq!(
        stale.err().as_deref(),
        Some("无法确认这次浏览器登录，请重新发起登录。")
    );
    assert!(state.pending.lock().unwrap().is_some());

    let snapshot = diagnostics::snapshot(dir.path(), 0);
    let lines = snapshot["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    for line in lines.iter().filter_map(|line| line.as_str()) {
        assert!(line.contains("flow.auth_callback.failure"));
        assert!(line.contains(&format!("flow_id={browser_flow_id} reason=missing_code")));
        for secret in ["fixture-state", "fixture-private-error", "fixture-code", "fixture-verifier", callback] {
            assert!(!line.contains(secret));
        }
    }

    let (pending, code) = take_browser_callback(
        dir.path(), &state, &format!("{callback}?state=fixture-state&code=fixture-code"),
    ).unwrap();
    assert_eq!(code, "fixture-code");
    assert_eq!(pending.browser_flow_id, browser_flow_id);
    assert!(state.pending.lock().unwrap().is_none());
}

#[test]
fn daily_stale_topic_warns_without_overwriting_old_topic() {
    let dir = tempfile::tempdir().unwrap();
    let base = "https://example.invalid";
    settings_for(dir.path(), base);
    desktop_credentials::save(dir.path(), &credentials(base, "synthetic-token")).unwrap();
    let value = settings::update(dir.path(), |s| {
        s.automation.daily_topic_id = Some(123);
        s.automation.daily_topic_space_id = Some("8".into());
        Ok(())
    }).unwrap();
    let context = daily_identity(dir.path(), base, &value);
    let warning = daily_stale_topic_warning(&value, "7").unwrap();
    settings::update(dir.path(), |s| {
        context.validate_settings(s)?;
        s.automation.last_schedule_error = Some(warning.into());
        Ok(())
    }).unwrap();
    let stored = settings::load(dir.path()).unwrap();
    assert_eq!(stored.automation.daily_topic_id, Some(123));
    assert_eq!(stored.automation.daily_topic_space_id, Some("8".into()));
    assert_eq!(stored.automation.last_schedule_error.as_deref(), Some(warning));
    assert!(daily_stale_topic_warning(&stored, "8").is_none());
    let mut no_topic = stored.clone();
    no_topic.automation.daily_topic_id = None;
    assert!(daily_stale_topic_warning(&no_topic, "7").is_none());
}

#[test]
fn daily_request_uses_fixed_identity_and_merge_preserves_unrelated_settings() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let value = settings_for(dir.path(), &base);
    desktop_credentials::save(dir.path(), &credentials(&base, "synthetic-token")).unwrap();
    let context = daily_identity(dir.path(), &base, &value);
    let data = dir.path().to_path_buf();
    let expected_base = base.clone();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut request = vec![0u8; 4096];
        let size = socket.read(&mut request).unwrap();
        let request = String::from_utf8_lossy(&request[..size]).to_lowercase();
        assert!(request.starts_with("get /api/v1/spaces/7/topics "));
        assert!(request.contains("authorization: bearer synthetic-token"));
        // Identity writes are refused while the request's read lease is held.
        assert!(desktop_credentials::save(&data, &credentials(&expected_base, "new-login")).is_err());
        settings::update(&data, |s| { s.devify.subject = "unrelated edit".into(); Ok(()) }).unwrap();
        let body = r#"{"data":[]}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let _lease = UPLOAD_IDENTITY_LOCK.read().await;
        let result = daily_request(&context, reqwest::Method::GET, "/api/v1/spaces/7/topics".into(), None).await.unwrap();
        assert_eq!(result, serde_json::json!([]));
        settings::update(dir.path(), |s| {
            context.validate_settings(s)?;
            s.automation.last_schedule_error = None;
            Ok(())
        }).unwrap();
    });
    server.join().unwrap();
    assert_eq!(settings::load(dir.path()).unwrap().devify.subject, "unrelated edit");
    settings::update(dir.path(), |s| { s.devify.active_space_id = Some("8".into()); Ok(()) }).unwrap();
    assert!(context.validate().is_err());
}

#[test]
fn refresh_server_error_keeps_credentials_and_reports_unavailable() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    settings_for(dir.path(), &base);
    std::fs::write(dir.path().join("network-connection.json"), "\"direct\"").unwrap();
    let original = credentials(&base, "synthetic-expired");
    desktop_credentials::save(dir.path(), &original).unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        assert!(socket.read(&mut request).unwrap() > 0);
        socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut cleared = None;
    let error = runtime.block_on(devify_access_token_with_cleanup(dir.path(), &base, &mut cleared)).unwrap_err();
    assert!(error.to_string().starts_with("AUTH_REFRESH_SERVER: "), "{error}");
    assert!(matches!(error, DevifyTokenError::Unavailable(_)));
    assert!(cleared.is_none());
    assert!(desktop_credentials::load(dir.path(), &base).unwrap() == original);
    server.join().unwrap();
    let snapshot = diagnostics::snapshot(dir.path(), 0);
    let lines = snapshot["lines"].as_array().unwrap();
    let http = lines.iter().filter_map(serde_json::Value::as_str)
        .find(|line| line.contains("status=503")).unwrap();
    assert!(http.contains("mode=direct route=direct"), "{http}");
    let flow = http.split_whitespace().find(|part| part.starts_with("flow_id=")).unwrap();
    assert!(lines.iter().filter_map(serde_json::Value::as_str).any(|line|
        line.contains("flow.auth_refresh.failure") && line.contains(flow) && line.contains("reason=server_error")));
    assert!(!snapshot.to_string().contains("synthetic-refresh"));
}

#[test]
fn refused_refresh_is_a_network_failure_without_an_http_status() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let dir = tempfile::tempdir().unwrap();
    settings_for(dir.path(), &base);
    std::fs::write(dir.path().join("network-connection.json"), "\"direct\"").unwrap();
    let original = credentials(&base, "synthetic-expired");
    desktop_credentials::save(dir.path(), &original).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let error = runtime.block_on(devify_access_token_async(dir.path(), &base)).unwrap_err();
    assert!(error.to_string().starts_with("AUTH_REFRESH_NETWORK: "), "{error}");
    assert!(desktop_credentials::load(dir.path(), &base).unwrap() == original);
    let log = diagnostics::snapshot(dir.path(), 0).to_string();
    assert!(log.contains("reason=connection_refused"), "{log}");
    assert!(!log.contains("status="));
    assert!(!log.contains("synthetic-refresh"));
}

#[test]
fn refresh_keeps_login_for_non_401_responses() {
    for (status, expected) in [(403, "AUTH_REFRESH_UNKNOWN: "), (404, "AUTH_REFRESH_UNKNOWN: "), (429, "AUTH_REFRESH_RATE_LIMITED: "), (502, "AUTH_REFRESH_SERVER: "), (504, "AUTH_REFRESH_SERVER: ")] {
        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        settings_for(dir.path(), &base);
        std::fs::write(dir.path().join("network-connection.json"), "\"direct\"").unwrap();
        let original = credentials(&base, "synthetic-expired");
        desktop_credentials::save(dir.path(), &original).unwrap();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = [0u8; 4096];
            assert!(socket.read(&mut request).unwrap() > 0);
            let body = "private-server-response";
            write!(socket, "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut cleared = None;
        let error = runtime.block_on(devify_access_token_with_cleanup(dir.path(), &base, &mut cleared)).unwrap_err();
        server.join().unwrap();
        assert!(matches!(error, DevifyTokenError::Unavailable(_)));
        assert!(error.to_string().starts_with(expected), "{status}: {error}");
        assert!(cleared.is_none());
        assert!(desktop_credentials::load(dir.path(), &base).unwrap() == original);
        let logs = diagnostics::snapshot(dir.path(), 0).to_string();
        assert!(logs.contains(&format!("status={status}")));
        if matches!(status, 502 | 504) {
            assert!(logs.contains("reason=gateway_status"), "{logs}");
        }
        assert!(!logs.contains("private-server-response"));
        assert!(!error.to_string().contains("private-server-response"));
    }
}

#[cfg(unix)]
#[test]
fn refresh_reports_local_save_failure_without_discarding_credentials() {
    use std::os::unix::fs::PermissionsExt;

    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        settings_for(dir.path(), &base);
        std::fs::write(dir.path().join("network-connection.json"), "\"direct\"").unwrap();
        let original = credentials(&base, "synthetic-expired");
        desktop_credentials::save(dir.path(), &original).unwrap();
        // Check that this filesystem actually enforces the read-only directory.
        let permissions = |mode| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        permissions(0o500);
        let blocked = tempfile::NamedTempFile::new_in(dir.path()).is_err();
        permissions(0o700);
        if !blocked {
            eprintln!("Skipping the permission failure fixture: this process can write to a read-only directory");
            return;
        }
        let path = dir.path().to_path_buf();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500)).unwrap();
            let body = r#"{"access":"private-new-access","refresh":"private-new-refresh"}"#;
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        });
        let before = desktop_credentials::generation().unwrap();
        let mut cleared = None;
        let result = devify_access_token_with_cleanup(dir.path(), &base, &mut cleared).await;
        permissions(0o700);
        server.await.unwrap();
        let error = result.unwrap_err();
        assert!(matches!(error, DevifyTokenError::Unavailable(_)));
        assert!(error.to_string().starts_with("AUTH_REFRESH_STORAGE: "), "{error}");
        assert!(cleared.is_none());
        assert_eq!(desktop_credentials::generation().unwrap(), before);
        assert!(desktop_credentials::load(dir.path(), &base).unwrap() == original);
        let logs = diagnostics::snapshot(dir.path(), 0).to_string();
        assert!(logs.contains("flow.auth_store_session.failure") && logs.contains("reason=credential_save_failed"), "{logs}");
        assert!(!logs.contains("private-new-"));
    });
}

#[test]
fn refresh_blocked_by_upload_preserves_login_and_recovers_after_the_lease_ends() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    settings_for(dir.path(), &base);
    let original = credentials(&base, "synthetic-expired");
    desktop_credentials::save(dir.path(), &original).unwrap();
    let before = desktop_credentials::generation().unwrap();
    let server = thread::spawn(move || {
        for _ in 0..1 {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut request = [0u8; 4096];
            assert!(socket.read(&mut request).unwrap() > 0);
            let body = r#"{"access":"synthetic-refreshed","refresh":"synthetic-rotated"}"#;
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        }
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let lease = UPLOAD_IDENTITY_LOCK.read().await;
        let mut cleared = None;
        let error = devify_access_token_with_cleanup(dir.path(), &base, &mut cleared).await.unwrap_err();
        assert!(error.to_string().starts_with("AUTH_REFRESH_BUSY: "), "{error}");
        assert!(matches!(error, DevifyTokenError::Unavailable(_)), "an upload blocks remote token rotation without logging out");
        assert!(cleared.is_none());
        assert_eq!(desktop_credentials::generation().unwrap(), before);
        assert!(desktop_credentials::load(dir.path(), &base).unwrap() == original);
        assert!(desktop_credentials::begin_auth_attempt().is_err(), "keep the upload identity guard intact");
        drop(lease);
        assert_eq!(devify_access_token_with_cleanup(dir.path(), &base, &mut cleared).await.unwrap(), "synthetic-refreshed");
        assert_eq!(desktop_credentials::generation().unwrap(), before.wrapping_add(1));
        assert_eq!(desktop_credentials::load(dir.path(), &base).unwrap().refresh, "synthetic-rotated");
        assert!(cleared.is_none());
    });
    server.join().unwrap();
}

#[test]
fn invalid_refresh_response_does_not_log_out_or_discard_credentials() {
    for body in ["not json", "{}", r#"{"access":""}"#] {
        let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let dir = tempfile::tempdir().unwrap();
        settings_for(dir.path(), &base);
        let original = credentials(&base, "synthetic-expired");
        desktop_credentials::save(dir.path(), &original).unwrap();
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 4096];
            assert!(socket.read(&mut request).unwrap() > 0);
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        });
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut cleared = None;
        let error = runtime.block_on(devify_access_token_with_cleanup(dir.path(), &base, &mut cleared)).unwrap_err();
        assert!(error.to_string().starts_with("AUTH_REFRESH_UNKNOWN: "), "{error}");
        assert!(matches!(error, DevifyTokenError::Unavailable(_)));
        assert!(cleared.is_none());
        assert!(desktop_credentials::load(dir.path(), &base).unwrap() == original);
        server.join().unwrap();
    }
}

#[test]
fn legacy_credentials_remain_readable_after_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let base = "https://example.com";
    std::fs::write(dir.path().join("devify-credentials.json"), r#"{"base_url":"https://example.com","access":"old","refresh":"old-refresh"}"#).unwrap();
    let stored = desktop_credentials::load(dir.path(), base).unwrap();
    assert_eq!(stored.refresh, "old-refresh");
    assert!(stored.device_session.is_none());
}

#[test]
fn expired_access_uses_persistent_device_session() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    settings_for(dir.path(), &base);
    let mut original = credentials(&base, "expired");
    original.device_session = Some("device-secret".into());
    original.session_device_id = Some("mac".into());
    desktop_credentials::save(dir.path(), &original).unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let size = socket.read(&mut request).unwrap();
        assert!(String::from_utf8_lossy(&request[..size]).starts_with("POST /api/v1/auth/desktop/session/refresh "));
        let body = r#"{"access":"new-access"}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut cleared = None;
    assert_eq!(runtime.block_on(devify_access_token_resolve(dir.path(), &base, &mut cleared, None)).unwrap(), "new-access");
    assert_eq!(desktop_credentials::load(dir.path(), &base).unwrap().device_session, original.device_session);
    server.join().unwrap();
}

#[test]
fn recovered_login_clears_only_refresh_errors_for_the_current_owner() {
    let dir = tempfile::tempdir().unwrap();
    let base = "https://example.invalid";
    let token = format!("x.{}.x", URL_SAFE_NO_PAD.encode(r#"{"user_id":7}"#));
    settings_for(dir.path(), base);
    desktop_credentials::save(dir.path(), &credentials(base, &token)).unwrap();
    let refresh_error = "AUTH_REFRESH_NETWORK: 暂时无法连接 AIMyChats，请检查网络或代理后重试。";
    let owner = settings::UploadOwner {
        base_url: base.into(),
        user_id: 7,
        device_id: "device-1".into(),
        space_id: "7".into(),
        account_id: "current".into(),
    };
    settings::update(dir.path(), |value| {
        value.runtime.last_error = Some(refresh_error.into());
        value.runtime.sources.insert(
            "current".into(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                last_error: Some("刷新登录状态失败（HTTP 404），请稍后重试。".into()),
                retry_after: Some("2099-01-01T00:00:00Z".into()),
                failures: 2,
                ..Default::default()
            },
        );
        value.runtime.sources.insert(
            "other".into(),
            config_runtime::Source {
                owner: Some(settings::UploadOwner {
                    user_id: 8,
                    account_id: "other".into(),
                    ..owner.clone()
                }),
                last_error: Some(refresh_error.into()),
                ..Default::default()
            },
        );
        value.runtime.sources.insert(
            "network".into(),
            config_runtime::Source {
                owner: Some(settings::UploadOwner {
                    account_id: "network".into(),
                    ..owner
                }),
                last_error: Some("网络暂时不可用".into()),
                ..Default::default()
            },
        );
        Ok(())
    })
    .unwrap();

    clear_recovered_refresh_errors(dir.path(), base, "old-access");
    assert_eq!(
        settings::load(dir.path())
            .unwrap()
            .runtime
            .last_error
            .as_deref(),
        Some(refresh_error)
    );

    clear_recovered_refresh_errors(dir.path(), base, &token);
    let runtime = settings::load(dir.path()).unwrap().runtime;
    assert!(runtime.last_error.is_none());
    let current = &runtime.sources["current"];
    assert!(current.last_error.is_none());
    assert!(current.retry_after.is_none());
    assert_eq!(current.failures, 0);
    assert_eq!(
        runtime.sources["other"].last_error.as_deref(),
        Some(refresh_error)
    );
    assert_eq!(
        runtime.sources["network"].last_error.as_deref(),
        Some("网络暂时不可用")
    );
}

#[test]
fn missing_device_session_endpoint_is_not_retried_on_every_registration() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    settings_for(dir.path(), &base);
    let original = credentials(&base, "synthetic-access");
    desktop_credentials::save(dir.path(), &original).unwrap();
    let registration = DevifyDeviceResult {
        device_id: "device-1".into(),
        label: "Test device".into(),
        platform: "macos".into(),
        status: "active".into(),
        generation: desktop_credentials::generation().unwrap(),
        summary_config_version: None,
    };
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut request = [0u8; 4096];
        let size = socket.read(&mut request).unwrap();
        assert!(request[..size].starts_with(b"POST /api/v1/auth/desktop/session "));
        socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (saved, generation) = runtime
        .block_on(establish_device_session(dir.path(), &base, &registration))
        .unwrap();
    server.join().unwrap();
    assert!(saved == original);
    assert_eq!(generation, registration.generation);

    // The server has stopped, so a second network request would fail.
    let (saved, generation) = runtime
        .block_on(establish_device_session(dir.path(), &base, &registration))
        .unwrap();
    assert!(saved == original);
    assert_eq!(generation, registration.generation);
}

#[test]
fn rejected_access_can_force_refresh_before_its_local_expiry() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    settings_for(dir.path(), &base);
    let payload = URL_SAFE_NO_PAD.encode(format!("{{\"exp\":{}}}", chrono::Utc::now().timestamp() + 3600));
    desktop_credentials::save(dir.path(), &credentials(&base, &format!("x.{payload}.x"))).unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let size = socket.read(&mut request).unwrap();
        assert!(String::from_utf8_lossy(&request[..size]).starts_with("POST /api/v1/auth/token/refresh "));
        let body = r#"{"access":"refreshed-token"}"#;
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut cleared = None;
    let generation = desktop_credentials::generation().unwrap();
    let stale = runtime.block_on(devify_access_token_resolve(dir.path(), &base, &mut cleared, Some(generation.wrapping_sub(1)))).unwrap_err();
    assert!(matches!(stale, DevifyTokenError::Unavailable(_)));
    assert!(cleared.is_none());
    assert_eq!(desktop_credentials::generation().unwrap(), generation);
    assert_eq!(runtime.block_on(devify_access_token_resolve(dir.path(), &base, &mut cleared, Some(generation))).unwrap(), "refreshed-token");
    assert_eq!(desktop_credentials::load(dir.path(), &base).unwrap().access, "refreshed-token");
    server.join().unwrap();
}

#[test]
fn desktop_login_config_reports_html_as_service_configuration_error() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("network-connection.json"), r#""direct""#).unwrap();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let size = socket.read(&mut request).unwrap();
        let path = "/api/v1/auth/desktop/config";
        assert!(String::from_utf8_lossy(&request[..size]).starts_with(&format!("GET {path} ")));
        let body = "<html>not the login API</html>";
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let browser_flow_id = diagnostics::flow::id();
    let error = match runtime.block_on(devify_auth_config(dir.path(), &base, &browser_flow_id)) {
        Ok(_) => panic!("HTML cannot be a login configuration"),
        Err(error) => error,
    };
    assert!(error.contains("服务端登录配置响应无效"));
    let snapshot = diagnostics::snapshot(dir.path(), 0);
    let lines = snapshot["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 4);
    assert!(lines[2].as_str().unwrap().contains("status=200"));
    assert!(lines[3].as_str().unwrap().contains("flow.auth_config.failure"));
    assert!(lines[3].as_str().unwrap().contains("reason=invalid_response"));
    assert!(lines.iter().all(|line| line.as_str().unwrap().contains(&browser_flow_id)));
    server.join().unwrap();
}

#[test]
fn concurrent_reads_refresh_once_at_the_access_token_threshold() {
    let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    settings_for(dir.path(), &base);
    let token = |ttl| {
        let exp = chrono::Utc::now().timestamp() + ttl;
        format!(
            "x.{}.x",
            URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{exp}}}"#))
        )
    };
    desktop_credentials::save(dir.path(), &credentials(&base, &token(60_i64))).unwrap();
    let renewed = token(3600_i64);
    let body = serde_json::json!({"access": renewed, "refresh": "rotated"}).to_string();
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let size = socket.read(&mut request).unwrap();
        assert!(String::from_utf8_lossy(&request[..size])
            .starts_with("POST /api/v1/auth/token/refresh "));
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (first, second) = tokio::join!(
            devify_access_token_async(dir.path(), &base),
            devify_access_token_async(dir.path(), &base)
        );
        assert_eq!(first.unwrap(), renewed);
        assert_eq!(second.unwrap(), renewed);
    });
    server.join().unwrap();
    assert_eq!(
        desktop_credentials::load(dir.path(), &base)
            .unwrap()
            .refresh,
        "rotated"
    );
}
