# Development guide

[Back to README](../README.md)

## App isolation

| | Production | Development |
|---|---|---|
| App | AIMyChats | AIMyChats Dev |
| Default service | `https://aimychats.com` | `http://192.168.8.182:7000` |
| Local Agent API | `127.0.0.1:18765` | `127.0.0.1:18766` |
| Skill | `aimychats` | `aimychats-dev` |
| URL scheme | `devify` | `devify-dev` |
| Frontend output | `dist/` | `dist-dev/` |
| Bundled CLI | `src-tauri/binaries/` | `src-tauri/binaries-dev/` |
| Production updater | Enabled | Disabled |

Each app owns its credentials, settings, keys, SQLite tasks and caches. Do not copy
production data into Dev or overwrite production Skills to test a change.

Change the saved service through **Sign in… → Connection settings → Server address →
Save and return to sign-in**. The top environment bar and login dialog show the actual
address. Connecting Dev to production affects real server data; the warning stays visible.

Browser login uses the shared temporary callback `127.0.0.1:47832/auth/callback`.
Only one app can start browser authorization at a time. A busy port does not require
closing the other app; complete or cancel its login first.

## Build and install

Run these commands from the repository root after `npm ci`:

```sh
npm run desktop:dev                 # Hot reload in AIMyChats Dev
npm run desktop:build:dev           # Signed Dev package, no installation
npm run desktop:install:dev         # Build and replace only AIMyChats Dev.app
scripts/macos-build.sh --production --no-install  # Explicit production build
```

macOS packages are written to `src-tauri/target/release/bundle/`.
Grant required macOS permissions to **AIMyChats Dev**, not the production app.
Keep the signing identity stable across rebuilds.

## Tests

```sh
npm run build
npm run test:frontend
CARGO_BUILD_JOBS=2 cargo test --manifest-path src-tauri/Cargo.toml --lib -- --test-threads=1
cargo test --manifest-path src-tauri/Cargo.toml --bin aimychats-cli --features aux-binaries -- --test-threads=1
```

Run native tests serially: credentials and identity leases are process-global.
SQLCipher pipeline integration tests need the `sqlcipher` CLI; environment-dependent
skips are not evidence that real chat reads passed.

For browser and native checks, follow [Connector E2E](../scripts/CONNECTOR_E2E.md).
Report simulated browser tests, packaged smoke checks and real server E2E separately.
Use Dev and the development service for routine testing.

See [Large backup configuration](large-backup-config.md) for #208 scope, #221
negotiation, replay and rollback.

### WeChat share import (macOS)

Build a signed **AIMyChats Dev** package. Hot reload does not install the share
extension. In WeChat, use **Multi-select → Forward individually → Other Apps →
AIMyChats Dev**. The extension writes to the variant's private inbox. Verify
cold launch, sign-in, preview, cancel, retry and re-sharing with synthetic data.

On confirmation the app sends the original text and all decoded images in a
single authenticated multipart request to `POST /api/v1/threadlines/wechat-share`.
The repeated `images` parts contain the original bytes and detected MIME types;
`text_content` preserves message order and line breaks. The content-based
`idempotency_key` is the SHA-256 of the versioned text and sorted image digests,
independent of ZIP metadata. The service uses the authenticated account and
the existing Threadline workflow; import time is not an original message time.

The client requires the receipt's source, content fingerprint, attachment count,
owner, UUID and processing state before removing the staged ZIP. The result
links to the original summary detail page. A failed or ambiguous response keeps
the ZIP for the same retry; an unsupported image or other attachment blocks
submission rather than dropping it. Only explicit 404/405 from the dedicated
endpoint triggers the older text-only JSON path. An old server cannot accept
images and shows upgrade guidance, retaining the ZIP instead.

Single share limits: 32 MiB ZIP and expanded content, 1 MiB text, 8 MiB per
image, 32 images, 8192 pixels per dimension and 32 Mi pixels. Other ZIP safety
checks remain. Images are associated with the whole share, not guessed messages.
Unreviewed shares expire after three days and are cleaned when the inbox is read.

The browser fixture simulates IPC and checks actual image decoding, image
switching, explicit submission, cancel, login, retry and old server rejection.
Native tests cover ZIP safety, decode, multipart bytes, receipt identity, and
legacy text fallback. Use a signed build and isolated test account to verify
the actual WeChat menu and server workflow (including image analysis).

### WeChat backup recovery

The scheduled backup reads message shards independently of the optional
attachment index. Missing parts are recorded by account, space, device,
conversation, message and part. A repair sends one part only after checking
the local row and cloud message key. It never advances the live cursor.
A duplicate message receipt and an accepted media item with a matching
digest are required before retiring a gap.

Before scheduling an image, file or video repair, the coordinator checks one
authorized message against the local media cache. A missing file remains
unconfirmed. No upload job is created. After at least 15 minutes the coordinator
can check the modification times of the relevant month directories. It looks up
the message again when those directories change or after seven days. A change
to an existing file may not update the directory timestamp. The weekly lookup
covers that case. Local absence does not establish expiration on WeChat.

Temporary read and decode failures back off independently, up to one day.
Rechecking the source retains those timers. An unconfirmed binding keeps
its retry action across scans and restarts. Only held attachments in the
current backup scope are released by an explicit retry. A verified receipt
clears the matching gap. Existing authorization and permission alerts
remain visible. Diagnostic events report the failure category without paths,
conversation names or message contents.

History checks use the selected conversations, saved initial ranges (seven
days if absent) and confirmed cursor time. A custom end date limits only
the initial export. If the original cursor falls after that date, the next
range starts one second after that cursor. This keeps excluded history out
of repairs. For older settings without the original cursor, the first
observed cursor is the conservative boundary. Confirmed per-message gaps
remain eligible under the same selection.

Once a full round succeeds, routine daily checks cover the last seven days.
A manual check, recovery or significant shard change requests the full
authorized range. A full pass is also due after seven days. Each round
starts with recently active conversations and rotates one page at a time.
The coordinator checks for live messages before continuing. No parallel
history worker is started.

Pages start at 100 identities and can grow to 400 (800 lookup keys).
A successful page schedules another pass after 3, 6 or 15 seconds based on
elapsed time. The lookup has a five-second timeout. A failed lookup keeps
the cursor and backs off. After an upload, the same page is checked again
against cloud keys. Unconfirmed messages keep the round incomplete and
force the next scheduled pass to check the full authorized range. Routine
checks and repairs run silently. Only failures requiring attention appear
in Tasks. No message totals are queried for display.

## Code layout

- `src/app/`: application shell and navigation.
- `src/features/`: UI and state grouped by feature.
- `src/shared/`: shared UI, API and localization helpers.
- `src-tauri/src/`: Rust commands, platform readers, Agent access and task runtime.
- `skills/`: the unified AIMyChats Skill.

See [frontend ownership](../src/README.md), [native tests](../src-tauri/src/tests/README.md)
and [AGENTS.md](../AGENTS.md) before changing code boundaries.

## macOS signing

macOS binds Full Disk Access to the app's **designated requirement**. With an ad-hoc signature
that requirement is the CDHash, which changes on every build, so the user has to re-grant access
after each rebuild. This repo signs with a local self-signed identity instead, so the requirement
uses a stable app identifier and signing certificate and survives rebuilds.

For a new development Mac without an existing signing identity, use the one-time setup below.
Reuse an existing identity on subsequent builds.

```bash
mkdir -p ~/.config/aimychats-signing && cd ~/.config/aimychats-signing
openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
  -keyout signing.key.pem -out signing.cert.pem \
  -subj "/CN=AIMyChats Local Signing" \
  -addext "keyUsage=critical,digitalSignature" \
  -addext "extendedKeyUsage=critical,codeSigning" \
  -addext "basicConstraints=critical,CA:false"

# Dedicated keychain so `codesign` never prompts (password is local and disposable).
security create-keychain -p aimychats ~/Library/Keychains/signing.keychain-db
security set-keychain-settings -lut 86400 ~/Library/Keychains/signing.keychain-db
security unlock-keychain -p aimychats ~/Library/Keychains/signing.keychain-db
security import signing.cert.pem -k ~/Library/Keychains/signing.keychain-db
security import signing.key.pem  -k ~/Library/Keychains/signing.keychain-db -T /usr/bin/codesign
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k aimychats ~/Library/Keychains/signing.keychain-db

# Trust it for code signing (one system prompt), and keep the keychain password for the build script.
security add-trusted-cert -p codeSign -k ~/Library/Keychains/login.keychain-db signing.cert.pem
printf 'aimychats' > ~/.config/aimychats-signing/keychain.pass && chmod 600 ~/.config/aimychats-signing/keychain.pass
```

`scripts/macos-build.sh` signs the app itself (nested binaries first, then the bundle), rebuilds
the DMG from the signed app, and replaces only `/Applications/AIMyChats Dev.app` by default.
Use `--production` explicitly for the production variant, and `--no-install` to leave installed apps untouched, because `codesign` only finds the private key in that keychain when it
is passed `--keychain`, which the Tauri bundler does not do. `spctl` still rejects the result since
it is not notarized by Apple — expected for a self-signed build, and only matters for downloads that
carry the quarantine attribute.

If signing starts failing with `errSecInternalComponent`, the signing keychain is locked or has lost
its partition list; recreate it with the import + `set-key-partition-list` steps above.


## 客户端反馈诊断

出现问题后可以正常操作、重试并恢复。随后在反馈里勾选「附带诊断日志」，选择覆盖故障发生时间的范围，展开预览并提交。若预览提示部分记录可能遗漏，核对故障时间和导出范围。

| 功能 | 反馈中可查看的阶段 | 依据与排查方向 |
| --- | --- | --- |
| 登录、账号、空间、设备 | 登录开始、浏览器回调、会话刷新、凭据保存、空间读取、设备注册 | 本机步骤和已有 HTTP 状态分开。刷新被拒绝时查会话状态，网络超时查连接，服务端错误按请求 ID 对账。 |
| 微信 | 账号发现、应用是否运行、钥匙状态、数据库读取、WAL、后台暂停、原密钥重试或手动更新后的恢复 | 查看 `wechat.backup_check` 的触发来源、原因和前后状态。数据库类别和 salt 是否变化以布尔值或枚举记录。 |
| WhatsApp | 连接、账号、数据库来源、主库和 WAL 副本、打开副本、消息读取 | 可区分来源缺失、权限错误和副本不可读。不会记录账号、聊天或文件路径。 |
| 自动备份、手动上传 | 调度跳过或排队、任务身份、读消息、打包、创建和核对批次、传输、提交解析、服务端结果和本地进度 | 同一上传任务用 `flow_id` 定位，关联批次用 `batch_id`。上传完成和服务端解析完成是两个记录。请求超时按 `request_id` 查服务端是否实际收到。 |
| 总结、待办、事件、报告 | 读取或生成请求、返回空列表、客户端操作结果、本机总结任务和云端任务的状态变化 | 从 `local_summary` 或 `cloud_summary` 判断生成在哪一端。服务端生成失败记录原因类别，详细原因需要服务端日志。 |
| 智能体集成、CLI、MCP | 安装入口、本机服务监听、健康检查、鉴权、只读访问范围和工具调用结果 | 客户端未收到的 CLI 启动失败需要结合智能体报错。本机接口已收到的 401 与只读范围拒绝可在诊断中区分。 |
| 更新、重启、反馈 | 检查、下载、安装或校验结果、重启请求、应用启动和反馈提交 | 下载、安装和重启分开记录。重启请求发出后查下一次应用启动。反馈请求失败可与本机保留的草稿对照。 |

每条 HTTP 请求有自己的 `request_id`，同次自动重试共享 `flow_id` 并记录尝试次数。客户端会保留近期事件和一份轮换副本，导出受 400 KiB 和 1000 行上限约束。微信检查和近期故障优先进入反馈。高频健康检查保留状态变化和累计观测次数。服务端返回的请求关联 ID 可用于继续排查，具体服务端处理过程由服务端日志提供。

进入网络连接设置或保存新的连接方式后，客户端按当前模式检测公开的桌面登录配置，不携带登录凭据，不轮询。点击「重新检测」会先丢弃旧连接池和线路记忆，已发出的请求保留原连接。检测总时限为 5 秒，成功耗时达到 2 秒时提示响应较慢。检测结果只代表当前服务的配置接口，不代表浏览器授权、上传和更新服务均可用。

自动模式访问官方服务时，近期成功的代理发生建连失败或超时会清除线路记忆，符合条件的只读请求可尝试直连（`fallback_direct`）。若记住的代理对原地址返回 502 或 504，允许重试的 GET/HEAD 请求可在原时间预算内尝试一次直连，成功后清除代理记忆。收到 `Retry-After` 时不立即重试，写请求不会因网关状态码重发。明确选择系统代理或连接自托管服务时不启用此回退。

明确使用系统代理时，允许重试的普通 GET/HEAD 请求遇到超时可在原预算内再试一次，仍使用同一代理。不会因超时重发密码、换票、续期或上传。浏览器授权页仍由浏览器控制。

Clash 在端口不变时切换节点，系统代理配置可能保持不变。配置不变时复用健康连接，不再按池龄定期换新。备用连接单独建池，仅在先取得成功响应头、代理配置未变且没有更新的连接池时接替原池。切换节点后需要立即换新时可点「重新检测」。旧请求持有原来的连接，不会主动断开上传。这个机制不会监听 Clash 的控制端口，也不保证节点切换后立刻更换出口。

普通读取有备用线路或显式匹配系统代理时，首次等待响应头 5 秒仍无结果时可以切换到第二次尝试，读取正文与重试共享 25 秒总预算。登录配置、会话验证、会话列表与消息、待办及报告等指定的无请求体 GET 等待响应头超过 1.5 秒后，可在并发名额内提前发起第二次请求。全局最多同时进行两次此类备用尝试，每次读取总共最多发两次。自动模式下，若官方服务近期优先使用代理，上述页面读取等待 400 毫秒后即可尝试直连。直连胜出后恢复直连优先，较早发出的代理请求不能覆盖这一选择。明确选择系统代理时只通过原代理新建连接（`fresh_system`）。已收到响应头后读取正文的耗时不触发并发请求。网络设置的公开检测独立计时。

检测官方服务且匹配本机无认证 HTTP 代理时，若 1.5 秒内首次检测尚未完成，客户端会用同一代理另建一条连接，检测同一个公开接口。任一路径读完并验证配置响应后才算成功，总时限仍为 5 秒。第二条连接使用 Hyper 的 CONNECT 隧道和 Rustls 证书校验，记录 `app.proxy_probe`、`tunnel_ms`、`tls_ms`、`headers_ms` 及结果。只记录已完成阶段的耗时，隧道阶段包括连接本地代理。该结果只反映第二条连接，不能据此判定第一条连接或服务端的故障原因。开启代理认证、远程代理、自托管服务或免代理规则时，保留原有 Reqwest 检测。

HTTP 诊断包含连接模式 `mode`、首选或回退线路 `route` 以及初始目标的代理匹配 `proxy`。`proxy_generation` 是进程内的编号，代理配置变化或在应用内切换连接设置后，新请求使用新的编号；不会记录代理地址或凭据。`NETWORK_CONNECT_TIMEOUT` 表示建连阶段超时；等待响应超时不等同于服务端处理慢。路由字段不证明代理已收到请求，也不表示绕过了 TUN/VPN。

浏览器登录的配置、端口绑定、打开浏览器、回调和换票共享登录编号（HTTP 行用 `browser_flow_id` 关联）。匹配当前登录的回调缺少授权码时记录 `reason=missing_code`，不消耗此次待处理授权。登录流程单独限量保留，从登录入口手动附带日志时默认取最近 24 小时。

只记录固定的阶段、故障类别、计数、耗时、必要状态和关联标识。HTTP 路径的可变片段会被替换，请求体和 URL 查询参数不会导出。反馈预览与提交使用同一份快照。
