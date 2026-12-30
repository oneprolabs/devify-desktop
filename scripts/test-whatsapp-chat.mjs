import { formatChatDate } from '../src/features/chat/chatPresentation.ts';
import * as nativeErrors from '../src/shared/i18n/errorText.ts';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import { mock } from 'node:test';
import ts from 'typescript';

// Render the actual workbench while account discovery is delayed. The message pane must
// wait for the resolved account; mounting it early causes a competing WeChat scan.
let current;
const react = {
  useState(initial) {
    const instance = current, index = instance.index++;
    if (!(index in instance.hooks)) instance.hooks[index] = typeof initial === 'function' ? initial() : initial;
    return [instance.hooks[index], value => { instance.hooks[index] = typeof value === 'function' ? value(instance.hooks[index]) : value; }];
  },
  useRef(initial) {
    const instance = current, index = instance.index++;
    return instance.hooks[index] ??= { current: initial };
  },
  useMemo(fn, deps) {
    const instance = current, index = instance.index++, old = instance.hooks[index];
    if (!old || !deps || deps.some((value, i) => !Object.is(value, old.deps?.[i]))) instance.hooks[index] = { deps, value: fn() };
    return instance.hooks[index].value;
  },
  useCallback(fn, deps) { return react.useMemo(() => fn, deps); },
  useEffect(fn, deps) {
    const instance = current, index = instance.index++, old = instance.hooks[index];
    if (!old || !deps || deps.some((value, i) => !Object.is(value, old.deps?.[i]))) {
      instance.effects.push(() => { old?.cleanup?.(); instance.hooks[index] = { deps, cleanup: fn() }; });
    }
  },
};
react.useLayoutEffect = react.useEffect;
const jsx = { jsx: (type, props, key) => ({ type, props, key }), jsxs: (type, props, key) => ({ type, props, key }), Fragment: Symbol('Fragment') };
const timers = [];
const intervals = new Map();
let intervalId = 0;
let chatPoll;
let syncRevision = 'fixture';
let syncError = '';
let pendingWechatSync;
let pendingWechatSessionRead;
let failNextWechatSessionRead = false;
const syncReads = [];
let uploadStateCalls = 0;
let resolveUploadState;
globalThis.window = { setTimeout: fn => (timers.push(fn), timers.length), clearTimeout() {}, setInterval(fn, delay) { intervals.set(++intervalId, { fn, delay }); if (delay === 30_000) chatPoll = fn; return intervalId; }, clearInterval(id) { intervals.delete(id); }, addEventListener() {}, removeEventListener() {} };
globalThis.document = { hidden: true };
let resolveAccounts;
const accounts = new Promise(resolve => { resolveAccounts = resolve; });
const account = '123456789@s.whatsapp.net';
const wechat = 'wx_test';
const otherWeChat = 'wx_other';
const session = { username: 'shared', display: 'WhatsApp 测试会话', is_group: false, last_time: 1 };
const wechatSession = { username: 'shared', display: '微信测试会话', is_group: false, last_time: 2 };
let hideWhatsAppFromFirstPage = false;
let runtime = { context: 'owner-fixture', revision: 1, sources: [{account_id:account,platform:'whatsapp',setup_complete:true},{account_id:wechat,platform:'wechat',setup_complete:true}] };
let emptyWhatsApp = false;
let removedWhatsApp = false;
const badgeReads = [];
let pagedSessions = false, failNextWeChatPage = false, resolvePagedBadges = false;
let longSessionPages = false;
let largePendingFixture = false, pendingOverride, fixtureSpace = 'space-fixture', settingsRevision = 1;
let expireNextContinuation = false, expireReplacement = false;
const pageReads = [];
const sessionReads = [];
const sessionRequests = [];
const pendingReads = [];
const unwantedCalls = [];
const pagedTotal = id => id === wechat ? (largePendingFixture ? 5000 : longSessionPages ? 1100 : 1000) : 52;
const pagedUsernames = id => Array.from({ length: pagedTotal(id) }, (_, index) =>
  longSessionPages && id !== account ? String(index) : `${id}-${index}`);
const pendingReport = (args, sessions, { selected = pagedSessions ? pagedTotal(args.accountId) : 1, unchecked = 0, revision = '1' } = {}) => {
  const search = args.search?.toLowerCase() ?? '';
  const matches = sessions.filter(row => `${row.display} ${row.username}`.toLowerCase().includes(search));
  const offset = args.offset ?? 0;
  const end = offset + args.limit;
  return {
    selected_count: selected, pending_count: sessions.length, unchecked_count: unchecked,
    complete: unchecked === 0, revision, next_offset: args.limit && end < matches.length ? end : null,
    list: matches.slice(offset, end).map(session => ({ session, badge: {
      username: session.username, state: args.accountId === account ? 'local' : 'pending', new_messages: args.accountId === account || largePendingFixture ? 0 : 3,
    } })),
  };
};
const invoke = async (command, args) => {
  if (/^(devify_(sync_now|upload|auth|login)|chat_account_activate|plugin:(shell|opener))/.test(command)) unwantedCalls.push(command);
  if (command === 'chat_accounts') return accounts;
  if (command === 'wechat_sync') {
    syncReads.push(args.accountId);
    if (pendingWechatSync) await pendingWechatSync;
    if (syncError) throw syncError;
    return {
      revision: syncRevision, backup_read_error: null,
      outcomes: ['session/session.db', 'message/message_0.db'].map(rel => ({
        account: args.accountId, rel, status: 'cached', pages: 1, error: null,
      })),
    };
  }
  if (command === 'chat_display_settings') {
    return {
      active_account_id: account,
      connectors: { whatsapp_enabled: true },
      devify: { active_space_id: fixtureSpace },
      user_settings_revision: settingsRevision,
      chat: {
        allowed_usernames: {
          [account]: removedWhatsApp ? [] : pagedSessions ? pagedUsernames(account) : [session.username],
          [wechat]: pagedSessions ? pagedUsernames(wechat) : [wechatSession.username],
          ...(longSessionPages ? { [otherWeChat]: pagedUsernames(otherWeChat) } : {}),
        },
      },
    };
  }
  if (command === 'chat_sessions') {
    sessionReads.push(args.accountId);
    sessionRequests.push(args);
    if (args.accountId === wechat) {
      if ((args.offset && expireNextContinuation) || (!args.offset && expireReplacement)) {
        if (args.offset) expireNextContinuation = false;
        else expireReplacement = false;
        throw 'SESSION_PAGE_EXPIRED: 会话列表已更新，请刷新后继续。';
      }
      if (failNextWechatSessionRead) {
        failNextWechatSessionRead = false;
        throw Error('failed WeChat session list read');
      }
      if (pendingWechatSessionRead) {
        const pending = pendingWechatSessionRead;
        pendingWechatSessionRead = undefined;
        await pending;
      }
    }
    if(removedWhatsApp&&args.accountId===account)return [];
    if (args.search) {
      const rows = pagedSessions
        ? Array.from({length:pagedTotal(args.accountId)},(_,index)=>({
            username:longSessionPages && args.accountId!==account?String(index):`${args.accountId}-${index}`,
            display:`${args.accountId} chat ${index}`,last_time:1000-index,is_group:false,
          }))
        : args.accountId===wechat ? [wechatSession] : [session];
      const keyword = args.search.toLowerCase();
      return rows.filter(row=>row.display.toLowerCase().includes(keyword)||row.username.toLowerCase().includes(keyword))
        .slice(args.offset??0,(args.offset??0)+args.limit);
    }
    if (pagedSessions) {
      const offset=args.offset??0;
      if(offset)pageReads.push([args.accountId,offset]);
      if(offset&&args.accountId===wechat&&failNextWeChatPage){failNextWeChatPage=false;throw Error('temporary local read failure');}
      if (longSessionPages && args.accountId !== account) {
        const start = offset;
        const other = args.accountId === otherWeChat;
        const count = Math.min(args.limit, pagedTotal(args.accountId) - start);
        return Array.from({ length: count }, (_, i) => {
          const index = start + i;
          if (!other && index === 50) return { username: '0', display: 'Stale duplicate', last_time: 5000, is_group: false };
          if (!other && index === 250) return { username: '1', display: 'Updated conversation', last_time: 10001, is_group: false };
          if (!other && index === 300) return { username: '1', display: 'Unconfirmed index result', last_time: 10003, is_group: false };
          return { username: String(index), display: `${args.accountId} chat ${index}`, last_time: (other ? 9975 : 10000) - index, is_group: false };
        });
      }
      const total = pagedTotal(args.accountId);
      return Array.from({ length: Math.min(args.limit, total - offset) }, (_, i) => {
        const index = offset + i;
        const row = { username: `${args.accountId}-${index}`, display: `${args.accountId} chat ${index}`, last_time: 1000 - index, is_group: false };
        if (args.accountId === account && (index === 0 || index === 50)) {
          return { ...row, community: { id: 'fixture-community', name: 'Fixture Community', is_parent: index === 50 } };
        }
        if (args.accountId === wechat && syncRevision === 'new-message' && index === 0) {
          return { ...row, preview: '自动刷新后的新消息' };
        }
        return row;
      });
    }
    return args.accountId === wechat ? [wechatSession] : hideWhatsAppFromFirstPage || emptyWhatsApp ? [] : [session];
  }
  if (command === 'chat_pending_sessions') {
    pendingReads.push({ ...args, owner: runtime.context, space: fixtureSpace });
    assert.ok(Number.isInteger(args.limit) && args.limit >= 0 && args.limit <= 100, 'pending overview only reads bounded pages');
    if (pendingOverride) return pendingOverride(args);
    if (args.accountId === account) return pendingReport(args, removedWhatsApp || emptyWhatsApp ? [] : [session]);
    if (args.accountId !== wechat) return pendingReport(args, []);
    const tail = longSessionPages ? '249' : '999';
    return pendingReport(args, pagedSessions
      ? [{ username: longSessionPages ? tail : `${wechat}-${tail}`, display: `${wechat} chat ${tail}`, last_time: 1 }]
      : [wechatSession]);
  }
  if (command === 'wechat_upload_state') {
    badgeReads.push(args); uploadStateCalls++;
    if (resolvePagedBadges) {
      assert.ok(args.usernames.length <= 200, 'native upload-state reads are capped at 200 per request');
      const pending = longSessionPages ? '249' : `${wechat}-999`;
      return args.usernames.filter(username => username === pending).map(username => ({ username, state: 'pending', new_messages: 1 }));
    }
    return new Promise(resolve => { resolveUploadState = resolve; });
  }
  if (['wechat_avatars', 'summary_history_list'].includes(command)) return [];
  return null;
};
mock.module('@tauri-apps/api/core', { namedExports: { invoke } });
const wechatRefresh = await import('../src/features/connectors/wechat/refresh.ts');
const MessagePane = () => null;
const PlatformBar = () => null;
const RefreshNotice = () => null;
const component = () => null;
const mockedRequire = id => {
  if (id.endsWith('/useListWindow')) return { useDebouncedValue: value => value, useListWindow: (_, count) => ({ start: 0, end: count, before: 0, after: 0, measure() {} }) };
  if (id === 'react') return react;
  if (id === 'react/jsx-runtime') return jsx;
  if (id === '@tauri-apps/api/core') return { isTauri: () => true };
  if (id === '@tauri-apps/api/event') return { listen: async () => () => {} };
  if (id === '../../shared/api/desktopInvoke') return { desktopInvoke: invoke, requestFeedback() {} };
  if (id === './ChatPlatformBar') return { ChatPlatformBar: PlatformBar };
  if (id === './ChatRefreshNotice') return { ChatRefreshNotice: RefreshNotice };
  if (id === './usePendingSessions') return load('../src/features/chat/usePendingSessions.ts');
  if (id === './useSessionSearch') return load('../src/features/chat/useSessionSearch.ts');
  if (id === '../connectors/wechat/refresh') return wechatRefresh;
  if (id === '../tasks/taskRuntime') return { useTaskRuntime: () => runtime };
  if (id === './local-reader/WeChatLocal') return { default: MessagePane };
  if (id === '../../entitlements') return {
    useInternalAccount: () => ({ internal: false }),
    useCapability: () => ({ allowed: false, loading: false, view: null }),
  };
  if (id === '../connectors/connectorDetect') return { currentAccount: (items, remembered) => items.find(item => item.id === remembered) ?? items[0] };
  if (id === '../backup/syncFeedback') return { syncFeedback: () => 'completed' };
  if (id === './chatPresentation') return { formatChatDate, eventViewState: () => 'empty', syncErrorMessage: String };
  if (id === '../../shared/i18n/locale' || id === '../../../shared/i18n/locale') { const format = (value, ...args) => value.replace(/\{(\d+)\}/g, (_, n) => String(args[Number(n)] ?? '')); return { t: value => value, cf: value => value, tf: format, ctf: format, dateLocale: () => 'zh-CN', sortLocale: () => 'zh-Hans-CN' }; }
  if (id.endsWith('/i18n/errorText')) return nativeErrors;
  if (id === '../../toast') return { exportNotSupported() {} };
  if (id.endsWith('.svg')) return id;
  return new Proxy({}, { get: () => component });
};
function load(path) {
  const source = fs.readFileSync(new URL(path, import.meta.url), 'utf8');
  const code = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS, jsx: ts.JsxEmit.ReactJSX, target: ts.ScriptTarget.ES2020 } }).outputText;
  const module = { exports: {} };
  new Function('require', 'module', 'exports', code)(mockedRequire, module, module.exports);
  return module.exports;
}
const { ChatWorkbench } = load('../src/features/chat/ChatWorkbench.tsx');
const { avatarColor, messageAvatar } = load('../src/features/chat/local-reader/presentation.tsx');
const partner = { username: 'peer@s.whatsapp.net', display: '赵联系人', is_group: false };
const outgoing = { source_shard: 'whatsapp', is_self: true, sender: null, sender_name: '赵联系人', text: '第一条' };
const selfAvatar = { username: account, label: '林', color: avatarColor(account) };
assert.deepEqual(messageAvatar(outgoing, partner, account, ' 林同学 '), selfAvatar);
assert.deepEqual(messageAvatar({ ...outgoing, sender: partner.username, text: '第二条' }, partner, account, '林同学'), selfAvatar);
for (const display of [undefined, '   ', account.split('@')[0]]) {
  assert.deepEqual(messageAvatar(outgoing, partner, account, display), { ...selfAvatar, label: '我' });
}
const incoming = { ...outgoing, is_self: false };
const peerAvatar = { username: partner.username, label: '赵', color: avatarColor(partner.username) };
assert.deepEqual(messageAvatar(incoming, partner, account, '林同学'), peerAvatar);
assert.deepEqual(messageAvatar({ ...incoming, sender: 'peer@lid', sender_name: null, text: '另一条' }, partner, account), peerAvatar);
const groupMessage = { ...incoming, sender: 'member@lid', sender_name: '陈成员' };
assert.deepEqual(messageAvatar(groupMessage, { ...partner, is_group: true }, account), {
  username: groupMessage.sender, label: '陈', color: avatarColor(groupMessage.sender),
});
assert.deepEqual(messageAvatar({ ...outgoing, sender: 'group@g.us' }, { ...partner, is_group: true }, account, '林同学'), selfAvatar);
assert.deepEqual(messageAvatar({ ...incoming, sender: null, sender_name: ' 陈成员 ' }, { ...partner, is_group: true }, account), {
  username: null, label: '陈', color: avatarColor('whatsapp:unknown-member'),
});
assert.deepEqual(messageAvatar({ ...incoming, sender: 'group@g.us', sender_name: null }, { ...partner, is_group: true }, account), {
  username: null, label: '未', color: avatarColor('whatsapp:unknown-member'),
});
const wechatMessage = { ...outgoing, source_shard: 'message_0', sender: wechat, sender_name: '周同学' };
assert.deepEqual(messageAvatar(wechatMessage, wechatSession, account), {
  username: wechat, label: '周', color: avatarColor(wechat),
});
console.log('WhatsApp direct message avatars follow stable account and contact identities');
const instance = { hooks: [] };
const props = { onOpenData() {}, onOpenWhitelist() {}, onNewUpload() {}, onOpenTasks() {}, onSchedule() {}, onOpenAccount() {} };
function render() {
  current = instance; instance.index = 0; instance.effects = [];
  const tree = ChatWorkbench(props);
  for (const effect of instance.effects) effect();
  current = undefined;
  return tree;
}
function nodes(value) {
  if (Array.isArray(value)) return value.flatMap(nodes);
  if (!value || typeof value !== 'object') return [];
  return [value, ...nodes(value.props?.children)];
}
render();
if (timers.length) timers.shift()();
assert.equal(nodes(render()).filter(node => node.type === MessagePane).length, 0, 'message pane must wait until account discovery completes');
resolveAccounts([{ id: account, source: 'whatsapp', display: '林同学' }, { id: wechat, source: 'wechat' }, { id: otherWeChat, source: 'wechat' }]);
for (let i = 0; i < 20; i++) await Promise.resolve();
let initialTree = render();
initialTree = render();
const firstPane = nodes(initialTree).find(node => node.type === MessagePane);
assert.equal(firstPane?.props.accountId, wechat, 'initial entry opens the most recent chat across sources');
assert.equal(firstPane.props.focusedSession.username, wechatSession.username);
const textOf = value => typeof value === 'string' || typeof value === 'number' ? String(value) : Array.isArray(value) ? value.map(textOf).join('') : value && typeof value === 'object' ? textOf(value.props?.children) : '';
const flush = async () => { for (let i=0;i<20;i++) await Promise.resolve(); };
let tree = initialTree;
const bar = () => nodes(tree).find(node => node.type === PlatformBar);
const buttons = () => nodes(tree).filter(node => node.type === 'button');
const rows = () => buttons().filter(node => node.props.className?.startsWith('chat-workbench-session') && !node.props.className?.includes('label'));
const scrollList = () => nodes(tree).find(node => node.props?.className === 'chat-workbench-sessions');
const selectPlatform = source => { bar().props.onSelect(source); tree=render(); tree=render(); };
assert.ok(pendingReads.some(read => read.accountId === wechat && read.limit === 0),
  'the workbench requests a native summary before any pending list interaction');
// Selection count covers images too; summary input remains text-only.
const textSelection=[1,2].map(local_id=>({username:'shared',display:'测试会话',sender:'测试联系人',time:local_id,text:'测试文字',local_id}));
firstPane.props.onSummarySelection(textSelection);
firstPane.props.onChatState({accountId:wechat,username:wechatSession.username,messages:4,selected:4,agentReady:false,agentName:'',agentModel:''});
tree=render();
assert.equal(typeof nodes(tree).find(node=>node.type===MessagePane).props.onSummarizeSelection,'function','the reader footer can open summary options');
let summaryPane=nodes(tree).find(node=>Array.isArray(node.props?.selection));
assert.equal(summaryPane.props.selectionTotal,4);
assert.equal(summaryPane.props.selection.length,2,'media stays out of the text-only request');
firstPane.props.onSummarySelection([]);tree=render();
summaryPane=nodes(tree).find(node=>Array.isArray(node.props?.selection));
assert.equal(summaryPane.props.selectionTotal,4);
nodes(tree).find(node=>node.type===MessagePane).props.onSummarizeSelection();tree=render();
summaryPane=nodes(tree).find(node=>Array.isArray(node.props?.selection));
assert.equal(summaryPane.props.visible,true,'the footer action opens the summary tab');
assert.equal(summaryPane.props.pickRequest,1,'the footer requests selected-message mode even for an all-media selection');
assert.equal(summaryPane.props.selectionTotal,4,'opening summary options preserves the complete selection count');
buttons().find(node=>node.props.role==='tab'&&textOf(node).startsWith('原始记录')).props.onClick();tree=render();
firstPane.props.onChatState({accountId:wechat,username:wechatSession.username,messages:4,selected:0,agentReady:false,agentName:'',agentModel:''});
tree=render();
assert.ok(!buttons().some(node=>textOf(node).startsWith('总结所选')),'clearing selection hides the action');
assert.equal(bar().props.selected,'wechat');
assert.equal(bar().props.platforms.length,2);
assert.ok(rows().every(node=>textOf(node).includes('微信测试会话')),'one platform is displayed at a time');
assert.equal(badgeReads[0].accountId,wechat,'badges follow the displayed account, not settings.active_account_id');
for(const { fn } of intervals.values()){fn();fn();}
assert.equal(uploadStateCalls,1,'slow badge scans cannot overlap');
scrollList().props.ref.current={scrollTop:120,getBoundingClientRect:()=>({top:0}),querySelectorAll:()=>[]};
selectPlatform('whatsapp');
assert.ok(rows().every(node=>textOf(node).includes('WhatsApp 测试会话')));
let pane=nodes(tree).find(node=>node.type===MessagePane);
assert.equal(pane.props.accountId,account);
assert.equal(pane.props.accountDisplay, '林同学', 'the reader receives the selected account name, not the contact name');
assert.equal(pane.key,account,'changing platforms replaces the owning message pane');
assert.equal(pane.props.focusedSession.username,session.username);
assert.ok(!textOf(tree).includes('已加载 4 条消息'), 'message counts are scoped to the selected account even if the chat ID matches');
assert.equal(uploadStateCalls,1,'switching waits for the previous bounded badge scan');
resolveUploadState([{username:session.username,state:'pending',new_messages:99}]);
await flush();tree=render();await flush();tree=render();
assert.equal(badgeReads.at(-1).accountId,account,'the new platform refreshes as soon as the stale scan finishes');
assert.ok(!textOf(tree).includes('99 条'),'late WeChat badges cannot appear in WhatsApp');
resolveUploadState([{username:session.username,state:'local',new_messages:0}]);
await flush();tree=render();
const pendingFilter=()=>buttons().find(node=>textOf(node).startsWith('待传'));
const renderSettled = async () => { await flush(); tree = render(); await flush(); tree = render(); };
assert.equal(textOf(pendingFilter()),'待传 1','an initial backup belongs to the pending filter');
pendingFilter().props.onClick();tree=render();
await renderSettled();
assert.equal(rows().length,1);assert.ok(textOf(tree).includes('待首次备份'));
assert.ok(!buttons().some(node=>textOf(node).includes('只在本机')));
selectPlatform('wechat');
assert.equal(scrollList().props.ref.current.scrollTop,120,'each platform restores its own scroll position');
assert.equal(nodes(tree).find(node=>node.type===MessagePane).props.accountId,wechat,'identical IDs retain their owning account');
assert.equal(nodes(tree).find(node => node.type === MessagePane).props.accountDisplay, undefined, 'switching accounts drops the WhatsApp display name');
resolveUploadState([{username:wechatSession.username,state:'pending',new_messages:3}]);await flush();tree=render();
assert.equal(textOf(pendingFilter()),'待传 1','new messages also belong to pending');
selectPlatform('whatsapp');
assert.equal(pendingFilter().props.className,'active','platform filters are remembered separately');
const searchInput = (className) => nodes(tree).find(node => node.type === 'input' && node.props.className === className);
searchInput('chat-workbench-head-search').props.onChange({ target: { value: 'message only' } });
tree = render();
assert.equal(searchInput('chat-workbench-search').props.value, '', 'conversation search must not change the sidebar query');
assert.equal(nodes(tree).find(node => node.type === MessagePane).props.searchKeyword, 'message only');
searchInput('chat-workbench-search').props.onChange({ target: { value: 'sidebar only' } });
tree = render();
assert.equal(searchInput('chat-workbench-head-search').props.value, 'message only');
const selectChatTab = label => {
  buttons().find(node => node.props.role === 'tab' && textOf(node).startsWith(label)).props.onClick();
  tree = render();
};
selectChatTab('待办');
assert.equal(searchInput('chat-workbench-head-search').props.value, '');
searchInput('chat-workbench-head-search').props.onChange({ target: { value: 'to-do only' } });
tree = render();
selectChatTab('原始记录');
assert.equal(searchInput('chat-workbench-head-search').props.value, 'message only');
selectChatTab('待办');
assert.equal(searchInput('chat-workbench-head-search').props.value, 'to-do only');
assert.equal(searchInput('chat-workbench-search').props.value, 'sidebar only');
selectChatTab('原始记录');
searchInput('chat-workbench-search').props.onChange({ target: { value: '' } });
tree = render();
// Returning from another section preserves a reader absent from the refreshed first page.
hideWhatsAppFromFirstPage=true;props.visible=false;tree=render();props.visible=true;tree=render();await flush();tree=render();
assert.equal(nodes(tree).find(node=>node.type===MessagePane).props.accountId,account);
hideWhatsAppFromFirstPage=false;
// Once a slow scan finishes after hiding, no new scan starts until the pane is visible.
props.visible=false;tree=render();assert.equal(intervals.size,0);
const hiddenReads=uploadStateCalls;resolveUploadState([]);await flush();tree=render();
assert.equal(uploadStateCalls,hiddenReads);
props.visible=true;tree=render();await flush();tree=render();
resolveUploadState([]);await flush();tree=render();
// A connected platform with no imported sessions stays reachable and cannot show another platform's reader.
emptyWhatsApp=true;
nodes(tree).find(node=>node.props?.['aria-label']==='刷新会话').props.onClick();await flush();tree=render();
selectPlatform('wechat');selectPlatform('whatsapp');
// Its remembered chat intentionally remains readable on a first-page omission.
assert.equal(nodes(tree).find(node=>node.type===MessagePane).props.accountId,account);
assert.equal(rows().length,0);
emptyWhatsApp=false;pagedSessions=true;
selectPlatform('wechat');
nodes(tree).find(node=>node.props?.['aria-label']==='刷新会话').props.onClick();await flush();tree=render();
const scrollAt=(source,near=true)=>({currentTarget:{getBoundingClientRect:()=>({top:0,bottom:500}),querySelectorAll:()=>nodes(tree).filter(node=>node.props?.['data-more-source']).map(node=>({dataset:{moreSource:node.props['data-more-source']},getBoundingClientRect:()=>({top:near&&node.props['data-more-source']===source?450:2000,bottom:near&&node.props['data-more-source']===source?460:2010})}))}});
scrollList().props.onScroll(scrollAt('wechat',false));assert.equal(pageReads.length,0);
failNextWeChatPage=true;
scrollList().props.onScroll(scrollAt('wechat'));scrollList().props.onScroll(scrollAt('wechat'));
await flush();tree=render();
assert.deepEqual(pageReads,[[wechat,50]],'only the current platform loads, without duplicate requests');
scrollList().props.onScroll(scrollAt('wechat'));assert.equal(pageReads.length,1,'failed pages require explicit retry');
buttons().find(node=>node.props.children==='重试').props.onClick();await flush();tree=render();
assert.deepEqual(pageReads,[[wechat,50],[wechat,50]],'retry preserves the failed offset');
assert.ok(textOf(tree).includes(`${wechat} chat 51`));
selectPlatform('whatsapp');
buttons().find(node=>textOf(node).startsWith('全部')).props.onClick();tree=render();
assert.ok(!textOf(tree).includes(`${wechat} chat 51`),'WeChat rows cannot leak into WhatsApp');
scrollList().props.onScroll(scrollAt('whatsapp'));await flush();tree=render();
assert.deepEqual(pageReads,[[wechat,50],[wechat,50],[account,50]],'platforms keep separate page offsets');
assert.ok(textOf(tree).includes(`${account} chat 51`));
assert.deepEqual(rows().map(row => JSON.parse(row.props['data-session-key'])[1]),
  Array.from({ length: 52 }, (_, index) => `${account}-${index}`), 'community rows stay in chronological order across pages');
assert.ok(textOf(tree).includes('Fixture Community'), 'community identity remains visible');
assert.ok(textOf(tree).includes('已到列表末尾。'),'a short final page confirms the end');
scrollList().props.onScroll(scrollAt('whatsapp'));assert.equal(pageReads.length,3);
selectPlatform('wechat');
assert.ok(textOf(tree).includes(`${wechat} chat 51`),'switching does not discard the other platform page');
syncRevision = 'new-message';
document.hidden = false;
chatPoll();
await flush(); tree = render();
document.hidden = true;
assert.equal(rows().length, 100, 'automatic refresh preserves both loaded pages');
assert.ok(textOf(rows()[0]).includes('自动刷新后的新消息'), 'automatic refresh updates the latest preview');
selectPlatform('whatsapp');
assert.equal(rows().length, 52, 'automatic WeChat refresh preserves WhatsApp pages');
selectPlatform('wechat');
assert.ok(!textOf(tree).includes('已到列表末尾。'),'the end marker follows the platform');
const moreButton = () => buttons().find(node => textOf(node) === '加载更多会话');
assert.ok(moreButton(), 'the unfiltered list offers a manual paging fallback');
const readsBeforeSearch = pageReads.length;
searchInput('chat-workbench-search').props.onChange({ target: { value: `${wechat} chat 999` } });tree=render();
await renderSettled();
assert.equal(rows().length,1,'complete-catalog search finds an unloaded tail without paging the All list');
assert.ok(textOf(rows()[0]).includes(`${wechat} chat 999`));
assert.ok(sessionRequests.some(read=>read.accountId===wechat&&read.search===`${wechat} chat 999`&&read.offset===0));
assert.equal(pageReads.length, readsBeforeSearch, "search must not fetch unfiltered pages");
searchInput('chat-workbench-search').props.onChange({ target: { value: '' } });tree=render();
// The ordinary roster continuation is unchanged by remote search.
moreButton().props.onClick();await flush();tree=render();
assert.deepEqual(pageReads.at(-1),[wechat,100]);
resolvePagedBadges = true;
resolveUploadState([]);await flush();tree=render();await flush();tree=render();
for (let offset = 150; offset <= 1000; offset += 50) {
  if (offset === 200) failNextWeChatPage = true;
  scrollList().props.onScroll(scrollAt('wechat'));await flush();tree=render();
  assert.deepEqual(pageReads.at(-1),[wechat,offset]);
  if (offset === 200) {
    assert.equal(rows().length, 200, 'a failed page leaves the loaded conversations visible');
    buttons().find(node => node.props.children === '重试').props.onClick();
    await flush();
    tree=render();
    assert.deepEqual(pageReads.slice(-2), [[wechat, 200], [wechat, 200]]);
  }
  assert.equal(rows().length,Math.min(offset + 50, 1000),'later pages append rather than evict previous pages');
}
assert.deepEqual(rows().map(row => row.props['data-session-key']), Array.from({length:1000}, (_, i) => JSON.stringify([wechat, `${wechat}-${i}`])));
assert.ok(textOf(tree).includes('已到列表末尾。'),'an exact multiple ends only after the next page returns empty');
assert.equal(moreButton(),undefined);
const readsAtEnd = pageReads.length;
scrollList().props.onScroll(scrollAt('wechat'));assert.equal(pageReads.length,readsAtEnd,'end of list does not request more pages');
await flush();tree=render();
assert.ok(badgeReads.every(read => read.usernames.length <= 200),'badge requests must respect the native limit');
pendingFilter().props.onClick();tree=render();
await renderSettled();
assert.equal(rows().length,1);
assert.ok(textOf(rows()[0]).includes(`${wechat} chat 999`),'pending results are returned by the native overview');
selectPlatform('whatsapp');removedWhatsApp=true;
nodes(tree).find(node=>node.props?.['aria-label']==='刷新会话').props.onClick();await flush();tree=render();
assert.equal(nodes(tree).filter(node=>node.type===MessagePane).length,0,'removing a platform selection cannot retain a stale private reader');
assert.equal(rows().length,0);assert.ok(textOf(tree).includes('该平台暂无已导入的会话。'));
assert.equal(bar().props.platforms.length,2,'an empty connected platform remains reachable');
// A draft account never enters chat navigation or starts another local read.
removedWhatsApp=false;
const readsBeforeDraft=sessionReads.length;
runtime={...runtime,sources:[{account_id:account,platform:'whatsapp',setup_complete:false},{account_id:wechat,platform:'wechat',setup_complete:true}]};
tree=render();await flush();tree=render();tree=render();
assert.equal(bar().props.platforms.length,1);
assert.equal(bar().props.platforms[0].id,'wechat');
assert.ok(!sessionReads.slice(readsBeforeDraft).includes(account),'unfinished WhatsApp accounts must not load conversations');
assert.ok(!nodes(tree).some(node=>node.type===MessagePane&&node.props.accountId===account),'a cached reader is removed when setup becomes incomplete');
runtime={...runtime,sources:[{account_id:account,platform:'whatsapp',setup_complete:true},{account_id:wechat,platform:'wechat',setup_complete:true}]};
tree=render();await flush();tree=render();tree=render();
assert.equal(bar().props.platforms.length,2,'finishing setup makes the platform available without restarting');

longSessionPages = true;
runtime = { ...runtime, sources: [...runtime.sources, { account_id: otherWeChat, platform: 'wechat', setup_complete: true }] };
render(); await flush(); tree = render();
selectPlatform('wechat');
buttons().find(node => textOf(node).startsWith('全部')).props.onClick(); tree = render();
await flush(); tree = render();
const loadWeChatPage = async () => {
  scrollList().props.onScroll(scrollAt('wechat'));
  await flush(); tree = render(); await flush(); tree = render();
};
const rowKeys = () => rows().map(row => row.props['data-session-key']);
const key = (id, username) => JSON.stringify([id, String(username)]);
await loadWeChatPage();
assert.ok(rowKeys().indexOf(key(wechat, 51)) < rowKeys().indexOf(key(otherWeChat, 49)), 'a later page can precede older rows from another account');
assert.equal(rows()[0].props['data-session-key'], key(wechat, 0), 'an older duplicate cannot move the newest row');
assert.ok(!textOf(tree).includes('Stale duplicate'));
assert.ok(rowKeys().includes(key(otherWeChat, 0)), 'the same username in another account is a separate row');

for (let offset = 100; offset < 250; offset += 50) await loadWeChatPage();
assert.equal(rowKeys().length, 249 + 52, 'loading beyond 200 keeps the first page and deduplicates the overlap');
assert.equal(rowKeys()[0], key(wechat, 0));
assert.equal(rowKeys().at(-1), key(wechat, 249));
assert.equal(new Set(rowKeys()).size, rowKeys().length);
assert.ok(badgeReads.some(read => read.accountId === wechat && read.usernames.includes('249') && read.usernames.length <= 100), 'newly loaded rows get badges without reproving the entire list');
pendingFilter().props.onClick(); tree = render();
await renderSettled();
assert.deepEqual(rowKeys(), [key(wechat, 249)], 'a second account without pending rows does not hide the first account’s results');
buttons().find(node => textOf(node).startsWith('全部')).props.onClick(); tree = render();

await loadWeChatPage();
assert.equal(rowKeys()[0], key(wechat, 1), 'a newer duplicate updates and reorders the existing row');
assert.ok(textOf(rows()[0]).includes('Updated conversation'));
rows()[0].props.onClick();
tree = render();
nodes(tree).find(node => node.type === MessagePane).props.onLatestMessage(wechat, '1', { text: 'Preview from readable messages', time: 10002 });
tree = render();
for (let offset = 300; offset <= 1100; offset += 50) await loadWeChatPage();
assert.equal(rowKeys()[0], key(wechat, 1), 'the newest conversation stays at the top after scrolling through later pages');
assert.ok(textOf(rows()[0]).includes('Preview from readable messages'), 'a later index page cannot replace the message-backed preview');
assert.ok(!textOf(tree).includes('Unconfirmed index result'));
assert.deepEqual(pageReads.at(-1), [wechat, 1100]);
assert.equal(rowKeys().at(-1), key(wechat, 1099), 'the conversations past 1000 remain reachable');
assert.ok(textOf(tree).includes('已到列表末尾。'));
assert.equal(moreButton(), undefined);
const lastPageReadCount = pageReads.length;
await loadWeChatPage();
assert.equal(pageReads.length, lastPageReadCount, 'do not request another page after the end');
selectPlatform('whatsapp');
assert.ok(moreButton(), 'the end of WeChat paging does not stop WhatsApp pagination');

selectPlatform('wechat');
const loadedKeys = rowKeys().sort();
const beforeRefresh = pageReads.length;
syncRevision = 'large-window-update';
document.hidden = false;
chatPoll();
await flush(); tree = render(); await flush(); tree = render();
document.hidden = true;
assert.deepEqual(rowKeys().sort(), loadedKeys, 'a background refresh keeps the loaded session window');
assert.equal(rowKeys()[0], key(wechat, 1));
assert.ok(textOf(rows()[0]).includes('Preview from readable messages'), 'background refresh keeps the open chat preview until the message reader commits');
const backgroundOffsets = pageReads.slice(beforeRefresh).map(([, offset]) => offset);

failNextWechatSessionRead = true;
syncRevision = 'failed-window-update';
document.hidden = false;
chatPoll();
await flush(); tree = render(); await flush(); tree = render();
document.hidden = true;
assert.deepEqual(rowKeys().sort(), loadedKeys, 'an incomplete background refresh keeps the prior window');
const refreshAlert = nodes(tree).find(node => node.props?.role === 'alert' && textOf(node).includes('failed WeChat session list read'));
const retryRefresh = nodes(refreshAlert).find(node => node.type === 'button' && textOf(node) === '重试');
assert.ok(retryRefresh, 'a failed refresh can be retried');
retryRefresh.props.onClick();
await flush(); tree = render(); await flush(); tree = render();
assert.deepEqual(rowKeys().sort(), loadedKeys, 'retry refreshes the already-loaded window without returning to page one');
assert.ok(!textOf(tree).includes('failed WeChat session list read'), 'successful retry dismisses the error');
assert.deepEqual(backgroundOffsets, [], 'large online refresh reads the head only and retains the frozen older pages');

const quickPoll = () => [...intervals.values()].find(({ delay }) => delay < 5000)?.fn;
const openMessagePane = () => nodes(tree).find(node => node.type === MessagePane);
const notice = () => nodes(tree).find(node => node.type === RefreshNotice);
const tickChat = async tick => { tick(); await flush(); tree = render(); await flush(); tree = render(); };
const beforeBusy = openMessagePane().props.messageRevision;
const readsBeforeBusy = sessionReads.length;
document.hidden = false;
syncError = 'WECHAT_SYNC_BUSY: 该账号正在同步，请稍后重试。';
await tickChat(chatPoll);
assert.equal(notice(), undefined, 'sync contention must not show a warning');
assert.ok(textOf(tree).includes('正在刷新…'), 'the chat indicates that the refresh is still pending');
assert.deepEqual(rowKeys().sort(), loadedKeys);
assert.equal(openMessagePane().props.messageRevision, beforeBusy, 'waiting must not reload the message window');

syncError = 'WECHAT_RECOVERY_BUSY: 微信数据库恢复检查正在进行，请稍后重试。';
await tickChat(quickPoll());
assert.equal(notice(), undefined, 'recovery contention must not show a warning either');
assert.equal(sessionReads.length, readsBeforeBusy, 'no conversation pages are read until sync succeeds');
syncError = '';
syncRevision = 'snapshot-after-contention';
await tickChat(quickPoll());
assert.equal(openMessagePane().props.messageRevision, beforeBusy + 1, 'the retry automatically refreshes the open messages');
assert.equal(openMessagePane().props.focusedSession.username, '1');
assert.deepEqual(rowKeys().sort(), loadedKeys, 'the retry retains all loaded pages');
assert.equal(quickPoll(), undefined, 'success restores the regular refresh interval');

syncError = 'WECHAT_SYNC_BUSY: 该账号正在同步，请稍后重试。';
await tickChat(chatPoll);
for (let retry = 0; retry < 3; retry++) await tickChat(quickPoll());
assert.equal(quickPoll(), undefined, 'persistent contention falls back to the regular poll');
assert.equal(notice(), undefined, 'exhausting the quick retries is not a database failure');
assert.ok(textOf(tree).includes('正在刷新…'));
syncError = '真实读取失败';
await tickChat(chatPoll);
assert.equal(notice()?.props.issue.title, '聊天记录未能刷新', 'a real failure still shows the retry notice');

syncError = 'WECHAT_SYNC_BUSY: 该账号正在同步，请稍后重试。';
await tickChat(chatPoll);
const queuedPoll = quickPoll();
selectPlatform('whatsapp');
assert.equal(quickPoll(), undefined, 'switching platforms clears the pending retry timer');
const readsBeforeSwitch = syncReads.length;
await tickChat(queuedPoll);
assert.equal(syncReads.length, readsBeforeSwitch, 'a queued retry cannot refresh a previously selected account');
assert.ok(!textOf(tree).includes('正在刷新…'), 'another platform does not inherit the waiting state');

const refreshButton = () => buttons().find(node => node.props['aria-label'] === '刷新会话');
const manualRefresh = () => tickChat(refreshButton().props.onClick);
const sessionReadFailed = () => nodes(tree).some(node => node.props?.role === 'alert' && textOf(node).includes('微信聊天记录未能刷新'));
selectPlatform('wechat');
syncRevision = 'unchanged-after-list-read-failure';
syncError = '';
await manualRefresh();
const retainedKeys = rowKeys().sort();
failNextWechatSessionRead = true;
await manualRefresh();
assert.ok(sessionReadFailed(), 'a failed manual session read leaves a retryable error');
syncError = 'WECHAT_SYNC_BUSY: 该账号正在同步，请稍后重试。';
await manualRefresh();
syncError = '';
let finishSessionRead;
pendingWechatSessionRead = new Promise(resolve => { finishSessionRead = resolve; });
const beforeManualRetry = sessionReads.length;
await tickChat(quickPoll());
assert.ok(sessionReads.slice(beforeManualRetry).includes(wechat), 'a manual retry rereads sessions even when the revision is unchanged');
assert.ok(sessionReadFailed(), 'the old error stays until the session read finishes');
finishSessionRead();
await flush(); tree = render();
assert.ok(!sessionReadFailed(), 'a successful reread clears the old error');
assert.deepEqual(rowKeys().sort(), retainedKeys, 'the manual retry retains the loaded session window');

syncError = 'WECHAT_RECOVERY_BUSY: 微信数据库恢复检查正在进行，请稍后重试。';
await manualRefresh();
syncError = '';
let finishSync;
pendingWechatSync = new Promise(resolve => { finishSync = resolve; });
const beforeInFlightRetry = syncReads.length;
await tickChat(quickPoll());
assert.equal(syncReads.length, beforeInFlightRetry + 1);
selectPlatform('whatsapp');
assert.equal(refreshButton().props.disabled, false, 'WhatsApp can refresh while the old WeChat IPC is still running');
assert.ok(!textOf(tree).includes('正在刷新…'), 'a running WeChat request is not shown as WhatsApp activity');
const beforeWhatsAppRefresh = openMessagePane().props.messageRevision;
await manualRefresh();
assert.equal(openMessagePane().props.messageRevision, beforeWhatsAppRefresh + 1, 'WhatsApp completes refresh before WeChat settles');
selectPlatform('wechat');
assert.equal(refreshButton().props.disabled, true, 'returning to the same account keeps its in-flight guard');
await manualRefresh();
assert.equal(syncReads.length, beforeInFlightRetry + 1, 'switching away and back cannot admit a duplicate sync');
selectPlatform('whatsapp');
const beforeLateSync = sessionReads.length;
pendingWechatSync = undefined;
finishSync();
await flush(); tree = render();
assert.equal(sessionReads.length, beforeLateSync, 'a stale WeChat sync result cannot start a session read');

selectPlatform('wechat');
pendingWechatSessionRead = new Promise(resolve => { finishSessionRead = resolve; });
await manualRefresh();
assert.equal(refreshButton().props.disabled, true, 'the selected account is still reading its sessions');
selectPlatform('whatsapp');
assert.equal(refreshButton().props.disabled, false, 'an old session list read also cannot block WhatsApp');
const beforeWhatsAppListRead = openMessagePane().props.messageRevision;
await manualRefresh();
assert.equal(openMessagePane().props.messageRevision, beforeWhatsAppListRead + 1);
finishSessionRead();
await flush(); tree = render();
assert.equal(openMessagePane().props.accountId, account, 'the late list read cannot replace the current platform');
assert.equal(openMessagePane().props.messageRevision, beforeWhatsAppListRead + 1);

// Native hide/minimize is independent of page visibility and keeps the reader mounted.
document.hidden = false;
const beforeNativeHide = openMessagePane().props;
props.presented = false;
tree = render();
assert.equal(intervals.size, 0, 'native hide stops display timers even with document.hidden false');
assert.equal(openMessagePane().props.accountId, beforeNativeHide.accountId);
assert.equal(openMessagePane().props.presented, false);
const beforeNativeRestore = sessionReads.length;
props.presented = true;
tree = render();
await flush();
tree = render();
await flush();
tree = render();
assert.equal(sessionReads.length, beforeNativeRestore + 1, 'restore refreshes the selected account exactly once');
assert.equal(openMessagePane().props.accountId, beforeNativeHide.accountId);
assert.equal(openMessagePane().props.focusedSession.username, beforeNativeHide.focusedSession.username);
assert.equal(intervals.size, 2, 'exactly one pending census and one upload badge timer restart');
const beforeRestoredPending = pendingReads.length, beforeRestoredBadges = badgeReads.length;
for (const { fn } of intervals.values()) fn();
await flush(); tree = render(); await flush(); tree = render();
assert.equal(pendingReads.length, beforeRestoredPending + 1, 'restored census runs once');
assert.equal(badgeReads.length, beforeRestoredBadges + 1, 'restored badges run once');
const beforeSwitch = sessionReads.length;
selectPlatform('wechat');
await flush(); tree = render(); await flush(); tree = render();
assert.deepEqual(sessionReads.slice(beforeSwitch), [wechat], 'the other platform refreshes only when first shown');
selectPlatform('whatsapp'); await flush(); tree = render();
selectPlatform('wechat'); await flush(); tree = render();
assert.equal(sessionReads.length, beforeSwitch + 1, 'switching back again does not trigger another read');
console.log('Platform isolation, remembered selection/scroll/filter, stale badges, and session pagination/order/deduplication checks passed');

selectPlatform('wechat');
await loadWeChatPage();
await loadWeChatPage();
rows().find(row => row.props['data-session-key'] === key(wechat, 120)).props.onClick();
tree = render();
const beforeExpiry = sessionRequests.length;
expireNextContinuation = true;
await loadWeChatPage();
const [expiredPage, replacementPage] = sessionRequests.slice(beforeExpiry).filter(read => read.accountId === wechat);
assert.ok(expiredPage.offset > 0 && replacementPage?.offset === 0, 'an expired continuation automatically renews from the start');
assert.notEqual(replacementPage.pageToken, expiredPage.pageToken, 'recovery uses a fresh token');
assert.ok(replacementPage.limit <= 100, 'recovery does not reread the entire loaded roster');
assert.equal(openMessagePane().props.focusedSession.username, '120', 'expiry does not close an open conversation outside the new window');
assert.ok(rowKeys().includes(key(otherWeChat, 51)), 'renewing one roster does not evict another account’s pages');
const keptAfterExpiry = rowKeys();
const beforeRetry = sessionRequests.length;
await loadWeChatPage();
assert.equal(sessionRequests.length, beforeRetry, 'a clamped scroll event after expiry cannot cause unbounded auto paging');
expireNextContinuation = expireReplacement = true;
moreButton().props.onClick();
await renderSettled();
assert.equal(sessionRequests.length, beforeRetry + 2, 'a replacement that also expires leaves an explicit retry');
assert.deepEqual(rowKeys(), keptAfterExpiry);
const retryExpiredPage = buttons().find(node => textOf(node) === '重试');
assert.ok(retryExpiredPage);
retryExpiredPage.props.onClick();
await renderSettled();
assert.equal(sessionRequests[beforeRetry + 2].pageToken, replacementPage.pageToken, 'a failed recovery never commits a replacement token or offset');
assert.equal(sessionRequests[beforeRetry + 2].offset, replacementPage.limit);
assert.equal(openMessagePane().props.focusedSession.username, '120');

longSessionPages = false;
largePendingFixture = true;
const pendingRow = i => ({
  username: `${wechat}-${i - 1}`, display: `Synthetic pending ${i}`, last_time: 6000 - i,
  is_group: false, member_count: null, preview: null, unread: 0,
});
let pendingItems = [];
let pendingUnchecked = 5000;
let pendingRevision = 10;
let interceptPending;
pendingOverride = args => {
  const items = args.accountId === wechat ? pendingItems : args.accountId === account ? [session] : [pendingRow(5000)];
  const result = pendingReport(args, items, { revision: `rev-${pendingRevision}`, unchecked: args.accountId === wechat ? pendingUnchecked : 0 });
  return interceptPending ? interceptPending(args, result) : result;
};
const publishPending = async (items, unchecked = 0) => {
  pendingItems = items;
  pendingUnchecked = unchecked;
  pendingRevision += 1;
  runtime = { ...runtime, revision: runtime.revision + 1 };
  tree = render();
  await renderSettled();
};
const pendingHeader = () => textOf(nodes(tree).find(node => node.props?.className === 'chat-workbench-sidebar-head'));
const beforeLargeFixture = sessionRequests.length;
runtime = { ...runtime, sources: runtime.sources.filter(source => source.account_id !== otherWeChat) };
tree = render();
await renderSettled();
assert.match(pendingHeader(), /5000 个会话/);
assert.match(pendingHeader(), /检查中/, 'zero while unchecked must be visibly provisional');
assert.equal(textOf(pendingFilter()), '待传 0+');
const six = [1, 50, 201, 1001, 3000, 5000].map(pendingRow);
await publishPending(six);
assert.match(pendingHeader(), /5000 个会话 · 6 个待传/);
const beforePendingMode = badgeReads.length;
pendingFilter().props.onClick(); tree = render();
await renderSettled();
assert.deepEqual(rowKeys(), [0, 49, 200, 1000, 2999, 4999].map(i => key(wechat, `${wechat}-${i}`)));
assert.ok(rows().every(row => textOf(row).includes('本机新增待上传') && !textOf(row).includes('0 条')), 'a confirmed pending session may have no exact message count');
assert.equal(badgeReads.length, beforePendingMode, 'pending rows use native badges, not per-window reads');
assert.ok(sessionRequests.slice(beforeLargeFixture).every(read => !read.offset), 'finding all six never pages the All catalog');
rows()[0].props.onClick(); tree = render();
await publishPending(six.slice(2));
assert.equal(textOf(pendingFilter()), '待传 4');
assert.equal(rows().length, 4);
assert.equal(openMessagePane().props.focusedSession.username, `${wechat}-0`, 'a completed backup removes the sidebar entry, not its open conversation');
const searchPending = async value => {
  searchInput('chat-workbench-search').props.onChange({ target: { value } });
  tree = render(); await renderSettled();
};
await searchPending('Synthetic pending 5000');
assert.deepEqual(rowKeys(), [key(wechat, `${wechat}-4999`)]);
assert.ok(pendingReads.some(read => read.search === 'Synthetic pending 5000' && read.accountId === wechat));
assert.equal(textOf(pendingFilter()), '待传 4', 'search filters the page, not the global total');

// Same username on two accounts (not the settings active account) is two rows.
runtime = { ...runtime, sources: [...runtime.sources, { account_id: otherWeChat, platform: 'wechat', setup_complete: true }] };
tree = render(); await renderSettled();
assert.deepEqual(rowKeys(), [key(otherWeChat, `${wechat}-4999`), key(wechat, `${wechat}-4999`)]);
assert.equal(textOf(pendingFilter()), '待传 5');
selectPlatform('whatsapp');
pendingFilter().props.onClick(); tree = render();
await renderSettled();
assert.deepEqual(rowKeys(), [key(account, session.username)], 'WhatsApp has its own native page and badges');
assert.equal(textOf(pendingFilter()), '待传 1');
assert.equal(bar().props.platforms.length, 2, 'source navigation remains available in Pending');
const overviewErrors = () => nodes(tree).filter(node => node.props?.role === 'alert');

selectPlatform('wechat'); await renderSettled();
await searchPending('');
// More than one source account shares the native read budget. Don't fan out census reads.
let releaseFirstAccount;
interceptPending = (args, report) => args.accountId === otherWeChat
  ? new Promise(resolve => { releaseFirstAccount = () => resolve(report); })
  : report;
const beforeSerialRead = pendingReads.length;
await publishPending(six.slice(2));
assert.ok(releaseFirstAccount);
assert.equal(pendingReads.slice(beforeSerialRead).length, 1, 'only one census read is in flight across this platform’s accounts');
interceptPending = undefined;
releaseFirstAccount(); await renderSettled();
assert.ok(pendingReads.slice(beforeSerialRead).some(read => read.accountId === wechat));
const dense = Array.from({ length: 125 }, (_, i) => pendingRow(i + 1));
await publishPending(dense);
const firstPendingPage = rowKeys();
const firstAccountRows = firstPendingPage.filter(row => JSON.parse(row)[0] === wechat);
assert.ok(firstAccountRows.length > 0 && firstAccountRows.length <= 100);
const firstPageOffset = firstAccountRows.length;
assert.ok(moreButton());
interceptPending = (args, result) => {
  if (args.accountId === wechat && args.offset) throw Error('synthetic pending page unavailable');
  return result;
};
const beforeFailedPage = pendingReads.length;
moreButton().props.onClick(); await renderSettled();
assert.equal(pendingReads[beforeFailedPage].offset, firstPageOffset);
assert.deepEqual(rowKeys(), firstPendingPage, 'failed pending pages leave already loaded rows visible');
assert.equal(textOf(pendingFilter()), '待传 126');
assert.ok(overviewErrors().length);
const retryPendingPage = buttons().find(node => textOf(node) === '重试');
assert.ok(retryPendingPage);
const beforeScroll = pendingReads.length;
scrollList().props.onScroll(scrollAt('wechat'));
assert.equal(pendingReads.length, beforeScroll, 'a failed pending continuation requires a deliberate retry');
interceptPending = undefined;
retryPendingPage.props.onClick(); await renderSettled();
assert.equal(pendingReads[beforeScroll].offset, firstPageOffset, 'retry starts from the uncommitted offset');
assert.ok(rowKeys().length > firstPendingPage.length);
assert.equal(new Set(rowKeys()).size, rows().length);

// A continuation from a changed revision must not be appended to the old list.
if (!moreButton()) {
  await searchPending('Synthetic pending'); // reset the query window without changing its matches
  assert.ok(moreButton());
}
pendingItems = dense.slice(1);
pendingRevision += 1;
moreButton().props.onClick(); await renderSettled();
assert.ok(!rowKeys().includes(key(wechat, `${wechat}-0`)));
assert.equal(textOf(pendingFilter()), '待传 125');

let resolveOldRead;
interceptPending = (args, report) => args.search === '5000' && args.accountId === wechat
  ? new Promise(resolve => { resolveOldRead = () => resolve({ ...report, pending_count: 999, list: pendingReport(args, [pendingRow(5000)]).list }); })
  : report;
await searchPending('5000');
assert.ok(resolveOldRead);
await searchPending('Synthetic pending 125');
const newQueryRows = rowKeys();
assert.deepEqual(newQueryRows, [key(wechat, `${wechat}-124`)]);
resolveOldRead(); await renderSettled();
assert.deepEqual(rowKeys(), newQueryRows, 'a late answer cannot overwrite a newer search');
assert.equal(textOf(pendingFilter()), '待传 125');

await searchPending('');
let releaseOldPolicy;
interceptPending = (args, report) => args.accountId === wechat
  ? new Promise(resolve => { releaseOldPolicy = () => resolve({ ...report, pending_count: 999 }); })
  : report;
await publishPending(dense);
assert.ok(releaseOldPolicy);
interceptPending = undefined;
settingsRevision += 1; // A local range/settings revision can move before the confirmed revision.
pendingItems = [pendingRow(1)];
syncError = '';
await manualRefresh();
await renderSettled();
assert.equal(textOf(pendingFilter()), '待传 2', 'a newer local policy starts a new census reader without waiting for the old request');
releaseOldPolicy(); await renderSettled();
assert.equal(textOf(pendingFilter()), '待传 2', 'a previous policy cannot replace the updated total');

let releaseOldScope;
interceptPending = (args, report) => args.accountId === wechat
  ? new Promise(resolve => { releaseOldScope = () => resolve({ ...report, pending_count: 999 }); })
  : report;
await publishPending(dense);
assert.ok(releaseOldScope);
interceptPending = undefined;
props.visible = false; tree = render();
fixtureSpace = 'different-space';
runtime = { ...runtime, context: 'different-owner-space' };
pendingItems = [pendingRow(201)];
props.visible = true; tree = render();
await renderSettled();
assert.equal(textOf(pendingFilter()), '待传 2');
releaseOldScope(); await renderSettled();
assert.equal(textOf(pendingFilter()), '待传 2', 'a previous owner, space and activation cannot commit a delayed total');
assert.ok(pendingReads.some(read => read.space === 'different-space' && read.owner === 'different-owner-space'));
assert.deepEqual(unwantedCalls, [], 'opening, paging and searching Pending neither uploads, activates a source nor opens external authentication');
console.log('Native pending overview: partial totals, 5,000 selected, scope/search/paging isolation, completion updates and bounded token recovery passed');
// Native hide invalidates outstanding reads but not the last confirmed snapshot.
await manualRefresh();
const readsBeforeReopen = sessionReads.length;
const syncBeforeReopen = syncReads.length;
async function hideAndRestoreWechat() {
  props.presented = false; tree = render();
  props.presented = true; tree = render();
  await flush(); tree = render(); await flush(); tree = render();
}
await hideAndRestoreWechat();
assert.equal(syncReads.length, syncBeforeReopen + 1, 'always check WeChat for changes after restore');
assert.equal(sessionReads.length, readsBeforeReopen, 'unchanged snapshot needs no second session read');
syncRevision = 'changed-while-hidden';
await hideAndRestoreWechat();
assert.deepEqual(sessionReads.slice(readsBeforeReopen), [wechat], 'an updated snapshot reloads on restore');
