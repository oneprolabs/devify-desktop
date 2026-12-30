import assert from 'node:assert/strict';

export async function runLargeScopeUi(task, base, pageLabel = 'p1') {
  const page = task.page(pageLabel);
  const click = name => page.click(`loc=role:button[name="${name}"]`);
  const ready = name => page.waitForFunction(text => Array.from(document.querySelectorAll('button')).some(b => b.textContent.trim() === text && !b.disabled), name);
  for (const [count, english] of [[1001, false], [30000, true]]) {
    await page.goto(`${base}/scripts/connectors-e2e.html?backup-disabled&large=${count}${english ? '&english' : ''}`);
    const label = (zh, en) => english ? en : zh;
    const settings = label('设置', 'Settings');
    await ready(settings); await click(settings);
    await click(label('导入管理', 'Import'));
    for (const platform of ['wechat', 'whatsapp']) {
      if (platform === 'whatsapp') await page.click('.imports-platform-head:has-text("WhatsApp")');
      const selectAll = label('全选全部会话', 'Select all conversations');
      await ready(selectAll);
      await click(label('自定义', 'Custom'));
      await page.waitForSelector('.wizard-session-viewport');
      const size = Math.ceil(count / 20);
      await click(label(`第 ${size} 页`, `Page ${size}`));
      await page.evaluate(() => {
        const list = document.querySelector('.wizard-session-viewport');
        list.scrollTop = list.scrollHeight;
      });
      await page.waitForFunction(n => [...document.querySelectorAll('.wizard-session-name strong')].some(node => node.textContent.endsWith(` ${n}`)), count);
      await page.click('button[aria-pressed="false"]:text-is("100")');
      assert.ok(await page.evaluate(() => document.querySelectorAll('.wizard-session-viewport .wizard-session-row').length < 30));
      const filter = platform === 'wechat' ? '微信测试群聊 ' : 'WA测试群聊 ';
      await page.fill('.wizard-session-tools input', filter);
      await ready(label('全选筛选结果', 'Select filtered results'));
      await click(label('全选筛选结果', 'Select filtered results'));
      await page.waitForFunction(n => document.querySelector('.wizard-scope-value[role=status]')?.textContent.includes(String(n)), Math.ceil(count / 2));
      const start = Date.now();
      await click(selectAll);
      await page.waitForFunction(n => document.querySelector('.wizard-scope-value[role=status]')?.textContent.replaceAll(',', '').includes(String(n)), count);
      const observedBulkMs = Date.now() - start;
      await click(label('保存所选会话', 'Save selected chats'));
      const id = platform === 'wechat' ? 'e2e-wechat' : '10000000000@s.whatsapp.net';
      await page.waitForFunction(({id,n}) => window.__E2E__.settings.chat.allowed_usernames[id]?.length === n, {id, n:count});
      assert.equal(await page.evaluate(id => Object.keys(window.__E2E__.settings.chat.initial_ranges[id]).length, id), count);
      await ready(label('取消全部选择', 'Clear all selections'));
      await click(label('取消全部选择', 'Clear all selections'));
      await click(label('保存所选会话', 'Save selected chats'));
      await page.waitForFunction(id => window.__E2E__.settings.chat.allowed_usernames[id]?.length === 0, id);
      console.log(JSON.stringify({ platform, count, language: label('zh','en'), observedBulkMs }));
    }
    assert.deepEqual(await page.evaluate(() => window.__E2E__.errors), []);
    assert.equal(await page.evaluate(() => window.__E2E__.calls.some(({command}) => command === 'devify_sync_now' || command.startsWith('devify_upload_create'))), false);
  }
}

export async function runLargeWorkbenchUi(task, base, pageLabel = 'p1') {
  const page = task.page(pageLabel);
  await page.goto(`${base}/scripts/connectors-e2e.html?chat&large=1001&backup-disabled`);
  await page.waitForSelector('.chat-workbench-session');
  for (const [label, prefix] of [['微信', '微信'], ['WhatsApp', 'WA']]) {
    await page.click(`button[data-platform="${label === 'WhatsApp' ? 'whatsapp' : 'wechat'}"]`);
    await page.fill('.chat-workbench-search', `${prefix}测试群聊 1001`);
    await page.waitForFunction(prefix => [...document.querySelectorAll('.chat-workbench-session strong')].some(el => el.textContent === `${prefix}测试群聊 1001`), prefix);
    assert.ok(await page.evaluate(() => window.__E2E__.calls.some(({command,args}) => command === 'chat_sessions' && args.search && args.offset === 0)));
    await page.fill('.chat-workbench-search', '');
    await page.waitForFunction(() => document.querySelector('.chat-workbench-session-label span')?.textContent.trim() === '会话 · 50');
    for (let wanted = 100; wanted <= 1050; wanted += 50) {
      await page.waitForSelector('.chat-workbench-source-more button');
      await page.evaluate(() => document.querySelector('.chat-workbench-source-more button').click());
      await page.waitForFunction(n => document.querySelector('.chat-workbench-session-label span')?.textContent.trim() === `会话 · ${n}`, Math.min(wanted, 1001));
    }
    await page.evaluate(() => {
      const list = document.querySelector('.chat-workbench-sessions');
      list.scrollTop = list.scrollHeight;
    });
    await page.waitForFunction(prefix => [...document.querySelectorAll('.chat-workbench-session strong')].some(el => el.textContent === `${prefix}测试群聊 1001`), prefix);
    assert.ok(await page.evaluate(() => document.querySelectorAll('.chat-workbench-session').length < 40));
    assert.ok(await page.evaluate(() => document.querySelector('.chat-workbench-sessions').textContent.includes('已到列表末尾。')));
  }
  const reads = await page.evaluate(() => window.__E2E__.calls.filter(({command}) => command === 'chat_sessions' || command === 'devify_sync_now').map(({command,args}) => ({command,limit:args.limit,offset:args.offset??0})));
  assert.equal(reads.some(row => row.command === 'devify_sync_now'), false);
  assert.ok(reads.every(row => row.limit == null || row.limit <= 100));
  assert.ok(reads.filter(row => row.offset === 1000).length >= 2);
  assert.deepEqual(await page.evaluate(() => window.__E2E__.errors), []);
  console.log('PASS simulated Workbench: both sources reach conversation 1001 with a virtual list and bounded read-only paging');
}
