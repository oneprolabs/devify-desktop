import { invoke } from '@tauri-apps/api/core';
import { loginRefreshErrorCode } from '../i18n/errorText';

type Module = 'app' | 'auth' | 'upload' | 'wechat' | 'feedback' | 'ui';
export type DiagnosticEvent = {
  module: Module;
  operation: 'start' | 'open' | 'submit' | 'success' | 'failure' | 'exception';
  code?: 'COMMAND_FAILED' | 'RENDER_ERROR' | 'UNHANDLED_REJECTION';
  duration_ms?: number;
  batch_id?: number;
};

export function recordDiagnostic(event: DiagnosticEvent) {
  // Never include command arguments, error messages, user inputs or return values.
  void invoke('diagnostic_record', { event }).catch(() => {});
}

type Outcome = 'start' | 'success' | 'empty' | 'failure' | 'skipped' | 'cancelled' | 'waiting';
type Reason = 'signed_out' | 'service_unavailable' | 'connector_unavailable' |
  'verification_failed' | 'network_unavailable' | 'upload_in_progress' | 'backup_blocked';

const tracked = new Set([
  'devify_auth_start', 'devify_auth_open', 'devify_auth_callback',
  'devify_auth_cancel', 'devify_login_password', 'devify_logout',
  'devify_auth_status', 'devify_device_register', 'devify_spaces',
  'devify_space_ensure', 'entitlements_refresh',
  'connector_detect', 'chat_accounts', 'chat_account_activate',
  'whatsapp_status', 'wechat_scan', 'wechat_key_status',
  'wechat_capture_preflight', 'wechat_capture_prepare', 'wechat_capture_open',
  'wechat_capture_confirm_launch', 'wechat_capture_start', 'wechat_capture_restore',
  'wechat_capture_accept_official', 'wechat_import_keys', 'wechat_import_saved_key',
  'wechat_windows_key_scan', 'wechat_decrypt', 'wechat_sync',
  'chat_sessions', 'wechat_session_catalog', 'wechat_messages',
  'wechat_search', 'wechat_digest', 'whatsapp_attachment_action',
  'wechat_message_media', 'wechat_voice_transcribe',
  'devify_sync_now', 'devify_upload_preview', 'devify_upload_selected',
  'devify_upload_retry', 'task_runtime_retry', 'task_runtime_pause',
  'devify_analysis_list', 'devify_analysis_detail', 'devify_analysis_manual_start',
  'devify_event_notes', 'devify_event_relations', 'devify_report_create',
  'devify_topics', 'cloud_summary_list', 'cloud_summary_action',
  'summary_task_enqueue', 'summary_task_retry', 'summary_history_list',
  'agent_summarize', 'devify_question_ask', 'devify_conversations',
  'devify_conversation_messages',
  'agent_access_install', 'agent_access_installation_prompt', 'agent_build_wxq', 'agent_scan', 'mcp_status',
  'feedback_submit', 'feedback_list', 'update_begin_install', 'update_cancel_install',
]);

export function startDiagnostic(command: string, id?: string) {
  const flowId = id ?? Array.from(globalThis.crypto?.getRandomValues(new Uint8Array(16)) ?? [], byte =>
    byte.toString(16).padStart(2, '0')).join('');
  const start = performance.now();
  const record = (outcome: Outcome, reason?: Reason) => flowId ? invoke('diagnostic_flow', {
    command, id: flowId, outcome, reason,
    durationMs: outcome === 'start' ? undefined : Math.round(performance.now() - start),
  }).catch(() => {}) : Promise.resolve();
  void record('start');
  return { id: flowId, finish: record };
}

export async function desktopInvoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (!tracked.has(command)) return invoke<T>(command, args);
  const diagnostic = startDiagnostic(command);
  try {
    const result = await invoke<T>(command, args);
    void diagnostic.finish(...commandOutcome(command, result));
    return result;
  } catch (error) {
    void diagnostic.finish('failure');
    throw error;
  }
}

function commandOutcome(command: string, result: unknown): [Outcome, Reason?] {
  if (command === 'devify_auth_cancel' || command === 'update_cancel_install') return ['cancelled'];
  if (result && typeof result === 'object') {
    if (command === 'devify_auth_status' && 'authenticated' in result && result.authenticated === false) {
      if (!('unavailable' in result) || result.unavailable !== true) return ['skipped', 'signed_out'];
      const code = loginRefreshErrorCode('error' in result ? result.error : undefined);
      if (code === 'AUTH_REFRESH_SERVER') return ['failure', 'service_unavailable'];
      if (code === 'AUTH_REFRESH_NETWORK' || code === 'AUTH_REFRESH_DNS' ||
          code === 'AUTH_REFRESH_CONNECT_TIMEOUT' || code === 'AUTH_REFRESH_RESPONSE_TIMEOUT') return ['failure', 'network_unavailable'];
      return ['failure', 'verification_failed'];
    }
    if (command === 'wechat_sync' && 'backup_read_error' in result && result.backup_read_error) {
      return ['skipped', 'backup_blocked'];
    }
    if (command === 'wechat_sync' && 'chat_read_error' in result && result.chat_read_error) {
      return ['failure', 'verification_failed'];
    }
    if (command === 'whatsapp_status' && 'error' in result && result.error) {
      return ['failure', 'connector_unavailable'];
    }
    if (command === 'mcp_status' && 'running' in result && result.running === false) {
      return 'error' in result && result.error ? ['failure', 'connector_unavailable'] : ['skipped', 'connector_unavailable'];
    }
    if (Array.isArray(result) ? result.length === 0
      : 'results' in result && Array.isArray(result.results) && result.results.length === 0) {
      return ['empty'];
    }
  }
  return ['success'];
}

export function requestFeedback(category = 'other', page = 'app', relatedBatchIds: number[] = []) {
  window.dispatchEvent(new CustomEvent('app:feedback', { detail: { category, page, relatedBatchIds } }));
}
