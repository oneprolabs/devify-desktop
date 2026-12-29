import assert from 'node:assert/strict';

// Production React workbench with synthetic IPC only. No native app or server is needed.
export async function runPendingOverviewUi(task, base = 'http://127.0.0.1:1420', pageLabel = 'p1') {
  const page = task.page(pageLabel);
  const filters = '.chat-workbench-filters button';
  const search = '.chat-workbench-search';
  const list = '.chat-workbench-sessions';
  const more = '.chat-workbench-source-more button.connector-quiet';
  const header = text => page.waitForFunction(value => document.querySelector('.chat-workbench-sidebar-head p')?.textContent.includes(value), text);
  const count = n => page.waitForFunction(n => document.querySelector('.chat-workbench-session-label span')?.textContent.trim() === `会话 · ${n}`, n);
  const keys = () => page.evaluate(() => [...document.querySelectorAll('[data-session-key]')].map(node => JSON.parse(node.dataset.sessionKey)));
  const update = ({ indices, unchecked = 0 }) => page.evaluate(({ indices, unchecked }) => {
    const fixture = window.__E2E__;
    if (indices) fixture.pending.wechat = indices;
    fixture.pending.unchecked = unchecked;
    fixture.pending.revision++;
    fixture.runtime.revision++;
    window.__TASK_EMIT__();
  }, { indices, unchecked });
  const advance = async selector => {
    await page.waitForSelector(`${selector}:not(:disabled)`);
    await page.evaluate(selector => document.querySelector(selector).click(), selector);
  };

  await page.goto(`${base}/scripts/connectors-e2e.html?chat&pending-overview&backup-disabled&controlled-chat-poll`);
  await page.waitForSelector('.chat-workbench-session');
  await page.click('button[data-platform="wechat"]');
  await header('5000 个会话 · 已发现 0 个待传 · 检查中');
  await page.click(`${filters}:nth-child(2)`);
  await page.waitForFunction(() => document.querySelector('.chat-workbench-sessions')?.textContent.includes('仍在检查'));
  assert.ok(await page.evaluate(() => !document.querySelector('[data-session-key]')));

  await update({});
  await header('5000 个会话 · 6 个待传');
  await count(6);
  const wx = 'e2e-wechat';
  assert.deepEqual(await keys(), [0, 49, 200, 1000, 2999, 4999].map(i => [wx, `${wx}-chat-${i}`]));
  assert.deepEqual(await page.evaluate(() => [...document.querySelectorAll('[data-session-key] em.pending')].map(node => node.textContent)),
    Array(6).fill('本机新增待上传'), 'pending badges communicate new messages even without an exact message count');
  const initialReads = await page.evaluate(() => window.__E2E__.calls);
  assert.ok(initialReads.some(({ command, args }) => command === 'chat_pending_sessions' && args.limit === 0));
  assert.ok(!initialReads.some(({ command, args }) => command === 'chat_sessions' && args.offset > 0),
    'the six are available without paging through the All catalog');
  const badgesBeforeSearch = initialReads.filter(({ command }) => command === 'wechat_upload_state').length;

  await page.fill(search, '微信测试私聊 5000');
  await count(1);
  assert.deepEqual(await keys(), [[wx, `${wx}-chat-4999`]]);
  await header('5000 个会话 · 6 个待传');
  await page.click(`${list} .chat-workbench-session`);
  await update({ indices: [1, 50, 201, 1001] });
  await header('5000 个会话 · 4 个待传');
  await count(0);
  assert.equal(await page.evaluate(() => document.querySelector('.chat-workbench-title h2').textContent), '微信测试私聊 5000');
  assert.equal(await page.evaluate(() => window.__E2E__.calls.filter(({ command }) => command === 'wechat_upload_state').length), badgesBeforeSearch,
    'searching Pending does not use per-window badge reads');

  await page.click('button[data-platform="whatsapp"]');
  await page.click(`${filters}:nth-child(2)`);
  await header('52 个会话 · 1 个待传');
  await count(1);
  const wa = '10000000000@s.whatsapp.net';
  assert.deepEqual(await keys(), [[wa, `${wa}-chat-51`]]);
  await page.click('button[data-platform="wechat"]');
  await header('5000 个会话 · 4 个待传');
  assert.equal(await page.evaluate(search => document.querySelector(search).value, search), '微信测试私聊 5000');
  assert.ok(await page.evaluate(() => document.querySelector('.chat-workbench-filters button:nth-child(2)').getAttribute('aria-pressed') === 'true'));

  await page.fill(search, '');
  await count(4);
  // A dense result set exercises real continuation and lazy rendering separately from the six tails.
  await update({ indices: Array.from({ length: 125 }, (_, i) => i + 1) });
  await header('5000 个会话 · 125 个待传');
  await page.waitForSelector(more);
  const firstPageSize = await page.evaluate(() => Number(document.querySelector('.chat-workbench-session-label span').textContent.split('·')[1]));
  assert.ok(firstPageSize > 0 && firstPageSize <= 100);
  assert.ok(await page.evaluate(() => document.querySelectorAll('[data-session-key]').length < 40));
  await page.evaluate(() => { window.__E2E__.pending.failContinuation = true; });
  await advance(more);
  const retry = `${list} [role="alert"] button`;
  await page.waitForSelector(retry);
  await count(firstPageSize);
  await page.evaluate(() => { window.__E2E__.pending.failContinuation = false; });
  await advance(retry);
  await page.waitForFunction(n => Number(document.querySelector('.chat-workbench-session-label span').textContent.split('·')[1]) > n, firstPageSize);
  const result = await page.evaluate(() => ({
    calls: window.__E2E__.calls, errors: window.__E2E__.errors, externalUrls: window.__E2E__.externalUrls,
  }));
  const continuations = result.calls.filter(({ command, args }) => command === 'chat_pending_sessions' && args.offset > 0);
  assert.deepEqual(continuations.slice(0, 2).map(({ args }) => args.offset), [firstPageSize, firstPageSize]);
  assert.ok(result.calls.filter(({ command }) => command === 'chat_pending_sessions').every(({ args }) => args.limit >= 0 && args.limit <= 100));
  assert.ok(result.calls.some(({ command, args }) => command === 'chat_pending_sessions' && args.search === '微信测试私聊 5000'));
  assert.ok(badgesBeforeSearch > 0, 'All still reads per-window badges');
  assert.deepEqual(result.calls.filter(({ command }) => /^(devify_(sync_now|upload_(?!identity)|auth_(start|open|callback)|login)|chat_account_activate|plugin:(shell|opener))/.test(command)), []);
  assert.deepEqual(result.externalUrls, []);
  assert.deepEqual(result.errors, []);
  return 'Simulated pending overview: 5,000 selected, six tails, 6→4, platform/search isolation and retryable paging';
}

export async function runExpiredSessionPageUi(task, base = 'http://127.0.0.1:1420', pageLabel = 'p1') {
  const page = task.page(pageLabel);
  const more = '.chat-workbench-source-more button.connector-quiet:not(:disabled)';
  const count = n => page.waitForFunction(n => document.querySelector('.chat-workbench-session-label span')?.textContent.trim() === `会话 · ${n}`, n);
  const wx = 'e2e-wechat';
  const next = async n => {
    await page.waitForSelector(more);
    await page.evaluate(selector => document.querySelector(selector).click(), more);
    await count(n);
  };
  await page.goto(`${base}/scripts/connectors-e2e.html?chat&pending-overview&backup-disabled&controlled-chat-poll`);
  await page.waitForSelector('.chat-workbench-session');
  await page.click('button[data-platform="wechat"]');
  await next(100);
  await next(150);
  const tail = '微信测试群聊 111';
  await page.evaluate(() => { document.querySelector('.chat-workbench-sessions').scrollTop = 110 * 86; });
  await page.click(`.chat-workbench-session:has-text("${tail}")`);
  const before = await page.evaluate(wx => {
    const fixture = window.__E2E__;
    fixture.chatPageAccount = wx;
    fixture.chatPageError = 'SESSION_PAGE_EXPIRED: 会话列表已更新，请刷新后继续。';
    return fixture.calls.length;
  }, wx);
  await next(100);
  await page.waitForSelector(more);
  assert.equal(await page.evaluate(() => document.querySelector('.chat-workbench-title h2').textContent), tail,
    'the open conversation remains readable even outside the rebuilt prefix');
  const requests = await page.evaluate(before => window.__E2E__.calls.slice(before)
    .filter(({ command }) => command === 'chat_sessions').map(({ args }) => args), before);
  assert.equal(requests.length, 2, 'recovery is bounded even when clamping the lazy viewport');
  assert.equal(requests[0].offset, 150);
  assert.equal(requests[1].offset, 0);
  assert.notEqual(requests[0].pageToken, requests[1].pageToken);
  await page.evaluate(() => { window.__E2E__.chatPageError = ''; });
  await next(150);
  assert.ok(await page.evaluate(() => document.querySelectorAll('[data-session-key]').length < 40));
  assert.deepEqual(await page.evaluate(() => window.__E2E__.errors), []);
  return 'Simulated token expiry: one bounded renewal, open reader retained and paging resumed';
}
