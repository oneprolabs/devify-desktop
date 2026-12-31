//! Durable, ordered configuration outbox. Bodies are immutable once enqueued.
use crate::{
    desktop_credentials,
    settings::{AppSettings, UploadOwner},
};
use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, HashSet}, path::Path};

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Runtime {
    pub active_profile: Option<String>,
    pub profiles: BTreeMap<String, Profile>,
    pub paused: bool,
    pub logout_pending: bool,
    pub sources: BTreeMap<String, Source>,
    pub pending: Vec<Mutation>,
    pub(crate) staging: BTreeMap<String, crate::config_transport::Staging>,
    pub blocked: BTreeMap<String, String>,
    /// Abandoned multipart IDs must be cancelled by their immutable owner.
    pub(crate) cancelled_staging: BTreeMap<String, UploadOwner>,
    /// Retry deadlines survive restarts for both pending and cancellation IDs.
    pub(crate) config_retry_until: BTreeMap<String, i64>,
    pub last_error: Option<String>,
    pub last_cleanup: Option<String>,
}
impl Runtime {
    /// FIFO within each immutable owner; another account remains independent.
    pub(crate) fn next_pending(
        &self,
        now: i64,
        eligible: impl Fn(&UploadOwner) -> bool,
    ) -> Option<&Mutation> {
        self.pending.iter().find(|mutation| {
            eligible(&mutation.owner)
                && !self
                    .cancelled_staging
                    .values()
                    .any(|owner| same_principal(owner, &mutation.owner))
                && self
                    .pending
                    .iter()
                    .find(|first| same_principal(&first.owner, &mutation.owner))
                    .is_some_and(|first| first.id() == mutation.id())
                && self
                    .config_retry_until
                    .get(mutation.id())
                    .is_none_or(|until| *until <= now)
        })
    }
}

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Source {
    pub owner: Option<UploadOwner>,
    pub draft: bool,
    pub backup_enabled: Option<bool>,
    pub completed: bool,
    pub wizard_step: Option<String>,
    pub acknowledged: Option<serde_json::Value>,
    pub active: Option<serde_json::Value>,
    pub confirmed_revision: u64,
    /// A target known to have accepted, or attempted, protected config must
    /// never downgrade to an unversioned writer after a service rollback.
    pub(crate) protected_config: bool,
    /// Backpressure from the server is distinct from local recovery backoff.
    pub(crate) upload_retry_until: i64,
    pub last_run_at: Option<String>,
    pub last_full_scan_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_backup_confirmed_at: Option<String>,
    pub key_recovery_pending: bool,
    pub wechat_key_failure: Option<WechatKeyFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) wechat_attachment_index: Option<WechatAttachmentIndexRead>,
    /// Pauses saved before classified recovery get one review, then follow retry_after.
    #[serde(default)]
    pub recovery_review: u32,
    /// The user asked for a database check that must not wait for the upload window.
    #[serde(default)]
    pub recovery_requested: bool,
    /// Databases are readable again. This is not a completed backup.
    #[serde(default)]
    pub recovery_hold: bool,
    /// The server parsed messages in the backup queued after recovery.
    #[serde(default)]
    pub full_backup_resumed: bool,
    pub recovery_job_id: Option<String>,
    pub scan_index: usize,
    pub scan_remaining: usize,
    pub retry_after: Option<String>,
    pub failures: u32,
    pub last_error: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WechatKeyFailure {
    pub database: String,
    pub confirmed: bool,
    #[serde(default)]
    pub interrupted: bool,
    /// The saved key cannot open this database until authorization is updated.
    #[serde(default)]
    pub authorization_required: bool,
    #[serde(default)]
    pub reason: Option<WechatRecoveryReason>,
    #[serde(default)]
    pub checked_input: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WechatRecoveryReason {
    TemporaryFile,
    Read,
    Concurrent,
    PersistentAuth,
    Authorization,
    Permission,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WechatAttachmentIndexRead {
    NotFound,
    Readable,
    Unreadable(WechatRecoveryReason),
}

impl WechatAttachmentIndexRead {
    pub(crate) fn issue(self) -> Option<WechatRecoveryReason> {
        match self {
            Self::Unreadable(reason) => Some(reason),
            _ => None,
        }
    }
}

pub(crate) fn wechat_attachment_index(
    value: &AppSettings,
    owner: &UploadOwner,
) -> Option<WechatAttachmentIndexRead> {
    let source = value.runtime.sources.get(&owner.account_id)?;
    source
        .owner
        .as_ref()
        .filter(|old| same_principal(old, owner))?;
    if let Some(failure) = source
        .wechat_key_failure
        .as_ref()
        .filter(|failure| failure.database == crate::wechat::resource_recovery::DATABASE)
    {
        // Jobs prepared before the old source pause is reviewed must not use its stale index.
        return Some(WechatAttachmentIndexRead::Unreadable(
            failure
                .reason
                .unwrap_or(WechatRecoveryReason::PersistentAuth),
        ));
    }
    source.wechat_attachment_index
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Mutation {
    pub owner: UploadOwner,
    pub body: serde_json::Value,
}

/// Legacy clients stored two switches. Reading either disabled value must keep
/// backup off; only an explicit user edit enables it and repairs both fields.
pub fn backup_enabled(value: &AppSettings) -> bool {
    value.sync.enabled && !value.runtime.paused
}

pub fn set_backup_enabled(value: &mut AppSettings, enabled: bool) {
    value.sync.enabled = enabled;
    value.runtime.paused = !enabled;
}

pub fn enqueue_current_sources(
    data: &Path,
    value: &mut AppSettings,
    allow_restriction_overflow: bool,
) -> Result<(), String> {
    let accounts: std::collections::BTreeSet<_> = value
        .chat
        .allowed_usernames
        .keys()
        .chain(value.runtime.sources.keys())
        .cloned()
        .collect();
    for account in accounts {
        if let Ok(owner) = local_owner(data, value, &account) {
            if value
                .runtime
                .sources
                .get(&account)
                .and_then(|s| s.owner.as_ref())
                .is_none_or(|old| same_principal(old, &owner))
            {
                enqueue_with_restriction_reserve(value, owner, allow_restriction_overflow)?;
            }
        }
    }
    Ok(())
}

pub fn payload(value: &AppSettings, account: &str, draft: bool) -> serde_json::Value {
    let names = value
        .chat
        .allowed_usernames
        .get(account)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut seen = HashSet::with_capacity(names.len());
    let names: Vec<_> = names.iter().filter(|name| seen.insert(name.as_str())).collect();
    let ranges: BTreeMap<_, _> = value
        .chat
        .initial_ranges
        .get(account)
        .into_iter()
        .flat_map(|r| r.iter())
        .filter(|(name, _)| seen.contains(name.as_str()))
        .collect();
    let enabled = value
        .runtime
        .sources
        .get(account)
        .is_none_or(|s| s.backup_enabled != Some(false))
        && backup_enabled(value)
        && if crate::whatsapp::is_account(account) {
            value.connectors.whatsapp_enabled
        } else {
            value.connectors.wechat_enabled
        };
    serde_json::json!({"setup_state":if draft {"draft"} else {"completed"}, "enabled":enabled,
        "usernames":names,"initial_ranges":ranges,"sync_interval_seconds":value.chat.sync_interval_seconds,"backup":value.backup})
}

pub fn local_owner(data: &Path, value: &AppSettings, account: &str) -> Result<UploadOwner, String> {
    let base_url = value.devify.resolved_base_url()?;
    let credentials = desktop_credentials::load(data, &base_url)?;
    let user_id = crate::access_token_claim(&credentials.access, "user_id")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .ok_or("请先登录。")?;
    let device_id = crate::cloud_retry_device_id(&value.devify.device_id, &credentials.access)?;
    Ok(UploadOwner {
        base_url,
        user_id,
        device_id,
        space_id: value
            .devify
            .active_space_id
            .clone()
            .ok_or("请先选择空间。")?,
        account_id: account.into(),
    })
}

pub fn same_principal(a: &UploadOwner, b: &UploadOwner) -> bool {
    a.user_id == b.user_id
        && a.device_id == b.device_id
        && a.space_id == b.space_id
        && a.account_id == b.account_id
        && crate::settings::same_service_url(&a.base_url, &b.base_url)
}

pub fn enqueue(value: &mut AppSettings, owner: UploadOwner) -> Result<(), String> {
    enqueue_with_restriction_reserve(value, owner, false)
}

fn enqueue_with_restriction_reserve(
    value: &mut AppSettings,
    owner: UploadOwner,
    allow_restriction_overflow: bool,
) -> Result<(), String> {
    let account = owner.account_id.clone();
    let source = value.runtime.sources.entry(account.clone()).or_default();
    if source
        .owner
        .as_ref()
        .is_some_and(|old| !same_principal(old, &owner))
    {
        return Err("该来源属于另一个登录账号，请重新完成连接向导。".into());
    }
    source.owner = Some(owner.clone());
    // A legacy source needs an explicit completed wizard unless it already has a
    // verified progress owner. Merely viewing settings cannot activate uploads.
    if !source.completed && !source.draft {
        source.completed = value
            .sync
            .owners
            .get(&account)
            .is_some_and(|old| same_principal(old, &owner))
            || value.upload_queue.iter().any(|j| {
                j.owner
                    .as_ref()
                    .is_some_and(|old| same_principal(old, &owner))
            });
        source.draft = !source.completed;
    }
    let draft = source.draft;
    let desired = payload(value, &account, draft);
    // An explicit replacement abandons terminal or multipart mutations. An
    // in-flight/ambiguous inline write must retain its original body and ID.
    // If there is no frozen send plan, the mutation has never been sent.
    let superseded: Vec<_> = value
        .runtime
        .pending
        .iter()
        .filter(|m| same_principal(&m.owner, &owner))
        .filter(|m| {
            value.runtime.blocked.contains_key(m.id())
                || (m.body["payload"] != desired
                    && value
                        .runtime
                        .staging
                        .get(m.id())
                        .is_some_and(|plan| plan.is_multipart()))
                || (allow_restriction_overflow
                    && m.body["payload"] != desired
                    && !value.runtime.staging.contains_key(m.id()))
        })
        .map(|m| m.id().to_owned())
        .collect();
    let explicit_replacement = superseded.iter().any(|id| {
        value.runtime.blocked.contains_key(id)
            || value.runtime.cancelled_staging.contains_key(id)
            || value
                .runtime
                .staging
                .get(id)
                .is_some_and(|plan| plan.is_multipart())
    });
    for id in superseded {
        abandon_mutation(value, &id, true);
    }
    let last = value
        .runtime
        .pending
        .iter()
        .rev()
        .find(|m| same_principal(&m.owner, &owner) && !value.runtime.blocked.contains_key(m.id()))
        .map(|m| &m.body["payload"])
        .or_else(|| {
            value
                .runtime
                .sources
                .get(&account)
                .and_then(|s| s.acknowledged.as_ref())
        });
    // A superseded stage may have committed just before its cancellation.
    // Even if the earlier acknowledged payload equals this new intent, send
    // a fresh revision after the cancellation receipt has been reconciled.
    if last == Some(&desired) && !explicit_replacement {
        return Ok(());
    }
    // The 128-entry limit applies to normal edits. Revocation must fit: at
    // most one unfrozen restrictive replacement per source is retained, even
    // while offline. Preserve previously sent inline mutations for safe replay.
    if value.runtime.pending.len() >= 128 && !allow_restriction_overflow {
        return Err("待提交的设置较多，请恢复连接后重试。".into());
    }
    let mut nonce = [0u8; 16];
    getrandom::getrandom(&mut nonce).map_err(|_| "无法生成配置提交标识。")?;
    let mutation_id = hex::encode(nonce);
    let body = envelope(&owner.device_id, &account, &mutation_id, value.settings_revision.saturating_add(1), desired);
    value.runtime.pending.push(Mutation { owner, body });
    Ok(())
}

/// A committed receipt is not a cancellation receipt. Only abandon operations
/// that were superseded or terminal, never transient network/rate failures.
pub(crate) fn abandon_mutation(value: &mut AppSettings, id: &str, remove: bool) {
    if let Some(mutation) = value.runtime.pending.iter().find(|m| m.id() == id) {
        if value
            .runtime
            .staging
            .remove(id)
            .is_some_and(|plan| plan.is_multipart())
        {
            value
                .runtime
                .cancelled_staging
                .insert(id.to_owned(), mutation.owner.clone());
            value.runtime.config_retry_until.remove(id);
        }
    }
    if !value.runtime.cancelled_staging.contains_key(id) {
        value.runtime.config_retry_until.remove(id);
    }
    if remove {
        value.runtime.pending.retain(|m| m.id() != id);
        value.runtime.blocked.remove(id);
    }
}

pub(crate) fn protected_config(value: &AppSettings, owner: &UploadOwner) -> bool {
    value
        .runtime
        .sources
        .get(&owner.account_id)
        .filter(|source| {
            source
                .owner
                .as_ref()
                .is_some_and(|old| same_principal(old, owner))
        })
        .is_some_and(|source| {
            source.protected_config
                || [&source.acknowledged, &source.active]
                    .into_iter()
                    .flatten()
                    .any(|payload| {
                        payload["usernames"]
                            .as_array()
                            .is_some_and(|rows| rows.len() > 1000)
                            || serde_json::to_vec(payload)
                                .is_ok_and(|bytes| bytes.len() > 2 * 1024 * 1024)
                    })
        })
        || value
            .runtime
            .pending
            .iter()
            .filter(|m| same_principal(&m.owner, owner))
            .any(|m| {
                value.runtime.staging.get(m.id()).is_some_and(|plan| {
                    plan.is_multipart()
                        || m.body["payload"]["usernames"]
                            .as_array()
                            .is_some_and(|rows| rows.len() > 1000)
                })
            })
}

impl Mutation {
    pub(crate) fn id(&self) -> &str {
        self.body["mutation_id"].as_str().unwrap_or_default()
    }
}

pub(crate) fn envelope(device: &str, account: &str, mutation: &str, revision: u64, payload: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"schema_version":1,"device_id":device,"mutation_id":mutation,
        "local_revision":revision,"target":{"platform":crate::expected_source_type(account),"source_account_id":account},"payload":payload})
}

fn confirmed<'a>(value: &'a AppSettings, owner: &UploadOwner) -> Option<&'a serde_json::Value> {
    let source = value.runtime.sources.get(&owner.account_id)?;
    if !source.completed || source.draft || !source.owner.as_ref().is_some_and(|old| same_principal(old, owner)) {
        return None;
    }
    source.active.as_ref().or_else(|| source.acknowledged.as_ref()
        .filter(|body| body["setup_state"] == "completed"))
}

fn range_confirmed(value: &AppSettings, account: &str, active: &serde_json::Value, name: &str) -> bool {
    match (value.chat.initial_ranges.get(account).and_then(|ranges| ranges.get(name)), active["initial_ranges"].get(name)) {
        (None, None) => true,
        (Some(local), Some(remote)) => remote["since"].as_i64() == local.since
            && remote["until"].as_i64() == local.until,
        _ => false,
    }
}

/// A local removal takes effect at once. Both consent and first-history dates must
/// already be confirmed before a conversation enters a new batch.
pub(crate) fn upload_names<'a>(value: &'a AppSettings, owner: &'a UploadOwner) -> impl Iterator<Item = &'a String> {
    let active = confirmed(value, owner);
    let approved: HashSet<&str> = active.and_then(|body| body["usernames"].as_array())
        .into_iter().flatten().filter_map(serde_json::Value::as_str).collect();
    value.chat.allowed_usernames.get(&owner.account_id).into_iter().flatten().filter(move |name| {
        approved.contains(name.as_str()) && active.is_some_and(|body| range_confirmed(value, &owner.account_id, body, name))
    })
}

/// Scan the allowed roster once, allocating only the requested batch's IDs.
pub(crate) fn contains_all<'a>(
    approved: impl IntoIterator<Item = &'a str>,
    names: &[String],
) -> bool {
    let mut missing: HashSet<&str> = names.iter().map(String::as_str).collect();
    if missing.is_empty() {
        return true;
    }
    for name in approved {
        missing.remove(name);
        if missing.is_empty() {
            return true;
        }
    }
    false
}

pub(crate) fn upload_scope_confirmed(
    value: &AppSettings,
    owner: &UploadOwner,
    names: &[String],
) -> bool {
    let Some(active) = confirmed(value, owner) else {
        return false;
    };
    let Some(approved) = active["usernames"].as_array() else {
        return false;
    };
    names
        .iter()
        .all(|name| range_confirmed(value, &owner.account_id, active, name))
        && contains_all(approved.iter().filter_map(serde_json::Value::as_str), names)
}

/// A paused backup can still re-read databases. Uploads keep using `ready`.
pub fn database_check_allowed(value: &AppSettings, owner: &UploadOwner) -> bool {
    value
        .runtime
        .sources
        .get(&owner.account_id)
        .is_some_and(|source| {
            source.completed
                && !source.draft
                && source.backup_enabled != Some(false)
                && source
                    .owner
                    .as_ref()
                    .is_some_and(|old| same_principal(old, owner))
                && source.acknowledged.is_some()
        })
}

pub fn ready(value: &AppSettings, owner: &UploadOwner) -> bool {
    !value.runtime.paused
        && database_check_allowed(value, owner)
        && (crate::whatsapp::is_account(&owner.account_id)
            || value.runtime.sources[&owner.account_id].wechat_key_failure.is_none())
        && value
            .runtime
            .pending
            .iter()
            .filter(|m| same_principal(&m.owner, owner))
            .all(|m| confirmed(value, owner).is_some_and(|active| {
                ["setup_state", "enabled", "backup", "sync_interval_seconds"].iter()
                    .all(|field| m.body["payload"][field] == active[field])
            }))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn owner() -> UploadOwner {
        UploadOwner {
            base_url: "http://localhost".into(),
            user_id: 1,
            device_id: "d".into(),
            space_id: "s".into(),
            account_id: "a".into(),
        }
    }
    #[test]
    fn large_scope_membership_visits_the_roster_only_once() {
        use std::cell::Cell;
        let roster: Vec<_> = (0..30_000).map(|i| format!("chat-{i}")).collect();
        let selected = vec![
            roster[29_999].clone(),
            roster[20_000].clone(),
            roster[29_999].clone(),
        ];
        let visits = Cell::new(0);
        assert!(contains_all(
            roster.iter().map(|id| {
                visits.set(visits.get() + 1);
                id.as_str()
            }),
            &selected
        ));
        assert_eq!(visits.get(), 30_000);
        assert!(!contains_all(
            roster.iter().map(String::as_str),
            &["missing".into()]
        ));
    }
    #[test]
    fn delayed_and_cancelling_owners_do_not_block_unrelated_config() {
        let data = tempfile::tempdir().unwrap();
        let current = owner();
        let mut other = current.clone();
        other.user_id = 99;
        let mut v = AppSettings::default();
        for (owner, n) in [
            (current.clone(), 1),
            (current.clone(), 2),
            (other.clone(), 3),
        ] {
            v.runtime.pending.push(Mutation {
                body: envelope(
                    &owner.device_id,
                    &owner.account_id,
                    &format!("{n:032x}"),
                    n,
                    serde_json::json!({"enabled":false}),
                ),
                owner,
            });
        }
        let id = v.runtime.pending[0].id().to_owned();
        v.runtime.config_retry_until.insert(id.clone(), 200);
        crate::settings::save(data.path(), &v).unwrap();
        let mut reopened = crate::settings::load(data.path()).unwrap();
        assert_eq!(
            reopened.runtime.next_pending(199, |_| true).unwrap().owner,
            other
        );
        assert!(reopened
            .runtime
            .next_pending(199, |o| same_principal(o, &current))
            .is_none());
        assert_eq!(
            reopened.runtime.next_pending(200, |_| true).unwrap().id(),
            id
        );
        reopened
            .runtime
            .cancelled_staging
            .insert("tombstone".into(), current.clone());
        assert_eq!(
            reopened.runtime.next_pending(300, |_| true).unwrap().owner,
            other
        );
        assert!(reopened
            .runtime
            .next_pending(300, |o| same_principal(o, &current))
            .is_none());
    }

    #[test]
    fn restrictive_edits_fit_full_outbox_and_coalesce_without_touching_other_owners() {
        let data = tempfile::tempdir().unwrap();
        let mut v = AppSettings::default();
        let current = owner();
        v.chat
            .allowed_usernames
            .insert("a".into(), vec!["one".into(), "two".into(), "three".into()]);
        let active = payload(&v, "a", false);
        v.runtime.sources.insert(
            "a".into(),
            Source {
                owner: Some(current.clone()),
                completed: true,
                acknowledged: Some(active.clone()),
                active: Some(active),
                ..Default::default()
            },
        );
        let mut other = current.clone();
        other.user_id = 99;
        for n in 0..128 {
            v.runtime.pending.push(Mutation {
                owner: other.clone(),
                body: envelope(
                    &other.device_id,
                    &other.account_id,
                    &format!("{n:032x}"),
                    n,
                    serde_json::json!({"enabled":true}),
                ),
            });
        }
        let before = serde_json::to_value(&v.runtime.pending).unwrap();
        v.chat.allowed_usernames.get_mut("a").unwrap().pop();
        enqueue_with_restriction_reserve(&mut v, current.clone(), true).unwrap();
        assert_eq!(v.runtime.pending.len(), 129);
        let first = v.runtime.pending.last().unwrap().id().to_owned();
        v.chat.allowed_usernames.get_mut("a").unwrap().pop();
        enqueue_with_restriction_reserve(&mut v, current.clone(), true).unwrap();
        assert_eq!(v.runtime.pending.len(), 129);
        assert_ne!(v.runtime.pending.last().unwrap().id(), first);
        assert_eq!(
            serde_json::to_value(&v.runtime.pending[..128]).unwrap(),
            before
        );
        assert_eq!(
            upload_names(&v, &current).cloned().collect::<Vec<_>>(),
            ["one"]
        );
        crate::settings::save(data.path(), &v).unwrap();
        let reopened = crate::settings::load(data.path()).unwrap();
        assert_eq!(
            upload_names(&reopened, &current)
                .cloned()
                .collect::<Vec<_>>(),
            ["one"]
        );
        assert_eq!(reopened.runtime.pending.len(), 129);
    }

    #[test]
    fn draft_completion_has_new_key_and_frozen_body() {
        let mut v = AppSettings::default();
        v.runtime.sources.insert(
            "a".into(),
            Source {
                draft: true,
                ..Default::default()
            },
        );
        enqueue(&mut v, owner()).unwrap();
        let original = v.runtime.pending[0].body.clone();
        enqueue(&mut v, owner()).unwrap();
        assert_eq!(v.runtime.pending.len(), 1);
        let s = v.runtime.sources.get_mut("a").unwrap();
        s.draft = false;
        s.completed = true;
        enqueue(&mut v, owner()).unwrap();
        assert_eq!(v.runtime.pending.len(), 2);
        assert_eq!(v.runtime.pending[0].body, original);
        assert_ne!(
            v.runtime.pending[0].body["mutation_id"],
            v.runtime.pending[1].body["mutation_id"]
        );
        assert!(!ready(&v, &owner()));
        let mut other = owner();
        other.user_id = 2;
        assert!(enqueue(&mut v, other).is_err());
    }
}

/// User/source settings are a local profile, while task evidence remains globally
/// stored with its immutable owner. A new login never inherits another user's plan.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    active_account_id: String,
    chat: crate::settings::ChatPolicy,
    connectors: crate::settings::ConnectorSettings,
    keys: crate::settings::KeysSettings,
    sync: crate::settings::SyncSettings,
    backup: crate::settings::BackupSettings,
    sources: BTreeMap<String, Source>,
    paused: bool,
}
impl Profile {
    pub(crate) fn exceeds_legacy_limit(&self) -> bool {
        exceeds_legacy_selection(&self.chat, &self.sources)
            || self.sync.exceeds_legacy_progress_limit()
    }
    fn capture(s: &AppSettings) -> Self {
        Self {
            active_account_id: s.active_account_id.clone(),
            chat: s.chat.clone(),
            connectors: s.connectors.clone(),
            keys: s.keys.clone(),
            sync: s.sync.clone(),
            backup: s.backup.clone(),
            sources: s.runtime.sources.clone(),
            paused: s.runtime.paused,
        }
    }
    fn apply(self, s: &mut AppSettings) {
        s.active_account_id = self.active_account_id;
        s.chat = self.chat;
        s.connectors = self.connectors;
        s.keys = self.keys;
        s.sync = self.sync;
        s.backup = self.backup;
        s.runtime.sources = self.sources;
        s.runtime.paused = self.paused;
    }
}
pub(crate) fn exceeds_legacy_selection(
    chat: &crate::settings::ChatPolicy,
    sources: &BTreeMap<String, Source>,
) -> bool {
    chat.allowed_usernames
        .values()
        .any(|rows| rows.len() > 1000)
        || chat.initial_ranges.values().any(|rows| rows.len() > 1000)
        || sources.values().any(|source| {
            [&source.active, &source.acknowledged]
                .into_iter()
                .flatten()
                .any(|payload| {
                    payload["usernames"]
                        .as_array()
                        .is_some_and(|rows| rows.len() > 1000)
                })
        })
}

fn profile_identity(data: &Path, s: &AppSettings) -> Result<(String, Option<i64>), String> {
    use sha2::Digest;
    let base = s.devify.resolved_base_url()?;
    let user = desktop_credentials::load(data, &base)
        .ok()
        .and_then(|c| crate::access_token_claim(&c.access, "user_id"))
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|u| *u > 0);
    let key = hex::encode(sha2::Sha256::digest(
        format!(
            "{base}\0{user:?}\0{}",
            s.devify.active_space_id.as_deref().unwrap_or("")
        )
        .as_bytes(),
    ));
    Ok((key, user))
}

pub(crate) fn has_current_profile(data: &Path, settings: &AppSettings) -> Result<bool, String> {
    let (key, user) = profile_identity(data, settings)?;
    Ok(user.is_some() && settings.runtime.active_profile.as_deref() == Some(&key))
}

/// Also used inside the settings transaction when switching server or space.
/// The outgoing profile is archived before any incoming source can be enqueued.
pub fn activate_settings_profile(data: &Path, s: &mut AppSettings) -> Result<(), String> {
    let (key, user) = profile_identity(data, s)?;
    if s.runtime.active_profile.as_ref() == Some(&key) {
        return Ok(());
    }
    crate::abort_in_flight_uploads();
    let snapshot = Profile::capture(s);
    if let Some(old) = s.runtime.active_profile.clone() {
        s.runtime.profiles.insert(old, snapshot);
    } else {
        let known = user.is_some_and(|user| {
            s.sync
                .owners
                .values()
                .chain(s.upload_queue.iter().filter_map(|j| j.owner.as_ref()))
                .any(|o| {
                    o.user_id == user
                        && Some(&o.space_id) == s.devify.active_space_id.as_ref()
                        && crate::settings::same_service_url(&o.base_url, &s.devify.base_url)
                })
        });
        s.runtime.profiles.insert(
            if known {
                key.clone()
            } else {
                "legacy-unclaimed".into()
            },
            snapshot,
        );
    }
    let selected = s
        .runtime
        .profiles
        .get(&key)
        .cloned()
        .unwrap_or_else(|| Profile::capture(&AppSettings::default()));
    selected.apply(s);
    s.runtime.active_profile = Some(key);
    s.runtime.last_error = None;
    Ok(())
}

pub fn activate_profile(data: &Path) -> Result<AppSettings, String> {
    let current = crate::settings::load(data)?;
    let (key, user) = profile_identity(data, &current)?;
    // Only a verified JWT identity can adopt a login profile. Explicit settings
    // context switches handle the signed-out profile separately.
    if user.is_none() || current.devify.active_space_id.is_none() {
        return Ok(current);
    }
    if current.runtime.active_profile.as_ref() == Some(&key) {
        return Ok(current);
    }
    crate::settings::update(data, |s| activate_settings_profile(data, s))
}

/// Browsing keeps using the last completed configuration while a new draft or
/// an unacknowledged save is being edited. The scheduler remains stopped for it.
pub fn browse_names(value: &AppSettings, account: &str) -> Vec<String> {
    if let Some(source) = value.runtime.sources.get(account) {
        if let Some(active) = source.active.as_ref() {
            return active["usernames"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        if source.draft {
            return Vec::new();
        }
    }
    value
        .chat
        .allowed_usernames
        .get(account)
        .cloned()
        .unwrap_or_default()
}
