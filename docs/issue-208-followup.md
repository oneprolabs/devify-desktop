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

- Legacy JSON and SQLite v1 stay readable. The first successful write migrates
  the SQLite store atomically. The queue, authorization, confirmed scope,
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
