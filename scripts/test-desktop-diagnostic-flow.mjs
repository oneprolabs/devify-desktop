import assert from 'node:assert/strict';
import { mock } from 'node:test';

const events = [];
const secret = 'private fixture text';
let unavailable = true;
let authError = secret;
let syncError;
let syncResponse;
mock.module('@tauri-apps/api/core', { namedExports: {
  invoke: async (command, args) => {
    if (command === 'diagnostic_flow') { events.push(args); return; }
    if (command === 'devify_auth_status') return { authenticated: !unavailable, unavailable, error: authError };
    if (command === 'devify_analysis_list') return { results: [] };
    if (command === 'feedback_submit') throw Error(secret);
    if (command === 'wechat_sync') {
      if (syncError) throw syncError;
      return syncResponse;
    }
    return null;
  },
} });
const { desktopInvoke } = await import('../src/shared/api/desktopInvoke.ts');
await desktopInvoke('devify_auth_status');
authError = `AUTH_REFRESH_NETWORK: ${secret}`;
await desktopInvoke('devify_auth_status');
authError = `AUTH_REFRESH_SERVER: ${secret}`;
await desktopInvoke('devify_auth_status');
unavailable = false;
await desktopInvoke('devify_auth_status');
await desktopInvoke('devify_analysis_list', { q: secret });
await assert.rejects(desktopInvoke('feedback_submit', { description: secret }), /private fixture/);
await desktopInvoke('diagnostic_fixture_other');
assert.deepEqual(events.map(({ outcome }) => outcome), ['start', 'failure', 'start', 'failure', 'start', 'failure', 'start', 'success', 'start', 'empty', 'start', 'failure']);
assert.equal(events[1].reason, 'verification_failed');
assert.equal(events[3].reason, 'network_unavailable');
assert.equal(events[5].reason, 'service_unavailable');

const { syncWechatForRefresh } = await import('../src/features/connectors/wechat/refresh.ts');
for (const [code, reason] of [
  ['WECHAT_SYNC_BUSY', 'sync_in_progress'],
  ['WECHAT_RECOVERY_BUSY', 'recovery_in_progress'],
]) {
  syncError = `${code}: ${secret}`;
  assert.ok('busy' in await syncWechatForRefresh(secret), `${code} is neither a read failure nor a refreshed snapshot`);
  assert.equal(events.at(-1).outcome, 'waiting');
  assert.equal(events.at(-1).reason, reason);
}
syncError = undefined;
syncResponse = {
  revision: 'fixture',
  backup_read_error: null,
  outcomes: [{ account: secret, rel: 'session/session.db', pages: 0, status: 'failed', error: secret }],
};
assert.ok('issue' in await syncWechatForRefresh(secret), 'a failed database read is still a refresh issue');
assert.equal(events.at(-1).outcome, 'failure', 'a failed read inside a successful IPC response is not logged as success');
assert.equal(events.at(-1).reason, 'verification_failed');
for (let index = 0; index < events.length; index += 2) {
  assert.match(events[index].id, /^[0-9a-f]{32}$/);
  assert.equal(events[index].id, events[index + 1].id);
}
assert.ok(!JSON.stringify(events).includes(secret));
console.log('Diagnostic stages distinguish empty, unavailable and failed outcomes without recording payloads.');
