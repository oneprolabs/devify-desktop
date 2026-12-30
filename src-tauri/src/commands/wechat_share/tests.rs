use super::*;
use serde_json::json;
use std::io::{Cursor, Write};
use zip::{write::SimpleFileOptions, DateTime, ZipWriter};

const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 32, 0, 0, 0, 16, 8, 2,
    0, 0, 0, 248, 98, 234, 14, 0, 0, 0, 29, 73, 68, 65, 84, 120, 156, 99, 112, 233, 88, 69, 83,
    196, 48, 106, 193, 168, 5, 163, 22, 140, 90, 48, 106, 193, 80, 176, 0, 0, 30, 229, 236, 31, 57,
    86, 76, 250, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const TEXT: &str = "聊天记录.txt";

fn archive(entries: &[(&str, &[u8])], year: u16) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .last_modified_time(DateTime::from_date_and_time(year, 1, 1, 0, 0, 0).unwrap());
    for (name, bytes) in entries {
        zip.start_file(*name, options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn read(bytes: &[u8]) -> Result<package::Share, String> {
    package::read_archive(Cursor::new(bytes))
}

#[test]
fn normalizes_share_text_and_accepts_complete_image_submissions() {
    let plain = "这是一条消息
内部换行

另一段保留在原文里";
    let crlf = format!("\u{feff}{}", plain.replace('\n', "\r\n"));
    let first = read(&archive(&[(TEXT, crlf.as_bytes())], 2024)).unwrap();
    let second = read(&archive(&[(TEXT, plain.as_bytes())], 2025)).unwrap();
    assert_eq!(summary_text(&first).unwrap(), plain);
    assert_eq!(first.fingerprint(), second.fingerprint());

    let with_image = read(&archive(
        &[(TEXT, plain.as_bytes()), ("测试图.jpg", PNG)],
        2026,
    ))
    .unwrap();
    assert_eq!(with_image.images[0].mime(), "image/png");
    assert_ne!(with_image.fingerprint(), first.fingerprint());
    assert_eq!(summary_text(&with_image).unwrap(), plain);
    assert_eq!(
        summary_text(&read(&archive(&[(TEXT, b""), ("a.jpg", PNG)], 2026)).unwrap()).unwrap(),
        ""
    );
    assert!(read(&archive(&[("a.jpg", PNG)], 2026)).is_err());
    assert!(read(&archive(&[(TEXT, b"  \n"), ("a.jpg", b"missing")], 2026)).is_err());
}

#[test]
fn rejects_unsafe_members_invalid_utf8_and_unbounded_shares() {
    for path in [
        "/a.jpg",
        "../a.jpg",
        "folder/../a.jpg",
        "dir\\img.png",
        "dir//a.png",
    ] {
        assert!(
            read(&archive(&[(TEXT, b"hello"), (path, PNG)], 2026)).is_err(),
            "{path}"
        );
    }
    assert!(read(&archive(&[(TEXT, b"\xff")], 2026)).is_err());
    assert!(read(&archive(&[(TEXT, &vec![b'x'; 1024 * 1024 + 1])], 2026)).is_err());
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(TEXT, SimpleFileOptions::default()).unwrap();
    zip.write_all(b"hello").unwrap();
    zip.add_symlink("image.png", "other.png", SimpleFileOptions::default())
        .unwrap();
    assert!(read(&zip.finish().unwrap().into_inner()).is_err());
    // The ZIP library indexes by name; matching the actual directory count prevents last-wins.
    let mut data = archive(&[(TEXT, b"hello"), ("xx.png", PNG), ("yy.png", PNG)], 2026);
    while let Some(start) = data.windows(6).position(|bytes| bytes == b"yy.png") {
        data[start..start + 6].copy_from_slice(b"xx.png");
    }
    assert!(read(&data).is_err());
}

#[test]
fn validates_staged_ids_and_summary_receipts() {
    assert!(valid_id("0123456789abcdef0123456789abcdef"));
    assert!(!valid_id("../3456789abcdef0123456789abcdef"));
    let payload = json!({
        "uuid": "67cf83fc-926f-4654-801f-9db02ced4cbc",
        "user": {"id":42},
        "message_id": "fixture@import.invalid",
        "status": "processing"
    });
    let base = "https://example.invalid";
    assert_eq!(
        receipt(base, &payload, "fixture@import.invalid", 42)
            .unwrap()
            .detail_url,
        "https://example.invalid/chats/67cf83fc-926f-4654-801f-9db02ced4cbc"
    );
    assert!(receipt(base, &payload, "fixture@import.invalid", 43).is_err());
    assert!(receipt(base, &payload, "other@import.invalid", 42).is_err());
}

#[tokio::test]
async fn retry_after_lost_response_reuses_threadline() {
    use axum::{extract::State, http::StatusCode, routing::get, Json, Router};
    use std::sync::{Arc, Mutex};
    const ID: &str = "67cf83fc-926f-4654-801f-9db02ced4cbc";
    let record = Arc::new(Mutex::new(None::<Value>));
    let router = Router::new()
        .route(THREADLINES, get(|State(record): State<Arc<Mutex<Option<Value>>>>| async move {
            let list: Vec<_> = record.lock().unwrap().iter().map(|row| json!({
                "message_id": row["message_id"], "uuid": row["uuid"]
            })).collect();
            Json(json!({"data":{"list":list}}))
        }).post(|State(record): State<Arc<Mutex<Option<Value>>>>, Json(body): Json<Value>| async move {
            assert_eq!(body["text_content"], "测试：请周五前回传样件");
            assert_eq!(body["user_id"], 42);
            let mut pending = record.lock().unwrap();
            assert!(pending.is_none());
            *pending = Some(json!({
                "message_id":body["message_id"], "uuid":ID, "user_id":42, "status":"processing"
            }));
            StatusCode::SERVICE_UNAVAILABLE
        }))
        .route(&format!("{THREADLINES}/{ID}"), get(|State(record): State<Arc<Mutex<Option<Value>>>>| async move {
            Json(json!({"data":record.lock().unwrap().clone()}))
        }))
        .with_state(record);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let data = tempfile::tempdir().unwrap();
    let submit = || {
        submit_summary(
            data.path(),
            &base,
            "fixture-token",
            42,
            "fingerprint",
            "测试：请周五前回传样件",
            || Ok(()),
        )
    };
    assert!(submit().await.is_err());
    assert_eq!(
        submit().await.unwrap().detail_url,
        format!("{base}/chats/{ID}")
    );
    server.abort();
}

#[test]
fn malformed_images_and_unknown_attachments_cannot_submit() {
    let broken = read(&archive(
        &[(TEXT, b"hello"), ("broken.jpg", &PNG[..12])],
        2026,
    ))
    .unwrap();
    assert!(broken.images[0].validate().is_err());
    assert!(summary_text(&broken).is_err());
    let mixed = read(&archive(
        &[(TEXT, b"hello"), ("file.pdf", b"unsupported")],
        2026,
    ))
    .unwrap();
    assert_eq!(mixed.skipped, 1);
    assert!(summary_text(&mixed).is_err());
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(TEXT, SimpleFileOptions::default()).unwrap();
    zip.write_all(b"hello").unwrap();
    for i in 0..33 {
        zip.start_file(format!("{i}.png"), SimpleFileOptions::default())
            .unwrap();
        zip.write_all(PNG).unwrap();
    }
    assert!(read(&zip.finish().unwrap().into_inner()).is_err());
}

#[test]
fn receipt_requires_full_attachment_count_and_content_identity() {
    let key = "abc";
    let payload = json!({
        "uuid": "67cf83fc-926f-4654-801f-9db02ced4cbc",
        "user_id":42,
        "message_id":"wechat-share-abc@import.invalid",
        "status":"processing",
        "source":"wechat_share",
        "content_fingerprint":key,
        "attachment_count":2,
    });
    assert!(complete_receipt("https://example.invalid", &payload, key, 42, 2).is_ok());
    assert!(complete_receipt("https://example.invalid", &payload, key, 42, 1).is_err());
    assert!(complete_receipt("https://example.invalid", &payload, "def", 42, 2).is_err());
    assert!(complete_receipt("https://example.invalid", &payload, key, 43, 2).is_err());
    let mut legacy = payload;
    legacy.as_object_mut().unwrap().remove("source");
    assert!(complete_receipt("https://example.invalid", &legacy, key, 42, 2).is_err());
}

#[tokio::test]
async fn multipart_share_retries_same_key_with_actual_image_bytes() {
    use axum::{
        body::Bytes,
        extract::State,
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
        routing::post,
        Json, Router,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let text = "测试：交付编号 QA210-TEST
保持原文换行";
    let zip = archive(&[(TEXT, text.as_bytes()), ("unique.jpg", PNG)], 2026);
    let key = read(&zip).unwrap().fingerprint();
    let attempts = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            WECHAT_SHARE_ENDPOINT,
            post(
                |State((attempts, key)): State<(Arc<AtomicUsize>, String)>,
                 headers: HeaderMap,
                 body: Bytes| async move {
                    assert_eq!(headers["authorization"], "Bearer fixture-token");
                    assert!(headers["content-type"]
                        .to_str()
                        .unwrap()
                        .starts_with("multipart/form-data; boundary="));
                    let raw = String::from_utf8_lossy(&body);
                    assert!(raw.contains("name=\"idempotency_key\""));
                    assert!(raw.contains(&key));
                    assert!(raw.contains("name=\"text_content\""));
                    assert!(raw.contains(
                        "测试：交付编号 QA210-TEST
保持原文换行"
                    ));
                    assert!(raw.contains("name=\"images\"; filename=\"unique.jpg\""));
                    assert!(raw.to_ascii_lowercase().contains("content-type: image/png"));
                    assert!(body.windows(PNG.len()).any(|bytes| bytes == PNG));
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    Json(json!({"code":200, "data":{
                        "uuid":"67cf83fc-926f-4654-801f-9db02ced4cbc",
                        "status":"processing", "user_id":42,
                        "source":"wechat_share", "content_fingerprint":key,
                        "message_id":format!("wechat-share-{key}@import.invalid"),
                        "attachment_count":1
                    }}))
                    .into_response()
                },
            ),
        )
        .with_state((attempts.clone(), key.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let data = tempfile::tempdir().unwrap();
    let submit = || {
        submit_share(
            data.path(),
            &base,
            "fixture-token",
            42,
            &key,
            read(&zip).unwrap(),
            || Ok(()),
        )
    };
    assert!(submit().await.is_err());
    assert!(submit()
        .await
        .unwrap()
        .detail_url
        .ends_with("67cf83fc-926f-4654-801f-9db02ced4cbc"));
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn legacy_server_never_falls_back_for_images_but_still_accepts_text() {
    use axum::{
        extract::State,
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let legacy_calls = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            WECHAT_SHARE_ENDPOINT,
            post(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            THREADLINES,
            get(|| async { Json(json!({"data":{"list":[]}})) }).post(
                |State(calls): State<Arc<AtomicUsize>>, Json(body): Json<Value>| async move {
                    assert_eq!(body["text_content"], "hello");
                    calls.fetch_add(1, Ordering::SeqCst);
                    Json(
                        json!({"data":{"uuid":"67cf83fc-926f-4654-801f-9db02ced4cbc",
                    "status":"fetched","user_id":42,"message_id":body["message_id"]}}),
                    )
                },
            ),
        )
        .with_state(legacy_calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let data = tempfile::tempdir().unwrap();
    let share = read(&archive(&[(TEXT, b"hello"), ("a.png", PNG)], 2026)).unwrap();
    let key = share.fingerprint();
    let error = submit_share(data.path(), &base, "fixture-token", 42, &key, share, || {
        Ok(())
    })
    .await
    .err()
    .unwrap();
    assert_eq!(error, LEGACY_ATTACHMENTS);
    assert_eq!(legacy_calls.load(Ordering::SeqCst), 0);
    let share = read(&archive(&[(TEXT, b"hello")], 2026)).unwrap();
    let key = share.fingerprint();
    assert!(
        submit_share(data.path(), &base, "fixture-token", 42, &key, share, || Ok(
            ()
        ))
        .await
        .is_ok()
    );
    assert_eq!(legacy_calls.load(Ordering::SeqCst), 1);
    server.abort();
}
