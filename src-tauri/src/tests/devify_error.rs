use super::*;
use serde_json::json;

#[test]
fn reads_detail_nested_in_the_api_envelope() {
    let payload = json!({
        "code": "user_not_found",
        "message": "failed",
        "data": {"detail": "User not found", "code": "user_not_found"}
    });
    assert_eq!(
        devify_error_message(&payload).as_deref(),
        Some("User not found")
    );
}

#[test]
fn reads_validation_field_errors_nested_in_the_envelope() {
    let payload = json!({
        "code": 400,
        "message": "failed",
        "data": {"title": ["不能为空。"], "period": ["周期无效。"]}
    });
    let message = devify_error_message(&payload).expect("message");
    assert!(message.contains("title：不能为空。"), "{message}");
    assert!(message.contains("period：周期无效。"), "{message}");
}

#[test]
fn falls_back_to_plain_top_level_errors() {
    let payload = json!({"detail": "Method \"GET\" not allowed."});
    assert_eq!(
        devify_error_message(&payload).as_deref(),
        Some("Method \"GET\" not allowed.")
    );
}

#[test]
fn ignores_empty_error_payloads() {
    assert_eq!(devify_error_message(&json!({})), None);
}

#[test]
fn falls_back_when_no_reason_is_present() {
    assert_eq!(
        devify_error_text(&json!({}), "服务端拒绝了请求"),
        "服务端拒绝了请求"
    );
}

#[test]
fn points_at_space_selection_when_the_space_is_gone() {
    assert_eq!(
        devify_friendly_error(reqwest::StatusCode::NOT_FOUND, "Space not found."),
        "当前 空间不存在或无权访问，请在「设置 / 账户」重新选择空间。"
    );
    assert_eq!(
        devify_friendly_error(reqwest::StatusCode::NOT_FOUND, "Event not found."),
        "Event not found."
    );
}

#[test]
fn password_login_preserves_http_failures_without_exposing_response_bodies() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("network-connection.json"), r#""direct""#).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        for (status, body, expected) in [
            (400, r#"{"code":400,"data":{"non_field_errors":["Unable to log in with provided credentials."]}}"#, Err("用户名或密码不正确。")),
            (400, r#"{"message":"synthetic-response-secret"}"#, Err("密码登录失败：服务端返回 HTTP 400，请重试。")),
            (401, "<html>Login required</html>", Err("密码登录失败：服务端返回 HTTP 401，请重试。")),
            (429, "{}", Err("密码登录失败：请求过于频繁，请稍后重试。")),
            (503, "{}", Err("密码登录失败：服务端暂不可用，请稍后重试。")),
            (504, "<html>synthetic-response-secret</html>", Err("密码登录失败：服务端暂不可用，请稍后重试。")),
            (200, "<html>synthetic-response-secret</html>", Err("读取登录响应失败：服务端响应无效，请稍后重试。")),
            (200, "{}", Err("登录响应缺少凭据，请稍后重试。")),
            (200, r#"{"data":{"access":"fixture-access","refresh":"fixture-refresh"}}"#, Ok(("fixture-access", "fixture-refresh"))),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let status = reqwest::StatusCode::from_u16(status).unwrap();
            let app = axum::Router::new().route("/api/v1/auth/login", axum::routing::post(
                move |axum::Json(input): axum::Json<serde_json::Value>| async move {
                    assert_eq!(input["username"], "fixture-user");
                    assert_eq!(input["password"], "synthetic-password-secret");
                    (status, body)
                },
            ));
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let actual = request_password_login(root.path(), &base, "fixture-user", "synthetic-password-secret").await;
            server.abort();
            assert_eq!(
                actual.as_ref().map(|(access, refresh)| (access.as_str(), refresh.as_str())).map_err(String::as_str),
                expected,
                "status {status}",
            );
        }
    });
    let logs = diagnostics::snapshot(root.path(), 0).to_string();
    assert!(logs.contains("status=429") && logs.contains("reason=rate_limited"));
    assert!(logs.contains("status=504") && logs.contains("reason=gateway_status"));
    for private in ["synthetic-response-secret", "synthetic-password-secret", "fixture-user", "fixture-access", "fixture-refresh"] {
        assert!(!logs.contains(private));
    }
}

#[test]
fn password_login_without_an_http_response_is_not_a_rejection() {
    use tokio::io::AsyncReadExt;

    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("network-connection.json"), r#""direct""#).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut method = [0; 4];
            stream.read_exact(&mut method).await.unwrap();
            assert_eq!(&method, b"POST");
            // Drop the socket without any response headers.
        });
        let error = tokio::time::timeout(Duration::from_secs(5),
            request_password_login(root.path(), &base, "fixture-user", "synthetic-password-secret"),
        ).await.unwrap().unwrap_err();
        server.await.unwrap();
        assert!(error.starts_with("密码登录失败：") && error.contains("请重试"), "{error}");
        assert!(!error.contains("密码不正确") && !error.contains("服务端暂不可用"), "{error}");
    });
    let logs = diagnostics::snapshot(root.path(), 0).to_string();
    assert!(!logs.contains("status=") && !logs.contains("synthetic-password-secret"));
}
