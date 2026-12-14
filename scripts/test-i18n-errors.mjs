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
  ['无法打开浏览器。请检查默认浏览器设置后重试。', 'Couldn’t open your browser. Check your default browser settings and try again.'],
  ['用户名或密码不正确。', 'Check your username and password, then try again.'],
  ['密码登录失败：请求过于频繁，请稍后重试。', 'Sign-in failed. Too many requests. Wait a moment, then try again.'],
  ['密码登录失败：服务端暂不可用，请稍后重试。', 'Sign-in failed. The service is temporarily unavailable. Try again later.'],
  ['密码登录失败：服务端返回 HTTP 401，请重试。', 'Sign-in failed. The server returned HTTP 401. Try again.'],
  ['密码登录失败：等待服务响应超时，请重试。', 'Sign-in failed. The server took too long to respond. Try again.'],
  ['验证登录状态失败：代理需要身份验证，请检查代理设置后重试。', "Couldn't verify your saved sign-in. The proxy requires authentication. Check your proxy settings and try again."],
  ['同步服务端events失败：连接服务超时，请检查网络或代理后重试。', "Couldn't sync to-dos. The connection timed out. Check your network or proxy settings and try again."],
  ['提交反馈失败，草稿已保留：网络连接中断，请重试。', "Couldn't send feedback. Your draft was saved. The network connection was interrupted. Try again."],
  ['同步日报计划失败：服务端暂不可用，请稍后重试。', "Couldn't sync the daily report schedule. The service is temporarily unavailable. Try again later."],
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
    assert.equal(errorText(zh), ui === 'English' ? en : zh);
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

const refreshCases = [
  ['AUTH_REFRESH_NETWORK', '暂时无法连接 AIMyChats，请检查网络或代理后重试。', 'Can’t connect to AIMyChats. Check your internet connection or proxy settings.'],
  ['AUTH_REFRESH_CONNECT_TIMEOUT', '验证登录状态时连接超时，请重试。', 'Couldn’t connect in time to check your sign-in. Try again.'],
  ['AUTH_REFRESH_RESPONSE_TIMEOUT', '验证登录状态时未及时收到服务响应，请重试。', 'AIMyChats didn’t get a response in time. Try again.'],
  ['AUTH_REFRESH_DNS', '无法解析服务地址，请检查服务地址和网络设置后重试。', 'AIMyChats couldn’t find the server. Check the server address and your network settings.'],
  ['AUTH_REFRESH_TLS', '无法验证安全连接，请检查设备的日期和时间；如仍失败，请联系管理员。', 'AIMyChats couldn’t verify the server’s certificate. Check your device’s date and time. If the problem continues, contact your administrator.'],
  ['AUTH_REFRESH_SERVER', '服务暂时不可用，请稍后重试。', 'The sign-in service is temporarily unavailable. Try again in a few minutes.'],
  ['AUTH_REFRESH_RATE_LIMITED', '请求过于频繁，请稍后重试。', 'Too many requests. Wait a moment, then try again.'],
  ['AUTH_SESSION_EXPIRED', '登录已失效，请重新登录。', 'Your session expired. Sign in again.'],
  ['AUTH_REFRESH_BUSY', '登录状态暂时被占用。如果备份正在运行，请等待备份结束后重试。', 'Another operation is using your sign-in. If a backup is running, wait for it to finish before trying again.'],
  ['AUTH_REFRESH_STORAGE', '无法在本机保存登录状态，请检查磁盘空间或应用数据目录权限后重试。', 'AIMyChats couldn’t save your sign-in on this device. Check available disk space and access to the app’s data folder.'],
  ['AUTH_REFRESH_UNKNOWN', '暂时无法刷新登录状态，请重试。', 'We couldn’t refresh your sign-in. Try again.'],
];
for (const [code, chinese, english] of refreshCases) {
  const diagnosticOnly = new Error(`${code}: https://user:secret@example.test/?refresh=synthetic`);
  assert.equal(nativeErrorCode(diagnosticOnly), code);
  assert.equal(errorText(diagnosticOnly), chinese);
  applyLanguage({ ui: 'English' });
  assert.equal(errorText(diagnosticOnly), english);
  applyLanguage({ ui: '中文' });
}
assert.equal(nativeErrorCode('刷新服务端登录令牌失败：服务端暂不可用，请稍后重试。'), 'AUTH_REFRESH_NETWORK');
assert.equal(nativeErrorCode('刷新登录状态失败（HTTP 503），请稍后重试。'), 'AUTH_REFRESH_SERVER');
assert.equal(nativeErrorCode('刷新登录状态失败（HTTP 403），请稍后重试。'), 'AUTH_REFRESH_UNKNOWN');
assert.equal(nativeErrorCode('服务端登录令牌已失效，请重新登录。'), 'AUTH_SESSION_EXPIRED');
assert.equal(nativeErrorCode('服务端暂不可用，请稍后重试。'), undefined);
const recheck = '服务端需要重新验证登录，请稍后重试。';
assert.equal(nativeErrorCode(`同步服务端events失败：${recheck}`), 'AUTH_RECHECK_REQUIRED');
assert.equal(errorText(`AUTH_RECHECK_REQUIRED: ${recheck}`), recheck);
assert.equal(nativeErrorCode(`服务端业务数据包含：${recheck}`), undefined);
const legacyRefreshBusy = '备份正在使用登录状态，请在当前上传结束后重试。';
for (const message of [legacyRefreshBusy, `AUTH_UPLOAD_BUSY: ${legacyRefreshBusy}`]) {
  assert.equal(nativeErrorCode(message), 'AUTH_REFRESH_BUSY');
  applyLanguage({ ui: 'English' });
  assert.equal(errorText(message), 'Another operation is using your sign-in. If a backup is running, wait for it to finish before trying again.');
  applyLanguage({ ui: '中文' });
}
console.log('Native error codes, localized messages and unchanged user text passed');
