import { t, tf, ctf, dateLocale, getUiLanguage, sortLocale } from '../../shared/i18n/locale';
import { errorText, loginRefreshErrorCode, nativeErrorCode } from '../../shared/i18n/errorText';
import { LoadingPage, LoadingSkeleton } from '../../shared/ui/LoadingSkeleton';
import { SidebarResizeHandle } from '../../shared/ui/SidebarResizeHandle';
import { useEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { isTauri } from '@tauri-apps/api/core';
import { desktopInvoke as invoke, requestFeedback } from '../../shared/api/desktopInvoke';
import { EvidenceDrawer, type EvidenceTarget } from '../../shared/ui/EvidenceDrawer';
import { isViewerEvidence, viewerRelevanceLabel, readRelevanceCounts, type RelevanceCounts, type ViewerEventRelevance } from '../../shared/api/eventRelevance';
import { reportPeriodDate, reportPresentation, reportSectionTitle, type ReportPresentationInput } from './reportPresentation';
import { useEventSearch } from './useEventSearch';
import { renderAgentMarkdown } from '../../shared/content/summary';
import { readPageSnapshot, savePageSnapshot, clearPageSnapshots, pageSnapshotGeneration, getPageSnapshotScope, subscribePageSnapshotScope } from '../../shared/state/pageSnapshots';

type Kind = 'events' | 'reports';
type EventItem = ViewerEventRelevance & { id: number; title: string; content: string; status?: string | null; tags?: Array<{ label?: string }>; last_activity_at?: string | null; opened_at?: string | null; updated_at?: string | null };
type RelatedEvent = { id: number; title?: string; status?: string | null; relation_type?: string; type?: string; label?: string; relation_id?: number };
type EventRelation = Omit<RelatedEvent, 'id'> & { id?: number; event_id?: number; related_event_id?: number; source_event_id?: number; target_event_id?: number };
type EventRelationRecord = { id: number; space_id: string; left_event_id: number; right_event_id: number; relation_kind: string; decision: string; reason?: string };
type ReportSection = { id: number; section_key?: string; title: string; position: number; items?: Array<{ id: number; title: string; summary: string; label?: string; time_text?: string; contact_text?: string; followup_text?: string; sources?: Array<{ display_text?: string; event_id?: number | null; note_id?: number | null }> }> };
type ReportItem = ReportPresentationInput & { id: number; title: string; status: string; generated_at?: string | null; updated_at?: string | null; sections?: ReportSection[] };
type EventNote = { id: number; title: string; content: string; start_at?: string | null; end_at?: string | null; origin?: string | null };
type EventDetail = EventItem & {
  evidence?: Array<{ id: number; message_id?: number; sender_name?: string; occurred_at?: string | null; content?: string }>;
  note_ids?: number[] | string;
  relation_ids?: number[] | string;
  related_event_ids?: number[];
  relations?: EventRelation[];
  related_events?: EventRelation[];
};
type Page<T> = { list: T[]; relevance_counts?: RelevanceCounts; search_supported?: boolean; completion_filter_supported?: boolean; pagination?: { total?: number; page?: number; next?: string | null } };
type AppSettings = { devify?: { base_url?: string; active_space_id: string | null } };

const labels: Record<Kind, { title: string; empty: string }> = {
  events: { title: '待办', empty: '当前空间还没有待办。' },
  reports: { title: '报告', empty: '当前空间还没有报告。' },
};
const REPORT_TYPES = [['all', '全部'], ['日报', '日报'], ['周报', '周报'], ['月报', '月报'], ['主题', '主题']];
const EVENT_FILTERS = [
  ['my_todo', '我的待办'],
  ['related', '与我有关'],
  ['other', '其他'],
] as const;
const COMPLETION_FILTERS = [
  ['unfinished', '未完成', 'Incomplete'],
  ['done', '已完成', 'Completed'],
  ['all', '全部状态', 'All'],
] as const;
type CompletionFilter = typeof COMPLETION_FILTERS[number][0];
type ListScope = { page: string; source: string; generation: number; filter: string; number: number; keyword: string; completion: CompletionFilter };
type ListSnapshot = { list: Array<EventItem | ReportItem>; total: number; relevanceCounts: RelevanceCounts | null; hasNextPage: boolean };
type EventSnapshot = { detail?: EventDetail; notes?: EventNote[] };
const NO_NOTES: EventNote[] = [];

function listSnapshotKey(kind: Kind, userId: number | null, scope: ListScope) {
  return userId === null ? null : JSON.stringify(kind === 'events'
    ? [scope.source, userId, kind, scope.filter, scope.number, scope.keyword, scope.completion]
    : [scope.source, userId, kind]);
}

function eventSnapshotKey(scope: ListScope, userId: number | null, id: number) {
  return JSON.stringify([scope.source, userId, 'event-detail', scope.keyword, id]);
}

function saveEventSnapshot(key: string, part: EventSnapshot, generation: number) {
  savePageSnapshot(key, { ...readPageSnapshot<EventSnapshot>(key, 'detail'), ...part }, generation, 'detail');
}

function matchesLocalQuery(item: EventItem | ReportItem, kind: Kind, needle: string) {
  return !needle || `${item.title} ${kind === 'events' ? (item as EventItem).content : ''}`.toLowerCase().includes(needle);
}

function date(value?: string | null): string {
  if (!value) return t("时间未知");
  const parsed = new Date(value);
  return Number.isNaN(parsed.getTime()) ? value : parsed.toLocaleString(dateLocale(), { dateStyle: 'medium', timeStyle: 'short' });
}
function shortDate(value?: string | null): string {
  if (!value) return '';
  const parsed = new Date(value);
  return Number.isNaN(parsed.getTime()) ? value : parsed.toLocaleString(dateLocale(), { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' });
}
function clockDate(value?: string | null): string {
  if (!value) return '—';
  const parsed = new Date(value);
  return Number.isNaN(parsed.getTime()) ? value : parsed.toLocaleString(dateLocale(), { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' });
}
const RELATION_KINDS: Record<string, string> = { same: '同一件事', related: '相关', depends_on: '依赖', separate: '无关' };
function relationKindLabel(kind?: string | null): string {
  return RELATION_KINDS[kind ?? ''] ?? t("关联");
}
function statusLabel(value?: string | null): string {
  return ({ open: t("进行中"), in_progress: t("推进中"), done: t("已完成"), queued: t("排队中"), processing: t("正在生成"), ready: t("已生成"), partial: t("部分生成"), failed: t("生成失败") } as Record<string, string>)[value || ''] || value || t("未标记");
}
/** Notes arrive as `［会话标签］会话名  #消息区间`; split the tag off and drop the
 *  message-range suffix, which is ingestion bookkeeping rather than a name. */
function noteParts(note: EventNote): { tag: string; conversation: string; lines: string[]; messages: RawMessage[] } {
  const match = /^[［\[]([^］\]]+)[］\]]\s*(.*)$/.exec(note.title ?? '');
  const lines = (note.content ?? '').split('\n').map(line => line.trim()).filter(Boolean);
  const name = ((match ? match[2] : note.title) || tf("记录 #{0}", note.id)).replace(/\s*#\d+\s*-\s*\d+\s*$/, '').trim();
  return {
    tag: match ? match[1] : '',
    conversation: name || tf("记录 #{0}", note.id),
    lines,
    messages: lines.map(parseMessage),
  };
}
type RawMessage = { stamp: string; who: string; text: string };
/** One stored line is `[2026-10-29 11:19] 发送者: 正文`; the design shows the
 *  sender and a compact timestamp above the message body. */
function parseMessage(line: string): RawMessage {
  const match = /^\[([^\]]+)\]\s*([^:：]{1,40})[:：]\s*([\s\S]*)$/.exec(line);
  if (!match) return { stamp: '', who: '', text: line };
  return { stamp: compactStamp(match[1]), who: match[2].trim(), text: match[3].trim() };
}
/** Notes arrive in link order; after a re-assign the link moves to the end, so
 *  the timeline is ordered by business time instead. */
function sortNotes(notes: EventNote[]): EventNote[] {
  return [...notes].sort((left, right) => {
    const a = left.start_at ? Date.parse(left.start_at) : Number.NaN;
    const b = right.start_at ? Date.parse(right.start_at) : Number.NaN;
    if (Number.isNaN(a) && Number.isNaN(b)) return left.id - right.id;
    if (Number.isNaN(a)) return 1;
    if (Number.isNaN(b)) return -1;
    return a - b;
  });
}
function compactStamp(value: string): string {
  const match = /(\d{4})-(\d{2})-(\d{2})[ T](\d{2}:\d{2})/.exec(value);
  return match ? `${match[2]}/${match[3]} ${match[4]}` : value;
}
function idList(value?: number[] | string): number[] {
  if (Array.isArray(value)) return value.filter(item => Number.isFinite(item));
  if (typeof value !== 'string') return [];
  try {
    const parsed = JSON.parse(value);
    return Array.isArray(parsed) ? parsed.map(Number).filter(Number.isFinite) : [];
  } catch {
    return [];
  }
}

function DoneDot({ done }: { done: boolean }) {
  return <svg className="analysis-dot" viewBox="0 0 16 16" aria-hidden="true">
    <circle cx="8" cy="8" r="6.25" fill={done ? '#1a1a19' : 'transparent'} stroke={done ? '#1a1a19' : '#c4a06a'} strokeWidth={1.5}/>
    {done && <path d="M5 8.3l2.1 2.1L11 6.1" stroke="#fff" strokeWidth={1.6} strokeLinecap="round" strokeLinejoin="round" fill="none"/>}
  </svg>;
}

function genRange(type: string): { start: Date; end: Date; hint: string; title: string } {
  const now = new Date();
  const start = new Date(now);
  if (type === '周报') {
    const offset = (now.getDay() + 6) % 7;
    start.setDate(now.getDate() - offset);
    start.setHours(0, 0, 0, 0);
    const end = new Date(start);
    end.setDate(start.getDate() + 6);
    return { start, end: now, hint: tf("本周 · {0} – {1}", fmt(start), fmt(end)), title: tf("周报 · 第 {0} 周", isoWeek(now)) };
  }
  if (type === '月报') {
    start.setDate(1);
    start.setHours(0, 0, 0, 0);
    return { start, end: now, hint: tf("本月 · {0} – {1}", fmt(start), fmt(now)), title: tf("月报 · {0} 月", now.getMonth() + 1) };
  }
  start.setHours(0, 0, 0, 0);
  return { start, end: now, hint: tf("今天 · {0}", fmt(now)), title: tf("日报 · {0}", fmt(now)) };
}
function fmt(date: Date): string {
  return date.toLocaleDateString(dateLocale(), { month: '2-digit', day: '2-digit' });
}
function isoWeek(date: Date): number {
  const target = new Date(Date.UTC(date.getFullYear(), date.getMonth(), date.getDate()));
  const day = target.getUTCDay() || 7;
  target.setUTCDate(target.getUTCDate() + 4 - day);
  const yearStart = new Date(Date.UTC(target.getUTCFullYear(), 0, 1));
  return Math.ceil((((target.getTime() - yearStart.getTime()) / 86400000) + 1) / 7);
}

function reportKind(title: string): string {
  // Older reports have no cadence field. Recognize titles generated in either supported language.
  if (/^(主题|Topic)\s*·/i.test(title)) return "主题";
  if (/周报|^Weekly\s*·/i.test(title)) return "周报";
  if (/月报|^Monthly\s*·/i.test(title)) return "月报";
  if (/日报|^Daily\s*·/i.test(title)) return "日报";
  if (title.includes("主题")) return "主题";
  return "报告";
}
function reportType(report: ReportItem): string {
  return t(reportKind(report.title));
}
function reportBadge(report: ReportItem): string {
  return { 日报: t("日"), 周报: t("周"), 月报: t("月") }[reportKind(report.title)] ?? t("报");
}
export function CloudAnalysisPage({ kind, userId, presented = true, focusId, onOpenEvent, onOpenAnalysisSettings, onSignInAgain, authRecheckError }: { kind: Kind; userId: number | null; presented?: boolean; focusId?: number | null; onOpenEvent?: (eventId: number) => void; onOpenAnalysisSettings?: () => void; onSignInAgain?: () => void; authRecheckError?: string }) {
  const defaultFilter = kind === 'events' && focusId == null ? 'my_todo' : 'all';
  const [spaceId, setSpaceId] = useState<string | null>(null);
  const [resolvedScope, setResolvedScope] = useState<ListScope | null>(null);
  const [items, setItems] = useState<Array<EventItem | ReportItem>>([]);
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const [relatedDetailId, setRelatedDetailId] = useState<number | null>(null);
  const [loading, setLoading] = useState(isTauri());
  const [error, setError] = useState('');
  const [listError, setListError] = useState('');
  const [total, setTotal] = useState<number | null>(null);
  const [query, setQuery] = useState('');
  const [filter, setFilter] = useState(defaultFilter);
  const [eventPage, setEventPage] = useState(1);
  const [completionFilter, setCompletionFilter] = useState<CompletionFilter>('all');
  const [completionSupported, setCompletionSupported] = useState<boolean | null>(null);
  const canFilterCompletion = completionSupported === true;
  const [hasNextPage, setHasNextPage] = useState(false);
  const [relevanceCounts, setRelevanceCounts] = useState<RelevanceCounts | null>(null);
  const [legacyEvents, setLegacyEvents] = useState(false);
  const [eventTab, setEventTab] = useState<'overview' | 'sources'>('overview');
  const [detail, setDetail] = useState<EventDetail | ReportItem | null>(null);
  const [detailPending, setDetailPending] = useState(false);
  const [loadedNotes, setEventNotes] = useState<EventNote[]>(NO_NOTES);
  const [notesError, setNotesError] = useState('');
  const [openNotes, setOpenNotes] = useState<Record<number, boolean>>({});
  const [reloadKey, setReloadKey] = useState(0);
  const [detailReloadKey, setDetailReloadKey] = useState(0);
  const [creating, setCreating] = useState(false);
  const [genType, setGenType] = useState("日报");
  const [generating, setGenerating] = useState(false);
  const [genError, setGenError] = useState('');
  const [relations, setRelations] = useState<EventRelationRecord[]>([]);
  const [relationsError, setRelationsError] = useState('');
  const [editing, setEditing] = useState(false);
  const [editTitle, setEditTitle] = useState('');
  const [editContent, setEditContent] = useState('');
  const [actionBusy, setActionBusy] = useState<'save' | 'status' | 'link' | 'unlink' | null>(null);
  const [evidence, setEvidence] = useState<EvidenceTarget | null>(null);
  const [actionError, setActionError] = useState('');
  const [pickerOpen, setPickerOpen] = useState(false);
  const [pickerQuery, setPickerQuery] = useState('');
  const [linkList, setLinkList] = useState<{ items: EventItem[]; loading: boolean; error: string }>({ items: [], loading: false, error: '' });
  const [pickerReload, setPickerReload] = useState(0);
  const [removedNotes, setRemovedNotes] = useState<EventNote[]>([]);
  const [addingProgress, setAddingProgress] = useState(false);
  const [progressText, setProgressText] = useState('');
  const pendingSelect = useRef<number | null>(null);
  const listScope = useRef<ListScope | null>(null);
  const listRequest = useRef(0);
  const notesOwner = useRef<string | null>(null);
  const copy = labels[kind];
  const snapshotScope = useSyncExternalStore(subscribePageSnapshotScope, getPageSnapshotScope);
  const scopeStillCurrent = () => getPageSnapshotScope() === snapshotScope;
  const pageKey = JSON.stringify([kind, userId, focusId, snapshotScope.revision]);
  const search = useEventSearch(pageKey, query, kind === 'events');
  const localNeedle = search.supported ? '' : query.trim().toLowerCase();
  const ownsFilter = listScope.current?.page === pageKey;
  const eventFilter = kind === 'events' && ownsFilter ? filter : defaultFilter;
  const requestPage = kind === 'events' && ownsFilter ? eventPage : 1;
  const completion = kind === 'events' && ownsFilter ? completionFilter : 'all';
  const scopeChanged = resolvedScope !== null && resolvedScope.page !== pageKey;
  const sourceScope = snapshotScope.changing || scopeChanged ? null : resolvedScope;
  const matchesList = (scope: ListScope | null) => scope?.page === pageKey && scope.filter === eventFilter
    && scope.number === requestPage && scope.keyword === search.keyword && scope.completion === completion;
  const detailScope = kind === 'events' && (!matchesList(sourceScope) || search.waiting || search.tooLong) ? null : sourceScope;
  const isDone = (status?: string | null) => status === 'done';
  const hasListResult = total !== null && !search.waiting && !search.tooLong;
  const listLoading = loading && (kind !== 'events' || !hasListResult);

  const resetDetailUi = () => {
    setOpenNotes({}); setEventTab('overview'); setEditing(false); setActionError('');
    setRemovedNotes([]); setAddingProgress(false); setProgressText('');
  };
  const clearList = () => {
    setItems([]); setTotal(null); setHasNextPage(false); setSelectedId(null); setRelatedDetailId(null);
    setDetail(null); setDetailPending(false); setError(''); setListError(''); setEventNotes(NO_NOTES); setNotesError('');
    setEvidence(null); setPickerOpen(false);
    notesOwner.current = null;
    resetDetailUi();
  };
  const showList = (snapshot: ListSnapshot) => {
    setItems(snapshot.list); setTotal(snapshot.total); setHasNextPage(snapshot.hasNextPage);
    if (snapshot.relevanceCounts) setRelevanceCounts(snapshot.relevanceCounts);
  };
  const restoreList = (snapshot: ListSnapshot, scope: ListScope, id: number | null) => {
    showList(snapshot);
    setSelectedId(id);
    if (kind === 'events' && id !== null) {
      const key = eventSnapshotKey(scope, userId, id);
      const cached = userId !== null ? readPageSnapshot<EventSnapshot>(key, 'detail') : undefined;
      setDetail(cached?.detail ?? null);
      setDetailPending(!cached?.detail);
      notesOwner.current = key;
      setEventNotes(cached?.notes ?? NO_NOTES);
    }
  };

  useEffect(() => {
    if (snapshotScope.changing || !scopeStillCurrent()) return;
    let rerouting = false;
    if (search.waiting || search.tooLong) { setLoading(!search.tooLong); setListError(search.tooLong ? t('搜索内容最多输入 200 个字符。') : ''); return; }
    const request = ++listRequest.current;
    const isCurrent = () => request === listRequest.current && scopeStillCurrent();
    let cacheKey: string | null = null;
    const generation = pageSnapshotGeneration();
    const focus = kind === 'events' && (eventFilter !== 'all' || requestPage !== 1 || !!search.keyword || completion !== 'all') ? null : focusId;
    const initialSelection = (list: Array<EventItem | ReportItem>) => focus ?? list[0]?.id ?? null;
    const sameIdentity = listScope.current?.page === pageKey;
    let keepContent = total !== null && matchesList(listScope.current) && listScope.current?.generation === generation;
    const refreshDetails = keepContent && matchesList(sourceScope);
    const resetContent = (resetFilters = true) => {
      clearList();
      setRelations([]); setRelationsError('');
      if (resetFilters) { listScope.current = null; setSpaceId(null); setResolvedScope(null); }
      if (resetFilters) {
        setQuery(''); search.reset(); setActionBusy(null);
        setFilter(defaultFilter); setEventPage(1); setRelevanceCounts(null); setLegacyEvents(false);
        setCompletionFilter('all'); setCompletionSupported(null);
      }
    };
    if (!keepContent) resetContent(!sameIdentity);
    if (kind === 'reports' || !keepContent) setError('');
    setListError('');
    if (!isTauri()) { setLoading(false); return; }
    setLoading(true);
    void invoke<AppSettings>('app_settings_get')
      .then(async settings => {
        if (!isCurrent()) return;
        const base = settings.devify?.base_url;
        const storedSpace = settings.devify?.active_space_id ?? null;
        if (listScope.current && listScope.current.source !== JSON.stringify([base, storedSpace])) {
          resetContent();
          if (kind === 'events') { setReloadKey(key => key + 1); rerouting = true; return; }
          keepContent = false;
        }
        const id = storedSpace ?? await invoke<string | null>('devify_space_ensure');
        if (!isCurrent()) return;
        setSpaceId(id);
        if (!id) throw new Error(t("暂时无法读取空间，请检查账户连接后重试。"));
        const source = JSON.stringify([base, id]);
        const scope = { page: pageKey, source, generation, filter: eventFilter, number: requestPage, keyword: search.keyword, completion };
        listScope.current = scope;
        // A cold retry cleared the relations, so restart their read even for the same scope.
        setResolvedScope(current => keepContent && current?.source === source
          && current.generation === generation && matchesList(current) ? current : scope);
        cacheKey = listSnapshotKey(kind, userId, scope);
        const cached = !keepContent && cacheKey ? readPageSnapshot<ListSnapshot>(cacheKey) : undefined;
        if (cached) restoreList(cached, scope, initialSelection(cached.list));
        return invoke<Page<EventItem> | Page<ReportItem>>('devify_analysis_list', { kind, spaceId: id, page: requestPage,
          ...(kind === 'events' ? { pageSize: 50, viewerRelevance: eventFilter === 'all' ? null : eventFilter, includeRelevanceCounts: eventFilter === 'all' } : {}),
          ...(search.keyword ? { searchQuery: search.keyword } : {}),
          ...(completion !== 'all' ? { completionStatus: completion } : {}),
        });
      })
      .then(result => {
        if (!isCurrent() || !result) return;
        const list = result.list ?? [];
        const counts = readRelevanceCounts(result.relevance_counts);
        if (kind === 'events') {
          search.setSupported(result.search_supported === true);
          if (search.keyword && result.search_supported !== true) { resetContent(false); setEventPage(1); rerouting = true; return; }
          if (result.relevance_counts != null && !counts) throw new Error(t('服务端返回的待办分类统计无效，请稍后重试。'));
          // The flag covers aggregate status filtering and stable personal categories.
          const supported = result.completion_filter_supported === true && Boolean(counts);
          if (!supported && completion !== 'all') {
            resetContent(false); setCompletionSupported(false); setCompletionFilter('all');
            setRelevanceCounts(null); setEventPage(1); rerouting = true; return;
          }
          if (!counts && eventFilter !== 'all') {
            // Old servers ignore the filter. Explicitly reload unfiltered data;
            // never present those rows as personal to-dos or cache them as such.
            resetContent(false); setRelevanceCounts(null); setLegacyEvents(true);
            setFilter('all'); setCompletionSupported(false); setCompletionFilter('all'); setEventPage(1); rerouting = true; return;
          }
          if (counts && eventFilter === 'all' && focusId == null) {
            // A manual refresh after a server upgrade restores personal categories.
            resetContent(false); setLegacyEvents(false);
            setFilter(defaultFilter); setEventPage(1); rerouting = true; return;
          }
          if (supported && !canFilterCompletion && focusId == null) {
            resetContent(false); setCompletionSupported(true); setCompletionFilter('unfinished');
            setRelevanceCounts(null); setEventPage(1); rerouting = true; return;
          }
          setCompletionSupported(supported);
          if (counts) setLegacyEvents(false);
          else if (requestPage === 1) { setLegacyEvents(true); setRelevanceCounts(null); }
        }
        const snapshot = { list, total: result.pagination?.total ?? list.length, relevanceCounts: counts, hasNextPage: Boolean(result.pagination?.next) };
        if (cacheKey) savePageSnapshot(cacheKey, snapshot, generation);
        showList(snapshot);
        if (keepContent && refreshDetails) setDetailReloadKey(key => key + 1);
        const pending = pendingSelect.current;
        pendingSelect.current = null;
        setSelectedId(current => pending && list.some(item => item.id === pending)
          ? pending
          : focus && (kind === 'events' || list.some(item => item.id === focus)) ? focus
          : current && list.some(item => item.id === current) ? current : initialSelection(list));
      })
      .catch(reason => { if (isCurrent()) setListError(String(reason)); })
      .finally(() => { if (isCurrent() && !rerouting) setLoading(false); });
    return () => { listRequest.current += 1; };
  }, [kind, userId, focusId, pageKey, reloadKey, eventFilter, requestPage, defaultFilter, search.keyword, search.waiting, search.tooLong, completion, canFilterCompletion, snapshotScope]);

  // The linking dialog keeps its original space-wide candidates. Main-list
  // paging and personal categories must not restrict which events can be linked.
  useEffect(() => {
    if (!pickerOpen || kind !== 'events' || !sourceScope || !spaceId) return;
    let active = true;
    setLinkList({ items: [], loading: true, error: '' });
    void invoke<Page<EventItem>>('devify_analysis_list', { kind: 'events', spaceId, page: 1 })
      .then(result => { if (active && scopeStillCurrent()) setLinkList({ items: result.list ?? [], loading: false, error: '' }); })
      .catch(reason => { if (active && scopeStillCurrent()) setLinkList({ items: [], loading: false, error: String(reason) }); });
    return () => { active = false; };
  }, [pickerOpen, kind, sourceScope, spaceId, pickerReload]);

  const filteredItems = useMemo(() => items.filter(item => {
    if (search.waiting || search.tooLong) return false;
    if (!matchesLocalQuery(item, kind, localNeedle)) return false;
    if (kind === 'events') return true;
    if (filter !== 'all') return reportKind(item.title) === filter;
    return true;
  }), [items, kind, filter, localNeedle, search.waiting, search.tooLong]);
  useEffect(() => {
    const focused = !search.keyword && focusId != null && selectedId === focusId;
    if (kind === 'events' && items.length && !focused && !filteredItems.some(item => item.id === selectedId)) {
      setSelectedId(filteredItems[0]?.id ?? null);
    }
  }, [filteredItems, selectedId, kind, items.length, focusId, search.keyword]);
  const detailId = relatedDetailId ?? selectedId;
  const viewScope = listScope.current;
  const viewEventKey = kind === 'events' && viewScope?.page === pageKey && detailId !== null ? eventSnapshotKey(viewScope, userId, detailId) : null;
  const eventNotes = viewEventKey !== null && notesOwner.current === viewEventKey ? loadedNotes : NO_NOTES;
  const eventKey = kind === 'events' && detailScope && detailId !== null ? eventSnapshotKey(detailScope, userId, detailId) : null;
  const selected = useMemo(() => items.find(item => item.id === detailId) ?? null, [items, detailId]);

  const selectedReportPending = useRef(false);
  useEffect(() => {
    selectedReportPending.current = kind === 'reports' && (selected?.status === 'queued' || selected?.status === 'processing');
  }, [kind, selected?.status]);

  useEffect(() => {
    if (!eventKey || !isTauri() || notesOwner.current === eventKey) return;
    notesOwner.current = eventKey;
    const cached = userId !== null ? readPageSnapshot<EventSnapshot>(eventKey, 'detail') : undefined;
    setEventNotes(cached?.notes ?? NO_NOTES);
    setNotesError('');
    resetDetailUi();
  }, [eventKey]);
  useEffect(() => {
    if (!presented) return;
    // A cached selection is visible while settings confirm the source for the new request.
    if (kind === 'events' && detailId !== null && !detailScope) return;
    if (!isTauri() || !detailScope || !spaceId || detailId == null) { setDetail(null); setDetailPending(false); setError(''); return; }
    let active = true;
    const generation = pageSnapshotGeneration();
    const scoped = () => active && scopeStillCurrent();
    const isCurrent = () => scoped() && (!eventKey || (notesOwner.current === eventKey && pageSnapshotGeneration() === generation));
    let timer: ReturnType<typeof setTimeout> | undefined;
    let hasPendingDetail = false;
    const scheduleReportCheck = () => {
      timer = setTimeout(() => {
        if (!scoped()) return;
        if (globalThis.document?.hidden) scheduleReportCheck();
        else void loadDetail(true);
      }, 5000);
    };
    const loadDetail = async (background = false) => {
      try {
        const value = await invoke<EventDetail | ReportItem>('devify_analysis_detail', { kind, spaceId, itemId: detailId });
        if (!isCurrent()) return;
        setDetail(value);
        if (eventKey && userId !== null && value?.id === detailId) saveEventSnapshot(eventKey, { detail: value as EventDetail }, generation);
        if (kind === 'reports') {
          const { status, generated_at } = value as ReportItem;
          if (background) {
            setError('');
            setItems(current => current.map(item => item.id === detailId ? { ...item, status, generated_at } : item));
          }
          hasPendingDetail = status === 'queued' || status === 'processing';
          if (hasPendingDetail) scheduleReportCheck();
        }
      } catch (reason) {
        if (!isCurrent()) return;
        if (hasPendingDetail) {
          scheduleReportCheck();
        } else {
          setError(String(reason));
          if (!background && selectedReportPending.current) scheduleReportCheck();
        }
      } finally {
        if (scoped() && !background) setDetailPending(false);
      }
    };
    const cached = eventKey && userId !== null ? readPageSnapshot<EventSnapshot>(eventKey, 'detail')?.detail : undefined;
    if (cached) setDetail(current => current?.id === detailId ? current : cached);
    setDetailPending(true);
    setError('');
    void loadDetail();
    return () => {
      active = false;
      clearTimeout(timer);
    };
  }, [kind, spaceId, detailId, detailScope, eventKey, detailReloadKey, userId, presented]);
  useEffect(() => {
    if (detailId == null) { notesOwner.current = null; setEventNotes(NO_NOTES); setNotesError(''); }
    if (!isTauri() || !eventKey || !spaceId || detailId == null) return;
    let active = true;
    const generation = pageSnapshotGeneration();
    const isCurrent = () => active && notesOwner.current === eventKey && pageSnapshotGeneration() === generation;
    setNotesError('');
    void invoke<EventNote[]>('devify_event_notes', { spaceId, eventId: detailId })
      .then(notes => {
        if (!isCurrent()) return;
        const sorted = sortNotes(notes ?? []);
        setEventNotes(sorted);
        if (userId !== null) saveEventSnapshot(eventKey, { notes: sorted }, generation);
      })
      .catch(reason => { if (isCurrent()) setNotesError(String(reason)); });
    return () => { active = false; };
  }, [spaceId, detailId, detailScope, eventKey, detailReloadKey, userId]);
  useEffect(() => { setRelationsError(''); }, [kind, spaceId, sourceScope]);
  useEffect(() => {
    if (!isTauri() || !sourceScope || kind !== 'events' || !spaceId) { setRelations([]); return; }
    let active = true;
    void invoke<EventRelationRecord[]>('devify_event_relations', { spaceId })
      .then(list => { if (active && scopeStillCurrent()) { setRelations(list ?? []); setRelationsError(''); } })
      .catch(reason => { if (active && scopeStillCurrent()) setRelationsError(String(reason)); });
    return () => { active = false; };
  }, [kind, spaceId, sourceScope, detailReloadKey]);

  const currentDetail = detail?.id === detailId ? detail : null;
  // A queued detail read cannot start if the settings request ended without confirming its scope.
  const detailLoading = detailPending && (kind === 'reports' || detailScope !== null || loading);
  const displayedDetail = currentDetail ?? (!detailLoading && !error ? selected : null);
  const refreshing = loading || (detailLoading && currentDetail !== null);
  const reload = () => { listRequest.current += 1; setReloadKey(key => key + 1); };
  // Confirmed expiry wins; otherwise an earlier detail error must not mask the list's recheck.
  const eventReadErrors = kind === 'events' ? [listError, error, notesError, relationsError] : [];
  const authFailure = eventReadErrors.find(reason => loginRefreshErrorCode(reason) === 'AUTH_SESSION_EXPIRED')
    || eventReadErrors.find(reason => loginRefreshErrorCode(reason) || nativeErrorCode(reason) === 'AUTH_RECHECK_REQUIRED');
  const refreshFailure = nativeErrorCode(authFailure) === 'AUTH_RECHECK_REQUIRED' ? authRecheckError || authFailure : authFailure;
  const eventListFailure = refreshFailure || listError;
  const detailFailure = kind === 'events' ? refreshFailure || listError || error || notesError || relationsError : error;
  const signInAgain = loginRefreshErrorCode(refreshFailure) === 'AUTH_SESSION_EXPIRED' ? onSignInAgain : undefined;
  const eventErrorActions = (reason: string, feedback = true) => <>
    <button type="button" className="event-empty-action" disabled={loading && !signInAgain} onClick={signInAgain ?? reload}>{t(signInAgain ? "重新登录" : "重试")}</button>
    {feedback && loginRefreshErrorCode(reason) === 'AUTH_REFRESH_UNKNOWN' && <button type="button" className="event-empty-action" onClick={() => requestFeedback('login', 'events')}>{t("反馈此问题")}</button>}
  </>;
  const report = kind === 'reports' ? displayedDetail as ReportItem | null : null;
  const event = kind === 'events' ? displayedDetail as EventDetail | null : null;
  const eventActionsBlocked = !detailScope || actionBusy !== null;
  const english = getUiLanguage() === 'English';
  const eventStatusLabel = (status?: string | null) => status === 'open' ? t('待跟进')
    : status === 'done' && english ? 'Completed' : statusLabel(status);
  const eventRelevance = event ? viewerRelevanceLabel(event) : '';
  const relatedEvents = useMemo(() => {
    if (!event) return [];
    const byId = new Map<number, RelatedEvent>();
    const eventById = new Map<number, EventItem>(items.filter(item => 'content' in item).map(item => [item.id, item as EventItem]));
    relations.forEach(relation => {
      const otherId = relation.left_event_id === event.id
        ? relation.right_event_id
        : relation.right_event_id === event.id ? relation.left_event_id : null;
      if (!otherId || otherId === event.id) return;
      const known = eventById.get(otherId);
      byId.set(otherId, {
        id: otherId,
        title: known?.title,
        status: known?.status,
        relation_type: relationKindLabel(relation.relation_kind),
        relation_id: relation.id,
      });
    });
    // A relation row the space-wide list has not refreshed yet still belongs here.
    (event.relations ?? event.related_events ?? []).forEach(item => {
      const id = item.event_id ?? item.related_event_id ?? item.target_event_id ?? item.source_event_id ?? item.id;
      if (id && id !== event.id && !byId.has(id)) byId.set(id, { ...item, id });
    });
    // `relation_ids` are EventRelation primary keys, not event ids, so only the
    // explicit related-event id list may add rows here.
    idList(event.related_event_ids).forEach(id => { if (id !== event.id && !byId.has(id)) byId.set(id, { id }); });
    return Array.from(byId.values());
  }, [event, relations, items]);
  const linkCandidates = useMemo(() => {
    if (!event) return [];
    const linked = new Set(relatedEvents.map(relation => relation.id));
    const needle = pickerQuery.trim().toLowerCase();
    return linkList.items
      .filter(item => item.id !== event.id && !linked.has(item.id))
      .filter(item => !needle || item.title.toLowerCase().includes(needle));
  }, [event, linkList.items, relatedEvents, pickerQuery]);
  const eventTags = useMemo(() => (event?.tags ?? []).map(tag => tag.label).filter((label): label is string => !!label), [event]);
  const eventPeople = useMemo(() => {
    const people = new Set<string>();
    eventNotes.forEach(note => noteParts(note).messages.forEach(message => { if (message.who) people.add(message.who); }));
    return people.size;
  }, [eventNotes]);
  const timelineRows = useMemo(() => [
    ...[...eventNotes].reverse().map(note => ({ kind: 'note' as const, note })),
    ...relatedEvents.map(relation => ({ kind: 'link' as const, relation })),
  ], [eventNotes, relatedEvents]);
  const allRawOpen = eventNotes.length > 0 && eventNotes.every(note => openNotes[note.id]);
  const toggleAllRaw = () => setOpenNotes(allRawOpen ? {} : Object.fromEntries(eventNotes.map(note => [note.id, true])));
  const reportSections = (report?.sections ?? []).filter(section => section.items?.length);
  const reportItemCount = reportSections.reduce((count, section) => count + (section.items?.length ?? 0), 0);
  const reportView = reportPresentation(report ?? {}, reportItemCount > 0);
  const periodStart = reportPeriodDate(report?.period_start);
  const periodEnd = reportPeriodDate(report?.period_end);
  const applyEventUpdate = (updated: EventItem) => {
    if (!scopeStillCurrent()) return;
    clearPageSnapshots();
    setDetail(current => (current && 'content' in current && (current as EventItem).id === updated.id
      ? { ...(current as EventDetail), ...updated }
      : current));
    setItems(current => current.map(item => (item.id === updated.id ? { ...item, ...updated } : item)));
    setEventPage(1);
    reload();
  };
  const startEdit = () => {
    if (!event) return;
    setEditTitle(event.title ?? '');
    setEditContent(event.content ?? '');
    setActionError('');
    setEditing(true);
  };
  const saveEventEdit = async () => {
    if (!event || !spaceId || actionBusy) return;
    setActionBusy('save');
    setActionError('');
    try {
      const updated = await invoke<EventItem>('devify_event_update', {
        spaceId, eventId: event.id, title: editTitle.trim(), content: editContent,
      });
      if (updated?.id) applyEventUpdate(updated);
      setEditing(false);
    } catch (reason) {
      setActionError(String(reason));
    } finally {
      setActionBusy(null);
    }
  };
  const toggleEventStatus = async () => {
    if (!event || !spaceId || eventActionsBlocked || !scopeStillCurrent()) return;
    const scope = listScope.current;
    const sameSource = () => scopeStillCurrent() && scope?.page === listScope.current?.page && scope?.source === listScope.current?.source;
    setActionBusy('status');
    setActionError('');
    try {
      const updated = await invoke<EventItem>('devify_event_update', {
        spaceId, eventId: event.id, status: isDone(event.status) ? 'open' : 'done',
      });
      if (!updated?.id) return;
      clearPageSnapshots();
      if (!sameSource()) return;
      setRelevanceCounts(null);
      changePage(1);
      reload();
    } catch (reason) {
      if (sameSource()) setActionError(String(reason));
    } finally {
      if (sameSource()) setActionBusy(null);
    }
  };
  const refreshRelations = async () => {
    if (!spaceId || !scopeStillCurrent()) return;
    const list = await invoke<EventRelationRecord[]>('devify_event_relations', { spaceId });
    if (scopeStillCurrent()) setRelations(list ?? []);
  };
  const linkEvent = async (targetId: number) => {
    if (!event || !spaceId || actionBusy) return;
    setActionBusy('link');
    setActionError('');
    try {
      await invoke<EventRelationRecord>('devify_event_relation_create', {
        spaceId, leftEventId: event.id, rightEventId: targetId, relationKind: 'related', decision: 'accepted',
      });
      clearPageSnapshots();
      setPickerOpen(false);
      await refreshRelations();
    } catch (reason) {
      setActionError(String(reason));
    } finally {
      setActionBusy(null);
    }
  };
  const removeNote = async (note: EventNote) => {
    if (!spaceId || !event || actionBusy) return;
    const owner = notesOwner.current;
    setActionBusy('unlink');
    setActionError('');
    try {
      await invoke('devify_event_note_remove', { spaceId, eventId: event.id, noteId: note.id });
      clearPageSnapshots();
      if (notesOwner.current === owner) {
        setEventNotes(current => current.filter(item => item.id !== note.id));
        setRemovedNotes(current => [...current, note]);
      }
    } catch (reason) {
      setActionError(String(reason));
    } finally {
      setActionBusy(null);
    }
  };
  const undoRemoveNotes = async () => {
    if (!spaceId || !event || !removedNotes.length || actionBusy) return;
    const owner = notesOwner.current;
    setActionBusy('unlink');
    setActionError('');
    try {
      const notes = [...removedNotes];
      for (const note of notes) {
        await invoke('devify_event_note_assign', { spaceId, eventId: event.id, noteId: note.id });
      }
      clearPageSnapshots();
      if (notesOwner.current !== owner) return;
      setRemovedNotes([]);
      const restored = await invoke<EventNote[]>('devify_event_notes', { spaceId, eventId: event.id });
      if (notesOwner.current === owner) setEventNotes(sortNotes(restored ?? []));
    } catch (reason) {
      setActionError(String(reason));
    } finally {
      setActionBusy(null);
    }
  };
  const addProgress = async () => {
    if (!spaceId || !event || actionBusy) return;
    if (!progressText.trim()) {
      setActionError(t("请先填写进展内容。"));
      return;
    }
    const owner = notesOwner.current;
    setActionBusy('save');
    setActionError('');
    try {
      await invoke('devify_event_note_create', {
        spaceId,
        eventId: event.id,
        text: progressText,
        startAt: new Date().toISOString(),
      });
      clearPageSnapshots();
      if (notesOwner.current !== owner) return;
      setProgressText('');
      setAddingProgress(false);
      const notes = await invoke<EventNote[]>('devify_event_notes', { spaceId, eventId: event.id });
      if (notesOwner.current === owner) setEventNotes(sortNotes(notes ?? []));
    } catch (reason) {
      setActionError(String(reason));
    } finally {
      setActionBusy(null);
    }
  };
  const unlinkEvent = async (relationId: number) => {
    if (!spaceId || actionBusy) return;
    setActionBusy('unlink');
    setActionError('');
    try {
      await invoke('devify_event_relation_delete', { spaceId, relationId });
      clearPageSnapshots();
      await refreshRelations();
    } catch (reason) {
      setActionError(String(reason));
    } finally {
      setActionBusy(null);
    }
  };
  const openRelatedEvent = (eventId: number) => {
    if (kind === 'events') {
      if (filteredItems.some(item => item.id === eventId)) {
        setRelatedDetailId(null);
        setSelectedId(eventId);
      } else {
        setRelatedDetailId(eventId);
      }
    } else onOpenEvent?.(eventId);
  };
  const generateReport = async () => {
    clearPageSnapshots();
    if (!spaceId || generating) return;
    setGenerating(true);
    setGenError('');
    try {
      const range = genRange(genType);
      const created = await invoke<{ data?: { id?: number } } | { id?: number }>('devify_report_create', {
        spaceId,
        title: range.title,
        periodStart: range.start.toISOString(),
        periodEnd: range.end.toISOString(),
      });
      const id = (created as { data?: { id?: number } }).data?.id ?? (created as { id?: number }).id;
      if (id) pendingSelect.current = id;
      setCreating(false);
      setReloadKey(key => key + 1);
    } catch (reason) {
      setGenError(String(reason));
    } finally {
      setGenerating(false);
    }
  };

  const changePage = (value: number) => {
    listRequest.current += 1;
    clearList(); setLoading(true); setEventPage(value);
  };
  const changeFilter = (value: string) => {
    if (value === filter) return;
    if (kind === 'events') changePage(1);
    setFilter(value);
  };
  const changeCompletion = (value: CompletionFilter) => {
    if (!canFilterCompletion || value === completionFilter || !scopeStillCurrent()) return;
    setRelevanceCounts(null);
    changePage(1);
    if (sourceScope?.generation === pageSnapshotGeneration() && !search.waiting && !search.tooLong) {
      const target = { ...sourceScope, filter: eventFilter, number: 1, keyword: search.keyword, completion: value };
      const key = listSnapshotKey(kind, userId, target);
      const cached = key ? readPageSnapshot<ListSnapshot>(key) : undefined;
      if (cached) {
        listScope.current = target;
        const focus = eventFilter === 'all' && value === 'all' && !search.keyword ? focusId : null;
        restoreList(cached, target, focus ?? cached.list.find(item => matchesLocalQuery(item, kind, localNeedle))?.id ?? null);
      }
    }
    setCompletionFilter(value);
  };
  const changeQuery = (value: string) => {
    setQuery(value);
    if (search.supported && value.trim() !== query.trim()) changePage(1);
  };
  const allCount = relevanceCounts ? relevanceCounts.my_todo + relevanceCounts.related + relevanceCounts.other : filter === 'all' ? total : null;
  const anyEvents = completion !== 'all' || (allCount ?? 0) > 0 || (relevanceCounts === null && kind === 'events' && filter !== 'all');
  const filterLabel = kind === 'events'
    ? t(legacyEvents ? '全部待办' : EVENT_FILTERS.find(([value]) => value === filter)?.[1] ?? '全部')
    : t(filter === 'all' ? "全部" : filter);
  const reportListFailed = kind === 'reports' && !!listError && !items.length;
  const filterPills: Array<[string, string, number | null]> = kind === 'events'
    ? EVENT_FILTERS.map(([value, label]) => [value, t(label), relevanceCounts?.[value] ?? null])
    : REPORT_TYPES.map(([value, label]) => {
      const count = value === 'all' ? items.length : items.filter(item => reportKind(item.title) === value).length;
      return [value, t(label), reportListFailed ? null : count];
    });
  const visibleCount = !hasListResult ? '—'
    : !search.supported && query.trim() ? filteredItems.length : total;
  const completionControls = (pending: boolean) => (
    <div className="event-list-toolbar">
      <span className="event-result-count">{!pending && visibleCount === 1 ? t('1 个待办') : tf('{0} 个待办', pending ? '—' : visibleCount)}</span>
      <div className="analysis-pills event-completion-filters" role="group" aria-label={t('完成状态')}>
        {COMPLETION_FILTERS.map(([value, label, translation]) => <button
          key={value}
          type="button"
          className={!pending && completion === value ? 'on' : ''}
          aria-pressed={!pending && completion === value}
          disabled={pending || !canFilterCompletion}
          onClick={() => changeCompletion(value)}
        >{english ? translation : label}</button>)}
      </div>
    </div>
  );

  const pageTitle = t(copy.title);
  const pageEmpty = t(copy.empty);
  if (!isTauri()) return <div className="analysis-page"><div className="analysis-empty"><h2>{t("请在桌面应用中查看")}</h2><p>{t("待办和报告在上传处理后生成，桌面端负责同步并展示。")}</p></div></div>;
  if (snapshotScope.changing || scopeChanged || (listLoading && !items.length && (kind !== 'events' || listScope.current?.page !== pageKey))) {
    return <LoadingPage title={pageTitle} sidebarControls={kind === 'events' ? completionControls(true) : undefined} />;
  }
  if (kind === 'events' && listError && !items.length && !sourceScope) return <div className="analysis-page">
    <div className="analysis-empty error" role="alert">
      <h2>{t("无法读取待办")}</h2>
      <p>{errorText(eventListFailure)}</p>
      {eventErrorActions(eventListFailure)}
    </div>
  </div>;

  return <div className={`analysis-page ${kind === 'events' ? 'event-workspace' : 'report-workspace'}`}>
    <aside className="analysis-side" aria-label={tf("{0}列表", pageTitle)}>
      <h1>{pageTitle}</h1>
      {kind === 'events' && legacyEvents && <p role="status">{t('当前服务暂不支持个人分类，暂时显示全部待办。')}</p>}
      {kind === 'events' && eventListFailure && <p className="event-load-error" role="status">
        <span>{errorText(eventListFailure)}</span>
        {listError && hasListResult && <small>{t("当前显示的是上次成功读取的待办。")}</small>}
        {eventErrorActions(eventListFailure, false)}
      </p>}
      {kind === 'reports' && listError && !reportListFailed && <p role="status">{items.length ? t("暂时无法更新，显示上次读取的内容。") : errorText(listError)}<button type="button" onClick={reload}>{t("重试")}</button></p>}
      <p className="analysis-side-count">{kind === 'events' ? tf("{0} 个待办 · 跨全部会话", allCount ?? '—') : tf("{0} 份报告", reportListFailed ? '—' : items.length)}</p>

      <div className="analysis-search">
        <input value={query} spellCheck={false} placeholder={kind === 'events' && !search.supported ? t('搜索当前页待办') : tf("搜索{0}", pageTitle)} aria-label={kind === 'events' && !search.supported ? t('搜索当前页待办') : tf("搜索{0}", pageTitle)} onChange={change => changeQuery(change.target.value)}/>
      </div>

      {kind === 'reports' && <button type="button" className={`analysis-side-new${creating ? ' on' : ''}`} disabled={reportListFailed} onClick={() => { setCreating(true); setGenError(''); }}>{t("＋ 生成报告")}</button>}

      <div className="analysis-pills" role="group" aria-label={t(kind === 'events' ? '我的角色' : '筛选')}>
        {filterPills.map(([value, label, count]) => <button
          key={value}
          type="button"
          aria-pressed={filter === value}
          disabled={kind === 'events' && legacyEvents}
          className={filter === value ? 'on' : ''}
          onClick={() => changeFilter(value)}
        >{label}<small>{count ?? '—'}</small></button>)}
      </div>

      {kind === 'events' && completionSupported !== false && !legacyEvents && completionControls(false)}

      <div className="analysis-items">
        {kind === 'events' && listLoading && <p className="analysis-list-empty" role="status">{t('正在加载待办')}</p>}
        {filteredItems.map(item => {
          const status = kind === 'events' ? (item as EventItem).status : (item as ReportItem).status;
          const relevance = kind === 'events' ? viewerRelevanceLabel(item as EventItem) : '';
          const when = kind === 'events' ? (item as EventItem).last_activity_at : (item as ReportItem).generated_at;
          return <button key={item.id}
            type="button"
            aria-current={item.id === detailId ? 'true' : undefined}
            className={item.id === detailId ? 'on' : ''}
            onClick={() => { setCreating(false); setRelatedDetailId(null); setSelectedId(item.id); }}
          >
            {kind === 'reports'
              ? <span className="report-mini-badge">{reportBadge(item as ReportItem)}</span>
              : <span className="event-list-icon" aria-hidden="true"><DoneDot done={isDone(status)}/></span>}
            <span>
              <strong>{item.title || `${pageTitle} #${item.id}`}</strong>
              {kind === 'events' ? <small className="event-list-meta"><span>{[eventStatusLabel(status), relevance].filter(Boolean).join(' · ')}</span>{when && <time dateTime={when}>{shortDate(when)}</time>}</small>
                : <small>{reportType(item as ReportItem)}{when ? ` · ${shortDate(when)}` : ''}</small>}
            </span>
            </button>;
        })}
        {!listLoading && !filteredItems.length && (kind === 'events' ? hasListResult || !eventListFailure : items.length > 0) && (
          kind === 'events' ? <p className="analysis-list-empty">{t("没有符合筛选条件的")}{pageTitle}</p> :
          <div className="analysis-list-empty">
            <p role="status">{t("当前筛选下没有记录。")}</p>
            {!!query.trim() && <button type="button" onClick={() => changeQuery('')}>{t("清除搜索")}</button>}
          </div>
        )}
      </div>
      {kind === 'events' && (eventPage > 1 || hasNextPage) && <nav className="event-pagination" aria-label={t('待办分页')}>
        <button type="button" disabled={listLoading || eventPage === 1} onClick={() => changePage(eventPage - 1)}>{t('上一页')}</button>
        <span>{tf('第 {0} / {1} 页', eventPage, Math.max(1, Math.ceil((total ?? 0) / 50)))}</span>
        <button type="button" disabled={listLoading || !hasNextPage} onClick={() => changePage(eventPage + 1)}>{t('下一页')}</button>
      </nav>}
      <SidebarResizeHandle/>
    </aside>

    <main className="analysis-main">
      <header className="analysis-top">
        <div className="analysis-crumbs"><span className="analysis-crumb-root">{pageTitle}</span><span className="analysis-crumb-sep">/</span><span className="analysis-crumb-current">{filterLabel}</span></div>
        <div className="analysis-top-actions">
          {kind === 'events' && event && <>
            <button type="button" disabled={eventActionsBlocked} onClick={startEdit}>{t("编辑")}</button>
            <button type="button" disabled={eventActionsBlocked} onClick={() => { setActionError(''); setPickerQuery(''); setPickerOpen(true); }}>{t("关联待办")}</button>
            {((event.evidence?.length ?? 0) > 0 || eventNotes.length > 0) && <button type="button" onClick={() => setEventTab('sources')}>{t("查看全部原文")}</button>}
            <button
              type="button"
              className={isDone(event.status) ? '' : 'primary'}
              disabled={eventActionsBlocked}
              onClick={() => void toggleEventStatus()}
            >{actionBusy === 'status' ? t("保存中…") : isDone(event.status) ? t("重新打开") : t("标记完成")}</button>
          </>}
          <button type="button" className="analysis-refresh" disabled={refreshing || Boolean(signInAgain)} aria-busy={refreshing} onClick={reload}>
            {refreshing && <span className="loading-skeleton-spinner" aria-hidden="true"/>}
            {t("刷新")}
          </button>
        </div>
      </header>

      <div className="analysis-doc-wrap">
        {reportListFailed && !creating && <div className="analysis-empty report-empty error" role="alert">
          <h2>{t("同步失败")}</h2>
          <p>{errorText(listError)}</p>
          <button type="button" className="event-empty-action" onClick={reload}>{t("重试")}</button>
        </div>}
        {kind === 'reports' && !creating && !reportListFailed && !items.length && !detailLoading && !error && <div className="analysis-empty report-empty">
          <h2>{pageEmpty}</h2>
          <p>{t("可以按需生成第一份报告，也可以在智能分析中设置定期生成。")}</p>
          <button type="button" className="event-empty-action" onClick={() => setCreating(true)}>{t("生成报告")}</button>
        </div>}
        {kind === 'reports' && creating && <div className="report-create">
          <header>
            <h2>{t("生成报告")}</h2>
            <p>{t("日报、周报、月报会按时自动生成；这里可以随时按需补生成一份。")}</p>
          </header>
          <div className="report-create-grid">
            <span className="report-create-label">{t("类型")}</span>
            <div className="report-create-field">
              <div className="report-seg" role="group" aria-label={t("报告类型")}>
                {["日报", "周报", "月报"].map(type => <button
                  key={type}
                  type="button"
                  aria-pressed={genType === type}
                  className={genType === type ? 'on' : ''}
                  onClick={() => setGenType(type)}
                >{t(type)}</button>)}
              </div>
              <small>{t(genRange(genType).hint)}</small>
            </div>
          </div>
          {genError && <p className="analysis-action-error" role="alert">{errorText(genError)}</p>}
          <button type="button" className="report-create-submit" disabled={generating} onClick={() => void generateReport()}>{generating ? t("正在提交…") : t("生成")}</button>
          <p className="report-create-note">{t("会按所选区间重新汇总待办；生成完成后会出现在左侧列表，标题为「")}{genRange(genType).title}」。</p>
        </div>}

        {!(kind === 'reports' && creating) && <>
        {(detailLoading || (kind === 'events' && listLoading)) && !currentDetail && <LoadingSkeleton label={t("正在加载详情")} kind="detail" />}
        {detailFailure && <div className={kind === 'reports' ? 'analysis-empty report-empty error' : 'analysis-action-error event-load-error'} role="alert">
          <span>{errorText(detailFailure)}</span>
          {kind === 'events' ? <>
            {currentDetail && <small>{t("部分详情可能不是最新的。")}</small>}
            {eventErrorActions(detailFailure)}
          </> : <button type="button" className="event-empty-action" onClick={reload}>{t("重试")}</button>}
        </div>}
        {kind === 'events' && detailId == null && !detailLoading && !listLoading && (hasListResult || !detailFailure) && <div className="analysis-empty event-empty" role="status">
          <h2>{anyEvents ? t("当前筛选下没有记录。") : pageEmpty}</h2>
          <p>{anyEvents ? t("可切换筛选查看其他待办。") : t("已备份的聊天大约每小时分析一次，生成的待办会显示在这里。可在「智能分析 → 聊天待办分析」中调整设置。")}</p>
          {query.trim() ? <button type="button" className="event-empty-action" onClick={() => changeQuery('')}>{t('清除搜索')}</button>
            : !anyEvents && onOpenAnalysisSettings && <button type="button" className="event-empty-action" onClick={onOpenAnalysisSettings}>{t("设置聊天待办分析")}</button>}
        </div>}

        {event && <article className="analysis-doc">
          {editing ? <div className="analysis-edit">
            <input
              className="analysis-edit-title"
              value={editTitle}
              aria-label={t("待办标题")}
              onChange={change => setEditTitle(change.target.value)}
            />
            <label className="analysis-edit-label" htmlFor="event-edit-summary">{t("摘要")}</label>
            <textarea
              id="event-edit-summary"
              value={editContent}
              rows={4}
              onChange={change => setEditContent(change.target.value)}
            />
            {actionError && <p className="analysis-action-error" role="alert">{errorText(actionError)}</p>}
            <div className="analysis-edit-foot">
              <span>{t("保存后以你的版本为准，云端不会覆盖")}</span>
              <button type="button" disabled={actionBusy === 'save'} onClick={() => { setEditing(false); setActionError(''); }}>{t("取消")}</button>
              <button type="button" className="primary" disabled={eventActionsBlocked} onClick={() => void saveEventEdit()}>{actionBusy === 'save' ? t("保存中…") : t("保存")}</button>
            </div>
          </div> : <header className="analysis-head">
            <div className="event-heading"><span className="event-heading-icon" aria-hidden="true"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.7" strokeLinejoin="round"><path d="m12 3 9 5-9 5-9-5 9-5Z"/><path d="m3 12 9 5 9-5M3 16l9 5 9-5"/></svg></span><div><h1>{event.title}</h1>
            <div className="event-heading-meta"><div className="analysis-status">
              <DoneDot done={isDone(event.status)}/>
              <span>{eventStatusLabel(event.status)}</span>
            </div>{eventRelevance && <span>{eventRelevance}</span>}<span className="analysis-meta">{[eventNotes.length ? tf("{0} 条进展", eventNotes.length) : '', eventPeople ? tf("{0} 人", eventPeople) : '', event.last_activity_at ? tf("最近活动 {0}", shortDate(event.last_activity_at)) : ''].filter(Boolean).join(' · ')}</span></div></div></div>
            <nav className="event-section-nav" aria-label={t("待办详情")}>
              <button type="button" aria-pressed={eventTab === 'overview'} onClick={() => setEventTab('overview')}>{t("概览")}</button>
              <button type="button" aria-pressed={eventTab === 'sources'} onClick={() => setEventTab('sources')}>{t("进展与原文")}</button>
            </nav>
            {eventTab === 'overview' && <section className="analysis-current-state" aria-labelledby="analysis-current-title">
              <h2 id="analysis-current-title">{t("待办概述")}</h2>
              <p className="analysis-summary">{event.content || t("尚未返回待办内容。")}</p>
            </section>}
          </header>}
          {actionError && !editing && <p className="analysis-action-error" role="alert">{errorText(actionError)}</p>}

          <section className="analysis-timeline" id="event-timeline">
            <div className="analysis-block-head"><h2>{t("时间线")}</h2>{eventTab === 'sources' && eventNotes.length > 0 && !event.evidence?.length && <button type="button" className="analysis-raw-toggle" onClick={toggleAllRaw}>{allRawOpen ? t("收起全部原文") : t("查看全部原文")}</button>}</div>
            {eventTab === 'sources' && !!event.evidence?.length && <div className="analysis-raw event-source-list">
              {event.evidence.map(source => <div className={`analysis-raw-item${isViewerEvidence(event, source.message_id) ? ' event-personal-evidence' : ''}`} key={source.id}>
                <span>{[source.sender_name, shortDate(source.occurred_at), isViewerEvidence(event, source.message_id) && t('原文依据')].filter(Boolean).join(' · ')}</span>
                <p>{source.content}</p>
              </div>)}
            </div>}
            {timelineRows.length === 0 && !detailFailure && !(eventTab === 'sources' && event.evidence?.length) && <p className="analysis-list-empty">{t("还没有为这个待办记录进展。")}</p>}
            {timelineRows.map((row, index) => {
              const last = index === timelineRows.length - 1;
              if (row.kind === 'link') {
                const relation = row.relation;
                return <div className="analysis-step analysis-step-link" key={`rel-${relation.id}`}>
                  <time/>
                  <span className="analysis-step-gutter" aria-hidden="true"><i/>{!last && <b/>}</span>
                  <div className="analysis-step-body">
                    <div className="analysis-step-tags">
                      <span className="analysis-tag">{t("关联待办")}</span>
                      <span className="analysis-conv">{[relation.relation_type || relation.type || relation.label, relation.status ? statusLabel(relation.status) : ''].filter(Boolean).join(' · ')}</span>
                      {relation.relation_id && <button type="button" className="analysis-step-act" disabled={eventActionsBlocked} onClick={() => void unlinkEvent(relation.relation_id!)}>{t("取消关联")}</button>}
                    </div>
                    <button type="button" className="analysis-step-preview link" onClick={() => openRelatedEvent(relation.id)}>↗ {relation.title || tf("待办 #{0}", relation.id)}</button>
                  </div>
                </div>;
              }
              const note = row.note;
              const parts = noteParts(note);
              const open = !!openNotes[note.id];
              return <div className={`analysis-step${note.origin === 'manual' ? ' manual' : ''}`} key={note.id}>
                <time>{clockDate(note.start_at || note.end_at)}</time>
                <span className={`analysis-step-gutter${last ? ' last' : ''}`} aria-hidden="true"><i/>{!last && <b/>}</span>
                <div className="analysis-step-body">
                  <div className="analysis-step-tags">
                    {parts.tag && <span className="analysis-tag">{parts.tag}</span>}
                    <span className="analysis-conv">{parts.conversation}</span>
                    <button type="button" className="analysis-step-act" disabled={eventActionsBlocked} onClick={() => void removeNote(note)}>{t("移出此待办")}</button>
                  </div>
                  {note.origin === 'manual' && <p className="analysis-step-preview">{note.content}</p>}
                  {parts.messages.length > 0 && note.origin !== 'manual' && <button
                    type="button"
                    className={`analysis-raw-toggle${open ? ' on' : ''}`}
                    aria-expanded={open}
                    aria-controls={`event-note-raw-${note.id}`}
                    onClick={() => setOpenNotes(current => ({ ...current, [note.id]: !open }))}
                  >{open ? t("收起原文") : tf("展开原文 {0} 条", parts.messages.length)}</button>}
                  {open && <div className="analysis-raw" id={`event-note-raw-${note.id}`}>
                    {parts.messages.map((message, messageIndex) => <div className="analysis-raw-item" key={messageIndex}>
                      {(message.who || message.stamp) && <span>{[message.who, message.stamp].filter(Boolean).join(' · ')}</span>}
                      <p>{message.text}</p>
                    </div>)}
                  </div>}
                </div>
              </div>;
            })}
            {removedNotes.length > 0 && <div className="analysis-removed">
              <span/>
              <span/>
              <div>{t("已移出")} {removedNotes.length} {t("条进展（已反馈给云端）")}<button type="button" disabled={eventActionsBlocked} onClick={() => void undoRemoveNotes()}>{t("撤销")}</button></div>
            </div>}
            <div className="analysis-add">
              <span/>
              <span/>
              <div>
                {!addingProgress && <button type="button" className="analysis-add-open" disabled={eventActionsBlocked} onClick={() => { setActionError(''); setAddingProgress(true); }}>{t("＋ 补充进展（电话、会议等聊天之外的信息）")}</button>}
                {addingProgress && <div className="analysis-add-card">
                  <textarea
                    autoFocus
                    rows={2}
                    value={progressText}
                    aria-label={t("补充进展")}
                    placeholder={t("例如：下午电话沟通，客户同意修复延到下周三")}
                    onChange={change => setProgressText(change.target.value)}
                  />
                  <div className="analysis-add-foot">
                    <button type="button" disabled={actionBusy === 'save'} onClick={() => { setAddingProgress(false); setProgressText(''); setActionError(''); }}>{t("取消")}</button>
                    <button type="button" className="primary" disabled={eventActionsBlocked} onClick={() => void addProgress()}>{actionBusy === 'save' ? t("保存中…") : t("添加到时间线")}</button>
                  </div>
                </div>}
              </div>
            </div>
          </section>
            {eventTags.length > 0 && <section className="event-topics" aria-label={t("关联主题")} key={event.id}>
              <h2>{t("关联主题")}</h2><div className="event-topic-tags">{eventTags.slice(0, 8).map((tag, index) => <span className="event-topic-tag" key={`${index}-${tag}`}>{tag}</span>)}</div>
              {eventTags.length > 8 && <details className="event-topic-more"><summary>{t("查看全部")} {eventTags.length} {t("个")}</summary><div className="event-topic-tags">{eventTags.slice(8).map((tag, index) => <span className="event-topic-tag" key={`${index}-${tag}`}>{tag}</span>)}</div></details>}
            </section>}
        </article>}

        {report && <article className="report-doc">
          <header className="report-head">
            <span className="report-badge">{reportBadge(report)}</span>
            <div>
              <h1>{report.title}</h1>
              <p>{reportType(report)} · {!reportView.notice && report.generated_at ? tf("{0} 生成", date(report.generated_at)) : statusLabel(report.status)}</p>
            </div>
          </header>

          <div className="report-summary">
            {(periodStart || periodEnd || reportItemCount > 0) && <div className="report-stats">
              {(periodStart || periodEnd) && <span>{t("报告周期")} {date(periodStart)} – {date(periodEnd)}</span>}
              {reportItemCount > 0 && <span>{reportSections.length} {t("个分类 ·")} {reportItemCount} {t("项")}</span>}
            </div>}
            {reportView.notice && <p role={report.status === 'failed' ? 'alert' : 'status'}>{reportView.notice}</p>}
            {reportView.content ? <div className="report-markdown wxv-ai-body">{renderAgentMarkdown(reportView.content)}</div> : !reportView.notice && <p>{t("尚未返回正文。")}</p>}
          </div>

          {reportSections.map(section => <section className="report-section" key={section.id}>
            <h3>{reportSectionTitle(section, report)} · {section.items?.length}</h3>
            <div className="report-items">
              {(section.items ?? []).map(item => {
                const eventSource = item.sources?.find(source => source.event_id)?.event_id;
                const noteSource = item.sources?.find(source => source.note_id)?.note_id;
                const target: EvidenceTarget | null = eventSource
                  ? { kind: 'event', id: eventSource }
                  : noteSource ? { kind: 'note', id: noteSource } : null;
                return <button
                  type="button"
                  className="report-item"
                  key={item.id}
                  onClick={() => target && setEvidence(target)}
                  disabled={!target}
                >
                  <span className="report-item-dot" aria-hidden="true"/>
                  <span className="report-item-body">
                    <strong>{item.title}</strong>
                    {(item.summary || item.time_text || item.contact_text || item.followup_text) && <small>
                      {[item.summary, item.time_text, item.contact_text, item.followup_text].filter(Boolean).join(' · ')}
                    </small>}
                  </span>
                  {item.label && <span className="report-item-label">{t(item.label)}</span>}
                </button>;
              })}
            </div>
          </section>)}

          {reportItemCount > 0 && <p className="report-note">{t("每一项都是待办，点击可在右侧预览；需要完整时间线时再打开详情。")}</p>}
        </article>}
        </>}

      </div>
    </main>

    {pickerOpen && event && <div className="analysis-picker-backdrop" role="presentation" onClick={() => setPickerOpen(false)}>
      <div className="analysis-picker" role="dialog" aria-modal="true" aria-label={t("关联待办")} onClick={stop => stop.stopPropagation()}>
        <header>
          <span>{t("关联到「")}{event.title}」</span>
          <input autoFocus value={pickerQuery} placeholder={t("搜索待办…")} aria-label={t("搜索可关联的待办")} onChange={change => setPickerQuery(change.target.value)}/>
        </header>
        <div className="analysis-picker-list">
          {linkList.loading && <p className="analysis-list-empty" role="status">{t('正在加载待办')}</p>}
          {linkList.error && <p role="alert">{errorText(linkList.error)} <button type="button" onClick={() => setPickerReload(value => value + 1)}>{t('重试')}</button></p>}
          {linkCandidates.map(item => <div className="analysis-picker-row" key={item.id}>
            <DoneDot done={isDone(item.status)}/>
            <span>
              <strong>{item.title || tf("待办 #{0}", item.id)}</strong>
              <small>{[statusLabel(item.status), item.last_activity_at ? shortDate(item.last_activity_at) : ''].filter(Boolean).join(' · ')}</small>
            </span>
            <button type="button" disabled={eventActionsBlocked} onClick={() => void linkEvent(item.id)}>{t("关联")}</button>
          </div>)}
          {!linkList.loading && !linkList.error && !linkCandidates.length && <p className="analysis-list-empty">{t("没有可关联的待办")}</p>}
        </div>
        <footer>{t("关联：两件事相关，但各自独立跟踪。你的操作会反馈给云端，之后的新消息按此归类。")}</footer>
      </div>
    </div>}

    {evidence && <EvidenceDrawer
      spaceId={spaceId}
      target={evidence}
      onClose={() => setEvidence(null)}
      onNavigate={setEvidence}
      onOpenDetail={target => { if (target.kind === 'event') onOpenEvent?.(target.id); }}
    />}
  </div>;
}
