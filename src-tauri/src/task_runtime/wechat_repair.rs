//! Keep attachment receipts and bounded history audits separate from the
//! live text cursor. Only the existing upload coordinator can submit work.
use super::*;
use serde::{Deserialize, Serialize};
use settings::{AppSettings, MessageRef, UploadJob, UploadOwner, UploadScope};

mod history;
pub(crate) use history::remember_windows;
mod local;
mod media_gap;
mod pace;
use pace::Pace;
use std::time::Duration;

const BINDING_UNCONFIRMED: &str = "服务端未确认原消息的附件绑定。";
const RETRY: i64 = 300;
const CHECK_INTERVAL: i64 = 86400;
const FULL_INTERVAL: i64 = 7 * CHECK_INTERVAL;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Gap {
    chat: String,
    reference: MessageRef,
    server_id: i64,
    key: String,
    part: String,
    kind: String,
    reason: RecoveryKind,
    #[serde(default)]
    retry_at: i64,
    #[serde(default)]
    attempts: u8,
    #[serde(default)]
    original_until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    missing: Option<local::Missing>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    decode_failed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum Work {
    Attachment(Gap),
    History {
        policy: String,
        explicit: bool,
        since: Option<i64>,
        until: Option<i64>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct Ledger {
    gaps: Vec<Gap>,
    audit: Option<history::Audit>,
    requested: bool,
    last_check: Option<i64>,
    last_full: Option<i64>,
    last_success: Option<i64>,
    restored: usize,
    retry_at: i64,
    error: Option<String>,
    prefer_history: bool,
    shard_signature: Option<String>,
    shard_pages: u64,
    // Initial selection and first confirmed incremental second, scoped by owner.
    windows: HashMap<String, history::Window>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Entry {
    owner: UploadOwner,
    state: Ledger,
}

fn ledger<'a>(s: &'a AppSettings, owner: &UploadOwner) -> Option<&'a Ledger> {
    s.sync
        .wechat_repairs
        .iter()
        .find(|r| config_runtime::same_principal(&r.owner, owner))
        .map(|r| &r.state)
}

fn edit<'a>(s: &'a mut AppSettings, owner: &UploadOwner) -> &'a mut Ledger {
    let entries = &mut s.sync.wechat_repairs;
    let index = entries
        .iter()
        .position(|r| config_runtime::same_principal(&r.owner, owner))
        .unwrap_or_else(|| {
            entries.push(Entry {
                owner: owner.clone(),
                state: Ledger::default(),
            });
            entries.len() - 1
        });
    &mut entries[index].state
}

fn permitted(s: &AppSettings, owner: &UploadOwner, name: &str) -> bool {
    s.chat
        .allowed_usernames
        .get(&owner.account_id)
        .is_some_and(|v| v.iter().any(|n| n == name))
}

fn bounds(s: &AppSettings, owner: &UploadOwner, name: &str) -> (Option<i64>, Option<i64>) {
    s.chat
        .initial_ranges
        .get(&owner.account_id)
        .and_then(|r| r.get(name))
        .map(|r| (r.since, r.until))
        .unwrap_or((None, None))
}

pub(crate) fn allowed(s: &AppSettings, owner: &UploadOwner, job: &UploadJob) -> bool {
    let Some(work) = &job.wechat_repair else {
        return true;
    };
    if job.owner.as_ref() != Some(owner)
        || !s.connectors.wechat_enabled
        || !config_runtime::backup_enabled(s)
        || !config_runtime::ready(s, owner)
        || !backup::automatic_allowed_now(&s.backup, Local::now())
    {
        return false;
    }
    let Some(scope) = &job.scope else {
        return false;
    };
    let [name] = scope.usernames.as_slice() else {
        return false;
    };
    if !permitted(s, owner, name) || scope.message_selection.len() != 1 {
        return false;
    }
    let Some(rows) = scope
        .message_selection
        .get(name)
        .filter(|rows| !rows.is_empty())
    else {
        return false;
    };
    match work {
        Work::Attachment(gap) => {
            gap.chat == *name
                && gap.allowed(s, owner)
                && rows.as_slice() == std::slice::from_ref(&gap.reference)
                && ledger(s, owner).is_some_and(|l| l.gaps.iter().any(|g| g.same(gap)))
        }
        Work::History {
            policy,
            explicit,
            since,
            until,
        } => {
            policy == &s.backup.attachments
                && *explicit
                    == s.chat
                        .initial_ranges
                        .get(&owner.account_id)
                        .is_some_and(|r| r.contains_key(name))
                && bounds(s, owner, name) == (*since, *until)
                && rows.iter().all(|m| {
                    history::within_window(s, owner, name, m.time)
                        && scope.since.is_none_or(|t| m.time >= t)
                        && scope.until.is_none_or(|t| m.time < t)
                })
        }
    }
}

/// A shard replacement or a large jump in inventory warrants an early audit.
/// Store only a digest of the layout, never local paths or database headers.
pub(crate) fn changed(
    s: &mut AppSettings,
    owner: &UploadOwner,
    signature: String,
    pages: u64,
) -> bool {
    let state = edit(s, owner);
    let previous = state.shard_pages;
    let changed = state
        .shard_signature
        .as_ref()
        .is_some_and(|old| old != &signature)
        || previous > 0
            && (pages < previous || pages.saturating_sub(previous) > 128.max(previous / 4));
    state.shard_signature = Some(signature);
    state.shard_pages = pages;
    changed
}

pub(crate) fn request(s: &mut AppSettings, owner: &UploadOwner) {
    // Do not rearm a held receipt outside the currently authorized scope.
    let retry: Vec<_> = ledger(s, owner)
        .into_iter()
        .flat_map(|state| state.gaps.iter().enumerate())
        .filter_map(|(index, gap)| {
            (gap.retry_at == i64::MAX && gap.allowed(s, owner)).then_some(index)
        })
        .collect();
    let r = edit(s, owner);
    r.requested = true;
    r.retry_at = 0;
    for index in retry {
        r.gaps[index].retry_at = 0;
    }
    if let Some(src) = s.runtime.sources.get_mut(&owner.account_id) {
        src.last_run_at = None;
        src.key_recovery_pending = true;
    }
}

pub(crate) fn on_scan(s: &mut AppSettings, owner: &UploadOwner, recovered: bool) {
    if whatsapp::is_account(&owner.account_id) {
        return;
    }
    let now = Utc::now().timestamp();
    history::remember_windows(s, owner, None);
    let state = ledger(s, owner);
    let requested = state.is_some_and(|r| r.requested);
    if !requested && state.is_some_and(|r| r.audit.as_ref().is_some_and(|a| !a.pending.is_empty()))
    {
        return;
    }
    if !requested
        && !recovered
        && state
            .and_then(|r| r.last_check)
            .is_some_and(|t| now - t < CHECK_INTERVAL)
    {
        return;
    }
    let recent = !requested
        && !recovered
        && state.is_some_and(|l| {
            l.last_full
                .is_some_and(|t| (0..FULL_INTERVAL).contains(&(now - t)))
                && l.audit
                    .as_ref()
                    .is_none_or(|a| a.failed == 0 && a.unconfirmed == 0)
        });
    let audit = history::Audit::start(s, owner, now, recent);
    let state = edit(s, owner);
    if recovered {
        for gap in &mut state.gaps {
            if gap.missing.is_none() && gap.attempts == 0 && gap.retry_at != i64::MAX {
                gap.retry_at = 0;
            }
        }
    }
    state.requested = false;
    state.audit = audit;
    state.last_check = Some(now);
    state.retry_at = 0;
    state.error = None;
}

fn ready_gap(s: &AppSettings, owner: &UploadOwner, gap: &Gap, now: i64) -> bool {
    gap.retry_at <= now
        && gap.allowed(s, owner)
        && !s.upload_queue.iter().any(|job| {
            job.owner.as_ref() == Some(owner)
                && !matches!(job.status.as_str(), "completed" | "cancelled")
                && matches!(&job.wechat_repair, Some(Work::Attachment(other)) if other.same(gap))
        })
}

pub(crate) fn due(s: &AppSettings, owner: &UploadOwner, now: chrono::DateTime<Local>) -> bool {
    if whatsapp::is_account(&owner.account_id)
        || !backup::automatic_allowed_now(&s.backup, now)
        || !s.connectors.wechat_enabled
        || !config_runtime::backup_enabled(s)
        || !config_runtime::ready(s, owner)
    {
        return false;
    }
    ledger(s, owner).is_some_and(|l| {
        l.retry_at <= now.timestamp()
            && (l.audit.as_ref().is_some_and(|a| !a.pending.is_empty())
                || l.gaps
                    .iter()
                    .any(|gap| ready_gap(s, owner, gap, now.timestamp())))
    })
}

fn make_job(
    owner: &UploadOwner,
    name: &str,
    rows: Vec<MessageRef>,
    since: Option<i64>,
    until: Option<i64>,
    work: Work,
) -> Result<UploadJob, String> {
    let mut job = sync_job(
        owner,
        UploadScope {
            usernames: vec![name.to_owned()],
            since,
            until,
            base_url: owner.base_url.clone(),
            message_selection: BTreeMap::from([(name.to_owned(), rows)]),
        },
    )?;
    job.status = "queued".into();
    job.message = "等待核对并补传微信记录".into();
    job.wechat_repair = Some(work);
    Ok(job)
}

pub(crate) async fn tick(data: &Path, owner: &UploadOwner, token: &str, epoch: u64) -> Duration {
    let idle = Duration::from_secs(30);
    if upload_aborted(epoch) {
        return idle;
    }
    match try_tick(data, owner, token, epoch).await {
        Ok(delay) => delay.unwrap_or(idle),
        Err(error) => {
            let _ = settings::update(data, |live| {
                if !upload_aborted(epoch)
                    && config_runtime::ready(live, owner)
                    && ledger(live, owner).is_some()
                {
                    let l = edit(live, owner);
                    l.retry_at = Utc::now().timestamp() + RETRY;
                    l.error = Some(error);
                }
                Ok(())
            });
            idle
        }
    }
}

async fn try_tick(
    data: &Path,
    owner: &UploadOwner,
    token: &str,
    epoch: u64,
) -> Result<Option<Duration>, String> {
    let started = Instant::now();
    let snapshot = settings::load(data)?;
    if !due(&snapshot, owner, Local::now()) {
        return Ok(None);
    }
    validate_owner_state(&snapshot, owner, token)?;
    if desktop_credentials::load(data, &owner.base_url)?.access != token {
        return Ok(None);
    }
    let original = ledger(&snapshot, owner).ok_or("缺少核对记录。")?;
    let mut next = original.clone();
    let now = Utc::now().timestamp();
    let candidate = next
        .gaps
        .iter()
        .position(|gap| ready_gap(&snapshot, owner, gap, now));
    next.error = None;
    let mut checked_history = false;
    let job = if let Some(i) = candidate.filter(|_| {
        !next.prefer_history || next.audit.as_ref().is_none_or(|a| a.pending.is_empty())
    }) {
        next.prefer_history = true;
        let (gap, ready) = local::check(data, owner, next.gaps.remove(i), now).await?;
        let job = if ready {
            Some(make_job(
                owner,
                &gap.chat,
                vec![gap.reference.clone()],
                None,
                None,
                Work::Attachment(gap.clone()),
            )?)
        } else {
            None
        };
        next.gaps.push(gap);
        job
    } else {
        checked_history = true;
        next.prefer_history = false;
        history::page(data, &snapshot, owner, token, &mut next).await?
    };
    let mut delay = None;
    settings::update(data, |live| {
        validate_owner_state(live, owner, token)?;
        if upload_aborted(epoch)
            || !due(live, owner, Local::now())
            || account_backup_changed(&snapshot, live, &owner.account_id)
            || shared_backup_changed(&snapshot, live)
            || ledger(live, owner) != Some(original)
            || desktop_credentials::load(data, &owner.base_url)?.access != token
        {
            return Ok(());
        }
        // Recovery may have no new messages to produce a non-empty upload receipt.
        // Only a fully verified history round can end that wait.
        if checked_history
            && next.audit.as_ref().is_some_and(|a| {
                a.pending.is_empty() && a.failed == 0 && a.unconfirmed == 0 && a.checked > 0
            })
            && next.error.is_none()
            && job.is_none()
        {
            if let Some(source) = live.runtime.sources.get_mut(&owner.account_id) {
                if source.recovery_hold
                    && source.recovery_job_id.is_none()
                    && source.wechat_key_failure.is_none()
                    && !source.key_recovery_pending
                    && source.scan_remaining == 0
                {
                    source.recovery_hold = false;
                }
            }
        }
        if !checked_history
            && job.is_none()
            && next.audit.as_ref().is_some_and(|a| !a.pending.is_empty())
        {
            // A skipped attachment must not slow down the next history page.
            delay = Some(Duration::from_secs(3));
        }
        if checked_history && job.is_none() && next.error.is_none() {
            if let (Some(before), Some(audit)) = (&original.audit, &mut next.audit) {
                if !audit.pending.is_empty() && audit.failed == before.failed {
                    delay = Some(audit.pace.observe(started.elapsed()));
                }
            }
        }
        *edit(live, owner) = next;
        if let Some(job) = job {
            live.upload_queue.push(job)
        }
        Ok(())
    })?;
    Ok(delay)
}

/// Keep the receipt until the next page check has confirmed the uploaded keys.
pub(crate) fn needs_receipt(sync: &settings::SyncSettings, id: &str) -> bool {
    sync.wechat_repairs.iter().any(|entry| {
        entry
            .state
            .audit
            .as_ref()
            .and_then(|a| a.last_job.as_deref())
            == Some(id)
    })
}

pub(crate) fn local_wait_reason(error: &str) -> Option<&'static str> {
    match error {
        local::UNAVAILABLE => Some("attachment_unreadable"),
        local::DECODE => Some("image_decode_failed"),
        _ => None,
    }
}

pub(crate) fn defer_unsent(
    s: &mut AppSettings,
    owner: &UploadOwner,
    id: &str,
    error: &str,
) -> bool {
    let Some(index) = s.upload_queue.iter().position(|j| {
        j.id == id
            && j.owner.as_ref() == Some(owner)
            && j.wechat_repair.is_some()
            && j.create_started == Some(false)
            && j.batch_id.is_none()
            && j.package_digest.is_none()
    }) else {
        return false;
    };
    let job = s.upload_queue.remove(index);
    let state = edit(s, owner);
    let retry = Utc::now().timestamp() + RETRY;
    if let Some(Work::Attachment(gap)) = job.wechat_repair {
        if let Some(saved) = state.gaps.iter_mut().find(|old| old.same(&gap)) {
            saved.backoff(Utc::now().timestamp());
            if local_wait_reason(error).is_some() {
                saved.decode_failed = error == local::DECODE;
                return true;
            }
        }
    } else {
        if let Some(audit) = state
            .audit
            .as_mut()
            .filter(|a| a.last_job.as_deref() == Some(id))
        {
            audit.last_job = None;
        }
        state.retry_at = retry;
    }
    state.error = Some(error.to_owned());
    true
}

pub(crate) fn confirm(
    s: &mut AppSettings,
    owner: &UploadOwner,
    index: usize,
    batch: &serde_json::Value,
) {
    let job = &s.upload_queue[index];
    if whatsapp::is_account(&owner.account_id)
        || job.owner.as_ref() != Some(owner)
        || !upload_completion_is_verified(job)
    {
        return;
    }
    let job = &mut s.upload_queue[index];
    let pending = std::mem::take(&mut job.wechat_missing);
    if !pending.is_empty() {
        job.wechat_attachment_gap = None;
    }
    let receipt_matches = job
        .package_digest
        .as_deref()
        .is_some_and(|sha| batch["archive_sha256"] == sha)
        && job
            .create_key
            .as_deref()
            .is_some_and(|key| batch["idempotency_key"] == key)
        && batch["items"].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["path"].as_str().is_some_and(|path| {
                    path.starts_with("media/")
                        && !path.starts_with("media/avatars/")
                        && item["status"] == "accepted"
                        && item["sha256"].as_str().is_some_and(|sha| {
                            sha.len() == 64
                                && sha.bytes().all(|c| c.is_ascii_hexdigit())
                                && Path::new(path).file_stem().and_then(|v| v.to_str()) == Some(sha)
                        })
                }) && item["size"].as_u64().is_some_and(|size| size > 0)
            })
        });
    let work = job.wechat_repair.clone();
    let state = edit(s, owner);
    let now = Utc::now().timestamp();

    for gap in pending {
        if !state.gaps.iter().any(|g| g.same(&gap)) {
            state.gaps.push(gap);
        }
    }
    if let Some(Work::Attachment(gap)) = work {
        if batch["message_count"].as_u64() == Some(0)
            && receipt_matches
            && batch["duplicate_count"].as_u64() == Some(1)
        {
            let before = state.gaps.len();
            state.gaps.retain(|g| !g.same(&gap));
            state.restored += before - state.gaps.len();
            state.error = None;
        } else {
            if let Some(saved) = state.gaps.iter_mut().find(|g| g.same(&gap)) {
                saved.retry_at = i64::MAX;
            }
            return;
        }
    }
    state.last_success = Some(now);
}

/// Expose counts only. Local identifiers, media metadata and source keys stay on disk.
pub(crate) fn snapshot(s: &AppSettings, owner: &UploadOwner) -> Option<serde_json::Value> {
    let source = s.runtime.sources.get(&owner.account_id)?;
    if whatsapp::is_account(&owner.account_id)
        || !source.completed
        || source.draft
        || source.backup_enabled == Some(false)
    {
        return None;
    }
    let state = ledger(s, owner);
    let audit = state.and_then(|r| r.audit.as_ref());
    // A later scan can clear the transient error. The attachment itself
    // remains held until the user retries or a matching receipt arrives.
    let mut pending = 0;
    let mut held = false;
    if let Some(state) = state {
        for gap in state.gaps.iter().filter(|gap| gap.allowed(s, owner)) {
            pending += 1;
            held |= gap.retry_at == i64::MAX;
        }
    }
    let error = state
        .and_then(|r| r.error.as_deref())
        // Older builds also stored the binding warning in the shared error.
        .filter(|e| *e != BINDING_UNCONFIRMED && local_wait_reason(e).is_none())
        .or(held.then_some(BINDING_UNCONFIRMED));
    let mut parsing = 0;
    let mut failed = 0;
    let mut uploading = 0;
    let mut waiting = 0;
    let mut legacy = false;
    let mut blocked = false;
    for job in &s.upload_queue {
        if job.owner.as_ref() != Some(owner) || job.status == "cancelled" {
            continue;
        }
        blocked |= job.wechat_repair.is_some()
            && matches!(
                job.status.as_str(),
                "processing" | "failed" | "running" | "queued" | "uploading"
            );
        pending += job
            .wechat_missing
            .iter()
            .filter(|g| g.allowed(s, owner))
            .count();
        legacy |= job.wechat_attachment_gap.is_some()
            && job.wechat_missing.is_empty()
            && s.backup.attachments != "text";
        let count = job.scope.as_ref().map_or(0, |scope| {
            scope
                .message_selection
                .values()
                .map(Vec::len)
                .sum::<usize>()
        });
        match job.status.as_str() {
            "processing" => parsing += count,
            "failed" => failed += count.max(1),
            "uploading" | "running" => uploading += count,
            "queued" => waiting += count,
            _ => {}
        }
    }
    let remaining = audit.map_or(0, |a| a.pending.len());
    let incomplete = blocked
        || (s.backup.attachments != "text"
            && source
                .wechat_attachment_index
                .and_then(config_runtime::WechatAttachmentIndexRead::issue)
                .is_some())
        || audit.is_some_and(|a| a.failed > 0 || a.unconfirmed > 0)
        || source.scan_remaining > 0
        || source.key_recovery_pending
        || source.recovery_hold
        || s.sync
            .initial_progress
            .get(&owner.account_id)
            .is_some_and(|m| !m.is_empty())
        || s.sync
            .continuation
            .get(&owner.account_id)
            .is_some_and(|m| !m.is_empty());
    let phase = if !config_runtime::backup_enabled(s)
        || source.wechat_key_failure.is_some()
        || s.backup.mode == "manual"
    {
        "paused"
    } else if failed > 0 || error.is_some() {
        "failed"
    } else if parsing > 0 {
        "parsing"
    } else if uploading + waiting > 0 {
        "uploading"
    } else if state.is_some_and(|r| r.requested) {
        "waiting"
    } else if remaining > 0 {
        "checking"
    } else if pending > 0 || legacy || incomplete {
        "partial"
    } else if audit.is_some() {
        "verified"
    } else {
        "idle"
    };
    Some(serde_json::json!({
        "phase":phase,
        "total":audit.map(|a|a.total),
        "skipped":audit.map_or(0,|a|a.failed),
        "limited":audit.is_some_and(|a|a.limited),
        "remaining":remaining,
        "checked":audit.map(|a|a.checked),
        "missing":audit.map(|a|a.missing + a.unconfirmed),
        "attachments":if legacy{None}else{Some(pending)},
        "restored":state.map_or(0,|r|r.restored),
        "last_success":state.and_then(|r|r.last_success),
        "failed":failed,
        "parsing":parsing,
        "uploading":uploading+waiting,
        "error":error,
    }))
}

#[cfg(test)]
mod tests;
