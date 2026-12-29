import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { desktopInvoke } from '../../shared/api/desktopInvoke';
import type { SessionItem } from './local-reader/nativeTypes';

export type Session = SessionItem & { community?: { id: string; name: string; is_parent: boolean } | null };
export type UploadState = { username: string; state: 'pending' | 'local' | 'synced' | 'processing' | 'failed' | 'history_failed' | 'unknown'; new_messages: number };

type Scope = { accounts: string[]; enabled: boolean };
type Request = { scope: Scope; search: string | null; waitingForSearch: boolean };
type Summary = { selected_count: number; pending_count: number; unchecked_count: number; complete: boolean; revision: string };
type Page = { list: Array<{ session: Session; badge: UploadState }>; next_offset: number | null };
type AccountResult = { summary?: Summary; page?: Page; readFailed?: boolean; moreFailed?: boolean };
type Snapshot = { request: Request; accounts: Map<string, AccountResult> };
const PAGE_SIZE = 50;

async function readPending(accountId: string, search: string | null, offset = 0) {
  const limit = search === null ? 0 : PAGE_SIZE;
  const { list, next_offset, ...summary } = await desktopInvoke<Summary & Page>('chat_pending_sessions', {
    accountId, limit, ...(search && { search }), ...(offset > 0 && { offset }),
  });
  if (limit && next_offset !== null && (!Number.isSafeInteger(next_offset) || next_offset <= offset)) {
    throw new Error('Invalid pending conversation continuation');
  }
  return { summary, page: limit ? { list, next_offset } : undefined };
}

export function usePendingSessions(scope: Scope, search: string | null, waitingForSearch: boolean,
  runtimeRevision: number | undefined, refreshRevision: number, backupActive: boolean) {
  const request = useMemo(() => ({ scope, search, waitingForSearch }), [scope, search, waitingForSearch]);
  const active = useRef<Request>();
  const running = useRef<{ request: Request; refreshAgain: boolean }>();
  const last = useRef<Snapshot>();
  const [snapshot, setSnapshot] = useState<Snapshot>();
  const [reading, setReading] = useState<Request>();

  useLayoutEffect(() => {
    active.current = request;
    return () => {
      active.current = undefined;
      running.current = undefined;
    };
  }, [request]);

  const read = useCallback(async function read(more: boolean) {
    if (!scope.enabled || waitingForSearch || active.current !== request) return;
    if (running.current?.request === request) {
      if (!more) running.current.refreshAgain = true;
      return;
    }
    const saved = last.current?.request.scope === scope ? last.current : undefined;
    const sameList = saved?.request === request;
    if (more && !sameList) return;
    const accounts = new Map(saved?.accounts);
    if (!sameList) {
      // Counts do not depend on search; pages and offsets do.
      for (const [id, { summary }] of accounts) accounts.set(id, { summary });
    }
    const candidates = scope.accounts.filter(id => !more || accounts.get(id)?.page?.next_offset != null);
    const retryFailed = more && candidates.some(id => accounts.get(id)?.moreFailed);
    const ids = retryFailed ? candidates.filter(id => accounts.get(id)?.moreFailed) : candidates;
    if (!ids.length) return;
    const operation = { request, refreshAgain: false };
    running.current = operation;
    const isCurrent = () => running.current === operation && active.current === request;
    setReading(request);
    try {
      // The local reader, avatars and census share a bounded native read budget.
      for (const id of ids) {
        const previous = accounts.get(id);
        try {
          const { summary, page } = await readPending(id, search, more ? previous?.page?.next_offset ?? 0 : 0);
          if (!isCurrent()) return;
          if (more && previous?.page && page) {
            if (previous.summary?.revision === summary.revision) {
              accounts.set(id, { summary, page: { list: [...previous.page.list, ...page.list], next_offset: page.next_offset } });
            } else {
              // Offsets belong to one revision; never append a different ordering.
              const firstPage = await readPending(id, search);
              if (isCurrent()) accounts.set(id, firstPage);
            }
          } else if (previous?.page && previous.summary?.revision === summary.revision) {
            accounts.set(id, { summary, page: previous.page, moreFailed: previous.moreFailed });
          } else {
            accounts.set(id, { summary, page });
          }
        } catch {
          if (isCurrent()) accounts.set(id, { ...previous, ...(more ? { moreFailed: true } : { readFailed: true }) });
        }
        if (!isCurrent()) return;
      }
      if (!isCurrent()) return;
      last.current = { request, accounts };
      setSnapshot(last.current);
    } finally {
      if (isCurrent()) {
        running.current = undefined;
        setReading(undefined);
        if (operation.refreshAgain) void read(false);
      }
    }
  }, [request, scope, search, waitingForSearch]);

  const refresh = useCallback(() => { void read(false); }, [read]);
  const loadMore = useCallback(() => { void read(true); }, [read]);
  useEffect(refresh, [refresh, runtimeRevision, refreshRevision, backupActive]);

  const overview = snapshot?.request.scope === scope ? [...snapshot.accounts.values()] : [];
  const current = snapshot?.request === request ? snapshot.accounts : undefined;
  const reports = overview.flatMap(entry => entry.summary ? [entry.summary] : []);
  const readFailed = overview.some(entry => entry.readFailed);
  const allReported = scope.enabled && reports.length === scope.accounts.length;
  const complete = allReported && !readFailed && reports.every(report => report.complete && report.unchecked_count === 0);
  const interval = !complete || backupActive ? 5_000 : 60_000;
  useEffect(() => {
    if (!scope.enabled || waitingForSearch) return;
    const timer = window.setInterval(() => { if (!document.hidden) refresh(); }, interval);
    return () => window.clearInterval(timer);
  }, [scope.enabled, waitingForSearch, refresh, interval]);
  const rows = useMemo(() => current && search !== null
    ? [...current].flatMap(([accountId, entry]) => (entry.page?.list ?? []).map(row => ({ ...row, accountId })))
    : [], [current, search]);
  return {
    selectedCount: allReported ? reports.reduce((count, report) => count + report.selected_count, 0) : undefined,
    pendingCount: reports.length ? reports.reduce((count, report) => count + report.pending_count, 0) : undefined,
    complete,
    readFailed,
    moreFailed: !!current && [...current.values()].some(entry => entry.moreFailed),
    hasMore: !!current && [...current.values()].some(entry => entry.page?.next_offset != null),
    loading: scope.enabled && (waitingForSearch || !current || reading === request),
    rows, refresh, loadMore,
  };
}
