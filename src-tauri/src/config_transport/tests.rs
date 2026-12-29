use super::*;
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{Method, StatusCode, Uri},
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
    part_requests: usize,
    inline_requests: usize,
    saved: Vec<Value>,
}

type Stub = Arc<Mutex<Server>>;

async fn mock(
    State(stub): State<Stub>,
    method: Method,
    uri: Uri,
    bytes: Bytes,
) -> (StatusCode, Json<Value>) {
    let mut s = stub.lock().unwrap();
    let ok = |value| (StatusCode::OK, Json(json!({"data":value})));
    let fail = |status, code| (status, Json(json!({"code":code})));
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
        return ok(reply(&body));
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
            if body["base_revision"] != s.revision {
                return fail(StatusCode::CONFLICT, "VERSION_CONFLICT");
            }
            assert!(bytes.len() <= s.part_bytes);
            assert!(s.manifest.as_ref().is_none_or(|m| m == &body));
            s.manifest = Some(body);
            status(&s)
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
            s.receipt = Some(receipt.clone());
            s.revision += 1;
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
        assert_eq!(
            preflight(data.path(), &proposed).await.unwrap_err(),
            UPGRADE
        );
        assert_eq!(
            settings::load(data.path()).unwrap().chat.allowed_usernames[&owner.account_id],
            ["small"]
        );
        {
            let mut s = stub.lock().unwrap();
            s.supported = true;
            s.lose_part_reply = true;
            s.lose_commit_reply = true;
        }
        preflight(data.path(), &proposed).await.unwrap();
        config_runtime::enqueue(&mut proposed, owner.clone()).unwrap();
        settings::save(data.path(), &proposed).unwrap();
        let original = proposed.runtime.pending.last().unwrap();
        assert!(original.body.to_string().len() > LEGACY_BODY_BYTES);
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
