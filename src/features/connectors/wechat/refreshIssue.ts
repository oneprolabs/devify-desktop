import type { WechatRecoveryReason } from './nativeTypes';

export type RefreshOutcome = { rel: string; status: string; error?: string | null };

export type ClassifiedRefresh = {
  title: string;
  message: string;
  needsKeys?: boolean;
  wal: boolean;
  kind?: string;
  error?: string;
};

// These databases supply the conversation list and message bodies. A missing
// avatar, attachment, or search index should not block the text refresh.
const isChatContent = (rel: string) => rel === 'session/session.db'
  || /^message\/(?:biz_)?message_\d+\.db$/.test(rel);
const isReadable = (outcome: RefreshOutcome) => outcome.status === 'ok' || outcome.status === 'cached';

export function databaseKind(rel: string): string {
  if (rel === 'session/session.db') return '会话数据库';
  if (rel.startsWith('message/')) return '消息数据库';
  return '数据库';
}

export function wechatRecoveryGuidance(reason?: WechatRecoveryReason | null) {
  switch (reason) {
    case 'authorization': return {
      title: '微信密钥需要更新',
      message: '当前密钥无法读取所需的微信数据，请重新获取或导入密钥。',
      needsKeys: true,
    };
    case 'permission': return {
      title: '微信数据读取受限',
      message: '无法访问微信数据，请检查读取权限。',
    };
    case 'persistent_auth': return {
      title: '微信数据未通过校验',
      message: '微信数据库未通过校验，暂未确认是否需要更新密钥。',
    };
    case 'concurrent': return {
      title: '微信数据暂时无法读取',
      message: '微信备份状态正在变化。',
    };
    default: return {
      title: '微信数据暂时无法读取',
      message: '微信数据文件暂不可读，请稍后重新检查。',
    };
  }
}

export function classifyWechatRefresh(outcomes: RefreshOutcome[], reason?: WechatRecoveryReason): ClassifiedRefresh | null {
  const content = outcomes.filter(outcome => isChatContent(outcome.rel));
  const failures = content.filter(outcome => !isReadable(outcome));
  if (reason === 'authorization' || reason === 'permission' || reason === 'persistent_auth') {
    return { ...wechatRecoveryGuidance(reason), wal: false };
  }
  if (!failures.length && content.length) {
    return reason ? { ...wechatRecoveryGuidance(reason), wal: false } : null;
  }
  const failure = failures[0];
  const wal = Boolean(failure?.error?.includes('WAL'));
  return {
    wal,
    title: !content.length
      ? '未找到微信聊天记录'
      : content.some(isReadable) ? '部分微信聊天记录未能刷新' : '微信聊天记录未能刷新',
    message: wal
      ? '最新记录暂时读不到，已保留上一份记录。'
      : reason ? wechatRecoveryGuidance(reason).message : '请确认微信已打开并登录，再重试刷新。',
    kind: failure ? databaseKind(failure.rel) : undefined,
    error: failure?.error || undefined,
  };
}
