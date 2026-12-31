//! Configuration submission and task-state IPC.
use super::*;

static CONFIG_SUBMIT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) async fn flush_config_outbox(app: &AppHandle) -> Result<(), String> {
    let _serial = CONFIG_SUBMIT.lock().await;
    if app_exiting() {
        return Ok(());
    }
    let data = app_data(app);
    let mut value = config_runtime::activate_profile(&data)?;
    let legacy: Vec<_> = value
        .sync
        .owners
        .values()
        .filter(|o| !value.runtime.sources.contains_key(&o.account_id) && value.sync.enabled)
        .cloned()
        .collect();
    if !legacy.is_empty() {
        value = settings::update(&data, |s| {
            for old in legacy {
                if config_runtime::local_owner(&data, s, &old.account_id)
                    .is_ok_and(|o| config_runtime::same_principal(&o, &old))
                {
                    config_runtime::enqueue(s, old)?;
                }
            }
            Ok(())
        })?;
    }
    let mut failed: Vec<settings::UploadOwner> = Vec::new();
    let mut first_error = None;
    let mut initial = Some(value);
    for _ in 0..128 {
        if app_exiting() {
            return Ok(());
        }
        let value = match initial.take() {
            Some(value) => value,
            None => settings::load(&data)?,
        };
        let now = Utc::now().timestamp();
        let eligible = |owner: &settings::UploadOwner| {
            !failed
                .iter()
                .any(|old| config_runtime::same_principal(old, owner))
                && config_runtime::local_owner(&data, &value, &owner.account_id)
                    .is_ok_and(|live| config_runtime::same_principal(&live, owner))
        };
        // Cancel superseded multipart stages before negotiating new ones. A
        // durable tombstone survives lost cancellation responses/restarts.
        if let Some((id, owner)) = value.runtime.cancelled_staging.iter().find(|(id, owner)| {
            eligible(owner)
                && value
                    .runtime
                    .config_retry_until
                    .get(*id)
                    .is_none_or(|until| *until <= now)
        }) {
            let result = match devify_access_token_async(&data, &owner.base_url).await {
                Ok(token) => config_transport::cancel_abandoned(&data, owner, id, &token).await,
                Err(error) => Err(error.to_string().into()),
            };
            settings::update(&data, |s| {
                if s.runtime
                    .cancelled_staging
                    .get(id)
                    .is_some_and(|old| config_runtime::same_principal(old, owner))
                {
                    match &result {
                        Ok(()) => {
                            s.runtime.cancelled_staging.remove(id);
                            s.runtime.config_retry_until.remove(id);
                        }
                        Err(error) => {
                            s.runtime.config_retry_until.insert(
                                id.clone(),
                                error.retry_until.unwrap_or_else(|| {
                                    config_transport::retry_deadline(
                                        &reqwest::header::HeaderMap::new(),
                                        30,
                                        Utc::now(),
                                    )
                                }),
                            );
                            s.runtime.last_error = Some(error.message.clone());
                        }
                    }
                }
                Ok(())
            })?;
            if let Err(error) = result {
                first_error.get_or_insert(error.message);
                failed.push(owner.clone());
            }
            continue;
        }
        let pending = value.runtime.next_pending(now, eligible).cloned();
        let Some(mutation) = pending else {
            break;
        };
        let owner = &mutation.owner;
        // The outbox belongs to its original login, including while another
        // login or service replaces the current settings during an await.
        let result = match value.runtime.blocked.get(mutation.id()) {
            Some(error) => Err(config_transport::Failure {
                message: error.clone(),
                blocked: true,
                retry_until: None,
            }),
            None => match devify_access_token_async(&data, &owner.base_url).await {
                Ok(token) => config_transport::submit(&data, &mutation, &token).await,
                Err(error) => Err(error.to_string().into()),
            },
        };
        if let Err(error) = result {
            let mut superseded = false;
            settings::update(&data, |s| {
                if !s.runtime.pending.iter().any(|m| m.id() == mutation.id()) {
                    superseded = true;
                    return Ok(());
                }
                if !s.runtime.blocked.contains_key(mutation.id())
                    && config_runtime::local_owner(&data, s, &owner.account_id)
                        .is_ok_and(|o| config_runtime::same_principal(&o, owner))
                {
                    s.runtime.last_error = Some(error.message.clone());
                    if let Some(until) = error.retry_until {
                        s.runtime
                            .config_retry_until
                            .insert(mutation.id().into(), until);
                    }
                    if error.blocked {
                        if let Some(index) = s
                            .runtime
                            .pending
                            .iter()
                            .position(|m| m.id() == mutation.id())
                        {
                            superseded = s.runtime.pending[index + 1..]
                                .iter()
                                .any(|m| config_runtime::same_principal(&m.owner, owner));
                            config_runtime::abandon_mutation(s, mutation.id(), superseded);
                            if !superseded {
                                s.runtime
                                    .blocked
                                    .insert(mutation.id().into(), error.message.clone());
                            }
                        }
                    }
                }
                Ok(())
            })?;
            emit_task_runtime(app);
            if superseded {
                continue;
            }
            first_error.get_or_insert(error.message);
            failed.push(owner.clone());
            continue;
        }
        let saved = settings::update(&data, |s| {
            let live = config_runtime::local_owner(&data, s, &owner.account_id)?;
            if !config_runtime::same_principal(&live, owner) {
                return Err("登录状态已改变。".into());
            }
            let Some(index) = s.runtime.pending.iter().position(|m| {
                m.id() == mutation.id() && config_runtime::same_principal(&m.owner, owner)
            }) else {
                // A more restrictive selection may have replaced this multipart
                // while its last request was already on the wire. Never activate
                // an obsolete local acknowledgement; reconcile its tombstone.
                return Ok(());
            };
            s.runtime.pending.remove(index);
            s.runtime.staging.remove(mutation.id());
            s.runtime.config_retry_until.remove(mutation.id());
            if let Some(source) = s.runtime.sources.get_mut(&owner.account_id) {
                if !source.owner.as_ref().is_some_and(|current| config_runtime::same_principal(current, owner)) {
                    return Err("登录状态已改变。".into());
                }
                let revision = mutation.body["local_revision"].as_u64().ok_or("配置版本无效。")?;
                if revision < source.confirmed_revision {
                    return Ok(());
                }
                source.confirmed_revision = revision;
                source.acknowledged = Some(mutation.body["payload"].clone());
                if mutation.body["payload"]["setup_state"] == "completed" {
                    if source.active.as_ref() != Some(&mutation.body["payload"]) {
                        source.scan_remaining = 0;
                        source.last_run_at = None;
                        source.last_full_scan_at = None;
                    }
                    source.active = Some(mutation.body["payload"].clone());
                }
            }
            if failed.is_empty() {
                s.runtime.last_error = None;
            }
            Ok(())
        })?;
        publish_task_runtime(app, &data, &saved);
    }
    first_error.map_or(Ok(()), Err)
}

#[tauri::command]
pub(super) async fn connector_setup_state(
    app: AppHandle,
    account_id: String,
    completed: bool,
    skip_backup: Option<bool>,
    wizard_step: Option<String>,
) -> Result<settings::AppSettings, String> {
    if account_id.trim().is_empty() {
        return Err("请先选择本机账号。".into());
    }
    if wizard_step.as_deref().is_some_and(|step| !matches!(step, "sessions" | "backup")) {
        return Err("无效的连接向导步骤。".into());
    }
    let data = app_data(&app);
    settings::update(&data, |s| {
        let owner = config_runtime::local_owner(&data, s, &account_id)?;
        let source = s.runtime.sources.entry(account_id.clone()).or_default();
        if source
            .owner
            .as_ref()
            .is_some_and(|old| !config_runtime::same_principal(old, &owner))
        {
            // An explicit new wizard is the only action that can rebind a source.
            if completed {
                return Err("请为当前登录账号重新完成连接向导。".into());
            }
            *source = Default::default();
        }
        source.owner = Some(owner.clone());
        source.draft = !completed;
        source.completed = completed;
        source.wizard_step = if completed { None } else { Some(wizard_step.clone().unwrap_or_else(|| "sessions".into())) };
        source.backup_enabled = Some(!skip_backup.unwrap_or(false));
        if completed && !skip_backup.unwrap_or(false) {
            let names = s
                .chat
                .allowed_usernames
                .get(&account_id)
                .cloned()
                .unwrap_or_default();
            if names.is_empty() {
                return Err("请先选择要备份的会话。".into());
            }
            let since = Utc::now().timestamp() - 7 * 86400;
            let ranges = s.chat.initial_ranges.entry(account_id.clone()).or_default();
            for name in names {
                ranges.entry(name).or_insert(settings::InitialRange {
                    since: Some(since),
                    until: None,
                });
            }
        }
        config_runtime::enqueue(s, owner)
    })?;
    emit_task_runtime(&app);
    let result = flush_config_outbox(&app).await;
    let current = settings::load(&data)?;
    let owner = config_runtime::local_owner(&data, &current, &account_id)?;
    if current.runtime.pending.iter().any(|m| config_runtime::same_principal(&m.owner, &owner))
        || current.runtime.sources.get(&account_id).is_none_or(|source| source.completed != completed)
    {
        return Err(result.err().unwrap_or_else(|| "服务端未确认本次设置，请重试。".into()));
    }
    TASK_WAKE.notify_one();
    emit_task_runtime(&app);
    Ok(current)
}

#[tauri::command]
pub(super) fn task_runtime_pause(app: AppHandle, paused: bool) -> Result<(), String> {
    apply_backup_pause(app, paused, |_| Ok(()))
}

pub(super) fn apply_backup_pause(
    app: AppHandle,
    paused: bool,
    check: impl FnOnce(&settings::AppSettings) -> Result<(), String>,
) -> Result<(), String> {
    if app_exiting() {
        return Err("应用正在退出。".into());
    }
    let data = app_data(&app);
    let Some(value) = set_backup_paused_if(&data, paused, check)? else {
        return Ok(());
    };
    if paused {
        abort_in_flight_uploads();
    }
    TASK_WAKE.notify_one();
    publish_task_runtime(&app, &data, &value);
    // The durable local switch takes effect immediately, including while offline.
    // Scheduling waits for this same transaction's configuration acknowledgement.
    tauri::async_runtime::spawn(async move {
        let _ = flush_config_outbox(&app).await;
        TASK_WAKE.notify_one();
        emit_task_runtime(&app);
    });
    Ok(())
}

fn set_backup_paused_if(
    data: &Path,
    paused: bool,
    check: impl FnOnce(&settings::AppSettings) -> Result<(), String>,
) -> Result<Option<settings::AppSettings>, String> {
    settings::update_if(data, |s| {
        check(s)?;
        let enabled = !paused;
        if s.sync.enabled == enabled && s.runtime.paused == paused {
            return Ok(false);
        }
        config_runtime::set_backup_enabled(s, enabled);
        config_runtime::enqueue_current_sources(data, s, paused)?;
        Ok(true)
    })
}

#[cfg(test)]
pub(super) fn set_backup_paused(data: &Path, paused: bool) -> Result<(), String> {
    set_backup_paused_if(data, paused, |_| Ok(())).map(|_| ())
}

#[tauri::command]
pub(super) fn task_runtime_status(app: AppHandle) -> Result<serde_json::Value, String> {
    let data = app_data(&app);
    let s = settings::load_shared(&data)?;
    runtime_snapshot(&app, &data, &s)
}

fn runtime_snapshot(
    app: &AppHandle,
    data: &Path,
    s: &settings::AppSettings,
) -> Result<serde_json::Value, String> {
    let accounts: HashSet<_> = s
        .upload_queue
        .iter()
        .map(|j| j.account_id.clone())
        .chain(s.runtime.sources.keys().cloned())
        .collect();
    let owners: HashMap<_, _> = accounts
        .into_iter()
        .filter_map(|a| {
            config_runtime::local_owner(data, s, &a)
                .ok()
                .map(|o| (a, o))
        })
        .collect();
    let mut jobs: Vec<_> = s
        .upload_queue
        .iter()
        // Background reconciliation is not a user task. Retain actionable failures.
        .filter(|j| j.wechat_repair.is_none() || j.status == "failed")
        .filter(|j| {
            owners.get(&j.account_id).is_some_and(|o| {
                j.owner
                    .as_ref()
                    .is_some_and(|old| config_runtime::same_principal(old, o))
            })
        })
        .cloned()
        .collect();
    jobs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    jobs.truncate(200);
    for job in &mut jobs {
        if let Some(scope) = job.scope.as_mut() {
            scope.message_selection.clear();
        }
        job.wechat_missing.clear();
        job.wechat_repair = None;
        job.covered.clear();
        job.voice_pending.clear();
        job.voice_processed.clear();
        job.initial_chunks.clear();
        job.initial_policies.clear();
        job.initial_baselines.clear();
    }
    let errors: Vec<_> = s
        .runtime
        .sources
        .iter()
        .filter(|(a, source)| {
            owners.get(*a).is_some_and(|o| {
                source
                    .owner
                    .as_ref()
                    .is_some_and(|old| config_runtime::same_principal(old, o))
            })
        })
        .filter(|(account, source)| task_runtime::recovery_reason(account, source).is_none()
            || !source.completed || source.draft || source.backup_enabled == Some(false))
        .filter_map(|(account, source)| {
            let error = source.last_error.as_deref()?;
            // Upgrade old user-facing key errors to a neutral status until a fresh read confirms them.
            Some(
                if !whatsapp::is_account(account)
                    && matches!(
                        error,
                        "数据库已重新加密，需重新提取密钥。"
                            | "没有该数据库的密钥。请先用密钥工具提取并导入。"
                            | "保存的密钥格式无效。"
                            | "已保存的密钥未通过数据库首页校验。"
                    )
                {
                    task_runtime::WECHAT_BACKUP_RECHECK
                } else {
                    error
                },
            )
        })
        .take(3)
        .collect();
    let error = s
        .runtime
        .last_error
        .clone()
        .or_else(|| (!errors.is_empty()).then(|| errors.join("；")));
    let context = desktop_credentials::load(data, &s.devify.base_url)
        .ok()
        .and_then(|c| {
            access_token_claim(&c.access, "user_id").map(|user| {
                hex::encode(sha2::Sha256::digest(
                    format!(
                        "{}\0{user}\0{}\0{}",
                        s.devify.base_url,
                        s.devify.active_space_id.as_deref().unwrap_or(""),
                        s.devify.device_id
                    )
                    .as_bytes(),
                ))
            })
        });
    let running = app
        .state::<UploadState>()
        .syncing
        .uploading_accounts()
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let summaries = summary_jobs::snapshots(app);
    let running=running || summaries.iter().any(|j|matches!(j["status"].as_str(),Some("queued"|"running"|"processing")));
    let mut jobs=serde_json::to_value(&jobs).map_err(|e|e.to_string())?.as_array().cloned().unwrap_or_default();
    jobs.extend(summaries);
    let sources = source_snapshots(s, &owners);
    Ok(
        serde_json::json!({"context":context,"revision":s.settings_revision,"sources":sources,"paused":!config_runtime::backup_enabled(s),"running":running,"pending_config":s.runtime.pending.iter().filter(|m|config_runtime::local_owner(data,s,&m.owner.account_id).is_ok_and(|o|config_runtime::same_principal(&o,&m.owner))).count(),"error":error,"jobs":jobs}),
    )
}

fn source_snapshots(s: &settings::AppSettings, owners: &HashMap<String, settings::UploadOwner>) -> Vec<serde_json::Value> {
    let show_attachments = s.backup.attachments != "text";
    s.runtime.sources.iter().filter(|(account, source)| {
        owners.get(*account).is_some_and(|owner| source.owner.as_ref()
            .is_some_and(|old| config_runtime::same_principal(old, owner)))
    }).map(|(account, source)| {
        let progress = task_runtime::wechat_repair::snapshot(s, &owners[account]);
        let needs_backfill = progress.as_ref().is_some_and(|p| {
            p["attachments"].as_u64().is_none_or(|count| count > 0)
        });
        serde_json::json!({
        "account_id": account,
        "platform": crate::expected_source_type(account),
        "config_revision": source.confirmed_revision,
        "setup_complete": source.completed && !source.draft && source.active.is_some(),
        "backup_enabled": source.backup_enabled != Some(false),
        "backup_needs_keys": task_runtime::wechat_backup_needs_keys(account, source),
        "recovery_reason": task_runtime::recovery_reason(account, source),
        "recovery_phase": task_runtime::recovery_phase(account, source),
        "attachment_index_issue": source.wechat_attachment_index
            .filter(|_| show_attachments)
            .and_then(config_runtime::WechatAttachmentIndexRead::issue),
        "attachment_backfill_needed": needs_backfill,
        "wechat_progress": progress,
        "wizard_step": if source.completed && !source.draft && source.active.is_some() { None } else { Some(resume_step(source)) },
    })}).collect()
}

fn resume_step(source: &config_runtime::Source) -> &str {
    source.wizard_step.as_deref().filter(|step| matches!(*step, "sessions" | "backup")).unwrap_or_else(|| {
        // Older clients did not persist a step. Only a confirmed selection can
        // advance that legacy draft to the shared-schedule confirmation.
        if source.acknowledged.as_ref().is_some_and(|body| {
            body["usernames"].as_array().is_some_and(|names| !names.is_empty())
                && body["initial_ranges"].as_object().is_some_and(|ranges| !ranges.is_empty())
        }) { "backup" } else { "sessions" }
    })
}

#[cfg(test)]
mod source_snapshot_tests {
    use super::*;

    #[test]
    fn a_confirmed_text_batch_does_not_hide_its_attachment_gap() {
        use config_runtime::{WechatAttachmentIndexRead, WechatRecoveryReason};
        let owner = settings::UploadOwner {
            account_id: "wechat-fixture".into(),
            user_id: 1,
            device_id: "device".into(),
            space_id: "space".into(),
            base_url: "https://example.invalid".into(),
        };
        let account = &owner.account_id;
        let owners = HashMap::from([(account.clone(), owner.clone())]);
        let mut value = settings::AppSettings::default();
        value.runtime.sources.insert(
            account.clone(),
            config_runtime::Source {
                owner: Some(owner.clone()),
                completed: true,
                full_backup_resumed: true,
                recovery_job_id: Some("after-recovery".into()),
                wechat_attachment_index: Some(WechatAttachmentIndexRead::Unreadable(
                    WechatRecoveryReason::Permission,
                )),
                ..Default::default()
            },
        );
        let row = &source_snapshots(&value, &owners)[0];
        assert_eq!(row["recovery_phase"], "backup_succeeded");
        assert_eq!(row["attachment_index_issue"], "permission");

        value
            .runtime
            .sources
            .get_mut(account)
            .unwrap()
            .wechat_attachment_index = Some(WechatAttachmentIndexRead::Readable);
        value.upload_queue.push(settings::UploadJob {
            owner: Some(settings::UploadOwner {
                user_id: 2,
                ..owner.clone()
            }),
            status: "completed".into(),
            wechat_attachment_gap: Some(WechatRecoveryReason::Permission),
            account_id: account.clone(),
            ..Default::default()
        });
        assert_eq!(
            source_snapshots(&value, &owners)[0]["attachment_backfill_needed"],
            false
        );
        value.upload_queue[0].owner = Some(owner.clone());
        let row = &source_snapshots(&value, &owners)[0];
        assert!(row["attachment_index_issue"].is_null());
        assert_eq!(row["attachment_backfill_needed"], true);

        value.backup.attachments = "text".into();
        assert_eq!(
            source_snapshots(&value, &owners)[0]["attachment_backfill_needed"],
            false
        );
    }

    #[test]
    fn resume_uses_saved_step_and_only_migrates_confirmed_legacy_selections() {
        let mut source = config_runtime::Source { draft: true, ..Default::default() };
        assert_eq!(resume_step(&source), "sessions");
        source.acknowledged = Some(serde_json::json!({"usernames":["chat"],"initial_ranges":{"chat":{"since":1}}}));
        assert_eq!(resume_step(&source), "backup");
        source.wizard_step = Some("sessions".into());
        assert_eq!(resume_step(&source), "sessions");
        source.wizard_step = Some("backup".into());
        let restored: config_runtime::Source = serde_json::from_value(serde_json::to_value(source).unwrap()).unwrap();
        assert_eq!(resume_step(&restored), "backup");
    }

    #[test]
    fn unfinished_setup_survives_restart_and_is_hidden_from_another_login() {
        let account = "123@s.whatsapp.net".to_string();
        let owner = settings::UploadOwner { account_id: account.clone(), user_id: 1, device_id: "device".into(), space_id: "space".into(), base_url: "https://example.invalid".into() };
        let mut s = settings::AppSettings::default();
        s.runtime.sources.insert(account.clone(), config_runtime::Source { owner: Some(owner.clone()), draft: true, completed: false, ..Default::default() });
        let owners = HashMap::from([(account.clone(), owner.clone())]);
        let restored = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(source_snapshots(&restored, &owners)[0]["setup_complete"], false);
        let source = s.runtime.sources.get_mut(&account).unwrap();
        source.draft = false;
        source.completed = true;
        assert_eq!(source_snapshots(&s, &owners)[0]["setup_complete"], false);
        let active = config_runtime::payload(&s, &account, false);
        s.runtime.sources.get_mut(&account).unwrap().active = Some(active);
        assert_eq!(source_snapshots(&s, &owners)[0]["setup_complete"], true);
        let other = settings::UploadOwner { user_id: 2, ..owner };
        assert!(source_snapshots(&s, &HashMap::from([(account, other)])).is_empty());
    }
}
pub(super) fn emit_task_runtime(app: &AppHandle) {
    let data = app_data(app);
    if let Ok(value) = settings::load_shared(&data) {
        publish_task_runtime(app, &data, &value);
    }
}

pub(super) fn publish_task_runtime(app: &AppHandle, data: &Path, value: &settings::AppSettings) {
    #[cfg(target_os = "macos")]
    {
        crate::desktop_lifecycle::update_menu(app, data, value);
        if !crate::desktop_lifecycle::presented(app) {
            return;
        }
    }
    if let Ok(snapshot) = runtime_snapshot(app, data, value) {
        let _ = app.emit("task-runtime", snapshot);
    }
}
