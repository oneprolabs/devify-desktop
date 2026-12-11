import assert from 'node:assert/strict';
import { mock } from 'node:test';

let next;
let calls = 0;
let options;
const installCalls = [];
const diagnostics = [];
let checkUploads;
let runInstall;
let downloadError;
mock.module('@tauri-apps/api/core', { namedExports: {
  isTauri: () => true,
  invoke: async (command, args) => {
    if (command === "diagnostic_flow") { diagnostics.push(args); return; }
    installCalls.push([command, args]);
    if (command === 'update_upload_accounts') return checkUploads();
    if (command === 'update_begin_install' || command === 'update_cancel_install') return;
    throw Error(command);
  }
} });
mock.module('@tauri-apps/plugin-process', { namedExports: {
  relaunch: async () => { installCalls.push(['relaunch']); }
} });
mock.module('@tauri-apps/plugin-updater', { namedExports: {
  check: async (input) => { calls++; options = input; return typeof next === 'function' ? next() : next; }
} });
mock.module('react', { namedExports: { useSyncExternalStore: (_, getSnapshot) => getSnapshot() } });

const { checkForUpdates, downloadUpdate, installUpdate, useUpdater } = await import('../src/features/updates/updater.ts');
const { applyLanguage } = await import('../src/shared/i18n/locale.tsx');
const closed = [];
const downloaded = [];
const offer = (version) => ({
  version, currentVersion: '0.1.8', body: 'Release ' + version,
  close: async () => { closed.push(version); },
  download: async () => {
    if (downloadError) throw new Error(downloadError);
    downloaded.push(version);
  },
  install: () => runInstall()
});

next = offer('0.1.9');
await checkForUpdates(true);
assert.equal(useUpdater().version, '0.1.9');

next = () => { throw Error('network temporary failure'); };
await checkForUpdates(true);
assert.equal(useUpdater().version, '0.1.9');
assert.equal(useUpdater().status, 'available');

for (const ui of ['中文', 'English']) {
  applyLanguage({ ui });
  for (const [failure, chinese, english, reason] of [
    ['`Download request failed with status: 404 Not Found`', '找不到更新包，请稍后重试或使用「手动下载」。', "We couldn't find the update file. Try again later or use the Download manually button.", 'service_unavailable'],
    ['`Download request failed with status: 429 Too Many Requests`', '更新下载请求过于频繁，请稍后重试。', 'Too many download requests. Wait a moment, then try again.', undefined],
    ['`Download request failed with status: 503 Service Unavailable`', '更新服务器暂不可用，请稍后重试。', 'The update server is temporarily unavailable. Try downloading again later.', 'service_unavailable'],
    ['error sending request for url (https://proxy:secret@example.test/?signature=timeout)', '未能连接更新服务器，请检查网络或代理后重试。', "Can't reach the update server. Check your connection or proxy settings, then try again.", 'network_unavailable'],
    ['request or response body error for url (https://example.test/?token=secret)', '更新包未完整下载，请重试。', 'The download was interrupted. Try again.', undefined],
    ['The signature verification failed', '更新包验证失败，未安装更新。请重新下载；如仍失败，请联系支持。', "We couldn't verify the update, so it wasn't installed. Download it again. If the problem continues, contact support.", 'verification_failed'],
    ['The signature synthetic-secret could not be decoded, please check if it is a valid base64 string.', '更新包验证失败，未安装更新。请重新下载；如仍失败，请联系支持。', "We couldn't verify the update, so it wasn't installed. Download it again. If the problem continues, contact support.", 'verification_failed'],
    ['unknown error with secret details', '更新下载未完成，请重试。', "Couldn't download the update. Try again.", undefined],
  ]) {
    downloadError = failure;
    await downloadUpdate();
    assert.equal(useUpdater().status, 'available', 'a failed download keeps the same update retryable');
    assert.equal(useUpdater().version, '0.1.9');
    assert.equal(useUpdater().error, ui === 'English' ? english : chinese);
    assert.equal(diagnostics.at(-1).outcome, 'failure');
    assert.equal(diagnostics.at(-1).reason, reason);
  }
}
downloadError = undefined;
applyLanguage({ ui: '中文' });
assert.doesNotMatch(JSON.stringify(diagnostics), /secret/);

let resolve;
next = () => new Promise(done => { resolve = done; });
const first = checkForUpdates(true);
const second = checkForUpdates(true);
assert.equal(useUpdater().version, '0.1.9');
assert.equal(calls, 3);
resolve(offer('0.1.10'));
await Promise.all([first, second]);
assert.equal(useUpdater().version, '0.1.10');
assert.deepEqual(closed, ['0.1.9']);
assert.equal(new Headers(options.headers).get('cache-control'), 'no-cache');

let resolveRefresh;
next = () => new Promise(done => { resolveRefresh = done; });
const refresh = checkForUpdates(true);
await downloadUpdate();
// Downloading uses the offer that was already checked. A second manifest request
// would make a slow or unavailable update service look like an inert button.
assert.deepEqual(downloaded, ['0.1.10']);
assert.equal(calls, 4);
resolveRefresh(offer('0.1.11'));
await refresh;
// A refresh that was already in flight must not overwrite a download in progress
// or close the object selected by that download.
assert.equal(useUpdater().status, 'downloaded');
assert.equal(useUpdater().version, '0.1.10');
let finishProbe;
checkUploads = () => new Promise(done => { finishProbe = done; });
const blockedInstall = installUpdate();
assert.equal(useUpdater().status, 'preparing');
await installUpdate();
await installUpdate(true);
await checkForUpdates();
assert.equal(calls, 4, 'manifest checks stay paused while preparing');
assert.deepEqual(installCalls, [['update_upload_accounts', undefined]], 'repeated actions cannot start a second install');
finishProbe(['test-account']);
await blockedInstall;
assert.equal(useUpdater().status, 'downloaded');
assert.deepEqual(useUpdater().blockers, ['test-account']);

runInstall = async () => { throw Error('simulated install failure'); };
await installUpdate(true);
assert.equal(useUpdater().status, 'downloaded');
assert.match(useUpdater().error, /simulated install failure/);
assert.deepEqual(installCalls.slice(1), [
  ['update_begin_install', { force: true }],
  ['update_cancel_install', undefined],
]);

let finishInstall;
runInstall = () => new Promise(done => { finishInstall = done; });
const retry = installUpdate();
assert.equal(useUpdater().status, 'preparing');
assert.equal(useUpdater().error, undefined);
finishProbe([]);
await new Promise(resolve => setImmediate(resolve));
assert.equal(useUpdater().status, 'installing');
finishInstall();
await retry;
assert.deepEqual(installCalls.slice(3), [
  ['update_upload_accounts', undefined],
  ['update_begin_install', { force: false }],
  ['relaunch'],
]);
console.log('Updater refresh, preparation, blockers, failure and retry checks passed');

assert.ok(diagnostics.some(event => event.command === 'update_check' && event.outcome === 'failure'));
const install = diagnostics.findLast(event => event.command === 'update_verify_install' && event.outcome === 'success');
assert.ok(diagnostics.some(event => event.command === 'update_relaunch' && event.id === install.id && event.outcome === 'waiting'));
