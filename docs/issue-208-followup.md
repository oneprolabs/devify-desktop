# #208 follow-up: local backup and large conversation lists

The starting client commit is `ae70a4de07df3e06ca98ba49c05eb72fa8e7f7ff`
on `fix/issue-208-large-backup`, including P0 `089f7c5`. The checked
`origin/main` was `45293a53fb036a8b9a7104f14b1d546a29442775`.
The local macOS acceptance target is **AIMyChats Dev 0.1.45**. The installed
0.1.45 reference does not contain the two #208 commits. The test package for
this branch uses the release commit `eda3e58`'s version-only manifest changes
as a QA overlay. That overlay is not a release or part of the issue patch.

## Behavior and recovery

| Issue | Cause before this follow-up | Current behavior |
| --- | --- | --- |
| No-cursor restart | A cold coordinator had neither the old head nor a confirmed cursor to compare. | Unknown no-cursor chats get bounded probes. A durable owner/range-scoped empty check can suppress unchanged work, but a changed head can promote even an already queued cold chat. |
| Pending overview | Only previously loaded, visible or tail badge checks contributed to the total. | `chat_pending_sessions` returns independent account-wide counts, checked coverage and a revisioned search/page. It uses locally confirmed scope and persisted jobs; the UI indicates partial counts. |
| Roster memory | Each token could retain its own whole catalog. | Tokens share a packed immutable ID list when the scope and ordered IDs agree. Per-page previews stay live. Retained memory is budgeted to 8 MiB; rosters may spill to unlinked temporary files within a separate 64 MiB budget. Idle tokens expire after 15 minutes and oldest tokens are evicted under pressure. |
| Checkpoint writes | A one-chat cursor change also rewrote all active checkpoints embedded in the state JSON. | SQLite v2 persists active cursors and partial initial checkpoints by account and chat. Only changed rows are written, in the same transaction as settings, upload jobs and owner changes. |

### Scheduling and overview

- The empty check is not an upload cursor, proof of server coverage, or evidence
  that the source will never change. The versioned SHA-256 fingerprint includes
  the head, range and progress. A missing head is tied to the source revision.
  No preview text is stored in this table. Write an observation only after
  successfully reading the conversation and committing the planner transaction.
  A crash before writing the hint only repeats a read. Only existing server
  reconciliation commits confirmed upload positions.
- Live first, bounded initialization second, with a turn for continuing or
  verification work after at most three live batches. The existing eight-chat,
  approximately 200-message upload budgets, schedule, network backoff, and
  low-frequency verification remain in force. Identical or unreliable source
  summaries are not proof of coverage: same-position and older inserts still
  depend on boundary reads and the existing verification/repair lanes.
- The overview is a local read, not an automation trigger. It intersects
  confirming and still-selected scope, shows proven queued/processing/failed
  rows and checks at most 32 unresolved conversations per census request.
  WeChat reads positions without fetching or decoding bodies. WhatsApp limits
  its raw row checks and can resume past pages containing only non-uploadable
  records. Unknown/unreadable checks are not shown as synced. `new_messages=0`
  on an overview row means no exact message count was calculated; the UI shows
  that records are pending, not “0 messages”. `limit=0` is counts-only and actual
  pages are at most 100 rows. A different opaque revision invalidates offsets.
- `SESSION_PAGE_EXPIRED` is recoverable: the UI gets a fresh bounded prefix and
  leaves the open reader on its conversation. It does not retry the failed
  continuation forever. Account/space/policy changes do not reuse its token.

### Storage, upgrade, and rollback

- Legacy JSON and SQLite v1 stay readable. Ordinary profiles remain on v1; a profile exceeding the legacy count limit or requiring multipart staging migrates atomically to v2. Existing v2 stores never silently downgrade. The queue, authorization, confirmed scope,
  active owners and saved profiles keep their existing meanings. The v2 progress
  inventory checks row counts before a full read can establish coverage.
- Do not delete `client-tasks.sqlite`, its journal or `app-settings.json` to
  downgrade. A v1 client cannot safely open the v2 schema and fails closed.
  Keep a v2-capable executable for recovery; the JSON mirror is not authoritative
  progress. Restoring a pre-migration copy after new progress has been made is
  not a lossless rollback.
- Browsing does not hydrate progress bodies or jobs for each roster page.
  General orchestration reads still hydrate the current immutable settings
  snapshot; the authorization/outbox and saved-profile data are not converted
  into per-chat rows. This patch reduces checkpoint write amplification but
  does not make all `settings::update` reads and writes constant-size.

## Acceptance boundaries

Do not run either test binary against the installed app's home or data. The
native fixture runs a copy of a signed Dev bundle using an isolated home, a
separate local Agent port and a loopback-only sandbox. It validates actual client
reads, durable job/message identities, archives and cursor confirmations against
a synthetic service. It is not a production service or live-source test.

```sh
npm run test:frontend
npm run build:dev
CARGO_BUILD_JOBS=2 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 \
  cargo test --locked --manifest-path src-tauri/Cargo.toml -- --test-threads=1
cargo test --locked --manifest-path src-tauri/Cargo.toml --bin aimychats-cli \
  --features aux-binaries -- --test-threads=1
cargo clippy --locked --manifest-path src-tauri/Cargo.toml --all-targets
cargo fmt --manifest-path src-tauri/Cargo.toml --all -- --check
npm run desktop:build:dev
```

Browser tests in `scripts/test-{connectors-e2e,large-scope,pending-overview}.browser.mjs`
use synthetic IPC through Ego Browser. Native fixture and storage benchmark
entry points are documented in their source headers. Report the original local
0.1.45 bundle, the changed 0.1.45 bundle, and the historical `ae70a4d` benchmark
separately; they are not interchangeable.

One native storage run (unoptimized Rust test profile, seven samples per case,
different concurrent host load) observed 30,000 / 8 changed checkpoints: median
rollback journal **6.58 → 1.63 MiB**, byte-different main-file pages **1,680 → 416**,
and OS-accounted writes **13.23 → 3.38 MiB**. Median wall time **0.74 → 2.35 s**;
this run did **not** establish a latency improvement. OS write accounting is not
physical SSD traffic. The rows-per-transaction benchmark's “100” case is a
single transaction touching 100 rows, not 100 single-row updates.

The legacy full PUT, staged capability negotiation, byte limits, receipts and
owner/range gating in [the #221 client protocol](large-backup-config.md) are
unchanged. The staged server implementation, deploy/proxy byte limits and
real service acceptance are not demonstrated by the fixtures.

## Follow-up compatibility and search

- Revoking sessions or disabling backup persists the local restrictive edit even when capability discovery is unavailable. The acknowledged intersection still prevents any unconfirmed additions or changed history ranges from being sent.
- The All search creates its own bounded, account- and query-scoped roster from session metadata; it does not page through unrelated chats or change the ordinary continuation. Visible search results receive their own bounded badge reads.
- Same-scope legacy mutations cannot replace an active protected configuration; the negotiated inline path carries the frozen base revision and verifies the current active revision after a receipt. If a historical receipt is no longer active, the client asks for another explicit save.
- Ordinary v1 profiles retain inline checkpoint bodies. Large profiles remain v2 and fail closed with an old binary; use the existing pause switch and a v2-capable forward fix, keeping the SQLite/journal intact. Never truncate a large profile or restore an earlier snapshot and claim current progress is preserved.

## Background load while browsing

When the local read budget is in use or host load is high, the automatic
planner limits history and verification turns to two chats and 40 messages.
Normal turns allow eight chats and 200 messages. The live lane keeps its
normal budget and the history turn still runs. These limits cover the
automatic planner only. They do not change the user's selected scope.

The task store compares upload jobs with the previously loaded revision and
skips serialization and SQL for rows whose contents and ordinal are unchanged.
Initialization still inserts all legacy jobs. Changed jobs, removals and
progress are committed in the same transaction.

For the focused synthetic storage test, set
`AIMYCHATS_STORAGE_BENCH_FOCUSED=1` when running
`task_store::storage_bench::actual_settings_updates`. This uses 500 unchanged
completed jobs plus one changing job, eight changed checkpoints per
transaction and seven samples at each size.

| Selected chats | CPU median before / after | Wall median before / after |
| --- | ---: | ---: |
| 1,000 | 98 / 64 ms | 101 / 68 ms |
| 10,000 | 246 / 176 ms | 270 / 183 ms |
| 30,000 | 544 / 479 ms | 573 / 509 ms |

These are local storage transactions in the debug test profile. They do not
measure foreground response time. At 30,000 chats, a transaction still takes
about half a second. Whole-snapshot reads and the persisted configuration
body remain relevant costs at this size.

### Backup interval timing

The status monitor makes one coalesced early check after an automatic
submission. If the server is still processing, the regular status poll still
applies. A committed confirmation wakes the backup coordinator so queued
incremental work can proceed. The executor stays serial.

The isolated signed Dev fixture used a 60-second configured interval with
loopback parsing. One changed chat per platform confirmed in 2.4–6.2 seconds
at 1,000, 1,001, 10,000 and 30,000 selected chats per platform. At 1,001 and
10,000 selected, 100 changed chats per platform confirmed in 27.6 and 31.1
seconds respectively. At 30,000 selected and 300 changed chats per platform,
only 64 WeChat and 72 WhatsApp chats confirmed by 60 seconds. Peak sampled
main-process RSS was 972.2 MiB for that run, excluding WebKit. That case did
not pass the interval or low-load acceptance goals. Foreground input latency
and a real server deployment were not measured in these fixture runs.

### Immutable snapshot follow-up (2026-12-30)

The local task database remains authoritative. Reuse one immutable settings
snapshot for unchanged revisions (SQLite `data_version` plus file identity),
invalidate on writes/replacement, and borrow it for read-only hot paths.
Do not relax policy/identity checks, cursor durability, the eight-conversation
batch limit, or the 200-message budget.

The following **signed Dev 0.1.37** loopback tests used synthetic data,
the same Mac and matching conditions: the selected count is **per platform**,
150 changed conversations per platform (300 total), while browsing the app.

| Selected per platform | Confirmed before / after | Mean main-process CPU, first 60s before / after | Peak main-process RSS, first 60s before / after |
| --- | ---: | ---: | ---: |
| 1,001 | 39.315 / 38.828 s, 300/300 | 26.5% / 12.76% | 129.2 / 133.1 MiB |
| 10,000 | 61.103 / 41.314 s, 300/300 | 169.1% / 53.95% | 537.9 / 450.2 MiB |
| 30,000 | >150 s (288/300) / 68.485 s (300/300) | 195.2% / 145.94% | 978.5 / 1013.1 MiB |

At 30,000 per source, client confirmations at 60 seconds improved from
112/300 to 270/300. CPU peak fell from 320.5% to 213.9% (one core = 100%),
search P95 from 1,494 to 1,006 ms and open-conversation P95 from 1,318 to
557 ms. All 300 were ultimately confirmed; 38 bounded batches, no missing
or duplicate messages. The 60-second threshold was **not** met, despite
the significant improvement. Mean RSS increased from 681.1 to 855.5 MiB
in the first 60 seconds; further profiling is needed. In a separate 60-second
idle test at 30,000 per platform, no uploads were created and sampled main
RSS fell to 344 MiB at the end (peak 707.3 MiB). No persistent growth was
observed in that short interval; this is not a proof against leaks.

Current signed bundle recovery: after an actual process exit for 52 seconds,
both 1,001-session configurations were retained; all six new messages
confirmed within 2.412 seconds after restart. Lost completion response
reconciliation used the same batch and did not resend. Rust 617 passed,
six ignored; all 38 frontend regression scripts passed. Mock-IPC browser
tests exercised both platforms at 999/1,000/1,001/3,000/5,000/10,000/30,000
(14 cases) for selection, filtering, save/clear and opening the last
conversation's verified synthetic text. Native restart was not repeated
for each of the seven sizes.

These results are not production network or real source data measurements.
The latest build has not been tested at **300 active per platform** (600 total),
and current-build disk I/O/deep-scan counts were not remeasured. Actual
isolated #221 HTTP/worker acceptance is tracked in the linked server PR.
