import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';
import { applyLanguage, tf } from '../src/shared/i18n/locale.tsx';
import { nativeErrorCode, errorText, whatsAppReadErrorCode } from '../src/shared/i18n/errorText.ts';

const unavailable = '读取服务端登录配置失败：服务端暂不可用，请稍后重试。';
const busy = '该账号正在上传，请稍后重试。';
const missing = '未找到解密后的 session.db，请先完成解密。';
const unavailableWeChat = 'WECHAT_ACCOUNT_UNAVAILABLE: 暂时无法读取本机微信账号。';
const signInCopy = [
  ['验证登录状态时连接超时，请重试。', 'Couldn’t connect in time to check your sign-in. Try again.'],
  ['验证登录状态时未及时收到服务响应，请重试。', 'AIMyChats didn’t get a response in time. Try again.'],
  ['AUTH_UPLOAD_BUSY: 备份正在使用登录状态，请在当前上传结束后重试。', 'A backup is in progress. Try again when it finishes.'],
  ['无法打开浏览器。请检查默认浏览器设置后重试。', 'Couldn’t open your browser. Check your default browser settings and try again.'],
  ['用户名或密码不正确。', 'Incorrect username or password.'],
  ['浏览器登录超时。请重新发起登录，并在浏览器中完成授权。', 'Browser sign-in timed out. Start again in AIMyChats and follow the steps in your browser.'],
  ['浏览器未返回完整的登录结果。请重新发起浏览器登录。', 'AIMyChats didn’t get a complete response from your browser. Start sign-in again from the app.'],
  ['无法确认这次浏览器登录，请重新发起登录。', 'AIMyChats couldn’t verify this sign-in attempt. Start a new one from the app.'],
  ['已收到浏览器返回的结果，但未能完成登录。请重新发起浏览器登录。', 'AIMyChats couldn’t finish signing you in after the browser step. Start again from the app.'],
  ['连接登录服务超时，未能完成登录。请重新发起浏览器登录。', 'AIMyChats couldn’t connect in time to finish signing you in. Start browser sign-in again.'],
  ['未及时收到登录服务的响应。请重新发起浏览器登录。', 'AIMyChats didn’t get a sign-in response in time. Start browser sign-in again.'],
  ['已登录 · 连接异常', 'Signed in · Connection issue'],
  ['客户端会自动重试连接。', 'AIMyChats will try to reconnect automatically.'],
];
for (const ui of ['中文', 'English']) {
  applyLanguage({ ui });
  assert.equal(nativeErrorCode(unavailable), 'AUTH_CONFIG_UNAVAILABLE');
  assert.equal(nativeErrorCode('AUTH_CONFIG_INVALID: 服务端登录配置响应无效，请检查服务地址并稍后重试。'), 'AUTH_CONFIG_INVALID');
  assert.equal(nativeErrorCode(busy), 'ACCOUNT_UPLOAD_BUSY');
  assert.equal(nativeErrorCode(missing), 'WECHAT_SESSION_DB_MISSING');
  assert.equal(nativeErrorCode(unavailableWeChat), 'WECHAT_ACCOUNT_UNAVAILABLE');
  assert.equal(errorText(unavailableWeChat), ui === 'English'
    ? 'The local WeChat account can’t be read right now.' : '暂时无法读取本机微信账号。');
  assert.equal(nativeErrorCode('unexpected failure'), undefined);
  assert.equal(nativeErrorCode('AUTH_UPLOAD_BUSY: 上传期间无法更改登录状态，请稍后重试。'), 'AUTH_UPLOAD_BUSY');
  assert.equal(whatsAppReadErrorCode('WHATSAPP_DATA_UNSUPPORTED: 无法读取'), 'WHATSAPP_DATA_UNSUPPORTED');
  assert.equal(whatsAppReadErrorCode('Operation not permitted (os error 1)'), 'WHATSAPP_ACCESS_DENIED');
  for (const [zh, en] of signInCopy) {
    assert.equal(errorText(zh), ui === 'English' ? en : zh.replace(/^AUTH_UPLOAD_BUSY: /, ''));
  }
}
assert.equal(errorText('ACCOUNT_UPLOAD_BUSY: ' + busy), 'This account is uploading. Try again in a moment.');
assert.match(errorText('读取服务端登录配置失败：503 Service Unavailable'), /503 Service Unavailable/);
assert.doesNotMatch(errorText('无法加载设置：服务端暂不可用，请稍后重试。'), /\p{Script=Han}/u);
assert.doesNotMatch(errorText('Error: 未知的客户端诊断'), /\p{Script=Han}/u);
assert.equal(tf("导入 {0}", '项目讨论群'), 'Import 项目讨论群');

applyLanguage({ ui: '中文' });
assert.equal(errorText('ACCOUNT_UPLOAD_BUSY: ' + busy), busy);
assert.equal(errorText('读取服务端登录配置失败：503 Service Unavailable'), '读取服务端登录配置失败：503 Service Unavailable');

const handoff = readFileSync(new URL('../src-tauri/assets/auth-complete.html', import.meta.url), 'utf8');
assert.ok(handoff.includes('<h1 id="title">Return to AIMyChats</h1>'), 'the browser handoff must not claim sign-in succeeded');
const script = handoff.match(/<script>([\s\S]*?)<\/script>/)[1];
for (const [language, lang, title, message] of [
  ['fr-FR', 'en', 'Return to AIMyChats', 'Check the app to see if you’re signed in. You can close this tab.'],
  ['zh-CN', 'zh-CN', '请回到 AIMyChats', '请在客户端查看登录结果，此标签页可以关闭。'],
]) {
  const elements = { title: {}, message: {} };
  const document = { documentElement: {}, getElementById: id => elements[id] };
  runInNewContext(script, { navigator: { language }, document });
  assert.equal(document.documentElement.lang, lang);
  assert.equal(document.title, title);
  assert.equal(elements.title.textContent, title);
  assert.equal(elements.message.textContent, message);
}
console.log('Native error codes, localized messages and unchanged user text passed');
