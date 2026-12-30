import assert from 'node:assert/strict';

export async function runWeChatShareUiE2E(task, base = 'http://127.0.0.1:1422') {
  const page = task.page('p1');
  const dialog = '.wechat-share-dialog';
  const button = name => `role:button[name="${name}"]`;
  const calls = command => page.evaluate(command =>
    window.__E2E__.calls.filter(row => row.command === command).map(row => row.args), command);
  await page.goto(`${base}/scripts/connectors-e2e.html?wechat-share&share-retry`);
  await page.waitForSelector(`${dialog}[open] button`);
  console.log(await page.snapshot());
  assert.equal(await page.evaluate(() => document.querySelector('.wechat-share-text').textContent),
    '脱敏测试：请周五前确认交付时间。\n这一行属于同一份原文。');
  assert.deepEqual(await calls('wechat_share_submit'), []);
  await page.click(button('提交总结'));
  await page.waitForSelector('text=测试网络故障');
  await page.click(button('提交总结'));
  await page.waitForSelector('text=已提交总结');
  const attempts = await calls('wechat_share_submit');
  assert.equal(attempts.length, 2);
  assert.deepEqual(attempts[0], attempts[1]);
  assert.equal(attempts[0].generation, '13');
  await page.waitForSelector('text=请在浏览器中使用提交总结的同一账号登录，才能查看详情。');
  await page.click(button('查看总结详情'));
  assert.deepEqual(await calls('devify_auth_open'), [{ url: 'http://test.invalid/chats/fixture' }]);
  assert.deepEqual(await calls('devify_auth_start'), []);
  await page.click(button('关闭'));
  await page.waitForSelector(dialog, { state: 'hidden' });

  await page.goto(`${base}/scripts/connectors-e2e.html?wechat-share&share-two-images`);
  await page.waitForSelector('text=图片随整份聊天正文一起提交');
  await page.waitForSelector(`${dialog} img:not([hidden])`);
  assert.equal(await page.evaluate(() => document.querySelector('.wechat-share-image-preview img').naturalWidth), 240);
  assert.equal(await page.evaluate(() => {
    const [cancel, submit] = [...document.querySelectorAll('.wechat-share-actions button')].map(node => node.getBoundingClientRect());
    return cancel.top === submit.top && cancel.height === submit.height;
  }), true);
  assert.equal(await page.evaluate(() => [...document.querySelectorAll('.wechat-share-dialog button')]
    .find(node => node.textContent === '提交总结').disabled), false);
  await page.click(button('图片 2'));
  await page.waitForSelector(`${dialog} img:not([hidden])`);
  assert.equal(await page.evaluate(() => document.querySelector('.wechat-share-image-preview img').naturalWidth), 40);
  await page.click(button('图片 1'));
  await page.waitForSelector(`${dialog} img:not([hidden])`);
  assert.equal(await page.evaluate(() => document.querySelector('.wechat-share-image-preview img').naturalWidth), 240);
  assert.deepEqual(await calls('wechat_share_submit'), []);
  await page.click(button('提交总结'));
  await page.waitForSelector('text=已提交总结');
  assert.equal((await calls('wechat_share_submit')).length, 1);
  await page.click(button('关闭'));

  await page.goto(`${base}/scripts/connectors-e2e.html?wechat-share&share-complete&english&share-slow-submit`);
  await page.waitForSelector('text=Import from WeChat');
  await page.waitForSelector('text=Review your shared content before submitting.');
  await page.waitForSelector(button('Submit'));
  await page.click(button('Submit'));
  await page.waitForSelector('text=Uploading shared content…');
  await page.waitForSelector('text=Summary status');
  await page.waitForSelector('text=Your summary is ready.');
  await page.waitForSelector('text=Sign in with the same account in your browser to view details.');
  assert.equal(await page.evaluate(() => {
    const [close, details] = [...document.querySelectorAll('.wechat-share-actions button')].map(node => node.getBoundingClientRect());
    return close.top === details.top && close.height === details.height;
  }), true);
  await page.click(button('View details'));
  assert.deepEqual(await calls('devify_auth_open'), [{ url: 'http://test.invalid/chats/fixture' }]);
  assert.deepEqual(await calls('devify_auth_start'), []);
  await page.click(button('Close'));

  await page.goto(`${base}/scripts/connectors-e2e.html?wechat-share&share-failed&english`);
  await page.waitForSelector(button('Submit'));
  await page.click(button('Submit'));
  await page.waitForSelector('text=Summary failed. View details to see why or retry.');
  await page.waitForSelector(button('View details'));
  await page.click(button('Close'));

  await page.goto(`${base}/scripts/connectors-e2e.html?wechat-share&share-image&english&share-legacy`);
  await page.waitForSelector(`${dialog} img:not([hidden])`);
  await page.waitForSelector('text=1 image');
  await page.waitForSelector('text=Images are included with this share, rather than linked to individual messages.');
  assert.equal(await page.evaluate(() => document.querySelector('.wechat-share-image-preview img').naturalWidth), 240);
  await page.click(button('Submit'));
  await page.waitForSelector('text=This server does not support image shares.');
  assert.deepEqual(await calls('wechat_share_discard'), []);
  await page.click(button('Cancel'));

  await page.goto(`${base}/scripts/connectors-e2e.html?wechat-share&share-image&share-broken-image&english`);
  await page.waitForSelector('text=This image could not be displayed.');
  await page.click(button('Retry'));
  await page.waitForSelector('text=This image could not be displayed.');
  assert.equal(await page.evaluate(() => document.querySelector('.wechat-share-actions .primary').disabled), true);
  assert.deepEqual(await calls('wechat_share_submit'), []);
  await page.click(button('Cancel'));

  await page.goto(`${base}/scripts/connectors-e2e.html?wechat-share&share-image&anonymous&english`);
  await page.waitForSelector(button('Sign in'));
  await page.waitForSelector('text=Sign in to AIMyChats first.');
  assert.deepEqual(await calls('wechat_share_targets'), []);
  assert.deepEqual(await calls('wechat_share_submit'), []);
  await page.click(button('Cancel'));

  await page.goto(`${base}/scripts/connectors-e2e.html?wechat-share&share-image&share-legacy`);
  await page.waitForSelector(`${dialog} img:not([hidden])`);
  await page.click(button('提交总结'));
  await page.waitForSelector('text=当前服务端不支持图片分享');
  assert.equal((await calls('wechat_share_submit')).length, 1);
  assert.deepEqual(await calls('wechat_share_discard'), []);
  await page.click(button('取消导入'));

  await page.goto(`${base}/scripts/connectors-e2e.html?wechat-share&share-image&share-broken-image`);
  await page.waitForSelector('text=这张图片无法显示。');
  await page.click(button('重新加载图片'));
  await page.waitForSelector('text=这张图片无法显示。');
  assert.equal((await calls('wechat_share_image')).length, 2);
  assert.equal(await page.evaluate(() => [...document.querySelectorAll('.wechat-share-dialog button')]
    .find(node => node.textContent === '提交总结').disabled), true);
  assert.deepEqual(await calls('wechat_share_submit'), []);
  await page.click(button('取消导入'));

  await page.goto(`${base}/scripts/connectors-e2e.html?anonymous`);
  await page.waitForSelector(button('登录…'));
  await page.evaluate(() => window.__SHARE_EMIT__());
  await page.waitForSelector(button('先登录'));
  console.log(await page.snapshot());
  assert.deepEqual(await calls('devify_auth_callback'), []);
  assert.deepEqual(await calls('wechat_share_targets'), []);
  assert.deepEqual(await calls('wechat_share_submit'), []);
  await page.click(button('先登录'));
  await page.waitForSelector(dialog, { state: 'hidden' });
  await page.evaluate(() => window.__SHARE_SIGN_IN__());
  await page.waitForSelector(button('提交总结'));
  assert.deepEqual(await calls('wechat_share_discard'), []);
  await page.click(button('取消导入'));
  await page.waitForSelector(dialog, { state: 'hidden' });
  assert.deepEqual(await calls('wechat_share_submit'), []);
  assert.equal((await calls('wechat_share_discard')).length, 1);
  assert.deepEqual(await page.evaluate(() => window.__E2E__.errors), []);
  return 'WeChat share UI: cold inbox, explicit confirmation, same-record retry, warm wake, image upload, image switching, legacy rejection, sign-in and no-write cancellation passed.';
}

// Run with a real narrow viewport (e.g. 375 × 667), not a simulated CSS override.
export async function runWeChatShareEnglishNarrowUi(task, base) {
  const page = task.page('p1');
  const button = name => `role:button[name="${name}"]`;
  assert.ok(await page.evaluate(() => window.innerWidth <= 500));
  await page.goto(`${base}/scripts/connectors-e2e.html?wechat-share&share-two-images&english`);
  await page.waitForSelector('text=2 images');
  await page.waitForSelector('.wechat-share-dialog img:not([hidden])');
  const layout = () => page.evaluate(() => {
    const dialog = document.querySelector('.wechat-share-dialog');
    const frame = dialog.getBoundingClientRect();
    const buttons = [...dialog.querySelectorAll('.wechat-share-actions button')].map(node => node.getBoundingClientRect());
    return frame.left >= 0 && frame.right <= innerWidth && frame.top >= 0 && frame.bottom <= innerHeight
      && buttons.every(button => button.left >= frame.left && button.right <= frame.right && button.bottom <= frame.bottom)
      && buttons[0].top === buttons[1].top && buttons[0].height === buttons[1].height
      && dialog.scrollWidth <= dialog.clientWidth;
  });
  assert.ok(await layout(), 'English preview buttons fit in the narrow viewport');
  assert.equal(await page.evaluate(() => getComputedStyle(document.querySelector('.wechat-share-preview')).gridTemplateColumns.split(' ').length), 1);
  await page.click(button('Image 2'));
  await page.waitForSelector('.wechat-share-dialog img:not([hidden])');
  assert.equal(await page.evaluate(() => document.querySelector('.wechat-share-image-preview img').naturalWidth), 40);
  await page.click(button('Submit'));
  await page.waitForSelector('text=Submitted. View details to track progress.');
  assert.ok(await layout(), 'English result buttons fit in the narrow viewport');
  return 'English narrow share preview and result fit, image switching passed.';
}
