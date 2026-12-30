# Connector browser E2E

Start Vite (`npm run dev -- --host 127.0.0.1 --port 1420`), then use an owned Ego Browser task space:

```js
const task = await taskSpace('Connector E2E');
const { runConnectorE2E } = await import('file:///absolute/repository/path/scripts/test-connectors-e2e.browser.mjs');
console.log(await runConnectorE2E(task));
```

After observing successful results, finish the task space in a separate browser invocation.

The fixture renders the production `PrototypeShell`, connector catalogue, WeChat and WhatsApp wizards, import selection, backup schedule and completion page. IPC is a strict in-memory test double: unknown commands fail the test, saves enforce revisions, and save conflicts/delays can be injected. It never reads credentials, touches real chat databases, changes system permissions/signatures, or uploads messages. It is a development-only entry point, absent from the production Vite entry graph.

`runWechatBackupKeyRecoveryUiE2E(task, base)` covers the task-page repair action, its account scope, and retaining the recovery flow until the backup read succeeds.

`runChatRefreshUiE2E(task, 'http://127.0.0.1:1420')` exercises the visible refresh button: a stale key on a message shard despite a usable cache, reimport for the same account without resetting setup, sync rejection, refresh of the open chat, and a WhatsApp refresh without WeChat decryption.

`runWechatRestartUiE2E(task, base)` advances the chat poll with backup disabled. It checks that a temporarily unavailable WeChat account leaves history visible, a newer cached snapshot appears without a click, unchanged snapshots skip reload, and a late result is ignored after switching platforms.

Use `runChatMessageRetryUiE2E(task, base)` to verify a failed read keeps the visible messages and a successful retry dismisses the error. Use `runChatRefreshPagingUiE2E(task, base)` to check that late pages cannot leave a gap after refresh, and that a successful older-page retry clears only the pagination error.

`runChatSessionSwitchUiE2E(task, base)` checks WeChat and WhatsApp conversation switches with delayed first pages, cached returns, late history and image reads, and a failed first read with a retry in place.

`runChatLatestPageCacheUiE2E(task, base)` loads two older pages, switches away and back, then holds and rejects the first-page request to verify that the reader keeps only the newest cached page visible with retry available.

`runChatVoiceSwitchUiE2E(task, base)` uses simulated audio to check that switching chats pauses playback and discards late voice requests without blocking the next chat or interrupting playback on a same-chat refresh.

Covered paths:

- WeChat: system checks, explicit permission retry without focus polling, preparation/login/authorization/logout/capture sequence, selection across pages, individual and bulk initial ranges, seven-day defaults, schedule save acknowledgement and completion, and the official-WeChat open request.
- WhatsApp: system checks, activation, simultaneous private/group selection, range persistence and completion; no WeChat key/capture operations.
- Schedule: the wizard initially confirms the shared schedule, explicit edits wait for save acknowledgement, keeping the current schedule does not rewrite it for another platform, runtime pause/resume uses one shared control, save conflicts block editing, explicit reload restores the confirmed revision, and unsupported email is hidden.

These are browser UI end-to-end tests with an IPC boundary, not live macOS authorization, debugger attachment, real account login or server-upload tests. Run `cargo test --manifest-path src-tauri/Cargo.toml --lib` and `npm run test:frontend` (Node 22.15+; includes the existing regression scripts) alongside them. Real permission restart, key capture and account-specific database compatibility still need a signed-client hardware acceptance run; do not report the isolated fixture as that acceptance.

Post-merge checks also cover the upstream untrusted-signature import path and English navigation, backup schedule and history-range controls.

`runLoginRecoveryE2E(task)` from the same module exercises a delayed auth-status response: the retry view remains mounted, duplicate online events share one in-flight check, returning to login invalidates the old response, and recovering a saved session does not cancel its credentials.

`runAuthRefreshE2E(task, base, absoluteScreenshotDirectory)` from `test-auth-refresh.browser.mjs` tests the Chinese and English to-do renewal errors, including a business 401 whose follow-up check cannot reach the sign-in service. It checks that cached content and pagination stay in place, retry clears the alert, and confirmed expiry offers sign-in. This is simulated IPC; native TLS and live Clash routing are separate checks.

`runStartupLanguageE2E(task, base)` holds the settings read to catch a first-render flash, confirms that only an explicit interface-language selection is persisted, and verifies that following the system clears a saved override.

`runLoginUiE2E(task)` checks the V7 login surface: password validation, pending and failed requests, browser wait/cancel/open errors, registration and password-recovery URLs, keyboard submission and focus, first-use server setup, English copy, and the 940×640 minimum window. Browser/password IPC is simulated; this does not validate the live authorization callback lifecycle. Preview with `/scripts/connectors-e2e.html?anonymous` without signing out the installed client; append `&no-server` or `&english` for the other states.

`runLoginCopyE2E(task, base)` checks the Chinese and English recovery messages for a saved sign-in check, an incomplete or rejected browser callback, a browser timeout, and a failed device heartbeat that recovers without signing out.

For #208, `runLargeScopeUi(task, base)` and `runLargeWorkbenchUi(task, base)` in
`test-large-scope.browser.mjs` cover filtered versus account-wide selection,
Chinese and English labels, visible row limits and both platforms after offset
1000. The 30,000-chat selection uses an isolated catalog, not a live account.
`python3 scripts/measure-large-backup.py` measures the candidate SQL access
shapes separately; it does not open a user's chat database.
