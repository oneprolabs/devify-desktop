//! Verify local WeChat backup reads and resume the affected source.

use crate::config_runtime::WechatAttachmentIndexRead;
pub(crate) use crate::config_runtime::WechatRecoveryReason as RecoveryKind;
use crate::diagnostics::wechat_backup::{Blocker, Check, Database, Read, Retry, StateWrite};
use crate::wechat::decrypt::ReadFailure;
use crate::wechat::{crypto, keys, resource_recovery};
use crate::{config_runtime, discover, settings, whatsapp, DecryptOutcome};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) const WECHAT_BACKUP_RECHECK: &str = "暂时无法读取微信备份数据。";

#[derive(Debug, Clone, Serialize)]
pub(crate) struct WechatBackupReadError {
    kind: &'static str,
    pub(crate) reason: RecoveryKind,
    pub(crate) detail: &'static str,
    #[serde(skip)]
    pub(crate) database: Option<String>,
}

impl WechatBackupReadError {
    pub(crate) fn new(database: Option<&str>, reason: RecoveryKind) -> Self {
        Self {
            kind: if reason == RecoveryKind::Authorization {
                "key"
            } else {
                "read"
            },
            reason,
            detail: recovery_detail(reason),
            database: database.map(str::to_owned),
        }
    }

    fn from_outcome(outcome: &DecryptOutcome) -> Self {
        let reason = if outcome.failure.is_none() && outcome.status != "no-key" {
            RecoveryKind::Read
        } else {
            classify_recovery(outcome.failure)
        };
        Self::new(Some(&outcome.rel), reason)
    }
}

pub(crate) fn wechat_chat_read_error(outcomes: &[DecryptOutcome]) -> Option<WechatBackupReadError> {
    outcomes
        .iter()
        .filter(|outcome| is_chat_database(&outcome.rel) && !outcome.readable())
        .map(WechatBackupReadError::from_outcome)
        .max_by_key(|issue| issue.reason == RecoveryKind::Authorization)
}

pub(crate) fn is_chat_database(database: &str) -> bool {
    database == "session/session.db" || discover::is_message_shard(database)
}

pub(crate) fn verify_wechat_backup_read(
    account: &str,
    expected_database: Option<&str>,
    outcomes: &[DecryptOutcome],
    check: Option<&mut Check>,
) -> Result<WechatAttachmentIndexRead, WechatBackupReadError> {
    let result = backup_read_result(account, expected_database, outcomes);
    let (result, blocker) = match result {
        Ok(index) => (Ok(index), None),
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
) -> Result<WechatAttachmentIndexRead, (WechatBackupReadError, Blocker)> {
    let required = || {
        outcomes
            .iter()
            .filter(|o| !o.rel.starts_with("head_image/") && o.rel != resource_recovery::DATABASE)
    };
    if outcomes.iter().any(|o| o.account != account) {
        return Err((
            WechatBackupReadError::new(expected_database, RecoveryKind::Read),
            Blocker::UnexpectedAccount,
        ));
    }
    if let Some(database) = expected_database
        .filter(|database| !database.is_empty() && *database != resource_recovery::DATABASE)
    {
        let Some(previous) = required().find(|o| o.rel == database) else {
            let mut error = WechatBackupReadError::new(Some(database), RecoveryKind::TemporaryFile);
            error.detail = "上次读取失败的微信数据库暂未找到。";
            return Err((
                error,
                Blocker::PreviousDatabaseMissing {
                    database: Database::classify(database),
                },
            ));
        };
        // Another failure must not displace a required database that has yet to recover.
        if !previous.readable() {
            return Err((
                WechatBackupReadError::from_outcome(previous),
                Blocker::unreadable(previous),
            ));
        }
    }
    if let Some(failure) = required().find(|o| !o.readable() && o.status != "no-key") {
        return Err((
            WechatBackupReadError::from_outcome(failure),
            Blocker::unreadable(failure),
        ));
    }
    let has_session = required().any(|o| o.rel == "session/session.db");
    if !has_session || !required().any(|o| discover::is_message_shard(&o.rel)) {
        return Err((
            WechatBackupReadError::new(
                (!has_session).then_some("session/session.db"),
                RecoveryKind::TemporaryFile,
            ),
            Blocker::RequiredDatabaseMissing,
        ));
    }
    if let Some(failure) = required().find(|o| o.status == "no-key") {
        return Err((
            WechatBackupReadError::from_outcome(failure),
            Blocker::unreadable(failure),
        ));
    }
    Ok(
        match outcomes
            .iter()
            .find(|o| o.rel == resource_recovery::DATABASE)
        {
            Some(outcome) if outcome.readable() => WechatAttachmentIndexRead::Readable,
            Some(outcome) => WechatAttachmentIndexRead::Unreadable(
                WechatBackupReadError::from_outcome(outcome).reason,
            ),
            None if expected_database == Some(resource_recovery::DATABASE) => {
                WechatAttachmentIndexRead::Unreadable(RecoveryKind::TemporaryFile)
            }
            None => WechatAttachmentIndexRead::NotFound,
        },
    )
}

pub(crate) fn wechat_backup_needs_keys(account: &str, source: &config_runtime::Source) -> bool {
    recovery_reason(account, source) == Some(RecoveryKind::Authorization)
}

pub(crate) fn recovery_reason(
    account: &str,
    source: &config_runtime::Source,
) -> Option<RecoveryKind> {
    let failure = source.wechat_key_failure.as_ref()?;
    if whatsapp::is_account(account) {
        return None;
    }
    Some(match failure.reason {
        Some(RecoveryKind::Authorization) if !failure.confirmed => RecoveryKind::PersistentAuth,
        Some(reason) => reason,
        None => RecoveryKind::PersistentAuth,
    })
}

pub(crate) const RECOVERY_REVIEW: u32 = 2;
const ATTACHMENT_PAUSE_REVIEW: u32 = 3;

pub(crate) fn legacy_review_due(account: &str, source: &config_runtime::Source) -> bool {
    !whatsapp::is_account(account)
        && source.wechat_key_failure.as_ref().is_some_and(|failure| {
            source.recovery_review < RECOVERY_REVIEW
                || (failure.database == resource_recovery::DATABASE
                    && source.recovery_review < ATTACHMENT_PAUSE_REVIEW)
        })
}

/// Separate a file that is still being replaced from a key that cannot be recovered.
pub(crate) fn classify_recovery(failure: Option<ReadFailure>) -> RecoveryKind {
    use resource_recovery::RecoveryReject;
    match failure {
        Some(ReadFailure::FileMissing | ReadFailure::SourceChanged | ReadFailure::ShortRead) => {
            RecoveryKind::TemporaryFile
        }
        Some(ReadFailure::PermissionDenied) => RecoveryKind::Permission,
        Some(
            ReadFailure::ReadIo
            | ReadFailure::InvalidHeader
            | ReadFailure::SnapshotIo
            | ReadFailure::Wal
            | ReadFailure::RecoveryKeyWrite,
        ) => RecoveryKind::Read,
        Some(ReadFailure::RecoveryKeyChanged) => RecoveryKind::Concurrent,
        Some(ReadFailure::PageOneAuth {
            recovery: Some(reason),
            ..
        }) => match reason {
            RecoveryReject::AuthorizationPermission | RecoveryReject::AuthorizationOwner => {
                RecoveryKind::Permission
            }
            RecoveryReject::AuthorizationUnreadable => RecoveryKind::Read,
            RecoveryReject::UnsupportedPlatform => RecoveryKind::PersistentAuth,
            _ => RecoveryKind::Authorization,
        },
        Some(ReadFailure::KeyMissing | ReadFailure::KeyInvalid) => RecoveryKind::Authorization,
        Some(
            ReadFailure::PageOneAuth { recovery: None, .. }
            | ReadFailure::PageAuth
            | ReadFailure::Decrypt,
        )
        | None => RecoveryKind::PersistentAuth,
    }
}

pub(crate) fn recovery_detail(kind: RecoveryKind) -> &'static str {
    match kind {
        RecoveryKind::Authorization => "微信数据库认证失败，需要更新有效授权后才能继续完整备份。",
        RecoveryKind::PersistentAuth => "微信数据库未通过校验，暂未确认是否需要更新密钥。",
        RecoveryKind::Concurrent => "微信备份状态正在变化。",
        RecoveryKind::TemporaryFile => "微信数据文件暂不可读，请稍后重新检查。",
        RecoveryKind::Permission => "无法访问微信数据，请检查读取权限。",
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
        .is_some_and(|at| at <= now)
}

pub(crate) fn recovery_due_for_input(
    account: &str,
    source: &config_runtime::Source,
    input: &str,
    now: chrono::DateTime<chrono::Utc>,
    clock: Instant,
) -> bool {
    let scheduled = recovery_check_due(account, source, now);
    let Some(checked) = source
        .wechat_key_failure
        .as_ref()
        .and_then(|failure| failure.checked_input.as_deref())
    else {
        return scheduled;
    };
    let replacement = changed_input_due(account, checked, input, clock);
    if checked == input || source.recovery_requested || legacy_review_due(account, source) {
        scheduled
    } else {
        replacement
    }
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
        if source.wechat_key_failure.is_some() {
            wait = wait.min(IDENTITY_POLL);
            if recovery_checking(account) {
                wait = wait.min(Duration::from_secs(5));
            }
        }
        let Some(at) = source
            .retry_after
            .as_deref()
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        else {
            continue;
        };
        let remaining = at.signed_duration_since(now);
        if remaining > chrono::Duration::zero() {
            let millis = remaining.num_milliseconds().clamp(1_000, 30_000) as u64;
            wait = wait.min(Duration::from_millis(millis));
        }
    }
    wait
}

pub(crate) fn recovery_phase(account: &str, source: &config_runtime::Source) -> &'static str {
    if source.wechat_key_failure.is_some() && recovery_checking(account) {
        return "checking";
    }
    if source.recovery_requested {
        return "submitted";
    }
    if source.wechat_key_failure.is_some() {
        return "failed";
    }
    if source.full_backup_resumed && source.recovery_job_id.is_some() {
        return "backup_succeeded";
    }
    if source.key_recovery_pending || source.recovery_hold {
        return "recovered";
    }
    "idle"
}

/// Only the batch planned after this recovery can confirm that backup resumed.
pub(crate) fn note_confirmed_backup(
    source: &mut config_runtime::Source,
    job_id: &str,
    ingested_messages: i64,
) {
    if source.recovery_hold
        && source.wechat_key_failure.is_none()
        && source.recovery_job_id.as_deref() == Some(job_id)
        && ingested_messages > 0
    {
        source.recovery_hold = false;
        source.full_backup_resumed = true;
    }
}

fn activity() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<String>> {
    static ACTIVE: Mutex<std::collections::BTreeSet<String>> =
        Mutex::new(std::collections::BTreeSet::new());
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

/// The retry button ends the wait without clearing a confirmed pause.
pub(crate) fn request_user_retry(source: &mut config_runtime::Source) -> Result<(), String> {
    if source.wechat_key_failure.is_none() {
        return Err("当前没有等待恢复的微信备份。".into());
    }
    source.recovery_requested = true;
    Ok(())
}

/// Compare against the last *checked* input, including across restarts.
pub(crate) fn changed_input_due(account: &str, checked: &str, current: &str, now: Instant) -> bool {
    static CHANGES: Mutex<BTreeMap<String, (String, Instant)>> = Mutex::new(BTreeMap::new());
    let mut changes = CHANGES.lock().unwrap_or_else(|error| error.into_inner());
    if checked == current {
        changes.remove(account);
        return false;
    }
    match changes.get(account) {
        Some((seen, since)) if seen == current => {
            now.saturating_duration_since(*since) >= REPLACEMENT_DEBOUNCE
        }
        _ => {
            changes.insert(account.into(), (current.into(), now));
            false
        }
    }
}

fn file_identity(metadata: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    }
    #[cfg(not(unix))]
    {
        (
            0,
            metadata
                .created()
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |elapsed| elapsed.as_nanos() as u64),
        )
    }
}

fn authorization_observation(path: &Path) -> String {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => return format!("{:?}", error.kind()),
    };
    #[cfg(unix)]
    let access = {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.mode(),
            metadata.uid(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    #[cfg(not(unix))]
    let access = metadata.permissions().readonly();
    format!(
        "{:?}:{:?}:{access:?}",
        file_identity(&metadata),
        metadata.modified().ok()
    )
}

// shortcut: ordinary writes do not wake recovery; an unobservable in-place change needs an explicit recheck.
pub(crate) fn recovery_input(
    account_id: &str,
    account: Option<&discover::Account>,
    database: &str,
    store: &keys::KeyStore,
    key_status: keys::LoadStatus,
    authorization_path: &Path,
) -> String {
    let file = account
        .and_then(|account| account.dbs.iter().find(|db| db.rel == database))
        .map(|db| {
            let identity = std::fs::metadata(&db.path)
                .map(|metadata| {
                    #[cfg(unix)]
                    let access = {
                        use std::os::unix::fs::MetadataExt;
                        (metadata.mode(), metadata.uid())
                    };
                    #[cfg(not(unix))]
                    let access = metadata.permissions().readonly();
                    (file_identity(&metadata), access)
                })
                .map_err(|error| error.kind());
            let whole_pages = db.size >= crypto::PAGE_SIZE as u64
                && (!db.encrypted || db.size % crypto::PAGE_SIZE as u64 == 0);
            (&db.path, identity, &db.salt, db.encrypted, whole_pages)
        });
    let has_shard = database.is_empty()
        && account.is_some_and(|account| {
            account
                .dbs
                .iter()
                .any(|db| discover::is_message_shard(&db.rel))
        });
    let key_revision = keys::lookup(store, account_id, database)
        .map(|entry| entry.revision.as_deref().unwrap_or(&entry.verified_at));
    let authorization = (database == resource_recovery::DATABASE)
        .then(|| authorization_observation(authorization_path));
    // Persist only a comparison value, never the key, salt or path.
    hex::encode(Sha256::digest(format!(
        "{file:?}:{has_shard}:{key_status:?}:{key_revision:?}:{authorization:?}"
    )))
}

pub(crate) fn retry_delay_seconds(failures: u32) -> Option<i64> {
    [5, 15, 60].get(failures as usize).copied()
}

pub(crate) fn save_check_failure(
    source: &mut config_runtime::Source,
    issue: &WechatBackupReadError,
    checked_input: Option<String>,
    now: chrono::DateTime<chrono::Utc>,
) {
    let database = issue.database.as_deref().unwrap_or_default();
    // Different errors on the same input share one retry budget.
    let same = source.recovery_review >= RECOVERY_REVIEW
        && source.wechat_key_failure.as_ref().is_some_and(|previous| {
            previous.database == database
                && !previous.interrupted
                && previous
                    .checked_input
                    .as_ref()
                    .is_none_or(|input| Some(input) == checked_input.as_ref())
        });
    let confirmed = issue.reason == RecoveryKind::Authorization && checked_input.is_some();
    let wait_for_change =
        confirmed || (issue.reason == RecoveryKind::Permission && checked_input.is_some());
    source.failures = if same {
        source.failures.saturating_add(1)
    } else {
        0
    };
    source.retry_after = if wait_for_change {
        None
    } else {
        retry_delay_seconds(source.failures)
            .map(|delay| (now + chrono::Duration::seconds(delay)).to_rfc3339())
    };
    source.wechat_key_failure = Some(config_runtime::WechatKeyFailure {
        database: database.into(),
        reason: Some(issue.reason),
        checked_input,
        confirmed,
        interrupted: false,
        authorization_required: issue.reason == RecoveryKind::Authorization,
    });
    source.key_recovery_pending = false;
    source.recovery_requested = false;
    source.recovery_hold = false;
    source.full_backup_resumed = false;
    source.recovery_job_id = None;
    source.recovery_review = ATTACHMENT_PAUSE_REVIEW;
    source.last_error = Some(issue.detail.into());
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
        || !config_runtime::database_check_allowed(value, owner)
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
    request: u64,
) -> Result<WechatBackupRecovery, String> {
    if !recovery_request_is(&owner.account_id, request) {
        return Ok(WechatBackupRecovery::Unchanged);
    }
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
        if !recovery_request_is(&owner.account_id, request) {
            return Ok(());
        }
        let Some(failure) = pending_wechat_key_failure(data, value, owner) else {
            return Ok(());
        };
        let index = match verify_wechat_backup_read(
            &owner.account_id,
            Some(&failure.database),
            outcomes,
            check.as_deref_mut(),
        ) {
            Ok(index) => index,
            Err(error) => {
                recovery = WechatBackupRecovery::Blocked(error);
                return Ok(());
            }
        };
        let source = value
            .runtime
            .sources
            .get_mut(&owner.account_id)
            .ok_or("来源已移除。")?;
        source.wechat_key_failure = None;
        source.wechat_attachment_index = Some(index);
        source.key_recovery_pending = true;
        source.recovery_requested = false;
        source.recovery_hold = true;
        source.full_backup_resumed = false;
        source.recovery_job_id = None;
        source.recovery_review = RECOVERY_REVIEW;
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration as RetryDuration, Utc};

    #[test]
    fn credential_and_database_versions_are_not_normal_message_writes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("synthetic.db");
        let authorization = temp.path().join("authorization-fixture");
        let file = std::fs::File::create(&path).unwrap();
        let database = resource_recovery::DATABASE;
        let mut account = discover::Account {
            id: "fixture".into(),
            dir: String::new(),
            db_count: 1,
            encrypted_count: 1,
            total_bytes: crypto::PAGE_SIZE as u64,
            modified_at: None,
            dbs: vec![discover::DbFile {
                rel: database.into(),
                path: path.to_string_lossy().into_owned(),
                size: crypto::PAGE_SIZE as u64,
                encrypted: true,
                salt: Some("fixture-a".into()),
                has_wal: false,
            }],
        };
        file.set_len(account.dbs[0].size).unwrap();
        let mut store = keys::KeyStore::default();
        let input = |account: &discover::Account, store: &keys::KeyStore| {
            recovery_input(
                &account.id,
                Some(account),
                database,
                store,
                keys::LoadStatus::Loaded,
                &authorization,
            )
        };
        let first = input(&account, &store);
        account.dbs[0].size *= 2;
        file.set_len(account.dbs[0].size).unwrap();
        account.dbs[0].has_wal = true;
        assert_eq!(input(&account, &store), first);
        account.dbs[0].salt = Some("fixture-b".into());
        let resalted = input(&account, &store);
        assert_ne!(resalted, first);
        keys::store_key(
            &mut store,
            "another-account",
            database,
            &[1; 32],
            &[2; 16],
            "fixture",
        );
        assert_eq!(input(&account, &store), resalted);
        keys::store_key(
            &mut store,
            &account.id,
            database,
            &[1; 32],
            &[2; 16],
            "fixture",
        );
        let imported = input(&account, &store);
        assert_ne!(imported, resalted);
        std::fs::write(&authorization, "synthetic input").unwrap();
        assert_ne!(input(&account, &store), imported);
    }

    #[test]
    fn temporary_attempts_are_bounded_and_manual_check_does_not_restart_them() {
        let now = Utc::now();
        let mut source = config_runtime::Source {
            failures: 62,
            wechat_key_failure: Some(config_runtime::WechatKeyFailure {
                database: resource_recovery::DATABASE.into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let issue = WechatBackupReadError::new(
            Some(resource_recovery::DATABASE),
            RecoveryKind::TemporaryFile,
        );
        for (reason, delay) in [
            (RecoveryKind::TemporaryFile, Some(5)),
            (RecoveryKind::Read, Some(15)),
            (RecoveryKind::Concurrent, Some(60)),
            (RecoveryKind::TemporaryFile, None),
        ] {
            let check = WechatBackupReadError::new(Some(resource_recovery::DATABASE), reason);
            save_check_failure(&mut source, &check, Some("unchanged".into()), now);
            assert_eq!(recovery_reason("fixture", &source), Some(reason));
            assert_eq!(
                source.retry_after,
                delay.map(|seconds| (now + RetryDuration::seconds(seconds)).to_rfc3339()),
                "the legacy backoff is replaced once; changing the error does not restart it",
            );
        }
        let mut restarted: config_runtime::Source =
            serde_json::from_value(serde_json::to_value(source).unwrap()).unwrap();
        assert!(!recovery_check_due(
            "fixture",
            &restarted,
            now + RetryDuration::hours(1)
        ));
        request_user_retry(&mut restarted).unwrap();
        assert!(recovery_check_due("fixture", &restarted, now));
        save_check_failure(&mut restarted, &issue, Some("unchanged".into()), now);
        assert!(!recovery_check_due(
            "fixture",
            &restarted,
            now + RetryDuration::hours(1)
        ));
        assert_eq!(recovery_phase("fixture", &restarted), "failed");
        assert!(!wechat_backup_needs_keys("fixture", &restarted));

        save_check_failure(&mut restarted, &issue, Some("new-input".into()), now);
        assert_eq!(restarted.failures, 0);
        assert_eq!(
            restarted.retry_after,
            Some((now + RetryDuration::seconds(5)).to_rfc3339())
        );
        let auth = WechatBackupReadError::new(
            Some(resource_recovery::DATABASE),
            RecoveryKind::Authorization,
        );
        save_check_failure(&mut restarted, &auth, Some("new-input".into()), now);
        assert!(wechat_backup_needs_keys("fixture", &restarted));
        assert!(!recovery_check_due(
            "fixture",
            &restarted,
            now + RetryDuration::hours(1)
        ));
    }

    #[test]
    fn a_replaced_input_must_settle_even_if_a_retry_timer_has_expired() {
        let account = "fixture-recovery-schedule";
        let now = Utc::now();
        let clock = Instant::now();
        let expired = now + RetryDuration::hours(1);
        let mut source = config_runtime::Source::default();
        let issue = WechatBackupReadError::new(
            Some(resource_recovery::DATABASE),
            RecoveryKind::TemporaryFile,
        );
        save_check_failure(&mut source, &issue, Some("previous".into()), now);
        assert!(recovery_due_for_input(
            account, &source, "previous", expired, clock
        ));
        assert!(!recovery_due_for_input(
            account,
            &source,
            "replacement",
            expired,
            clock
        ));
        assert!(!recovery_due_for_input(
            account,
            &source,
            "replacement",
            expired,
            clock + Duration::from_secs(14)
        ));
        assert!(recovery_due_for_input(
            account,
            &source,
            "replacement",
            expired,
            clock + Duration::from_secs(15)
        ));

        let auth = WechatBackupReadError::new(
            Some(resource_recovery::DATABASE),
            RecoveryKind::Authorization,
        );
        save_check_failure(&mut source, &auth, Some("replacement".into()), expired);
        let mut restarted: config_runtime::Source =
            serde_json::from_value(serde_json::to_value(&source).unwrap()).unwrap();
        assert!(!recovery_due_for_input(
            account,
            &restarted,
            "replacement",
            expired + RetryDuration::hours(3),
            clock
        ));
        assert!(!recovery_due_for_input(
            account,
            &restarted,
            "new-authorization",
            expired,
            clock
        ));
        request_user_retry(&mut restarted).unwrap();
        assert!(recovery_due_for_input(
            account,
            &restarted,
            "new-authorization",
            expired,
            clock
        ));
    }
}
