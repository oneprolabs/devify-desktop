import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { desktopInvoke } from '../../shared/api/desktopInvoke';
import { nativeErrorCode } from '../../shared/i18n/errorText';
import type { ChatAccount } from '../connectors/connectorDetect';
import type { Session } from './usePendingSessions';

type Row = Session & { accountId: string; source: string };
type Page = { rows: Row[]; offset: number; token: string; exhausted: boolean };
type Request = { accounts: ChatAccount[]; keyword: string; enabled: boolean; scope: object; refresh: number };
type Result = { request: Request; pages: Map<string, Page>; error: string; loading: boolean };

const SIZE = 50;

export function useSessionSearch(accounts: ChatAccount[], keyword: string, enabled: boolean, scope: object, refresh: number) {
  const request = useMemo(() => ({ accounts, keyword, enabled, scope, refresh }), [accounts, keyword, enabled, scope, refresh]);
  const active = useRef<Request>();
  const running = useRef<Request>();
  const current = useRef<Result>();
  const [result, setResult] = useState<Result>();
  const publish = (next: Result) => { current.current = next; setResult(next); };

  useLayoutEffect(() => {
    active.current = request;
    return () => { active.current = undefined; running.current = undefined; };
  }, [request]);

  async function read(more: boolean) {
    if (!enabled || !keyword || active.current !== request || running.current === request) return;
    const previous = current.current?.request === request ? current.current : undefined;
    if (more && !previous) return;
    const pages = more ? new Map(previous?.pages) : new Map<string, Page>();
    running.current = request;
    publish({ request, pages, error: '', loading: true });
    let error = '';
    try {
      for (const account of accounts) {
        const old = pages.get(account.id);
        if (more && old?.exhausted) continue;
        let token = old?.token ?? crypto.randomUUID();
        let offset = old?.offset ?? 0;
        const readPage = () => desktopInvoke<Session[]>('chat_sessions', {
          accountId: account.id, search: keyword, pageToken: token, offset, limit: SIZE,
        });
        try {
          let rows: Session[];
          try { rows = await readPage(); }
          catch (reason) {
            if (nativeErrorCode(reason) !== 'SESSION_PAGE_EXPIRED' || !offset) throw reason;
            token = crypto.randomUUID(); offset = 0;
            rows = await readPage();
          }
          if (active.current !== request) return;
          pages.set(account.id, {
            token, offset: offset + rows.length, exhausted: rows.length < SIZE,
            rows: [...(offset ? old?.rows ?? [] : []), ...rows.map(row => ({
              ...row, accountId: account.id, source: account.source ?? 'wechat',
            }))],
          });
        } catch (reason) {
          if (active.current !== request) return;
          error = String(reason);
        }
      }
      if (active.current === request) publish({ request, pages: new Map(pages), error, loading: false });
    } finally {
      if (running.current === request) running.current = undefined;
    }
  }

  useEffect(() => { void read(false); }, [request]);
  const visible = result?.request === request ? result : undefined;
  const rows = useMemo(() => visible ? [...visible.pages.values()].flatMap(page => page.rows) : [], [visible]);
  return {
    rows,
    loading: enabled && !!keyword && (!visible || visible.loading),
    error: visible?.error ?? '',
    hasMore: !!visible && accounts.some(account => !visible.pages.get(account.id)?.exhausted),
    loadMore: () => { void read(!!visible); },
  };
}
