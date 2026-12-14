import assert from 'node:assert/strict';
import { mkdir } from 'node:fs/promises';
import { join } from 'node:path';

// Expected copy is independent of the catalogue so a wrong mapping cannot pass.
const cases = [
  ['network', 'AUTH_REFRESH_NETWORK', '暂时无法连接 AIMyChats，请检查网络或代理后重试。', 'Can’t connect to AIMyChats. Check your internet connection or proxy settings.'],
  ['connect-timeout', 'AUTH_REFRESH_CONNECT_TIMEOUT', '验证登录状态时连接超时，请重试。', 'Couldn’t connect in time to check your sign-in. Try again.'],
  ['response-timeout', 'AUTH_REFRESH_RESPONSE_TIMEOUT', '验证登录状态时未及时收到服务响应，请重试。', 'AIMyChats didn’t get a response in time. Try again.'],
  ['dns', 'AUTH_REFRESH_DNS', '无法解析服务地址，请检查服务地址和网络设置后重试。', 'AIMyChats couldn’t find the server. Check the server address and your network settings.'],
  ['tls', 'AUTH_REFRESH_TLS', '无法验证安全连接，请检查设备的日期和时间；如仍失败，请联系管理员。', 'AIMyChats couldn’t verify the server’s certificate. Check your device’s date and time. If the problem continues, contact your administrator.'],
  ['server', 'AUTH_REFRESH_SERVER', '服务暂时不可用，请稍后重试。', 'The sign-in service is temporarily unavailable. Try again in a few minutes.'],
  ['rate-limit', 'AUTH_REFRESH_RATE_LIMITED', '请求过于频繁，请稍后重试。', 'Too many requests. Wait a moment, then try again.'],
  ['busy', 'AUTH_REFRESH_BUSY', '登录状态暂时被占用。如果备份正在运行，请等待备份结束后重试。', 'Another operation is using your sign-in. If a backup is running, wait for it to finish before trying again.'],
  ['storage', 'AUTH_REFRESH_STORAGE', '无法在本机保存登录状态，请检查磁盘空间或应用数据目录权限后重试。', 'AIMyChats couldn’t save your sign-in on this device. Check available disk space and access to the app’s data folder.'],
  ['unknown', 'AUTH_REFRESH_UNKNOWN', '暂时无法刷新登录状态，请重试。', 'We couldn’t refresh your sign-in. Try again.'],
  ['business-recheck', 'AUTH_RECHECK_REQUIRED', '服务暂时不可用，请稍后重试。', 'The sign-in service is temporarily unavailable. Try again in a few minutes.'],
  ['expired', 'AUTH_SESSION_EXPIRED', '登录已失效，请重新登录。', 'Your session expired. Sign in again.'],
];

export async function runAuthRefreshE2E(task, base, screenshots) {
  await mkdir(screenshots, { recursive: true });
  const page = task.page('p1');
  const capture = (locale, scenario) => page.screenshot({ path: join(screenshots, `${locale}-${scenario}.png`) });
  const alertSelector = '.analysis-main [role="alert"]';
  await page.cdp('Emulation.setDeviceMetricsOverride', { width: 940, height: 640, deviceScaleFactor: 1, mobile: false });
  try {
    for (const english of [false, true]) {
      const locale = english ? 'en' : 'zh';
      const pagination = english ? 'Page 2 of 2' : '第 2 / 2 页';
      await page.goto(`${base}/scripts/connectors-e2e.html?auth-refresh&backup-disabled${english ? '&english' : ''}`);
      await page.waitForSelector(`loc=role:button[name="${english ? 'To-dos' : '待办'}"]`);
      await page.evaluate(({ english }) => {
        const fixture = window.__E2E__;
        const item = english ? 'Example to-do' : '示例待办';
        fixture.analysisEvents = Array.from({ length: 51 }, (_, i) => ({
          id: i + 1, status: 'open', title: `${item} ${i + 1}`, content: english ? 'Previously loaded details' : '上次加载的待办详情',
          viewer_relevance: 'my_todo',
        }));
        fixture.analysisNotes[51] = [{ id: 501, title: english ? 'Example update' : '示例进展', content: english ? 'Previously loaded timeline' : '上次加载的时间线', origin: 'manual' }];
        const bridge = window.__TAURI_INTERNALS__;
        const invoke = bridge.invoke;
        bridge.invoke = (command, args) => {
          if (!fixture.refreshFailure || command !== 'devify_analysis_list' || args.kind !== 'events') return invoke(command, args);
          if (fixture.refreshFailure.startsWith('AUTH_RECHECK_REQUIRED: ')) window.__AUTH_RECHECK_EMIT__();
          return Promise.reject(fixture.refreshFailure);
        };
      }, { english });
      await page.click(`loc=role:button[name="${english ? 'To-dos' : '待办'}"]`);
      await page.waitForSelector('.event-pagination button:not(:disabled)');
      await page.click(`loc=role:button[name="${english ? 'Next' : '下一页'}"]`);
      await page.waitForSelector('.analysis-step.manual');

      for (const [scenario, code, zh, en] of cases) {
        const message = english ? en : zh;
        await page.evaluate(({ code, recheck }) => {
          window.__E2E__.refreshFailure = recheck
            ? `${code}: 服务端需要重新验证登录，请稍后重试。`
            : `${code}: private-fixture-error`;
          if (recheck) window.__E2E__.authStatus = { authenticated: false, unavailable: true, error: 'AUTH_REFRESH_SERVER: private-fixture-error' };
        }, { code, recheck: scenario === 'business-recheck' });
        await page.click('.analysis-refresh');
        await page.waitForFunction(copy => document.querySelector('.analysis-main [role="alert"]')?.textContent.includes(copy), message, { timeout: 5000 });
        const state = await page.evaluate(({ alertSelector }) => {
          const main = document.querySelector(alertSelector);
          const side = document.querySelector('.analysis-side .event-load-error');
          return {
            main: main.textContent, side: side.textContent,
            actions: [...main.querySelectorAll('button')].map(button => button.textContent),
            page: document.querySelector('.event-pagination span').textContent,
            hasDetails: !!document.querySelector('.analysis-current-state'),
            hasTimeline: !!document.querySelector('.analysis-step.manual'),
            signedOut: !!document.querySelector('.auth-login-gate'),
            fits: main.scrollWidth <= main.clientWidth && side.scrollWidth <= side.clientWidth,
          };
        }, { alertSelector });
        assert.ok(state.main.includes(message) && state.side.includes(message), `${locale} ${scenario}: same cause in both panes`);
        assert.doesNotMatch(state.main + state.side, /private-fixture-error|AUTH_REFRESH_|AUTH_RECHECK_REQUIRED/);
        assert.ok(state.hasDetails && state.hasTimeline && state.fits, `${locale} ${scenario}: preserve readable cached content`);
        assert.equal(state.signedOut, false);
        assert.equal(state.page, pagination);
        const expired = scenario === 'expired';
        assert.equal(state.actions[0], expired ? english ? 'Sign in again' : '重新登录' : english ? 'Retry' : '重试');
        assert.equal(state.actions.length, scenario === 'unknown' ? 2 : 1);
        await capture(locale, scenario);

        if (scenario === 'unknown') {
          await page.click(`${alertSelector} button >> nth=1`);
          await page.waitForSelector('dialog.feedback-dialog[open]');
          assert.equal(await page.evaluate(() => window.__E2E__.feedbackSubmits), 0);
          await page.click('.feedback-dialog .feedback-close');
        }
        if (expired) {
          assert.equal(await page.evaluate(() => Boolean(document.querySelector('.auth-login-gate'))), false);
          await page.evaluate(() => {
            window.__E2E__.authStatus = { authenticated: false, unavailable: false, error: '' };
          });
          await page.click(`${alertSelector} button`);
          await page.waitForFunction(copy => document.querySelector('.auth-login-gate [role="alert"]')?.textContent === copy, message);
          await capture(locale, 'sign-in-again');
          continue;
        }
        await page.evaluate(() => {
          const fixture = window.__E2E__;
          fixture.refreshFailure = '';
          fixture.authStatus = { authenticated: true, unavailable: false, error: '' };
          fixture.analysisNotes[51][0].content = 'Reloaded timeline';
        });
        await page.click(`${alertSelector} button >> nth=0`);
        await page.waitForFunction(() => !document.querySelector('.analysis-main [role="alert"]') &&
          document.querySelector('.analysis-step.manual')?.textContent.includes('Reloaded timeline') &&
          !document.querySelector('.analysis-refresh').disabled);
        assert.equal(await page.evaluate(() => document.querySelector('.event-pagination span').textContent), pagination);
        if (scenario === 'network') await capture(locale, 'recovered');
      }
      assert.deepEqual(await page.evaluate(() => window.__E2E__.errors), []);

      // The background heartbeat can also discover expiry before any page asks.
      await page.goto(`${base}/scripts/connectors-e2e.html?auth-refresh&backup-disabled${english ? '&english' : ''}`);
      await page.waitForFunction(() => !document.querySelector('.auth-checking') &&
        window.__E2E__?.calls.some(call => call.command === 'devify_device_register'));
      await page.evaluate(() => {
        const bridge = window.__TAURI_INTERNALS__;
        const invoke = bridge.invoke;
        window.__E2E__.authStatus = { authenticated: false, unavailable: false, error: 'AUTH_SESSION_EXPIRED: fixture-only' };
        bridge.invoke = (command, args) => command === 'devify_device_register'
          ? Promise.reject('AUTH_SESSION_EXPIRED: fixture-only')
          : invoke(command, args);
        window.dispatchEvent(new Event('focus'));
      });
      await page.waitForSelector('.auth-login-gate');
      assert.equal(await page.evaluate(() => document.querySelector('.auth-login-gate [role="alert"]')?.textContent),
        english ? 'Your session expired. Sign in again.' : '登录已失效，请重新登录。');
      await capture(locale, 'heartbeat-expired');
      console.log(`${locale}: ${cases.length} renewal cases, cache preservation, feedback, retry and verified expiry`);
    }
  } finally {
    await page.cdp('Emulation.clearDeviceMetricsOverride');
  }
}
