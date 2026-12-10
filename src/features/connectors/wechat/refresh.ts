import { invoke } from '@tauri-apps/api/core';
import { startDiagnostic } from '../../../shared/api/desktopInvoke';
import { t } from '../../../shared/i18n/locale';
import { errorText, nativeErrorCode } from '../../../shared/i18n/errorText';
import type { WechatSyncResponse } from './nativeTypes';
import { classifyWechatRefresh } from './refreshIssue';

export type WechatRefreshIssue = {
  title: string;
  message: string;
  needsKeys?: boolean;
  detail?: string;
};

type WechatRefreshResult =
  | { revision: string }
  | { issue: WechatRefreshIssue }
  | { busy: string };

export function localRefreshError(reason: unknown): WechatRefreshIssue {
  return {
    title: t("聊天记录未能刷新"),
    message: t("请稍等片刻，再重试刷新。"),
    detail: errorText(reason),
  };
}

export async function syncWechatForRefresh(accountId: string, mode: 'manual' | 'automatic' | 'recovery' = 'manual'): Promise<WechatRefreshResult> {
  const diagnostic = startDiagnostic('wechat_sync');
  try {
    const { outcomes, revision, backup_read_error, chat_read_error } = await invoke<WechatSyncResponse>('wechat_sync', {
      accountId, ...(mode !== 'manual' && { mode }),
    });
    const backupIssue = mode === 'recovery' ? backup_read_error : null;
    const classified = classifyWechatRefresh(outcomes, backupIssue?.reason ?? chat_read_error?.reason);
    if (classified || (backupIssue && !backupIssue.reason)) void diagnostic.finish('failure', 'verification_failed');
    else if (backup_read_error) void diagnostic.finish('skipped', 'backup_blocked');
    else void diagnostic.finish('success');
    if (backupIssue && !backupIssue.reason && (!classified?.wal || classified.error !== backupIssue.detail)) {
      return { issue: localRefreshError(backupIssue.detail) };
    }
    if (!classified) return { revision };
    return { issue: {
      needsKeys: classified.needsKeys,
      title: t(classified.title),
      message: t(classified.message),
      detail: classified.error ? `${t(classified.kind || '数据库')}：${errorText(classified.error)}`
        : backupIssue?.detail ? errorText(backupIssue.detail) : undefined,
    } };
  } catch (reason) {
    const code = nativeErrorCode(reason);
    if (code === 'WECHAT_SYNC_BUSY' || code === 'WECHAT_RECOVERY_BUSY') {
      void diagnostic.finish('waiting', code === 'WECHAT_SYNC_BUSY' ? 'sync_in_progress' : 'recovery_in_progress');
      return { busy: errorText(reason) };
    }
    void diagnostic.finish('failure');
    if (code === 'WECHAT_ACCOUNT_UNAVAILABLE') {
      return { issue: {
        title: errorText(reason),
        message: t("请打开微信并确认已登录原账号，且本机数据访问权限未被关闭。"),
      } };
    }
    return { issue: localRefreshError(reason) };
  }
}
