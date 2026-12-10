import assert from 'node:assert/strict';
import { mock } from 'node:test';

const events = [];
const secret = 'private fixture text';
let unavailable = true;
let authError = secret;
mock.module('@tauri-apps/api/core', { namedExports: {
  invoke: async (command, args) => {
    if (command === 'diagnostic_flow') { events.push(args); return; }
    if (command === 'devify_auth_status') return { authenticated: !unavailable, unavailable, error: authError };
    if (command === 'devify_analysis_list') return { results: [] };
    if (command === 'feedback_submit') throw Error(secret);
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
for (let index = 0; index < events.length; index += 2) {
  assert.match(events[index].id, /^[0-9a-f]{32}$/);
  assert.equal(events[index].id, events[index + 1].id);
}
assert.ok(!JSON.stringify(events).includes(secret));
console.log('Diagnostic stages distinguish empty, unavailable and failed outcomes without recording payloads.');
