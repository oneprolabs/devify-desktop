import assert from 'node:assert/strict';
import { currentSessionSummaries, eventViewState, syncErrorMessage } from '../src/features/chat/chatPresentation.ts';

const rows = [{ account_id: 'x', sessions: [{ username: 'a' }] }, { account_id: 'x', sessions: [{ username: 'a' }, { username: 'b' }] }, { account_id: 'y', sessions: [{ username: 'a' }] }];
assert.deepEqual(currentSessionSummaries(rows, 'x', 'a'), [rows[0], rows[1]]);
assert.deepEqual(currentSessionSummaries(rows, 'x', null), []);
assert.deepEqual(currentSessionSummaries(rows, null, 'a'), []);
assert.equal(eventViewState(true, '', 0), 'loading');
assert.equal(eventViewState(false, 'offline', 0), 'error');
assert.equal(eventViewState(false, '', 0), 'empty');
assert.equal(eventViewState(false, 'offline', 1), 'results');
assert.match(syncErrorMessage('该账号正在上传，请稍后重试。'), /后台上传/);
assert.match(syncErrorMessage('network'), /network/);
console.log('chat presentation tests passed');

const { formatChatDate } = await import('../src/features/chat/chatPresentation.ts');
const Original = Intl.DateTimeFormat;
let allocated = 0;
const date = new Date(2026, 11, 29, 15, 5);
const options = { hour: '2-digit', minute: '2-digit' };
const day = { month: '2-digit', day: '2-digit' };
try {
  Intl.DateTimeFormat = class extends Original { constructor(...args) { super(...args); allocated++; } };
  for (const locale of ['zh-CN', 'en']) {
    const time = date.toLocaleTimeString(locale, options);
    for (let i = 0; i < 4000; i++) assert.equal(formatChatDate(date, locale, 'time'), time);
    assert.equal(formatChatDate(date, locale, 'day'), date.toLocaleDateString(locale, day));
    assert.equal(formatChatDate(date, locale, 'timestamp'), date.toLocaleString(locale, { ...day, ...options }));
  }
  assert.equal(allocated, 6);
  assert.equal(formatChatDate(new Date(NaN), 'en', 'time'), 'Invalid Date');
} finally { Intl.DateTimeFormat = Original; }
