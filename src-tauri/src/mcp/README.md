# Local Agent bridge lifecycle

`../mcp.rs` owns the existing HTTP/SSE listener, authentication, Agent tools and
access-kit endpoints. `runtime.rs` owns the desktop-managed `McpState`, service
status, single task slot, start/stop reconciliation and post-login entitlement
refresh. Command adapters live in `../commands/agents.rs`.

Startup registers one `McpState`. Login/logout, entitlement refresh, connector
settings and the existing background tick all reconcile that same state. Keep the
task lock, token, readiness timeout and shutdown channel with this owner; do not
create another listener, timer or per-command copy of the state.

The runtime currently uses the existing crate-level app-data and token helpers.
Their extraction belongs to a separately reviewed authentication/context change.
Module relocation must preserve the existing permission gates, error text,
serialized status fields and entitlement refresh timing.

## Existing cloud results (issue #91)

`cloud.rs` owns fixed GET reads for cloud context, to-do/event list/detail,
report list/detail, topic subscription list/detail and existing topic reports.
MCP `tools/call` and `GET /api/cloud/:operation` share these handlers. Local chat
reads remain in `chat.rs` and stay on the blocking pool; cloud network reads are
async. Every route still requires the app-owned local Bearer token.

Cloud reads reuse the existing desktop access-token refresh, identity generation,
current service/space/capability scope, strict HTTP client and bounded read retries.
There is no separate login, credential forwarding to the Agent, arbitrary URL
proxy, report generation or result cache. Each body is capped at
2 MiB; list pages default to 25 and are limited to 100. Detail and row `space_id`
must match the requested current space, and late identity-changing responses fail.
Errors preserve 401/403/404 rather than masquerading as empty results. Returned
pagination URLs are never fetched; consumers use `next_page` on the fixed route.

Verified against server source commit
`5e5264e02cd091ad6d56d96748afd961cc1e39fd`:

- `/spaces/{space}/events`: personal category, completion, keyword and page filters.
- `/spaces/{space}/reports`: page and status only. No cadence/date/topic filter.
- `/reports/{id}`: body, period, processing/status and full sections with sources.
- `/spaces/{space}/topics`: unpaginated array, bounded by the response-size limit,
  then locally paged with `pagination_mode: local_over_server_array`.
- `/topics/{id}/reports`: latest 50 reports; `source_info.subscription_id` is the
  association authority. This is GET, never POST to `/run`. At the cap the response
  says `history_complete: false`; older history requires explicitly paging the
  normal reports list and checking associations, not an implicit full scan.
- Old reports have no structured cadence field. Keep title/source/period metadata;
  a title-based type identification must be disclosed as such, not a server fact.

Needed server improvements, if later requested: native topic paging, paginated
per-topic report history and explicit cadence/date/subscription filters. They are
not implemented or assumed by this client change. A deployed older server may
return 404; do not invent a fallback endpoint or generate a report to compensate.

## Complete one event (issue #190)

`POST /api/cloud/event-complete` and MCP `aimychats_complete_event` share one
completion-only handler. The `completion_ref` returned by an authorized `todo`
detail binds the desktop process, credential generation, service, account,
space and event ID, plus the event UUID and reviewed version (`updated_at`,
content and progress links). It is not user consent, a login token or resource permission.
`can_complete_event` advertises request eligibility, not permission to edit a
particular event. The bridge checks current Agent access and event read access;
it does not require a separate `cloud.events.write` plan grant. Devify applies
the same per-event edit policy as for the desktop button. Legacy services
without a server entitlement snapshot keep the existing Agent read fallback only.
After rereading the event and verifying its identity, the handler returns
`already_done` without a write, or rejects a changed/unavailable version.
MCP drops the session with its SSE response stream and stops a pending write
when that stream disconnects. A disconnect after the PATCH may have been sent
produces `completion_unconfirmed`, not a replay.

The Devify route confirmed at commit `f5d4bd150a1255594cdc45ef81fafbf13fa50880`
accepts `PATCH /api/v1/events/{id}` with `{"status":"done"}` and verifies event
write permission server-side. The bridge sends no other fields and does not
replay an uncertain write. On uncertainty, pass the original `completion_ref`
to `todo` for one readback under the same login and event identity. The new
version after completion does not block readback, and readback never issues
a new write reference. Without a conditional PATCH
on the server, another update can still land between the GET and PATCH; the
client check is not atomic concurrency control.
