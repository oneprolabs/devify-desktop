//! Verify local WeChat backup reads and resume the affected source.

use crate::diagnostics::wechat_backup::{Blocker, Check, Database, Read, Retry, StateWrite};
use crate::wechat::decrypt::ReadFailure;
use crate::wechat::resource_recovery;
use crate::{config_runtime, discover, settings, whatsapp, DecryptOutcome};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) const WECHAT_BACKUP_RECHECK: &str = "暂时无法读取微信备份数据，将自动重试。";

#[derive(Debug, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub(crate) enum WechatBackupReadError {
    Key(String),
    Read(String),
}

pub(crate) fn verify_wechat_backup_read(
    account: &str,
    expected_database: Option<&str>,
    outcomes: &[DecryptOutcome],
    check: Option<&mut Check>,
) -> Result<(), WechatBackupReadError> {
    let result = backup_read_result(account, expected_database, outcomes);
    let (result, blocker) = match result {
        Ok(()) => (Ok(()), None),
        Err((error, blocker)) => (Err(error), Some(blocker)),
    };
    if let Some(check) = check {
        check.failed |= result.is_err();
        check.read = Some(Read::new(account, outcomes, blocker));
    }
    result
}

fn backup_read_result(
    account: &str,
    expected_database: Option<&str>,
    outcomes: &[DecryptOutcome],
) -> Result<(), (WechatBackupReadError, Blocker)> {
    // Avatars are best-effort upload metadata. The attachment index stays required.
    let required = || outcomes.iter().filter(|o| !o.rel.starts_with("head_image/"));
    if outcomes.iter().any(|o| o.account != account) {
        return Err((
            WechatBackupReadError::Read(WECHAT_BACKUP_RECHECK.into()),
            Blocker::UnexpectedAccount,
        ));
    }
    if let Some(failure) = required().find(|o| !o.readable() && o.status != "no-key") {
        return Err((
            WechatBackupReadError::Read(
                failure
                    .error
                    .clone()
                    .unwrap_or_else(|| WECHAT_BACKUP_RECHECK.into()),
            ),
            Blocker::unreadable(failure),
        ));
    }
    let has_message_shard = required().any(|o| discover::is_message_shard(&o.rel));
    if let Some(database) =
        expected_database.filter(|database| !required().any(|o| o.rel == *database))
    {
        return Err((
            WechatBackupReadError::Read("上次读取失败的微信数据库暂未找到，将自动重试。".into()),
            Blocker::PreviousDatabaseMissing {
                database: Database::classify(database),
            },
        ));
    }
    if !has_message_shard || !required().any(|o| o.rel == "session/session.db") {
        return Err((
            WechatBackupReadError::Read(
                "暂时未找到微信备份所需的会话或消息数据库，将自动重试。".into(),
            ),
            Blocker::RequiredDatabaseMissing,
        ));
    }
    if let Some(failure) = required().find(|o| o.status == "no-key") {
        return Err((
            WechatBackupReadError::Key(failure.rel.clone()),
            Blocker::unreadable(failure),
        ));
    }
    Ok(())
}

pub(crate) fn wechat_backup_needs_keys(account: &str, source: &config_runtime::Source) -> bool {
    !whatsapp::is_account(account)
        && source
            .wechat_key_failure
            .as_ref()
            .is_some_and(|failure| failure.confirmed)
}

pub(crate) const RECOVERY_REVIEW: u32 = 1;
const AUTHORIZATION_RETRY_SECONDS: i64 = 1800;
const TEMPORARY_RETRY_CAP_SECONDS: i64 = 300;

pub(crate) fn legacy_review_due(account: &str, source: &config_runtime::Source) -> bool {
    !whatsapp::is_account(account)
        && source.wechat_key_failure.is_some()
        && source.recovery_review < RECOVERY_REVIEW
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryKind {
    TemporaryFile,
    Read,
    Concurrent,
    PersistentAuth,
    Authorization,
}

/// Separate a file that is still being replaced from a key that cannot be recovered.
pub(crate) fn classify_recovery(failure: Option<ReadFailure>) -> RecoveryKind {
    match failure {
        Some(ReadFailure::FileMissing | ReadFailure::SourceChanged) => RecoveryKind::TemporaryFile,
        Some(
            ReadFailure::ShortRead
            | ReadFailure::ReadIo
            | ReadFailure::PermissionDenied
            | ReadFailure::InvalidHeader
            | ReadFailure::SnapshotIo
            | ReadFailure::Wal
            | ReadFailure::RecoveryKeyWrite,
        ) => RecoveryKind::Read,
        Some(ReadFailure::RecoveryKeyChanged) => RecoveryKind::Concurrent,
        Some(ReadFailure::PageOneAuth {
            recovery: Some(reason),
            ..
        }) => {
            if reason.needs_authorization() {
                RecoveryKind::Authorization
            } else {
                RecoveryKind::Read
            }
        }
        Some(ReadFailure::KeyMissing | ReadFailure::KeyInvalid) => RecoveryKind::Authorization,
        Some(
            ReadFailure::PageOneAuth { recovery: None, .. }
            | ReadFailure::PageAuth
            | ReadFailure::Decrypt,
        )
        | None => RecoveryKind::PersistentAuth,
    }
}

pub(crate) fn retry_needs_authorization(failure: Option<ReadFailure>) -> bool {
    classify_recovery(failure) == RecoveryKind::Authorization
}

pub(crate) fn recovery_detail(kind: RecoveryKind) -> &'static str {
    match kind {
        RecoveryKind::Authorization => {
            "微信数据库认证失败，需要更新有效授权后才能继续完整备份。"
        }
        RecoveryKind::PersistentAuth => "微信数据库认证未通过，将自动重试完整备份。",
        RecoveryKind::Concurrent => "微信备份状态正在变化，将自动重试。",
        RecoveryKind::TemporaryFile => "微信数据库文件正在变化，将自动重试。",
        RecoveryKind::Read => WECHAT_BACKUP_RECHECK,
    }
}

/// A database check is due even when an older upload or the backup window would defer sending.
pub(crate) fn recovery_check_due(
    account: &str,
    source: &config_runtime::Source,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    if whatsapp::is_account(account) {
        return false;
    }
    if source.recovery_requested {
        return true;
    }
    if source.wechat_key_failure.is_none() {
        return false;
    }
    if legacy_review_due(account, source) {
        return true;
    }
    source
        .retry_after
        .as_deref()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|at| at <= now)
        .unwrap_or(true)
}

const SCHEDULER_CAP: Duration = Duration::from_secs(30);
const IDENTITY_POLL: Duration = Duration::from_secs(15);

/// Sleep until the next saved retry instead of always waiting for the fixed scheduler tick.
pub(crate) fn scheduler_delay(
    sources: &BTreeMap<String, config_runtime::Source>,
    now: chrono::DateTime<chrono::Utc>,
) -> Duration {
    let mut wait = SCHEDULER_CAP;
    for (account, source) in sources {
        if whatsapp::is_account(account) {
            continue;
        }
        if recovery_checking(account) {
            wait = wait.min(Duration::from_secs(5));
        }
        if source.key_recovery_pending {
            wait = wait.min(Duration::from_secs(5));
        }
        if source.wechat_key_failure.is_some() {
            wait = wait.min(IDENTITY_POLL);
        }
        let Some(at) = source
            .retry_after
            .as_deref()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        else {
            if source.recovery_requested || legacy_review_due(account, source) {
                wait = wait.min(Duration::from_secs(1));
            }
            continue;
        };
        let remaining = at.signed_duration_since(now);
        if remaining <= chrono::Duration::zero() {
            wait = wait.min(Duration::from_secs(1));
        } else {
            let millis = remaining.num_milliseconds().clamp(1_000, 30_000) as u64;
            wait = wait.min(Duration::from_millis(millis));
        }
    }
    wait
}

pub(crate) fn recovery_phase(account: &str, source: &config_runtime::Source) -> &'static str {
    if recovery_checking(account) {
        return "checking";
    }
    if source.recovery_requested {
        return "submitted";
    }
    if source.wechat_key_failure.is_some() {
        return "failed";
    }
    if source.key_recovery_pending || source.recovery_hold {
        return "recovered";
    }
    if source.full_backup_resumed {
        return "backup_succeeded";
    }
    "idle"
}

/// A recovered database stays in that state until the server stores a non-text batch.
pub(crate) fn note_confirmed_backup(
    source: &mut config_runtime::Source,
    attachments: &str,
    ingested_messages: i64,
) {
    if !source.recovery_hold && !source.key_recovery_pending {
        return;
    }
    source.key_recovery_pending = false;
    source.recovery_hold = false;
    source.full_backup_resumed = attachments != "text" && ingested_messages > 0;
}

fn activity() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<String>> {
    static ACTIVE: Mutex<std::collections::BTreeSet<String>> = Mutex::new(std::collections::BTreeSet::new());
    ACTIVE.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn recovery_checking(account: &str) -> bool {
    activity().contains(account)
}

/// One account has a single database recovery at a time. Drop releases the account.
pub(crate) struct RecoveryLease {
    account: String,
}

impl RecoveryLease {
    pub(crate) fn begin(account: &str) -> Option<Self> {
        let mut active = activity();
        if !active.insert(account.to_string()) {
            return None;
        }
        Some(Self {
            account: account.to_string(),
        })
    }
}

impl Drop for RecoveryLease {
    fn drop(&mut self) {
        activity().remove(&self.account);
    }
}

fn request_tokens() -> std::sync::MutexGuard<'static, BTreeMap<String, u64>> {
    static TOKENS: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
    TOKENS.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn note_recovery_request(account: &str) {
    let mut tokens = request_tokens();
    let next = tokens.get(account).copied().unwrap_or(0).wrapping_add(1);
    tokens.insert(account.to_string(), next);
}

pub(crate) fn recovery_request_token(account: &str) -> u64 {
    request_tokens().get(account).copied().unwrap_or(0)
}

pub(crate) fn recovery_request_is(account: &str, token: u64) -> bool {
    recovery_request_token(account) == token
}

const REPLACEMENT_DEBOUNCE: Duration = Duration::from_secs(15);

struct DatabaseWatch {
    seen: String,
    at: Option<Instant>,
}

fn database_watches() -> std::sync::MutexGuard<'static, BTreeMap<String, DatabaseWatch>> {
    static WATCHES: Mutex<BTreeMap<String, DatabaseWatch>> = Mutex::new(BTreeMap::new());
    WATCHES.lock().unwrap_or_else(|error| error.into_inner())
}

fn watched_database(rel: &str) -> bool {
    rel == resource_recovery::DATABASE
        || rel == "session/session.db"
        || discover::is_message_shard(rel)
}

/// A replaced database ends the saved wait. The pause stays until the read succeeds.
pub(crate) fn request_replacement_recheck(source: &mut config_runtime::Source) {
    source.recovery_requested = true;
    source.retry_after = None;
}

/// The retry button ends the wait without clearing a confirmed pause.
pub(crate) fn request_user_retry(source: &mut config_runtime::Source) -> Result<(), String> {
    if source.wechat_key_failure.is_none() {
        return Err("当前没有等待恢复的微信备份。".into());
    }
    source.recovery_requested = true;
    source.recovery_hold = false;
    source.full_backup_resumed = false;
    source.retry_after = None;
    Ok(())
}

/// The check finished, so the button must not stay on “submitted”.
pub(crate) fn finish_recovery_request(source: &mut config_runtime::Source) {
    source.recovery_requested = false;
}

/// Inode and page salt identify a replaced or rekeyed file. Size and mtime do not.
pub(crate) fn note_database_replacement(
    account: &str,
    files: &[(String, u64, String)],
    now: Instant,
) -> bool {
    let mut rows: Vec<_> = files
        .iter()
        .filter(|(rel, _, _)| watched_database(rel))
        .map(|(rel, inode, salt)| format!("{rel}\0{inode}\0{salt}"))
        .collect();
    if rows.is_empty() {
        return false;
    }
    rows.sort();
    let fingerprint = rows.join("\n");
    let mut watches = database_watches();
    let watch = watches.entry(account.to_string()).or_insert(DatabaseWatch {
        seen: String::new(),
        at: None,
    });
    if watch.seen.is_empty() {
        watch.seen = fingerprint;
        return false;
    }
    if watch.seen == fingerprint {
        return false;
    }
    let ready = watch
        .at
        .map(|at| now.saturating_duration_since(at) >= REPLACEMENT_DEBOUNCE)
        .unwrap_or(true);
    if !ready {
        return false;
    }
    watch.seen = fingerprint;
    watch.at = Some(now);
    true
}

pub(crate) fn file_identity(path: &str) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return std::fs::metadata(path).ok().map(|metadata| metadata.ino());
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path).ok().map(|_| 0)
    }
}

/// Accounts whose required database file was replaced or re-salted since the last look.
pub(crate) fn replaced_database_accounts(accounts: &[String]) -> Vec<String> {
    if accounts.is_empty() {
        return Vec::new();
    }
    let scan = discover::scan();
    let now = Instant::now();
    accounts
        .iter()
        .filter(|account| {
            let Some(found) = scan.accounts.iter().find(|item| item.id == **account) else {
                return false;
            };
            let files: Vec<_> = found
                .dbs
                .iter()
                .filter(|db| watched_database(&db.rel))
                .filter_map(|db| {
                    file_identity(&db.path).map(|inode| {
                        (db.rel.clone(), inode, db.salt.clone().unwrap_or_default())
                    })
                })
                .collect();
            note_database_replacement(account, &files, now)
        })
        .cloned()
        .collect()
}

/// Authorization failures wait half an hour. Temporary failures back off from 5 seconds.
pub(crate) fn retry_delay_seconds(failures: u32, authorization_required: bool) -> i64 {
    if authorization_required {
        return AUTHORIZATION_RETRY_SECONDS;
    }
    let shift = u32::from(failures.min(6));
    let base = 5_i64 << shift;
    let capped = base.min(TEMPORARY_RETRY_CAP_SECONDS);
    let jitter = i64::from(failures % 5) * (capped / 20);
    capped.saturating_add(jitter).min(TEMPORARY_RETRY_CAP_SECONDS)
}

pub(crate) enum WechatBackupRecovery {
    Unchanged,
    Resumed,
    Blocked(WechatBackupReadError),
}

fn pending_wechat_key_failure<'a>(
    data: &Path,
    value: &'a settings::AppSettings,
    owner: &settings::UploadOwner,
) -> Option<&'a config_runtime::WechatKeyFailure> {
    if whatsapp::is_account(&owner.account_id)
        || !config_runtime::local_owner(data, value, &owner.account_id)
            .is_ok_and(|live| config_runtime::same_principal(&live, owner))
    {
        return None;
    }
    let source = value.runtime.sources.get(&owner.account_id)?;
    source
        .owner
        .as_ref()
        .filter(|old| config_runtime::same_principal(old, owner))?;
    source.wechat_key_failure.as_ref()
}

pub(crate) fn resume_wechat_backup(
    data: &Path,
    owner: &settings::UploadOwner,
    outcomes: &[DecryptOutcome],
    mut check: Option<&mut Check>,
) -> Result<WechatBackupRecovery, String> {
    let snapshot = settings::load(data)?;
    let Some(failure) = pending_wechat_key_failure(data, &snapshot, owner) else {
        return Ok(WechatBackupRecovery::Unchanged);
    };
    if let Some(check) = check.as_deref_mut() {
        check.state_before = snapshot
            .runtime
            .sources
            .get(&owner.account_id)
            .map(Retry::from);
        check.state_write = Some(StateWrite::Unchanged);
    }
    // A failed poll must not write settings or bump their revision.
    if let Err(error) = verify_wechat_backup_read(
        &owner.account_id,
        Some(&failure.database),
        outcomes,
        check.as_deref_mut(),
    ) {
        return Ok(WechatBackupRecovery::Blocked(error));
    }
    let mut recovery = WechatBackupRecovery::Unchanged;
    let stored = settings::update(data, |value| {
        let Some(failure) = pending_wechat_key_failure(data, value, owner) else {
            return Ok(());
        };
        if let Err(error) = verify_wechat_backup_read(
            &owner.account_id,
            Some(&failure.database),
            outcomes,
            check.as_deref_mut(),
        ) {
            recovery = WechatBackupRecovery::Blocked(error);
            return Ok(());
        }
        let source = value
            .runtime
            .sources
            .get_mut(&owner.account_id)
            .ok_or("来源已移除。")?;
        source.wechat_key_failure = None;
        source.key_recovery_pending = true;
        source.retry_after = None;
        source.failures = 0;
        source.last_error = None;
        recovery = WechatBackupRecovery::Resumed;
        Ok(())
    });
    if let Some(check) = check {
        match &stored {
            Ok(value) if matches!(recovery, WechatBackupRecovery::Resumed) => {
                check.state_write = Some(StateWrite::Saved);
                check.state_after = value
                    .runtime
                    .sources
                    .get(&owner.account_id)
                    .map(Retry::from);
            }
            Err(_) => check.state_write = Some(StateWrite::Failed),
            _ => {}
        }
    }
    stored?;
    Ok(recovery)
}
