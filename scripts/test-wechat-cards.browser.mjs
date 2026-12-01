import assert from 'node:assert/strict';

// Production UI with synthetic message and attachment IPC; XML is covered by Rust tests.
export async function runWeChatCardChecks(task, base) {
  const page = task.page('p1');
  await page.goto(`${base}/scripts/connectors-e2e.html?chat`);
  const session = `[data-session-key='["e2e-wechat","e2e-wechat-chat-1"]']`;
  const limitName = `${'a'.repeat(155)}𠀀.log`; // 160 Unicode code points, not UTF-16 units.
  const longFiles = [
    {id: 99, name: limitName, summary: `${limitName}…`, scenario: '160 characters with a clipped description'},
    {id: 98, name: limitName, summary: limitName, scenario: '160 characters without a description'},
    {id: 97, name: `${limitName}x`, summary: `${limitName}…`, scenario: '161 characters'},
  ];
  await page.waitForSelector(session);
  await page.evaluate(longFiles => {
    const state = window.__E2E__;
    const row = (local_id, text) => ({
      local_id, text, time: 1795000000 + local_id, kind: 49,
      source_shard: 'message_0.db', sender_name: '测试成员', is_self: false,
    });
    const rows = [
      row(105, '[引用] 图片收到'),
      row(104, '[文件] A & B.log'),
      row(103, '[文件] 缺失.log'),
      row(102, '[文件] 有正文.log（请审阅）'),
      row(101, '[文件] 无卡片.log'),
      row(100, '这是独立正文'),
      ...longFiles.map(({id, summary}) => row(id, `[文件] ${summary}`)),
    ];
    const file = ({ local_id, time, source_shard }, name, exists = true) => ({
      local_id, time, source_shard, name, exists, kind: 'file', size: 2048,
      server_id_exact: String(local_id), rel_path: exists ? `msg/file/${name}` : null,
    });
    const original = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args = {}) => {
      if (command === 'wechat_media_reveal') {
        state.calls.push({ command, args });
        return null;
      }
      if (args.username !== 'e2e-wechat-chat-1') return original(command, args);
      if (command === 'wechat_messages') return rows;
      if (command !== 'wechat_message_media') return original(command, args);
      await new Promise(resolve => { state.releaseFixtureMedia = resolve; });
      return { items: [
        file(rows[1], 'A & B.log'), file(rows[2], '缺失.log', false),
        file(rows[3], '有正文.log'), file(rows[5], '独立文件.log'),
        ...longFiles.map(({id, name, summary}) => file(row(id, summary), name)),
      ] };
    };
  }, longFiles);
  await page.click(session, { label: '打开微信卡片测试会话' });
  await page.waitForFunction(() => !!window.__E2E__.releaseFixtureMedia);
  const bubble = id => page.evaluate(id => document.querySelector(`#msg-${id} .wxv-bubble`).textContent, id);
  assert.equal(await bubble(105), '[引用] 图片收到');
  assert.equal(await page.evaluate(selector => document.querySelector(`${selector} small`).textContent, session), '[引用] 图片收到');
  assert.equal(await bubble(104), '[文件] A & B.log', 'keep the file hint until metadata arrives');
  await page.evaluate(() => window.__E2E__.releaseFixtureMedia());
  await page.waitForSelector('#msg-104 .wxv-attach.file');

  assert.match(await bubble(104), /A & B\.log.*2.*打开/);
  assert.equal((await bubble(104)).split('A & B.log').length, 2, 'available filename appears once');
  assert.match(await bubble(103), /缺失\.log.*2.*本地缺失/);
  assert.equal((await bubble(103)).split('缺失.log').length, 2, 'missing filename appears once');
  assert.equal(await page.evaluate(() => document.querySelectorAll('#msg-103 .wxv-attach button').length), 0);
  assert.match(await bubble(102), /请审阅/);
  assert.equal((await bubble(102)).split('有正文.log').length, 2, 'description stays, filename is not repeated');
  assert.equal(await bubble(101), '[文件] 无卡片.log');
  assert.match(await bubble(100), /这是独立正文.*独立文件\.log/);
  for (const {id, name, scenario} of longFiles) {
    const text = await bubble(id);
    assert.ok(text.includes(name), `${scenario}: retain the full name on the card`);
    assert.doesNotMatch(text, /^\[文件\]/, `${scenario}: hide the duplicate file summary`);
  }
  await page.fill('.chat-workbench-head-search', 'A & B.log');
  assert.equal(await page.evaluate(() => document.querySelector('#msg-104 .wxv-attach mark')?.textContent), 'A & B.log');
  await page.click('#msg-104 .wxv-attach button', { label: '打开微信文件' });
  assert.equal(await page.evaluate(() => window.__E2E__.calls.find(call => call.command === 'wechat_media_reveal')?.args.path), 'msg/file/A & B.log');
}
