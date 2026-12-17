//! Fixed desktop cloud commands; no server credentials or URL forwarding.
use super::*;

pub(super) fn is_command(command: &str) -> bool {
    matches!(
        command,
        "cloud-context"
            | "todos"
            | "todo"
            | "reports"
            | "report"
            | "topics"
            | "topic"
            | "topic-reports"
            | "complete-event"
    )
}
fn path(cli: &Cli) -> Result<String, String> {
    let command = if cli.command == "cloud-context" {
        "context"
    } else {
        cli.command.as_str()
    };
    let list = matches!(command, "todos" | "reports" | "topics");
    let detail = matches!(command, "todo" | "report" | "topic" | "topic-reports");
    if !is_command(&cli.command) || cli.command == "complete-event" {
        return Err("未知云端命令。".into());
    }
    let allowed: &[&str] = match command {
        "context" => &[],
        "todos" => &[
            "space",
            "page",
            "page-size",
            "category",
            "status",
            "keyword",
        ],
        "reports" => &["space", "page", "page-size", "status"],
        "topics" => &["space", "page", "page-size"],
        "todo" => &["space", "id", "completion-ref"],
        _ => &["space", "id"],
    };
    if cli
        .args
        .values
        .keys()
        .any(|key| !allowed.contains(&key.as_str()))
        || cli.args.flags.iter().any(|key| key != "json")
    {
        return Err(
            "该云端命令不支持此参数；云端空间不是聊天来源 --account。请运行 aimychats-cli help。".into(),
        );
    }
    let mut pairs = Vec::new();
    if list || detail {
        pairs.push(format!("space_id={}", encode(cli.args.required("space")?)));
    }
    if detail {
        let id = cli
            .args
            .signed("id")?
            .filter(|id| *id > 0)
            .ok_or("--id 必须是正整数。")?;
        pairs.push(format!("id={id}"));
    }
    if let Some(reference) = cli.args.values.get("completion-ref") {
        if reference.len() != 1 {
            return Err("仅接受一个用于核验原事件的 --completion-ref。".into());
        }
        pairs.push(format!("completion_ref={}", encode(cli.args.required("completion-ref")?)));
    }
    for (flag, key, max) in [
        ("page", "page", u32::MAX as usize),
        ("page-size", "page_size", 100),
    ] {
        if let Some(n) = cli.args.number(flag)? {
            if n == 0 || n > max {
                return Err(format!("--{flag} 范围为 1–{max}。"));
            }
            pairs.push(format!("{key}={n}"));
        }
    }
    for (flag, key) in [
        ("category", "viewer_relevance"),
        ("status", "status"),
        ("keyword", "q"),
    ] {
        if let Some(value) = cli.args.last(flag) {
            pairs.push(format!("{key}={}", encode(value)));
        }
    }
    Ok(format!(
        "/api/cloud/{command}{}{}",
        if pairs.is_empty() { "" } else { "?" },
        pairs.join("&")
    ))
}
pub(super) fn dispatch(cli: &Cli) -> Result<String, String> {
    if cli.command == "complete-event" {
        return complete_event(cli);
    }
    let value = request_json(cli, "GET", &path(cli)?, None)?;
    let mut text = pretty(&value)?;
    if !cli.json {
        if let Some(page) = value["next_page"].as_u64() {
            text.push_str(&format!(
                "\n下一页：保持当前空间和筛选参数，传入 --page {page}。"
            ));
        }
        if value["history_complete"] == false {
            text.push_str("\n注意：仅最近最多 50 份主题报告，不是完整历史。请逐页浏览 reports，核对 source_info.subscription_id。");
        }
    }
    Ok(text)
}

pub(super) fn not_submitted(message: impl std::fmt::Display) -> String {
    format!("[completion_not_submitted] 本次未提交事件修改。{message}")
}

pub(super) fn completion_unconfirmed() -> String {
    "[completion_unconfirmed] 结果未确认。请使用原服务、账号、空间和事件 ID，只读查询一次事件状态，不要再次提交关闭请求。".into()
}

fn complete_event(cli: &Cli) -> Result<String, String> {
    let allowed = ["space", "id", "completion-ref"];
    if !cli.args.flags.is_empty()
        || cli.args.values.iter().any(|(key, values)| {
            !allowed.contains(&key.as_str()) || values.len() != 1
        })
    {
        return Err(not_submitted("只接受一组 --space、--id 和 --completion-ref；不能批量完成或指定状态。"));
    }
    let space = cli.args.required("space").map_err(not_submitted)?;
    let id = cli
        .args
        .signed("id").map_err(not_submitted)?
        .filter(|&id| id > 0)
        .ok_or_else(|| not_submitted("--id 必须是正整数。"))?;
    let completion_ref = cli.args.required("completion-ref").map_err(not_submitted)?;
    if completion_ref.len() != 3 * 64 + 2 || !completion_ref.split('.').all(|part| {
        part.len() == 64 && part.bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        return Err(not_submitted("--completion-ref 必须使用该事件详情返回的有效引用。"));
    }
    let body = serde_json::json!({"space_id":space,"id":id,"completion_ref":completion_ref});
    // The query adapter rewrites HTTP errors and suggests retries; the write does neither.
    let response = http(cli, "POST", "/api/cloud/event-complete", Some(&body.to_string()))?;
    let value: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    if !(200..300).contains(&response.status) {
        let status = response.status;
        let code = value["code"].as_str();
        let message = value["error"].as_str();
        return Err(match (code, message) {
            (Some("completion_unconfirmed"), _) => completion_unconfirmed(),
            (Some(code @ ("completion_not_submitted" | "completion_rejected"
                | "event_changed" | "event_identity_changed" | "event_version_unavailable")), Some(message)) =>
                format!("[{code}] {message}（HTTP {status}）"),
            _ if matches!(status, 400 | 401 | 405 | 422) => not_submitted(format!(
                "{}（HTTP {status}）", message.unwrap_or("本机客户端拒绝了该完成请求。")
            )),
            _ if (400..500).contains(&status) && status != 408 => format!(
                "[completion_rejected] {}（HTTP {status}）",
                message.unwrap_or(match status {
                    403 => "无权编辑该事件。",
                    404 => "事件不存在或无权访问。",
                    _ => "服务端拒绝将事件标记为完成。",
                })
            ),
            _ => completion_unconfirmed(),
        });
    }
    if value["space_id"] != space
        || value["item"]["id"].as_i64() != Some(id)
        || value["item"]["status"] != "done"
        || !matches!(value["outcome"].as_str(), Some("completed" | "already_done"))
    {
        return Err(completion_unconfirmed());
    }
    pretty(&value)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn cli(command: &str, flags: &[&str]) -> Cli {
        Cli {
            endpoint: "http://127.0.0.1:18766".into(),
            token: None,
            json: true,
            command: command.into(),
            args: parse_flags(&flags.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap(),
        }
    }
    #[test]
    fn a_missing_cloud_record_is_not_misreported_as_an_old_client() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).unwrap() > 0);
            let body = r#"{"error":"Resource not found or forbidden","status":404}"#;
            write!(
                stream,
                "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let mut query = cli("report", &["--space", "space-91", "--id", "9"]);
        query.endpoint = endpoint;
        let error = super::super::dispatch(query).unwrap_err();
        server.join().unwrap();
        assert!(error.contains("Resource not found or forbidden"));
        assert!(error.contains("HTTP 404"));
        assert!(!error.contains("改造前"));
    }

    #[test]
    fn cloud_commands_dispatch_the_documented_bounded_get() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let (mut stream, _) = loop {
                if let Ok(socket) = listener.accept() {
                    break socket;
                }
                if std::time::Instant::now() > deadline {
                    return String::new();
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = [0; 4096];
            let n = stream.read(&mut request).unwrap();
            let body = r#"{"source":"remote","space_id":"space-91","list":[],"next_page":3}"#;
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            String::from_utf8_lossy(&request[..n]).into_owned()
        });
        let raw: Vec<_> = [
            "--space",
            "space-91",
            "--page",
            "2",
            "--page-size=2",
            "--category",
            "my_todo",
            "--status",
            "unfinished",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let parsed = parse_flags(&raw);
        assert!(parsed.is_ok(), "cloud query flags must parse");
        let result = super::super::dispatch(Cli {
            endpoint,
            token: Some("local-test-token".into()),
            json: true,
            command: "todos".into(),
            args: parsed.unwrap(),
        })
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap()["next_page"],
            3
        );
        let request = server.join().unwrap();
        assert!(request.starts_with("GET /api/cloud/todos?space_id=space-91&page=2&page_size=2&viewer_relevance=my_todo&status=unfinished "),"{request}");
        assert!(request
            .to_lowercase()
            .contains("authorization: bearer local-test-token"));
    }

    #[test]
    fn detail_context_and_list_paths_are_fixed() {
        assert_eq!(
            path(&cli("cloud-context", &[])).unwrap(),
            "/api/cloud/context"
        );
        for (command, resource) in [
            ("todo", "todo"),
            ("report", "report"),
            ("topic", "topic"),
            ("topic-reports", "topic-reports"),
        ] {
            assert_eq!(
                path(&cli(command, &["--space", "space-91", "--id=7"])).unwrap(),
                format!("/api/cloud/{resource}?space_id=space-91&id=7")
            );
        }
        assert_eq!(
            path(&cli(
                "reports",
                &["--space", "space-91", "--page", "3", "--status", "failed"]
            ))
            .unwrap(),
            "/api/cloud/reports?space_id=space-91&page=3&status=failed"
        );
    }
    #[test]
    fn invalid_or_ignored_flags_never_reach_the_reader() {
        for flags in [
            vec![],
            vec!["--space", "s", "--page", "0"],
            vec!["--space", "s", "--page-size", "101"],
            vec!["--space", "s", "--account", "wxid"],
        ] {
            assert!(path(&cli("todos", &flags)).is_err());
        }
        assert!(path(&cli("todo", &["--space", "s", "--id", "-1"])).is_err());
        assert!(path(&cli(
            "topic-reports",
            &["--space", "s", "--id", "7", "--page", "2"]
        ))
        .is_err());
        assert!(path(&cli("reports", &["--space", "s", "--keyword", "ignored"])).is_err());
    }

    #[test]
    fn complete_event_posts_one_bound_target_and_checks_the_receipt() {
        use std::io::{BufRead, BufReader};
        let proof = format!("{0}.{0}.{0}", "a".repeat(64));
        let flags = ["--space", "space-91", "--id", "7", "--completion-ref", &proof];
        assert!(is_command("complete-event"));
        for valid_receipt in [true, false] {
            let mut call = cli("complete-event", &flags);
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            call.endpoint = format!("http://{}", listener.local_addr().unwrap());
            let proof = proof.clone();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                assert_eq!(first, "POST /api/cloud/event-complete HTTP/1.1\r\n");
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" { break; }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(),
                    serde_json::json!({"space_id":"space-91","id":7,"completion_ref":proof}));
                let reply = serde_json::json!({"space_id":"space-91","outcome":"completed","item":{
                    "id":if valid_receipt {7} else {8},"status":"done","title":"Test event"
                }});
                let reply = reply.to_string();
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            });
            let result = super::super::dispatch(call);
            server.join().unwrap();
            if valid_receipt {
                assert!(result.unwrap().contains("\"status\": \"done\""));
            } else {
                assert!(result.unwrap_err().contains("completion_unconfirmed"));
            }
        }
        for extra in [vec!["--id", "8"], vec!["--status", "open"], vec!["--account", "wrong"]] {
            let mut flags = flags.to_vec();
            flags.extend(extra);
            let mut call = cli("complete-event", &flags);
            call.endpoint = "http://127.0.0.1:0".into();
            let error = super::super::dispatch(call).unwrap_err();
            assert!(!error.contains("connection_"), "invalid operation reached the bridge: {error}");
        }
    }

    #[test]
    fn event_write_errors_distinguish_no_submission_rejection_and_unknown() {
        let proof = format!("{0}.{0}.{0}", "a".repeat(64));
        let flags = ["--space", "space-91", "--id", "7", "--completion-ref", &proof];
        let mut call = cli("complete-event", &flags);
        call.endpoint = "http://127.0.0.1:0".into();
        let error = dispatch(&call).unwrap_err();
        assert!(error.contains("[completion_not_submitted]") && error.contains("未提交"), "{error}");
        for (status, body, expected) in [
            (403, r#"{"error":"无权编辑该事件。"}"#, "无权编辑该事件"),
            (404, r#"{"error":"事件不存在或无权访问。"}"#, "事件不存在或无权访问"),
            (504, r#"{"error":"云端写入超时，请稍后重试。"}"#, "[completion_unconfirmed]"),
            (0, "", "[completion_unconfirmed]"),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            call.endpoint = format!("http://{}", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut request = [0; 4096];
                let bytes = socket.read(&mut request).unwrap();
                assert!(request[..bytes].starts_with(b"POST /api/cloud/event-complete "));
                if status != 0 {
                    write!(socket, "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            });
            let error = dispatch(&call).unwrap_err();
            server.join().unwrap();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("稍后重试"), "{error}");
        }
    }

    #[test]
    fn only_todo_accepts_a_guarded_readback() {
        let flags = ["--space", "space-91", "--id", "7", "--completion-ref", "original"];
        assert_eq!(
            path(&cli("todo", &flags)).unwrap(),
            "/api/cloud/todo?space_id=space-91&id=7&completion_ref=original"
        );
        assert!(path(&cli("report", &flags)).is_err());
    }
}
