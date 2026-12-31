//! The single coordinator for durable automatic backups.
use super::*;
use diagnostics::wechat_backup::{
    Check, PhaseTimer, Retry, Skip, Skips, Stage, StateWrite, Trigger, UploadOutcome,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

pub(super) mod activity;
mod linked_upload;
mod wechat_recovery;
pub(crate) mod wechat_repair;
pub(crate) mod whatsapp_history_repair;

pub(super) use wechat_recovery::{
    is_chat_database, note_confirmed_backup, note_recovery_request,
    recovery_input, recovery_phase, recovery_reason, recovery_request_is,
    recovery_request_token, request_user_retry, resume_wechat_backup, scheduler_delay,
    verify_wechat_backup_read, wechat_backup_needs_keys, wechat_chat_read_error, RecoveryKind,
    RecoveryLease, WechatBackupReadError, WechatBackupRecovery, RECOVERY_REVIEW, WECHAT_BACKUP_RECHECK,
};
use wechat_recovery::{recovery_due_for_input, save_check_failure};
#[cfg(test)]
pub(super) use wechat_recovery::{
    changed_input_due, classify_recovery, legacy_review_due, recovery_check_due, recovery_detail,
    retry_delay_seconds,
};

#[derive(Debug, PartialEq)]
pub(super) enum RetryRemoteAction {
    ResumeArchive,
    RetryParsing,
    Reconcile,
}

/// A frozen selection can become unavailable before any create request was sent.
/// Only retire a provably local automatic plan; sent/unknown and manual jobs must
/// retain their original identity and recovery rules. Cursors advance on server
/// completion only, so a fresh bounded scan cannot skip the abandoned selection.
pub(super) fn retire_stale_plan(
    value: &mut settings::AppSettings,
    expected: &settings::UploadJob,
    owner: &settings::UploadOwner,
) -> bool {
    if !config_runtime::backup_enabled(value) || !config_runtime::ready(value, owner) {
        return false;
    }
    let history_repair = whatsapp_history_repair::owns_job(value, owner, &expected.id);
    let Some(job) = value.upload_queue.iter_mut().find(|job| job.id == expected.id) else {
        return false;
    };
    let selection_changed = job.message == "部分待上传消息已变化，请重新读取。"
        || (history_repair && job.message == "部分所选会话已不可用，请重新选择。");
    if job.status != "failed"
        || !selection_changed
        || job.owner.as_ref() != Some(owner)
        || job.account_id != owner.account_id
        || job.space_id != owner.space_id
        || job.scope != expected.scope
        || (!history_repair
            && (job.continuation_manual != Some(false) || job.initial_chunks.is_empty()))
        || job.batch_id.is_some()
        || job.create_started != Some(false)
        || job.create_key.is_some()
        || job.package_digest.is_some()
    {
        return false;
    }
    job.status = "cancelled".into();
    job.message = "本机消息已变化，旧任务未发送；将重新读取后自动备份。".into();
    job.updated_at = Utc::now().to_rfc3339();
    if history_repair {
        return true;
    }
    let source = value.runtime.sources.get_mut(&owner.account_id).unwrap();
    source.scan_index = 0;
    source.scan_remaining = value.chat.allowed_usernames.get(&owner.account_id).map_or(0, Vec::len);
    source.retry_after = None;
    source.failures = 0;
    source.last_error = None;
    true
}

pub(super) fn retry_remote_action(status: &str) -> Result<RetryRemoteAction, String> {
    match status {
        "created" | "uploading" => Ok(RetryRemoteAction::ResumeArchive),
        "failed" => Ok(RetryRemoteAction::RetryParsing),
        "processing" | "completed" => Ok(RetryRemoteAction::Reconcile),
        "cancelled" => Err("服务端已取消该批次，请重新配置备份。".into()),
        _ => Err("无法确认服务端批次状态，请稍后重试。".into()),
    }
}

pub(super) async fn reconcile_current_jobs(app: &AppHandle) {
    let data = app_data(app);
    let Ok(s) = settings::load(&data) else {
        return;
    };
    let mut accounts: Vec<_> = s
        .upload_queue
        .iter()
        .filter(|j| j.owner.is_some() && j.batch_id.is_some() && upload_job_needs_reconciliation(j))
        .map(|j| j.account_id.clone())
        .collect();
    accounts.sort();
    accounts.dedup();
    if accounts.is_empty() {
        runtime_commands::publish_task_runtime(app, &data, &s);
        return;
    }
    // Rotate a bounded account window so additional sources cannot starve.
    static ROUND: AtomicUsize = AtomicUsize::new(0);
    let count = accounts.len();
    let start = ROUND.fetch_add(2, Ordering::Relaxed) % count.max(1);
    for account in accounts.iter().cycle().skip(start).take(count.min(2)) {
        let Ok(owner) = config_runtime::local_owner(&data, &s, &account) else {
            continue;
        };
        let Ok(token) = devify_access_token_async(&data, &owner.base_url).await else {
            continue;
        };
        let jobs: Vec<_> = s
            .upload_queue
            .iter()
            .filter(|j| {
                j.owner.as_ref() == Some(&owner)
                    && j.batch_id.is_some()
                    && upload_job_needs_reconciliation(j)
            })
            .cloned()
            .collect();
        let deadline = tokio::time::Instant::now() + RECONCILE_TOTAL_BUDGET;
        for job in jobs.iter().filter(|job| linked_upload::needs_scope_reconciliation(&s, &owner, job)).take(2) {
            let _ = tokio::time::timeout_at(deadline, linked_upload::cancel_removed_scope(&data, &owner, &token, job)).await;
        }
        static LAST: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
        reconcile_owned_round(
            &data,
            &owner,
            &token,
            &jobs,
            &LAST,
            deadline,
        )
        .await;
    }
    // Remote reconciliation may have changed durable jobs during the awaits.
    emit_task_runtime(app);
}

/// End the current wait and run the same authenticated check again.
/// This does not clear a confirmed pause or mark the backup successful.
#[tauri::command]
pub(super) async fn wechat_backup_retry(app: AppHandle, account_id: String) -> Result<(), String> {
    let data = app_data(&app);
    settings::update(&data, |value| {
        if whatsapp::is_account(&account_id) {
            return Err("这个操作只适用于微信备份。".into());
        }
        let owner = config_runtime::local_owner(&data, value, &account_id)?;
        if !config_runtime::database_check_allowed(value, &owner) {
            return Err("当前来源无法检查，请先确认备份配置。".into());
        }
        let source = value
            .runtime
            .sources
            .get_mut(&account_id)
            .ok_or("来源已移除。")?;
        if source.wechat_key_failure.is_none() {
            if !config_runtime::backup_enabled(value) || value.backup.mode == "manual" {
                return Err("请先启用自动备份，再核对微信记录。".into());
            }
            wechat_repair::request(value, &owner);
        } else {
            request_user_retry(source)?;
        }
        note_recovery_request(&account_id);
        Ok(())
    })?;
    TASK_WAKE.notify_one();
    Ok(())
}

#[tauri::command]
pub(super) async fn task_runtime_retry(app: AppHandle, job_id: String) -> Result<(), String> {
    let state = app.state::<UploadState>();
    let _retry = begin_retry(&state, &job_id)?;
    let data = app_data(&app);
    let s = settings::load(&data)?;
    if s.runtime.paused {
        return Err("请先在任务中继续备份。".into());
    }
    let job = s
        .upload_queue
        .iter()
        .find(|j| j.id == job_id)
        .ok_or("找不到任务。")?;
    if job.status != "failed" {
        return Err("任务状态已变化，请查看最新状态。".into());
    }
    let owner = config_runtime::local_owner(&data, &s, &job.account_id)?;
    if job.owner.as_ref() != Some(&owner) {
        return Err("任务属于其他登录账号。".into());
    }
    let token = devify_access_token_async(&data, &owner.base_url).await?;
    let mut next_status = "queued";
    if let Some(id) = job.batch_id {
        let remote = fixed_identity_get(
            &data,
            &owner.base_url,
            &token,
            &format!("/api/v1/chat/uploads/{id}"),
        )
        .await?;
        validate_remote_owner(&owner, id, &remote, job.create_key.as_deref())?;
        match retry_remote_action(remote["status"].as_str().unwrap_or_default())? {
            RetryRemoteAction::Reconcile => next_status = "processing",
            action => {
                let current = settings::load(&data)?;
                let scope = job.scope.as_ref().ok_or("任务缺少原始范围。")?;
                validate_live_owned_job(&data, &job_id, &owner, &token, scope)?;
                if !current.sync.enabled || !config_runtime::ready(&current, &owner) {
                    return Err("请先开启自动备份并完成设置同步。".into());
                }
                if action == RetryRemoteAction::ResumeArchive {
                    if !upload_archive::exists(&data, job.package_digest.as_deref()) {
                        return Err("找不到原始上传包，请保留任务并重新检查备份。".into());
                    }
                } else {
                    // Freeze the service and credentials checked above. A login/service
                    // switch must never redirect this old batch's retry to a new account.
                    let response = http_client::strict()
                        .post(format!("{}/api/v1/chat/uploads/{id}/retry", owner.base_url))
                        .bearer_auth(&token)
                        .send(&data).await.map_err(|e| devify_network_message("重试失败", &e))?;
                    if !response.status().is_success() {
                        return Err(devify_status_message("重试失败", response.status()));
                    }
                    next_status = "processing";
                }
            }
        }
    }
    settings::update(&data, |s| {
        validate_owner_state(s, &owner, &token)?;
        if desktop_credentials::load(&data, &owner.base_url)?.access != token {
            return Err("登录状态已改变。".into());
        }
        if retire_stale_plan(s, job, &owner) {
            return Ok(());
        }
        let live = s
            .upload_queue
            .iter_mut()
            .find(|j| j.id == job_id)
            .ok_or("任务已移除。")?;
        if live.owner.as_ref() != Some(&owner) || live.status != "failed" {
            return Err("任务状态已变化。".into());
        }
        let collision = legacy_create_key_collision(live);
        live.status = if live.batch_id.is_none() && live.create_started == Some(true) {
            "failed"
        } else {
            next_status
        }
        .into();
        live.message = if collision { "正在核对旧备份标识冲突（409），请稍候。" } else { "已安排重试，等待后台继续。" }.into();
        live.legacy_failure_confirmed = false;
        if let Some(source) = s
            .runtime
            .sources
            .get_mut(&owner.account_id)
            .filter(|source| source.wechat_key_failure.is_none())
        {
            source.retry_after = None;
            source.failures = 0;
            source.last_error = None;
        }
        Ok(())
    })?;
    TASK_WAKE.notify_one();
    emit_task_runtime(&app);
    Ok(())
}

async fn recover_due_wechat_accounts(
    app: &AppHandle,
    skips: &mut Skips,
    value: &settings::AppSettings,
) {
    let data = app_data(app);
    let accounts: Vec<_> = value
        .runtime
        .sources
        .iter()
        .filter(|(account, source)| {
            !whatsapp::is_account(account)
                && source.wechat_key_failure.is_some()
                && config_runtime::local_owner(&data, value, account)
                    .is_ok_and(|owner| config_runtime::database_check_allowed(value, &owner))
        })
        .map(|(account, _)| account.clone())
        .collect();
    if accounts.is_empty() {
        return;
    }
    let key_path = keys::store_path(&data);
    let Ok((scan, (store, status))) = tauri::async_runtime::spawn_blocking(move || {
        (discover::scan(), keys::load_with_status(&key_path))
    })
    .await else {
        return;
    };
    let authorization = saved_key_path();
    for account in accounts {
        let request = recovery_request_token(&account);
        let Ok(value) = settings::load(&data) else {
            return;
        };
        let Some(source) = value.runtime.sources.get(&account) else {
            continue;
        };
        let Some(failure) = source.wechat_key_failure.as_ref() else {
            continue;
        };
        let Ok(owner) = config_runtime::local_owner(&data, &value, &account) else {
            continue;
        };
        if !config_runtime::database_check_allowed(&value, &owner) {
            continue;
        }
        let local = scan.accounts.iter().find(|local| local.id == account);
        let mut input =
            recovery_input(&account, local, &failure.database, &store, status, &authorization);
        let due = recovery_due_for_input(&account, source, &input, Utc::now(), Instant::now());
        if !due || !recovery_request_is(&account, request) {
            continue;
        }
        let Some(_lease) = RecoveryLease::begin(&account) else {
            continue;
        };
        emit_task_runtime(app);
        let mut check = Check::new(if source.recovery_requested {
            Trigger::Refresh
        } else {
            Trigger::Background
        });
        check.state_before = Some(Retry::from(source));
        check.capture_discovery(&scan, &account);
        skips.executing(&account);
        let expected = (!failure.database.is_empty()).then_some(failure.database.as_str());
        let issue = if let Some(local) = local {
            let (app, read_data, mut local) = (app.clone(), data.clone(), local.clone());
            let database = failure.database.clone();
            let authorization = authorization.clone();
            let include_attachments = value.backup.attachments != "text";
            match tauri::async_runtime::spawn_blocking(move || {
                let (store, status) = keys::load_with_status(&keys::store_path(&read_data));
                let input = recovery_input(&local.id, Some(&local), &database, &store, status, &authorization);
                if !include_attachments {
                    local
                        .dbs
                        .retain(|db| db.rel != wechat::resource_recovery::DATABASE);
                }
                (read_new_wechat_data(&app, &read_data, &local, &store, status, true, true), input, status)
            })
            .await {
                Ok((outcomes, read_input, status)) => {
                    input = read_input;
                    check.key_store = Some(status);
                    match outcomes.and_then(|outcomes| {
                        resume_wechat_backup(&data, &owner, &outcomes, Some(&mut check), request)
                    }) {
                        Ok(WechatBackupRecovery::Blocked(issue)) => Some(issue),
                        Ok(_) => None,
                        Err(_) => Some(WechatBackupReadError::new(expected, RecoveryKind::Read)),
                    }
                }
                Err(_) => Some(WechatBackupReadError::new(expected, RecoveryKind::Read)),
            }
        } else {
            Some(WechatBackupReadError::new(expected, RecoveryKind::TemporaryFile))
        };
        check.input_changed = failure.checked_input.as_ref().map(|checked| checked != &input);
        if let Some(issue) = issue {
            let input = (issue.database.as_deref().unwrap_or_default() == failure.database).then_some(input);
            let result = Err(SourceTickError::WechatCheck { issue, input, request });
            let _ = record_source_result(
                &data,
                &owner,
                value.user_settings_revision,
                source.key_recovery_pending,
                &result,
                Some(check),
            );
        } else {
            check.record_tick(&data);
        }
    }
}

/// One coordinator, one preparation/upload at a time. Sources and chats rotate;
/// each batch contains at most 200 messages from eight conversations.
pub(super) async fn backup_tick(
    app: &AppHandle,
    wake_pending: &mut Vec<(settings::UploadOwner, backup_wake::WakeScan)>,
    skips: &mut Skips,
    activity: &mut HashMap<String, activity::Activity>,
) -> std::time::Duration {
    let data = app_data(app);
    let Ok(mut value) = settings::load_shared(&data) else {
        return std::time::Duration::from_secs(30);
    };
    // Reuse this tick's snapshot for synchronous eligibility checks. Recovery and
    // actual runs can change settings, so refresh after each of those awaits.
    if value
        .runtime
        .sources
        .values()
        .any(|s| s.wechat_key_failure.is_some())
    {
        recover_due_wechat_accounts(app, skips, &value).await;
        let Ok(updated) = settings::load_shared(&data) else {
            return std::time::Duration::from_secs(30);
        };
        value = updated;
    }
    let woke = backup_wake::take();
    skips.retain_sources(&value.runtime.sources);
    let enabled = config_runtime::backup_enabled(&value);
    if !enabled || value.backup.mode == "manual" {
        #[cfg(target_os = "macos")]
        crate::desktop_lifecycle::set_network_wait(app, false);
        wake_pending.clear();
        activity.clear();
        let reason = if enabled {
            Skip::ManualMode
        } else {
            Skip::Disabled
        };
        for account in value.runtime.sources.keys() {
            skips.record(&data, account, reason, None);
        }
        runtime_commands::publish_task_runtime(app, &data, &value);
        return scheduler_delay(&value.runtime.sources, Utc::now());
    }
    let accounts: Vec<_> = value.runtime.sources.keys().cloned().collect();
    activity.retain(|account, _| value.runtime.sources.contains_key(account));
    if woke {
        let previous = std::mem::take(wake_pending);
        *wake_pending = accounts
            .iter()
            .filter_map(|account| config_runtime::local_owner(&data, &value, account).ok())
            .map(|owner| {
                let mut scan = previous
                    .iter()
                    .find_map(|(pending, scan)| (*pending == owner).then_some(*scan))
                    .unwrap_or_else(backup_wake::WakeScan::pending);
                scan.rearm();
                (owner, scan)
            })
            .collect();
    }
    wake_pending.retain(|(_, scan)| scan.keep(Instant::now()));
    // Only shorten the next pass after a successful page. Re-enter via the
    // normal coordinator so live sync, pause, network and ownership gates win.
    let mut audit_delay = std::time::Duration::from_secs(30);
    let mut wifi_allowed = None;
    #[cfg(target_os = "macos")]
    let mut network_wait = false;
    for account in accounts {
        if app_exiting() {
            break;
        }
        let Ok(owner) = config_runtime::local_owner(&data, &value, &account) else {
            skips.record(&data, &account, Skip::SourceNotReady, None);
            continue;
        };
        if !config_runtime::ready(&value, &owner) {
            skips.record(&data, &account, Skip::SourceNotReady, None);
            continue;
        }
        let source = &value.runtime.sources[&account];
        let priority = activity.entry(account.clone()).or_default();
        priority.bind(&owner, value.user_settings_revision, source.confirmed_revision);
        if value.chat.allowed_usernames.get(&account).is_none_or(Vec::is_empty) {
            skips.record(&data, &account, Skip::SourceNotReady, Some(source));
            continue;
        }
        if source.upload_retry_until > Utc::now().timestamp()
            || source
                .retry_after
                .as_deref()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .is_some_and(|t| t > Utc::now())
        {
            skips.record(&data, &account, Skip::Backoff, Some(source));
            continue;
        }
        let wake_scan = wake_pending
            .iter_mut()
            .find_map(|(pending, scan)| (*pending == owner).then_some(scan));
        let wake_due = wake_scan
            .as_ref()
            .is_some_and(|scan| scan.is_due(Instant::now()));
        let now = Local::now();
        let extra_work = backup::automatic_allowed_now(&value.backup, now) && priority.pending();
        // A not-due account doesn't need networksetup/ifconfig probes.
        let skip = if !value.sync.enabled {
            Some(Skip::Disabled)
        } else if value.backup.mode == "manual" {
            Some(Skip::ManualMode)
        } else if let Some(reason) = source_skip(&value, &owner, now, wake_due)
            .filter(|reason| !matches!(reason, Skip::NotDue) || !extra_work)
        {
            Some(reason)
        } else if value.backup.wifi_only
            && !*wifi_allowed.get_or_insert_with(|| network::allow_upload(true))
        {
            #[cfg(target_os = "macos")]
            {
                network_wait = true;
            }
            Some(Skip::Network)
        } else if entitlements::require(&data, &value.devify.base_url, capabilities::INGEST_AUTO)
            .is_err()
        {
            Some(Skip::Capability)
        } else {
            None
        };
        if let Some(reason) = skip {
            skips.record(&data, &account, reason, Some(source));
            continue;
        }
        skips.executing(&account);
        let mut check = Check::new(Trigger::Background);
        check.state_before = Some(Retry::from(source));
        let result = run_source_tick(app, &owner, wake_scan, &mut check, &mut audit_delay, priority).await;
        if whatsapp::is_account(&account) {
            use diagnostics::flow::{self, Outcome};
            let (outcome, reason) = match (&result, check.upload_outcome, check.stage.as_ref()) {
                (Err(_), _, _) => (Outcome::Failure, "backup_attempt_failed"),
                (_, Some(UploadOutcome::Submitted), _) => (Outcome::Waiting, "server_processing"),
                (_, _, Some(Stage::NoMessages)) => (Outcome::Empty, "no_new_messages"),
                (_, Some(UploadOutcome::Skipped), _) => (Outcome::Skipped, "work_deferred"),
                _ => (Outcome::Success, "check_completed"),
            };
            flow::probe(&data, "whatsapp_backup_schedule", "background", outcome, reason);
        }
        let already_clear = source.recovery_review == RECOVERY_REVIEW
            && source.failures == 0 && source.retry_after.is_none() && source.last_error.is_none();
        if result.is_ok() && already_clear {
            if !whatsapp::is_account(&account) {
                check.state_write = Some(StateWrite::Unchanged);
                check.record_tick(&data);
            }
        } else {
            let _ = record_source_result(
                &data, &owner, value.user_settings_revision, source.key_recovery_pending,
                &result, (!whatsapp::is_account(&account)).then_some(check),
            );
        }
        let Ok(updated) = settings::load_shared(&data) else {
            return std::time::Duration::from_secs(30);
        };
        value = updated;
    }
    #[cfg(target_os = "macos")]
    crate::desktop_lifecycle::set_network_wait(app, network_wait);
    runtime_commands::publish_task_runtime(app, &data, &value);
    scheduler_delay(&value.runtime.sources, Utc::now()).min(audit_delay)
}

/// Check the local schedule before network identity verification or the activity
/// guard. A server-processing batch is reconciled separately without a busy ring.
fn source_skip(
    s: &settings::AppSettings,
    owner: &settings::UploadOwner,
    now: chrono::DateTime<Local>,
    wake_pending: bool,
) -> Option<Skip> {
    let Some(source) = s.runtime.sources.get(&owner.account_id) else {
        return Some(Skip::SourceNotReady);
    };
    if !whatsapp::is_account(&owner.account_id) {
        if source.wechat_key_failure.is_some() {
            return Some(Skip::Backoff);
        }
        if source.recovery_hold && !backup::automatic_allowed_now(&s.backup, now) {
            return Some(Skip::NotDue);
        }
    }
    let jobs: Vec<_> = s
        .upload_queue
        .iter()
        .filter(|j| j.owner.as_ref() == Some(owner))
        .collect();
    // A scope change has to reach the cancellation path even if the
    // previously authorized upload was locally marked as processing.
    if jobs.iter().any(|j| linked_upload::needs_scope_reconciliation(s, owner, j)) {
        return None;
    }
    if jobs.iter().any(|j| {
        j.batch_id.is_some()
            && (j.status == "processing" && !j.message.starts_with("上传中断")
                || j.status == "failed"
                    && j.legacy_failure_confirmed
                    && upload_job_has_pending_sync(j))
    }) {
        return Some(Skip::PreviousBatch);
    }
    if jobs.iter().any(|j| {
        !j.legacy_failure_confirmed
            && matches!(
                j.status.as_str(),
                "queued" | "running" | "uploading" | "failed"
            )
    }) {
        return None;
    }
    let continuing = s
        .sync
        .initial_progress
        .get(&owner.account_id)
        .is_some_and(|chunks| s.chat.allowed_usernames.get(&owner.account_id)
            .is_some_and(|names| names.iter().any(|name| chunks.contains_key(name))));
    (source.scan_remaining == 0
        && !continuing
        && !source_scan_due(s, source, now, wake_pending)
        && !whatsapp_history_repair::can_continue(s, owner, now)
        && !wechat_repair::due(s, owner, now))
    .then_some(Skip::NotDue)
}

#[cfg(test)]
pub(super) fn source_needs_execution(
    s: &settings::AppSettings,
    owner: &settings::UploadOwner,
    now: chrono::DateTime<Local>,
    wake_pending: bool,
) -> bool {
    source_skip(s, owner, now, wake_pending).is_none()
}

fn source_scan_due(
    value: &settings::AppSettings,
    source: &config_runtime::Source,
    now: chrono::DateTime<Local>,
    wake_pending: bool,
) -> bool {
    if wake_pending || source.key_recovery_pending {
        return backup::automatic_allowed_now(&value.backup, now);
    }
    let last_run = source
        .last_run_at
        .as_deref()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|date| date.with_timezone(&Local));
    backup::due(
        &value.backup,
        value.chat.sync_interval_seconds,
        last_run,
        now,
    )
}

pub(super) enum SourceTickError {
    Backup(String),
    WakeFollowUp(String),
    WechatCheck {
        issue: WechatBackupReadError,
        input: Option<String>,
        request: u64,
    },
    RecoveryBusy,
}

impl From<String> for SourceTickError {
    fn from(error: String) -> Self {
        Self::Backup(error)
    }
}

impl From<&str> for SourceTickError {
    fn from(error: &str) -> Self {
        Self::Backup(error.into())
    }
}

/// A task may finish after logout, reconfiguration, or a space switch. It may
/// update only the unchanged source that started it, never a replacement profile.
pub(super) fn record_source_result(
    data: &Path,
    owner: &settings::UploadOwner,
    revision: u64,
    key_recovery_pending: bool,
    result: &Result<(), SourceTickError>,
    mut check: Option<Check>,
) -> Result<(), String> {
    let stored = settings::update(data, |s| {
        let allowed = match result {
            Err(SourceTickError::WechatCheck { request, .. }) => {
                config_runtime::database_check_allowed(s, owner)
                    && recovery_request_is(&owner.account_id, *request)
            }
            _ => config_runtime::ready(s, owner),
        };
        if s.user_settings_revision != revision
            || !allowed
            || config_runtime::local_owner(data, s, &owner.account_id)
                .is_ok_and(|live| config_runtime::same_principal(&live, owner))
                == false
        {
            return Ok(());
        }
        let source = s
            .runtime
            .sources
            .get_mut(&owner.account_id)
            .ok_or("来源已移除。")?;
        // A scan started before recovery must not restore the previous backoff.
        if source.key_recovery_pending && !key_recovery_pending {
            return Ok(());
        }
        if let Some(check) = &mut check {
            check
                .state_before
                .get_or_insert_with(|| Retry::from(&*source));
        }
        match result {
            Err(SourceTickError::RecoveryBusy) => {}
            Err(SourceTickError::WechatCheck { issue, input, .. }) => {
                save_check_failure(source, issue, input.clone(), Utc::now());
            }
            Err(SourceTickError::Backup(error)) => {
                source.failures = source.failures.saturating_add(1);
                let delay = if error == WECHAT_ACCOUNT_UNAVAILABLE {
                    30
                } else {
                    let jitter = i64::from(Utc::now().timestamp_subsec_millis() % 11);
                    (30_i64.saturating_mul(1_i64 << source.failures.min(6)) + jitter).min(1800)
                };
                let local = Utc::now() + chrono::Duration::seconds(delay);
                let deadline =
                    chrono::DateTime::<Utc>::from_timestamp(source.upload_retry_until, 0)
                        .map_or(local, |server| server.max(local));
                source.retry_after = Some(deadline.to_rfc3339());
                source.last_error = Some(error.clone());
            }
            Err(SourceTickError::WakeFollowUp(error)) => {
                // The next scheduler tick can recheck; this failure must not delay the regular run.
                source.last_error = Some(error.clone());
            }
            Ok(()) => {
                source.recovery_review = RECOVERY_REVIEW;
                source.failures = 0;
                source.retry_after = None;
                source.last_error = None;
            }
        }
        if let Some(check) = &mut check {
            check.state_after = Some(Retry::from(&*source));
        }
        Ok(())
    });
    if let Some(mut check) = check {
        check.failed |= result.is_err() || stored.is_err();
        check.state_write = Some(if stored.is_err() {
            check.state_after = None;
            StateWrite::Failed
        } else if check.state_after.is_some() {
            StateWrite::Saved
        } else {
            StateWrite::Unchanged
        });
        check.record_tick(data);
    }
    stored.map(|_| ())
}

/// Finish the first selected-account pass before prioritising its partial
/// chunks. Once every selected chat has had a turn, do not keep scanning the
/// already-complete chats between each bounded continuation page.
pub(super) fn unfinished_scan_names(value: &settings::AppSettings, owner: &settings::UploadOwner, names: &[String]) -> Vec<String> {
    if value.runtime.sources.get(&owner.account_id).is_none_or(|s| s.scan_remaining != 0) {
        return Vec::new();
    }
    let Some(progress) = value.sync.initial_progress.get(&owner.account_id) else { return Vec::new(); };
    names.iter().filter(|name| progress.get(*name).is_some_and(|chunk| {
        chunk.space_id == owner.space_id && settings::same_service_url(&chunk.base_url, &owner.base_url)
    })).cloned().collect()
}

async fn run_source_tick(
    app: &AppHandle,
    expected: &settings::UploadOwner,
    wake_scan: Option<&mut backup_wake::WakeScan>,
    check: &mut Check,
    audit_delay: &mut std::time::Duration,
    activity: &mut activity::Activity,
) -> Result<(), SourceTickError> {
    let preflight = PhaseTimer::start();
    let data = app_data(app);
    let account = &expected.account_id;
    if whatsapp::is_account(account) && whatsapp::account().is_none_or(|a| a.id != *account) {
        return Err("WhatsApp 登录账号已变化，请重新配置连接。".into());
    }
    let (owner, token) = verified_upload_identity(&data, account, &expected.space_id).await?;
    if !config_runtime::same_principal(&owner, expected) {
        return Err("来源的登录账号已改变。".into());
    }
    let state = app.state::<UploadState>();
    let _guard = begin_account_upload(&state, account)?;
    emit_task_runtime(app);
    let mut value = settings::load_shared(&data)?;
    if !config_runtime::ready(&value, &owner) {
        check.skipped = Some(Skip::SourceNotReady);
        return Ok(());
    }
    if value.sync.owners.get(account) != Some(&owner) {
        if let Some(updated) = settings::update_if(&data, |s| {
            validate_owner_state(s, &owner, &token)?;
            if s.sync.owners.get(account) == Some(&owner) {
                return Ok(false);
            }
            s.sync.activate_owner(&owner);
            Ok(true)
        })? {
            value = std::sync::Arc::new(updated);
        }
    }
    let pending: Vec<_> = value
        .upload_queue
        .iter()
        .filter(|j| {
            j.owner.as_ref() == Some(&owner)
                && upload_job_needs_reconciliation(j)
                && j.batch_id.is_some()
        })
        .cloned()
        .take(2)
        .collect();
    if !pending.is_empty() {
        check.stage = Some(Stage::PreviousBatch);
    }
    for job in pending {
        let scope_removed = linked_upload::cancel_removed_scope(&data, &owner, &token, &job).await?;
        let mut submitted = false;
        if !scope_removed
            && (upload_archive::exists(&data, job.package_digest.as_deref())
                || (job.create_started == Some(true)
                    && job.package_digest.is_some()
                    && job.create_key.is_some()
                    && job.status != "failed"))
            && job.status != "completed"
            && (job.status != "processing" || job.message.starts_with("上传中断"))
        {
            submitted = matches!(
                run_automatic_job(app, &owner, &token, &job).await?,
                UploadOutcome::Submitted
            );
        }
        let fresh = settings::load_shared(&data)?
            .upload_queue
            .iter()
            .find(|j| j.id == job.id)
            .cloned()
            .ok_or("找不到任务。")?;
        if upload_job_needs_reconciliation(&fresh) {
            // Upload and status polling are separate operations. Allocate the
            // status budget after a slow transfer, not before it.
            let deadline = tokio::time::Instant::now() + RECONCILE_TOTAL_BUDGET;
            let result = reconcile_owned_job_until(&data, &owner, &token, &fresh, deadline).await;
            if !submitted {
                result?;
            }
            // A confirmed submission remains processing on an inconclusive read.
            // The independent status monitor keeps checking without resubmitting.
        }
    }
    value = settings::load_shared(&data)?;
    let source = value.runtime.sources.get(account).ok_or("找不到来源配置。")?;
    activity.bind(&owner, value.user_settings_revision, source.confirmed_revision);
    let names = activity.names(&value, &owner);
    if names.is_empty() {
        check.skipped = Some(Skip::SourceNotReady);
        return Ok(());
    }
    if value.upload_queue.iter().any(|j| {
        j.owner.as_ref() == Some(&owner)
            && j.can_recover_create()
            && (!upload_archive::exists(&data, j.package_digest.as_deref())
                || legacy_create_key_collision(j))
    }) {
        reconcile_unlinked_creates(&data, &owner, &token, &names).await;
    }
    value = settings::load_shared(&data)?;
    if value.upload_queue.iter().any(|j| {
        j.owner.as_ref() == Some(&owner)
            && j.batch_id.is_some()
            && j.status == "failed"
            && upload_job_has_pending_sync(j)
    }) {
        return Err("有一批记录未处理成功，请在「任务」查看原因并重试。".into());
    }
    if value.upload_queue.iter().any(|j| {
        j.owner.as_ref() == Some(&owner)
            && j.batch_id.is_some()
            && upload_job_needs_reconciliation(j)
    }) {
        check.skipped = Some(Skip::PreviousBatch);
        return Ok(());
    }
    if let Some(job) = value
        .upload_queue
        .iter()
        .find(|j| {
            j.owner.as_ref() == Some(&owner)
                && j.batch_id.is_none()
                && !j.legacy_failure_confirmed
                && (j.create_started != Some(true) || wechat_repair::allowed(&value, &owner, j))
                && matches!(
                    j.status.as_str(),
                    "queued" | "running" | "failed" | "uploading"
                )
        })
        .cloned()
    {
        check.stage = Some(Stage::PreviousBatch);
        if job.create_started == Some(true)
            && !upload_archive::exists(&data, job.package_digest.as_deref())
        {
            return Ok(());
        }
        let scope = job.scope.as_ref().ok_or("任务缺少范围，请重新配置。")?;
        if validate_upload_scope(&value, account, &owner.space_id, &scope.usernames).is_err() {
            settings::update(&data, |s| {
                if let Some(j) = s.upload_queue.iter_mut().find(|j| j.id == job.id) {
                    j.status = "cancelled".into();
                    j.message = "备份范围已更改，未发送的任务已取消。".into();
                }
                Ok(())
            })?;
            return Ok(());
        }
        return run_automatic_job(app, &owner, &token, &job)
            .await
            .map(|_| ())
            .map_err(Into::into);
    }
    let source = value
        .runtime
        .sources
        .get(account)
        .ok_or("找不到来源配置。")?;
    let has_chunks = value.sync.initial_progress.get(account)
        .is_some_and(|chunks| names.iter().any(|name| chunks.contains_key(name)));
    let now = Instant::now();
    let mut next_wake_scan = wake_scan.as_deref().copied();
    let wake_due = next_wake_scan.is_some_and(|scan| scan.is_due(now));
    let local_now = Local::now();
    let regular_due = source_scan_due(&value, source, local_now, false);
    let wake_allowed = wake_due && backup::automatic_allowed_now(&value.backup, local_now);
    let full_due = (regular_due || wake_allowed) && activity::full_scan_due(source, local_now.timestamp());
    let run_allowed = backup::automatic_allowed_now(&value.backup, local_now);
    if !run_allowed || (source.scan_remaining == 0 && !has_chunks && !regular_due && !wake_allowed
        && !full_due && !activity.pending()) {
        if whatsapp_history_repair::can_continue(&value, &owner, local_now) {
            whatsapp_history_repair::tick(&data, &owner, &token, upload_epoch()).await;
        } else if wechat_repair::due(&value, &owner, local_now) {
            let delay = wechat_repair::tick(&data, &owner, &token, upload_epoch()).await;
            *audit_delay = (*audit_delay).min(delay);
        } else {
            check.skipped = Some(Skip::NotDue);
        }
        return Ok(());
    }
    if whatsapp_history_repair::needs_initialization(&value, &owner) {
        value = std::sync::Arc::new(settings::update(&data, |live| {
            validate_owner_state(live, &owner, &token)?;
            if account_backup_changed(&value, live, account) {
                return Err("备份配置已改变。".into());
            }
            whatsapp_history_repair::initialize(live, &owner, &names);
            Ok(())
        })?);
    }
    let source = &value.runtime.sources[account];
    let unfinished = unfinished_scan_names(&value, &owner, &names);
    let finishing = !unfinished.is_empty();
    let scan_names = if finishing { &unfinished[..] } else { &names[..] };
    let epoch = upload_epoch();
    let scan_index = source.scan_index;
    let scan_remaining = source.scan_remaining;
    let recovering = source.recovery_hold || source.key_recovery_pending;
    let starts_scan = scan_remaining == 0 && !finishing;
    let start_wake = wake_allowed && next_wake_scan.is_some_and(|s| !s.is_scanning());
    if start_wake || (starts_scan && regular_due && next_wake_scan.is_some_and(|s| !s.is_scanning())) {
        if let Some(scan) = &mut next_wake_scan {
            scan.start(now, regular_due);
        }
    }
    let updates_regular_schedule =
        next_wake_scan.is_none_or(|scan| scan.updates_regular_schedule());
    let scan_error = |error| {
        if !finishing && !regular_due && !updates_regular_schedule {
            SourceTickError::WakeFollowUp(error)
        } else {
            SourceTickError::Backup(error)
        }
    };
    check.stage = None;
    let mut index_read = None;
    let mut inventory = None;
    let whatsapp_source = whatsapp::is_account(account);
    if !whatsapp_source {
        check.phase_costs.insert("preflight", preflight.finish());
    }
    let probe = activity.probe_due(now) || start_wake;
    let mut stamp = if probe && whatsapp_source { whatsapp::backup_stamp().ok() } else { None };
    // Use the same coalesced, guarded snapshot refresh as the existing scheduler
    // and foreground reader. Do not decrypt again between fast batch turns.
    if probe && !whatsapp_source {
        let _lease = RecoveryLease::begin(account).ok_or(SourceTickError::RecoveryBusy)?;
        let request = recovery_request_token(account);
        let checked = |issue| SourceTickError::WechatCheck { issue, input: None, request };
        let discovery = PhaseTimer::start();
        let scan = discover::scan();
        check.capture_discovery(&scan, account);
        let mut local = scan
            .accounts
            .into_iter()
            .find(|a| a.id == *account)
            .ok_or_else(|| checked(WechatBackupReadError::new(None, RecoveryKind::TemporaryFile)))?;
        let mut shards: Vec<_> = local.dbs.iter()
            .filter(|db| discover::is_message_shard(&db.rel))
            .map(|db| (&db.rel, &db.salt))
            .collect();
        shards.sort_unstable();
        let pages = local
            .dbs
            .iter()
            .filter(|db| discover::is_message_shard(&db.rel))
            .map(|db| db.size.div_ceil(4096))
            .sum();
        if starts_scan {
            inventory = Some((upload_fingerprint(&serde_json::json!(shards)), pages));
        }
        let include_attachments = value.backup.attachments != "text";
        if !include_attachments {
            local
                .dbs
                .retain(|db| db.rel != wechat::resource_recovery::DATABASE);
        }
        let (store, status) = keys::load_with_status(&keys::store_path(&data));
        check.key_store = Some(status);
        check.phase_costs.insert("discovery", discovery.finish());
        let refresh = PhaseTimer::start();
        let app = app.clone();
        let copy = data.clone();
        let outcomes = tauri::async_runtime::spawn_blocking(move || {
            read_new_wechat_data(&app, &copy, &local, &store, status, true, true)
        })
        .await
        .map_err(|error| scan_error(error.to_string()))?
        .map_err(scan_error)?;
        let expected_index = source
            .wechat_attachment_index
            .is_some_and(|index| index != config_runtime::WechatAttachmentIndexRead::NotFound)
            .then_some(wechat::resource_recovery::DATABASE);
        let index = verify_wechat_backup_read(
            account,
            expected_index.filter(|_| include_attachments),
            &outcomes,
            Some(check),
        )
        .map_err(checked)?;
        index_read = include_attachments.then_some(index);
        stamp = Some(decrypt::snapshot_revision(&outcomes));
        check.phase_costs.insert("local_refresh", refresh.finish());
    }
    if probe {
        if stamp.is_none() || stamp != activity.stamp {
            let wanted = names.clone();
            let read_data = data.clone();
            let read_account = account.clone();
            let heads = tauri::async_runtime::spawn_blocking(move || {
                if whatsapp_source {
                    whatsapp::backup_heads(&read_data, &wanted)
                } else {
                    query::backup_heads(&decrypt::cache_dir(&read_data, &read_account), &wanted)
                }
            }).await.map_err(|error| scan_error(error.to_string()))?;
            match heads {
                Ok(heads) => {
                    activity.restore_checks(&data, &owner);
                    activity.observe(&names, heads, value.sync.cursors.get(account), value.sync.initial_progress.get(account), value.chat.initial_ranges.get(account), stamp.as_deref());
                }
                Err(_) => stamp = None, // An unsupported/missing summary must not suppress the legacy deep pass.
            }
        }
        activity.checked(now, stamp);
    }
    let scan_all = scan_remaining > 0 || full_due || (activity.stamp.is_none() && (regular_due || wake_allowed));
    let mut live = activity.live_batch(scan_all || finishing);
    let use_live = !live.is_empty();
    let start = scan_index % scan_names.len();
    let remaining = if finishing || (scan_all && scan_remaining == 0) {
        scan_names.len()
    } else {
        scan_remaining.min(scan_names.len())
    };
    // On a cold start, unclassified chats share the same queue as genuine
    // changes, but only the priority lane should keep the full batch budget.
    let priority = use_live && activity.has_priority_work();
    let history_busy = !priority && activity::history_busy();
    let (chat_budget, message_budget) = activity::batch_budget(priority, history_busy);
    live.truncate(chat_budget);
    let scan_count = remaining.min(chat_budget);
    let scan_complete = !use_live && !finishing && remaining == scan_count;
    let selected: Vec<_> = if use_live { live } else { (0..scan_count)
        .map(|i| scan_names[(start + i) % scan_names.len()].clone())
        .collect() };
    let source = &value.runtime.sources[account];
    check.stage = Some(Stage::Planning);
    check.checkpoint_present = Some(
        has_chunks
            || value
                .sync
                .cursors
                .get(account)
                .is_some_and(|cursors| selected.iter().any(|name| cursors.contains_key(name))),
    );
    let planning = PhaseTimer::start();
    let mut job = if selected.is_empty() { None } else {
        let snapshot = value.clone();
        let owner_copy = owner.clone();
        let copy = data.clone();
        let batch = selected.clone();
        tauri::async_runtime::spawn_blocking(move || {
            plan_automatic_batch_with_budget(&copy, &snapshot, &owner_copy, &batch, message_budget)
        }).await.map_err(|error| scan_error(error.to_string()))?
            .map_err(|error| match error {
                BatchPlanError::CacheRead(error) => {
                    check.stage = Some(Stage::CacheRead);
                    scan_error(error)
                }
                BatchPlanError::Plan(error) => scan_error(error),
            })?
    };
    if !whatsapp_source {
        check.phase_costs.insert("planning", planning.finish());
    }
    if upload_aborted(epoch) {
        check.stage = Some(Stage::Cancelled);
        return Ok(());
    }
    if let Some(j) = job.as_mut() {
        j.status = "queued".into();
        j.message = "等待后台备份".into();
    }
    check.stage = Some(Stage::CommitPlan);
    let commit = PhaseTimer::start();
    let persisted = settings::update(&data, |s| {
        if !config_runtime::ready(s, &owner)
            || desktop_credentials::load(&data, &owner.base_url)?.access != token
        {
            return Err("配置或登录状态已改变。".into());
        }
        // Do not commit a plan prepared against changed ranges or checkpoints.
        let live_revision = s.runtime.sources.get(account).map(|source| source.confirmed_revision);
        if live_revision != Some(source.confirmed_revision) || account_backup_changed(&value, s, account)
            || selected.iter().any(|name| {
                s.sync.cursors.get(account).and_then(|entries| entries.get(name)) != value.sync.cursors.get(account).and_then(|entries| entries.get(name))
                    || s.sync.initial_progress.get(account).and_then(|entries| entries.get(name)) != value.sync.initial_progress.get(account).and_then(|entries| entries.get(name))
            })
        {
            return Err("备份范围或进度已改变，稍后重新读取。".into());
        }
        let source = s.runtime.sources.get_mut(account).ok_or("来源已移除。")?;
        let index_recovered = index_read
            == Some(config_runtime::WechatAttachmentIndexRead::Readable)
            && source
                .wechat_attachment_index
                .is_some_and(|old| old != config_runtime::WechatAttachmentIndexRead::Readable);
        let long_pause = source
            .last_run_at
            .as_deref()
            .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
            .is_some_and(|t| Utc::now().timestamp() - t.timestamp() >= 86400);
        if let Some(index) = index_read {
            source.wechat_attachment_index = Some(index);
        }
        if recovering && !whatsapp::is_account(account) && !source.full_backup_resumed
            && (source.recovery_hold || source.key_recovery_pending)
        {
            if let Some(job) = &job {
                source.recovery_hold = true;
                source.recovery_job_id = Some(job.id.clone());
            }
        }
        if !use_live {
            source.scan_index = (start + scan_count) % scan_names.len();
            source.scan_remaining = if finishing { 0 } else { remaining - scan_count };
            if scan_all && scan_complete {
                source.last_full_scan_at = Some(Utc::now().timestamp());
            }
        }
        // An empty first wake scan establishes the interval; later checks leave it alone.
        if scan_complete && updates_regular_schedule && (regular_due || wake_allowed || scan_all) {
            source.last_run_at = Some(Utc::now().to_rfc3339());
        }
        if scan_complete {
            source.key_recovery_pending = false;
        }
        source.retry_after = None;
        source.failures = 0;
        source.last_error = None;
        if let Some((signature, pages)) = inventory {
            let changed = wechat_repair::changed(s, &owner, signature, pages);
            wechat_repair::on_scan(
                s,
                &owner,
                recovering || changed || long_pause || index_recovered,
            );
        }
        if let Some(job) = job.clone() {
            s.upload_queue.push(job);
        }
        Ok(())
    })?;
    if !whatsapp::is_account(account) {
        check.phase_costs.insert("commit_plan", commit.finish());
    }
    // Failure to save a disposable hint repeats the probe after restart, but can
    // never undo the committed task or count a message as uploaded.
    let _ = activity.remember_empty(&data, &owner, &value, &selected, job.as_ref());
    activity.committed(use_live, &selected, job.as_ref(), value.sync.cursors.get(account));
    if activity.pending() || persisted.runtime.sources[account].scan_remaining > 0 || finishing {
        *audit_delay = (*audit_delay).min(Duration::from_secs(if history_busy { 15 } else { 3 }));
    }
    if let Some(job) = &job {
        check.queued_messages = job
            .scope
            .as_ref()
            .map(|scope| scope.message_selection.values().map(Vec::len).sum());
        if !whatsapp::is_account(account) {
            if let Some(source) = persisted.runtime.sources.get(account) {
                // Record the durable pause clear and queue before starting network I/O.
                check.record_enqueued(&data, source);
            }
        }
    } else {
        check.stage = Some(Stage::NoMessages);
    }
    let repair_due = scan_complete && wechat_repair::due(&persisted, &owner, local_now);
    drop(persisted);
    let scanned_after_wake = !finishing && next_wake_scan.is_some_and(|scan| scan.is_scanning());
    if let (Some(scan), Some(mut next)) = (wake_scan, next_wake_scan) {
        if !finishing {
            next.commit_chunk(Instant::now(), scan_complete, job.is_some());
        }
        *scan = next;
    }
    if let Some(job) = job {
        if scanned_after_wake {
            if let Some(scope) = &job.scope {
                let usernames: Vec<_> = scope.message_selection.keys().collect();
                let _ = app.emit_to(
                    "main",
                    "wake-chat-messages-ready",
                    serde_json::json!({ "account_id": account, "usernames": usernames }),
                );
            }
        }
        emit_task_runtime(app);
        let upload = run_automatic_job(app, &owner, &token, &job).await;
        if matches!(check.stage, Some(Stage::Upload)) {
            check.upload_outcome = Some(match upload {
                Ok(outcome) => outcome,
                Err(_) => UploadOutcome::Failed,
            });
        }
        upload?;
    } else if whatsapp_history_repair::can_continue(&value, &owner, local_now) {
        // Give ordinary backup priority over a bounded page of history.
        whatsapp_history_repair::tick(&data, &owner, &token, epoch).await;
    } else if repair_due {
        let delay = wechat_repair::tick(&data, &owner, &token, epoch).await;
        *audit_delay = (*audit_delay).min(delay);
    }
    Ok(())
}

#[derive(Debug)]
pub(super) enum BatchPlanError {
    CacheRead(String),
    Plan(String),
}

impl From<String> for BatchPlanError {
    fn from(error: String) -> Self {
        Self::Plan(error)
    }
}

#[cfg(test)]
pub(super) fn plan_automatic_batch(
    data: &Path,
    value: &settings::AppSettings,
    owner: &settings::UploadOwner,
    names: &[String],
) -> Result<Option<settings::UploadJob>, BatchPlanError> {
    plan_automatic_batch_with_budget(data, value, owner, names, activity::batch_budget(false, false).1)
}

fn plan_automatic_batch_with_budget(
    data: &Path,
    value: &settings::AppSettings,
    owner: &settings::UploadOwner,
    names: &[String],
    message_budget: usize,
) -> Result<Option<settings::UploadJob>, BatchPlanError> {
    let wa = whatsapp::is_account(&owner.account_id);
    let wa_reader = wa.then(|| whatsapp::BackupReader::open(data)).transpose()?;
    let reader = (!wa)
        .then(|| query::BackupPlanReader::open(&decrypt::cache_dir(data, &owner.account_id)))
        .transpose()
        .map_err(BatchPlanError::CacheRead)?;
    let mut selection = BTreeMap::new();
    let mut chunks = BTreeMap::new();
    let per_chat = message_budget / names.len().max(1);
    for name in names {
        let latest_whatsapp = if let Some(reader) = &wa_reader {
            let Some(latest) = reader.latest_position(name)? else {
                continue;
            };
            Some(latest)
        } else {
            None
        };
        let cursor = value
            .sync
            .cursors
            .get(&owner.account_id)
            .and_then(|v| v.get(name))
            .copied();
        let progress = value
            .sync
            .initial_progress
            .get(&owner.account_id)
            .and_then(|v| v.get(name));
        let range = value
            .chat
            .initial_ranges
            .get(&owner.account_id)
            .and_then(|v| v.get(name));
        let window = crate::chat::backup_checks::Window::new(cursor, progress, range);
        let position = window.position;
        let since = window.since(Utc::now().timestamp());
        let baseline = if cursor.is_some() {
            None
        } else {
            let mut baseline = match progress {
                Some(progress) => progress.baseline,
                None => {
                    let latest = if let Some(reader) = &reader {
                        reader
                            .latest_position(name)
                            .map_err(BatchPlanError::CacheRead)?
                    } else {
                        latest_whatsapp
                    };
                    let Some((time, local_id)) = latest else {
                        continue;
                    };
                    settings::SyncCursor {
                        time,
                        local_id,
                        boundary_count: None,
                    }
                }
            };
            if baseline.boundary_count.is_none() {
                baseline.boundary_count = Some(if let Some(reader) = &reader {
                    reader
                        .count_at_time(name, baseline.time)
                        .map_err(BatchPlanError::CacheRead)?
                } else {
                    wa_reader
                        .as_ref()
                        .unwrap()
                        .count_at_time(name, baseline.time)?
                });
            }
            Some(baseline)
        };
        let until =
            baseline.map(|baseline| window.until.unwrap_or(baseline.time.saturating_add(1)));
        // Read a bounded oldest-first page; do not build a full-history inventory.
        let read_limit =
            (per_chat + position.and_then(|p| p.boundary_count).unwrap_or(0) + 1).min(1001);
        let refs = if let Some(reader) = &reader {
            reader
                .page(name, since, until, read_limit)
                .map_err(BatchPlanError::CacheRead)?
        } else {
            wa_reader
                .as_ref()
                .unwrap()
                .upload_page(name, since, until, read_limit)?
                .into_iter()
                .map(|m| settings::MessageRef {
                    time: m.time,
                    local_id: m.local_id,
                    source_shard: m.source_shard,
                })
                .collect()
        };
        if refs.is_empty() {
            continue;
        }
        let plan = plan_sync_batch(&refs, position, per_chat)?;
        if plan.messages.is_empty() {
            continue;
        }
        let last = plan
            .messages
            .last()
            .ok_or_else(|| BatchPlanError::Plan("空备份批次。".into()))?;
        let pos = settings::SyncCursor {
            time: last.time,
            local_id: last.local_id,
            boundary_count: Some(plan.messages.iter().filter(|r| r.time == last.time).count()),
        };
        chunks.insert(
            name.clone(),
            settings::InitialChunk {
                since,
                until,
                baseline: baseline.unwrap_or(pos),
                position: pos,
                final_chunk: !plan.has_more && refs.len() < read_limit,
                space_id: owner.space_id.clone(),
                base_url: owner.base_url.clone(),
            },
        );
        selection.insert(name.clone(), plan.messages);
    }
    if selection.is_empty() {
        return Ok(None);
    }
    let scope = settings::UploadScope {
        usernames: selection.keys().cloned().collect(),
        since: None,
        until: None,
        base_url: owner.base_url.clone(),
        message_selection: selection,
    };
    let mut job = sync_job(owner, scope)?;
    job.initial_policies = chunks.keys().map(|name| {
        let range = value.chat.initial_ranges.get(&owner.account_id).and_then(|ranges| ranges.get(name)).cloned();
        (name.clone(), range)
    }).collect();
    job.initial_chunks = chunks;
    job.continue_sync = false;
    job.continuation_manual = Some(false);
    Ok(Some(job))
}

async fn resume_archive(
    app: &AppHandle,
    job: &settings::UploadJob,
    owner: &settings::UploadOwner,
    token: &str,
) -> Result<DevifyUploadResult, String> {
    let data = app_data(app);
    let scope = job.scope.as_ref().ok_or("缺少原任务范围。")?;
    let digest = job.package_digest.as_deref().ok_or("缺少原归档摘要。")?;
    let key = job.create_key.as_deref().ok_or("缺少原请求标识。")?;
    let value = settings::load_shared(&data)?;
    let epoch = upload_epoch();
    if value.runtime.paused {
        return Err("后台任务已暂停。".into());
    }
    validate_live_owned_job(&data, &job.id, owner, token, scope)?;
    let client = http_client::upload();
    let batch = if let Some(id) = job.batch_id {
        fixed_identity_get(
            &data,
            &owner.base_url,
            token,
            &format!("/api/v1/chat/uploads/{id}"),
        )
        .await?
    } else {
        let body = upload_archive::load(&data, digest)?;
        let mut payload = upload_create_body(
            &owner.account_id,
            key,
            &owner.device_id,
            &settings::resolved_device_label(&value.devify),
            &settings::default_platform(),
            expected_source_type(&owner.account_id),
            UploadTrigger::Scheduled,
        );
        payload["archive_sha256"] = serde_json::json!(digest);
        payload["archive_size"] = serde_json::json!(body.len());
        config_transport::ensure_upload_backoff(&data, owner)?;
        let mut response = client
            .post(format!(
                "{}/api/v1/spaces/{}/chat/uploads",
                owner.base_url, owner.space_id
            ))
            .bearer_auth(token)
            .json(&payload)
            .send(&data)
            .await
            .map_err(|e| devify_network_message("恢复上传失败", &e))?;
        if !response.status().is_success() {
            if response.status().as_u16() == 429 {
                config_transport::record_upload_backpressure(
                    &data,
                    owner,
                    token,
                    response.headers(),
                )?;
            }
            return Err(devify_status_message("恢复上传失败", response.status()));
        }
        let mut raw = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| devify_network_message("恢复上传失败", &e))? {
            append_retry_identity_body(&mut raw, &chunk)?;
        }
        let v: serde_json::Value = serde_json::from_slice(&raw)
            .map_err(|_| "恢复上传失败：服务端响应无效，请稍后重试。")?;
        v.get("data").cloned().unwrap_or(v)
    };
    let id = batch["id"]
        .as_i64()
        .filter(|v| *v > 0)
        .ok_or("恢复响应缺少批次标识。")?;
    validate_remote_owner(owner, id, &batch, Some(key))?;
    let received = batch.get("archive_received_at").is_some_and(|value| !value.is_null());
    let remote_digest = batch.get("archive_sha256").and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty());
    if remote_digest.is_some_and(|remote| remote != digest)
        || (received && remote_digest != Some(digest))
    {
        return Err("云端归档摘要不同，请保留任务。".into());
    }
    settings::update(&data, |s| {
        let live = s
            .upload_queue
            .iter()
            .find(|j| j.id == job.id)
            .ok_or("任务已移除。")?;
        validate_owned_job(s, live, owner, token, scope)?;
        if desktop_credentials::load(&data, &owner.base_url)?.access != token {
            return Err("登录状态已改变。".into());
        }
        let live = s.upload_queue.iter_mut().find(|j| j.id == job.id).unwrap();
        live.batch_id = Some(id);
        live.create_started = Some(true);
        Ok(())
    })?;
    let status = batch["status"].as_str().unwrap_or("");
    if matches!(status, "failed" | "cancelled") {
        return Err("服务端未能处理该批记录，请在任务中查看原因。".into());
    }
    if !matches!(status, "processing" | "completed") {
        if upload_aborted(epoch) {
            return Err(UPLOAD_ABORTED_MESSAGE.into());
        }
        validate_live_owned_job(&data, &job.id, owner, token, scope)?;
        if !received {
            let body = upload_archive::load(&data, digest)?;
            let form = reqwest::multipart::Form::new().part(
                "archive",
                reqwest::multipart::Part::bytes(body)
                    .file_name("chat.zip")
                    .mime_str("application/zip")
                    .map_err(|e| e.to_string())?,
            );
            let response = client
                .put(format!(
                    "{}/api/v1/chat/uploads/{id}/archive",
                    owner.base_url
                ))
                .bearer_auth(token)
                .multipart(form)
                .send(&data)
                .await
                .map_err(|e| devify_network_message("恢复归档失败", &e))?;
            if !response.status().is_success() {
                return Err(devify_status_message("恢复归档失败", response.status()));
            }
        }
        if upload_aborted(epoch) {
            return Err(UPLOAD_ABORTED_MESSAGE.into());
        }
        validate_live_owned_job(&data, &job.id, owner, token, scope)?;
        let response = client
            .post(format!(
                "{}/api/v1/chat/uploads/{id}/complete",
                owner.base_url
            ))
            .bearer_auth(token)
            .send(&data)
            .await
            .map_err(|e| devify_network_message("恢复提交失败", &e))?;
        if !response.status().is_success() {
            return Err(devify_status_message("恢复提交失败", response.status()));
        }
    }
    Ok(DevifyUploadResult {
        job_id: job.id.clone(),
        batch_id: id,
        status: "processing".into(),
        message_count: scope.message_selection.values().map(Vec::len).sum(),
        conversations: scope.usernames.len(),
        latest_position: job.covered.values().map(|p| (p.time, p.local_id)).max(),
        covered: job.covered.clone(),
        voice_pending: job.voice_pending.clone(),
        voice_processed: job.voice_processed.clone(),
    })
}

async fn run_automatic_job(
    app: &AppHandle,
    owner: &settings::UploadOwner,
    token: &str,
    job: &settings::UploadJob,
) -> Result<UploadOutcome, String> {
    let data = app_data(app);
    let scope = job.scope.clone().ok_or("任务缺少范围。")?;
    let value = settings::load_shared(&data)?;
    if !config_runtime::ready(&value, owner) {
        return Ok(UploadOutcome::Skipped);
    }
    let repair_allowed = wechat_repair::allowed(&value, owner, job);
    drop(value);
    if !repair_allowed {
        settings::update(&data, |s| {
            wechat_repair::defer_unsent(s, owner, &job.id, "补传条件已变化。");
            Ok(())
        })?;
        return Ok(UploadOutcome::Skipped);
    }
    let result = if job.create_started == Some(true)
        && (upload_archive::exists(&data, job.package_digest.as_deref())
            || (job.batch_id.is_some() && job.package_digest.is_some() && job.create_key.is_some()))
    {
        resume_archive(app, job, owner, token).await
    } else {
        devify_upload_wechat(
            app.clone(),
            job.id.clone(),
            owner.space_id.clone(),
            owner.account_id.clone(),
            scope.usernames,
            scope.since,
            scope.until,
            Some(scope.base_url),
            None,
            scope.message_selection,
            UploadTrigger::Scheduled,
            None,
        )
        .await
    };
    let mut retired = false;
    settings::update(&data, |s| {
        validate_owner_state(s, owner, token)?;
        if desktop_credentials::load(&data, &owner.base_url)?.access != token {
            return Err("登录状态已改变。".into());
        }
        let live = s
            .upload_queue
            .iter_mut()
            .find(|j| j.id == job.id)
            .ok_or("任务已移除。")?;
        apply_manual_upload_outcome(live, job, &result, "已提交，等待服务端处理")?;
        if let Err(error) = &result {
            if wechat_repair::defer_unsent(s, owner, &job.id, error) {
                retired = true;
                return Ok(());
            }
        }
        retired = retire_stale_plan(s, job, owner);
        Ok(())
    })?;
    emit_task_runtime(app);
    if retired {
        Ok(UploadOutcome::Skipped)
    } else {
        result.map(|_| {
            BACKUP_STATUS_WAKE.notify_one();
            UploadOutcome::Submitted
        })
    }
}
