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
Small edits still send the existing v1 `PUT /api/v1/spaces/{space}/desktop/sync-config`.

Proposed server contract under that path (all routes require an authenticated user,
active device, scoped space permission and exact platform/source account):

| Request | Required behavior |
| --- | --- |
| `GET /capabilities?device_id=…&platform=…&source_account_id=…` | Return `protocol: "desktop-sync-config/staged-v1"`, `unlimited_usernames: true`, current target `config_revision`, `inline_bytes` and `part_bytes` (effective UTF-8 HTTP body limits). A qualifying inline edit still uses the existing full v1 PUT. |
| `GET /uploads/{mutation_id}` | Return `404` for a never-created upload, or `upload_id`, `base_revision`, `sha256`, `received` (map of zero-based part number to digest). Return the final receipt after a commit, including after a lost response. |
| `PUT /uploads/{mutation_id}` | Start or replay the identical immutable manifest: `header_json`, `base_revision`, `parts`, `sha256`. Reject conflicting manifest or target revision. |
| `PUT /uploads/{mutation_id}/parts/{index}` | Accept `{"sha256":…, "sessions":[{"username":…, "range":…}, …]}`. The hash covers exact UTF-8 bytes of the `sessions` array. Return `upload_id`, `index`, `sha256`. Accept identical replays; reject conflicting content. |
| `POST /uploads/{mutation_id}/commit` | `{"sha256":…}`. Atomically validate every part and authorization, then compare-and-swap the exact scoped target. Return the ordinary v1 receipt plus the manifest `sha256`. No staging state may be visible as effective settings. |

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
