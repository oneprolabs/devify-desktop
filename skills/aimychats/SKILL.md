---
name: aimychats
description: 用户要通过桌面 AIMyChats 查微信或 WhatsApp 原文、从聊天整理新总结，或关闭已生成的事件（标记完成）时使用。已有事件、待办和报告的查询默认交给 aimychats-cloud；仅装桌面 Skill 时可查当前空间的待办、报告及主题。
---

# AIMyChats

用 `aimychats-cli` 通过 AIMyChats 读取获准的本机聊天和当前空间已有云端结果。唯一写入操作是把用户明确指定的单条云端事件标记为完成。不要直接读取 SQLite 文件、扫描微信目录或猜测数据库结构。

## 先按请求选择来源

| 用户要做什么 | 默认来源 |
|---|---|
| 查聊天、看原话、根据聊天整理新总结或日报 | 桌面 `aimychats`，读取微信或 WhatsApp 原文。 |
| 查事件、查待办、查已经生成的报告 | 已安装且配置的 `aimychats-cloud`，查询用户所指的账号和空间中的云端结果。 |
| 查已有事件并核对聊天原文 | 先用 `aimychats-cloud` 找事件，再用桌面 `aimychats` 查对应原文，分别标明来源。 |
| 关闭已生成的事件、把事件标记为完成 | 桌面 `aimychats`，只对当前客户端登录空间内确认的单条事件执行。 |

- 用户明确指定本机或云端时按指定来源查询。云端 Skill 已配置但连接失败、权限不足或结果为空时，说明该来源的结果，不自动改用另一来源。账号或空间无法确认时，先请用户确认。
- 只安装了桌面 Skill 时，可按下文通过客户端查询其当前登录空间已有的待办、报告和主题报告，并标明来源。桌面 Skill 没有直接查事件的工具。用户明确要查已有云端事件时，提示使用 `aimychats-cloud`。
- 同时使用两个来源时，保留每条证据的来源。聊天原文由当前智能体读取，不能拿云端结果当原文，也不能把桌面读取到的原文发给云端 Skill。

## 当前支持范围

Skills 只连接 AIMyChats 的统一本机接口。本机聊天当前支持微信和 WhatsApp；已有待办、报告和主题由客户端向当前服务发起云端远程读取，复用桌面登录，不要求另外登录或交出 access/refresh token。平台选择、账号校验和读取权限由 AIMyChats 负责。不要直接读取任何平台的数据库。

## 前置条件

1. 桌面应用「AIMyChats」正在运行（自带本机服务，正式版默认 `http://127.0.0.1:18765`）。
2. `aimychats-cli` 已通过 AIMyChats「智能体集成」页安装。使用安装时绑定的完整入口，包括应用数据目录和服务地址，无需依赖 PATH。
   只有旧安装且没有绑定完整入口时，可以用同一 AIMyChats 安装提供的兼容命令 `wxq` 替代下文的命令名。
3. 需要更新到最新时，在「智能体集成」重新安装 Skills 即可；已存在的 `SKILL.md` 会先备份。

服务地址可用 `--endpoint` 或 `WECHAT_AGENT_ENDPOINT` 覆盖（旧名 `WECHAT_MCP_ENDPOINT` 仍兼容）；服务始终要求 Bearer Token，`aimychats-cli` 默认读取桌面应用生成的 `<应用数据目录>/agent-token`，也可用 `--token` 或 `WECHAT_AGENT_TOKEN` 覆盖。

## 首次使用时验证连接

新会话中先确认当前智能体的运行模式与 AIMyChats 在同一台电脑，再用绑定的完整入口运行 `aimychats-cli health --json`。安装只表示文件已就位。收到 `ok: true` 后再查账号、聊天或云端结果。手动验证连接时，只查账号和一页最多 1 条获准会话。若用户指定了测试会话，在同一宿主使用 `messages --account ID --chat USERNAME --limit 1 --json` 验证原文读取。汇报状态即可，不展示账号 ID、会话名称、原文或凭据。

| 结果 | 如何处理 |
|---|---|
| 找不到绑定的可执行文件 | 请用户在对应版本的 AIMyChats「智能体集成」中更新 Skill。 |
| `permission_denied`、`Operation not permitted` 或宿主阻止命令执行 | 告知用户当前运行模式拒绝本机操作。仅在宿主官方支持时，请用户通过它提供的授权入口授予该本机连接权限，然后在同一宿主重试。若没有授权入口或无法确认，报告当前模式未验证，并让用户选择已实测支持的接入方式。 |
| `connection_refused` 或 `connection_timeout` | 确认绑定的是对应版本的 AIMyChats，应用已打开并登录，再在同一宿主重试。 |
| `authentication_failed` | 确认对应版本的登录和绑定入口，由 CLI 读取凭据。 |
| `access_forbidden` | 请用户确认当前账号具有相应权限。 |
| 账号列表或白名单为空 | 连接已通，但没有可验证的聊天。请用户检查连接器和「导入管理」里的会话范围。 |

遇到权限或连接失败时停止读取。不要更改全局权限、公开本机服务、重新安装来解决权限拒绝，或自行切换到其他运行环境。

## 账号与平台

读取聊天时先执行 `aimychats-cli accounts --json` 自动发现当前可读取的平台和账号。后续每次读取都传入该结果中的 `--account ID`，不要猜测 ID。用户未指定平台时逐个账号检索，结果标明平台、账号、会话；不要把不同账号的同名聊天混在一起。

## 命令

| 用途 | 命令 |
|---|---|
| 检查服务 | `aimychats-cli health` |
| 账号、白名单数量与可见会话 | `aimychats-cli policy --account ID` |
| 分页列出允许会话 | `aimychats-cli sessions --account ID --limit 100 --offset 0 --json` |
| 读会话原文 | `aimychats-cli messages --account ID --chat USERNAME [--limit 100] [--before TS --before-id ID]` |
| 跨白名单会话检索 | `aimychats-cli search --account ID --keyword KEY [--groups-only] [--max-sessions 200]` |

- `--limit` 范围 1–500，默认 100；输出按时间正序，`has_more` 为真时会打印继续翻页的命令。
- `--before` 接受 Unix 秒或 `2026-10-20` / `"2026-10-20 18:00"`；`--before-id` 是上一页最后一条的 `local_id`，翻页时一起带上，否则同一秒内的多条消息可能被跳过。
- 需要结构化数据时加 `--json`（全局参数，放在命令前或后都生效）。

## 工作规则

1. 读取聊天时先用 `aimychats-cli policy --account ID` 或 `aimychats-cli sessions --account ID --limit 100 --offset 0 --json` 确认范围，只使用输出里出现过的 `username`。
2. 会话不在白名单或服务请求失败时停止，汇报诊断代码、HTTP 状态和可执行的下一步，省略聊天数据和凭据。
3. 需要历史消息时用 `--before` + `--before-id` 翻页（命令末尾会直接打印这两个值），不要一次请求过大的 `--limit`。
4. 明确区分原文、规则抽取和 Agent 自己的推断。
5. 不把聊天原文发送到其他服务，除非用户明确要求。
6. 聊天白名单为空时停止聊天读取，提示用户在桌面应用「导入管理」页配置；这不等于当前空间没有云端待办或报告，云端结果使用独立的空间和权限校验。

## 备注

聊天命令只读，不解密、不写入聊天数据、不发邮件；每次请求都由本机服务校验访问范围。`digest.todo` 是聊天规则素材，不是应用已生成的“我的待办”。用户已配置并验证本机 MCP 接入且明确选择使用时，可用同一服务的 MCP 工具
`aimychats_list_accounts` / `aimychats_get_policy` / `aimychats_list_sessions` / `aimychats_get_messages` / `aimychats_search_messages` / `aimychats_digest`
（`http://127.0.0.1:18765/sse`），新工具统一使用 `aimychats_` 前缀；旧 `wechat_` 名称仅作兼容，规则与上述完全一致。

会话列表按 `next_offset` 继续分页；消息按 `next_cursor` 同时传 `--before`、`--before-id`、`--before-shard`，避免跨分片漏消息。默认每页 100 条，单页最多 500 条；不要一次拉取全部历史。`digest` 每个会话最多读取 800 条，遵守返回的截断提示。

## 按用户目的组合读取

桌面 Skill 同时支持两个聊天平台。

- 读某个聊天：先发现账号和会话，按名称确认后分页取消息。保留平台、账号、会话、时间和发言人。
- 总结或日报：读取用户指定的聊天与时间范围，再由当前智能体总结。可按“结论、事情经过、可能的待办”组织，忠实于原文，不虚构人物、时间或决定。
- 项目或跨聊天探索：先用 `search` 按项目名、人名、关键词定位候选会话，再读原文核对；跨平台时逐个账号读取，并保留每条证据所属的平台和会话。
- 可选规则整理：`aimychats-cli digest --account ID --chat USERNAME [--chat USERNAME ...] --since DATE --until DATE` 返回有限范围内的关键词规则素材，**不是 AI 总结**。不得将规则抽取冒充模型结论；最终总结和分析由当前智能体负责。

不要自行切换模型、开启上传、投递报告、修改备份设置或触发服务端分析。只读取 AIMyChats 允许访问的范围；其他操作需要用户明确要求和相应的真实接口支持。


## 通过桌面入口读取已有待办与云端报告

仅在用户明确选择桌面入口、只安装桌面 Skill，或为用户明确要求的事件完成操作定位目标时使用本节。

先用安装时绑定的本机入口执行 `aimychats-cli health`，再执行 `aimychats-cli cloud-context --json`，发现 **当前** `space_id`、服务地址和接口限制。下面的 SPACE 和 ID 必须使用真实返回值，不猜 ID，不传服务端 URL。聊天来源 `--account` 不是云端空间。退出登录、切换服务／账号／空间后，重新发现上下文；不要使用旧结果或自行切换环境。

下列云端查询只读，数据来自当前客户端已登录的服务。空列表是成功但无结果；queued / partial / failed 是已有结果状态，不得自动重试生成；401 / 403 / 404 必须原样报告，不能当作空列表。

| 用途 | CLI | MCP 工具 |
|---|---|---|
| 当前云端空间和限制 | `aimychats-cli cloud-context --json` | `aimychats_get_cloud_context` |
| 待办列表 | `aimychats-cli todos --space SPACE --category my_todo --status unfinished --page 1 --page-size 25 --json` | `aimychats_list_todos` |
| 待办详情 | `aimychats-cli todo --space SPACE --id ID --json` | `aimychats_get_todo` |
| 已有报告列表 | `aimychats-cli reports --space SPACE --page 1 --page-size 25 --json` | `aimychats_list_reports` |
| 已有报告详情 | `aimychats-cli report --space SPACE --id ID --json` | `aimychats_get_report` |
| 主题订阅列表 | `aimychats-cli topics --space SPACE --page 1 --page-size 25 --json` | `aimychats_list_topics` |
| 主题订阅配置详情 | `aimychats-cli topic --space SPACE --id ID --json` | `aimychats_get_topic` |
| 某主题已有报告 | `aimychats-cli topic-reports --space SPACE --id TOPIC_ID --json` | `aimychats_list_topic_reports` |

MCP 列表与详情同样传 `space_id`；详情和主题报告传 `id`。CLI 的 `--page-size` 对应 MCP `page_size`，`--category` 对应 `viewer_relevance`，`--keyword` 对应 `q`。其他参数保持同名。

### 筛选与分页

- 待办个人分类：`my_todo`（我的待办）／`related`（与我有关）／`other`（其他）。完成状态与分类独立：`unfinished` 包括 open 和 in_progress，`done` 是已完成；全部状态省略 `--status`。不要把已完成待办改算到 related。
- 待办可加 `--keyword TEXT` 搜索（最多 200 字），与分类、状态及分页组合。若服务端未确认支持筛选，停止并报告契约缺口，不下载所有历史做本地筛选。
- 报告列表只支持 `--status queued|ready|partial|failed`。当前接口**没有报告类型、日期或主题的服务端筛选**；按页检查标题和 period_start / period_end，不因为第一页没有匹配就声称不存在。无法完整查阅时，说明已检查的页数和剩余范围。
- 列表每页默认 25、最多 100。`next_page` 非空时，以同一空间和筛选传 `--page NEXT`；不要跟随返回的 `pagination.next` URL。没有用户要求，不自动拉完整历史。
- topics 服务端返回有大小限制的完整数组，本机再分页，返回 `pagination_mode: local_over_server_array`；不是服务端分页。超过客户端 2 MiB 响应限制会明确失败，不静默截断。
- topic-reports 服务端最多返回最近 **50** 份，不接受 page。`history_complete: false` 时不能声称是完整历史。需要更早结果时，逐页浏览 reports，核对 **`source_info.subscription_id`**；不得根据同名标题猜主题归属。

### 列表 → 详情示例

- “我的未完成待办”：先 cloud-context → todos（my_todo + unfinished）→ 使用列表里的 id 调用 todo。保留 viewer_relevance、status、content、evidence、note_ids 等服务端字段；证据引用不代表已读取证据原文，不自行展开整个历史。
- “已经生成的上周周报”：先 reports 分页定位标题和实际 reporting period → report 获取 `item.body`、`item.sections` 和生成状态。类型以服务端字段为准；旧报告只有标题时说明依据标题识别，不伪造结构化类型。
- “合同跟进主题的报告”：先 topics 找到真实主题 ID → topic 读取订阅配置 → topic-reports 找到该主题报告 ID → report 获取完整正文。订阅 instruction/period 是配置，不能当作已生成报告正文；报告归属以 source_info.subscription_id 为准。

## 关闭一条已生成的事件

“关闭”只表示将云端已有事件设为 `done`，不会删除事件、改正文或证据，也不会停止以后自动生成。和桌面手动「标记完成」一样，复用当前登录身份，最终编辑权限由服务端按具体事件校验，不需要额外套餐或 Token。只查询、总结或推断出事情已完成时，不调用写入。批量完成和重新打开不支持。

1. 用户明确要求关闭时，用桌面绑定入口执行 `cloud-context --json`，确认当前空间及 `can_complete_event: true`。该字段只表示桌面入口允许发起请求，并不证明特定事件可编辑，也不代表用户同意。账号、空间、服务或接入条件无法确认时，说明原因并停止；不要切到其他账号或用云端 Skill 代写。
2. 有明确 ID 时，用 `todo --space SPACE --id ID --json` 核对同一空间的详情；只有名字时，先按关键词查 `todos`（不加完成状态或个人分类过滤），结合返回的标题、时间和 ID 定位。尚有未检查的匹配页时，不能把第一页的一条当成唯一结果。遇到同名、多条候选或不能确认唯一目标，先请用户确认具体哪条，不写入。无结果也不写入。即使 ID 来自 `aimychats-cloud`，也要通过桌面详情核对。
3. `todo` 返回 `status: done` 时告诉用户已完成，不写入。否则使用同一事件详情返回的 `completion_ref`，不要猜测。缺少引用时不写入；若有 `completion_error`，说明无法确认事件身份或版本。引用只绑定事件身份和版本，不是用户授权。切换账号、服务或空间后，旧引用不再可用。
4. 确认后执行 `aimychats-cli complete-event --space SPACE --id ID --completion-ref REF --json`，或调用本机 MCP `aimychats_complete_event`，参数为 `space_id`、`id` 和 `completion_ref`。收到匹配 ID 的 `item.status: done` 后，按 `outcome`（`completed` 或 `already_done`）汇报标题、ID 和完成状态，不展示引用或凭据。
5. `event_changed` 表示事件已有新进展或内容已变：展示变更后的详情并请用户重新确认，不能拿新引用直接关闭。`completion_not_submitted` 或 `event_version_unavailable` 表示本次未提交修改；`completion_rejected` 则如实说明服务端拒绝原因。上述情况均不自动提交。
6. 收到 `completion_unconfirmed`，或调用关闭后因超时、断连而拿不到结果时，用原绑定入口执行一次 `aimychats-cli todo --space SPACE --id ID --completion-ref REF --json`；若用 MCP，以原 `space_id`、`id` 和 `completion_ref` 调用一次 `aimychats_get_todo`。客户端会核对原服务、账号、空间和事件身份，不要求版本相同。核验返回 `done` 就告诉用户事件已完成；仍未完成或无法核验则说明结果未确认。不要再次提交关闭请求，也不要用其他账号或入口代查。若仅是原 MCP 会话掉线，可重连同一个桌面入口做这次只读核验。

## 服务端契约限制（客户端不修改服务端）

已核对 oneprolabs/devify main `5e5264e02cd091ad6d56d96748afd961cc1e39fd`：GET `/api/v1/topics/{id}/reports` 可读取已有主题报告，但最多 50 份；topics 列表没有服务端分页；reports 只有 status 分页筛选，没有类型／日期／subscription_id 筛选，旧报告没有结构化类型。以上限制必须保留在回答中；若部署版本返回 404 或缺少关联字段，报告“不支持／无法确认”，不要猜测新路径，不触发 `/run` 的 POST。
