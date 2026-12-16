use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::io::{Read, Write};
use std::net::TcpListener;

fn args(value: Value) -> Args {
    serde_json::from_value(value).unwrap()
}
fn token() -> String {
    token_for(91)
}
fn token_for(user_id: i64) -> String {
    format!(
        "e30.{}.sig",
        URL_SAFE_NO_PAD.encode(json!({"user_id":user_id, "exp":4102444800_i64}).to_string())
    )
}
fn fixture(base: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    crate::settings::update(dir.path(), |s| {
        s.devify.base_url = base.into();
        s.devify.active_space_id = Some("space-91".into());
        Ok(())
    })
    .unwrap();
    crate::desktop_credentials::save(
        dir.path(),
        &crate::desktop_credentials::Credentials {
            base_url: base.into(),
            access: token(),
            refresh: String::new(),
            device_session: None,
            session_device_id: None,
        },
    )
    .unwrap();
    crate::entitlements::write_snapshot(
        dir.path(),
        &crate::entitlements::Snapshot {
            user_id: Some(91),
            base_url: base.into(),
            enforced: true,
            features: vec![
                "bridge.mcp".into(),
                "cloud.events".into(),
                "cloud.reports".into(),
                "cloud.topics".into(),
            ],
            source: "server".into(),
            fetched_at: chrono::Utc::now().timestamp(),
            ..Default::default()
        },
    );
    dir
}
fn run<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}
fn mock_server(
    status: u16,
    body: Value,
    change: impl FnOnce() + Send + 'static,
) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        while !bytes.windows(4).any(|s| s == b"\r\n\r\n") {
            let n = socket.read(&mut buffer).unwrap();
            assert!(n > 0);
            bytes.extend_from_slice(&buffer[..n]);
        }
        change();
        let text = json!({"data":body}).to_string();
        write!(socket,"HTTP/1.1 {status} Result\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",text.len()).unwrap();
        String::from_utf8(bytes).unwrap()
    });
    (base, handle)
}
#[test]
fn queries_are_bounded_encoded_and_resource_specific() {
    let q = args(
        json!({"space_id":"space-91","page":2,"page_size":2,"viewer_relevance":"my_todo","status":"unfinished","q":"报价 &合同"}),
    );
    assert_eq!(q.path("todos","space-91").unwrap(),"/api/v1/spaces/space-91/events?page=2&page_size=2&viewer_relevance=my_todo&status=unfinished&q=%E6%8A%A5%E4%BB%B7+%26%E5%90%88%E5%90%8C&include_relevance_counts=true");
    for input in [
        json!({"page":0}),
        json!({"page_size":101}),
        json!({"id":0}),
        json!({"viewer_relevance":"mine"}),
        json!({"q":"x".repeat(201)}),
    ] {
        assert!(args(input).path("todos", "space-91").is_err());
    }
    assert!(args(json!({"q":"ignored"}))
        .path("reports", "space-91")
        .is_err());
    assert!(args(json!({"id":1,"page":2}))
        .path("topic-reports", "space-91")
        .is_err());
    assert!(serde_json::from_value::<Args>(json!({"url":"https://outside.invalid"})).is_err());
    assert!(args(json!({})).path("generate", "space-91").is_err());
}
#[test]
fn cloud_context_and_invalid_requests_do_not_contact_the_server() {
    let dir = fixture("https://example.invalid");
    let context = run(read(dir.path(), "context", Args::default())).unwrap();
    assert_eq!(context["space_id"], "space-91");
    assert!(!context.to_string().contains(&token()));
    assert!(run(read(dir.path(), "todos", args(json!({"space_id":"other"})))).is_err());
    let mut snapshot = crate::entitlements::load(dir.path()).unwrap();
    snapshot.features.clear();
    crate::entitlements::write_snapshot(dir.path(), &snapshot);
    assert_eq!(
        run(read(dir.path(), "context", Args::default()))
            .unwrap_err()
            .status,
        403
    );
    crate::desktop_credentials::clear(dir.path()).unwrap();
    assert!(run(read(dir.path(), "context", Args::default())).is_err());
}
#[test]
fn list_preserves_server_pages_filters_and_evidence() {
    let body = json!({"list":[{"id":7,"space_id":"space-91","viewer_relevance":"my_todo","status":"in_progress","evidence":[{"message_id":91}]}],"pagination":{"page":2,"next":"https://server.invalid/page3","total":7},"relevance_counts":{"my_todo":7,"related":0,"other":0},"completion_filter_supported":true,"search_supported":true});
    let (base, server) = mock_server(200, body, || {});
    let dir = fixture(&base);
    let value=run(read(dir.path(),"todos",args(json!({"space_id":"space-91","page":2,"page_size":2,"status":"unfinished","viewer_relevance":"my_todo"})))).unwrap();
    assert_eq!(value["list"][0]["status"], "in_progress");
    assert_eq!(value["list"][0]["evidence"][0]["message_id"], 91);
    assert_eq!(value["next_page"], 3);
    assert_eq!(value["pagination"]["total"], 7);
    let request = server.join().unwrap();
    assert!(request.starts_with("GET /api/v1/spaces/space-91/events?page=2&page_size=2"));
    assert!(request.contains("viewer_relevance=my_todo&status=unfinished"));
}
#[test]
fn details_preserve_report_body_period_status_and_topic_membership() {
    let body = json!({"id":9,"space_id":"space-91","body":"Existing report body","period_start":"2026-11-01","period_end":"2026-11-07","status":"ready","source_info":{"kind":"topic_subscription","subscription_id":3},"sections":[{"title":"Progress"}]});
    let (base, server) = mock_server(200, body.clone(), || {});
    let dir = fixture(&base);
    let value = run(read(
        dir.path(),
        "report",
        args(json!({"space_id":"space-91","id":9})),
    ))
    .unwrap();
    assert_eq!(value["item"], body);
    assert_eq!(value["source"], "remote");
    assert!(server.join().unwrap().starts_with("GET /api/v1/reports/9 "));
}
#[test]
fn errors_and_cross_space_details_are_not_empty_successes() {
    for status in [401, 403, 404] {
        let (base, server) = mock_server(status, json!({"detail":"denied"}), || {});
        let dir = fixture(&base);
        assert_eq!(
            run(read(
                dir.path(),
                "todo",
                args(json!({"space_id":"space-91","id":7}))
            ))
            .unwrap_err()
            .status,
            status
        );
        server.join().unwrap();
    }
    for body in [json!({"id":7,"space_id":"other"}), json!({"id":7})] {
        let (base, server) = mock_server(200, body, || {});
        let dir = fixture(&base);
        assert!(run(read(
            dir.path(),
            "todo",
            args(json!({"space_id":"space-91","id":7}))
        ))
        .is_err());
        server.join().unwrap();
    }
}
#[test]
fn old_responses_are_discarded_after_identity_changes() {
    for change in [
        "logout",
        "space",
        "service",
        "account",
        "login",
        "space-aba",
    ] {
        let (tx, rx) = std::sync::mpsc::channel::<std::path::PathBuf>();
        let (base, server) = mock_server(200, json!({"id":7,"space_id":"space-91"}), move || {
            let data = rx.recv().unwrap();
            if change == "logout" {
                crate::desktop_credentials::clear(&data).unwrap();
            } else if change == "login" {
                let settings = crate::settings::load(&data).unwrap();
                let credentials =
                    crate::desktop_credentials::load(&data, &settings.devify.base_url).unwrap();
                // Even a re-login issuing the same token must invalidate the old response.
                crate::desktop_credentials::save(&data, &credentials).unwrap();
            } else if change == "space-aba" {
                crate::settings::update(&data, |s| {
                    s.devify.active_space_id = Some("other".into());
                    Ok(())
                })
                .unwrap();
                crate::settings::update(&data, |s| {
                    s.devify.active_space_id = Some("space-91".into());
                    Ok(())
                })
                .unwrap();
            } else {
                crate::settings::update(&data, |s| {
                    match change {
                        "space" => s.devify.active_space_id = Some("other".into()),
                        "service" => s.devify.base_url = "https://other.invalid".into(),
                        _ => s.active_account_id = "another-source".into(),
                    };
                    Ok(())
                })
                .unwrap();
            }
        });
        let dir = fixture(&base);
        tx.send(dir.path().into()).unwrap();
        assert!(
            run(read(
                dir.path(),
                "todo",
                args(json!({"space_id":"space-91","id":7}))
            ))
            .is_err(),
            "{change}"
        );
        server.join().unwrap();
    }
}
#[test]
fn topic_reports_are_explicitly_bounded_and_association_is_checked() {
    let rows:Vec<_>=(1..=50).map(|id|json!({"id":id,"space_id":"space-91","source_info":{"subscription_id":3},"status":"queued"})).collect();
    let (base, server) = mock_server(200, json!(rows), || {});
    let dir = fixture(&base);
    let value = run(read(
        dir.path(),
        "topic-reports",
        args(json!({"space_id":"space-91","id":3})),
    ))
    .unwrap();
    assert_eq!(value["history_complete"], false);
    assert_eq!(value["server_limit"], 50);
    assert_eq!(value["topic_id"], 3);
    assert!(server
        .join()
        .unwrap()
        .starts_with("GET /api/v1/topics/3/reports "));
    let (base, server) = mock_server(
        200,
        json!([{"id":1,"space_id":"space-91","source_info":{"subscription_id":4}}]),
        || {},
    );
    let dir = fixture(&base);
    assert!(run(read(
        dir.path(),
        "topic-reports",
        args(json!({"space_id":"space-91","id":3}))
    ))
    .is_err());
    server.join().unwrap();
}

#[test]
fn http_and_mcp_share_the_cloud_handler_and_keep_local_authentication() {
    let dir = fixture("https://example.invalid");
    let state = super::super::AppState {
        app_data: dir.path().into(),
        token: Some("local-test-token".into()),
        base_url: "http://127.0.0.1:0".into(),
        next_session: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1)),
        sessions: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
    };
    let response = run(super::super::api_cloud(
        axum::extract::State(state.clone()),
        axum::http::HeaderMap::new(),
        axum::extract::Path("context".into()),
        axum::extract::Query(Args::default()),
    ));
    assert_eq!(response.status(), 401);
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("authorization", "Bearer local-test-token".parse().unwrap());
    let response = run(super::super::api_cloud(
        axum::extract::State(state),
        headers,
        axum::extract::Path("context".into()),
        axum::extract::Query(Args::default()),
    ));
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let bytes = run(axum::body::to_bytes(response.into_body(), 2 * 1024 * 1024)).unwrap();
    let http: Value = serde_json::from_slice(&bytes).unwrap();
    let rpc=run(super::super::handle_rpc(
        dir.path(),
        json!({"jsonrpc":"2.0","id":91,"method":"tools/call","params":{"name":"aimychats_get_cloud_context","arguments":{}}}),
        &mut CompletionAttempt::default(),
    )).unwrap();
    let mcp: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(http, mcp);
    let denied = run(super::super::call_tool(
        dir.path(),
        "aimychats_list_todos",
        &json!({"arguments":{"space_id":"other"}}),
        &mut CompletionAttempt::default(),
    ));
    assert_eq!(denied["isError"], true);
}

#[test]
fn empty_and_queued_failed_reports_remain_distinct_and_topics_page_locally() {
    let (base, server) = mock_server(
        200,
        json!({"list":[],"pagination":{"page":1,"next":null,"total":0}}),
        || {},
    );
    let dir = fixture(&base);
    let empty = run(read(
        dir.path(),
        "reports",
        args(json!({"space_id":"space-91"})),
    ))
    .unwrap();
    assert_eq!(empty["list"], json!([]));
    assert_eq!(empty["next_page"], Value::Null);
    server.join().unwrap();
    for status in ["queued", "failed"] {
        let (base, server) = mock_server(
            200,
            json!({"id":7,"space_id":"space-91","status":status,"body":""}),
            || {},
        );
        let dir = fixture(&base);
        let result = run(read(
            dir.path(),
            "report",
            args(json!({"space_id":"space-91","id":7})),
        ))
        .unwrap();
        assert_eq!(result["item"]["status"], status);
        assert_eq!(result["item"]["body"], "");
        server.join().unwrap();
    }
    let items:Vec<_>=(1..=3).map(|id|json!({"id":id,"space_id":"space-91","instruction":"Configuration, not report text"})).collect();
    let (base, server) = mock_server(200, json!(items), || {});
    let dir = fixture(&base);
    let page = run(read(
        dir.path(),
        "topics",
        args(json!({"space_id":"space-91","page":2,"page_size":1})),
    ))
    .unwrap();
    assert_eq!(page["list"][0]["id"], 2);
    assert_eq!(page["next_page"], 3);
    assert_eq!(page["pagination"]["total"], 3);
    assert!(server
        .join()
        .unwrap()
        .starts_with("GET /api/v1/spaces/space-91/topics "));
}

#[test]
fn unsupported_filters_and_overlarge_responses_fail_explicitly() {
    let (base, server) = mock_server(
        200,
        json!({"list":[],"pagination":{"page":1,"next":null}}),
        || {},
    );
    let dir = fixture(&base);
    assert!(run(read(
        dir.path(),
        "todos",
        args(json!({"space_id":"space-91","status":"done"}))
    ))
    .is_err());
    server.join().unwrap();
    let (base, server) = mock_server(
        200,
        json!({"id":7,"space_id":"space-91","body":"x".repeat(2*1024*1024)}),
        || {},
    );
    let dir = fixture(&base);
    assert!(run(read(
        dir.path(),
        "report",
        args(json!({"space_id":"space-91","id":7}))
    ))
    .unwrap_err()
    .message
    .contains("2 MiB"));
    server.join().unwrap();
}

#[test]
fn live_http_and_sse_share_the_completion_handler() {
    run(async {
        let (dir, upstream) = event_server().await;
        let reserved = TcpListener::bind("127.0.0.1:0").unwrap();
        let bind = reserved.local_addr().unwrap().to_string();
        drop(reserved);
        let base = format!("http://{bind}");
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let data = dir.path().to_path_buf();
        let service = tokio::spawn(super::super::start(
            data,
            bind,
            Some("local-test-token".into()),
            Some(ready_tx),
            Some(stop_rx),
        ));
        ready_rx.await.unwrap().unwrap();
        let client = reqwest::Client::new();
        assert_eq!(
            client
                .get(format!("{base}/api/cloud/context"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            client
                .post(format!("{base}/api/cloud/reports"))
                .bearer_auth("local-test-token")
                .send()
                .await
                .unwrap()
                .status(),
            405
        );
        let completion = format!("{base}/api/cloud/event-complete");
        assert_eq!(client.get(&completion).send().await.unwrap().status(), 405);
        for token in [None, Some("wrong-local-token")] {
            let request = client.post(&completion).json(
                &json!({"space_id":"space-91","id":7,"completion_ref":"a".repeat(64)}),
            );
            let request = if let Some(token) = token { request.bearer_auth(token) } else { request };
            assert_eq!(request.send().await.unwrap().status(), 401);
        }
        assert!(upstream.lock().unwrap().requests.is_empty());
        let context: Value = client
            .get(format!("{base}/api/cloud/context"))
            .bearer_auth("local-test-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(context["space_id"], "space-91");
        let mut sse = client
            .get(format!("{base}/sse"))
            .bearer_auth("local-test-token")
            .send()
            .await
            .unwrap();
        async fn event(response: &mut reqwest::Response) -> String {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut text = String::new();
                while !text.contains("\n\n") {
                    text.push_str(
                        std::str::from_utf8(&response.chunk().await.unwrap().unwrap()).unwrap(),
                    );
                }
                text
            })
            .await
            .unwrap()
        }
        let initial = event(&mut sse).await;
        let endpoint = initial
            .lines()
            .find_map(|s| s.strip_prefix("data: "))
            .unwrap();
        assert!(endpoint.starts_with("/messages?sessionId="));
        let posted = client
            .post(format!("{base}{endpoint}"))
            .bearer_auth("local-test-token")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
            .send()
            .await
            .unwrap();
        assert_eq!(posted.status(), 202);
        let message = event(&mut sse).await;
        let rpc: Value = serde_json::from_str(
            message
                .lines()
                .find_map(|s| s.strip_prefix("data: "))
                .unwrap(),
        )
        .unwrap();
        let tools = rpc["result"]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|v| v["name"] == "aimychats_get_report"));
        let write = tools.iter().find(|v| v["name"] == "aimychats_complete_event").unwrap();
        assert_eq!(write["inputSchema"]["required"], json!(["space_id","id","completion_ref"]));
        assert_eq!(write["inputSchema"]["additionalProperties"], false);
        assert_eq!(write["annotations"]["readOnlyHint"], false);
        assert_eq!(write["annotations"]["idempotentHint"], false);

        let detail: Value = client
            .get(format!("{base}/api/cloud/todo?space_id=space-91&id=7"))
            .bearer_auth("local-test-token")
            .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert_eq!(upstream.lock().unwrap().requests.len(), 1, "detail and discovery only read");
        let input = json!({"space_id":"space-91","id":7,"completion_ref":detail["completion_ref"]});
        let posted = client.post(format!("{base}{endpoint}"))
            .bearer_auth("local-test-token")
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":"aimychats_complete_event","arguments":input
            }}))
            .send().await.unwrap();
        assert_eq!(posted.status(), 202);
        let message = event(&mut sse).await;
        let rpc: Value = serde_json::from_str(message.lines()
            .find_map(|s| s.strip_prefix("data: ")).unwrap()).unwrap();
        let receipt: Value = serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(receipt["outcome"], "completed");
        let receipt: Value = client.post(&completion)
            .bearer_auth("local-test-token")
            .json(&input)
            .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert_eq!(receipt["outcome"], "already_done");
        assert_eq!(upstream.lock().unwrap().requests.iter()
            .filter(|(method, _)| method == axum::http::Method::PATCH).count(), 1);

        drop(sse);
        stop_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), service)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    });
}

struct EventServer {
    item: Value,
    requests: Vec<(axum::http::Method, Value)>,
    patch_reply: Option<(axum::http::StatusCode, Value)>,
    after_read: Option<Box<dyn FnOnce() + Send>>,
    pause: Option<(axum::http::Method, tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>,
    lose_patch_reply: bool,
}

async fn event_server() -> (tempfile::TempDir, std::sync::Arc<std::sync::Mutex<EventServer>>) {
    use axum::{body::{to_bytes, Body}, extract::{Request, State}, http::Method,
        response::{IntoResponse, Response}, routing::any, Json, Router};
    use std::sync::{Arc, Mutex};

    let server = Arc::new(Mutex::new(EventServer {
        item: json!({
            "id":7,"space_id":"space-91","uuid":"5c85e110-48fe-44ad-83eb-c7e41aa22191",
            "updated_at":"2026-12-16T09:00:00Z","title":"Test event","status":"open",
            "content":"Keep this","note_ids":[4]
        }),
        requests: vec![],
        patch_reply: None,
        after_read: None,
        pause: None,
        lose_patch_reply: false,
    }));
    let app = Router::new().route("/api/v1/events/7", any(
        |State(server): State<Arc<Mutex<EventServer>>>, request: Request<Body>| async move {
            let (head, body) = request.into_parts();
            assert_eq!(head.headers["authorization"], format!("Bearer {}", token()));
            let body = to_bytes(body, 8192).await.unwrap();
            let body = if body.is_empty() { Value::Null } else { serde_json::from_slice(&body).unwrap() };
            let (reply, pause, lose_reply) = {
                let mut server = server.lock().unwrap();
                server.requests.push((head.method.clone(), body.clone()));
                if head.method == Method::PATCH {
                    assert_eq!(body, json!({"status":"done"}));
                    if let Some((status, body)) = server.patch_reply.clone() {
                        return (status, Json(body)).into_response();
                    }
                    server.item["status"] = json!("done");
                    server.item["updated_at"] = json!("2026-12-16T09:05:00Z");
                } else {
                    assert_eq!(head.method, Method::GET);
                    if let Some(change) = server.after_read.take() {
                        change();
                    }
                }
                let pause = if server.pause.as_ref().is_some_and(|(method, _, _)| *method == head.method) {
                    server.pause.take()
                } else {
                    None
                };
                (Json(json!({"data":server.item})), pause, head.method == Method::PATCH && server.lose_patch_reply)
            };
            if let Some((_, reached, proceed)) = pause {
                let _ = reached.send(());
                let _ = proceed.await;
            }
            if lose_reply {
                let error = std::io::Error::from(std::io::ErrorKind::ConnectionAborted);
                return Response::new(Body::from_stream(tokio_stream::once(Err::<&str, _>(error))));
            }
            reply.into_response()
        }
    )).with_state(server.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = fixture(&format!("http://{}", listener.local_addr().unwrap()));
    set_event_write_permission(dir.path(), true);
    tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
    (dir, server)
}

fn set_event_write_permission(data: &Path, allow: bool) {
    let mut snapshot = crate::entitlements::load(data).unwrap();
    snapshot.features.retain(|key| key != "cloud.events.write");
    if allow {
        snapshot.features.push("cloud.events.write".into());
    }
    crate::entitlements::write_snapshot(data, &snapshot);
}

async fn event_detail(data: &Path) -> Value {
    read(data, "todo", args(json!({"space_id":"space-91","id":7}))).await.unwrap()
}

async fn completion_args(data: &Path) -> Value {
    let detail = event_detail(data).await;
    assert!(detail["completion_ref"].as_str().is_some(), "missing completion reference: {detail}");
    json!({"space_id":"space-91","id":7,"completion_ref":detail["completion_ref"]})
}

async fn complete(data: &Path, input: &Value) -> (bool, Value) {
    let result = super::super::call_tool(
        data, "aimychats_complete_event", &json!({"arguments":input}), &mut CompletionAttempt::default(),
    ).await;
    let text = result["content"][0]["text"].as_str().unwrap();
    (result["isError"] == true, serde_json::from_str(text).unwrap_or_else(|_| json!(text)))
}

#[test]
fn event_completion_only_patches_done_and_never_repeats_a_finished_write() {
    use axum::http::Method;
    run(async {
        let (dir, server) = event_server().await;
        let input = completion_args(dir.path()).await;
        assert_eq!(server.lock().unwrap().requests, vec![(Method::GET, Value::Null)]);
        let notification = json!({"method":"tools/call","params":{"name":"aimychats_complete_event","arguments":input}});
        assert!(super::super::handle_rpc(dir.path(), notification, &mut CompletionAttempt::default()).await.is_none());
        assert_eq!(server.lock().unwrap().requests.len(), 1, "a notification must not write");
        let (failed, result) = complete(dir.path(), &input).await;
        assert!(!failed, "{result}");
        assert_eq!(result["outcome"], "completed");
        assert_eq!(result["item"], json!({"id":7,"title":"Test event","status":"done"}));
        let (failed, result) = complete(dir.path(), &input).await;
        assert!(!failed, "{result}");
        assert_eq!(result["outcome"], "already_done");
        let server = server.lock().unwrap();
        assert_eq!(server.requests.iter().filter(|(method, _)| method == Method::PATCH).count(), 1);
        assert_eq!(server.item["content"], "Keep this");
    });
}

#[test]
fn event_completion_fails_closed_on_ambiguous_scope_and_missing_permissions() {
    run(async {
        let (dir, server) = event_server().await;
        let input = completion_args(dir.path()).await;
        for (key, value) in [
            ("status", json!("open")),
            ("id", json!([7, 8])),
            ("id", json!(0)),
            ("id", json!(8)),
            ("space_id", json!("other")),
            ("completion_ref", json!("")),
        ] {
            let mut altered = input.clone();
            altered[key] = value;
            assert!(complete(dir.path(), &altered).await.0, "{altered}");
        }
        assert_eq!(server.lock().unwrap().requests.len(), 1);

        // A space switch and return must still invalidate a prior review.
        for space in ["space-92", "space-91"] {
            crate::settings::update(dir.path(), |s| {
                s.devify.active_space_id = Some(space.into());
                Ok(())
            }).unwrap();
        }
        assert_eq!(complete(dir.path(), &input).await.1["status"], 409);
        assert_eq!(server.lock().unwrap().requests.len(), 1);
        let input = completion_args(dir.path()).await;

        let snapshot = crate::entitlements::load(dir.path()).unwrap();
        for capability in ["bridge.mcp", "cloud.events"] {
            let mut restricted = snapshot.clone();
            restricted.features.retain(|key| key != capability);
            crate::entitlements::write_snapshot(dir.path(), &restricted);
            let (failed, result) = complete(dir.path(), &input).await;
            assert!(failed, "{result}");
            assert_eq!(result["status"], 403, "missing {capability}");
            assert_eq!(result["code"], "completion_not_submitted");
            assert_eq!(server.lock().unwrap().requests.len(), 2);
        }

        crate::entitlements::write_snapshot(dir.path(), &snapshot);
        crate::settings::update(dir.path(), |s| {
            s.connectors.wechat_enabled = false;
            s.connectors.whatsapp_enabled = false;
            Ok(())
        }).unwrap();
        assert_eq!(complete(dir.path(), &input).await.1["code"], "completion_not_submitted");
        assert_eq!(server.lock().unwrap().requests.len(), 2);
        crate::settings::update(dir.path(), |s| {
            s.connectors.wechat_enabled = true;
            Ok(())
        }).unwrap();
        let mut legacy = snapshot;
        legacy.enforced = false;
        legacy.source = "unsupported".into();
        crate::entitlements::write_snapshot(dir.path(), &legacy);
        assert!(event_detail(dir.path()).await.get("completion_ref").is_none());
        assert_eq!(complete(dir.path(), &input).await.1["status"], 403);
        assert_eq!(server.lock().unwrap().requests.len(), 3);
        crate::desktop_credentials::clear(dir.path()).unwrap();
        assert_eq!(complete(dir.path(), &input).await.1["status"], 401);
        let server = server.lock().unwrap();
        assert_eq!(server.requests.len(), 3);
        assert_eq!(server.item["status"], "open");
    });
}

#[test]
fn event_completion_uses_server_edit_permission_not_a_separate_plan_grant() {
    use axum::http::{Method, StatusCode};
    run(async {
        for (enforced, plan_write, allowed) in [
            (true, true, true),
            (true, false, true),
            (false, false, true),
            (true, false, false),
            (true, true, false),
        ] {
            let (dir, server) = event_server().await;
            set_event_write_permission(dir.path(), plan_write);
            let mut snapshot = crate::entitlements::load(dir.path()).unwrap();
            snapshot.enforced = enforced;
            crate::entitlements::write_snapshot(dir.path(), &snapshot);
            let context = read(dir.path(), "context", Args::default()).await.unwrap();
            assert_eq!(context["can_complete_event"], true, "enforced={enforced}, plan_write={plan_write}");
            assert_eq!(context["read_only"], false);
            let input = completion_args(dir.path()).await;
            if !allowed {
                server.lock().unwrap().patch_reply = Some((StatusCode::FORBIDDEN, json!({})));
            }
            let (failed, result) = complete(dir.path(), &input).await;
            assert_eq!(failed, !allowed, "{result}");
            if allowed {
                assert_eq!(result["outcome"], "completed");
            } else {
                assert_eq!(result["code"], "completion_rejected");
                assert_eq!(result["status"], 403);
            }
            let server = server.lock().unwrap();
            assert_eq!(server.item["status"], if allowed { "done" } else { "open" });
            assert_eq!(server.requests, vec![
                (Method::GET, Value::Null), (Method::GET, Value::Null),
                (Method::PATCH, json!({"status":"done"})),
            ]);
        }
    });
}

#[test]
fn event_completion_rejects_a_previous_account_or_service_even_with_the_same_space_and_id() {
    run(async {
        let (other, other_server) = event_server().await;
        let other_url = crate::settings::load(other.path()).unwrap().devify.base_url;
        for change_account in [true, false] {
            let (dir, server) = event_server().await;
            let input = completion_args(dir.path()).await;
            let mut snapshot = crate::entitlements::load(dir.path()).unwrap();
            let mut credentials = crate::desktop_credentials::load(dir.path(), &snapshot.base_url).unwrap();
            if change_account {
                credentials.access = token_for(92);
                snapshot.user_id = Some(92);
            } else {
                crate::settings::update(dir.path(), |s| {
                    s.devify.base_url = other_url.clone();
                    Ok(())
                }).unwrap();
                credentials.base_url = other_url.clone();
                snapshot.base_url = other_url.clone();
            }
            crate::desktop_credentials::save(dir.path(), &credentials).unwrap();
            crate::entitlements::write_snapshot(dir.path(), &snapshot);
            assert_eq!(complete(dir.path(), &input).await.1["status"], 409);
            assert_eq!(server.lock().unwrap().requests.len(), 1);
        }
        assert!(other_server.lock().unwrap().requests.is_empty());
    });
}

#[test]
fn event_completion_rechecks_the_event_and_reports_upstream_failures_without_replay() {
    use axum::http::{Method, StatusCode};
    run(async {
        let (dir, server) = event_server().await;
        let input = completion_args(dir.path()).await;
        server.lock().unwrap().item["space_id"] = json!("other");
        assert_eq!(complete(dir.path(), &input).await.1["status"], 403);
        assert_eq!(server.lock().unwrap().requests.len(), 2);
        server.lock().unwrap().item["space_id"] = json!("space-91");
        let path = dir.path().to_owned();
        server.lock().unwrap().after_read = Some(Box::new(move || {
            crate::settings::update(&path, |s| {
                s.devify.active_space_id = Some("other".into());
                Ok(())
            }).unwrap();
        }));
        assert!(complete(dir.path(), &input).await.0);
        assert_eq!(server.lock().unwrap().requests.len(), 3, "scope change during GET must prevent PATCH");
        crate::settings::update(dir.path(), |s| {
            s.devify.active_space_id = Some("space-91".into());
            Ok(())
        }).unwrap();
        let input = completion_args(dir.path()).await;
        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN, StatusCode::NOT_FOUND, StatusCode::GATEWAY_TIMEOUT, StatusCode::OK] {
            let before = server.lock().unwrap().requests.len();
            server.lock().unwrap().patch_reply = Some((status, json!({"data":{"id":7,"space_id":"space-91","status":"open"}})));
            let (failed, reply) = complete(dir.path(), &input).await;
            assert!(failed, "{reply}");
            if status.is_client_error() {
                assert_eq!(reply["status"], status.as_u16());
                assert_eq!(reply["code"], "completion_rejected");
                let expected = match status {
                    StatusCode::UNAUTHORIZED => "登录已失效",
                    StatusCode::FORBIDDEN => "无权编辑",
                    _ => "事件不存在",
                };
                assert!(reply["error"].as_str().unwrap().contains(expected), "{reply}");
            } else {
                assert_eq!(reply["code"], "completion_unconfirmed");
                assert!(!reply["error"].as_str().unwrap().contains("稍后重试"), "{reply}");
            }
            let start = &server.lock().unwrap().requests[before..];
            assert_eq!(start, &[(Method::GET, Value::Null), (Method::PATCH, json!({"status":"done"}))]);
        }
    });
}

#[test]
fn completion_rejects_progress_changes_but_accepts_the_same_already_done_event() {
    run(async {
        let (dir, server) = event_server().await;
        let input = completion_args(dir.path()).await;
        for (key, value) in [
            ("updated_at", json!("2026-12-16T09:01:00Z")),
            ("content", json!("New progress with the same timestamp")),
            ("note_ids", json!([4, 5])),
        ] {
            let reviewed = completion_args(dir.path()).await;
            server.lock().unwrap().item[key] = value;
            let (failed, reply) = complete(dir.path(), &reviewed).await;
            assert!(failed, "{reply}");
            assert_eq!(reply["code"], "event_changed");
            assert!(reply["error"].as_str().unwrap().contains("重新确认"));
        }
        server.lock().unwrap().item["status"] = json!("done");
        assert_eq!(complete(dir.path(), &input).await.1["outcome"], "already_done");
        server.lock().unwrap().item["uuid"] = json!("81fd4747-6e22-448f-9db2-7d18fe1924d9");
        assert_eq!(complete(dir.path(), &input).await.1["code"], "event_identity_changed");
        let error = read(dir.path(), "todo", args(input)).await.unwrap_err();
        assert_eq!(error.code, Some("event_identity_changed"), "readback must not accept the reused ID");
        assert!(server.lock().unwrap().requests.iter().all(|(method, _)| *method == reqwest::Method::GET));
    });
}

#[test]
fn unreliable_versions_never_authorize_completion() {
    run(async {
        let (dir, server) = event_server().await;
        let input = completion_args(dir.path()).await;
        for key in ["uuid", "updated_at", "content"] {
            let previous = std::mem::take(&mut server.lock().unwrap().item[key]);
            let detail = event_detail(dir.path()).await;
            assert!(detail.get("completion_ref").is_none());
            assert_eq!(detail["completion_error"]["code"], "event_version_unavailable");
            let (failed, reply) = complete(dir.path(), &input).await;
            assert!(failed, "{reply}");
            assert_eq!(reply["code"], "event_version_unavailable");
            server.lock().unwrap().item[key] = previous;
        }
        assert!(server.lock().unwrap().requests.iter().all(|(method, _)| *method == reqwest::Method::GET));
    });
}

#[test]
fn one_guarded_read_can_confirm_done_after_a_lost_response_without_another_patch() {
    use axum::http::Method;
    run(async {
        let (dir, server) = event_server().await;
        let input = completion_args(dir.path()).await;
        server.lock().unwrap().lose_patch_reply = true;
        assert_eq!(complete(dir.path(), &input).await.1["code"], "completion_unconfirmed");
        let detail = read(dir.path(), "todo", args(input.clone())).await.unwrap();
        assert_eq!(detail["item"]["status"], "done");
        assert_eq!(detail["item"]["updated_at"], "2026-12-16T09:05:00Z");
        assert!(detail.get("completion_ref").is_none(), "readback must not mint a new write reference");
        assert_eq!(
            server.lock().unwrap().requests.iter().map(|(method, _)| method.clone()).collect::<Vec<_>>(),
            [Method::GET, Method::GET, Method::PATCH, Method::GET]
        );
        // A space roundtrip invalidates the original lookup before any new GET.
        for space in ["other", "space-91"] {
            crate::settings::update(dir.path(), |s| {
                s.devify.active_space_id = Some(space.into());
                Ok(())
            }).unwrap();
        }
        assert_eq!(read(dir.path(), "todo", args(input)).await.unwrap_err().status, 409);
        assert_eq!(server.lock().unwrap().requests.len(), 4);
    });
}

#[test]
fn sse_disconnect_cleans_up_and_distinguishes_preflight_from_an_in_flight_patch() {
    use super::super::{messages, sse, AppState, SessionQuery};
    use axum::{extract::{State, Query}, http::{HeaderMap, Method}, response::IntoResponse, Json};
    use std::{sync::Arc, sync::atomic::AtomicU64};
    use tokio::sync::oneshot;

    run(async {
        for phase in [Method::GET, Method::PATCH] {
            let (dir, upstream) = event_server().await;
            let input = completion_args(dir.path()).await;
            let state = AppState {
                app_data: dir.path().into(),
                token: Some("local-test-token".into()),
                base_url: "http://127.0.0.1:0".into(),
                next_session: Arc::new(AtomicU64::new(1)),
                sessions: Default::default(),
            };
            let mut headers = HeaderMap::new();
            headers.insert("authorization", "Bearer local-test-token".parse().unwrap());
            let stream = sse(State(state.clone()), headers.clone()).await.into_response();
            assert_eq!(state.sessions.lock().unwrap().len(), 1);
            let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
                "name":"aimychats_complete_event","arguments":input
            }});
            let (started_tx, started_rx) = oneshot::channel();
            let (resume_tx, resume_rx) = oneshot::channel();
            upstream.lock().unwrap().pause = Some((phase.clone(), started_tx, resume_rx));
            let send = |state, headers, request| async move {
                messages(State(state), Query(SessionQuery { session_id: Some("1".into()) }), headers, Json(request))
                    .await.into_response()
            };
            let in_flight = tokio::spawn(send(state.clone(), headers.clone(), request.clone()));
            tokio::time::timeout(Duration::from_secs(3), started_rx).await.unwrap().unwrap();
            let competing = complete(dir.path(), &input).await;
            assert!(competing.0);
            assert_eq!(competing.1["code"], "completion_not_submitted");
            drop(stream);
            assert!(state.sessions.lock().unwrap().is_empty());
            let response = tokio::time::timeout(Duration::from_secs(3), in_flight).await.unwrap().unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), 8192).await.unwrap();
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            let (expected, patches) = if phase == Method::GET {
                ("completion_not_submitted", 0)
            } else {
                ("completion_unconfirmed", 1)
            };
            assert_eq!(reply["code"], expected);
            let _ = resume_tx.send(());
            let rejected = send(state.clone(), headers.clone(), request.clone()).await;
            assert_eq!(rejected.status(), 410);
            // A stale entry without an SSE receiver must also be rejected at admission.
            let (stale, receiver) = tokio::sync::broadcast::channel(1);
            drop(receiver);
            state.sessions.lock().unwrap().insert("1".into(), stale);
            let rejected = send(state, headers, request).await;
            assert_eq!(rejected.status(), 410);
            assert_eq!(upstream.lock().unwrap().requests.iter().filter(|(method, _)| *method == Method::PATCH).count(), patches);
        }
    });
}

#[test]
fn a_legacy_empty_page_cannot_claim_support_for_personal_categories() {
    let query = args(json!({"space_id":"space-91","viewer_relevance":"my_todo"}));
    assert!(output(
        "todos",
        &query,
        "space-91",
        json!({"list":[],"pagination":{"page":1,"next":null}})
    )
    .is_err());
}
