use super::*;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json, Router,
};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Server {
    supported: bool,
    inline: usize,
    part_bytes: usize,
    revision: u64,
    manifest: Option<Value>,
    received: BTreeMap<usize, (String, Vec<Value>)>,
    receipt: Option<Value>,
    lose_part_reply: bool,
    lose_commit_reply: bool,
    quota_on_start: bool,
    delete_requests: usize,
    lose_delete_reply: bool,
    part_requests: usize,
    inline_requests: usize,
    saved: Vec<Value>,
    inline_receipts: BTreeMap<String, Value>,
}

type Stub = Arc<Mutex<Server>>;

async fn mock(State(stub): State<Stub>, method: Method, uri: Uri, bytes: Bytes) -> Response {
    let mut s = stub.lock().unwrap();
    let ok = |value| (StatusCode::OK, Json(json!({"data":value}))).into_response();
    let fail = |status, code| {
        if status == StatusCode::TOO_MANY_REQUESTS {
            (status, [("Retry-After", "90")], Json(json!({"code":code}))).into_response()
        } else {
            (status, Json(json!({"code":code}))).into_response()
        }
    };
    let body: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let path = uri.path();
    assert!(path.starts_with("/api/v1/spaces/test/desktop/sync-config"));
    assert!(bytes.len() <= LEGACY_BODY_BYTES);
    if path.ends_with("/capabilities") {
        assert_eq!(method, Method::GET);
        return if s.supported {
            ok(
                json!({"protocol":"desktop-sync-config/staged-v1","unlimited_usernames":true,
                "inline_bytes":s.inline,"part_bytes":s.part_bytes,"config_revision":s.revision}),
            )
        } else {
            fail(StatusCode::NOT_FOUND, "UNSUPPORTED")
        };
    }
    if path.ends_with("/sync-config") {
        assert_eq!(method, Method::PUT);
        assert!(
            s.supported
                || body["payload"]["usernames"].as_array().unwrap().len() <= LEGACY_USERNAME_LIMIT
        );
        assert!(bytes.len() <= s.inline);
        s.inline_requests += 1;
        let id = body["mutation_id"].as_str().unwrap().to_owned();
        if let Some(receipt) = s.inline_receipts.get(&id) {
            return ok(receipt.clone());
        }
        if s.supported && body["base_revision"] != s.revision {
            return fail(StatusCode::CONFLICT, "VERSION_CONFLICT");
        }
        s.revision += 1;
        let mut receipt = reply(&body);
        if s.supported {
            receipt["config_revision"] = json!(s.revision);
        }
        s.inline_receipts.insert(id, receipt.clone());
        return ok(receipt);
    }
    assert!(uri
        .query()
        .unwrap()
        .contains("device_id=test-device&platform=wechat&source_account_id=test-account"));
    let (upload_id, rest) = path
        .split_once("/uploads/")
        .unwrap()
        .1
        .split_once('/')
        .unwrap_or((path.rsplit('/').next().unwrap(), ""));
    let status = |s: &Server| {
        let manifest = s.manifest.as_ref().unwrap();
        let received: BTreeMap<_, _> = s
            .received
            .iter()
            .map(|(i, (digest, _))| (i.to_string(), digest))
            .collect();
        ok(
            json!({"upload_id":upload_id,"base_revision":manifest["base_revision"],"sha256":manifest["sha256"],"received":received}),
        )
    };
    match (method, rest) {
        (Method::GET, "") => {
            if let Some(receipt) = &s.receipt {
                return ok(receipt.clone());
            }
            if s.manifest.is_none() {
                return fail(StatusCode::NOT_FOUND, "MISSING_UPLOAD");
            }
            status(&s)
        }
        (Method::PUT, "") => {
            if std::mem::take(&mut s.quota_on_start) {
                return fail(StatusCode::TOO_MANY_REQUESTS, "UPLOAD_LIMIT");
            }
            if body["base_revision"] != s.revision {
                return fail(StatusCode::CONFLICT, "VERSION_CONFLICT");
            }
            assert!(bytes.len() <= s.part_bytes);
            assert!(s.manifest.as_ref().is_none_or(|m| m == &body));
            s.manifest = Some(body);
            status(&s)
        }
        (Method::DELETE, "") => {
            s.delete_requests += 1;
            if let Some(receipt) = &s.receipt {
                return ok(receipt.clone());
            }
            if s.manifest.take().is_none() {
                return fail(StatusCode::NOT_FOUND, "MISSING_UPLOAD");
            }
            s.received.clear();
            if std::mem::take(&mut s.lose_delete_reply) {
                return fail(StatusCode::SERVICE_UNAVAILABLE, "LOST");
            }
            ok(json!({"cancelled":true,"upload_id":upload_id}))
        }
        (Method::PUT, part) if part.starts_with("parts/") => {
            assert!(bytes.len() <= s.part_bytes);
            let i = part[6..].parse::<usize>().unwrap();
            let entries = body["sessions"].as_array().unwrap().clone();
            let digest = hex::encode(Sha256::digest(body["sessions"].to_string()));
            assert_eq!(body["sha256"], digest);
            if let Some((old, _)) = s.received.get(&i) {
                if old != &digest {
                    return fail(StatusCode::CONFLICT, "PART_CONFLICT");
                }
            }
            s.received.insert(i, (digest.clone(), entries));
            s.part_requests += 1;
            if std::mem::take(&mut s.lose_part_reply) {
                return fail(StatusCode::SERVICE_UNAVAILABLE, "LOST");
            }
            ok(json!({"upload_id":upload_id,"index":i,"sha256":digest}))
        }
        (Method::POST, "commit") => {
            let manifest = s.manifest.as_ref().unwrap();
            if manifest["base_revision"] != s.revision {
                return fail(StatusCode::CONFLICT, "VERSION_CONFLICT");
            }
            if s.received.len() as u64 != manifest["parts"].as_u64().unwrap() {
                return fail(StatusCode::CONFLICT, "MISSING_PARTS");
            }
            let header = manifest["header_json"].as_str().unwrap();
            let mut digest = Sha256::new();
            digest.update(header);
            digest.update(b"\n");
            for (part_digest, _) in s.received.values() {
                digest.update(part_digest);
            }
            assert_eq!(body["sha256"], hex::encode(digest.finalize()));
            assert_eq!(manifest["sha256"], body["sha256"]);
            let mut receipt = reply(&serde_json::from_str(header).unwrap());
            receipt["sha256"] = body["sha256"].clone();
            s.saved = s
                .received
                .values()
                .flat_map(|(_, entries)| entries.iter().cloned())
                .collect();
            s.revision += 1;
            receipt["config_revision"] = json!(s.revision);
            s.receipt = Some(receipt.clone());
            if std::mem::take(&mut s.lose_commit_reply) {
                return fail(StatusCode::SERVICE_UNAVAILABLE, "LOST");
            }
            ok(receipt)
        }
        _ => panic!("unexpected mock request"),
    }
}

fn reply(body: &Value) -> Value {
    json!({"saved":true,"mutation_id":body["mutation_id"],"local_revision":body["local_revision"],"target":body["target"]})
}

#[test]
fn legacy_and_staged_protocol_on_loopback_with_lost_responses_and_conflict() {
    tauri::async_runtime::block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let data = tempfile::tempdir().unwrap();
        let owner = settings::UploadOwner {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            space_id: "test".into(),
            account_id: "test-account".into(),
            user_id: 1,
            device_id: "test-device".into(),
        };
        let stub = Arc::new(Mutex::new(Server {
            inline: LEGACY_BODY_BYTES,
            part_bytes: 950_000,
            ..Server::default()
        }));
        let app = Router::new()
            .fallback(mock)
            .layer(DefaultBodyLimit::max(LEGACY_BODY_BYTES))
            .with_state(stub.clone());
        let task = tauri::async_runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let token = format!(
            "test.{}.test",
            URL_SAFE_NO_PAD.encode(br#"{"user_id":1,"device_id":"test-device","exp":4102444800}"#)
        );
        desktop_credentials::save(
            data.path(),
            &desktop_credentials::Credentials {
                base_url: owner.base_url.clone(),
                access: token.clone(),
                refresh: "fixture".into(),
                device_session: None,
                session_device_id: None,
            },
        )
        .unwrap();
        let mut settings = settings::AppSettings::default();
        settings.devify.base_url = owner.base_url.clone();
        settings.devify.active_space_id = Some(owner.space_id.clone());
        settings.devify.device_id = owner.device_id.clone();
        settings
            .chat
            .allowed_usernames
            .insert(owner.account_id.clone(), vec!["small".into()]);
        config_runtime::enqueue(&mut settings, owner.clone()).unwrap();
        settings::save(data.path(), &settings).unwrap();
        submit(data.path(), &settings.runtime.pending[0], &token)
            .await
            .unwrap();
        assert_eq!(stub.lock().unwrap().inline_requests, 1);

        let names: Vec<_> = (0..4200)
            .map(|i| format!("{i:04}{}", "引\"\\".repeat(95)))
            .collect();
        let mut proposed = settings::load(data.path()).unwrap();
        proposed
            .chat
            .allowed_usernames
            .insert(owner.account_id.clone(), names.clone());
        proposed.chat.initial_ranges.insert(
            owner.account_id.clone(),
            names
                .iter()
                .cloned()
                .map(|name| {
                    (
                        name,
                        settings::InitialRange {
                            since: Some(1),
                            until: Some(3),
                        },
                    )
                })
                .collect(),
        );
        // A pure expansion needs the server capability. A mixed replacement
        // must still persist the local removal even if that capability is absent.
        let mut expanded = proposed.clone();
        expanded
            .chat
            .allowed_usernames
            .get_mut(&owner.account_id)
            .unwrap()
            .push("small".into());
        assert_eq!(
            preflight(data.path(), &expanded).await.unwrap_err(),
            UPGRADE
        );
        preflight(data.path(), &proposed).await.unwrap();
        assert_eq!(
            settings::load(data.path()).unwrap().chat.allowed_usernames[&owner.account_id],
            ["small"]
        );
        {
            let mut s = stub.lock().unwrap();
            s.supported = true;
            s.lose_part_reply = true;
            s.lose_commit_reply = true;
            s.quota_on_start = true;
        }
        preflight(data.path(), &proposed).await.unwrap();
        config_runtime::enqueue(&mut proposed, owner.clone()).unwrap();
        settings::save(data.path(), &proposed).unwrap();
        let original = proposed.runtime.pending.last().unwrap();
        assert!(original.body.to_string().len() > LEGACY_BODY_BYTES);
        let before = Utc::now().timestamp();
        let limited = submit(data.path(), original, &token).await.unwrap_err();
        assert!(!limited.blocked);
        assert_eq!(limited.message, QUOTA_BUSY);
        assert!(limited.retry_until.unwrap() >= before + 90);
        assert!(stub.lock().unwrap().manifest.is_none());
        assert!(settings::load(data.path())
            .unwrap()
            .runtime
            .cancelled_staging
            .is_empty());
        // A temporary rate failure does not abandon the frozen operation.
        assert!(submit(data.path(), original, &token).await.is_err());
        assert_eq!(stub.lock().unwrap().received.len(), 1);
        assert!(stub.lock().unwrap().saved.is_empty());
        let reopened = settings::load(data.path()).unwrap();
        assert!(reopened.runtime.staging.contains_key(original.id()));
        let original = reopened.runtime.pending.last().unwrap();
        let root = format!("{}/uploads/{}", path(&owner), original.id());
        let url = |suffix: &str| format!("{root}{suffix}?{}", query(&owner));
        let digest = stub.lock().unwrap().manifest.as_ref().unwrap()["sha256"].clone();
        let (status, body) = request(
            data.path(),
            &owner,
            &token,
            Method::POST,
            &url("/commit"),
            Some(json!({"sha256":digest}).to_string().into_bytes()),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "MISSING_PARTS");
        assert!(stub.lock().unwrap().saved.is_empty());
        // A later part can already be staged (and replayed) when an earlier
        // connection failed. Recovery must query and only fill the missing slots.
        let chunks = parts(&original.body, 950_000).unwrap();
        let last = chunks.len() - 1;
        assert!(last > 1);
        for _ in 0..2 {
            let response = require_ok(
                request(
                    data.path(),
                    &owner,
                    &token,
                    Method::PUT,
                    &url(&format!("/parts/{last}")),
                    Some(chunks[last].bytes.clone()),
                )
                .await
                .unwrap(),
            )
            .unwrap();
            assert_eq!(response["sha256"], chunks[last].digest);
        }
        assert!(submit(data.path(), original, &token).await.is_err());
        submit(data.path(), original, &token).await.unwrap();
        {
            let mut s = stub.lock().unwrap();
            assert_eq!(
                s.inline_requests, 1,
                "chunks must never be sent as full v1 replacements"
            );
            assert_eq!(
                s.part_requests,
                s.received.len() + 1,
                "the client resumed without re-sending either received slot"
            );
            assert_eq!(
                s.saved
                    .iter()
                    .map(|e| e["username"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                names
            );
            assert!(s
                .saved
                .iter()
                .all(|e| e["range"] == json!({"since":1,"until":3})));
            // Historical receipt is not the current active state.
            s.revision += 1;
        }
        assert!(
            submit(data.path(), original, &token)
                .await
                .unwrap_err()
                .blocked
        );
        {
            let mut s = stub.lock().unwrap();
            s.receipt = None;
            s.manifest = None;
            s.received.clear();
        }
        let conflict = submit(data.path(), original, &token).await.unwrap_err();
        assert!(
            conflict.blocked,
            "retry must retain the original base version"
        );
        assert_eq!(stub.lock().unwrap().saved.len(), names.len());
        // A reduction below 1000 is still negotiated and CAS-protected. A
        // replay after an unrelated newer write must not become active.
        let mut reduced = settings::load(data.path()).unwrap();
        reduced
            .chat
            .allowed_usernames
            .insert(owner.account_id.clone(), vec!["small".into()]);
        reduced.chat.initial_ranges.remove(&owner.account_id);
        config_runtime::enqueue(&mut reduced, owner.clone()).unwrap();
        settings::save(data.path(), &reduced).unwrap();
        let reduction = reduced.runtime.pending.last().unwrap();
        assert!(settings::load(data.path())
            .unwrap()
            .runtime
            .cancelled_staging
            .contains_key(original.id()));
        stub.lock().unwrap().supported = false;
        let rollback = submit(data.path(), reduction, &token).await.unwrap_err();
        assert_eq!(rollback.message, ROLLBACK);
        assert_eq!(stub.lock().unwrap().inline_requests, 1);
        stub.lock().unwrap().supported = true;
        cancel_abandoned(data.path(), &owner, original.id(), &token)
            .await
            .unwrap();
        submit(data.path(), reduction, &token).await.unwrap();
        stub.lock().unwrap().revision += 1;
        assert!(
            submit(data.path(), reduction, &token)
                .await
                .unwrap_err()
                .blocked
        );
        task.abort();
    });
}

#[test]
fn parts_fit_exact_bytes_and_validate_receipts() {
    let body = json!({"payload":{"usernames":["日本\"語","第二"],"initial_ranges":{}}});
    let size = parts(&body, 1000).unwrap()[0].bytes.len();
    assert_eq!(parts(&body, size).unwrap().len(), 1);
    assert_eq!(parts(&body, size - 1).unwrap().len(), 2);
    assert!(parts(&body, 16).is_err());
    let body = config_runtime::envelope("d", "account", "mutation", 10, body);
    let m = config_runtime::Mutation {
        owner: settings::UploadOwner {
            base_url: "http://localhost".into(),
            user_id: 1,
            device_id: "d".into(),
            account_id: "account".into(),
            space_id: "s".into(),
        },
        body,
    };
    let mut response = reply(&m.body);
    assert!(saved_receipt(&response, &m));
    response["local_revision"] = json!(9);
    assert!(!saved_receipt(&response, &m));
}

#[test]
fn offline_large_restriction_saves_locally_without_a_capability_call() {
    tauri::async_runtime::block_on(async {
        let data = tempfile::tempdir().unwrap();
        let account = "fixture";
        let mut old = settings::AppSettings::default();
        old.chat.allowed_usernames.insert(
            account.into(),
            (0..1002).map(|i| format!("chat-{i}")).collect(),
        );
        let owner = settings::UploadOwner {
            account_id: account.into(),
            base_url: "http://localhost".into(),
            space_id: "fixture".into(),
            user_id: 1,
            device_id: "device".into(),
        };
        let active = config_runtime::payload(&old, account, false);
        old.runtime.sources.insert(
            account.into(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                completed: true,
                active: Some(active.clone()),
                acknowledged: Some(active),
                ..Default::default()
            },
        );
        settings::save(data.path(), &old).unwrap();
        let mut proposed = settings::load(data.path()).unwrap();
        let names = proposed.chat.allowed_usernames.get_mut(account).unwrap();
        names.remove(1001);
        // No authentication or server is available. Local revocation must not
        // be held hostage to a capability check even if the new count is 1001.
        preflight(data.path(), &proposed).await.unwrap();
        assert!(restricts_consent(
            &settings::load(data.path()).unwrap(),
            &proposed
        ));
        config_runtime::enqueue(&mut proposed, owner.clone()).unwrap();
        settings::save(data.path(), &proposed).unwrap();
        let saved = settings::load(data.path()).unwrap();
        assert_eq!(saved.chat.allowed_usernames[account].len(), 1001);
        let upload: Vec<_> = config_runtime::upload_names(&saved, &owner).collect();
        assert_eq!(upload.len(), 1001);
        assert!(!upload.iter().any(|name| name.as_str() == "chat-1001"));
        let mut expanded = settings::load(data.path()).unwrap();
        expanded
            .chat
            .allowed_usernames
            .get_mut(account)
            .unwrap()
            .push("new-chat".into());
        assert!(preflight(data.path(), &expanded).await.is_err());
    });
}

/// Explicitly isolated Django fixture, never run with a real account.
/// File format: {"owner":{...UploadOwner...},"access":"synthetic JWT"}.
#[test]
#[ignore = "requires isolated loopback #221 Django fixture and synthetic account"]
fn real_loopback_server_contract() {
    tauri::async_runtime::block_on(async {
        let file = std::env::var("AIMYCHATS_221_FIXTURE").expect("isolated fixture JSON required");
        let fixture: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        let owner: settings::UploadOwner =
            serde_json::from_value(fixture["owner"].clone()).unwrap();
        let url = url::Url::parse(&owner.base_url).unwrap();
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert!(url.port().is_some());
        assert!(
            owner.account_id.starts_with("fixture-"),
            "use a disposable source account"
        );
        let token = fixture["access"].as_str().expect("synthetic access");
        let data = tempfile::tempdir().unwrap();
        desktop_credentials::save(
            data.path(),
            &desktop_credentials::Credentials {
                base_url: owner.base_url.clone(),
                access: token.into(),
                refresh: "fixture".into(),
                device_session: None,
                session_device_id: None,
            },
        )
        .unwrap();
        let mut value = settings::AppSettings::default();
        value.devify.base_url = owner.base_url.clone();
        value.devify.active_space_id = Some(owner.space_id.clone());
        value.devify.device_id = owner.device_id.clone();
        value.runtime.sources.insert(
            owner.account_id.clone(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                completed: true,
                ..Default::default()
            },
        );
        for count in [999, 30_000, 1] {
            let names: Vec<_> = (0..count)
                .map(|i| format!("{i:05}{}", "引é".repeat(18)))
                .collect();
            value
                .chat
                .allowed_usernames
                .insert(owner.account_id.clone(), names.clone());
            value.chat.initial_ranges.insert(
                owner.account_id.clone(),
                names
                    .into_iter()
                    .map(|name| {
                        (
                            name,
                            settings::InitialRange {
                                since: Some(1),
                                until: Some(3),
                            },
                        )
                    })
                    .collect(),
            );
            config_runtime::enqueue(&mut value, owner.clone()).unwrap();
            settings::save(data.path(), &value).unwrap();
            let mutation = value.runtime.pending.last().unwrap().clone();
            if count == 30_000 {
                assert!(mutation.body.to_string().len() > LEGACY_BODY_BYTES);
            }
            submit(data.path(), &mutation, token).await.unwrap();
            submit(data.path(), &mutation, token).await.unwrap();
            value = settings::update(data.path(), |s| {
                s.runtime.pending.retain(|m| m.id() != mutation.id());
                s.runtime.staging.remove(mutation.id());
                Ok(())
            })
            .unwrap();
            println!("Native client / Django synthetic scope of {count}: confirmed and idempotent");
        }
    });
}

#[test]
fn typed_limits_and_retry_after_are_distinct() {
    let permanent = require_ok((
        StatusCode::PAYLOAD_TOO_LARGE,
        json!({"code":"CONFIG_TOO_LARGE"}),
    ))
    .unwrap_err();
    assert!(permanent.blocked);
    assert_eq!(permanent.message, TOO_LARGE);
    assert_eq!(
        require_ok((StatusCode::PAYLOAD_TOO_LARGE, json!({"code":"BODY_LIMIT"})))
            .unwrap_err()
            .message,
        BODY_LIMIT
    );
    let legacy_quota = require_ok((
        StatusCode::PAYLOAD_TOO_LARGE,
        json!({"code":"UPLOAD_LIMIT"}),
    ))
    .unwrap_err();
    assert!(!legacy_quota.blocked && legacy_quota.retry_until.is_some());
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(reqwest::header::RETRY_AFTER, "900".parse().unwrap());
    let now = chrono::DateTime::from_timestamp(1_700_000_000, 123_000_000).unwrap();
    assert_eq!(retry_deadline(&headers, 30, now), now.timestamp() + 902);
    let body = json!({"payload":{"usernames":["one","two"],"initial_ranges":{}}});
    let staged = staged_parts(&body, 5, 1000, None, None).unwrap();
    let total = staged.manifest.len() + staged.parts.iter().map(|p| p.bytes.len()).sum::<usize>();
    assert!(staged_parts(&body, 5, 1000, Some(total), Some(1)).is_ok());
    assert_eq!(
        staged_parts(&body, 5, 1000, Some(total - 1), Some(1))
            .err()
            .unwrap()
            .message,
        TOO_LARGE
    );
    assert_eq!(
        staged_parts(&body, 5, 1000, None, Some(0))
            .err()
            .unwrap()
            .message,
        TOO_LARGE
    );
}

#[test]
fn abandoned_stage_survives_restart_and_lost_cancel_response() {
    tauri::async_runtime::block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let owner = settings::UploadOwner {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            space_id: "test".into(),
            account_id: "test-account".into(),
            user_id: 1,
            device_id: "test-device".into(),
        };
        let data = tempfile::tempdir().unwrap();
        let stub = Arc::new(Mutex::new(Server {
            supported: true,
            inline: 200,
            part_bytes: 950_000,
            lose_part_reply: true,
            lose_delete_reply: true,
            ..Server::default()
        }));
        let app = Router::new().fallback(mock).with_state(stub.clone());
        let task = tauri::async_runtime::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let token = format!(
            "test.{}.test",
            URL_SAFE_NO_PAD.encode(br#"{"user_id":1,"device_id":"test-device","exp":4102444800}"#)
        );
        desktop_credentials::save(
            data.path(),
            &desktop_credentials::Credentials {
                base_url: owner.base_url.clone(),
                access: token.clone(),
                refresh: "fixture".into(),
                device_session: None,
                session_device_id: None,
            },
        )
        .unwrap();
        let mut value = settings::AppSettings::default();
        value.devify.base_url = owner.base_url.clone();
        value.devify.active_space_id = Some(owner.space_id.clone());
        value.devify.device_id = owner.device_id.clone();
        value
            .chat
            .allowed_usernames
            .insert(owner.account_id.clone(), vec!["one".into(), "two".into()]);
        config_runtime::enqueue(&mut value, owner.clone()).unwrap();
        settings::save(data.path(), &value).unwrap();
        let original = value.runtime.pending[0].clone();
        assert!(submit(data.path(), &original, &token).await.is_err());
        assert!(stub.lock().unwrap().manifest.is_some());
        let mut reopened = settings::load(data.path()).unwrap();
        assert!(
            reopened.runtime.cancelled_staging.is_empty(),
            "network failure alone must not cancel"
        );
        reopened
            .chat
            .allowed_usernames
            .insert(owner.account_id.clone(), vec!["one".into()]);
        config_runtime::enqueue(&mut reopened, owner.clone()).unwrap();
        settings::save(data.path(), &reopened).unwrap();
        let reopened = settings::load(data.path()).unwrap();
        assert!(!reopened
            .runtime
            .pending
            .iter()
            .any(|m| m.id() == original.id()));
        assert!(reopened
            .runtime
            .cancelled_staging
            .contains_key(original.id()));
        assert!(submit(data.path(), &original, &token).await.is_err());
        assert!(cancel_abandoned(data.path(), &owner, original.id(), &token)
            .await
            .is_err());
        assert!(stub.lock().unwrap().received.is_empty());
        assert!(settings::load(data.path())
            .unwrap()
            .runtime
            .cancelled_staging
            .contains_key(original.id()));
        cancel_abandoned(data.path(), &owner, original.id(), &token)
            .await
            .unwrap();
        assert_eq!(stub.lock().unwrap().delete_requests, 2);
        assert!(stub.lock().unwrap().saved.is_empty());
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "900".parse().unwrap());
        let before = Utc::now().timestamp();
        record_upload_backpressure(data.path(), &owner, &token, &headers).unwrap();
        assert!(
            settings::load(data.path()).unwrap().runtime.sources[&owner.account_id]
                .upload_retry_until
                >= before + 900
        );
        assert!(ensure_upload_backoff(data.path(), &owner).is_err());
        task.abort();
    });
}

/// Real server quota/cancellation contract. Requires the dedicated disposable QA
/// fixture, with no other active staged uploads for its disposable device.
#[test]
#[ignore = "requires isolated loopback #221 Django fixture and synthetic account"]
fn real_loopback_server_cancel_and_quota() {
    tauri::async_runtime::block_on(async {
        let file = std::env::var("AIMYCHATS_221_FIXTURE").expect("isolated fixture JSON required");
        let fixture: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        let mut owner: settings::UploadOwner =
            serde_json::from_value(fixture["owner"].clone()).unwrap();
        let url = url::Url::parse(&owner.base_url).unwrap();
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("127.0.0.1"));
        assert!(
            url.port().is_some_and(|port| port != 18080),
            "dedicated disposable QA only"
        );
        assert!(owner.account_id.starts_with("fixture-"));
        owner.account_id.push_str("-cancel");
        let token = fixture["access"].as_str().expect("synthetic access");
        let data = tempfile::tempdir().unwrap();
        desktop_credentials::save(
            data.path(),
            &desktop_credentials::Credentials {
                base_url: owner.base_url.clone(),
                access: token.into(),
                refresh: "fixture".into(),
                device_session: None,
                session_device_id: None,
            },
        )
        .unwrap();
        let mut value = settings::AppSettings::default();
        value.devify.base_url = owner.base_url.clone();
        value.devify.active_space_id = Some(owner.space_id.clone());
        value.devify.device_id = owner.device_id.clone();
        value.runtime.sources.insert(
            owner.account_id.clone(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                completed: true,
                ..Default::default()
            },
        );
        value
            .chat
            .allowed_usernames
            .insert(owner.account_id.clone(), vec!["one".into(), "two".into()]);
        settings::save(data.path(), &value).unwrap();
        let caps = capabilities(data.path(), &owner, token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(caps.config_revision, 0);
        assert!(caps.staging_bytes.is_some() && caps.max_parts.is_some());
        let max_uploads = caps
            ._max_uploads
            .expect("server must advertise staging count");
        assert_eq!(max_uploads, 4);
        assert!(caps._ttl_seconds.unwrap() > 0);
        let mut started = Vec::new();
        for n in 0..=max_uploads {
            let mut nonce = [0u8; 16];
            getrandom::getrandom(&mut nonce).unwrap();
            let id = hex::encode(nonce);
            let mutation = config_runtime::Mutation {
                owner: owner.clone(),
                body: config_runtime::envelope(
                    &owner.device_id,
                    &owner.account_id,
                    &id,
                    n as u64 + 1,
                    config_runtime::payload(&value, &owner.account_id, false),
                ),
            };
            settings::update(data.path(), |s| {
                s.runtime.pending.push(mutation.clone());
                s.runtime.staging.insert(
                    id.clone(),
                    Staging {
                        base_revision: caps.config_revision,
                        part_bytes: caps.part_bytes,
                        legacy: false,
                        staging_bytes: caps.staging_bytes,
                        max_parts: caps.max_parts,
                    },
                );
                Ok(())
            })
            .unwrap();
            let staged = staged_parts(
                &mutation.body,
                caps.config_revision,
                caps.part_bytes,
                caps.staging_bytes,
                caps.max_parts,
            )
            .unwrap();
            let route = format!("{}/uploads/{id}", path(&owner));
            let scoped = |suffix: &str| format!("{route}{suffix}?{}", query(&owner));
            let before = Utc::now().timestamp();
            let result = request(
                data.path(),
                &owner,
                token,
                Method::PUT,
                &scoped(""),
                Some(staged.manifest),
            )
            .await;
            if n == max_uploads {
                let failure = result.unwrap_err();
                assert_eq!(failure.message, QUOTA_BUSY);
                assert!(!failure.blocked && failure.retry_until.unwrap() >= before + 30);
                println!("Native client / Django: fifth staging reservation rated 429, Retry-After honored");
            } else {
                assert_eq!(require_ok(result.unwrap()).unwrap()["upload_id"], id);
                if n == 0 {
                    let part = &staged.parts[0];
                    assert_eq!(
                        require_ok(
                            request(
                                data.path(),
                                &owner,
                                token,
                                Method::PUT,
                                &scoped("/parts/0"),
                                Some(part.bytes.clone())
                            )
                            .await
                            .unwrap()
                        )
                        .unwrap()["sha256"],
                        part.digest
                    );
                }
            }
            started.push((id, staged.digest, n < max_uploads));
        }
        assert_eq!(
            capabilities(data.path(), &owner, token)
                .await
                .unwrap()
                .unwrap()
                .config_revision,
            0
        );
        // Durable local abandonment, then remote cleanup using real client code.
        settings::update(data.path(), |s| {
            for (id, _, _) in &started {
                config_runtime::abandon_mutation(s, id, true);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(
            settings::load(data.path())
                .unwrap()
                .runtime
                .cancelled_staging
                .len(),
            max_uploads + 1
        );
        for (id, digest, was_started) in &started {
            cancel_abandoned(data.path(), &owner, id, token)
                .await
                .unwrap();
            cancel_abandoned(data.path(), &owner, id, token)
                .await
                .unwrap();
            if *was_started {
                let route = format!("{}/uploads/{id}/commit?{}", path(&owner), query(&owner));
                let (status, body) = request(
                    data.path(),
                    &owner,
                    token,
                    Method::POST,
                    &route,
                    Some(json!({"sha256":digest}).to_string().into_bytes()),
                )
                .await
                .unwrap();
                assert_eq!(status, StatusCode::CONFLICT);
                assert_eq!(body["code"], "UPLOAD_EXPIRED");
            }
            settings::update(data.path(), |s| {
                s.runtime.cancelled_staging.remove(id);
                s.runtime.config_retry_until.remove(id);
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(
            capabilities(data.path(), &owner, token)
                .await
                .unwrap()
                .unwrap()
                .config_revision,
            0
        );
        let mut value = settings::load(data.path()).unwrap();
        value
            .chat
            .allowed_usernames
            .insert(owner.account_id.clone(), vec!["one".into()]);
        config_runtime::enqueue(&mut value, owner.clone()).unwrap();
        settings::save(data.path(), &value).unwrap();
        let mutation = value.runtime.pending.last().unwrap();
        submit(data.path(), mutation, token).await.unwrap();
        submit(data.path(), mutation, token).await.unwrap();
        assert_eq!(
            capabilities(data.path(), &owner, token)
                .await
                .unwrap()
                .unwrap()
                .config_revision,
            1
        );
        println!("Native client / Django: 4 staged IDs cancelled durably; expired commits rejected; replacement saved and replayed");
    });
}
