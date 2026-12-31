import assert from 'node:assert/strict';
import { mock } from 'node:test';

let receive, finishListening, respond;
let reads = 0;
let disposals = 0;
mock.module('@tauri-apps/api/event', { namedExports: {
  listen(event, listener, options) {
    assert.equal(event, 'main-window-presented');
    assert.deepEqual(options, { target: 'main' });
    receive = listener;
    return new Promise(resolve => { finishListening = () => resolve(() => { disposals++; }); });
  },
} });
mock.module('@tauri-apps/api/core', { namedExports: {
  isTauri: () => true,
  invoke(command) {
    assert.equal(command, 'main_window_presented');
    reads++;
    return new Promise(resolve => { respond = resolve; });
  },
} });
const { observeMainWindowPresentation } = await import('../src/app/windowPresentation.ts');
const flush = () => new Promise(resolve => setImmediate(resolve));
const states = [];
const dispose = observeMainWindowPresentation(value => states.push(value));
finishListening();
await flush();
receive({ payload: false }); // Close or minimize while the first IPC read is in flight.
respond(true);
await flush();
assert.deepEqual(states, [false], 'an old snapshot cannot re-enable hidden UI');
receive({ payload: true });
assert.deepEqual(states, [false, true]);
dispose();
receive({ payload: false });
assert.deepEqual(states, [false, true]);
assert.equal(disposals, 1);

const disposeBeforeListen = observeMainWindowPresentation(() => assert.fail('a disposed listener must not set state'));
disposeBeforeListen();
finishListening();
await flush();
assert.equal(reads, 1);
assert.equal(disposals, 2);
console.log('Native presentation events win over stale IPC reads and dispose once.');

const { deferWindowRefresh } = await import('../src/app/windowPresentation.ts');
const events = new Map();
const timers = new Map();
let count = 0;
const target = {
  setTimeout(fn, delay) { assert.equal(delay, 2000); timers.set(1, fn); return 1; },
  clearTimeout(id) { timers.delete(id); },
  addEventListener(type, fn) { events.set(type, fn); },
  removeEventListener(type, fn) { if (events.get(type) === fn) events.delete(type); },
};
for (let i = 0; i < 20; i++) {
  const cancel = deferWindowRefresh(() => count++, target);
  const late = timers.get(1);
  cancel();
  late();
}
assert.equal(count, 0);
assert.equal(events.size + timers.size, 0);
for (const trigger of ['pointerdown', 'keydown', 'wheel', 'timer']) {
  const cancel = deferWindowRefresh(() => count++, target);
  const late = timers.get(1);
  (events.get(trigger) ?? late)();
  late();
  cancel();
  assert.equal(events.size + timers.size, 0);
}
assert.equal(count, 4);

const { createWindowParking } = await import('../src/app/windowPresentation.ts');
{
  const transitions = [];
  let pending;
  const park = createWindowParking(value => transitions.push(value), {
    setTimeout(fn, ms) { assert.equal(ms, 10000); pending = fn; return 1; },
    clearTimeout() { pending = undefined; },
  });
  park(false);
  park(true);
  assert.equal(pending, undefined);
  assert.deepEqual(transitions, []);
  park(false);
  pending();
  park(false);
  park(true);
  park(true);
  assert.deepEqual(transitions, [true, false]);
}
