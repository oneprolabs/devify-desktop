//! The feedback projection must not contain database paths, IDs or raw errors.
use crate::{
    config_runtime::Source,
    wechat::{
        decrypt::{DecryptOutcome, ReadFailure},
        discover, keys,
    },
    whatsapp,
};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Serialize)]
pub(crate) struct PhaseCost {
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    process_cpu_ms: Option<u64>,
}

pub(crate) struct PhaseTimer {
    started: std::time::Instant,
    cpu_ms: Option<u64>,
}

impl PhaseTimer {
    pub(crate) fn start() -> Self {
        Self {
            started: std::time::Instant::now(),
            cpu_ms: process_cpu_ms(),
        }
    }

    pub(crate) fn finish(self) -> PhaseCost {
        PhaseCost {
            elapsed_ms: self.started.elapsed().as_millis() as u64,
            process_cpu_ms: process_cpu_ms()
                .zip(self.cpu_ms)
                .map(|(end, start)| end.saturating_sub(start)),
        }
    }
}

#[cfg(unix)]
fn process_cpu_ms() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // getrusage initializes the output on success. Include the backup worker threads.
    let usage = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
            return None;
        }
        usage.assume_init()
    };
    let millis = |time: libc::timeval| time.tv_sec as u64 * 1000 + time.tv_usec as u64 / 1000;
    Some(millis(usage.ru_utime) + millis(usage.ru_stime))
}

#[cfg(not(unix))]
fn process_cpu_ms() -> Option<u64> {
    None
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Trigger {
    Background,
    Refresh,
    KeyImport,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Skip {
    Disabled,
    ManualMode,
    SourceNotReady,
    Backoff,
    Network,
    Capability,
    PreviousBatch,
    NotDue,
}

#[derive(Default)]
pub(crate) struct Skips(HashMap<String, Skip>);

impl Skips {
    pub(crate) fn retain_sources(&mut self, sources: &std::collections::BTreeMap<String, Source>) {
        self.0.retain(|account, _| sources.contains_key(account));
    }

    pub(crate) fn record(
        &mut self,
        root: &Path,
        account: &str,
        reason: Skip,
        source: Option<&Source>,
    ) {
        if whatsapp::is_account(account) {
            use super::flow::{self, Outcome};
            let code = match reason {
                Skip::Disabled => "disabled",
                Skip::ManualMode => "manual_mode",
                Skip::SourceNotReady => "source_not_ready",
                Skip::Backoff => "backoff",
                Skip::Network => "network_policy",
                Skip::Capability => "capability_denied",
                Skip::PreviousBatch => "previous_batch",
                Skip::NotDue => "not_due",
            };
            flow::probe(
                root,
                "whatsapp_backup_schedule",
                "background",
                Outcome::Skipped,
                code,
            );
            return;
        }
        if self.0.get(account) == Some(&reason) {
            return;
        }
        self.0.insert(account.into(), reason);
        let mut check = Check::new(Trigger::Background);
        check.skipped = Some(reason);
        check.state_before = source.map(Retry::from);
        check.record(root);
    }

    pub(crate) fn executing(&mut self, account: &str) {
        self.0.remove(account);
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UploadOutcome {
    Submitted,
    Skipped,
    Failed,
}

#[derive(Serialize)]
struct Discovery {
    process_running: Option<bool>,
    accounts_found: usize,
    matched_accounts: usize,
    storage: discover::StorageState,
}

fn wechat_process_running() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        // Only inspect the process state. Never store a PID or command line.
        let status = std::process::Command::new("/usr/bin/pgrep")
            .args(["-x", "WeChat"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        match status.code()? {
            0 => Some(true),
            1 => Some(false),
            _ => None,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    PreviousBatch,
    CacheRead,
    Planning,
    CommitPlan,
    Cancelled,
    NoMessages,
    Enqueued,
    Upload,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StateWrite {
    Saved,
    Unchanged,
    Failed,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Pause {
    None,
    Observed,
    Confirmed,
}

#[derive(Serialize)]
pub(crate) struct Retry {
    pause: Pause,
    failures: u32,
    interrupted: bool,
    retry_at_ms: Option<i64>,
    recovery_pending: bool,
    had_error: bool,
}

impl From<&Source> for Retry {
    fn from(source: &Source) -> Self {
        let failure = source.wechat_key_failure.as_ref();
        Self {
            pause: match failure {
                Some(failure) if failure.confirmed => Pause::Confirmed,
                Some(_) => Pause::Observed,
                None => Pause::None,
            },
            failures: source.failures,
            interrupted: failure.is_some_and(|f| f.interrupted),
            retry_at_ms: source
                .retry_after
                .as_deref()
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|at| at.timestamp_millis()),
            recovery_pending: source.key_recovery_pending,
            had_error: source.last_error.is_some(),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Database {
    Session,
    MessageShard { index: Option<u32> },
    BusinessMessageShard { index: Option<u32> },
    SearchIndex,
    MessageResource,
    Media,
    Contact,
    BusinessMetadata,
    Avatar,
    Other,
}

impl Database {
    pub(crate) fn classify(rel: &str) -> Self {
        match rel {
            "session/session.db" => Self::Session,
            "message/message_fts.db" => Self::SearchIndex,
            "message/message_resource.db" => Self::MessageResource,
            "contact/contact.db" => Self::Contact,
            "bizchat/bizchat.db" => Self::BusinessMetadata,
            _ if rel.starts_with("head_image/") => Self::Avatar,
            _ if rel.starts_with("message/media_") || rel.starts_with("message/biz_media_") => {
                Self::Media
            }
            _ if discover::is_message_shard(rel) => {
                let index = |prefix| {
                    rel.strip_prefix(prefix)
                        .and_then(|name| name.strip_suffix(".db"))
                        .and_then(|value| value.parse().ok())
                };
                if rel.starts_with("message/biz_message_") {
                    Self::BusinessMessageShard {
                        index: index("message/biz_message_"),
                    }
                } else {
                    Self::MessageShard {
                        index: index("message/message_"),
                    }
                }
            }
            _ => Self::Other,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub(crate) enum Blocker {
    UnexpectedAccount,
    RequiredDatabaseMissing,
    PreviousDatabaseMissing {
        database: Database,
    },
    Database {
        database: Database,
        failure: Option<ReadFailure>,
    },
}

impl Blocker {
    pub(crate) fn unreadable(outcome: &DecryptOutcome) -> Self {
        Self::Database {
            database: Database::classify(&outcome.rel),
            failure: outcome.failure,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Read {
    session_found: bool,
    session_readable: bool,
    message_shards: usize,
    readable_message_shards: usize,
    cached_message_shards: usize,
    refreshed_message_shards: usize,
    cached_files: usize,
    refreshed_files: usize,
    blocker: Option<Blocker>,
}

impl Read {
    pub(crate) fn new(
        account: &str,
        outcomes: &[DecryptOutcome],
        blocker: Option<Blocker>,
    ) -> Self {
        let mut read = Self {
            session_found: false,
            session_readable: false,
            message_shards: 0,
            readable_message_shards: 0,
            cached_message_shards: 0,
            refreshed_message_shards: 0,
            cached_files: 0,
            refreshed_files: 0,
            blocker,
        };
        for outcome in outcomes.iter().filter(|o| o.account == account) {
            let cached = usize::from(outcome.status == "cached");
            let refreshed = usize::from(outcome.status == "ok");
            read.cached_files += cached;
            read.refreshed_files += refreshed;
            if outcome.rel == "session/session.db" {
                read.session_found = true;
                read.session_readable |= outcome.readable();
            } else if discover::is_message_shard(&outcome.rel) {
                read.message_shards += 1;
                read.readable_message_shards += usize::from(outcome.readable());
                read.cached_message_shards += cached;
                read.refreshed_message_shards += refreshed;
            }
        }
        read
    }
}

#[derive(Default, Serialize)]
pub(crate) struct Check {
    check_id: u64,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) phase_costs: BTreeMap<&'static str, PhaseCost>,
    #[serde(skip_serializing_if = "Option::is_none")]
    flow_id: Option<String>,
    trigger: Option<Trigger>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) skipped: Option<Skip>,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovery: Option<Discovery>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) upload_outcome: Option<UploadOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) key_store: Option<keys::LoadStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) input_changed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) saved_key_entries: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) read: Option<Read>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stage: Option<Stage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) checkpoint_present: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) queued_messages: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) state_before: Option<Retry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) state_after: Option<Retry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) state_write: Option<StateWrite>,
    pub(crate) failed: bool,
}

impl Check {
    pub(crate) fn new(trigger: Trigger) -> Self {
        static NEXT_CHECK: AtomicU64 = AtomicU64::new(1);
        Self {
            check_id: NEXT_CHECK.fetch_add(1, Ordering::Relaxed),
            flow_id: Some(super::flow::id()),
            trigger: Some(trigger),
            ..Self::default()
        }
    }

    pub(crate) fn capture_discovery(&mut self, scan: &discover::ScanResult, account: &str) {
        let matched_accounts = scan
            .accounts
            .iter()
            .filter(|entry| entry.id == account)
            .count();
        self.discovery = Some(Discovery {
            // Only probe the process when discovery cannot find the target.
            process_running: if matched_accounts == 0 {
                wechat_process_running()
            } else {
                None
            },
            accounts_found: scan.accounts.len(),
            matched_accounts,
            storage: scan.storage_state(account),
        });
    }

    pub(crate) fn record(&self, root: &Path) {
        if let Ok(body) = serde_json::to_string(self) {
            let level = if self.failed { "WARN" } else { "INFO" };
            let _ = super::append(root, super::WECHAT_BACKUP_LOG, |at| {
                format!("{at}\t{level}\twechat.backup_check\t{body}")
            });
        }
    }

    pub(crate) fn record_enqueued(&mut self, root: &Path, source: &Source) {
        self.stage = Some(Stage::Enqueued);
        self.state_after = Some(Retry::from(source));
        self.state_write = Some(StateWrite::Saved);
        self.record(root);
        self.stage = Some(Stage::Upload);
        self.state_after = None;
        self.state_write = None;
    }

    pub(crate) fn record_tick(&self, root: &Path) {
        if self.upload_outcome.is_some()
            || self.failed
            || self.skipped.is_some()
            || self.state_before.as_ref().is_some_and(|state| {
                !matches!(state.pause, Pause::None) || state.recovery_pending || state.had_error
            })
        {
            self.record(root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_queue_and_pause_state_are_logged_before_following_upload() {
        let root = tempfile::tempdir().unwrap();
        let mut check = Check::new(Trigger::Background);
        check.queued_messages = Some(2);
        check.record_enqueued(root.path(), &Source::default());

        let read_checks = || {
            super::super::snapshot(root.path(), 0)["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|line| {
                    let (_, body) = line
                        .as_str()
                        .unwrap()
                        .split_once("\twechat.backup_check\t")
                        .unwrap();
                    serde_json::from_str::<serde_json::Value>(body).unwrap()
                })
                .collect::<Vec<_>>()
        };
        let first = read_checks();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["stage"], "enqueued");
        assert_eq!(first[0]["state_after"]["pause"], "none");
        assert_eq!(first[0]["state_write"], "saved");
        assert_eq!(first[0]["queued_messages"], 2);

        check.record_tick(root.path());
        assert_eq!(read_checks().len(), 1);
        for (outcome, expected) in [
            (UploadOutcome::Submitted, "submitted"),
            (UploadOutcome::Skipped, "skipped"),
            (UploadOutcome::Failed, "failed"),
        ] {
            check.upload_outcome = Some(outcome);
            check.record_tick(root.path());
            let checks = read_checks();
            let upload = checks.last().unwrap();
            assert_eq!(upload["stage"], "upload");
            assert_eq!(upload["upload_outcome"], expected);
            assert_eq!(upload["check_id"], first[0]["check_id"]);
        }
        assert_eq!(read_checks().len(), 4);
    }

    #[test]
    fn a_single_snapshot_after_recovery_keeps_failure_and_submission() {
        use std::fmt::Write as _;

        let root = tempfile::tempdir().unwrap();
        let mut failed = Check::new(Trigger::Background);
        failed.failed = true;
        failed.record_tick(root.path());

        let now = chrono::Local::now();
        let at = (now + chrono::Duration::seconds(1)).to_rfc3339();
        let mut ordinary = String::new();
        for index in 0..1200 {
            writeln!(ordinary, "{at}\tINFO\tapp.success\tindex={index}").unwrap();
        }
        let dir = root.path().join("diagnostics");
        let date = now.format("%Y-%m-%d");
        let file = dir.join(format!("events-{date}.log"));
        std::fs::write(&file, &ordinary).unwrap();

        let mut resumed = Check::new(Trigger::Background);
        resumed.record_enqueued(root.path(), &Source::default());
        resumed.upload_outcome = Some(UploadOutcome::Submitted);
        resumed.record_tick(root.path());

        let assert_trace = || {
            let snapshot = super::super::snapshot(root.path(), 24);
            let checks: Vec<serde_json::Value> = snapshot["lines"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|line| line.as_str()?.split_once("\twechat.backup_check\t"))
                .map(|(_, body)| serde_json::from_str(body).unwrap())
                .collect();
            assert_eq!(checks.len(), 3);
            assert_eq!(checks[0]["failed"], true);
            assert_eq!(checks[1]["stage"], "enqueued");
            assert_eq!(checks[2]["upload_outcome"], "submitted");
            assert_eq!(checks[1]["check_id"], checks[2]["check_id"]);
        };

        assert_trace();
        std::fs::write(&file, ordinary.repeat(10)).unwrap();
        super::super::append(root.path(), super::super::EVENT_LOG, |at| {
            format!("{at}\tINFO\tapp.success\t-")
        })
        .unwrap();
        assert_trace();
    }

    #[test]
    fn quiet_checks_still_record_a_recheck_after_an_error_without_backoff() {
        let root = tempfile::tempdir().unwrap();
        let mut check = Check::new(Trigger::Background);
        check.record_tick(root.path());
        assert_eq!(
            super::super::snapshot(root.path(), 0)["lines"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        let source = Source {
            last_error: Some("private temporary error".into()),
            ..Source::default()
        };
        check.state_before = Some(Retry::from(&source));
        check.record_tick(root.path());
        let snapshot = super::super::snapshot(root.path(), 0);
        let lines = snapshot["lines"].as_array().unwrap();
        assert_eq!(lines.len(), 1);
        assert!(!lines[0]
            .as_str()
            .unwrap()
            .contains("private temporary error"));
    }

    #[test]
    fn repeating_an_unchanged_skip_does_not_fill_the_feedback_log() {
        let root = tempfile::tempdir().unwrap();
        let mut skips = Skips::default();
        for reason in [Skip::Backoff, Skip::Backoff, Skip::Network] {
            skips.record(root.path(), "private-account", reason, None);
        }
        skips.record(
            root.path(),
            "15550001111@s.whatsapp.net",
            Skip::Backoff,
            None,
        );
        skips.executing("private-account");
        skips.record(root.path(), "private-account", Skip::Network, None);
        let snapshot = super::super::snapshot(root.path(), 0);
        let lines: Vec<_> = snapshot["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|line| line.as_str().unwrap().contains("wechat.backup_check"))
            .collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0]
            .as_str()
            .unwrap()
            .contains(r#""skipped":"backoff""#));
        assert!(lines[1]
            .as_str()
            .unwrap()
            .contains(r#""skipped":"network""#));
        assert!(lines
            .iter()
            .all(|line| !line.as_str().unwrap().contains("private-account")));
    }
}
