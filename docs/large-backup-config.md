# Large desktop backup scope (#208 / server #221)

The chooser and local progress store have no per-account conversation count limit.
Choosing all uses the current account's complete candidate catalog, irrespective of
filters; filtered controls and the page checkbox are narrower. Catalog reads contain
only session metadata, not message history. A missing candidate does not delete an
existing choice or range. An empty whitelist authorizes nothing. The chat workbench
keeps an account-scoped roster token while fetching at most 100 rows per request.
New activity updates row presentation without changing the roster's offsets. A lost
or invalidated token requires a fresh list read. The roster is not a message snapshot.

The user-editable SQLite settings and the durable outbox are distinct from the last
confirmed, completed configuration. The uploader uses the intersection of confirmed
and still-selected sessions, with matching initial ranges, while a selection-only
edit is pending. Schedule or attachment policy changes remain gated. Local removal
blocks new sends and completion steps for a mixed batch. The existing #198 flow
checks the remote phase, cancels only pre-parse batches, and reconciles already
submitted ones without attributing unconfirmed progress. Bytes already sent cannot
be recalled. Progress and job identity continue to be committed together.

## Server status and contract proposal (not deployed/verified)

At implementation, server main `d675a6e` still limits v1 to 1,000 usernames and a
2 MiB JSON body. #221 had no published wire contract or implementation. Do not
advertise the capability until the server implementation and proxy limits are
verified. The client does **not** infer support from the installed server version
or from a successful small save. With no explicit compatible capability, large
edits show the upgrade/reduce-scope message; the previous settings stay in force.
Small edits still send the existing full v1 `PUT /api/v1/spaces/{space}/desktop/sync-config`. The client discovers capability before sending, freezes the protocol and base revision, includes the optional `base_revision` for a capable server, and falls back to unversioned v1 only when the route is explicitly unsupported
and the target has no evidence of a protected write. A protection marker persists
before sending a large or staged mutation and survives shrinking to a small
selection; a supported server's `requires_revision` flag is recognized as well.
The server still must protect older executables, which cannot know this marker.
Local revocation is persisted before network checks; unconfirmed additions never
enter the upload intersection. A full 128-entry outbox does not prevent local
revocation: a source may retain one latest restrictive intent, coalescing unsent
ones while preserving possibly-sent inline mutations and unrelated owners.

Proposed server contract under that path (all routes require an authenticated user,
active device, scoped space permission and exact platform/source account):

| Request | Required behavior |
| --- | --- |
| `GET /capabilities?device_id=…&platform=…&source_account_id=…` | Return `protocol: "desktop-sync-config/staged-v1"`, `unlimited_usernames: true`, current target `config_revision`, `inline_bytes` and `part_bytes` (effective UTF-8 HTTP body limits). Optional `staging_bytes`, `max_parts`, `max_uploads`, `ttl_seconds`, and `requires_revision` advertise temporary budgets and sticky target protection. A qualifying inline edit uses the existing full v1 PUT with top-level `base_revision`. A target that has accepted a large configuration requires versioned writes thereafter. |
| `GET /uploads/{mutation_id}` | Return `404` for a never-created upload, or `upload_id`, `base_revision`, `sha256`, `received` (map of zero-based part number to digest). Return the final receipt after a commit, including after a lost response. |
| `PUT /uploads/{mutation_id}` | Start or replay the identical immutable manifest: `header_json`, `base_revision`, `parts`, `sha256`. Reject conflicting manifest or target revision. |
| `PUT /uploads/{mutation_id}/parts/{index}` | Accept `{"sha256":…, "sessions":[{"username":…, "range":…}, …]}`. The hash covers exact UTF-8 bytes of the `sessions` array. Return `upload_id`, `index`, `sha256`. Accept identical replays; reject conflicting content. |
| `DELETE /uploads/{mutation_id}` | Cancel an abandoned stage idempotently; return a cancellation marker or an already-committed receipt without activating it locally. |
| `POST /uploads/{mutation_id}/commit` | `{"sha256":…}`. Atomically validate every part and authorization, then compare-and-swap the exact scoped target. Return the ordinary v1 receipt plus the manifest `sha256` and `config_revision`. A recovered receipt is compared with a current capability read before it is treated as active. No staging state may be visible as effective settings. |

Upload routes use the same query scope as capabilities. The string `header_json`
is the compact v1 envelope excluding `payload.usernames` and `payload.initial_ranges`;
`range: null` means no explicit range. The manifest hash covers `header_json`, one
LF, then part digests (64 lowercase ASCII characters each) in numeric order. The
client counts real encoded bytes including metadata, never exceeds 2 MiB, reuses the
frozen mutation ID and base version after restart, and only sends unacknowledged parts.
`409` with `VERSION_CONFLICT`, `PART_CONFLICT`, or `UPLOAD_EXPIRED` requires explicit
review and another save; incomplete or ambiguous results never activate the draft.
The server must keep final receipts beyond staging expiry and make an abandoned,
expired operation incapable of committing. It must bound staging bytes and concurrent
sessions and garbage-collect abandoned staging. Server-side cancel/expiry and
cross-client version arbitration require joint acceptance before enabling this capability.

The client checks encoded total staging bytes (manifest plus parts) and number of
parts when advertised. HTTP 413 `BODY_LIMIT` and `CONFIG_TOO_LARGE` are permanent
capacity errors; HTTP 429 `UPLOAD_LIMIT` is a temporary staging quota and follows
`Retry-After` (the older 413 `UPLOAD_LIMIT` response is also treated as temporary).
Scheduled upload admission 429 similarly persists the server's delay, with
bounded jitter, and retries the same durable archive/mutation. Incomplete or
transiently failed stages are not cancelled merely for failing. Explicitly
superseded or terminal staged IDs are queued durably for cancellation with
their original owner before a replacement stage starts. A lost cancellation
response is reconciled on the next attempt; a 404 on a service whose capability
route is missing does not prove the stage was removed. No old receipt can
activate a superseded client configuration.

## Rollback and testing

Keep `client-tasks.sqlite`, its transactional state, and `app-settings.json` intact.
Disable automatic backup and retain the newer client for reading large settings;
do not use an older settings writer to reduce or resave the whitelist. Service
rollback must not truncate completed large configurations or make partial uploads
active. The implementation does not migrate stored chats, credentials or CLI data.

`npm run build`, `npm run test:frontend`, the serial native regression in
[development.md](development.md), and `runLargeScopeUi` through the browser IPC
fixture exercise different boundaries. The staged protocol tests use a loopback
stub, not a server deployment. A signed Dev smoke check is separate from a full
real-source/real-server verification. Never run a performance or migration fixture
against the installed app's data or send synthetic or existing personal history to
a live server merely for acceptance.

## P1: prioritization and performance evidence

This section records the original P1 baseline (`ae70a4d`). The follow-up
changes the restart hints, pending overview, roster cache, and checkpoint
storage. See [#208 follow-up](issue-208-followup.md) for the current behavior
and acceptance boundaries. The server contract above is unchanged.

Normal scheduled runs check the source revision first, then read a session-only
projection when it changes. WeChat reuses its guarded snapshot refresh, combining
available last-message row ID, time, unread indicator and a bounded preview
fingerprint; WhatsApp uses database/WAL file metadata and its Core Data last-message
row ID/date with the same change detection. The projection is a **hint**, never
upload coverage. The two readers do not rely on a clock or notification as proof
that a message was uploaded. The regular schedule and wake follow-up still apply.

At most three incremental turns precede a waiting history turn. The original
8-conversation/approximately 200-message batch and single upload executor remain.
First history keeps its frozen end and partial position; recent increments in other
selected conversations can go first. A timed, paged full check resumes from the
saved scan position when due (daily under a normal interval schedule); the existing
older-history repair remains the fallback for inserts behind a cursor or a missing
or identical session hint. A missing/unreadable summary does not suppress the
previous full check. Under local read pressure or high Unix load, the coordinator
gives history more time between batches. Failures use the existing bounded backoff
with jitter. It does not create a new parallel reader or change the backup window.

The coordinator caches the allowed/confirmed intersection by source owner and
settings/confirmation revision. Only the selected batch's checkpoints are compared
when committing its plan. Background-only changes skip the legacy JSON mirror and
no longer build full JSON trees to decide whether user settings changed. The
SQLite state and upload transaction are still authoritative; **this change does
not migrate cursors to per-conversation rows**. The chat workbench refreshes the
head of large loaded lists and bounds deep badge requests to a window and the
latest loaded tail. Pending counts for large lists include checked rows only.

`python3 scripts/measure-large-backup.py` compares the SQL access shapes in an
isolated synthetic SQLite fixture: seven samples on the same Mac (`Mac16,1`, 10
logical CPUs, 16 GiB). It holds message content, indexes and same-second arrivals
constant and verifies exactly the same new message IDs and synthetic text. The
P95 of seven cases is the maximum. These are not process or cloud upload latencies.

| Selected / active | Deep conversations, full → priority | SQL wall P50/P95, full → priority | SQL CPU P50, full → priority | Unchanged SQL P50/P95 |
| --- | ---: | ---: | ---: | ---: |
| 1,000 / 100 | 1,000 → 100 | 30.87/43.87 → 3.69/4.14 ms | 28.33 → 3.67 ms | 0.46/0.50 ms |
| 10,000 / 100 | 10,000 → 100 | 306.76/342.93 → 8.59/11.28 ms | 278.38 → 8.37 ms | 5.12/5.22 ms |
| 30,000 / 300 | 30,000 → 300 | 965.72/1209.97 → 29.15/48.35 ms | 833.25 → 25.73 ms | 17.61/21.21 ms |

Peak RSS for the entire benchmark process (both strategies in one run) was
21,676,032 bytes. `/usr/bin/time -l` reported zero block I/O operations for the
cached test and there was no network connection. This does not establish a disk
or per-strategy peak-memory improvement for the desktop app. On the browser IPC
fixture, native-independent select-all click-to-visible-count measurements were
193/77 ms (WeChat/WhatsApp, 1001) and 137/133 ms (30,000). These single observations
include browser automation overhead, and are not first-screen timing targets.

Real source data, a deployed #221 service, large actual SQLite copies/WALs,
loss and retry across a real network, history convergence under sustained load,
per-strategy app RSS/disk I/O and discovery-to-ingestion P50/P95 are separate
acceptance work. Do not infer those results from the synthetic model.

### Signed macOS Dev acceptance against a loopback fixture

- Built with `npm run desktop:build:dev`, verified the `local.wechat.devifybridge.dev`
  signature, and ran the workspace bundle without installing or replacing either
  app. Used a new temporary home, temporary local Agent port and a sandbox
  allowing only loopback outbound traffic. Source databases and credentials were
  synthetic. The installed Dev process and its data were not used.
- In the actual native settings window, selected the WhatsApp import editor,
  searched for synthetic chat 1002, cleared that result, and saved the remaining
  **1001**. The UI displayed the saved notice; the mock received one config PUT,
  the native outbox emptied, and the original 1002 cursor records were retained.
- In a separate native run with **1002** selected per platform, the application
  archived and submitted one new message in both the 1001st and final conversation
  of each source. Stopped only the fixture process, inserted a second message at
  the **same second** in each conversation, then relaunched with the same
  temporary state. Both platforms advanced the corresponding cursors after
  completion; the native store still had 1002 cursors per platform. The mock
  observed four archives and eight unique messages (four per platform), zero
  out-of-scope messages, and 42 HTTP requests including startup/identity checks.
  A separate restart also confirmed already-processed pending batches without
  resending their archives.
- These checks exercise a real signed UI, native readers, persistence, scheduler,
  ZIP construction, transport and reconciliation; the storage inputs and server
  were fixtures. They do not verify a real WeChat/WhatsApp login, production data,
  network fault conditions, #221 deployment, or production index/dedup behavior.
