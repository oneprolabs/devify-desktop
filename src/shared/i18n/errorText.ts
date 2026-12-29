import { en } from './enCatalog';
import { getUiLanguage, t, tf } from './locale';

const refreshMessages = {
  AUTH_REFRESH_NETWORK: '暂时无法连接 AIMyChats，请检查网络或代理后重试。',
  AUTH_REFRESH_CONNECT_TIMEOUT: '验证登录状态时连接超时，请重试。',
  AUTH_REFRESH_RESPONSE_TIMEOUT: '验证登录状态时未及时收到服务响应，请重试。',
  AUTH_REFRESH_DNS: '无法解析服务地址，请检查服务地址和网络设置后重试。',
  AUTH_REFRESH_TLS: '无法验证安全连接，请检查设备的日期和时间；如仍失败，请联系管理员。',
  AUTH_REFRESH_SERVER: '服务暂时不可用，请稍后重试。',
  AUTH_REFRESH_RATE_LIMITED: '请求过于频繁，请稍后重试。',
  AUTH_SESSION_EXPIRED: '登录已失效，请重新登录。',
  AUTH_REFRESH_BUSY: '登录状态暂时被占用。如果备份正在运行，请等待备份结束后重试。',
  AUTH_REFRESH_STORAGE: '无法在本机保存登录状态，请检查磁盘空间或应用数据目录权限后重试。',
  AUTH_REFRESH_UNKNOWN: '暂时无法刷新登录状态，请重试。',
} as const;
type RefreshErrorCode = keyof typeof refreshMessages;

const nativeErrorCodes = [
  'AUTH_CONFIG_UNAVAILABLE',
  'AUTH_CONFIG_INVALID',
  'ACCOUNT_UPLOAD_BUSY',
  'AUTH_UPLOAD_BUSY',
  'AUTH_RECHECK_REQUIRED',
  'WHATSAPP_ACCESS_DENIED',
  'WHATSAPP_DATA_UNSUPPORTED',
  'WECHAT_SESSION_DB_MISSING',
  'SESSION_PAGE_EXPIRED',
  'WECHAT_ACCOUNT_UNAVAILABLE',
  ...Object.keys(refreshMessages) as RefreshErrorCode[],
  'WECHAT_SYNC_BUSY',
  'WECHAT_RECOVERY_BUSY',
] as const;

type NativeErrorCode = typeof nativeErrorCodes[number];

function errorMessage(reason: unknown): string {
  return reason instanceof Error ? reason.message : String(reason ?? '');
}

function encodedError(message: string): NativeErrorCode | undefined {
  return nativeErrorCodes.find(code => message.startsWith(code + ': '));
}

export function nativeErrorCode(reason: unknown): NativeErrorCode | undefined {
  const message = errorMessage(reason);
  // The old refresh used this exact upload code; first-time sign-in still uses its own message.
  if (/^(?:AUTH_UPLOAD_BUSY: )?备份正在使用登录状态，请在当前上传结束后重试。$/.test(message)) return 'AUTH_REFRESH_BUSY';
  const code = encodedError(message);
  if (code) return code;

  // Compatibility with older native messages and entries already saved on disk.
  if (message.startsWith('读取服务端登录配置失败：服务端暂不可用')) return 'AUTH_CONFIG_UNAVAILABLE';
  if (/^(读取服务端登录配置失败|服务端登录配置)/.test(message)) return 'AUTH_CONFIG_INVALID';
  if (message.startsWith('该账号正在上传')) return 'ACCOUNT_UPLOAD_BUSY';
  if (message.startsWith('未找到解密后的')) return 'WECHAT_SESSION_DB_MISSING';
  if (/^(?:(?:同步服务端(?:events|reports)失败|服务端请求失败)：)?服务端需要重新验证登录，请稍后重试。$/.test(message)) return 'AUTH_RECHECK_REQUIRED';
  if (message === '服务端登录令牌已失效，请重新登录。') return 'AUTH_SESSION_EXPIRED';
  const status = Number(message.match(/^刷新登录状态失败（HTTP ([1-5]\d{2})），请稍后重试。$/)?.[1]);
  if (status >= 500) return 'AUTH_REFRESH_SERVER';
  if (status === 429) return 'AUTH_REFRESH_RATE_LIMITED';
  if (status || /^(刷新服务端登录令牌失败：|读取刷新响应失败：|刷新响应缺少有效的 access。)/.test(message)) {
    return message === '刷新服务端登录令牌失败：服务端暂不可用，请稍后重试。' ? 'AUTH_REFRESH_NETWORK' : 'AUTH_REFRESH_UNKNOWN';
  }
  if (/^(上传期间无法更改登录状态|备份正在使用登录状态)/.test(message)) return 'AUTH_UPLOAD_BUSY';
}

export function loginRefreshErrorCode(reason: unknown): RefreshErrorCode | undefined {
  const code = nativeErrorCode(reason);
  return code && Object.prototype.hasOwnProperty.call(refreshMessages, code) ? code as RefreshErrorCode : undefined;
}

export function whatsAppReadErrorCode(reason: unknown): NativeErrorCode | undefined {
  const message = errorMessage(reason);
  const code = encodedError(message);
  if (code) return code;
  if (/permission denied|operation not permitted|os error (1|13)\b|权限|拒绝/i.test(message)) return 'WHATSAPP_ACCESS_DENIED';
  if (/不支持|缺少.*字段/.test(message)) return 'WHATSAPP_DATA_UNSUPPORTED';
}

export function errorText(reason: unknown, fallback?: string): string {
  let message = errorMessage(reason);
  if (!message) return '';
  const refreshCode = loginRefreshErrorCode(message);
  if (refreshCode) return t(refreshMessages[refreshCode]);
  const code = encodedError(message);
  if (code) message = message.slice(code.length + 2);
  if (getUiLanguage() !== 'English') return message;
  if (code === 'WHATSAPP_ACCESS_DENIED') return t("没有访问 WhatsApp 本地数据的权限。");
  if (code === 'WHATSAPP_DATA_UNSUPPORTED') return t("当前 WhatsApp 数据版本暂不支持读取，请保留数据并通过「问题反馈」联系我们。");

  const translated = t(message);
  if (translated !== message || !/\p{Script=Han}/u.test(message)) return translated;
  const status = message.match(/^服务端返回 HTTP (\d{3})，请重试。$/)?.[1];
  if (status) return tf("服务端返回 HTTP {0}，请重试。", status);

  // Translate the leading context of native errors that carry a variable detail.
  const separator = message.indexOf('：');
  if (separator > 0) {
    const pattern = message.slice(0, separator + 1) + '{0}';
    if (Object.prototype.hasOwnProperty.call(en, pattern)) return tf(pattern, errorText(message.slice(separator + 1).trim()));
  }
  return t(fallback ?? "操作未完成，请重试。若问题仍存在，请通过问题反馈发送诊断信息。");
}
