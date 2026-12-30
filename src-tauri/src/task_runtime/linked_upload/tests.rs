use super::*;

#[test]
fn an_explicit_scope_change_blocks_the_entire_old_archive() {
    let owner = settings::UploadOwner {
        account_id: "test-account".into(),
        base_url: "http://localhost".into(),
        space_id: "test-space".into(),
        user_id: 1,
        device_id: "test-device".into(),
    };
    let job = settings::UploadJob {
        scope: Some(settings::UploadScope {
            usernames: vec!["removed-chat".into(), "kept-chat".into()],
            since: None,
            until: None,
            base_url: owner.base_url.clone(),
            message_selection: BTreeMap::new(),
        }),
        ..Default::default()
    };
    let mut value = settings::AppSettings::default();
    assert!(!scope_removed(&value, &owner, &job));
    value.runtime.sources.insert(
        owner.account_id.clone(),
        config_runtime::Source {
            completed: true,
            owner: Some(owner.clone()),
            ..Default::default()
        },
    );
    assert!(scope_removed(&value, &owner, &job));
    value
        .chat
        .allowed_usernames
        .insert(owner.account_id.clone(), vec!["kept-chat".into()]);
    assert!(scope_removed(&value, &owner, &job));
    value.chat.allowed_usernames.insert(
        owner.account_id.clone(),
        vec!["kept-chat".into(), "removed-chat".into()],
    );
    assert!(!scope_removed(&value, &owner, &job));
}

#[test]
fn only_unparsed_remote_batches_can_be_canceled() {
    for (status, expected) in [
        (Some("created"), true),
        (Some("uploading"), true),
        (Some("processing"), false),
        (Some("completed"), false),
        (Some("failed"), false),
        (Some("cancelled"), false),
        (None, false),
    ] {
        assert_eq!(can_cancel_remote(status), expected, "{status:?}");
    }
}

#[test]
fn canceled_batch_is_confirmed_by_readback_without_advancing_sync() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    for (initial, after, cancel_response) in [
        ("uploading", "cancelled", Some("200 OK")),
        ("uploading", "processing", Some("409 Conflict")),
        ("processing", "processing", None),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let owner = settings::UploadOwner {
            base_url: format!("http://{}", listener.local_addr().unwrap()),
            space_id: "7".into(),
            account_id: "wechat-a".into(),
            user_id: 9,
            device_id: "device-a".into(),
        };
        let token = format!(
            "header.{}.signature",
            URL_SAFE_NO_PAD.encode(br#"{"user_id":9,"device_id":"device-a","exp":4102444800}"#)
        );
        let path = "/api/v1/chat/uploads/42";
        let mut requests = vec![(format!("GET {path}"), "200 OK", initial)];
        if let Some(status) = cancel_response {
            requests.push((format!("POST {path}/cancel"), status, after));
        }
        requests.push((format!("GET {path}"), "200 OK", after));
        let server = std::thread::spawn(move || {
            for (request, status, state) in requests {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "missing {request}");
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                // macOS may inherit O_NONBLOCK from the listener; honor the read timeout.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut headers = BufReader::new(&stream);
                let mut line = String::new();
                headers.read_line(&mut line).unwrap();
                assert!(line.starts_with(&format!("{request} HTTP/")), "{line}");
                loop {
                    line.clear();
                    assert!(headers.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let payload = serde_json::json!({"data": {
                    "id": 42, "status": state, "uploaded_by_id": 9,
                    "device_id": "device-a", "source_account_id": "wechat-a",
                    "source_type": "wechat", "space_id": "7", "idempotency_key": "key"
                }});
                let body = payload.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ).unwrap();
            }
        });
        let data = tempfile::tempdir().unwrap();
        let mut value = settings::AppSettings::default();
        value.active_account_id = owner.account_id.clone();
        value.devify.base_url = owner.base_url.clone();
        value.devify.active_space_id = Some(owner.space_id.clone());
        value.devify.device_id = owner.device_id.clone();
        value.runtime.sources.insert(
            owner.account_id.clone(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                completed: true,
                acknowledged: Some(serde_json::json!({})),
                ..Default::default()
            },
        );
        value
            .chat
            .allowed_usernames
            .insert(owner.account_id.clone(), vec!["allowed".into()]);
        let job = settings::UploadJob {
            id: "job-42".into(),
            batch_id: Some(42),
            create_started: Some(true),
            create_key: Some("key".into()),
            owner: Some(owner.clone()),
            account_id: owner.account_id.clone(),
            space_id: owner.space_id.clone(),
            status: "processing".into(),
            sync_advance: true,
            scope: Some(settings::UploadScope {
                usernames: vec!["removed".into(), "allowed".into()],
                since: None,
                until: None,
                base_url: owner.base_url.clone(),
                message_selection: BTreeMap::new(),
            }),
            ..Default::default()
        };
        value.upload_queue.push(job.clone());
        assert!(source_needs_execution(&value, &owner, Local::now(), false));
        settings::save(data.path(), &value).unwrap();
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
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                assert!(cancel_removed_scope(data.path(), &owner, &token, &job)
                    .await
                    .unwrap());
                reconcile_owned_job(data.path(), &owner, &token, &job)
                    .await
                    .unwrap();
            });
        server.join().unwrap();
        let saved = settings::load(data.path()).unwrap();
        assert_eq!(saved.upload_queue[0].status, after);
        assert!(saved.sync.cursors.is_empty());
        assert_eq!(
            upload_job_needs_reconciliation(&saved.upload_queue[0]),
            after != "cancelled"
        );
    }
}
