//! One-time reconciliation for the first-backup range regression (#167).
use super::*;
use serde::{Deserialize, Serialize};

const PAGE_SIZE: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Repair {
    owner: settings::UploadOwner,
    pending: BTreeMap<String, RepairChat>,
    #[serde(default)]
    retry_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RepairChat {
    since: Option<i64>,
    until: Option<i64>,
    upper: (i64, i64),
    after: Option<query::MessageCursor>,
    job: Option<String>,
    #[serde(default)]
    unverified: bool,
}

fn repair_index(value: &settings::AppSettings, owner: &settings::UploadOwner) -> Option<usize> {
    value
        .sync
        .whatsapp_history_repair
        .iter()
        .position(|entry| config_runtime::same_principal(&entry.owner, owner))
}

fn initial_chats(
    value: &settings::AppSettings,
    owner: &settings::UploadOwner,
    names: &[String],
) -> BTreeMap<String, RepairChat> {
    let account = &owner.account_id;
    if value.sync.owners.get(account) != Some(owner) {
        return BTreeMap::new();
    }
    let cursors = value.sync.cursors.get(account);
    let initial = value.sync.initial_progress.get(account);
    let Some(ranges) = value.chat.initial_ranges.get(account) else {
        return BTreeMap::new();
    };
    names
        .iter()
        .filter_map(|name| {
            let range = ranges.get(name)?;
            let cursor = cursors.and_then(|cursors| cursors.get(name)).or_else(|| {
                initial
                    .and_then(|initial| initial.get(name))
                    .filter(|chunk| {
                        chunk.space_id == owner.space_id
                            && settings::same_service_url(&chunk.base_url, &owner.base_url)
                    })
                    .map(|chunk| &chunk.position)
            })?;
            Some((
                name.clone(),
                RepairChat {
                    since: range.since,
                    until: range.until,
                    upper: (cursor.time, cursor.local_id),
                    after: None,
                    job: None,
                    unverified: false,
                },
            ))
        })
        .collect()
}

pub(super) fn needs_initialization(
    value: &settings::AppSettings,
    owner: &settings::UploadOwner,
) -> bool {
    whatsapp::is_account(&owner.account_id) && repair_index(value, owner).is_none()
}

pub(super) fn initialize(
    value: &mut settings::AppSettings,
    owner: &settings::UploadOwner,
    names: &[String],
) {
    if needs_initialization(value, owner) {
        let pending = initial_chats(value, owner, names);
        value.sync.whatsapp_history_repair.push(Repair {
            owner: owner.clone(),
            pending,
            retry_at: None,
        });
    }
}

fn in_saved_range(
    value: &settings::AppSettings,
    owner: &settings::UploadOwner,
    name: &str,
    chat: &RepairChat,
) -> bool {
    value
        .chat
        .allowed_usernames
        .get(&owner.account_id)
        .is_some_and(|names| names.iter().any(|item| item == name))
        && value
            .chat
            .initial_ranges
            .get(&owner.account_id)
            .and_then(|ranges| ranges.get(name))
            .is_some_and(|range| range.since == chat.since && range.until == chat.until)
}

fn next_chat<'a>(
    value: &'a settings::AppSettings,
    repair: &'a Repair,
) -> Option<(&'a str, &'a RepairChat)> {
    repair.pending.iter().find_map(|(name, chat)| {
        let waiting = chat.job.as_ref().is_some_and(|id| {
            value.upload_queue.iter().any(|job| {
                job.id == *id
                    && !matches!(job.status.as_str(), "completed" | "cancelled")
                    && !job_never_blocks_sync(job)
            })
        });
        (!waiting && !chat.unverified).then_some((name.as_str(), chat))
    })
}

pub(super) fn owns_job(
    value: &settings::AppSettings,
    owner: &settings::UploadOwner,
    id: &str,
) -> bool {
    repair_index(value, owner).is_some_and(|index| {
        value.sync.whatsapp_history_repair[index]
            .pending
            .values()
            .any(|chat| chat.job.as_deref() == Some(id))
    })
}

type KeyedMessages = Vec<(String, settings::MessageRef)>;

fn missing_messages(
    response: &serde_json::Value,
    name: &str,
    messages: KeyedMessages,
) -> Result<Vec<settings::MessageRef>, String> {
    let rows = response["list"]
        .as_array()
        .ok_or("云端消息核对响应无效。")?;
    let [row] = rows.as_slice() else {
        return Err("云端消息核对范围无效。".into());
    };
    if row["username"].as_str() != Some(name) {
        return Err("云端消息核对会话不匹配。".into());
    }
    let keys = row["keys"].as_array().ok_or("云端消息标识无效。")?;
    let found: HashSet<_> = keys
        .iter()
        .map(|item| item["message_key"].as_str().ok_or("云端消息标识无效。"))
        .collect::<Result<_, _>>()?;
    if found
        .iter()
        .any(|key| !messages.iter().any(|(expected, _)| expected == key))
    {
        return Err("云端返回了未请求的消息标识。".into());
    }
    Ok(messages
        .into_iter()
        .filter_map(|(key, message)| (!found.contains(key.as_str())).then_some(message))
        .collect())
}

async fn scan_page(
    data: &Path,
    owner: &settings::UploadOwner,
    token: &str,
    name: &str,
    chat: &RepairChat,
) -> Result<(Option<query::MessageCursor>, Option<settings::UploadJob>), String> {
    let copy = data.to_path_buf();
    let username = name.to_owned();
    let bounds = chat.clone();
    let page = tauri::async_runtime::spawn_blocking(move || {
        whatsapp::history_repair_page(
            &copy,
            &username,
            bounds.since,
            bounds.until,
            bounds.upper,
            bounds.after,
            PAGE_SIZE,
        )
    })
    .await
    .map_err(|error| error.to_string())??;
    let whatsapp::HistoryRepairPage {
        messages,
        next: after,
    } = page;
    if messages.is_empty() {
        return Ok((after, None));
    }
    let payload = serde_json::json!({
        "platform": "whatsapp", "source_account_id": owner.account_id,
        "queries": [{"username": name, "keys": messages.iter().map(|(key, _)| key).collect::<Vec<_>>()}],
    });
    let response = fixed_identity_json(
        data,
        &owner.base_url,
        token,
        reqwest::Method::POST,
        &format!("/api/v1/spaces/{}/desktop/message-keys", owner.space_id),
        Some(&payload),
    )
    .await?;
    let missing = missing_messages(&response, name, messages)?;
    let job = if missing.is_empty() {
        None
    } else {
        let scope = settings::UploadScope {
            usernames: vec![name.into()],
            since: chat.since,
            until: chat.until,
            base_url: owner.base_url.clone(),
            message_selection: BTreeMap::from([(name.into(), missing)]),
        };
        let mut job = sync_job(owner, scope)?;
        job.status = "queued".into();
        job.message = "等待补传缺失的 WhatsApp 历史消息".into();
        Some(job)
    };
    Ok((after, job))
}

fn overlapping_messages(
    previous: &settings::UploadJob,
    next: &settings::UploadJob,
    name: &str,
) -> bool {
    let previous = previous
        .scope
        .as_ref()
        .and_then(|scope| scope.message_selection.get(name));
    let next = next
        .scope
        .as_ref()
        .and_then(|scope| scope.message_selection.get(name));
    previous
        .zip(next)
        .is_some_and(|(previous, next)| next.iter().any(|message| previous.contains(message)))
}

pub(super) fn can_continue(
    value: &settings::AppSettings,
    owner: &settings::UploadOwner,
    now: chrono::DateTime<Local>,
) -> bool {
    backup::automatic_allowed_now(&value.backup, now)
        && repair_index(value, owner).is_some_and(|index| {
            let repair = &value.sync.whatsapp_history_repair[index];
            repair
                .retry_at
                .is_none_or(|retry_at| retry_at <= now.timestamp())
                && next_chat(value, repair).is_some()
        })
}

pub(super) async fn tick(data: &Path, owner: &settings::UploadOwner, token: &str, epoch: u64) {
    if try_tick(data, owner, token, epoch).await.is_ok() || upload_aborted(epoch) {
        return;
    }
    let _ = settings::update(data, |live| {
        if let Some(index) = repair_index(live, owner) {
            live.sync.whatsapp_history_repair[index].retry_at = Some(Local::now().timestamp() + 60);
        }
        Ok(())
    });
    diagnostics::flow::probe(
        data,
        "whatsapp_history_repair",
        "background",
        diagnostics::flow::Outcome::Failure,
        "history_check_failed",
    );
}

async fn try_tick(
    data: &Path,
    owner: &settings::UploadOwner,
    token: &str,
    epoch: u64,
) -> Result<(), String> {
    if upload_aborted(epoch) {
        return Ok(());
    }
    let snapshot = settings::load(data)?;
    if !can_continue(&snapshot, owner, Local::now()) || !config_runtime::ready(&snapshot, owner) {
        return Ok(());
    }
    let Some(index) = repair_index(&snapshot, owner) else {
        return Ok(());
    };
    let Some((name, chat)) = next_chat(&snapshot, &snapshot.sync.whatsapp_history_repair[index])
    else {
        return Ok(());
    };
    let (after, job) = if in_saved_range(&snapshot, owner, name, chat) {
        scan_page(data, owner, token, name, chat).await?
    } else {
        (None, None)
    };
    settings::update(data, |live| {
        validate_owner_state(live, owner, token)?;
        if upload_aborted(epoch)
            || !config_runtime::ready(live, owner)
            || account_backup_changed(&snapshot, live, &owner.account_id)
            || desktop_credentials::load(data, &owner.base_url)?.access != token
        {
            return Err("备份范围或登录状态已改变。".into());
        }
        let index = repair_index(live, owner).ok_or("找不到历史补传进度。")?;
        let repair = &mut live.sync.whatsapp_history_repair[index];
        repair.retry_at = None;
        let pending = &mut repair.pending;
        let current = pending
            .get_mut(name)
            .filter(|current| **current == *chat)
            .ok_or("历史补传进度已改变。")?;
        if let Some(job) = job {
            if let Some(previous) = live.upload_queue.iter_mut().find(|previous| {
                chat.job.as_deref() == Some(previous.id.as_str())
                    && previous.status == "completed"
                    && overlapping_messages(previous, &job, name)
            }) {
                current.unverified = true;
                previous.message = "WhatsApp 历史补传已处理，但部分消息尚未确认入库".into();
            } else {
                // Recheck this page after ingestion before moving the scan position.
                current.job = Some(job.id.clone());
                live.upload_queue.push(job);
            }
        } else if let Some(after) = after {
            current.after = Some(after);
            current.job = None;
        } else {
            pending.remove(name);
        }
        Ok(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_freezes_only_explicit_ranges_with_existing_progress() {
        let owner = settings::UploadOwner {
            base_url: "http://localhost:18080".into(),
            space_id: "workspace".into(),
            account_id: "10000000000@s.whatsapp.net".into(),
            user_id: 1,
            device_id: "fixture".into(),
        };
        let mut value = settings::AppSettings::default();
        value.sync.activate_owner(&owner);
        let account = &owner.account_id;
        let names = vec![
            "all".into(),
            "new".into(),
            "unknown".into(),
            "dates".into(),
            "partial".into(),
        ];
        value
            .chat
            .allowed_usernames
            .insert(account.clone(), names.clone());
        let cursor = settings::SyncCursor {
            time: 400,
            local_id: 22,
            boundary_count: None,
        };
        value.sync.cursors.insert(
            account.clone(),
            HashMap::from([
                ("all".into(), cursor),
                ("unknown".into(), cursor),
                ("dates".into(), cursor),
            ]),
        );
        value.sync.initial_progress.insert(
            account.clone(),
            HashMap::from([(
                "partial".into(),
                settings::InitialChunk {
                    since: Some(200),
                    until: None,
                    baseline: cursor,
                    position: settings::SyncCursor {
                        time: 350,
                        local_id: 17,
                        ..cursor
                    },
                    final_chunk: false,
                    space_id: owner.space_id.clone(),
                    base_url: owner.base_url.clone(),
                },
            )]),
        );
        value.chat.initial_ranges.insert(
            account.clone(),
            HashMap::from([
                ("all".into(), settings::InitialRange::default()),
                ("new".into(), settings::InitialRange::default()),
                ("partial".into(), settings::InitialRange::default()),
                (
                    "dates".into(),
                    settings::InitialRange {
                        since: Some(100),
                        until: Some(300),
                    },
                ),
            ]),
        );

        initialize(&mut value, &owner, &names);
        let repair = &value.sync.whatsapp_history_repair[0];
        assert_eq!(
            repair
                .pending
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["all", "dates", "partial"]
        );
        assert_eq!(repair.pending["all"].upper, (400, 22));
        assert_eq!(repair.pending["dates"].until, Some(300));
        assert_eq!(repair.pending["partial"].upper, (350, 17));
        value
            .sync
            .cursors
            .get_mut(account)
            .unwrap()
            .get_mut("all")
            .unwrap()
            .time = 900;
        value.sync.whatsapp_history_repair[0].pending.remove("all");
        let mut reopened: settings::AppSettings =
            serde_json::from_slice(&serde_json::to_vec(&value).unwrap()).unwrap();
        initialize(&mut reopened, &owner, &names);
        assert_eq!(reopened.sync.whatsapp_history_repair.len(), 1);
        assert!(!reopened.sync.whatsapp_history_repair[0]
            .pending
            .contains_key("all"));
    }

    #[test]
    fn repair_retries_saved_range_then_confirms_without_advancing_incremental_cursor() {
        use crate::runtime_tests::WhatsappBackupFixture;
        use axum::{http::StatusCode, routing::post, Json, Router};

        let fixture = WhatsappBackupFixture::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut owner = fixture.owner.clone();
            owner.base_url = format!("http://{}", listener.local_addr().unwrap());
            let mut credentials =
                desktop_credentials::load(&fixture.data, &fixture.owner.base_url).unwrap();
            credentials.base_url = owner.base_url.clone();
            desktop_credentials::save(&fixture.data, &credentials).unwrap();

            let start = 1_764_000_000;
            let name = "chat@g.us";
            let cursor = settings::SyncCursor {
                time: start + 1,
                local_id: 3,
                boundary_count: None,
            };
            fixture.message(1, start - 1, "before saved range");
            fixture.message(2, start, "missing in cloud");
            fixture.message(3, start + 1, "already uploaded");
            fixture.message(4, start + 1, "next normal upload");
            let mut value = fixture.value.clone();
            value.devify.base_url = owner.base_url.clone();
            value.sync.activate_owner(&owner);
            config_runtime::set_backup_enabled(&mut value, true);
            value.runtime.sources.insert(
                owner.account_id.clone(),
                config_runtime::Source {
                    owner: Some(owner.clone()),
                    completed: true,
                    acknowledged: Some(serde_json::json!({})),
                    ..Default::default()
                },
            );
            value.sync.cursors.insert(
                owner.account_id.clone(),
                HashMap::from([(name.into(), cursor)]),
            );
            value.chat.initial_ranges.insert(
                owner.account_id.clone(),
                HashMap::from([(
                    name.into(),
                    settings::InitialRange {
                        since: Some(start),
                        until: None,
                    },
                )]),
            );
            initialize(&mut value, &owner, &[name.into()]);
            settings::save(&fixture.data, &value).unwrap();

            let requests = std::sync::Arc::new(Mutex::new(Vec::new()));
            let observed = requests.clone();
            let router = Router::new().route(
                "/api/v1/spaces/space/desktop/message-keys",
                post(move |Json(payload): Json<serde_json::Value>| {
                    let observed = observed.clone();
                    async move {
                        let mut observed = observed.lock().unwrap();
                        observed.push(payload);
                        let keys = match observed.len() {
                            1 => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({}))),
                            2 => vec![serde_json::json!({"message_key": "srv:M3"})],
                            _ => vec![
                                serde_json::json!({"message_key": "srv:M2"}),
                                serde_json::json!({"message_key": "srv:M3"}),
                            ],
                        };
                        (
                            StatusCode::OK,
                            Json(serde_json::json!({"data": {"list": [
                                {"username": name, "keys": keys}
                            ]}})),
                        )
                    }
                }),
            );
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

            let run = || tick(&fixture.data, &owner, &credentials.access, upload_epoch());
            run().await;
            let reopened = settings::load(&fixture.data).unwrap();
            assert!(reopened.upload_queue.is_empty());
            assert!(reopened.sync.whatsapp_history_repair[0].retry_at.is_some());
            run().await;
            assert_eq!(requests.lock().unwrap().len(), 1);

            settings::update(&fixture.data, |value| {
                value.sync.whatsapp_history_repair[0].retry_at = Some(start);
                config_runtime::set_backup_enabled(value, false);
                Ok(())
            })
            .unwrap();
            run().await;
            assert_eq!(requests.lock().unwrap().len(), 1);

            settings::update(&fixture.data, |value| {
                config_runtime::set_backup_enabled(value, true);
                Ok(())
            })
            .unwrap();
            run().await;
            let reopened = settings::load(&fixture.data).unwrap();
            let [job] = reopened.upload_queue.as_slice() else {
                panic!("expected one repair job")
            };
            let mut stale = reopened.clone();
            stale.upload_queue[0].status = "failed".into();
            stale.upload_queue[0].message = "部分待上传消息已变化，请重新读取。".into();
            let mut sent = stale.clone();
            sent.upload_queue[0].create_started = Some(true);
            assert!(!retire_stale_plan(&mut sent, job, &owner));
            assert!(retire_stale_plan(&mut stale, job, &owner));
            assert_eq!(stale.upload_queue[0].status, "cancelled");
            assert!(next_chat(&stale, &stale.sync.whatsapp_history_repair[0]).is_some());
            assert!(!job.sync_advance);
            assert!(job.initial_chunks.is_empty());
            assert_eq!(
                job.scope.as_ref().unwrap().message_selection[name][0].local_id,
                2
            );
            assert_eq!(job.scope.as_ref().unwrap().message_selection[name].len(), 1);
            assert_eq!(
                reopened.sync.cursors[&owner.account_id][name].local_id,
                cursor.local_id
            );
            run().await;
            assert_eq!(requests.lock().unwrap().len(), 2);

            settings::update(&fixture.data, |value| {
                value.upload_queue[0].status = "completed".into();
                Ok(())
            })
            .unwrap();
            run().await;
            run().await;
            let finished = settings::load(&fixture.data).unwrap();
            assert!(finished.sync.whatsapp_history_repair[0].pending.is_empty());
            assert_eq!(finished.upload_queue.len(), 1);
            assert_eq!(
                finished.sync.cursors[&owner.account_id][name].local_id,
                cursor.local_id
            );
            let ordinary = plan_automatic_batch(&fixture.data, &finished, &owner, &[name.into()])
                .unwrap()
                .unwrap();
            // Normal backup replays an entire second when another row shares its cursor time.
            let scope = ordinary.scope.unwrap();
            let ids: Vec<_> = scope.message_selection[name]
                .iter()
                .map(|message| message.local_id)
                .collect();
            assert_eq!(ids, [3, 4]);
            let requests = requests.lock().unwrap();
            let expected = serde_json::json!({
                "platform": "whatsapp", "source_account_id": owner.account_id,
                "queries": [{"username": name, "keys": ["srv:M2", "srv:M3"]}]
            });
            assert_eq!(
                requests.as_slice(),
                &[expected.clone(), expected.clone(), expected]
            );
            server.abort();
        });
    }

    #[test]
    fn confirmed_abandoned_batch_can_be_checked_again() {
        use crate::runtime_tests::WhatsappBackupFixture;

        let fixture = WhatsappBackupFixture::new();
        let mut value = fixture.value.clone();
        let owner = &fixture.owner;
        let chat = "chat@g.us";
        let cursor = settings::SyncCursor {
            time: 200,
            local_id: 5,
            boundary_count: None,
        };
        value.sync.cursors.insert(
            owner.account_id.clone(),
            HashMap::from([(chat.into(), cursor)]),
        );
        value.chat.initial_ranges.insert(
            owner.account_id.clone(),
            HashMap::from([(chat.into(), settings::InitialRange::default())]),
        );
        initialize(&mut value, owner, &[chat.into()]);
        value.sync.whatsapp_history_repair[0]
            .pending
            .get_mut(chat)
            .unwrap()
            .job = Some("lost".into());
        value.upload_queue.push(settings::UploadJob {
            id: "lost".into(),
            status: "failed".into(),
            batch_id: Some(42),
            ..Default::default()
        });
        assert!(next_chat(&value, &value.sync.whatsapp_history_repair[0]).is_none());
        value.upload_queue[0].legacy_failure_confirmed = true;
        assert_eq!(
            next_chat(&value, &value.sync.whatsapp_history_repair[0])
                .unwrap()
                .0,
            chat
        );
    }

    #[test]
    fn only_missing_keys_are_selected_and_invalid_responses_fail_closed() {
        let messages: KeyedMessages = [("srv:1", 1), ("srv:2", 2)]
            .into_iter()
            .map(|(key, id)| {
                (
                    key.into(),
                    settings::MessageRef {
                        time: 100,
                        local_id: id,
                        source_shard: "whatsapp".into(),
                    },
                )
            })
            .collect();
        let response =
            serde_json::json!({"list": [{"username": "chat", "keys": [{"message_key": "srv:1"}]}]});
        let missing = missing_messages(&response, "chat", messages.clone()).unwrap();
        assert_eq!(
            missing.iter().map(|item| item.local_id).collect::<Vec<_>>(),
            [2]
        );
        assert!(missing_messages(&response, "other", messages.clone()).is_err());
        let foreign = serde_json::json!({"list": [{"username": "chat", "keys": [{"message_key": "srv:foreign"}]}]});
        assert!(missing_messages(&foreign, "chat", messages).is_err());
    }
}
