use super::{append, BROWSER_AUTH_LOG, INCIDENT_LOG};
use serde::Deserialize;
use std::path::Path;
use std::time::Instant;

pub(crate) const BROWSER_AUTH_SOURCE: &str = "browser_auth";

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Start,
    Success,
    Empty,
    Failure,
    Skipped,
    Cancelled,
    Waiting,
}

/// Specific outcomes the webview may report from known command responses.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UiReason {
    SignedOut,
    ServiceUnavailable,
    ConnectorUnavailable,
    VerificationFailed,
    NetworkUnavailable,
    UploadInProgress,
    BackupBlocked,
    SyncInProgress,
    RecoveryInProgress,
}

impl UiReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SignedOut => "signed_out",
            Self::ServiceUnavailable => "service_unavailable",
            Self::ConnectorUnavailable => "connector_unavailable",
            Self::VerificationFailed => "verification_failed",
            Self::NetworkUnavailable => "network_unavailable",
            Self::UploadInProgress => "upload_in_progress",
            Self::BackupBlocked => "backup_blocked",
            Self::SyncInProgress => "sync_in_progress",
            Self::RecoveryInProgress => "recovery_in_progress",
        }
    }
}

impl Outcome {
    fn fields(self) -> (&'static str, &'static str) {
        match self {
            Self::Start => ("INFO", "start"),
            Self::Success => ("INFO", "success"),
            Self::Empty => ("INFO", "empty"),
            Self::Failure => ("ERROR", "failure"),
            Self::Skipped => ("INFO", "skipped"),
            Self::Cancelled => ("INFO", "cancelled"),
            Self::Waiting => ("INFO", "waiting"),
        }
    }
}

pub(crate) fn id() -> String {
    crate::devify_http::new_request_id().into()
}

pub(crate) fn record(
    root: &Path,
    stage: &'static str,
    source: &'static str,
    id: &str,
    outcome: Outcome,
    detail: &'static str,
    elapsed_ms: Option<u64>,
) -> Result<(), String> {
    let (level, outcome) = outcome.fields();
    let stream = if source == BROWSER_AUTH_SOURCE {
        BROWSER_AUTH_LOG
    } else {
        INCIDENT_LOG
    };
    append(root, stream, |at| {
        let duration = elapsed_ms.map_or(String::new(), |ms| format!(" duration_ms={ms}"));
        format!("{at}\t{level}\tflow.{stage}.{outcome}\tsource={source} flow_id={id} reason={detail}{duration}")
    })
}

pub(crate) fn elapsed(start: Instant) -> u64 {
    start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

pub(crate) fn command_stage(command: &str) -> Option<&'static str> {
    // Keep this allowlist independent of IPC input so names cannot carry private data.
    Some(match command {
        "devify_auth_start" => "devify_auth_start",
        "devify_auth_open" => "devify_auth_open",
        "devify_auth_callback" => "devify_auth_callback",
        "devify_auth_cancel" => "devify_auth_cancel",
        "devify_login_password" => "devify_login_password",
        "devify_logout" => "devify_logout",
        "devify_auth_status" => "devify_auth_status",
        "devify_device_register" => "devify_device_register",
        "devify_spaces" => "devify_spaces",
        "devify_space_ensure" => "devify_space_ensure",
        "entitlements_refresh" => "entitlements_refresh",
        "connector_detect" => "connector_detect",
        "chat_accounts" => "chat_accounts",
        "chat_account_activate" => "chat_account_activate",
        "whatsapp_status" => "whatsapp_status",
        "wechat_scan" => "wechat_scan",
        "wechat_key_status" => "wechat_key_status",
        "wechat_capture_preflight" => "wechat_capture_preflight",
        "wechat_capture_prepare" => "wechat_capture_prepare",
        "wechat_capture_open" => "wechat_capture_open",
        "wechat_capture_confirm_launch" => "wechat_capture_confirm_launch",
        "wechat_capture_start" => "wechat_capture_start",
        "wechat_capture_restore" => "wechat_capture_restore",
        "wechat_capture_accept_official" => "wechat_capture_accept_official",
        "wechat_import_keys" => "wechat_import_keys",
        "wechat_import_saved_key" => "wechat_import_saved_key",
        "wechat_windows_key_scan" => "wechat_windows_key_scan",
        "wechat_decrypt" => "wechat_decrypt",
        "wechat_sync" => "wechat_sync",
        "chat_sessions" => "chat_sessions",
        "wechat_session_catalog" => "wechat_session_catalog",
        "wechat_messages" => "wechat_messages",
        "wechat_search" => "wechat_search",
        "wechat_digest" => "wechat_digest",
        "whatsapp_attachment_action" => "whatsapp_attachment_action",
        "wechat_message_media" => "wechat_message_media",
        "wechat_voice_transcribe" => "wechat_voice_transcribe",
        "devify_sync_now" => "devify_sync_now",
        "devify_upload_preview" => "devify_upload_preview",
        "devify_upload_selected" => "devify_upload_selected",
        "devify_upload_retry" => "devify_upload_retry",
        "task_runtime_retry" => "task_runtime_retry",
        "task_runtime_pause" => "task_runtime_pause",
        "devify_analysis_list" => "devify_analysis_list",
        "devify_analysis_detail" => "devify_analysis_detail",
        "devify_analysis_manual_start" => "devify_analysis_manual_start",
        "devify_event_notes" => "devify_event_notes",
        "devify_event_relations" => "devify_event_relations",
        "devify_report_create" => "devify_report_create",
        "devify_topics" => "devify_topics",
        "cloud_summary_list" => "cloud_summary_list",
        "cloud_summary_action" => "cloud_summary_action",
        "summary_task_enqueue" => "summary_task_enqueue",
        "summary_task_retry" => "summary_task_retry",
        "summary_history_list" => "summary_history_list",
        "agent_summarize" => "agent_summarize",
        "devify_question_ask" => "devify_question_ask",
        "devify_conversations" => "devify_conversations",
        "devify_conversation_messages" => "devify_conversation_messages",
        "agent_access_install" => "agent_access_install",
        "agent_access_installation_prompt" => "agent_access_installation_prompt",
        "agent_build_wxq" => "agent_build_wxq",
        "agent_scan" => "agent_scan",
        "mcp_status" => "mcp_status",
        "feedback_submit" => "feedback_submit",
        "feedback_list" => "feedback_list",
        "update_begin_install" => "update_begin_install",
        "update_cancel_install" => "update_cancel_install",
        "update_check" => "update_check",
        "update_download" => "update_download",
        "update_verify_install" => "update_verify_install",
        "update_relaunch" => "update_relaunch",
        _ => return None,
    })
}

/// A dropped pipeline records the last stage entered, including early returns.
pub(crate) struct Pipeline<'a> {
    root: &'a Path,
    id: String,
    stage: &'static str,
    source: &'static str,
    started: Instant,
    last: Outcome,
    reason: &'static str,
}

impl<'a> Pipeline<'a> {
    pub(crate) fn new(
        root: &'a Path,
        id: String,
        stage: &'static str,
        source: &'static str,
    ) -> Self {
        let trace = Self {
            root,
            id,
            stage,
            source,
            started: Instant::now(),
            last: Outcome::Failure,
            reason: "stage_incomplete",
        };
        trace.emit(Outcome::Start, "none", None);
        trace
    }

    pub(crate) fn advance(&mut self, stage: &'static str) {
        self.emit(Outcome::Success, "none", Some(elapsed(self.started)));
        self.stage = stage;
        self.started = Instant::now();
        self.emit(Outcome::Start, "none", None);
    }

    pub(crate) fn note(&self, outcome: Outcome, reason: &'static str) {
        self.emit(outcome, reason, Some(elapsed(self.started)));
    }

    pub(crate) fn finish(&mut self, outcome: Outcome, reason: &'static str) {
        self.last = outcome;
        self.reason = reason;
    }

    pub(crate) fn link_batch(&self, batch_id: i64) {
        let _ = append(self.root, INCIDENT_LOG, |at| {
            format!(
                "{at}\tINFO\tflow.upload_batch.linked\tsource={} flow_id={} batch_id={batch_id}",
                self.source, self.id
            )
        });
    }

    fn emit(&self, outcome: Outcome, reason: &'static str, duration_ms: Option<u64>) {
        let _ = record(
            self.root,
            self.stage,
            self.source,
            &self.id,
            outcome,
            reason,
            duration_ms,
        );
    }
}

impl Drop for Pipeline<'_> {
    fn drop(&mut self) {
        self.emit(self.last, self.reason, Some(elapsed(self.started)));
    }
}

/// Do not emit job identifiers received from arguments or old persisted records.
pub(crate) fn job_key(job_id: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(job_id.as_bytes())[..16])
}

/// Readiness polls keep the first result, state transitions, and bounded repeat counts.
pub(crate) fn probe(
    root: &Path,
    stage: &'static str,
    source: &'static str,
    outcome: Outcome,
    reason: &'static str,
) {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{LazyLock, Mutex};

    type Key = (PathBuf, &'static str);
    struct ResultState {
        id: String,
        outcome: Outcome,
        reason: &'static str,
        count: u64,
        written: Instant,
    }
    static PROBES: LazyLock<Mutex<HashMap<Key, ResultState>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let Ok(mut probes) = PROBES.lock() else {
        return;
    };
    let key = (root.to_path_buf(), stage);
    if probes.len() >= 128 && !probes.contains_key(&key) {
        return;
    }
    let state = probes.entry(key).or_insert_with(|| ResultState {
        id: id(),
        outcome,
        reason,
        count: 0,
        written: Instant::now(),
    });
    if state.outcome != outcome || state.reason != reason {
        state.outcome = outcome;
        state.reason = reason;
        state.count = 0;
    }
    state.count = state.count.saturating_add(1);
    if state.count.is_power_of_two() || state.written.elapsed().as_secs() >= 300 {
        let (level, label) = outcome.fields();
        let id = &state.id;
        let count = state.count;
        let _ = append(root, INCIDENT_LOG, |at| {
            format!("{at}\t{level}\tflow.{stage}.{label}\tsource={source} flow_id={id} reason={reason} observations={count}")
        });
        state.written = Instant::now();
    }
}
