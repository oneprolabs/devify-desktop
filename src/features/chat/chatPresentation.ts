import { t, tf } from '../../shared/i18n/locale';
import { errorText, nativeErrorCode } from '../../shared/i18n/errorText';
export function currentSessionSummaries<T extends { account_id: string; sessions: { username: string }[] }>(records: T[], accountId: string | null | undefined, username: string | null | undefined): T[] {
  return accountId && username ? records.filter(record => record.account_id === accountId && record.sessions.some(session => session.username === username)) : [];
}

export function eventViewState(loading: boolean, error: string, count: number): 'loading' | 'error' | 'empty' | 'results' {
  return loading ? 'loading' : count ? 'results' : error ? 'error' : 'empty';
}

export function syncErrorMessage(error: unknown): string {
  return nativeErrorCode(error) === 'ACCOUNT_UPLOAD_BUSY'
    ? t("该账号正在后台上传，请在任务中查看进度。")
    : tf("同步未完成：{0}", errorText(error));
}

// Date#toLocale* allocates an ICU formatter per call in WebKit. Retain only
// the current locale's three formats, never the dates or rendered strings.
const formats = {
  time: { hour: '2-digit', minute: '2-digit' },
  day: { month: '2-digit', day: '2-digit' },
  timestamp: { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' },
} as const;
type ChatFormat = keyof typeof formats;
let currentLocale = '';
const formatters = new Map<ChatFormat, Intl.DateTimeFormat>();

export function formatChatDate(date: Date, locale: string, kind: ChatFormat) {
  if (Number.isNaN(date.getTime())) return date.toString();
  if (currentLocale !== locale) {
    formatters.clear();
    currentLocale = locale;
  }
  let formatter = formatters.get(kind);
  if (!formatter) {
    formatter = new Intl.DateTimeFormat(locale, formats[kind]);
    formatters.set(kind, formatter);
  }
  return formatter.format(date);
}
