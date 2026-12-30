import { useParkedListHeight } from '../../app/windowPresentation';
import { t, tf, ctf, dateLocale, sortLocale } from '../../shared/i18n/locale';
import { LocalChatAvatar } from './LocalChatAvatar';
import { LoadingSkeleton } from '../../shared/ui/LoadingSkeleton';
import { ChatPlatformBar } from './ChatPlatformBar';
import { ChatRefreshNotice } from './ChatRefreshNotice';
import { formatChatDate, syncErrorMessage } from './chatPresentation';
import { errorText, nativeErrorCode } from '../../shared/i18n/errorText';
import { syncWechatForRefresh, type WechatRefreshIssue } from '../connectors/wechat/refresh';
import { ChatEventsPane, type EventItem } from './ChatEventsPane';
import { SidebarResizeHandle } from '../../shared/ui/SidebarResizeHandle';
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { useDebouncedValue, useListWindow } from '../../shared/ui/useListWindow';
import { isTauri } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { desktopInvoke as invoke } from '../../shared/api/desktopInvoke';
import { EvidenceDrawer, type EvidenceTarget } from '../../shared/ui/EvidenceDrawer';
import WeChatLocal from './local-reader/WeChatLocal';
import type { MessageItem } from './local-reader/nativeTypes';
import { ConversationSummary } from './summary/ConversationSummary';
import type { SummaryMessage } from './summary/summaryInput';
import { WhitelistSettings } from '../settings/Settings';
import wechatIcon from '../../assets/connectors/wechat.svg';
import whatsappIcon from '../../assets/connectors/whatsapp.svg';
import { syncFeedback, type SyncBatchStatus } from '../backup/syncFeedback';
import { requestFeedback } from '../../shared/api/desktopInvoke';
import { currentAccount as pickAccount, type ChatAccount } from '../connectors/connectorDetect';
import { useTaskRuntime } from '../tasks/taskRuntime';
import { usePendingSessions, type Session, type UploadState } from './usePendingSessions';
import { useSessionSearch } from './useSessionSearch';

type OwnedSession = Session & { accountId: string; source: string; previewFromMessages?: boolean; pendingBadge?: UploadState };
type Settings = { sync?: { enabled?: boolean }; backup?: { mode?: string }; active_account_id?: string; user_settings_revision?: number; connectors?: { wechat_enabled?: boolean; whatsapp_enabled?: boolean }; chat?: { sync_interval_seconds?: number; allowed_usernames?: Record<string, string[]> }; devify?: { active_space_id?: string | null; base_url?: string }; has_active_uploads?: boolean };
type SyncResult = { uploaded: number; message_count: number; batch_ids?: number[]; error?: string | null };
type Page<T> = { list?: T[]; pagination?: { total?: number; next?: unknown } };
type CloudConversation = { id: number; platform: string; source_namespace: string; source_conversation_id: string };
type Avatar = { username: string; data_url: string };

type View = 'events' | 'raw' | 'summary';
type Filter = 'all' | 'pending';
type SessionPage = { account: ChatAccount; offset: number; exhausted: boolean; pageToken: string };
type PlatformMemory = { session: OwnedSession | null; scrollTop: number; query: string; filter: Filter };
const sessionKey = (accountId: string, username: string) => JSON.stringify([accountId, username]);
const SESSION_PAGE_SIZE = 50;
const SESSION_REFRESH_BATCH_SIZE = 100;
const WECHAT_BUSY_RETRY_DELAYS = [1_000, 2_000, 4_000];
const SESSION_ROW_HEIGHT = 86;
const UPLOAD_STATE_BATCH_SIZE = 200;

function orderedSessions(rows: OwnedSession[]) {
  const unique = new Map<string, OwnedSession>();
  for (const row of rows) {
    const key = sessionKey(row.accountId, row.username);
    const previous = unique.get(key);
    // An index page can lag behind the messages already read for the open chat.
    if (!previous || (!previous.previewFromMessages && (row.last_time ?? 0) >= (previous.last_time ?? 0))) {
      unique.set(key, row);
    }
  }
  return [...unique.values()].sort((a, b) => (b.last_time ?? 0) - (a.last_time ?? 0)
    || a.accountId.localeCompare(b.accountId) || a.username.localeCompare(b.username));
}

function keepReadablePreview(row: OwnedSession, previous: OwnedSession) {
  return { ...row, preview: previous.preview, last_time: previous.last_time, previewFromMessages: true };
}

const timeLabel = (value?: number | null) => {
  if (!value) return '';
  const date = new Date(value * 1000);
  const now = new Date();
  const sameDay = date.toDateString() === now.toDateString();
  if (sameDay) return formatChatDate(date, dateLocale(), 'time');
  return formatChatDate(date, dateLocale(), 'day');
};

export function ChatWorkbench({ visible = true, presented = true, startFirstBackup, onFirstBackupStarted, onOpenData, onRecoverWechatKeys, wechatRecovery, onOpenWhitelist, onNewUpload, onOpenTasks, onSchedule, onOpenAccount, onOpenEvent, onAddPlatform, onSignInAgain, authRecheckError }: { visible?: boolean; presented?: boolean; startFirstBackup?: boolean; onFirstBackupStarted?: () => void; onOpenData: () => void; onRecoverWechatKeys: (accountId: string) => void; wechatRecovery?: { accountId: string } | null; onOpenWhitelist: () => void; onNewUpload: () => void; onOpenTasks: () => void; onSchedule: () => void; onOpenAccount: () => void; onOpenEvent?: (eventId: number) => void; onAddPlatform?: () => void; onSignInAgain?: () => void; authRecheckError?: string }) {
  const displayActive = visible && presented;
  const presentedRef = useRef(presented);
  presentedRef.current = presented;
  const runtime = useTaskRuntime();
  const configuredKey = JSON.stringify(runtime.sources?.filter(source => source.setup_complete).map(source => source.account_id).sort() ?? null);
  const confirmedKey = JSON.stringify(runtime.sources?.map(source => [source.account_id, source.config_revision]).sort());
  const connectionScope = useMemo(() => ({}), [runtime.context, visible, configuredKey, confirmedKey]);
  const [loadedConnectionScope, setLoadedConnectionScope] = useState<object>();
  const [view, setView] = useState<View>('raw');
  const [addingSession, setAddingSession] = useState(false);
  const [filter, setFilter] = useState<Filter>('all');
  const filterRef = useRef(filter);
  filterRef.current = filter;
  const [connectedAccounts, setConnectedAccounts] = useState<ChatAccount[]>([]);
  const [activeSource, setActiveSource] = useState('');
  const activeSourceRef = useRef(activeSource);
  activeSourceRef.current = activeSource;
  const platformMemory = useRef(new Map<string, PlatformMemory>());
  const sessionList = useRef<HTMLDivElement>(null);
  const sessionRows = useRef<HTMLDivElement>(null);
  const parkedSessionHeight = useParkedListHeight(sessionRows);
  const pageAnchor = useRef<{ source: string; key: string; top: number } | null>(null);
  const [seenActivity, setSeenActivity] = useState<Record<string, number>>({});
  const [query, setQuery] = useState('');
  const [searchRefresh, setSearchRefresh] = useState(0);
  const appliedQuery = useDebouncedValue(query);
  const [detailQueries, setDetailQueries] = useState<Partial<Record<View, string>>>({});
  const [searchAdvance, setSearchAdvance] = useState(0);
  const detailQuery = detailQueries[view] ?? '';
  const [sessions, setSessions] = useState<OwnedSession[]>([]);
  const [selectedSession, setSelectedSession] = useState<OwnedSession | null>(null);
  const selectedSessionRef = useRef(selectedSession);
  selectedSessionRef.current = selectedSession;
  const failedMessageRefresh = useRef<string>();
  const noteMessageRefreshFailure = useCallback((id: string, username: string) => {
    const selected = selectedSessionRef.current;
    if (selected?.accountId === id && selected.username === username) {
      failedMessageRefresh.current = sessionKey(id, username);
    }
  }, []);
  const showLatestMessage = useCallback((id: string, username: string, message: MessageItem | null) => {
    if (failedMessageRefresh.current === sessionKey(id, username)) failedMessageRefresh.current = undefined;
    const preview = message?.text.trim() || null;
    const last_time = message?.time ?? null;
    setSessions(current => current.map(session => session.accountId === id && session.username === username
      ? { ...session, preview, last_time, previewFromMessages: true }
      : session));
  }, []);
  useEffect(() => { setDetailQueries({}); }, [selectedSession?.accountId, selectedSession?.username]);
  const [events, setEvents] = useState<EventItem[]>([]);
  const [eventsScope, setEventsScope] = useState('');
  const [eventCount, setEventCount] = useState<{ scope: string; total: number } | null>(null);
  const [summaryStatus, setSummaryStatus] = useState({count:0,busy:false});
  const [summarySelection,setSummarySelection] = useState<SummaryMessage[]>([]);
  const [summaryPickRequest,setSummaryPickRequest] = useState(0);
  const [settings, setSettings] = useState<Settings | null>(null);
  const accountId = selectedSession?.accountId ?? null;
  const sourceLabel = selectedSession?.source === 'whatsapp' ? 'WhatsApp' : t("微信");
  const backupScope = useMemo(() => ({}), [runtime.context, confirmedKey, settings?.devify?.base_url, settings?.devify?.active_space_id, settings?.user_settings_revision]);
  const [uploadStates, setUploadStates] = useState<{ owner: object; badges: Record<string, UploadState> }>();
  const [syncing, setSyncing] = useState(false);
  const [syncNotice, setSyncNotice] = useState('');
  const [syncNoticeError, setSyncNoticeError] = useState(false);
  const [syncNoticeUploading, setSyncNoticeUploading] = useState(false);
  const [syncScopeConfirmation, setSyncScopeConfirmation] = useState<string | null>(null);
  const [syncNoticePending, setSyncNoticePending] = useState(false);
  const [syncToastVisible, setSyncToastVisible] = useState(false);
  const [syncBatchIds, setSyncBatchIds] = useState<number[]>([]);
  const [loadingScope, setLoadingScope] = useState<object | 'global' | null>('global');
  const [refreshingAccounts, setRefreshingAccounts] = useState(() => new Set<string>());
  const [busyRefresh, setBusyRefresh] = useState<{ scope: object; attempts: number; manual: boolean }>();
  const [refreshError, setRefreshError] = useState<{ accountId: string; issue: WechatRefreshIssue } | null>(null);
  const [messageRevisions, setMessageRevisions] = useState<Record<string, number>>({});
  useEffect(() => {
    if (!wechatRecovery) return;
    const { accountId } = wechatRecovery;
    setRefreshError(current => current?.accountId === accountId ? null : current);
    setMessageRevisions(current => ({ ...current, [accountId]: (current[accountId] ?? 0) + 1 }));
  }, [wechatRecovery]);
  const [eventsLoading, setEventsLoading] = useState(false);
  const [eventRefresh, setEventRefresh] = useState(0);
  const [loadError, setLoadError] = useState<{ message: string; refreshScope?: object } | null>(null);
  const [eventsError, setEventsError] = useState('');
  const [rawMounted, setRawMounted] = useState(false);
  const loadGeneration = useRef(0);
  const refreshLocks = useRef(new Set<string>());
  // The raw pane reports loaded and selected messages to the conversation header.
  const [chatState, setChatState] = useState({ accountId: '', username: null as string | null, messages: 0, selected: 0, agentReady: false, agentName: '', agentModel: '' });
  const showingSelectedMessages = chatState.accountId === accountId && chatState.username === selectedSession?.username;
  const [evidence, setEvidence] = useState<EvidenceTarget | null>(null);
  // Read messages only for the selected conversation, including the initial first chat.
  useEffect(() => { if (selectedSession && view === 'raw') setRawMounted(true); }, [selectedSession, view]);
  const [moreSessionsErrors, setMoreSessionsErrors] = useState<Record<string, string>>({});
  const [loadingSource, setLoadingSource] = useState<string | null>(null);
  const sessionOffsets = useRef(new Map<string, SessionPage>());
  const activeOffsets = [...sessionOffsets.current.values()].filter(entry => (entry.account.source ?? 'wechat') === activeSource);
  const hasMoreSessions = activeOffsets.some(entry => !entry.exhausted);
  const moreLock = useRef(false);
  const pauseAutoPage = useRef(new Set<string>());

  const rememberPageAnchor = useCallback((source: string) => {
    const list = sessionList.current;
    if (filterRef.current !== 'all' || activeSourceRef.current !== source || !list?.scrollTop) return;
    const top = list.getBoundingClientRect().top;
    const anchor = [...list.querySelectorAll<HTMLElement>('[data-session-key]')].find(node => node.getBoundingClientRect().bottom > top);
    if (anchor) pageAnchor.current = { source, key: anchor.dataset.sessionKey!, top: anchor.getBoundingClientRect().top };
  }, []);

  const load = useCallback(async (refresh?: { scope: object; isCurrent: () => boolean; accountId?: string; preservePages: boolean }) => {
    if (!isTauri() || !visible || !presentedRef.current) return;
    const configured: string[] | null = JSON.parse(configuredKey);
    if (!configured) return;
    const generation = ++loadGeneration.current;
    const isCurrent = () => presentedRef.current && generation === loadGeneration.current && (!refresh || refresh.isCurrent());
    const reportError = (message: string) => setLoadError({ message, refreshScope: refresh?.scope });
    setLoadingScope(refresh?.scope ?? 'global'); setLoadingSource(null);
    if (!refresh) setLoadError(null);
    if (!refresh?.preservePages) setMoreSessionsErrors({});
    try {
      const [stored, found] = await Promise.all([invoke<Settings>('chat_display_settings'), invoke<ChatAccount[]>('chat_accounts')]);
      if (!isCurrent()) return;
      const connections = stored.connectors ?? {};
      const accounts = (found ?? []).filter(account => configured.includes(account.id)).filter(account => account.source === 'whatsapp'
        ? connections.whatsapp_enabled !== false
        : connections.wechat_enabled !== false);

      if (refresh?.preservePages) {
        const account = accounts.find(item => item.id === refresh.accountId);
        if (!account) { reportError(t("无法读取会话。")); return; }
        const previous = sessionOffsets.current.get(account.id);
        const source = account.source ?? 'wechat';
        const refreshHeadOnly = (previous?.offset ?? 0) > SESSION_REFRESH_BATCH_SIZE;
        const rows: OwnedSession[] = [];
        const pageToken = crypto.randomUUID();
        let offset = 0;
        let exhausted = false;
        // A large list keeps its frozen continuation. Refresh the head without
        // walking the older loaded pages or restarting their activity order.
        const windowSize = Math.min(SESSION_REFRESH_BATCH_SIZE, Math.max(previous?.offset ?? 0, SESSION_PAGE_SIZE));
        do {
          const limit = Math.min(SESSION_REFRESH_BATCH_SIZE, windowSize - offset);
          const page = await invoke<Session[]>('chat_sessions', { accountId: account.id, limit, offset, ...(!refreshHeadOnly && { pageToken }) });
          if (!isCurrent()) return;
          rows.push(...page.map(row => ({ ...row, accountId: account.id, source })));
          exhausted = page.length < limit;
          offset += page.length;
        } while (!exhausted && offset < windowSize);
        if (!refreshHeadOnly) sessionOffsets.current.set(account.id, { account, offset, exhausted, pageToken });
        rememberPageAnchor(source);
        const selected = selectedSessionRef.current;
        setSessions(current => {
          const previous = selected?.accountId === account.id
            ? current.find(row => row.accountId === account.id && row.username === selected.username && row.previewFromMessages)
            : undefined;
          const refreshed = previous ? rows.map(row => row.username === previous.username ? keepReadablePreview(row, previous) : row) : rows;
          const retained = refreshHeadOnly ? current : current.filter(row => row.accountId !== account.id);
          return orderedSessions([...retained, ...refreshed]);
        });
        setSelectedSession(current => current?.accountId === account.id
          ? rows.find(row => row.username === current.username) ?? current : current);
        setLoadError(null);
        setEventRefresh(value => value + 1);
        return true;
      }

      const results = await Promise.allSettled(accounts.map(async account => {
        const pageToken = crypto.randomUUID();
        return { account, pageToken, sessions: await invoke<Session[]>('chat_sessions', { accountId: account.id, limit: SESSION_PAGE_SIZE, pageToken }) };
      }));
      if (!isCurrent()) return;
      // A source can disappear between sync and the session read. Keep the loaded history.
      if (refresh?.accountId && !results.some(result => result.status === 'fulfilled' && result.value.account.id === refresh.accountId)) {
        reportError(t("微信聊天记录未能刷新"));
        return;
      }
      const list = orderedSessions(results.flatMap(result => result.status === 'fulfilled'
        ? (result.value.sessions ?? []).map(session => ({ ...session, accountId: result.value.account.id, source: result.value.account.source ?? 'wechat' })) : []));
      const failed = results.flatMap((result, index) => result.status === 'rejected' ? [accounts[index].source === 'whatsapp' ? 'WhatsApp' : t("微信")] : []);
      setSettings(stored);
      setConnectedAccounts(accounts);
      setLoadedConnectionScope(connectionScope);
      pauseAutoPage.current.clear();
      const selected = selectedSessionRef.current;
      const canKeepSelected = selected && accounts.some(account => account.id === selected.accountId)
        && stored.chat?.allowed_usernames?.[selected.accountId]?.includes(selected.username);
      setSessions(current => {
        if (!canKeepSelected) return list;
        const matchesSelected = (item: OwnedSession) => item.accountId === selected.accountId && item.username === selected.username;
        const previous = current.find(matchesSelected) ?? selected;
        // The list index may be ahead of or behind the readable message database.
        // Keep the open chat on its last successful message read until the next one commits.
        if (!list.some(matchesSelected)) return [...list, previous];
        if (!previous.previewFromMessages) return list;
        return list.map(item => matchesSelected(item)
          ? keepReadablePreview(item, previous)
          : item);
      });
      const available = [...new Set(accounts.map(item => item.source ?? 'wechat'))];
      const source = available.includes(activeSourceRef.current) ? activeSourceRef.current : list[0]?.source ?? available[0] ?? '';
      activeSourceRef.current = source;
      setActiveSource(source);
      sessionOffsets.current = new Map(results.flatMap(result => {
        if (result.status === 'rejected') return [];
        const { account, sessions, pageToken } = result.value;
        const exhausted = sessions.length < SESSION_PAGE_SIZE;
        return [[account.id, { account, offset: sessions.length, exhausted, pageToken }] as const];
      }));
      setSelectedSession(current => {
        const remembered = current?.source === source ? current : platformMemory.current.get(source)?.session;
        // A refreshed first page does not prove a previously selected chat was deleted.
        return list.find(item => item.accountId === remembered?.accountId && item.username === remembered?.username)
          ?? (remembered && accounts.some(account => account.id === remembered.accountId)
            && stored.chat?.allowed_usernames?.[remembered.accountId]?.includes(remembered.username)
            ? remembered : list.find(item => item.source === source) ?? null);
      });
      if (failed.length) reportError(tf("{0}会话读取失败，请刷新重试。", [...new Set(failed)].join('、')));
      else setLoadError(null);
      setEventRefresh(value => value + 1);
      return true;
    } catch (reason) { if (isCurrent()) reportError(String(reason)); }
    finally { if (generation === loadGeneration.current) setLoadingScope(null); }
  }, [visible, connectionScope, configuredKey, rememberPageAnchor]);
  useLayoutEffect(() => () => { loadGeneration.current += 1; }, [connectionScope]);
  useEffect(() => {
    const configured: string[] = JSON.parse(configuredKey) ?? [];
    setConnectedAccounts(current => current.filter(account => configured.includes(account.id)));
    setSessions(current => current.filter(session => configured.includes(session.accountId)));
    setSelectedSession(current => current && configured.includes(current.accountId) ? current : null);
    for (const id of sessionOffsets.current.keys()) if (!configured.includes(id)) sessionOffsets.current.delete(id);
    if (visible && presentedRef.current) void load();
    else if (visible) setLoadingScope(null);
    return () => { loadGeneration.current += 1; };
  }, [configuredKey, load, visible]);

  const refreshAccount = connectedAccounts.find(account => account.id === accountId)
    ?? pickAccount(connectedAccounts.filter(account => (account.source ?? 'wechat') === activeSource), settings?.active_account_id);
  const refreshAccountId = refreshAccount?.id;
  const refreshIsWechat = Boolean(refreshAccount && (refreshAccount.source ?? 'wechat') === 'wechat');
  const refreshIssue = refreshError?.accountId === refreshAccountId ? refreshError?.issue : undefined;
  const recoveryPhase = runtime.sources?.find(source => source.account_id === refreshAccountId)?.recovery_phase;
  useEffect(() => {
    if (recoveryPhase === 'recovered' || recoveryPhase === 'backup_succeeded') {
      setRefreshError(current => current && current.accountId === refreshAccountId && current.issue.needsKeys ? null : current);
    }
  }, [recoveryPhase, refreshAccountId]);
  const [avatarRevisions, setAvatarRevisions] = useState<Partial<Record<string, number>>>({});
  useEffect(() => {
    // Keep a single invalidation listener across hides. No image read is
    // needed until the account is visible, but its cached faces can go stale.
    if (!isTauri()) return;
    let active = true;
    let unsubscribe: (() => void) | undefined;
    void listen<{ account_id: string }>('wechat-avatars-updated', ({ payload: { account_id } }) => {
      if (active) setAvatarRevisions(current => ({ ...current, [account_id]: (current[account_id] ?? 0) + 1 }));
    }, { target: 'main' }).then(unlisten => {
      if (active) unsubscribe = unlisten;
      else unlisten();
    }).catch(() => undefined);
    return () => { active = false; unsubscribe?.(); };
  }, []);
  const refreshScope = useMemo(() => ({}), [refreshAccountId, displayActive, runtime.context, configuredKey]);
  const loading = loadingScope === 'global' || loadingScope === refreshScope;
  const refreshing = refreshAccountId !== undefined && refreshingAccounts.has(refreshAccountId);
  const waitingRefresh = busyRefresh?.scope === refreshScope ? busyRefresh : undefined;
  const busyAttempts = waitingRefresh?.attempts ?? 0;
  const waitingManual = waitingRefresh?.manual ?? false;
  const activeRefreshScope = useRef<object | null>(null);
  const appliedSessionSnapshot = useRef<string>();
  useLayoutEffect(() => {
    activeRefreshScope.current = refreshScope;
    return () => { activeRefreshScope.current = null; };
  }, [refreshScope]);
  // Invalidate in-flight reads on hide, but keep the last successfully applied
  // revision for this account so an unchanged WeChat snapshot needs no reread.
  useLayoutEffect(() => {
    appliedSessionSnapshot.current = undefined;
    failedMessageRefresh.current = undefined;
  }, [refreshAccountId, runtime.context, configuredKey]);
  const currentLoadError = loadError?.refreshScope && loadError.refreshScope !== refreshScope ? null : loadError;
  const refreshSessions = useCallback(async (mode: 'manual' | 'automatic' | 'retry' = 'manual') => {
    const isCurrent = () => activeRefreshScope.current === refreshScope;
    if (!isTauri() || !displayActive || !isCurrent() || loading || moreLock.current) return;
    const id = refreshAccountId;
    if (!id) { await load(); return; }
    if (refreshLocks.current.has(id)) return;
    refreshLocks.current.add(id);
    setRefreshingAccounts(new Set(refreshLocks.current));
    const generation = loadGeneration.current;
    const manual = mode !== 'automatic' || waitingManual;
    try {
      let revision: string | undefined;
      if (refreshIsWechat) {
        const result = await syncWechatForRefresh(id, manual ? 'manual' : 'automatic');
        if (!isCurrent() || generation !== loadGeneration.current) return;
        if ('busy' in result) {
          const attempts = Math.min(busyAttempts + 1, WECHAT_BUSY_RETRY_DELAYS.length + 1);
          if (attempts !== busyAttempts || manual !== waitingManual) {
            setBusyRefresh({ scope: refreshScope, attempts, manual });
          }
          return;
        }
        if (busyAttempts) setBusyRefresh(undefined);
        if ('issue' in result) { setRefreshError({ accountId: id, issue: result.issue }); return; }
        revision = result.revision;
      }
      setRefreshError(current => current?.accountId === id ? null : current);
      if (!manual && refreshIsWechat && revision === appliedSessionSnapshot.current && !refreshIssue) {
        const selected = selectedSessionRef.current;
        if (selected?.accountId !== id || failedMessageRefresh.current !== sessionKey(id, selected.username)) return;
      } else {
        const loaded = await load({
          scope: refreshScope, isCurrent,
          accountId: id,
          preservePages: mode !== 'manual' || busyAttempts > 0,
        });
        if (!loaded || !isCurrent() || generation + 1 !== loadGeneration.current) return;
        appliedSessionSnapshot.current = revision;
      }
      failedMessageRefresh.current = undefined;
      setMessageRevisions(current => ({ ...current, [id]: (current[id] ?? 0) + 1 }));
    } finally {
      refreshLocks.current.delete(id);
      setRefreshingAccounts(new Set(refreshLocks.current));
    }
  }, [displayActive, refreshScope, loading, refreshAccountId, refreshIsWechat, refreshIssue, busyAttempts, waitingManual, load]);
  // Keep inactive accounts lazy. A cancelled read on a fast platform switch
  // must still be eligible when that account is selected again.
  const resumePending = useRef<Set<string> | null>(null);
  useEffect(() => {
    if (!presented) {
      resumePending.current = new Set<string>(JSON.parse(configuredKey) ?? []);
      return;
    }
    const pending = resumePending.current;
    if (!displayActive || loading || refreshing || !pending) return;
    if (!refreshAccountId) {
      resumePending.current = null;
      void load();
      return;
    }
    if (!pending.delete(refreshAccountId)) return;
    void refreshSessions('automatic').finally(() => {
      if (activeRefreshScope.current !== refreshScope) pending.add(refreshAccountId);
    });
  }, [presented, configuredKey, displayActive, loading, refreshing, refreshAccountId, refreshScope, refreshSessions, load]);
  useEffect(() => {
    if (!isTauri() || !displayActive || !refreshIsWechat || (refreshIssue?.needsKeys && recoveryPhase !== 'failed' && !busyAttempts)) return;
    const timer = window.setInterval(() => {
      if (!document.hidden) void refreshSessions('automatic');
    }, WECHAT_BUSY_RETRY_DELAYS[busyAttempts - 1] ?? 30_000);
    return () => window.clearInterval(timer);
  }, [displayActive, refreshIsWechat, refreshIssue?.needsKeys, recoveryPhase, busyAttempts, refreshSessions]);

  const retryLoad = () => {
    if (loading || refreshing) return;
    if (currentLoadError?.refreshScope) void refreshSessions('retry');
    else void load();
  };

  const loadMoreSessions = async (source: string) => {
    if (!visible || loading || moreLock.current || (refreshAccountId && refreshLocks.current.has(refreshAccountId))) return;
    moreLock.current = true; setLoadingScope('global'); setMoreSessionsErrors(current => ({ ...current, [source]: '' })); setLoadingSource(source);
    const generation = ++loadGeneration.current;
    const isCurrent = () => generation === loadGeneration.current && activeSourceRef.current === source;
    try {
      const added: OwnedSession[] = [];
      const pages = new Map<string, SessionPage>();
      const restarted = new Set<string>();
      for (const [id, entry] of sessionOffsets.current) {
        if ((entry.account.source ?? 'wechat') !== source || entry.exhausted) continue;
        let { offset, pageToken } = entry;
        let limit = SESSION_PAGE_SIZE;
        let rows: Session[];
        try {
          rows = await invoke<Session[]>('chat_sessions', { accountId: id, limit, offset, pageToken });
        } catch (reason) {
          if (!isCurrent()) return;
          if (nativeErrorCode(reason) !== 'SESSION_PAGE_EXPIRED') throw reason;
          // Rebuild a bounded prefix, not every loaded page, and leave the reader open.
          offset = 0;
          limit = SESSION_REFRESH_BATCH_SIZE;
          pageToken = crypto.randomUUID();
          rows = await invoke<Session[]>('chat_sessions', { accountId: id, limit, offset, pageToken });
          restarted.add(id);
        }
        if (!isCurrent()) return;
        added.push(...rows.map(row => ({ ...row, accountId: id, source })));
        pages.set(id, { account: entry.account, offset: offset + rows.length, exhausted: rows.length < limit, pageToken });
      }
      // Commit offsets only after the whole page succeeds, so a retry cannot skip rows.
      for (const [id, page] of pages) sessionOffsets.current.set(id, page);
      // Clamping scroll to the rebuilt prefix must not trigger another automatic recovery.
      if (restarted.size) pauseAutoPage.current.add(source);
      else pauseAutoPage.current.delete(source);
      rememberPageAnchor(source);
      setSessions(current => {
        if (!restarted.size) return orderedSessions([...current, ...added]);
        const selected = selectedSessionRef.current;
        const preview = current.find(row => row.accountId === selected?.accountId && row.username === selected?.username && row.previewFromMessages);
        return orderedSessions([...current.filter(row => !restarted.has(row.accountId)), ...added.map(row =>
          preview && restarted.has(row.accountId) && row.accountId === preview.accountId && row.username === preview.username
            ? keepReadablePreview(row, preview) : row)]);
      });
    } catch (reason) { if (isCurrent()) setMoreSessionsErrors(current => ({ ...current, [source]: String(reason) })); }
    finally { moreLock.current = false; if (generation === loadGeneration.current) { setLoadingScope(null); setLoadingSource(null); } }
  };

  const eventSpaceId = settings?.devify?.active_space_id;
  const eventUsername = selectedSession?.username;
  const eventScope = JSON.stringify([runtime.context, settings?.devify?.base_url, eventSpaceId, accountId, eventUsername]);
  const showEvents = view === 'events';
  useEffect(() => {
    let cancelled = false;
    setEventsError('');
    const canRead = isTauri() && displayActive && eventSpaceId && eventUsername && accountId;
    setEventsLoading(Boolean(canRead && showEvents));
    if (!canRead) return;
    void (async () => {
      try {
        const { conversation } = await invoke<{ conversation: { id: number } | null }>('chat_remote_lookup', { accountId, username: eventUsername });
        if (cancelled) return;
        // The native command only fetches one page when a page size is explicit.
        const result = conversation
          ? await invoke<Page<EventItem>>('devify_analysis_list', {
              kind: 'events', spaceId: eventSpaceId, page: 1, conversationId: conversation.id,
              ...(!showEvents && { pageSize: 1 }),
            })
          : { list: [], pagination: { total: 0 } };
        if (cancelled) return;
        const total = result.pagination?.total;
        setEventCount(typeof total === 'number' && Number.isSafeInteger(total) && total >= 0 ? { scope: eventScope, total } : null);
        if (showEvents) { setEventsScope(eventScope); setEvents(result.list ?? []); }
      } catch (reason) {
        if (cancelled) return;
        setEventCount(null);
        if (showEvents) setEventsError(String(reason));
      } finally {
        if (!cancelled && showEvents) setEventsLoading(false);
      }
    })();
    return () => { cancelled = true; };
  }, [eventScope, eventSpaceId, accountId, eventUsername, eventRefresh, displayActive, showEvents]);

  useEffect(() => {
    if (!displayActive || !eventsError || nativeErrorCode(eventsError) === 'AUTH_SESSION_EXPIRED') return;
    const retry = () => setEventRefresh(value => value + 1);
    const timer = window.setTimeout(retry, 30000);
    window.addEventListener('online', retry);
    return () => { window.clearTimeout(timer); window.removeEventListener('online', retry); };
  }, [displayActive, eventsError]);

  useEffect(()=>{setSummarySelection([]);setSummaryPickRequest(0);},[accountId]);

  const platformSessions = useMemo(() => sessions.filter(session => session.source === activeSource)
    .sort((a, b) => (b.last_time ?? 0) - (a.last_time ?? 0)), [sessions, activeSource]);
  useEffect(() => {
    const anchor = pageAnchor.current;
    pageAnchor.current = null;
    if (!anchor || anchor.source !== activeSource || !sessionList.current) return;
    const node = [...sessionList.current.querySelectorAll<HTMLElement>('[data-session-key]')].find(item => item.dataset.sessionKey === anchor.key);
    if (node) sessionList.current.scrollTop += node.getBoundingClientRect().top - anchor.top;
  }, [sessions, activeSource]);
  const activeUploads = settings?.has_active_uploads === true;
  const pendingFilter = filter === 'pending';
  const pendingAccounts = JSON.stringify([...new Set(connectedAccounts.filter(account => (account.source ?? 'wechat') === activeSource).map(account => account.id))].sort());
  const pendingScope = useMemo(() => {
    const accounts: string[] = JSON.parse(pendingAccounts);
    return { accounts, enabled: isTauri() && displayActive && !!runtime.context && loadedConnectionScope === connectionScope && accounts.length > 0 };
  }, [pendingAccounts, activeSource, displayActive, runtime.context, connectionScope, loadedConnectionScope, settings?.active_account_id, backupScope]);
  const pending = usePendingSessions(pendingScope, pendingFilter ? appliedQuery.trim() : null,
    pendingFilter && query.trim() !== appliedQuery.trim(), runtime.revision, eventRefresh,
    Boolean(runtime.running || activeUploads || syncing || syncNoticePending));
  const searchAccounts = useMemo(() => connectedAccounts.filter(account => (account.source ?? 'wechat') === activeSource), [connectedAccounts, activeSource]);
  const keyword = appliedQuery.trim();
  const searching = !pendingFilter && !!query.trim();
  const waitingSearch = searching && query.trim() !== keyword;
  const search = useSessionSearch(searchAccounts, keyword, searching && !waitingSearch && displayActive
    && loadedConnectionScope === connectionScope, connectionScope, searchRefresh);
  const visibleSessions = useMemo(() => {
    if (pendingFilter) return orderedSessions(pending.rows.map(({ accountId, session, badge }) => ({ ...session, accountId, source: activeSource, pendingBadge: badge })));
    if (searching) return waitingSearch ? [] : orderedSessions(search.rows);
    return platformSessions;
  }, [platformSessions, searching, waitingSearch, search.rows, pendingFilter, pending.rows, activeSource]);
  const rows = useListWindow(sessionList, visibleSessions.length, SESSION_ROW_HEIGHT);
  const badgeSessions = useMemo(() => {
    if (pendingFilter || loadedConnectionScope !== connectionScope) return [];
    if (searching) return visibleSessions.slice(rows.start, rows.end);
    if (platformSessions.length <= UPLOAD_STATE_BATCH_SIZE) return platformSessions;
    // Bound repeated deep reads to the current viewport and the newly loaded
    // page, keeping earlier confirmed badges rather than rereading all pages.
    const near = Math.min(rows.start, platformSessions.length - 1);
    const seen = new Map<string, OwnedSession>();
    for (const item of [...platformSessions.slice(near, near + SESSION_PAGE_SIZE), ...platformSessions.slice(-SESSION_PAGE_SIZE)]) {
      seen.set(sessionKey(item.accountId, item.username), item);
    }
    return [...seen.values()];
  }, [platformSessions, visibleSessions, rows.start, rows.end, searching, pendingFilter, loadedConnectionScope, connectionScope]);

  // Read badges only for the displayed platform. A slow scan cannot overlap another
  // scan or commit after a platform/account/space change.
  const uploadStateReading = useRef(false);
  const [badgeRetry, setBadgeRetry] = useState(0);
  const badgeKeys = JSON.stringify(badgeSessions.map(item => sessionKey(item.accountId, item.username)));
  const uploadStateScope = useMemo(() => ({}), [displayActive, backupScope, connectionScope, activeSource, pendingFilter, badgeKeys]);
  const currentUploadStateScope = useRef<object>();
  useLayoutEffect(() => {
    currentUploadStateScope.current = uploadStateScope;
    return () => { currentUploadStateScope.current = undefined; };
  }, [uploadStateScope]);
  const refreshUploadState = useCallback(async () => {
    if (!displayActive || !isTauri() || !badgeSessions.length || uploadStateReading.current || currentUploadStateScope.current !== uploadStateScope) return;
    uploadStateReading.current = true;
    const scope = uploadStateScope;
    try {
      const next: Record<string, UploadState> = {};
      for (const id of new Set(badgeSessions.map(item => item.accountId))) {
        const usernames = badgeSessions.filter(session => session.accountId === id).map(session => session.username);
        for (let i = 0; i < usernames.length; i += UPLOAD_STATE_BATCH_SIZE) {
          const items = await invoke<UploadState[]>('wechat_upload_state', { accountId: id, usernames: usernames.slice(i, i + UPLOAD_STATE_BATCH_SIZE) });
          if (currentUploadStateScope.current !== scope) return;
          for (const item of items) next[sessionKey(id, item.username)] = item;
        }
      }
      if (currentUploadStateScope.current === scope) setUploadStates(current => {
        const retained = new Set([...sessions, ...visibleSessions].map(session => sessionKey(session.accountId, session.username)));
        const merged = Object.fromEntries(Object.entries(current?.owner === backupScope ? current.badges : {}).filter(([key]) => retained.has(key)));
        for (const session of badgeSessions) delete merged[sessionKey(session.accountId, session.username)];
        return { owner: backupScope, badges: { ...merged, ...next } };
      });
    } catch { /* retain last-confirmed badges on read failure */ }
    finally {
      uploadStateReading.current = false;
      // A new platform may have become visible while this scan was in flight.
      if (currentUploadStateScope.current && currentUploadStateScope.current !== scope) setBadgeRetry(value => value + 1);
    }
  }, [displayActive, sessions, visibleSessions, badgeSessions, backupScope, uploadStateScope]);
  useEffect(() => {
    if (!displayActive || pendingFilter) return;
    void refreshUploadState();
    const timer = window.setInterval(() => void refreshUploadState(), activeUploads || syncNoticePending ? 5000 : 60000);
    return () => window.clearInterval(timer);
  }, [displayActive, pendingFilter, refreshUploadState, activeUploads, syncNoticePending, badgeRetry]);

  const resetListScroll = () => {
    if (sessionList.current) sessionList.current.scrollTop = 0;
    rows.measure();
  };
  const selectFilter = (next: Filter) => {
    if (next === filter) return;
    resetListScroll();
    setFilter(next);
  };

  const selectPlatform = (source: string) => {
    if (source === activeSource) return;
    platformMemory.current.set(activeSource, { session: selectedSession, scrollTop: sessionList.current?.scrollTop ?? 0, query, filter });
    const previous = platformMemory.current.get(source);
    const remembered = previous?.session;
    activeSourceRef.current = source;
    setActiveSource(source);
    setSelectedSession(remembered && connectedAccounts.some(account => account.id === remembered.accountId)
      && settings?.chat?.allowed_usernames?.[remembered.accountId]?.includes(remembered.username)
      ? sessions.find(item => item.accountId === remembered.accountId && item.username === remembered.username) ?? remembered
      : sessions.find(item => item.source === source) ?? null);
    setQuery(previous?.query ?? ''); setFilter(previous?.filter ?? 'all');
  };
  useEffect(() => {
    if (sessionList.current) {
      sessionList.current.scrollTop = platformMemory.current.get(activeSource)?.scrollTop ?? 0;
      rows.measure();
    }
  }, [activeSource]);
  const latestActivity = Math.max(0, platformSessions[0]?.last_time ?? 0);
  useEffect(() => {
    if (visible && activeSource) setSeenActivity(current => (current[activeSource] ?? 0) >= latestActivity ? current : { ...current, [activeSource]: latestActivity });
  }, [activeSource, latestActivity, visible]);
  const wechatLabel = t('微信');
  const platforms = useMemo(() => [...new Set(connectedAccounts.map(account => account.source ?? 'wechat'))].sort().map(source => ({
    id: source, label: source === 'whatsapp' ? 'WhatsApp' : wechatLabel, icon: source === 'whatsapp' ? whatsappIcon : wechatIcon,
    updated: source !== activeSource && sessions.some(session => session.source === source && (session.last_time ?? 0) > (seenActivity[source] ?? 0)),
  })), [connectedAccounts, activeSource, sessions, seenActivity, wechatLabel]);

  const syncNow = async (scopeConfirmation?: string) => {
    if (syncing) return;
    setSyncScopeConfirmation(null); setSyncBatchIds([]); setSyncing(true); setSyncNotice(''); setSyncNoticeError(false); setSyncNoticeUploading(false); setSyncNoticePending(false); setSyncToastVisible(true);
    try {
      const result = await invoke<SyncResult>('devify_sync_now', { scopeConfirmation });
      setSyncNoticeError(Boolean(result.error));
      const ids = result.batch_ids ?? [];
      setSyncBatchIds(result.error ? [] : ids);
      setSyncNoticePending(!result.error && ids.length > 0);
      setSyncNotice(result.error
        ? result.message_count
          ? tf("已提交 {0} 条记录，部分会话未完成。{1}", result.message_count, syncErrorMessage(result.error))
          : tf("本次未提交记录。{0}", syncErrorMessage(result.error))
        : result.message_count
          ? ids.length ? tf("已提交 {0} 条记录，等待服务端处理。", result.message_count) : tf("已提交 {0} 条记录，请在任务中查看状态。", result.message_count)
          : t("没有需要提交的新记录。"));
      pending.refresh();
      await refreshUploadState();
    } catch (reason) {
      const confirmation = /^SYNC_SCOPE_CONFIRM:([a-f0-9]{64})$/.exec(String(reason));
      const uploading = nativeErrorCode(reason) === 'ACCOUNT_UPLOAD_BUSY';
      setSyncNoticeUploading(uploading);
      setSyncNoticeError(!uploading);
      if (confirmation) {
        setSyncScopeConfirmation(confirmation[1]);
        setSyncNotice(t("当前账号和空间没有可用的同步进度。请先检查首次上传范围，再开始同步。"));
      } else {
        setSyncNotice(syncErrorMessage(reason));
      }
    }
    finally { setSyncing(false); }
  };

  const firstBackupStarted = useRef(false);
  useEffect(() => {
    if (!startFirstBackup || firstBackupStarted.current) return;
    firstBackupStarted.current = true;
    onFirstBackupStarted?.();
    void syncNow();
  }, [startFirstBackup]);

  useEffect(() => {
    if (!displayActive || !syncBatchIds.length) return;
    let active = true;
    let timer: number | undefined;
    const poll = async () => {
      try {
        const batches = await Promise.all(syncBatchIds.map(batchId => invoke<SyncBatchStatus>('devify_upload_status', { batchId })));
        if (!active) return;
        const status = syncFeedback(batches);
        if (status === 'processing') { timer = window.setTimeout(() => void poll(), 5000); return; }
        setSyncBatchIds([]); setSyncNoticePending(false);
        if (status === 'completed') {
          setSyncNotice(t("服务端已完成处理。"));
          void refreshUploadState();
        } else {
          setSyncNoticeError(true);
          const failed = batches.find(batch => ['failed', 'cancelled'].includes(batch.status));
          setSyncNotice(status === 'unknown' ? t("暂时无法确认服务端处理状态，请查看任务。") : failed?.error_message ? tf("服务端处理未完成：{0}", errorText(failed.error_message)) : t("服务端处理未完成，请查看任务。"));
        }
        pending.refresh();
      } catch {
        if (!active) return;
        setSyncBatchIds([]); setSyncNoticePending(false); setSyncNoticeError(true);
        setSyncNotice(t("暂时无法确认服务端处理状态，请查看任务。"));
      }
    };
    void poll();
    return () => { active = false; if (timer !== undefined) window.clearTimeout(timer); };
  }, [displayActive, syncBatchIds, refreshUploadState, pending.refresh]);

  useEffect(() => {
    if (!displayActive || syncing || syncNoticePending || syncNoticeError || !syncNotice) return;
    const timer = window.setTimeout(() => { setSyncToastVisible(false); setSyncNotice(''); }, 4000);
    return () => window.clearTimeout(timer);
  }, [displayActive, syncing, syncNoticePending, syncNoticeError, syncNotice]);

  const scopedEvents = eventsScope === eventScope ? events : [];
  const scopedEventCount = eventCount?.scope === eventScope ? eventCount.total : null;

  const openEventPage = (eventId: number) => {
    if (onOpenEvent) onOpenEvent(eventId);
    else { setView('events'); }
  };

  if (!isTauri()) return null;

  const conversation = selectedSession?.display ?? platforms.find(platform => platform.id === activeSource)?.label ?? t("聊天");
  const sessionMeta = (session: OwnedSession) => {
    const state = pendingFilter ? session.pendingBadge : uploadStates?.owner === backupScope
      ? uploadStates.badges[sessionKey(session.accountId, session.username)] : undefined;
    if (state?.state === 'pending') return { text: state.new_messages ? tf("本机新增待上传 · {0} 条", state.new_messages) : t("本机新增待上传"), tone: 'pending' };
    if (state?.state === 'local') return { text: t("待首次备份"), tone: 'pending' };
    if (state?.state === 'processing') return { text: t("已提交 · 等待服务端处理"), tone: 'pending' };
    if (state?.state === 'failed') return { text: t("上传失败 · 请检查任务"), tone: 'pending' };
    if (state?.state === 'history_failed') return { text: t("历史任务未完成 · 请检查任务"), tone: 'pending' };
    if (state?.state === 'synced') return { text: t("已同步 · 最近确认"), tone: 'synced' };
    return { text: t("同步状态待确认"), tone: 'local' };
  };
  const { pendingCount, selectedCount } = pending;
  const overviewLabel = !activeSource
    ? tf("{0} 个会话", platformSessions.length)
    : pending.complete
      ? tf("{0} 个会话 · {1} 个待传", selectedCount, pendingCount)
      : [selectedCount === undefined ? '' : tf("{0} 个会话", selectedCount),
          pending.readFailed ? t("待传统计暂不可用")
            : pendingCount === undefined ? t("正在检查待传会话…")
            : tf("已发现 {0} 个待传 · 检查中", pendingCount),
        ].filter(Boolean).join(' · ');
  const listLoading = pendingFilter ? pending.loading || (!pendingScope.enabled && loading) : searching ? waitingSearch || search.loading : loading;
  const listHasMore = pendingFilter ? pending.hasMore : searching ? search.hasMore : hasMoreSessions;
  const moreError = pendingFilter
    ? pending.moreFailed ? t("无法读取更多待传会话。") : ''
    : searching ? search.error : moreSessionsErrors[activeSource];
  const loadNextPage = pendingFilter ? pending.loadMore : searching ? search.loadMore : () => { void loadMoreSessions(activeSource); };

  return <div className="chat-workbench">
    <aside className="chat-workbench-sidebar">
      <header className="chat-workbench-sidebar-head">
        <h1>{t("聊天")}</h1>
        <div className="chat-workbench-header-actions"><button type="button" className="chat-workbench-add" onClick={() => setAddingSession(true)} aria-label={t("添加会话")} title={t("添加会话")}><span aria-hidden="true">＋</span></button></div>
        <p role="status">{loading && !activeSource ? t("正在读取会话…") : overviewLabel}</p>
      </header>
      <ChatPlatformBar platforms={platforms} selected={activeSource} onSelect={selectPlatform} onAddPlatform={onAddPlatform} visible={displayActive}/>
      <input className="chat-workbench-search" value={query} onChange={event => {
        if (event.target.value.trim() !== query.trim()) resetListScroll();
        setQuery(event.target.value);
      }} placeholder={t("搜索会话")}/>
      <div className="chat-workbench-filters">
        <button type="button" className={!pendingFilter ? 'active' : ''} aria-pressed={!pendingFilter} onClick={() => selectFilter('all')}>{t("全部")} <small>{selectedCount ?? platformSessions.length}</small></button>
        <button type="button" className={pendingFilter ? 'active' : ''} aria-pressed={pendingFilter} onClick={() => selectFilter('pending')}>{t("待传")} <small>{pendingCount === undefined || pending.readFailed ? '—' : `${pendingCount}${pending.complete ? '' : '+'}`}</small></button>
      </div>
      <div className="chat-workbench-session-label"><span>{t("会话 ·")} {visibleSessions.length}</span><span className="chat-workbench-list-tools">{refreshing || busyAttempts > 0 ? <span role="status">{t("正在刷新…")}</span> : t("按最后更新")} <button type="button" className="chat-workbench-refresh" onClick={() => { setSearchRefresh(value => value + 1); void refreshSessions(); }} disabled={loading || refreshing} aria-label={t("刷新会话")} title={t("刷新会话")}>↻</button></span></div>
      <div className="chat-workbench-sessions" ref={sessionList} aria-busy={listLoading} onScroll={event => {
        rows.measure();
        const list = event.currentTarget;
        if (!displayActive || !listHasMore || listLoading || moreError || (!pendingFilter && (refreshing || pauseAutoPage.current.has(activeSource)))) return;
        const viewport = list.getBoundingClientRect();
        const marker = list.querySelectorAll<HTMLElement>('[data-more-source]')[0];
        if (marker?.dataset.moreSource === activeSource) {
          const bounds = marker.getBoundingClientRect();
          if (bounds.top <= viewport.bottom + 160 && bounds.bottom >= viewport.top) loadNextPage();
        }
      }}>
        {listLoading && !(pendingFilter ? visibleSessions.length : sessions.length) && <LoadingSkeleton label={t("正在加载会话")} />}
        {currentLoadError && (!pendingFilter || !pendingScope.enabled) && <p className="chat-workbench-load-error" role="alert">
          {errorText(currentLoadError.message)} <button type="button" disabled={loading || refreshing} onClick={retryLoad}>{t("重试")}</button>
        </p>}
        {pending.readFailed && <p className="chat-workbench-load-error" role="alert">
          {t("无法读取待传概览。")} <button type="button" disabled={pending.loading} onClick={pending.refresh}>{t("重试")}</button>
        </p>}
        <div className="chat-workbench-source-section" key={activeSource} ref={sessionRows} style={parkedSessionHeight ? { height: parkedSessionHeight } : undefined}>
            {!parkedSessionHeight && <>
            <div aria-hidden="true" style={{ height: rows.before }} />
            {visibleSessions.slice(rows.start, rows.end).map((session, index) => {
              const key = sessionKey(session.accountId, session.username);
              const previous = visibleSessions[rows.start + index - 1];
              const community = session.community;
              const showCommunity = community && (previous?.accountId !== session.accountId || previous?.community?.id !== community.id);
              const meta = sessionMeta(session);
              return <div key={key} className="chat-workbench-windowed-row" style={{ height: SESSION_ROW_HEIGHT }}>
                {showCommunity && <div className="chat-workbench-community-label">{community.name} {t("· 社区")}</div>}
                <button type="button" data-session-key={key} className={`chat-workbench-session${selectedSession?.accountId === session.accountId && selectedSession?.username === session.username ? ' selected' : ''}`} onClick={() => setSelectedSession(session)}>
                  <span className="chat-workbench-avatar">
                    <LocalChatAvatar key={key} presented={displayActive} accountId={session.accountId} username={session.username} label={session.display} avatarRevision={avatarRevisions[session.accountId] ?? 0} />
                    <i className="chat-workbench-avatar-badge" aria-hidden="true"><img src={session.source === 'whatsapp' ? whatsappIcon : wechatIcon} alt="" /></i>
                  </span>
                  <span className="chat-workbench-session-body">
                    <span className="chat-workbench-session-line"><strong>{session.community?.is_parent ? t("社区") : session.display}</strong><time>{timeLabel(session.last_time)}</time></span>
                    <small>{session.preview ? (session.preview.length > 34 ? `${session.preview.slice(0, 34)}…` : session.preview) : t("暂无消息预览")}</small>
                    <em className={meta.tone}>{meta.text}</em>
                  </span>
                </button>
              </div>;
            })}
            <div aria-hidden="true" style={{ height: rows.after }} />
            {listHasMore && <div className="chat-workbench-source-more" data-more-source={activeSource}>
              {(pendingFilter ? pending.loading : loadingSource === activeSource) && <p className="chat-workbench-empty" role="status">{t('正在读取会话…')}</p>}
              {moreError && <p className="chat-workbench-load-error" role="alert">{errorText(moreError)} <button type="button" disabled={listLoading || (!pendingFilter && refreshing)} onClick={loadNextPage}>{t('重试')}</button></p>}
              {!listLoading && !moreError && <button type="button" className="connector-quiet" disabled={!pendingFilter && refreshing} onClick={loadNextPage}>{t('加载更多会话')}</button>}
            </div>}
            </>}
          </div>
        {!listLoading && !listHasMore && (pendingFilter ? !pending.readFailed && (pendingScope.enabled || !currentLoadError) : !refreshing && !currentLoadError) && (
          pendingFilter && pendingScope.enabled && !pending.complete
            ? <p className="chat-workbench-empty" role="status">{visibleSessions.length
              ? t("仍在检查其他会话。") : t("暂未找到符合条件的待传会话，仍在检查。")}</p>
            : visibleSessions.length
              ? <p className="chat-workbench-empty" role="status">{t("已到列表末尾。")}</p>
              : <p className="chat-workbench-empty">{t("没有符合条件的会话。")}</p>
        )}
      </div>
      <SidebarResizeHandle/>
    </aside>

    <main className="chat-workbench-main">
      <header className="chat-workbench-head">
        <div className="chat-workbench-title">
          {selectedSession && <span className="chat-workbench-source-icon" title={sourceLabel}><img src={selectedSession.source==='whatsapp'?whatsappIcon:wechatIcon} alt={sourceLabel}/></span>}
          <div className="chat-workbench-title-text"><h2 title={conversation}>{conversation}</h2></div>
        </div>
        <div className="chat-workbench-head-right">
          <div className="chat-workbench-tabs" role="tablist" aria-label={t("聊天视图")}>
            <button type="button" role="tab" aria-selected={view === 'raw'} className={view === 'raw' ? 'active' : ''} onClick={() => setView('raw')}>{t("原始记录")}{view === 'raw' && showingSelectedMessages && <small>{chatState.messages}</small>}</button>
            <button type="button" role="tab" aria-selected={showEvents} className={showEvents ? 'active' : ''} onClick={() => setView('events')}>{t("待办")}{scopedEventCount !== null && <> <small>{scopedEventCount}</small></>}</button>
            <button type="button" role="tab" aria-selected={view === 'summary'} className={view === 'summary' ? 'active' : ''} onClick={() => setView('summary')}>
              {t("聊天总结")}
              {summaryStatus.busy
                ? <i className="chat-workbench-tab-spinner" aria-label={t("正在生成")}/>
                : summaryStatus.count > 0 && <small>{summaryStatus.count}</small>}
            </button>
          </div>
          <div className="chat-workbench-head-tools"><input className="chat-workbench-head-search" aria-label={view === 'raw' ? t("在此会话中搜索") : view === 'summary' ? t("搜索聊天总结") : t("搜索待办")} value={detailQuery} onChange={event => { const value = event.target.value; setDetailQueries(current => ({ ...current, [view]: value })); }} onKeyDown={event => {
            if (view !== 'raw' || !detailQuery.trim() || event.key !== 'Enter'
              || event.nativeEvent.isComposing || event.nativeEvent.keyCode === 229
              || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
            event.preventDefault();
            setSearchAdvance(value => value + 1);
          }} placeholder={view === 'raw' ? t("在此会话中搜索") : view === 'summary' ? t("搜索聊天总结") : t("搜索待办")}/>
          </div>
        </div>
        {selectedSession && <p className="chat-workbench-conversation-meta"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" aria-hidden="true">{selectedSession.is_group?<><circle cx="9" cy="8" r="3"/><path d="M3 20v-2a6 6 0 0 1 12 0v2M16 5a3 3 0 0 1 0 6M21 20v-2a6 6 0 0 0-3-5"/></>:<><circle cx="12" cy="8" r="4"/><path d="M4 21v-2a8 8 0 0 1 16 0v2"/></>}</svg>{selectedSession.is_group ? t("群聊") : t("单聊")}{selectedSession.is_group && selectedSession.member_count != null ? tf(" · {0} 人", selectedSession.member_count) : ''}{view === 'raw' && showingSelectedMessages ? ` · ${tf('已加载 {0} 条消息', chatState.messages)}` : ''}</p>}
      </header>

      {refreshAccount && refreshIssue && <ChatRefreshNotice
        key={refreshAccount.id}
        issue={refreshIssue}
        busy={refreshing || loading}
        hasHistory={sessions.some(session => session.accountId === refreshAccount.id)}
        onRecover={() => onRecoverWechatKeys(refreshAccount.id)}
        onRetry={() => void refreshSessions()}
      />}

      <ChatEventsPane
        active={showEvents}
        loading={eventsLoading}
        error={currentLoadError?.message || eventsError}
        authRecheckError={authRecheckError}
        events={scopedEvents}
        sessionCount={sessions.length}
        query={detailQueries.events ?? ''}
        filter={filter}
        onRetry={() => { if (currentLoadError) retryLoad(); else setEventRefresh(value => value + 1); }}
        onSchedule={onSchedule}
        onSignInAgain={onSignInAgain}
        onOpenEvidence={event => setEvidence({ kind: 'event', id: event.id, title: event.title })}
      />

      {!selectedSession && view === 'raw' && <div className="chat-workbench-empty" role="status">{platformSessions.length ? t("选择一个会话开始查看") : t("该平台暂无已导入的会话。")}</div>}
      {(rawMounted || view === 'raw') && selectedSession && <div className={`chat-workbench-pane chat-workbench-raw-content chat-workbench-embedded${view === 'raw' ? '' : ' is-hidden'}`}>
        {syncToastVisible && (syncing || syncNotice) && <div className={`sync-feedback-toast${syncNoticeError ? ' is-error' : ''}${syncScopeConfirmation ? ' is-confirmation' : ''}`} role={syncNoticeError ? 'alert' : 'status'}>
          <span className={`sync-feedback-icon${syncing || syncNoticePending ? ' is-loading' : ''}`} aria-hidden="true">{syncing || syncNoticePending ? '' : syncNoticeError ? '!' : '✓'}</span>
          <span className="sync-feedback-text">{syncing ? t("正在提交记录…") : syncNotice}</span>
          {syncScopeConfirmation ? <div className="sync-feedback-actions">
            <button type="button" onClick={onOpenWhitelist}>{t("检查上传范围")}</button>
            <button type="button" onClick={() => void syncNow(syncScopeConfirmation)}>{t("确认并开始同步")}</button>
          </div> : <>
            {!syncing && (syncNoticeError || syncNoticeUploading) && <button type="button" onClick={onOpenTasks}>{t("查看任务")}</button>}
            {syncNoticeError && <button type="button" onClick={() => requestFeedback('upload', 'chat', syncBatchIds.slice(0, 20))}>{t("反馈此问题")}</button>}
          </>}
          <button type="button" className="sync-feedback-close" onClick={() => setSyncToastVisible(false)} aria-label={t("关闭提示")}>×</button>
        </div>}
        <WeChatLocal
          key={selectedSession.accountId}
          accountId={selectedSession.accountId}
          accountDisplay={connectedAccounts.find(account => account.id === accountId)?.display}
          messageRevision={messageRevisions[selectedSession.accountId] ?? 0}
          avatarRevision={avatarRevisions[selectedSession.accountId] ?? 0}
          presented={displayActive && view === 'raw'}
          refreshOnWake={displayActive && view === 'raw'}
          focusedSession={selectedSession}
          searchKeyword={view === 'raw' ? detailQuery : ''}
          searchAdvance={searchAdvance}
          onClearSearch={() => setDetailQueries(current => ({ ...current, raw: '' }))}
          onChatState={setChatState}
          onLatestMessage={showLatestMessage}
          onMessageRefreshFailed={noteMessageRefreshFailure}
          onSummarySelection={setSummarySelection}
          onSummarizeSelection={()=>{setSummaryPickRequest(value=>value+1);setView('summary');}}
          onOpenData={onOpenData}
          onOpenWhitelist={onOpenWhitelist}
        />
      </div>}

      <div className={`chat-workbench-pane${view === 'summary' ? '' : ' is-hidden'}`}>
        <ConversationSummary
          visible={displayActive&&view==='summary'}
          localAgentReady={chatState.agentReady}
          localAgentName={chatState.agentName}
          localAgentModel={chatState.agentModel}
          serviceUrl={settings?.devify?.base_url}
          spaceId={settings?.devify?.active_space_id??null}
          accountId={accountId}
          sessions={sessions.filter(session => session.accountId === accountId)}
          session={selectedSession}
          selection={summarySelection}
          selectionTotal={chatState.selected}
          pickRequest={summaryPickRequest}
          query={detailQuery}
          onPick={()=>setView('raw')}
          onOpenTasks={onOpenTasks}
          onStatus={setSummaryStatus}
        />
      </div>
    </main>

    {addingSession && <div className="chat-add-overlay" role="presentation"><section className="chat-add-dialog" role="dialog" aria-modal="true" aria-label={t("添加会话")}><button type="button" className="chat-add-close" onClick={() => setAddingSession(false)} aria-label={t("关闭")}>×</button><WhitelistSettings onSaved={() => { setAddingSession(false); void load(); }}/></section></div>}
    {evidence && <EvidenceDrawer
      spaceId={settings?.devify?.active_space_id ?? null}
      target={evidence}
      onClose={() => setEvidence(null)}
      onNavigate={setEvidence}
      onOpenDetail={target => { if (target.kind === 'event') openEventPage(target.id); }}
    />}
  </div>;
}
