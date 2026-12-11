# Federation Guide

<div align="center">
  <img src="assets/agentpalace-icon.png" alt="AgentPalace" width="180">
</div>

Federation lets several AgentPalace clients share one or more **remote palaces** over
an HTTP REST API. An agent talking to its local MCP server sees a single seamless
palace: reads for selected wings are transparently merged across local and remote,
and writes are routed per the wing's rule. (The `agentpalace` is federation-aware
for mining/writes; its `search`/`status`/`wake-up` read the local palace only —
see [Part 5](#part-5--federated-reads-wake-up-and-changes).)

This guide covers the whole feature end-to-end: running a server, configuring a
client, the routing model, federated and branch-aware mining, and how to exercise
it all locally for dev testing.

- For the exact config field reference, see [Config Schema](Config-Schema.md).
- For the locator storage model that federated mining relies on, see
  [Mined Storage](Mined-Storage.md).
- For every CLI flag, see [CLI Surface](CLI-Surface.md).

## Concepts

- **Remote** — a named AgentPalace server reachable over HTTP, defined in
  `federation.remotes`. Each remote has a `name`, `url`, optional bearer token,
  optional non-secret OAuth public-client settings, and timeout.
- **Route** — per wing (and for the knowledge graph), one of three modes:
  - `local` — served only from the local palace (the default).
  - `remote` — served only from the named remote.
  - `combined` — local and remote are merged on read; `write` selects which side
    new writes go to.
- **Write target** — only meaningful in `combined` mode:
  - `local` — writes go to the local palace only (default).
  - `remote` — writes go to the remote palace only.
  - `both` — **local-first dual-write**: the local write must complete
    successfully with a durable replication intent for asynchronous delivery. Remote
    failure does not roll back the local write or change the success result;
    the outcome of the remote leg is reported as a `replication` field on the
    response.
- **Wing name is the join key.** The same wing name on both sides is treated as
  one combined wing. There is no separate handshake to "link" wings — naming them
  identically is the link.
- **Rank-merge, not score-merge.** Combined search interleaves results by rank
  across origins (round-robin), because similarity scores are not comparable
  across embedding profiles. Every result is annotated with its `origin`
  (`local`, or `remote:<name>` such as `remote:demo`, the same spelling the change
  feed and wake-up use; before 0.3 drawer search used the bare remote name). Every
  result, local or remote, legacy rows included, carries `provenance` format 1
  (issue #157): who holds the copy, where the content was first filed, who filed
  it (credential and caller-asserted agent kept apart), and its cited sources. A
  remote's own provenance object is kept verbatim as `upstream`, unless it was
  translated without loss (one hop, nothing dropped), when `upstream` is `null`
  (issue #213). Provider issuer
  and subject are never returned. See [Provenance.md](Provenance.md) for the
  contract and how the client translates a remote's object.
- **Reads degrade, writes do not (except `both`).** A remote that is unreachable
  during a read is reported as a warning and skipped — the local side still
  returns. Degradation is reported twice, side by side: the legacy `warnings`
  array of human-readable strings and a machine-actionable `degradations` array
  whose entries carry `code` (`"remote_read_degraded"`), `remote`, `kind` (e.g.
  `search`, `kg_query`, `kg_timeline`, `kg_stats`), `error`, and a
  `classification` (e.g. `unreachable`, `unauthorized`,
  `authentication_required`, `credential_store`, `rejected`, `unknown_outcome`). A write to a down remote (`write: remote`) is an explicit
  error with **no silent local fallback**. The `write: both` target is the
  exception: the local write must succeed first, and a remote failure is reported
  as a `replication` field on the response without aborting the operation or
  rolling back the local write.
- **A direct remote write whose outcome cannot be confirmed is surfaced, not
  swallowed.** If a `write: remote` mutation (drawer add/delete, KG add/invalidate)
  commits on the remote but the response is lost (timeout, undecodable 2xx), the
  tool returns a structured result with `outcome: "unknown_outcome"`, the remote
  name, the stable `operation_id`, the underlying error, and safe-retry guidance —
  it is **not** an authoritative failure and **not** an unreachable error. The
  same key can be retried: operation-aware remote writes bypass the client-side
  semantic duplicate preflight so the receiving receipt store authoritatively
  replays the mutation.
- **Remote delete failures are not misses.** When a drawer ID is absent locally,
  `agentpalace_delete_drawer` preserves its deterministic all-remote fallback.
  Authoritative HTTP 404 responses advance silently; other failures are recorded
  while later remotes are tried. A later success includes the earlier records in
  `skipped_failures`. If no remote succeeds, the first structured
  `outcome: "failed"` result is returned with any later records in
  `additional_failures`. Each record includes `remote`, `kind`, `error`, and
  `classification` (plus `http_status`/`body` for an HTTP rejection and an
  `auth` hint when OAuth sign-in is required). Failures are never rewritten as
  "Drawer not found".
- **Diary is always local.** `wing_agents`, the `diary` room, and `diary:`-prefixed
  sources are hard-pinned to local storage. Any config that tries to route them
  remote is warned about and ignored, and the server rejects diary-shaped writes
  with HTTP 422.

### OAuth remote authentication

Bearer-token remotes remain unchanged. Configured OAuth remotes can be authorized with
`agentpalace auth login --remote NAME --resource-metadata URL`; library callers may instead construct
a remote with `RemoteEndpoint::with_oauth` and an `OAuthConfig { client_id, account, allow_in_memory, allow_loopback_demo, .. }`. The client
preserves a server's `401` Bearer `resource_metadata` challenge and exposes it to the caller;
background/MCP requests return `authentication-required` guidance and never open a browser.
Interactive login is an explicit caller action. Discovery accepts RFC 9728 protected-resource
metadata followed by RFC 8414 authorization-server metadata, requires the configured resource
and advertised issuer to match, and rejects endpoint changes or non-HTTPS URLs. HTTP is permitted
only for an explicitly opted-in exact loopback demo origin; the native callback is loopback-only.
PKCE uses S256 and callback state is mandatory. Credentials must be supplied by a secure
`TokenStore` passed through the OAuth configuration; the included in-memory store is an explicit
volatile/test choice. Store keys include resource, issuer, client ID, and optional account. The
resource is the remote's configured URL exactly (only URL syntax normalization such as host case
applies), so `/api` and `/api/` are distinct grants; the REST transport's slash-terminated base URL
is never used as a credential key. Store operations report absence separately from failure, and
failures are classified as unavailable, corrupt, or backend; they surface as
`RemoteError::CredentialStore` (MCP classification `credential_store`), never as "not signed in". If
a save fails, login reports the persistence error but keeps the fresh grant only in the initiating
process; a later process can use it only after storage succeeds.
No token is placed in ordinary config, MCP output, logs, command arguments, or URLs.

`agentpalace auth logout --remote NAME` performs protected-resource discovery
to identify the issuer; `--issuer ISSUER` is an optional recovery override, not
normally required. The MCP `agentpalace_remote_auth_start` and
`agentpalace_remote_auth_status` tools return setup, transport, refused-grant,
and credential-store failures as structured `status: "failed"` results with a
`classification`. A rejected stored grant includes guidance to run the
issuer-discovering logout command before signing in again.

The demo OAuth provider distinguishes an explicit user denial from a policy
admission failure without exposing an identity: both use the standard OAuth
`access_denied` code, while the latter adds the safe description
`account_not_admitted`. Device polling also distinguishes a server-issued
`expired_token` from the client's own polling deadline; the latter is reported
as a local timeout.

When a request — read or mutation — is answered with `401`, the client attempts one bounded
recovery and then re-sends the identical request once; a second `401` is reported without further
recovery. A `401` is a complete, authoritative response: the credential was rejected before
anything executed, so the replay carries the same method, URL, and body (and therefore the same
mutation `operation_id`) without risk of applying a write twice. Recovery trusts only context the
process already validated: the challenge's `resource_metadata` if it passes full discovery,
otherwise the metadata retained from an earlier discovery, otherwise the issuer of the grant in
use. The persistent store is authoritative — a grant rotated by another process is adopted without
refreshing, a grant removed by another process is forgotten, and a grant the server rejects before
its local expiry is refreshed once. An authoritative refresh rejection (for example a reused or
revoked refresh token) removes the grant; an unreachable issuer does not. A token within 30 seconds
of expiry is refreshed before a request is sent. A mutation whose outcome is unknown (a timeout,
a dropped connection, or an unreadable response) never reaches this path: it is reported as
`unknown_outcome` and is never replayed. `RemoteClient::logout` revokes the grant where the issuer advertises
RFC 7009 revocation and deletes the stored record; recovery already in flight when logout runs is
abandoned, and background recovery never reloads a stored grant after logout until an explicit
login or `load_stored_session`, so a slow reload cannot resurrect a signed-out session.

## Part 1 — Running a server (the hub)

The server is the same `agentpalace` binary, started with `serve`. It exposes
the local palace at `<palace_path>` over HTTP.

### 1.1 Create a token file

Authentication is bearer-token based. The token file is a JSON array of entries:

```json
[
  { "token": "alice-secret-token", "name": "alice", "enabled": true },
  { "token": "bob-secret-token",   "name": "bob",   "enabled": false },
  { "token": "ci-secret-token",    "name": "ci",     "enabled": true,
    "scopes": [ { "wings": ["wing_myproject"], "operations": ["read", "coordination_read"] } ] }
]
```

- `token` — the bearer secret a client must present.
- `name` — the identity recorded as `added_by` on writes from that token. From 0.3 it is
  also stored in drawer provenance as the **credential** (`credential_authenticated`),
  apart from any name the caller claims (see [Provenance.md](Provenance.md)).
- `enabled` — `false` treats the entry as if it did not exist (instant revoke).
- `scopes` — optional; restricts what the token may do. Absent (like `alice` and `bob` above)
  means unrestricted access, exactly as before this field existed. See
  [1.5 Authorization scopes](#15-authorization-scopes) for the full shape and rules.

Tokens are hashed in memory; the raw secret is not retained after load. The file
is hot-reloaded — editing it (e.g. flipping `enabled`, or narrowing `scopes`) takes
effect on the next request without restarting the server. The default path is
`~/.agentpalace/server_tokens.json`.

### 1.2 Configure the server section (optional but recommended)

In `~/.agentpalace/config.json`:

```jsonc
{
  "server": {
    "bind": "127.0.0.1:8765",
    "token_file": "~/.agentpalace/server_tokens.json",
    "checkouts": {
      "wing_myproject": "/srv/repos/myproject",
      "wing_teamdocs":  "/srv/repos/teamdocs"
    }
  }
}
```

`server.checkouts` maps a wing name to a local checkout path on the **server**.
It is how the hub resolves locator-backed mined drawers (see
[Federated mining](#part-3--federated-mining) and [Mined Storage](Mined-Storage.md)):

- **Mapped** — ingestion validates the checkout commit when available and the
  actual file hashes. Search resolves snippets from that directory; later edits
  can still make stored locators stale.
- **Unmapped** — batches containing locator-backed files fail with HTTP 409
  `checkout_unavailable` before storing any drawers. Content-only batches and
  durable removals do not require a checkout.

See [Config Schema → Server Config](Config-Schema.md#server-config) for the full
field reference.

### 1.3 Start the server

```bash
agentpalace serve
# or override config:
agentpalace serve --bind 0.0.0.0:8765 --token-file /etc/agentpalace/tokens.json
```

On start it prints the palace path, bind address, and token file, then logs
`Listening on http://<addr>`. It shuts down gracefully on Ctrl-C.

> **The server speaks plain HTTP.** Bearer tokens cross the wire unencrypted.
> Run it only on a trusted network or behind a TLS-terminating reverse proxy
> (nginx, Caddy, etc.). The server prints this warning on every start.

### 1.4 REST surface

All routes are under `/v1`. `GET /v1/health` is unauthenticated; everything else
requires `Authorization: Bearer <token>`. See [Demo-Hub-REST-Inventory.md](Demo-Hub-REST-Inventory.md)
for the canonical operation inventory, demo role mappings, durable stores, and owner-provenance contract.

The demo gateway returns OAuth-style JSON for authorization failures: a missing,
invalid, or disabled grant is HTTP 401 with `{"error":"invalid_token"}` and the
RFC 9728 `WWW-Authenticate` challenge; an authenticated principal that lacks a
required role or hard-delete permission is HTTP 403 with
`{"error":"insufficient_scope"}`. These bodies apply consistently to forwarded
read-only/write failures and hard-delete refusal.

The demo gateway forwards a closed list of routes, and its `GET /v1/info` advertises only the
capabilities whose routes are on that list. A demo hub therefore does not advertise
`drawer_corrections_v1` or `drawer_moves_v1`; see
[Demo-Hub-REST-Inventory.md](Demo-Hub-REST-Inventory.md).

| Method & path | Purpose |
|---|---|
| `GET /v1/health` | Liveness probe (no auth) |
| `GET /v1/info` | Server version, `federation_api_version`, embedding profile, capabilities, maintenance configuration/state, and `palace_id` (0.3 and later) |
| `POST /v1/drawers/search` | Semantic search (server embeds the query text) |
| `POST /v1/drawers/check_duplicate` | Near-duplicate check |
| `POST /v1/drawers` | Add a drawer |
| `GET /v1/drawers` | List drawers (paginated) |
| `GET /v1/drawers/{id}` | Get one drawer |
| `DELETE /v1/drawers/{id}` | Delete a drawer |
| `POST /v1/drawers/corrections` | File a drawer correction, or withdraw one (issue #156; `drawer_corrections_v1`) |
| `POST /v1/drawers/moves` | Move one drawer to another wing and/or room (issue #88; `drawer_moves_v1`) |
| `POST /v1/kg/query` | Knowledge-graph query |
| `POST /v1/kg/facts` | Add a KG fact |
| `POST /v1/kg/facts/invalidate` | Invalidate a KG fact |
| `GET /v1/kg/timeline` | KG timeline |
| `GET /v1/kg/stats` | KG statistics |
| `GET /v1/taxonomy` | Wing/room taxonomy |
| `GET /v1/wings` | List wings |
| `GET /v1/rooms` | List rooms |
| `GET /v1/changes` | Change-event feed (cursor-paginated) |
| `POST /v1/ingest/batch` | Bulk mined-chunk ingest (16 MiB body limit) |
| `POST /v1/ingest/preflight` | Validate locator file hashes and checkout commit without uploading chunk text (16 MiB body limit; ingest scope) |
| `POST /v1/coordination/tasks` | Create a task |
| `GET /v1/coordination/tasks` | Discover/list tasks (cursor-paginated) |
| `GET /v1/coordination/tasks/{id}` | Get one task |
| `POST /v1/coordination/tasks/{id}/claim` | Claim a task (or reclaim an expired lease) |
| `POST /v1/coordination/tasks/{id}/renew` | Renew a live lease |
| `POST /v1/coordination/tasks/{id}/transition` | Transition a task's lifecycle state |
| `POST /v1/coordination/messages` | Send an addressed message |
| `GET /v1/coordination/messages/{id}` | Get one message |
| `POST /v1/coordination/messages/{id}/ack` | Acknowledge a message |
| `GET /v1/coordination/inbox` | Read an addressed inbox (cursor-paginated) |
| `POST /v1/coordination/artifacts` | Store an immutable artifact |
| `GET /v1/coordination/artifacts/{id}` | Get one artifact |
| `POST /v1/coordination/results` | Store an immutable task result |
| `GET /v1/coordination/results/{id}` | Get one task result |
| `GET /v1/coordination/events` | Coordination audit-event feed (cursor-paginated) |

`search`, `check_duplicate`, `corrections` and `moves` are valid drawer IDs. `GET` and
`DELETE` on `/v1/drawers/search`, `/v1/drawers/check_duplicate`, `/v1/drawers/corrections`
and `/v1/drawers/moves` reach the drawer with that ID, with the same scopes and answers as any other
`/v1/drawers/{id}`. Only `POST` on those paths goes to the static route.

Taxonomy, wings, and rooms counts stream projected wing/room metadata, with
visible-wing and diary exclusions applied in the storage query. They do not load
drawer bodies or embeddings and do not truncate counts to a drawer-list limit.
CLI and MCP status use the same metadata aggregation while retaining their
existing inclusion of diary drawers. Counts are read from the current table;
there is no separately maintained count cache.

`GET /v1/info` reports the server's `palace_id` (issue #157, 0.3 and later): a UUIDv4
created when the palace is first opened and never rewritten. Older servers omit the field.
It is a label for following provenance across hops, not proof of which palace answered.

The `"provenance_v1"` capability (issue #157) means:
- `RemoteDrawerResult.provenance` and each `check_duplicate` match's `provenance` are
  provenance format 1, from the server's own point of view (`held_by.origin: "local"`);
- `POST /v1/drawers` accepts `source_author` (at most 256 bytes) and `source_refs` (at
  most 128 entries, each at most 2048 bytes), rejecting out-of-bound values with a 400;
- the server stores the token's name as the credential and any differing `added_by` as a
  caller-asserted agent, as separate fields.

Older servers ignore unknown request fields, so the client sends `source_author` and
`source_refs` only to a remote advertising `provenance_v1`. A remote-only add carrying
them to any other remote fails with `InvalidParams`. A `write: both` add fails up front
when the remote is already known to lack the capability. Otherwise the durable
replication worker re-checks before delivery and records `CapabilityMissing` as a
terminal failure, rather than storing a replica without its attribution.

#### Replica origin: `replica_origin_v1`

The `"replica_origin_v1"` capability (issue #212) means the server honours two optional
members on two requests, for replication only:

- `AddDrawerRequest.origin_palace_id` and `.origin_filed_at`, on `POST /v1/drawers`;
- `DrawerCorrectionRequest.origin_palace_id` and `.origin_filed_at`, on
  `POST /v1/drawers/corrections`. They apply only to a correction with `content`. On a
  retraction or a withdrawal either one is a 400.

`origin_palace_id` is the palace ID of the palace where the content was first filed. It is
omitted from the JSON when absent. The server validates it with the rule it applies to its
own palace ID when it stores a content origin: non-empty, at most 256 characters, printable
ASCII without spaces. It also refuses `local` (the pre-0.3 sentinel) and any value starting
with `remote:` (a reader-relative label). An invalid value is a 400 and stores nothing. A
value equal to the server's own palace ID is ignored. Any other value is recorded with the
drawer, or with the correction's replacement, as content first filed on that palace (see
[Provenance.md](Provenance.md#replicas)). The drawer's owner, credential, agent and
`filed_at` stay what they are for any write to this server: they describe the delivery.

`origin_filed_at` is when that palace first filed the content, as an RFC 3339 time. It is
also omitted when absent. A value that is not an RFC 3339 time is a 400 and stores nothing,
and so is the member without `origin_palace_id`. The server records it, in UTC, next to the
origin, and reports it as `content_origin.filed_at`. It does not compare it with its own
clock. With an `origin_palace_id` equal to the server's own palace ID it is ignored together
with the origin. A server that advertised `replica_origin_v1` before this member existed
ignores it, as it ignores any unknown request member, and stores the origin without a time.

Both values are asserted by the writer, not authenticated, like `drawer_id` and `added_by`:
any token allowed to write the wing may send them. They are not part of an add's receipt
hash or of a correction's operation identity. A retry that gains or changes one replays the
stored response, and a replay never changes a stored origin or its time.

The sender is the durable replication worker. When it delivers a `write: both` drawer add,
or a `write: both` correction that files a replacement, it sets `origin_palace_id` to the
local palace's ID if the remote advertises `replica_origin_v1`, and `origin_filed_at` to
the filing time of the local drawer with the replica's ID (for a correction, the
replacement). Both members are filled at delivery, so operations queued before this change
carry them too, and the queued operation is the same on every retry. If the local drawer is
no longer held when the replica is delivered, or cannot be read, the replica goes out with
the origin and without the time. A remote without the capability gets the request without
either member, as before, and still stores the replica, with itself as the origin. Unlike
the source fields above, this is not refused: the members describe the replica, not data
the caller supplied. A live write to a `remote`-routed wing never sends them, because the
remote is the palace that filed that drawer. No MCP tool gained an argument.

#### Drawer corrections: `drawer_corrections_v1`

The `"drawer_corrections_v1"` capability (issue #156) means the server takes drawer
corrections and applies them to what it returns:

- **`POST /v1/drawers/corrections`** (`write` on the targets' wing) takes a
  `DrawerCorrectionRequest` with the members of the `agentpalace_correct_drawer` MCP tool:
  `action` (`correct`, the default, or `withdraw`), `reason`, `kind`, `targets`, `content`,
  `valid_to`, `expected_heads`, `correction_id` (withdraw), and the optional `wing`,
  `added_by` and `operation_id`. Two members are for replication only: `record_id` (the ID
  to store the new correction or withdrawal under, `corr_` and 32 lowercase hex digits)
  and `replacement_drawer_id` (the ID to file the replacement under). Two more,
  `origin_palace_id` and `origin_filed_at`, are described under
  [Replica origin](#replica-origin-replica_origin_v1). The rules are the
  local tool's: 1 to 32 targets in one wing, authored or diary drawers only, the
  `expected_heads` check, and the exact-duplicate refusal of the replacement.
- **Answers.** Invalid input (a malformed request, an `operation_id` starting with
  `derived:`, a malformed `record_id`) is HTTP 400. Every other refusal is HTTP 200 with
  `success: false` and a `reason`, as the MCP tool returns it: `targets_missing` (with
  `target_ids`), `head_mismatch`, `target_not_correctable`, `cycle`, `correction_not_found`,
  `operation_reused`, `replacement_id_taken`, `duplicate` (with `matches`, each carrying
  its `correction` member when corrected), and so on. Nothing is stored on a refusal. A
  stored correction answers `success: true` with the same members as the MCP tool's
  response; a withdrawal answers with `withdrawal_id`.
- **Idempotency.** The server uses the correction store's own operation keys instead of
  the receipt table. The key is scoped to the authenticated owner and token; absent an
  `operation_id`, one is derived from the request, so an identical retry replays. A replay
  under an explicit `operation_id` still answers after its first target was deleted. A
  supplied `record_id` or `replacement_drawer_id` that differs from what an earlier
  attempt of the same operation stored is `operation_reused`. A replay describes the earlier
  record only to a token that may still write that record's wing; otherwise it is
  `operation_reused`.
- **Authorization masks existence.** A target in a wing the token may not write, or a
  diary drawer, is reported in `targets_missing` exactly as an absent one is, and a
  correction there is `correction_not_found`. An explicit `wing` the token may not write
  is a 403, and an explicit diary wing is the 422 `diary_not_federated`.
- **Attribution.** The correction's `by` records the authenticated owner, the token's name
  as the credential, and `added_by` as the caller-asserted agent when it differs from the
  token name (the rule `POST /v1/drawers` follows). The replacement drawer gets the
  provenance a drawer added through `POST /v1/drawers` gets.
- **Search.** `POST /v1/drawers/search` applies the server's corrections before it
  answers. It ranks `2 × limit` hits, shows a correction's current account in place of
  its targets, and drops retracted hits; the page can therefore hold fewer than `limit`
  results. Each `RemoteDrawerResult` may carry `replaces` (one entry per matched drawer
  it stands for, best first), `similarity_source: "replaced"` (when `score` is the best
  replaced hit's), `correction` (a hit returned as itself because its body changed after
  its correction pinned it), or `replacement_missing: true` with `correction_id`. The
  response may carry `retracted`, the dropped hits without bodies. Every member is
  omitted when empty. A token sees neither a replacement nor a `retracted` entry in a
  wing it may not read, and diary drawers never appear. A correction filed on the
  server's own palace (through the local tool) can name a diary drawer, for example a
  replacement filed in the `diary` room. A `correction` marker's `current_drawer_id` and a
  `retracted` entry's `chain_end_id` are therefore omitted when they would name a diary
  drawer, a drawer in a wing the token may not read, or a drawer that no longer exists.
- **Duplicates.** Matches from `POST /v1/drawers/check_duplicate` and the add route's 409
  carry a `correction` member when the matched drawer is corrected. Its
  `current_drawer_id` is omitted on the same terms as on search.
- **Reads.** `GET /v1/drawers/{id}` adds the correction members of
  `agentpalace_get_drawer` (`head_correction_id`, `target_changed`, `corrections`,
  `introduced_by`, `chain`) when the drawer has a correction history. A correction
  record is included only if the token may read that record's own wing and every drawer
  the record names (each target and the replacement) still exists and is not a diary
  drawer. The record's wing is where the correction was filed and need not be the drawer's
  current wing: a drawer can be moved once its corrections are withdrawn, and its history
  keeps them. A record that fails either test is left out whole, not shown with its diary
  or missing targets removed. The `chain` is left out whole if any of its links is. When
  nothing is left, the answer is the plain drawer.

The client (`RemoteApi::correct_drawer`) refuses a remote that does not advertise
`drawer_corrections_v1` with `CapabilityMissing` before sending anything. Search against
such a remote still works: its results pass through uncorrected.

On the MCP side, corrections follow the wing's write routing:

- **`remote`-routed wings** send the correction or withdrawal to the remote, and the
  remote's answer is returned, with `applied_to: "remote:<name>"`. When the local palace
  holds none of the targets and no `wing` is given, the wing is taken from the remote that
  holds the first target. A withdrawal of a correction the local palace does not hold
  needs `wing`. A `wing` that differs from the wing of a target or correction the local
  palace holds is refused locally (`target_in_another_wing` or
  `correction_in_another_wing`), and nothing is sent to any remote.
- **`write: both` wings** file the correction locally, then queue a `drawer_correction`
  outbox operation carrying the whole request, the local correction's ID as `record_id`
  and the pinned replacement ID, with the first target as the ordering key. Both palaces
  then hold one correction under one identity. A remote known to lack the capability is
  refused before anything is stored; an unreachable one does not block the local write.
  Withdrawals replicate the same way, under a withdrawal ID chosen before the local write.
- **Diary drawers** are always corrected locally.
- **Source labels and lineage route too.** A correction of drawers the local palace holds
  is kept local by a `diary:` label on them, or on the lineage of a replacement among them,
  even in a `remote` or `write: both` wing: nothing is sent and nothing is queued. So is a
  withdrawal of such a correction. Targets that disagree, some kept local and some not, are
  refused (`mixed_locality`) and nothing is stored. See
  [Writes to drawers the local palace holds](#writes-to-drawers-the-local-palace-holds-label-and-correction-lineage),
  which also states the known limit for deleted drawers.

A replicated correction can reach the remote before one of its targets does, because its
ordering key orders it only after writes to its first target. When the remote answers
`targets_missing`, the worker retries while the outbox still holds an undelivered write
that creates a missing target: the add of that drawer, or a correction whose pinned
replacement it is. Otherwise the operation fails permanently and is listed under
`replication.recent_terminal_failures` in `agentpalace_status`; the local correction
stands. Any other refusal (for example `head_mismatch`) is also permanent.

A correction can also be claimed before an earlier write that bears on one of its targets.
This happens when that write is ordered under a different key: a move is ordered under the
moved drawer's ID, and a correction under its first target. So before a correction (not a
withdrawal, which names no drawer) is sent, the worker checks the outbox. The correction is
not sent, and is retried, while the outbox still holds, for that remote and queued before
the correction, either of these:

- an undelivered `drawer_move` of one of its targets. Sent first, the correction would hold
  the drawer on the remote, and the move would then be refused there for good, even when
  the move only changes the room;
- an undelivered correction naming one of its targets, as a target or as its replacement.
  Sent first, a correction that expects the earlier one as the drawer's head
  (`expected_heads`) would be refused with `head_mismatch` for good.

If the outbox cannot be checked, the correction is retried too. Writes queued after the
correction are never waited for. A withdrawal does not need the check: its ordering key is
the withdrawn correction's first target, the key that correction was queued under, so it
already follows it. As a backstop, a `target_in_another_wing` answer is retried while such
an earlier move is undelivered; with the check before sending, this no longer happens.

Every wait between moves and corrections points at an operation queued earlier (a lower
outbox sequence): a correction waits only for earlier moves and corrections, and a move
refused with `drawer_in_correction` waits only for earlier corrections and withdrawals (see
the move delivery rules below). The target-missing rules wait for the write that creates a
drawer, which had to exist locally before anything naming it was queued, and adds wait for
nothing. So no two operations can wait for each other.

Combined search unions both sides: when several palaces return the same drawer, its
`replaces` lists are merged (an entry per drawer and correction, each tagged with its
`origin`), and the response-level `retracted` lists every palace's entries, local first,
each with its `origin`. `agentpalace_get_drawer` reads an ID the local palace does not hold
from each configured remote in name order and reports `origin: "remote:<name>"`; an
unreachable remote is listed under `degradations`.

#### Drawer moves: `drawer_moves_v1`

The `"drawer_moves_v1"` capability (issue #88) means the server takes
**`POST /v1/drawers/moves`** (`write` on the drawer's current wing and on the destination
wing). It runs the storage move of the local `agentpalace_move_drawer` tool, with the same
rules: one drawer per call, the drawer keeps its ID, only `wing` and `room` change, and
diary, mined or source-backed drawers and drawers held by a pending or live correction do
not move.

- **Request** (`DrawerMoveRequest`): `drawer_id`, `wing` (the destination), and the
  optional `room` (absent keeps the drawer's room), `moved_by` (the caller-asserted agent)
  and `operation_id`.
- **Answers.** The response is the tool's result object. A move answers `success: true`,
  `moved: true`, `drawer_id`, `wing`, `room`, `from_wing`, `from_room` (and `warning` if its
  change events could not be recorded). A drawer already in the requested place answers
  `moved: false` and writes nothing. Invalid input (a malformed body or ID) is HTTP 400.
  Every other refusal is HTTP 200 with `success: false` and a `reason`: `not_found`,
  `target_not_movable` (with `kind` and `ingest_mode`), or `drawer_in_correction`. Nothing is
  stored on a refusal.
- **Authorization masks existence.** The destination is the caller's own input, so it is
  checked first: a destination wing the token may not write is a 403, and a diary
  destination (the `diary` room or `wing_agents`) is the 422 `diary_not_federated`, as on
  `POST /v1/drawers`. A drawer in a wing the token may not write, and a diary drawer, are
  then `not_found`, exactly like a drawer the palace does not hold; the answer names nothing
  from that wing. `drawer_in_correction` names the `correction_id` only when
  `GET /v1/drawers/{id}` would show that correction to the token: a committed correction
  in a wing the token may write, whose targets and replacement all exist and are not diary
  drawers. A pending correction is not named.
- **The wing check and the move are one decision.** The route passes the wing it authorized
  to storage as the move's expected source wing. Moves on one palace are serialized, and the
  write itself only updates a row still in that wing. A drawer that another request moved
  into a different wing in the meantime is left where it is and answered `not_found`, so a
  token never moves a drawer out of a wing it cannot write, and the answer never names that
  wing or its room.
- **Attribution.** Both `drawer_moved` events get `actor` `moved_by` (the token name when
  `moved_by` is absent), and their `details` carry `by`: the authenticated owner, the token
  name as the credential, and `moved_by` as the caller-asserted agent when it differs from
  the token name, in the shape of a correction's `by`.
- **Idempotency.** With an `operation_id`, the move is recorded in the server's mutation
  receipts (operation kind `drawer_move`, owner-scoped like the add route's; no new table).
  Once that operation has moved the drawer, or found it already in place, the same request
  replays the original answer and changes nothing, even if another client has moved the
  drawer since. So a retry after a lost response never moves it back. A replay is answered
  only to a token that may still write the wing it names as `from_wing`, otherwise
  `not_found`. The same operation ID with a different request (drawer, destination wing,
  room, or recorded actor) is HTTP 409 `operation_id_conflict`, as on `POST /v1/drawers`. A
  refusal completes no receipt, so a retry is evaluated again; the outbox relies on this
  when it retries `not_found`. Without an `operation_id`, nothing is recorded, and a repeat
  of a completed move answers `moved: false`. A crash between the move and its receipt
  leaves the receipt pending, and the retry is evaluated again.

The client (`RemoteApi::move_drawer`) refuses a remote that does not advertise
`drawer_moves_v1` with `CapabilityMissing` before sending anything.

On the MCP side, a move never changes which palaces hold a drawer. It is supported only
when the drawer's current wing and the destination wing are stored in the same palaces:

| Drawer's wing and destination wing | What happens |
|---|---|
| both local | The local move (as without federation). |
| both `remote`, same remote | The move is sent to that remote, and its answer is returned with `origin` and `applied_to: "remote:<name>"`. |
| both `write: both`, same remote | The local move first, then a queued `drawer_move` outbox operation. |
| any other pair | Refused: `success: false`, `reason: "cross_palace_move"`, nothing stored, nothing sent. |

- **Choosing the source wing.** If the local palace holds the drawer, its own wing decides
  the routing. The optional `from_wing` argument names the drawer's current wing and is used
  only when the local palace does not hold the drawer, to choose the remote. A `from_wing`
  that differs from the wing of a drawer the local palace holds is refused locally
  (`reason: "drawer_in_another_wing"`), and nothing is sent anywhere. A drawer the local
  palace does not hold, without `from_wing`, is `not_found` with a `hint` naming
  `from_wing`.
- **Source labels route too.** When the local palace holds the drawer, its stored source
  label is applied to both wings' routing, as the add applied it. A drawer kept local by a
  `diary:` label in a wing routed to a remote is therefore moved locally, and nothing is
  sent to the remote. A former replacement (no label of its own) routes by its correction
  lineage instead; see
  [Writes to drawers the local palace holds](#writes-to-drawers-the-local-palace-holds-label-and-correction-lineage).
- **`write: both` wings.** A remote known to lack `drawer_moves_v1` is refused before
  anything is stored; an unreachable one does not block the local move. The outbox
  operation (`mutation_kind` `drawer_move`) carries the drawer ID, the destination wing,
  the destination room (always explicit) and `moved_by`; delivery sends the outbox
  operation's ID as `operation_id`. Its ordering key is the drawer ID, so it is delivered
  after the drawer's own queued add, which names the old wing; the move then puts the
  remote copy in the new wing. The result carries `replication`. A move that answers
  `moved: false` locally queues nothing. The local move uses the same room as the queued
  operation (the room read at the start, when `room` is omitted) and requires the drawer
  to still be in the wing and room that were read: the place the queued operation was
  planned from. If another writer (for example a second MCP process on the same palace)
  changed the drawer's wing or room in between, nothing moves, the answer is `not_found`,
  and the queued operation is cancelled, so the two palaces cannot end up in different
  places. The server's route checks only the wing (see above): the hub serializes its own
  moves, and a later room change there simply moves the drawer again.
- **Delivery.** `success: true` completes the operation, including `moved: false`. A
  `not_found` answer is retried while the outbox still holds an undelivered write that
  creates that drawer on that remote (the corrections' target-missing rule); otherwise the
  operation fails permanently and is listed under `replication.recent_terminal_failures`
  in `agentpalace_status`. A `drawer_in_correction` answer is retried while the outbox
  still holds an undelivered correction or withdrawal for that remote, queued before the
  move, that bears on the drawer: a correction naming it as a target or replacement, or the
  withdrawal of the correction the answer names (any undelivered withdrawal when the answer
  names none). This
  covers a withdrawal queued under its correction's first target that has not been
  delivered yet. Otherwise, for example when the remote copy was corrected directly, it is
  permanent. Any other refusal is also permanent. The local move is never rolled
  back. A staged move left by a crash is activated at startup if the local drawer is in
  the staged destination, and cancelled otherwise.
- **Known limit.** Between the local move and its delivery, a combined read sees the
  drawer in the new wing locally and in the old wing on the remote.

`GET /v1/info` advertises a `capabilities` list; the `"ingest"` capability is what
a client checks before attempting federated mining, and the `"coordination"`
capability (added in issue #102 Stage 3) is what a client would check before
calling any `/v1/coordination/*` route — see
[Part 7](#part-7--federated-coordination). The `"coordination_task_list"`
capability (added in issue #141) indicates support for cursor-paginated
`GET /v1/coordination/tasks` task discovery. The `"idempotent_mutations"`
capability (added in issue #127) is what the durable replication worker checks
before delivering an outbox operation: a remote that does not advertise it can
only be reached by non-replicated legacy writes, because there would be no way
to apply a replayed mutation exactly once. The `"search_freshness"` capability
(issues #147/#194) means the server honours `DrawerSearchRequest.prefer`
(`relevant` | `balanced` | `recent`; an unknown value is a 400), returns
`filed_at` (RFC 3339 UTC), `date` (authored date, `YYYY-MM-DD`), `ingest_mode` and
`content_hash` on each `RemoteDrawerResult`, and applies diary and visible-wing
exclusions inside its search runtime before ranking, so hidden rows neither take
result slots nor influence freshness ordering. The `"duplicate_series"` capability
(issue #194) means the server classifies each duplicate match with a `relation`
(`exact`, `series_update`, `near_duplicate`, plus `reason` and `filed_at`), files
series updates instead of refusing them (listing them in `AddDrawerResponse.similar`),
honours `AddDrawerRequest.allow_near_duplicate` (never for exact copies), and
answers `POST /v1/drawers/check_duplicate` with `is_duplicate` true only for
`exact`/`near_duplicate` matches. A near-duplicate refusal is a 409 `duplicate`
whose message is `near-duplicate content detected; set allow_near_duplicate=true to
file it anyway`. All new request and response fields are optional and omitted when
unset, so older peers see no change. The wire DTOs live in the
`agentpalace-federation` crate and are shared verbatim by server and client.
Federated mutation routes (`POST /v1/drawers`, `DELETE /v1/drawers/{id}`,
`POST /v1/kg/facts`, `POST /v1/kg/facts/invalidate`) accept an optional
`operation_id`; when present, the server pins the mutation's target identity in
a receipt table so an idempotent replay — whether from a retried outbox worker
or a crash-recovered re-apply — lands exactly once and never double-applies.
Receipt identity is stored as the validated `(authenticated owner ID,
operation_id)` pair. The same stable owner ID survives credential rotation,
while different owners may reuse the raw operation ID without replaying one
another's response. Rows from older installations are migrated into an
explicit `legacy` scope and remain owner-unknown; they are never assigned to
an authenticated owner. Pending and completed rows retain the immutable
provenance envelope supplied with the mutation intent.
The change log has a separate compatibility boundary: pre-owner-scope rows may
contain only the raw operation suffix. Recovery first checks the owner-scoped key,
then performs a plain raw-suffix fallback for any matching `change_log` row; the
table has no legacy marker, and this fallback is not owner-isolated. The actual
deduplication key in that branch is `(event_type, operation_id-or-raw-suffix)`;
`entity_id` is not part of the predicate. New rows always write the full
owner-scoped key, but a reused raw key can still collide with a pre-migration row
for the same event type, so operators must account for that compatibility boundary.
When a crash lands between the storage commit and the change-event append, a
recovered drawer add or delete also restores the missing `drawer_added`/
`drawer_deleted` event exactly once — via an atomic append-if-absent — before
completing the receipt, so `/v1/changes` reports the converged state. A keyed
delete returns success on an absent target only when the receipt proves the
delete was genuinely in flight — a replay of a completed receipt, or a recovery
whose pending receipt carries the wing/room metadata recorded *before* the
delete ran. A **fresh** keyed delete of a target the server does not have is a
**404** (its receipt is left pending without metadata, so a retry can never
fabricate the success response): the 404 leaks no scoped existence and lets a
federated fallback continue past a remote that lacks the drawer instead of
stopping at the first false success. The legacy (no `operation_id`) delete
keeps its 404 on an absent target.
Semantic/content similarity is *not* used as replay detection: a duplicate with
a different stable `drawer_id` is an authoritative 409 conflict, not
convergence.

#### The change feed: `GET /v1/changes`

Query parameters: `since` (RFC 3339, optional), `limit` (default 50, clamped to
1–200), `cursor` (optional, opaque). The response is
`{ "events": [...], "next_cursor": <string|null>, "resume_cursor": <string|null> }`.

- **Order is commit order.** Each change-log row carries a commit sequence
  (`change_log.seq`, an `AUTOINCREMENT` integer that SQLite assigns in commit
  order, migration `0013_change_log_commit_sequence`). The feed is ordered by it,
  and a cursor resumes strictly after it. `occurred_at` is when the write's request
  started, so a write that commits later can carry an earlier timestamp; it is
  display data and the `since` filter only. Before this change the feed was ordered
  by `(occurred_at, rowid)`, so such an event could land behind a follower's cursor
  and never be delivered (issue #191).
- **`next_cursor`** is non-null only when more events exist right now, and `null`
  on the last page, as before. Pass it back as `cursor` to read the next page.
- **`resume_cursor`** is always set by servers that advertise
  `changes_commit_order`, including on the last page and on a page whose events
  were all filtered out for the token. It equals `next_cursor` when there is a next
  page. On the last page it is the end of the log as that request saw it, even when
  the request returned no events (an empty log, or a `since` later than every
  event). Pass it back as `cursor` later to receive only events
  committed afterwards, with no `since` timestamp and so no clock skew or boundary
  duplicates. Like `next_cursor`, it is computed before diary and wing-visibility
  filtering, so it moves past events the token cannot see without showing them.
  Older servers do not send the field; clients read it as `null`.
- **`since` and `cursor` together.** Both apply: events must come after the cursor
  *and* have `occurred_at >= since`. (Older servers ignored `since` when a cursor
  was given.) The MCP client sends the caller's `since` on every page, which is
  harmless because it does not change between pages.
- **`since` compares instants.** `since` may carry any offset and precision; it is
  compared as the same instant against each event's `occurred_at`, so an event later
  in the same second as a whole-second `since` (for example `10:00:00.5Z` against
  `since=2026-06-01T10:00:00Z`) is included. Servers before issue #215 compared
  variable-width RFC 3339 text and could drop such events. See
  [Mined Storage → Change log](Mined-Storage.md#change-log) for the stored form.
- **Cursor format.** Cursors are opaque; pass them back unchanged. Current cursors
  look like `cs1:<seq>`. A legacy cursor from an older server
  (`<rfc3339>|<rowid>`) is still accepted, but its rowid is not trusted as a
  sequence position: it is treated as `since = <its timestamp>` (the later of that
  and any explicit `since`) with no sequence cursor. That can re-deliver events at
  or after the timestamp, including the event the cursor pointed at. It does not
  skip events. The
  response then carries a current `cs1:` `resume_cursor` to switch to.
  Any other cursor string is a **400 `invalid_params`**.
- **Cursor ahead of the log.** If a cursor's position is past the end of the
  palace's change log, the log was reset or the palace was restored from an older
  copy. The server answers **400 `invalid_params`** with a message saying the
  cursor is ahead of the change log and the caller must discard it and start again
  from a full read. It does not return an empty page, which would leave the
  follower waiting forever. **This check is best-effort.** It only fires while the
  restored log is still shorter than the follower's cursor. Once new writes carry
  the log past that position, the follower resumes without any error and has
  silently missed the events between the restore point and its cursor. The server
  cannot detect this, because a restore also brings back `sqlite_sequence` and every
  other stored marker. After restoring a served palace, the operator must tell
  followers to discard their cursors and read again.

The `"changes_commit_order"` capability means exactly this: the feed is
commit-ordered and every `GET /v1/changes` response carries `resume_cursor`.

**Drawer moves on the feed.** A local `agentpalace_move_drawer` (issue #88) appends two
`drawer_moved` events, both with the drawer ID as `entity_id` and the caller-asserted
`moved_by` as `actor`: one with `details` `{"wing", "room", "direction": "out"}` naming the
old place, one with `"direction": "in"` naming the new. Each names only its own side, so the
wing filter shows a token scoped to the old wing the `out` event and a token scoped to the new
wing the `in` event, and neither learns the other wing's name from the event body. The drawer
ID itself still spells the wing the drawer was first filed in. No new capability string is
involved: the events are ordinary change-log rows. A move made through
`POST /v1/drawers/moves` also records `by` in both events' `details` (see
[Drawer moves](#drawer-moves-drawer_moves_v1)).

### 1.5 Authorization scopes

A token with no `scopes` field (§1.1) may do anything any route allows. A scoped
token is restricted to an `(operation, wing)` combination granted by at least one
of its scope entries. `operations` is closed: `read`, `write`, `delete`, `ingest`,
`coordination_read`, `coordination_write`, `coordination_claim`. The three
`coordination_*` operations gate the `/v1/coordination/*` routes added in issue
#102 Stage 3 — see [Part 7](#part-7--federated-coordination) for how wing
authorization, actor identity, and cursors work on those routes specifically;
the group rules below (A–D) describe the routes that existed before Stage 3.

A `coordination_claim` grant also authorizes `coordination_write`, on the same
wing (issue #102 Stage 7): claiming a task inherently requires the writes
claiming itself entails (creating it, sending messages against it, acking
them, attaching artifacts and results), so a token scoped to claim tasks would
otherwise be unable to perform the writes claiming requires. The implication
is one-way — a `coordination_write` grant does **not** imply
`coordination_claim` — and `coordination_read` is unaffected either way. A
token file still lists exactly the operations the operator wrote; nothing is
expanded when the file is loaded. The widening happens only in the
authorization check itself (`scope_grants` in
`crates/agentpalace-server/src/lib.rs`), applied consistently to the coarse
per-route gate, the per-wing check, and the aggregate wing-visibility
computation.

Every route requires an operation; most also involve a wing. Routes fall into
four groups, and each group is authorized differently:

- **Wing is in the request — enforce `(operation, wing)` directly.**
  `POST /v1/drawers/search`, `GET /v1/drawers` (wing optional in both — when
  given it is enforced outright; when absent, see the next bullet), and
  `POST /v1/drawers` and `POST /v1/ingest/batch` (wing required). A mismatched
  wing is a plain **403**.
- **The wing needs a lookup first.** `GET /v1/drawers/{id}` and
  `DELETE /v1/drawers/{id}` resolve the drawer, then authorize. A caller without
  access gets a **404**, not a 403 — the same masking the diary guard already
  applies to `GET /v1/drawers/{id}` (see `route_drawers_get` in
  `crates/agentpalace-server/src/lib.rs`), so the response never becomes an
  existence oracle for wings the caller cannot see.
- **Aggregate routes filter instead of rejecting.** `GET /v1/taxonomy`,
  `GET /v1/wings`, `GET /v1/rooms`, `GET /v1/changes`, and
  `POST /v1/drawers/check_duplicate` require `read`, then filter their response
  down to the wings the token can see — a token scoped to one wing gets that
  wing's slice, not a 403. A wing-absent `POST /v1/drawers/search` does the
  same, filtering ranked candidates after an over-fetch (it has no
  continuation promise, so a short page is an acceptable trade-off there — see
  `route_drawers_search` in `crates/agentpalace-server/src/lib.rs`). A
  wing-absent `GET /v1/drawers` cannot use that approach: its `limit`/
  `next_cursor` shape implies a caller can page through everything it can see,
  and the store has no cursor-based pagination, so filtering visibility out of
  an already-`limit`-bounded page could permanently strand authorized rows
  below the page with no way to reach them. `route_drawers_list` instead
  pushes the visible-wing set into the storage query itself
  (`DrawerFilter::wings`, an `IN` match) so storage never returns an
  invisible-wing row in the first place — visibility is enforced by the query,
  not by filtering its output.
  `check_duplicate` belongs here despite having no wing in its own request:
  its response carries `wing`/`room` per match and an `is_duplicate` boolean,
  either of which would otherwise let a token learn about content in a wing it
  cannot read; `is_duplicate` is computed *after* filtering, not before, so
  the boolean itself cannot leak that either. `POST /v1/drawers` applies the
  identical filter to its own near-duplicate check, before deciding whether
  to return **409 duplicate**: candidate matches outside the caller's visible
  wings (and diary matches) are discarded first, because the 409 status and
  its `matches` body would otherwise let a scoped writer learn about content
  in a wing it cannot read even though it can only write to a wing it *is*
  scoped to. This has a real, deliberate cost: a scoped writer can now create
  a drawer that duplicates content already present in a wing it cannot see,
  because that duplicate is invisible to the check. The alternative —
  reporting it — would disclose that wing's content to a caller not
  authorized to read it, which is worse. For an unrestricted token every wing
  is visible, so this changes nothing. `GET /v1/changes` matters most —
  it is the federated change feed. Not every event carries a determinable
  wing (KG facts, identity updates, lineage records and self-observations
  never do; some `drawer_deleted` events written before this scoping model
  existed, or via a remote-fallback delete with no local record of the
  drawer, don't either). The feed fails **closed** on those: an event whose
  wing can't be determined is hidden from a scoped token unless its type is
  one of the seven with no wing concept at all (matching the Group D list
  below); an unrestricted token still sees everything.
- **No wing concept — operation only.** `POST /v1/kg/query`, `GET /v1/kg/timeline`,
  `GET /v1/kg/stats`, `POST /v1/kg/facts`, and `POST /v1/kg/facts/invalidate`
  check only the operation. KG facts are entity-scoped, not wing-scoped — this is
  the same rule `resolve_kg_route` in `agentpalace-config` already applies by
  skipping the wing lookup for KG routing. `GET /v1/info` requires any
  authenticated token and no specific operation; `GET /v1/health` stays
  unauthenticated.

The diary guard is unaffected by any of this: it is a content rule (wing
`wing_agents`, room `diary`, or a `diary:`-prefixed source), not an identity
rule, and it applies to every token regardless of scope.

`wings` in a scope entry accepts the literal `"*"` for every wing. Other
entries expand at load time along two independent dimensions, and only one
of them is aliased: **the prefix is aliased, case is significant.**

- **Prefix.** REST and MCP request paths disagree on whether a wing carries
  the `wing_` prefix: REST handlers build the wing they authorize against
  with `WingId::new`, which validates but does not transform, while MCP
  paths use `WingId::normalized`, which adds the prefix when absent. So
  `myproject` and `wing_myproject` genuinely name the same wing by
  convention, and an entry that is a valid `WingId` (passes `WingId::new`)
  but lacks the prefix expands to **two** aliases: the entry as written, and
  the entry with `wing_` prepended — case untouched in both.
- **Case.** `wing_MyProject` and `wing_myproject` are **not** the same wing.
  `WingId::new`'s validation accepts uppercase ASCII and does not transform
  it, so a palace can legitimately hold both as two distinct wings storing
  different data. Folding case into a single alias set — as an earlier
  version of this fix did — would let a scope written for one silently
  authorize the other: a privilege escalation inferred from a spelling
  convention, not a convenience. So an entry that is already a valid
  `WingId`, prefixed or not, keeps its case exactly as written in every
  alias it produces. There is no case-insensitive alias, ever.
- Only when the raw entry is **not** a valid `WingId` at all (e.g. embedded
  whitespace) does it fall back to `WingId::normalized`, which sanitizes and
  lowercases, as its single alias — acceptable there because sanitizing
  malformed input is the whole point of that path and there is no verbatim
  form worth preserving.

Worked examples:

| Raw entry           | Aliases                                    | Why |
|----------------------|---------------------------------------------|-----|
| `wing_MyProject`     | `wing_MyProject`                             | Already prefixed; case is not aliased, so no lowercased sibling. |
| `MyProject`          | `MyProject`, `wing_MyProject`                | Prefix dimension aliases; case preserved in both. |
| `project_alpha`      | `project_alpha`, `wing_project_alpha`        | Same as above, already-lowercase case is just not visible. |
| `My Project` (invalid `WingId`) | `wing_my_project` (via `WingId::normalized`) | No verbatim form exists to preserve, so sanitization applies. |

A request is authorized if it matches any alias a raw entry produces.

## Part 2 — Configuring a client

Clients (the CLI and the MCP server) read `federation` from
`~/.agentpalace/config.json`:

```jsonc
{
  "federation": {
    "remotes": [
      {
        "name": "work",
        "url": "https://palace.intra.example",
        "token_env": "AGENTPALACE_WORK_TOKEN",
        "timeout_ms": 5000
      }
    ],
    "default_mode": "local",
    "wings": {
      "wing_teamdocs": { "mode": "remote",   "remote": "work" },
      "wing_bigrepo":  { "mode": "combined", "remote": "work", "write": "local" },
      "wing_shared":   { "mode": "combined", "remote": "work", "write": "both" }
    },
    "kg": { "mode": "combined", "remote": "work", "write": "remote" }
  }
}
```

- Prefer `token_env` over an inline `token` so the secret stays out of the config
  file. If the named variable is absent at startup the loader **warns** and
  continues (falling back to inline `token`, or unauthenticated if neither is set)
  — local-only operation never breaks because of a missing remote token.
- `url` must be `http://` or `https://`; any other scheme fails config load.
- With multiple remotes, set `federation.default_remote` when `default_mode` is `remote` or `combined`, and name the remote explicitly on each non-local wing or coordination rule. This preserves routing that previously relied on single-remote inference.
- Locator-backed ingestion requires a matching `server.checkouts` directory.
  Missing mappings reject new batches; previously stored stale rows are unchanged.

### Route resolution precedence

First match wins:

1. Explicit per-wing rule in `federation.wings`
2. The `routing` block in the resolved project declaration (central registry
   first, with repository-local `agentpalace.yaml` as the compatibility override)
3. `federation.default_mode`
4. `local` (hard default when no federation config exists)

Then the diary hard-override is applied unconditionally (always local).

### Writes to drawers the local palace holds: label and correction lineage

One rule routes every MCP write for a drawer the local palace holds:
`agentpalace_correct_drawer` (a correction, and a withdrawal), `agentpalace_delete_drawer`
and `agentpalace_move_drawer`.

- **The drawer's own source label routes it**, as it routed the drawer's add. A drawer kept
  local by a `diary:` label is corrected, withdrawn, deleted and moved locally even in a
  `remote` or `write: both` wing: nothing is sent and nothing is queued. A move applies the
  label to both wings. A correction's targets must agree on this (see "A correction's
  targets must agree" below), so a correction is either wholly local or wholly routed by its
  wing. A withdrawal names the withdrawn correction's targets and replacement: if any of
  them is kept local, the withdrawal is, because sending is the harm.
- **A replacement routes by its correction lineage.** A correction's replacement is filed
  without a source label, so it shows no `source_file` in search or wake-up, and duplicate
  checks that compare source labels do not match it with the labelled drawer. Instead, a
  held drawer that is the replacement of a local correction is followed back to that
  correction's targets, and on through their own introducing corrections, using local
  records only. If a drawer on that lineage is kept local by its label (in every wing the
  write touches), so is the write. So the replacement of a `diary:`-labelled drawer, and its
  replacement in turn, is corrected, withdrawn, deleted and (once its correction is
  withdrawn) moved locally. The walk visits each drawer once, and passes through a drawer
  that was deleted since, because its correction records remain.
- **The walk fails closed.** It collects at most 4096 ancestors. A longer lineage is not
  searched to its end, and an unfinished search does not show that no label exists, so the
  correction, withdrawal, delete or move is refused with an error ("nothing was stored and
  nothing was sent") in a wing that writes to a remote. It is not sent on the wing's routing.
- **A correction's targets must agree.** In a wing that writes to a remote, one correction
  cannot name a target that is kept local (by its label or its lineage) together with one
  that is not. It is refused with `success: false`, `reason: "mixed_locality"`, listing
  `kept_local` and `not_kept_local`; nothing is stored and nothing is sent. In a `remote`
  wing a target the local palace does not hold counts as not kept local, because it lives
  on the remote; in a `write: both` wing such a target is simply missing
  (`targets_missing`). Kept wholly local, a mixed correction would be missing from the
  remote's copy of the other targets, and later corrections of them would be refused there
  (`head_mismatch`) after their content was sent. Sent, it would name a drawer that never
  left this palace. Correct each group in its own call. A retry under an explicit
  `operation_id` that already filed a correction is not checked again: it replays.
- **Known limit: deleted drawers carry no label.** Labels are read only from drawers the
  local palace still holds. If every labelled drawer on a lineage was deleted, nothing is
  left to keep the write local, and it follows the wing's routing again. In a `remote` or
  `write: both` wing, a correction of the replacement, a withdrawal, a delete or a move is
  then sent to, or queued for, the remote, with its reason and any new content. This covers
  a correction with a replacement whose labelled target was deleted, and a `retracted`
  correction whose only target was deleted. Delete does not refuse a drawer that is a
  target or replacement of a live correction, so delete the labelled drawer last: withdraw
  or correct first, and delete or move its replacement first.

The knowledge graph has its own rule (`federation.kg`) because KG facts are
entity-scoped, not wing-scoped — this is what enables the "main facts remote,
branch facts local" pattern.

### Per-project routing

A repo can declare its own route without editing the global config, via the
central project registry or the optional repository-local `agentpalace.yaml`:

```yaml
wing: wing_myproject
routing:
  mode: combined
  remote: work
  write: local
```

This sits at precedence step 2 — a global `federation.wings` rule for the same
wing still overrides it.

### `write: both` — durable local-first dual-write semantics

When `write: both` is configured, every federatable write operation follows a
**durable, local-first, asynchronous** protocol (issue #127):

1. **A durable intent is staged before the local mutation.** The MCP process
   persists a replication operation into its local outbox (SQLite,
   `replication_outbox`) *before* committing the local mutation. The outbox
   operation carries a stable `operation_id` (e.g. `outbox_…`) and an
   idempotency key derived from the mutation's identity, so a crash between
   "intent persisted" and "local write committed" is reconciled at startup,
   and a replayed call reuses the same intent instead of double-writing.
2. **Local write must complete first.** The local storage commit finishes
   before the intent is activated and made deliverable.
3. **The tool returns before any remote work.** The response carries a
   `replication` field typed as [`ReplicationStatus`](Config-Schema.md#replicationstatus):
   - `{"status": "queued", "remote": "<name>", "operation_id": "outbox_…"}`
     — the local write committed and the replication is durably queued. This is
     the *only* status the MCP tool reports for `write: both`; it never waits on
     the remote and never reports a remote outcome inline.
   Non-`both` routes and diary-local writes omit the `replication` field
   entirely.
4. **A background worker delivers asynchronously.** The MCP process runs a
   replication worker that claims due outbox operations and delivers them with
   the stable `operation_id` (so the remote can apply them idempotently — see
   [§1.4 REST surface](#14-rest-surface)'s `idempotent_mutations`
   capability note). The
   worker:
   - checks the remote advertises the `idempotent_mutations` capability before
     delivering;
   - retries **indefinitely** with bounded exponential backoff + jitter for
     retryable outcomes (unreachable-before-send, unknown outcomes, transient
     HTTP 408/425/429/5xx);
   - records authoritative permanent rejections (e.g. HTTP 401, semantic/content
     duplicate 409, capability missing) as a **terminal failure**;
   - preserves the delivery order of operations sharing the same
     `(destination_remote, ordering_key)`.
5. **Outcomes are observable, not inline.** Delivery progress — pending,
   leased, retryable counts, the backlog, the most recent terminal failures —
   is surfaced by `agentpalace_status` (and `agentpalace_wake_up`'s embedded
   status) under `replication.backlog` and `replication.recent_terminal_failures`.
   An operator can therefore answer "did my queued write actually replicate?"
   by reading the outbox state rather than by resubmitting the write.
6. **Startup reconciliation settles staged intents.** On `McpServer` start, any
   outbox intent whose local mutation never committed is cancelled; a committed
   mutation (its drawer/fact exists locally) is activated and delivered. This
   closes the crash window between intent persistence and local commit.
7. **Semantic/similarity duplicates are NOT convergence.** issue #127 forbids
   treating a 409 "content duplicate with a different remote `drawer_id`" as
   successful replication. Logical replay identity is the operation id + the
   stable `drawer_id`, not content similarity. If the remote authoritatively
   rejects a mutation whose drawer_id does not match the replica it already
   holds, the worker records a **terminal identity/content conflict** in
   `replication.recent_terminal_failures` rather than claiming convergence.
8. **Diary-local-only override still applies.** Even with `write: both`, diary
   targets (`wing_agents`, `diary` room, `diary:`-prefixed sources) are always
   local-only — routing resolves to local before `write: both` is detected, so
   no replication leg is attempted and the response carries no `replication`
   field. No config can federate diary content.

This applies to all federated write paths that go through the MCP tools:
- **Drawer writes** (`agentpalace_add_drawer`) — durable intent, local commit,
  queued remote delivery.
- **Drawer deletes** (`agentpalace_delete_drawer` on a locally-known drawer) — same
  protocol: durable intent, local delete, queued remote delivery.
- **KG fact adds** (`agentpalace_kg_add`) — durable intent, local commit, queued
  remote delivery.
- **KG fact invalidations** (`agentpalace_kg_invalidate`) — durable intent, local
  invalidation, queued remote delivery.
- **Drawer corrections and withdrawals** (`agentpalace_correct_drawer`, issue #156) —
  durable intent, local commit, queued remote delivery under the same correction,
  withdrawal and replacement IDs, with the "target missing" retry rule described in
  [Drawer corrections](#drawer-corrections-drawer_corrections_v1).
- **Drawer moves** (`agentpalace_move_drawer` between two `write: both` wings of one
  remote, issue #88) — durable intent, local move, queued remote delivery after the
  drawer's own add, with the same "target missing" retry rule; see
  [Drawer moves](#drawer-moves-drawer_moves_v1).

> **DeleteDrawer's remote fallback is unchanged.** Unknown drawer IDs are not
> `write: both`-routed: `agentpalace_delete_drawer` first deletes a *known* local
> drawer (applying the resolved `write` target, which is what produces durable
> replication for `both` routes). If the ID is not found locally it falls back by
> attempting deletion on ALL configured remotes (in deterministic name order), as
> before, and the response reports `applied_to: "remote:<name>"` with no
> `replication` field.
> An authoritative 404 advances silently. Other failures are retained while the
> fallback tries later remotes: a later success carries `skipped_failures`; if
> none succeeds, the first structured failure is returned with subsequent ones
> in `additional_failures`. No failure is collapsed into "Drawer not found".
>
> **Keyed delete retries replay the original intent.** Retrying a `write: both`
> delete with the same caller `operation_id` after the local drawer is gone (or
> after a restart) recovers the durable outbox operation by that key and returns
> its current state — `queued` with the same outbox `operation_id`, or the
> terminal `replicated`/`failed` outcome — instead of re-resolving the route from
> now-absent local drawer metadata and falling into the synchronous all-remote
> fallback. The outbox row is authoritative for the destination remote and state.
> A no-key second delete preserves the legacy fallback behavior.
>
> **Keyed add retries reuse the cancelled intent's pinned target.** A `write: both`
> add with a caller `operation_id` stages its durable intent — pinning the
> time-derived `drawer_id` in the payload — before the local commit; a failed local
> commit cancels that intent. Retrying the same caller `operation_id` with the same
> mutation recovers the pinned target from the outbox: the add commits under the
> original `drawer_id` and reactivates the original outbox operation instead of
> generating a fresh time-derived id, which would present a different
> entity/payload under the same idempotency key and be rejected by the outbox. A
> different mutation under the same `operation_id` still conflicts — key reuse with
> a different mutation remains an error.

**Retry safety now has a real backbone.** Previously "no retry was built in"
and replay safety relied on content-hash deduplication. Under issue #127 a
replayed tool call reuses the same outbox `operation_id`/idempotency key and
the remote applies it exactly once, while the background worker itself retries
transport/unknown failures with the same stable operation id forever. Fixing
the connectivity issue and letting the worker converge (or inspecting
`replication.recent_terminal_failures` for an authoritative rejection) replaces
"re-apply the write" as the operational remedy.

## Part 3 — Federated mining

Mining a project whose wing routes to a remote (`mode: remote`, or `mode: combined`
with `write: remote`) pushes the work to the hub instead of writing locally.

### How it works

1. The CLI runs the full local pipeline — discovery, chunking, byte/line offset
   computation, room detection — but **skips embedding and storage**.
2. It calls `GET /v1/info` and requires the `"ingest"` capability. An older server
   without the endpoint returns 404, surfaced as a clear "upgrade the remote"
   error.
3. Prepared files are sent to `POST /v1/ingest/batch` in batches capped at **64
   files or ~4 MiB of chunk text**, whichever comes first.
4. The **server** embeds each chunk with its own model and commits locator-backed
   drawers, filling `resolve_root` from `server.checkouts[wing]`.
5. Per-file results (`ingested` / `skipped_unchanged` / `failed`) and any warnings
   are aggregated into the mine summary.

```bash
# wing routes to a remote → this pushes to the hub
agentpalace mine /path/to/project

# preview what would be sent, no network calls
agentpalace mine /path/to/project --dry-run
```

### Machine-independent identity

The hub keys each file by `projects:{wing}:{blake3(repo_id)}:{relative_path}`,
where `repo_id` is the normalized `origin` remote URL (e.g.
`git@github.com:Acme/Repo.git` → `github.com/Acme/Repo`), or `wing:<name>` when no
remote is configured. Because the key is derived from repo identity rather than a
local checkout path, **two clients mining the same repo converge on identical
source keys and drawer ids** — no disjoint histories, and re-pushes dedupe cleanly.

Federated batches are always **canonical**: the hub stamps `view_name: None` on
every row it ingests, and the batch DTOs carry no view metadata. Branch views are
a purely local concept — see [Part 4](#part-4--branch-aware-mining).

### Failure behavior

- Remote unreachable (and mode is `remote` or `combined` with `write: remote`)
  → explicit error, no local fallback.
- Remote unreachable during `write: both` replication → local mine succeeds;
   the mine output reports a durable queue entry. The worker retries after recovery.
- Missing checkout, a different known HEAD, or mismatched/unreadable locator files
  → HTTP 409 `checkout_unavailable` with one actionable diagnostic, before any
  drawers in that batch are written. Previously completed batches are unchanged.
- Other bad single files → reported `failed` in the 200 response body; the rest of the
   batch still commits.
- Diary-shaped wing/room → rejected with HTTP 422.

### Checkout preflight (issue #91, Phase 1)

Servers advertise `ingest_preflight` in `GET /v1/info`. Before each synchronous
locator-backed batch, `RemoteClient` sends `POST /v1/ingest/preflight` with:

```json
{
  "wing": "wing_myproject",
  "commit_hash": "<full client commit, or null>",
  "files": [{"relative_path": "src/lib.rs", "file_hash": "<BLAKE3 hash>"}]
}
```

The endpoint requires the same ingest operation and wing scope as batch ingestion.
It accepts at most 128 files and rejects duplicate relative paths with HTTP 400
before checkout I/O; direct batch locator validation uses the same checks.
It sends no source text and returns `{"checkout_commit":"<HEAD or null>"}` on
success. When both commits are known they must match; every listed file must also
match its hash, including on dirty working trees. Git HEAD lookup has a five-second
timeout. Exported directories or unavailable Git metadata report a null commit;
file-hash validation still applies. Errors include a count and the first failing
file rather than a repeated message for every file. Unsafe relative paths use
the same containment checks as ingestion.

Older servers without this capability retain their existing client protocol.
Current servers also validate batches directly, so skipping preflight cannot
bypass the checkout requirement. Durable records skip client preflight to allow
receipt replay after checkout drift. Recovery of a write committed before its
receipt also uses stored receipt details and matching source metadata to finish
stale-drawer cleanup and receipt completion without reading the changed checkout.
Records that still need application must validate. Content-only batches and
removals need no checkout. Preflight
does not reserve or freeze a directory: later edits can still make locators stale.

Checkouts remain operator-managed in this phase. Automatic fetch and remote-side
mining (Phases 2–3) are not implemented. Update the remote checkout to the mined
commit/bytes, then retry; after a terminal durable rejection, run a fresh mine.
Existing `replication.ingestion` and `replication.recent_terminal_failures` in
status and wake-up expose the remaining replication work and its errors.

### Durable canonical mining (`write: both`)

Each mine invocation gets a stable batch ID. Each prepared file gets a stable record ID,
stored with its exact chunk payload and local recovery snapshot in `replication_outbox`
before the local source replacement starts. After local commit and stale-drawer cleanup,
the record becomes pending. The CLI reports `Remote replication: durably queued` and the
batch ID; it makes no network requests on this path. A local staging/storage error fails
the command; previously staged files remain recoverable. A crash before a file is staged
requires another mine to discover that file. A mine is not one atomic repository snapshot.

An unchanged re-mine retains the existing record and its retry state instead of staging
another copy. If nothing new is staged, the CLI reports `no new records; existing queue retained`
without claiming a new durable batch.

Keep `agentpalace serve` (HTTP or `--stdio`) running against the same palace and federation
configuration for delivery. Startup and periodic reconciliation finish staged local file
effects from their saved snapshots, without reading a changed or missing checkout. Recovery
and foreground ingestion use process-safe source locks. The receiver locks each source
through receipt completion; legacy batches release each file's lock before processing the
next file, so unrelated sources can progress independently. Lock files under `ingest-locks/`
are retained; their existence does not mean a process holds a lock.

The existing replication worker sends one file record per request. Individual durable
acknowledgements mean a partially delivered batch resumes only its unfinished records.
Retries use bounded exponential backoff and jitter, indefinitely for transport and transient
failures. Pending updates and removals for the same destination/repository/wing/path remain
in insertion order within the originating palace. Independent clients do not share a global
ordering clock.

The receiver advertises `resumable_ingest` and accepts optional request metadata:

```json
"replication": {"batch_id": "batch_...", "record_id": "ingest_...", "remove": false}
```

When present, `files` must contain exactly one record. IDs must be nonempty and at most
256 bytes. `remove: true` requires empty chunks and removes the source's drawers and
manifest. An empty replacement with `remove: false` retains an empty source manifest.
Receipts bind the record ID to the full request and authenticated identity: identical replay
returns the saved response, even after newer updates; changed payload/identity yields 409.
Pending receipts preserve old drawer IDs so interrupted cleanup also resumes. Legacy
requests without this metadata retain synchronous bulk behavior and require nonempty chunks.

Per-file outcomes include `ingested`, `skipped_unchanged`, `removed`, `failed`, and
`retryable`. Validation rejection is terminal; storage/embedding failures are retryable.
Unsupported capabilities and permanent HTTP rejection become inspectable terminal state.
After correcting a terminal problem, run a fresh mine to create new record identities.
Successful old records need no manual replay. Never delete the outbox or receipts to retry.

`agentpalace_status` and wake-up expose `replication.ingestion`: distinct pending, retryable,
failed and total batch counts, per-file state counts, oldest pending timestamp and age in
seconds. Pending includes staged, leased and retrying work; a batch with both unfinished
and rejected files counts as both pending and failed. Recent terminal failures include
batch ID, record ID and source path. Existing delivery phase metrics include these records.

Unlimited, complete canonical discovery also journals removals of previously mined local
sources that are no longer eligible. Limited or incomplete discovery does not sweep. This
does not delete remote-only historical files absent from the local manifest. Branch-view
and conversation mining remain local. `--batch-size` still controls local embedding batches;
durable delivery always acknowledges one file at a time. Recovery snapshots include prepared
content and embeddings only while staged. Activation atomically drops the local drawer snapshot
and old drawer IDs, retaining a compact effect fingerprint and source metadata for keyed replay
and diagnostics. Remote request content remains in the outbox; retain the full palace backup.

## Part 4 — Branch-aware mining

A branch-delta mine ingests only the files that differ from the default branch,
keeping the local palace in sync with ongoing branch work without re-ingesting the
repo. On a non-canonical checkout this is now the **automatic** behaviour — the
flag only forces it:

```bash
agentpalace mine /path/to/project            # auto: canonical on main, branch delta elsewhere
agentpalace mine /path/to/project --branch   # force a branch delta
agentpalace mine /path/to/project --full     # force a full canonical mine
```

- **Delta** = files changed vs the merge-base with the default branch
  (`origin/HEAD` → `main` → `master`, first that resolves) **plus** untracked
  files. Uncommitted edits are included by design.
- Subdirectory project roots are re-relativized; files outside the project root
  are dropped.
- Branch rows use the `projects-branch` source-key namespace, with the view name as
  its own key segment, so they never collide with a canonical mine of the same wing
  or with another branch view.
- Every run reconciles: drawers for files that have left the delta (reverted,
  merged, rebased away) are removed and reported as `Sources removed: N`. Files
  *deleted* on the branch become tombstones instead, so they keep shadowing the
  canonical snapshot.
- An **auto-detected** branch mine requires an existing canonical snapshot for the
  project; without one it fails and tells you to mine the canonical checkout first
  or pass `--full`. Explicit `--branch` / `--view` bypasses that guard.

> **Federated wings must bypass the guard explicitly.** The check queries the **local**
> palace only. On a wing routed `remote` (or `combined` with `write: remote`) the canonical
> snapshot lives on the hub, so the local lookup finds nothing and an auto-detected branch
> mine fails — even though the canonical data exists. The error's `--full` suggestion does
> not help here either: `--full` is a canonical mine, so it routes straight back to the
> remote and never creates the local snapshot the guard wants. Pass `--branch` or
> `--view <name>` explicitly instead; that marks the mine as deliberate and skips the guard.
- **Branch views are always local**, even for a `remote`/`combined` wing. That is
  the point: they are the local side of a combined wing.

See [Mined Storage → Repository views](Mined-Storage.md#repository-views) for the
detection rules, source-key layout, tombstones, and search-time overlay composition.

### Searching a view

`view` is a first-class search parameter in three places — the MCP `agentpalace_search`
tool, the federation wire (`SearchRequest.view`, forwarded to remotes), and the CLI
(`agentpalace search --view`). All three take the same values:

- omitted or `"canonical"` — canonical snapshots only
- `"<branch>"` — that branch composed over the canonical snapshot
- `"full"` — every stored repository view, searched independently

In the MCP and REST responses each result carries its own `view` field, absent for canonical
rows. **The CLI does not print it** — `render_search_results` shows wing, room, source,
score, and content only. That matters most for `search --view full`, where rows from
different views can share a source path and the terminal output gives you no way to tell
them apart; use `agentpalace_search` or the REST endpoint when you need to attribute a result
to a view.

> **Only `agentpalace_search` composes a view across a combined wing.** The CLI's
> `search --view` opens the local `StorageEngine` and never performs federation routing
> (see [Part 5](#part-5--federated-reads-wake-up-and-changes)). On the combined-wing setup
> below — canonical on the hub, branch delta local — `agentpalace search --view <branch>`
> returns only the local branch rows, because the canonical rows it would overlay live on
> the remote and the CLI never fetches them. Use the MCP tool for that query.

### The combined-wing team workflow

This is the intended end state of federation + locator storage + branch mining:

1. The team/CI mines the repository's **main** branch into the **remote** shared
   palace (a normal remote-routed `mine`). Done once for the whole team.
2. Each developer mines their **branch delta** into their **local** palace
   (`mine --branch`).
3. The wing is configured `combined`. Search merges both sides; `content_hash`
   deduplication means chunks identical between remote-main and local-branch are
   not double-counted. Pass `view: "<branch>"` to compose the local branch delta
   over the canonical index; without it, search returns canonical rows only.
4. With `write: both`, any additional writes (e.g. authored drawers or
   knowledge-graph facts) land in the local palace and are durably
   replicated to the shared remote, keeping both sides in sync without blocking
   the local workflow.

The result: every agent searches one wing and transparently sees shared main
knowledge overlaid with the local branch's in-progress changes, and writes
propagate to the shared palace when the remote is reachable.

## Part 5 — Federated reads, wake-up, and changes

> **Federated reads are an MCP-server capability.** The fan-out and merge below
> happen inside `agentpalace serve --stdio` (the tools your agent calls). The `agentpalace`
> `search`, `status`, and `wake-up` commands always operate on the **local**
> palace only — the CLI is federation-aware for **mining (writes)**, not for
> reads. To exercise federated reads, point an MCP client at `agentpalace serve --stdio` with
> the federation config, or call the hub's REST endpoints directly.

Through the MCP server, federated wings fan out across reads:

- **Search / taxonomy / wings / rooms / status** — combined wings merge local and
  remote; results and wings are annotated with origin/availability; a down remote
  becomes a warning, not a failure.
- **Search freshness** — the client resolves the effective `prefer` mode once (the
  tool argument, else its own `search.freshness.default`) and sends it to every
  remote, so each upgraded origin ranks with the caller's intent; each server
  applies its own `half_life_hours`. Freshness runs per origin before ranks are
  assigned, and the merge stays a pure rank interleave: scores are never compared
  across origins. A remote that does not advertise `search_freshness` returns
  semantic ranks, interleaved unchanged, and the response gains a `degradations`
  entry with `code: "freshness_unsupported"`. `filed_at`, `date` and `ingest_mode`
  travel end to end and are omitted (not guessed) when an older remote does not
  send them. A series split across origins can still show an older local item next
  to a newer remote one, because local goes first at each rank.
- **Duplicate checks on remote-only writes** — when the target remote advertises
  `duplicate_series`, the client skips its threshold-only preflight and lets the
  server classify; otherwise the preflight still runs and any remote match without
  a `relation` counts as blocking. `allow_near_duplicate` is forwarded on
  remote-only adds and on durable write:both replication, so a replica does not
  409 a drawer that was force-filed locally.
- **`agentpalace_wake_up`** — when federation is active, the response gains
  `remote_changes`: a per-remote map of the last 24 h of change events (each event
  carries `origin: "remote:<name>"`), with unreachable remotes shown as
  `{ "unreachable": true, "error": "..." }` and a `next_cursor` and
  `resume_cursor` per remote (the remote's own `GET /v1/changes` fields).
  Remote events are the first section the wake-up budget trims (issue #146): dropped
  events are counted in a top-level `remote_changes_omitted` object whose `retrieve`
  is the `agentpalace_get_changes_since` call (`since` and `limit` as wake-up used
  them) that returns the same remote pages; keep its events whose `origin` is
  `remote:<name>`. See
  [Wake-up response budget](Operator-Standard.md#wake-up-response-budget).
- **`agentpalace_move_drawer`** — follows the write routing of both wings: two local wings
  move locally, two `remote` wings of one remote move on that remote (`POST /v1/drawers/moves`),
  and two `write: both` wings of one remote move locally and replicate through the outbox.
  Any other pair is refused with `reason: "cross_palace_move"` and stores nothing. A drawer
  held only by a remote is moved by naming its wing in `from_wing`. See
  [Drawer moves](#drawer-moves-drawer_moves_v1).
- **`agentpalace_get_changes_since`** — merges local and remote change feeds,
  annotates origin, and accepts per-remote `cursors` for continuation. Each entry
  in `remotes` is `{ next_cursor, resume_cursor, count }`: `next_cursor` is
  non-null only while that remote has more pages, and `resume_cursor` is its
  always-present resume position (`null` from a remote without
  `changes_commit_order`). Either can be passed back in `cursors`. A remote that
  rejects a cursor as ahead of its log appears as `{ "unreachable": true, "error":
  "..." }` with that message; drop the cursor for that remote and read again.
  The local half of the tool still reads by `since` timestamp only.

> **Clock-skew caveat:** persist and pass back the per-origin cursors rather than
> comparing timestamps across machines. Cross-machine `occurred_at` ordering is
> best-effort display only.

## Part 6 — Dev testing locally

You can exercise the whole feature on one machine with two palaces — a hub and a
client — each with its own `config.json`. Use `AGENTPALACE_CONFIG_DIR` to give the
client its own `~/.agentpalace`-shaped directory instead of editing your real one.
The hub is pointed at its palace and token file with `--palace`/`--token-file`, but
it also needs a small config directory of its own: mined drawers are
locator-backed, so the hub must map `wing_demo` to a checkout of the project with
[`server.checkouts`](#12-configure-the-server-section-optional-but-recommended),
or it rejects the mine with HTTP 409 `checkout_unavailable`. The hub does the
embedding, so set
`AGENTPALACE_STUB_EMBEDDINGS` (deterministic vectors, no model download) on the
**hub** process — the client never embeds during a remote mine.

```bash
# 1. Hub palace, token file, and hub config. The project must be a Git checkout
#    whose agentpalace.yaml declares `wing: wing_demo`. On one machine the hub's
#    checkout can be the same directory the client mines; it must hold the same
#    committed bytes the client sends. Use an absolute path.
DEMO_PROJECT=/path/to/demo-project
mkdir -p /tmp/hub
echo '[{"token":"dev-token","name":"dev","enabled":true}]' > /tmp/hub/tokens.json
cat > /tmp/hub/config.json <<JSON
{
  "version": 1,
  "server": { "checkouts": { "wing_demo": "$DEMO_PROJECT" } }
}
JSON

# 2. Start the hub against the hub palace (stub embeddings for a fast offline run).
#    AGENTPALACE_CONFIG_DIR=/tmp/hub makes `serve` read /tmp/hub/config.json.
AGENTPALACE_CONFIG_DIR=/tmp/hub AGENTPALACE_STUB_EMBEDDINGS=1 \
  agentpalace --palace /tmp/hub/palace serve \
  --bind 127.0.0.1:8765 --token-file /tmp/hub/tokens.json &

# 3. Give the client its own config directory instead of touching
#    ~/.agentpalace/config.json — AGENTPALACE_CONFIG_DIR redirects config.json,
#    projects.json, and (by default) the client's own palace under it.
mkdir -p /tmp/client
cat > /tmp/client/config.json <<'JSON'
{
  "version": 1,
  "federation": {
    "remotes": [{ "name": "hub", "url": "http://127.0.0.1:8765", "token": "dev-token" }],
    "wings": { "wing_demo": { "mode": "remote", "remote": "hub" } }
  }
}
JSON
export AGENTPALACE_CONFIG_DIR=/tmp/client

# 4. Mine the project → pushes to the hub. The client does NOT embed here; the
#    hub does. AGENTPALACE_CONFIG_DIR must be set in this shell (or exported) so
#    the CLI picks up /tmp/client/config.json.
agentpalace mine "$DEMO_PROJECT"

# 5. Verify the hub received it. The CLI's own `search` only reads the LOCAL
#    palace, so query the hub directly over REST instead:
curl -s -X POST http://127.0.0.1:8765/v1/drawers/search \
  -H "Authorization: Bearer dev-token" -H "Content-Type: application/json" \
  -d '{"query":"something from the project","wing":"wing_demo","limit":5}'
```

To exercise federated **reads** (combined search, wake-up fan-out), point an MCP
client at `agentpalace serve --stdio` launched with `AGENTPALACE_CONFIG_DIR=/tmp/client` in its
environment (an MCP client typically sets this in its server-launch config, since
`agentpalace serve --stdio` has no config-directory flag) — the fan-out lives in the MCP
server, not the CLI.

The hub checks each batch against its `server.checkouts.wing_demo` directory
before storing anything. Without a mapping the mine fails with HTTP 409
`checkout_unavailable`; it also fails if the checkout's Git `HEAD` differs from the
client's commit or a mined file's bytes differ, so commit changes before
re-mining. The hub reads its config at startup: restart `serve` after editing
`/tmp/hub/config.json`.

Notes:
- `AGENTPALACE_STUB_EMBEDDINGS` is honored by the `agentpalace serve --stdio` binary and the CLI
  `serve` command. The CLI `mine`/`search` commands always use the real embedding
  provider — but a *remote-routed* `mine` does no client-side embedding at all, so
  the stub setting only matters on the hub. For a fully stubbed read path, run the
  MCP server with the env var set.
- The stub maps keyword-less text to a single vector, so give demo files distinct
  keyword clusters if you want them to rank apart.
- Project mining skips files and chunks whose trimmed text is under 50 bytes, so a
  demo project made of one-line files mines nothing (`Files ingested: 0`) rather
  than failing.

## Part 7 — Federated coordination

Issue #102 Stage 3 exposes [native coordination](Coordination.md) — tasks, addressed
messages, immutable artifacts and results, and the audit-event feed — over the same
`/v1/coordination/*` REST surface and scoped-token authorization used by everything
else in this guide.

As of issue #102 Stage 4, the client side is wired up too: `RemoteApi`, `FederationRouter`,
and the coordination MCP tools (`agentpalace_task_create` and friends) route to a configured
remote — see [Client-side coordination routing](#client-side-coordination-routing) below.

### Wing is the authorization key

A task's `wing` is what every coordination authorization check is ultimately about,
because messages, artifacts, and results carry no wing column of their own — they
reach it through their mandatory `task_id`, same as locally (see
[Coordination.md](Coordination.md)). Three rules cover all fourteen routes:

- **Task creation reads the wing from the request body.** `POST /v1/coordination/tasks`
  authorizes `(coordination_write, wing)` directly, the same as `POST /v1/drawers`
  does for `write` — a mismatched wing is a plain **403**. `parent_id` and every
  entry in `dependencies` are also resolved and authorized (as `coordination_read`)
  before the task is created: a candidate id in a wing the caller cannot see is
  rejected with the identical **404** an unauthorized-wing task lookup produces
  elsewhere on this surface (see the next bullet), specifically so this route
  cannot be used to probe whether a hidden id in another wing exists.
- **Every other route resolves the wing from the target record first.** `GET`/`claim`/
  `renew`/`transition` on a task look the task up and authorize against its `wing`;
  sending a message, filing an artifact, or storing a result looks up the `task_id`
  named in the request body and authorizes against *its* `wing`; getting one message,
  artifact, or result looks up that record and then its owning task. A caller who
  cannot see the resolved wing gets **404, not 403** — identical in spirit to
  `GET /v1/drawers/{id}` (§1.5) — so the response is never an existence oracle for a
  task in a wing the caller cannot see. A missing record and a wing-invisible record
  return the exact same 404 body; there is no way to tell them apart from outside.
- **`wing_agents` never federates, on any coordination route.** This is the same
  diary hard-override as everywhere else in this guide (§Concepts), applied
  unconditionally regardless of the token's scope. `POST /v1/coordination/tasks`
  with `"wing": "wing_agents"` fails config-independently with **422**
  `diary_not_federated`, same as `POST /v1/drawers`. Every other route — including
  a task that somehow already exists in `wing_agents` from before this rule — masks
  it as a plain **404** on a read, and returns the same 422 on a write (claim,
  renew, transition, message, artifact, or result). The inbox and event feeds never
  surface a `wing_agents` row, whether unfiltered or explicitly filtered to it.
- **The event feed and the inbox are aggregates, not lookups.** `GET /v1/coordination/events`
  and `GET /v1/coordination/inbox` can return rows from many tasks and many wings in
  one page, so — like `GET /v1/changes` and `GET /v1/rooms` — they filter their
  response down to the wings the caller can see rather than rejecting the request.
  An explicit `?wing=` filter that the caller cannot see yields an empty page, not a
  403. Every `coordination_events` row carries its own `wing` column, materialised
  from the owning task at write time and defaulting to `wing_unscoped` for rows that
  predate wings (see [Coordination.md](Coordination.md)) — so, unlike the generic
  `/v1/changes` feed, there is no "wing could not be determined" case to reason
  about; filtering fails closed simply because an unlisted wing is never in the
  visible set.
- **Filtering happens before the pagination cursor is computed, not after.** Wing
  visibility (and the `wing_agents` exclusion above) is enforced inside the storage
  query for both feeds, so an invisible row never reaches the `LIMIT`/cursor
  boundary in the first place. `next_cursor` is therefore always computed over the
  rows this caller can actually see: it cannot be used to learn whether a hidden
  wing has more rows than fit on the current page, or how many rows it has at all.
  An explicit `?wing=` naming an invisible or diary wing that genuinely has rows
  returns the identical `next_cursor: null` a wing with zero rows returns. See
  [Coordination-Phase-3-Design.md](Coordination-Phase-3-Design.md) (deviation 7).
- **An idempotency-key replay re-authorizes the record it actually returns.**
  `POST /v1/coordination/tasks`, `.../messages`, `.../artifacts`, and `.../results`
  are idempotent on `(actor, idempotency_key)`: replaying a key returns the
  originally-created record, on whatever wing it actually lives in — which is not
  necessarily the wing (or task) named in the replay request, e.g. if the caller's
  scope has since narrowed, or if it reuses a key across two different wings. Before
  serialising that returned record, the server re-checks the *returned* wing against
  the caller's current scope. When that check fails, the response is **409**
  `idempotency_key_conflict`, not the 200 the stale pre-write check might suggest,
  and not a 404 — acknowledging that the key already exists discloses nothing
  beyond what the caller already knows about its own identity, but the response
  names neither the wing nor any field of the record itself.

### Actor identity is derived, not claimed

Locally, a caller supplies its own actor string (`created_by`, `sender`, `worker`,
`actor`) and the host runtime is trusted to have asserted it truthfully. Over HTTP
that trust boundary does not exist, so the authenticated token identity is
authoritative: every actor-shaped field in a coordination request body is optional
and is treated as a *claim*, not a fact. The server computes the actual actor as

```
identity                      if the field is absent, or equals the identity
{identity}:{claimed}          if the field is present and differs from the identity
```

— the identical rule `POST /v1/drawers` already applies to `added_by`. A token
authenticated as `ci` that posts `{"created_by": "alice"}` gets a task recorded as
`created_by: "ci:alice"`, never `"alice"` — a remote caller cannot impersonate a
local actor. This applies to `created_by` (tasks, artifacts, results), `sender`
(messages), `worker` (claim/renew), and `actor` (transition, message ack).

A claimed value containing `:` is rejected with **400** rather than folded into
the `identity:claimed` string: `:` is the delimiter that string uses, so a claim
containing it would make the encoding ambiguous with a differently-named token —
e.g. a token named `ci` claiming actor `worker` would otherwise produce
`ci:worker`, identical to the principal of a distinct token whose *configured*
`name` literally is `ci:worker`. The other half of that ambiguity is closed by
rejecting `:` in a token's `name` at token-file load time — see
[Config Schema → `server.token_file`](Config-Schema.md#servertoken_file).
`recipient` on a message is **not** rewritten this way: it addresses a message to
someone, and does not itself assert who the caller is, so it is stored verbatim —
matching local behaviour.

`POST /v1/coordination/messages/{id}/ack`'s `actor` field is a deliberate exception
to the identity-derivation rule above, not an application of it. Storage requires
the final actor to equal the message's `recipient` **exactly** — and `recipient`,
per the paragraph above, is itself stored verbatim, never identity-prefixed. Running
the claimed ack actor through the same `{identity}:{claimed}` rule as every other
actor field therefore made a federated acknowledgement fail whenever the remote
token's identity differed from the recipient's name, since a prefixed string can
never equal an unprefixed one. The server instead uses the claimed actor **as-is**
when it exactly matches the message's `recipient` — proving you know the
(unauthenticated) address a message was already sent to, no stronger a claim than
the sender who chose that address in the first place — and falls back to the
ordinary `{identity}:{claimed}` derivation for any other claim, so a claim naming
some unrelated identity still cannot be recorded bare: it is either exactly the
recipient (allowed) or it gets prefixed and then fails the recipient-equality
check (rejected), never both. Only `actor` on the ack route works this way; `sender`
(message send) and every other actor-shaped field still follow the derivation rule
unconditionally.

### Cursors are opaque strings with no clock in them

`next_cursor` on `GET /v1/coordination/events` and `GET /v1/coordination/inbox` is a
string that encodes only `coordination_events.sequence` / the message's local
sequence — an `AUTOINCREMENT` integer, already monotonic per palace. Pass it back
verbatim; do not parse it, and do not do arithmetic on it. `GET /v1/changes` now
works the same way, with its own `cs1:<seq>` commit-sequence cursor (§1.4); its
older `"{rfc3339}|{rowid}"` cursors carried a timestamp and are accepted only as a
`since` bound. A bare sequence satisfies "cursors support restart-safe delivery
without relying on synchronized clocks" more directly than a timestamp-bearing
format. Cursors are per-origin: a cursor from one palace means nothing to
another, so a client combining several remotes keeps one cursor per remote (as
`agentpalace_get_changes_since` already does for the generic feed) rather than
comparing or merge-sorting them.

### Lease and expiry clocks belong to the palace that owns the task

`POST /v1/coordination/tasks/{id}/claim` and `.../renew` take a `lease_seconds`
duration, never a timestamp. Expiry — both for that lease and for a task's own
`expires_at` — is evaluated entirely by `CoordinationStore` using the palace's own
clock at the moment of the call. No route accepts or forwards a caller-supplied
timestamp for a lease or expiry decision, so nothing here depends on clocks being
synchronised across machines. This matches the non-goal in
[Coordination-Phase-3-Design.md](Coordination-Phase-3-Design.md): a task is
authoritative in exactly one palace, and that palace's clock is the only one that
gets a vote.

`lease_seconds` must be a positive integer no greater than 100 years' worth of
seconds; a value outside that range fails with **400** before the request reaches
storage. This bound exists because `now + lease_seconds` is ordinary date
arithmetic — a `lease_seconds` large enough to push the result past what a
timestamp can represent is rejected explicitly rather than the request failing in
an unspecified way.

### Revision and lease conflicts

A `claim`/`renew`/`transition` whose `expected_revision` no longer matches the
task's current revision, or that otherwise conflicts with the task's current state
or lease ownership, returns **409** with one of two `code` values in the body:

- `"revision_conflict"` — the expected revision is stale. The body also carries
  `expected_revision` and `actual_revision` (both integers), so the caller can
  decide whether to reload and retry without a second round trip. Retry is the
  caller's decision; the server never retries a conflicting write on its behalf.
- `"coordination_conflict"` — the write is not permitted regardless of revision:
  another worker's lease has not expired yet, checkpoint `executor_affinity` belongs
  to another executor (even after lease expiry), the task is in a terminal state, the
  requested state transition is not a valid one, or the caller is not the current
  owner. `expected_revision`/`actual_revision` are both `null` here — reloading
  will not change the outcome.

### Checkpointed yield and handoff

Task DTOs and list rows include optional `executor_affinity` (omitted when absent).
`owner` remains assigned during a yielded scheduling wait even though the lease
is cleared. `POST /v1/coordination/tasks/{id}/transition` accepts running to pending
with `details: {"reason":"next stage"}`. This emits `task_yielded`; a subsequent
claim by the assigned executor emits `task_resumed`. Affinity survives lease expiry.

An optional `details.checkpoint_handoff` object contains string fields `executor`
and `artifact_id`; null means no handoff. Non-null handoffs outside the yield
path (running or affine pending to pending) return 400, including from
`input_required`, without changing the task or recording a transition. The artifact must have role `checkpoint`
and belong to the task. The current owner explicitly chooses the checkpoint and
is responsible for its freshness and usability. The target must be the authenticated
token identity or `token-name:worker-name` within the same token namespace. Bare
local identities and other token namespaces are rejected with 400. Cross-token
handoff needs a separate receiver authorization workflow and is unsupported here.

For an affinity conflict, use the assigned executor or an explicit authorized
checkpoint handoff; waiting for lease expiry will never remove affinity. Any
wing-authorized actor may cancel yielded work. See [Coordination](Coordination.md#yielding-between-checkpointed-stages)
for retry, deadline, and cancellation behavior.

### A minimal example

```bash
# Create a task in wing_myproject
curl -s -X POST http://127.0.0.1:8765/v1/coordination/tasks \
  -H "Authorization: Bearer dev-token" -H "Content-Type: application/json" \
  -d '{"title":"index the repo","description":"...","wing":"wing_myproject","idempotency_key":"job-1"}'
# → {"task_id":"task_...","state":"pending","revision":0,"created_by":"dev",...}

# Claim it (worker identity comes from the token; expected_revision is CAS)
curl -s -X POST http://127.0.0.1:8765/v1/coordination/tasks/task_.../claim \
  -H "Authorization: Bearer dev-token" -H "Content-Type: application/json" \
  -d '{"expected_revision":0,"lease_seconds":300}'
# → {"state":"running","revision":1,"owner":"dev",...}
```

### Client-side coordination routing

Issue #102 Stage 4 wires the routes above into `RemoteApi`, `FederationRouter`, and the
coordination MCP tools (`agentpalace_task_create` and friends) documented in
[Coordination.md](Coordination.md), so an agent talking to its local MCP server can reach a
configured remote's coordination state the same way it already reaches remote drawers and KG
facts.

**Task discovery.** `GET /v1/coordination/tasks` and `RemoteApi::coordination_tasks`
use the additive `coordination_task_list` capability. Unfiltered lists are allowed
under the same SQL visibility rules as events. The MCP `agentpalace_task_list`
returns separate `remote_tasks` pages with independent cursors, and allocates
encoded byte budgets before requesting each page. See
[Task discovery](Coordination.md#task-discovery) for the projection, limits,
oversized-record policy, and independent-origin continuation arguments.

**The capability gate.** The original coordination methods on `RemoteClient` check the cached
`GET /v1/info` `capabilities` list for `"coordination"` before sending any request. A remote
that does not advertise it (an older, pre-Stage-3 server) fails with
`RemoteError::CapabilityMissing { remote, capability }` — a clear, non-degradable error naming
the remote and the missing capability, not a `404` that could be confused for "the record
doesn't exist." `RemoteApi`'s coordination methods all have default trait bodies returning this
same shape, so a test double or a future `RemoteApi` implementor that has no reason to support
coordination compiles and behaves the same way without implementing any of them.

**A separate routing table, and why.** `resolve_coordination_route(federation, wing)` reads a
dedicated `federation.coordination` table — the same shape as `federation.wings`, but a
different table, not a different lookup into the same one. A task is authoritative in exactly
one palace (see the no-multi-master non-goal in
[Coordination-Phase-3-Design.md](Coordination-Phase-3-Design.md)), so **`write: both` on a
`federation.coordination` entry is a hard config-load error** — sharing `federation.wings`
would mean that error retroactively broke any wing already configured for the documented,
encouraged dual-write-drawers workflow (see [Part 4](#part-4--branch-aware-mining)) the moment
that same wing also carried coordination traffic. The diary hard-override still applies exactly
as it does everywhere else: `wing_agents` coordination is always local, unconditionally,
regardless of any `federation.coordination` entry.

```jsonc
{
  "federation": {
    "coordination": {
      "wing_myproject": { "mode": "remote", "remote": "work" },
      "wing_shared":    { "mode": "combined", "remote": "work", "write": "local" }
      // "write": "both" here is rejected at config load, even though it is legal
      // (and common) on the equivalent federation.wings entry for the same wing.
    }
  }
}
```

When `agentpalace_task_create` omits `wing`, it uses the configured coordination default. If no
default is configured, it uses `wing_local_tasks`, whose coordination write route is pinned to
the local palace even when `federation.default_mode` is `remote` or `combined`. Explicit
`wing_local_tasks` is pinned locally by the same rule; other explicit wings continue through the
normal coordination routing rules unchanged.

**The routed wing is normalised before either the diary check or the table lookup runs.**
`agentpalace_task_create` calls `WingId::normalized` on the caller-supplied wing once, up front,
and uses that canonical value for the route decision *and* for the outgoing request (local or
remote) alike — a short or mixed-case spelling (`"agents"`, `"Wing_Agents"`, `"myproject"`) is
routed exactly as its canonical form (`wing_agents`, `wing_myproject`) would be. This matters
because `resolve_coordination_route`'s diary check and its `federation.coordination` map lookup
are both plain string comparisons against the canonical `wing_*` form; routing on a raw,
un-normalised string could otherwise let a short-form `wing_agents` spelling slip past the diary
hard-override, or let a short-form spelling of an operator's explicit `local`-pinned wing miss
the map and fall through to `default_mode`. `resolve_coordination_route` itself also normalises
defensively, so the guard holds even if some future caller forgets to normalise first; when the
given wing cannot be normalised at all, it resolves local rather than falling through to
`default_mode`, since a routing decision that gates data egress must fail closed, not open, on
an input it cannot canonicalize.

**`agentpalace_task_create` is the one wing-routed write.** It is also the only coordination
request that carries a wing at all — every other coordination tool (`agentpalace_task_get`,
`agentpalace_task_claim`, `agentpalace_message_send`, and so on) acts on an existing task,
message, artifact, or result ID, and none of them take a `wing` argument, so there is nothing
for `resolve_coordination_route` to resolve against. Those ID-keyed tools instead use a
**local-first, ID-discovery fallback**: local storage is tried first; on a miss, if coordination
federation is configured at all, the router tries each **candidate** remote in name order and
uses whichever one actually owns the record — mirroring `agentpalace_delete_drawer`'s existing "no
cross-palace ID mapping" reasoning exactly. The candidate set is every remote named by a
`federation.coordination[wing]` rule (across every wing — there is no wing to key a single
lookup by, so it is the union) plus `default_remote` when `default_mode` is non-`local`; a
remote configured only for drawer or KG federation, never referenced by coordination
configuration at all, is skipped entirely rather than probed and misread as a coordination
failure. This fallback fires independent of any *specific* wing's resolved mode — it is not
gated by a `combined`/`remote` rule for the record's own wing, since that wing is not yet known
when the fallback starts — but it does require coordination federation to be configured at all:
either `federation.coordination` has at least one entry, or `default_mode` is non-`local` (which
is what `resolve_coordination_route` itself falls through to for any wing without an explicit
entry). A palace that federates drawers only, with an empty `federation.coordination` table and
`default_mode: local`, never sends a coordination ID lookup to any remote — a configured remote
alone is not enough.

**Reads and writes agree that a `404` and a missing `coordination` capability both mean "not
this palace, try the next candidate"; they part ways on everything else.** Both a `404`-shaped
rejection and `RemoteError::CapabilityMissing` are a *definitive* answer of absence — "no such
record" and "I don't implement coordination at all", respectively, the latter read live from
the candidate's own `/v1/info`, independent of how `federation.coordination` describes it, so a
candidate remote can still turn out not to run coordination at all. Neither is a sign the
configured remote is broken, so both fallbacks skip past them to the next candidate. For a
**read** (`agentpalace_task_get`, `agentpalace_message_get`, `agentpalace_artifact_get`,
`agentpalace_result_get`), a genuinely-degradable `Unreachable` remote is *also* skipped — the
federation-wide "reads degrade" rule, so one down remote never blocks discovery through the
others — but every remaining error from a candidate — wrong credentials or an incompatible API
version — means that *configured* remote is broken in a way that cannot be read as "absent",
and is raised as a tool error instead of being folded into `{"found": false}`; a caller must be
able to tell "this record genuinely does not exist anywhere" apart from "your token is wrong"
or "this remote is on an incompatible protocol version" — cases where the record might still
exist and reporting absence would be a lie. For a **write**
(`agentpalace_task_claim`/`_renew`/`_transition`, `agentpalace_message_send`,
`agentpalace_message_acknowledge`, `agentpalace_artifact_put`, `agentpalace_result_put`), every error
other than `404`/`CapabilityMissing`, including an unreachable remote, is terminal: unlike a
read, a write cannot afford to guess past a candidate it could not get a definitive answer from,
since guessing wrong could create a second, divergent record for the same task on the wrong
palace. (An earlier revision of this fallback pair put `CapabilityMissing` in the read side's
terminal set instead of its skippable one, contradicting the write side and hard-erroring every
coordination read against a remote that simply predates coordination support; see deviation 21
in [Coordination-Phase-3-Design.md](Coordination-Phase-3-Design.md).) A read that finds the
record on a remote annotates the response with `origin: "remote:<name>"`; a write that lands on
a remote reports `applied_to: "remote:<name>"`. `agentpalace_task_claim`/`_renew`/`_transition`'s
successful remote response nests the task under `"task"`, exactly like the local shape
documented below — `{"success": true, "task": {...}, "applied_to": "remote:<name>"}` — so a
caller never has to special-case which palace served the write.

**The ID-discovery read fallback probes candidates sequentially, one at a time, stopping at the
first success — this is deliberate, not an oversight left over from before the fan-outs went
concurrent.** `agentpalace_inbox_read`/`agentpalace_coordination_events` fan out concurrently because
they are aggregate reads: every candidate's answer is wanted, so nothing is lost by asking them
all at once. `coordination_read_fallback` is a discovery lookup for one record: the moment a
candidate answers, the search stops, so a candidate after the winner is never contacted in the
first place. Making it concurrent would not change what is returned — only what is sent: every
configured coordination candidate would receive the id being looked up on every local miss,
unconditionally, including the remotes that never had the record. Per this document's governing
invariant that memory never leaves the user's control by default, broadcasting a caller's query
id to remotes with no answer to it is a real data-minimisation regression, bought only with
latency on a path that already runs after a local miss — exactly the case local-first ordering
exists to keep off the network. Sequential order is load-bearing here, not incidental.

`agentpalace_inbox_read` and `agentpalace_coordination_events` are the exception to the exception:
being aggregate, cursor-paginated feeds (like `agentpalace_get_changes_since`), they always read
local and fan out concurrently, with a per-remote cursor, to every remote in
`FederationRouter::coordination_candidates()` — **not** every configured remote; a remote wired
up only for drawer or KG federation, never named by any `federation.coordination` rule, is
skipped entirely, the same candidate set the ID-discovery fallbacks above use (see
`coordination_candidate_remotes`). Results are reported under `remote_messages`/`remote_events`
— never routed by a single wing's rule, and never merged into the local page — matching
`changes_fanout`'s `{unreachable, error}` isolation contract for genuine failures (one down
remote never blocks a healthy one). A candidate that answers `CapabilityMissing` — decided live
from its own `/v1/info`, so a remote named by a coordination rule can still turn out not to run
coordination at all — is reported as `{"capability_missing": true, "capability": "coordination",
"error": "..."}` instead: it declined correctly, it is not down, and conflating the two shapes
would send an operator investigating a healthy remote for an outage that never happened.
`agentpalace_coordination_event_get` — a single audit event by exact ID — has no remote
counterpart at all: Stage 3 never exposed `GET /v1/coordination/events/{id}`, only the paginated
feed, so it stays local-only.

Being aggregate reads, these two never go through `resolve_coordination_route`, so they carry
their own guards rather than inheriting its — placed inside
`FederationRouter::coordination_inbox_fanout`/`coordination_events_fanout` themselves (both now
built on the shared `coordination_candidates()` iterator every candidate-narrowed loop in
`federation.rs` uses) so no future call site can add a fan-out read without them:

- **The same coordination opt-in gate as the ID-discovery fallbacks.** `has_remotes()` alone
  (true whenever *any* remote is configured for *anything* — drawers, KG, anything) is not
  enough to fan out a coordination read; the fan-out also requires
  `coordination_federation_enabled()` — an explicit `federation.coordination` entry, or
  `default_mode` itself non-`local`. A palace that federates drawers only, with an empty
  `federation.coordination` table and `default_mode: local`, never sends a recipient name or
  wing filter to any remote on `agentpalace_inbox_read` or `agentpalace_coordination_events` — a
  configured remote alone is not enough, exactly as for the ID-keyed fallbacks above.
- **Only coordination candidates are contacted at all**, per the candidate-set narrowing
  described above — a remote configured for drawers/KG only never receives a coordination fan-out
  query, regardless of `has_remotes()` or `coordination_federation_enabled()`.
- **`wing_agents` never reaches a remote through either feed.** When the requested `wing`
  normalises (via `WingId::normalized`, so `"agents"`/`"Wing_Agents"`/`" wing_agents "` all
  count) to `wing_agents`, both methods skip the remote fan-out entirely and return an empty
  result map — the local page still returns normally, just with no `remote_messages`/
  `remote_events` entries, the same shape a healthy config with zero configured remotes
  produces. A wing argument that fails to normalise at all fails CLOSED the same way
  (suppressed, not fanned out) rather than falling through un-filtered. A request with no
  `wing` argument at all is unaffected — there is no wing to protect against in an unfiltered
  aggregate read.

**Continuing a federated page uses `remote_cursors`, not `cursor`.** The local `cursor`
argument on `agentpalace_inbox_read`/`agentpalace_coordination_events` only advances the local
page. Each remote's own page is continued independently by echoing back its
`remote_messages.<name>.next_cursor` / `remote_events.<name>.next_cursor` from the previous
response inside a `remote_cursors: {"<name>": "<cursor>"}` object argument — the same
per-remote-map shape `agentpalace_get_changes_since`'s `cursors` argument already uses. Treat
each value as opaque; do not parse it or reuse it against a different remote. `remote_messages`/
`remote_events` is an empty object whenever coordination federation is not configured for the
requested wing (including the diary wing) or no remotes are configured at all — an empty map
there does not mean pagination finished, only that no remote was queried in the first place.

**Revision conflicts cross the wire intact.** A `409 revision_conflict` from a remote — from a
`claim`/`renew`/`transition` discovered via the ID-fallback above — decodes into
`RemoteRevisionedWrite::Conflict { actual_revision }` rather than an `Err`, and the MCP tool
reports it via the same `{"success": false, "conflict": {"expected_revision": ..., "actual_revision": ...}}`
shape a local conflict already uses (see [Part 7 → Revision and lease
conflicts](#revision-and-lease-conflicts)). A `409 coordination_conflict` (a live lease held by
someone else, a terminal task, an invalid transition) has no revision pair to report and stays
a hard error — AgentPalace never retries a conflicting write on the caller's behalf, locally or
federated.

### Discovering coordination routing

Every routing decision documented above except one can be inspected without side effects:
drawer routing shows up in `wing_availability`, configured remotes show up in
`agentpalace_status`, and `/v1/info` lists capabilities. Coordination routing was the exception —
the only way to learn where `agentpalace_task_create` would put a task in a given wing was to
create one, and coordination has no delete. Issue #125 closes that gap with a
`coordination_availability` map, a sibling to `wing_availability` rather than a change to it,
returned by the same four discovery tools whenever federation has remotes configured:

```jsonc
{
  "wing_availability":         { "wing_code": "combined", "wing_myproject": "local" },
  "coordination_availability": { "wing_code": "remote:work", "wing_myproject": "local", "wing_tasks": "local" }
}
```

The dedicated `agentpalace_coordination_wings` tool supplements this partial discovery. It reports
locally known coordination wings from local task/event records and configured routes, always
including the effective default, with each wing's effective write destination, default marker,
and provenance. Legacy `wing_unscoped` rows are excluded because that reserved wing is not a
usable named coordination wing. This is a local read and does not exhaustively scan remote
palaces.

- `agentpalace_status`, `agentpalace_list_wings`, `agentpalace_list_rooms`, and `agentpalace_get_taxonomy`
  all emit it, exactly like `wing_availability`.
- **`coordination_availability` reports the effective *write target* — `"local"` or
  `"remote:<name>"` — not the routing *mode*.** This is the one place it deliberately diverges
  from `wing_availability`, which reports the mode (`"local"` / `"remote:<name>"` /
  `"combined"`) verbatim. For drawers, `"combined"` is a complete, meaningful answer: `write:
  both` is a real, supported drawer configuration (dual-write plus dual-read). For coordination
  it would not be: a task is authoritative in exactly one palace, so `federation.coordination`
  rejects any rule that would resolve to `write: both` at config load, and a wing that falls
  through `default_mode: combined` with no explicit coordination rule places every task
  *locally* even though its resolved *mode* is `Combined`. Reporting the mode there would print
  `"combined"` for a wing whose tasks always land locally — answering the one question this map
  exists to answer (where will my task go?) incorrectly for exactly that case. `wing_tasks`
  above illustrates it: with no explicit `federation.coordination` entry, it falls through to
  `default_mode: combined` and is reported as `"local"`, matching where `agentpalace_task_create`
  actually places its tasks.
- Each entry is resolved by calling `resolve_coordination_route` followed by the same
  `resolve_write_target` helper `agentpalace_task_create` uses to turn a resolved route into an
  actual write destination — never a second implementation of either. That precedence has
  already produced three separate bugs in this file when re-derived on a parallel code path
  (the coordination opt-in gate, the diary override, and the candidate-set narrowing each landed
  on one of two paths and missed the other — see the deviations in
  [Coordination-Phase-3-Design.md](Coordination-Phase-3-Design.md)), so the availability map
  reuses both wrappers instead of re-deriving the chain.
- The key set is the union of the local wing names, `federation.wings`, and
  `federation.coordination`. Drawer and coordination routing are deliberately separate tables
  (see [`FederationConfigV1::coordination`](../crates/agentpalace-config/src/federation.rs) for
  why), so the same wing can legitimately answer differently in each map — `wing_code` above is
  `combined` for drawers but `remote:work` for coordination. Including `federation.wings` in the
  key set (not just `federation.coordination`) means a wing configured only for drawers still
  gets a coordination answer (it falls through to `default_mode`, as `wing_tasks` does above);
  the reverse — a wing named only in `federation.coordination`, holding no drawers — is visible
  too, which `wing_availability`'s key set never allowed.
- `wing_agents` always reports `"local"` in `coordination_availability`, unconditionally — the
  same hard override `resolve_coordination_route` applies everywhere else, not a special case in
  the availability map itself.
- Per-wing coordination *reads* (task/message/artifact/result lookups after a local miss) do
  not vary by mode the way writes do — `coordination_candidate_remotes` is a union across every
  `federation.coordination` rule plus the default remote, tried in name order regardless of
  which wing the record turns out to belong to. Placement is therefore the only per-wing
  coordination semantic there is, and `coordination_availability` reporting the write target
  loses no information a per-wing read behaviour would need.
- Choosing a destination explicitly at `task_create` time, rather than discovering it here, is
  a related but separate capability and is not part of this change.

## Mixed versions: 0.2 and 0.3

A 0.2 client can use a 0.3 server, and a 0.3 client can use a 0.2 server. The federation API
version is `1` in both. 0.3 changed no existing route, and every member it added to an
existing request or response is optional. What 0.3 added is gated on five capabilities that a
0.2 server does not advertise: `provenance_v1`, `replica_origin_v1`, `changes_commit_order`,
`drawer_corrections_v1` and `drawer_moves_v1`.

"0.2" here means 0.2.23, the release this was checked against.

This section is about two palaces of different versions talking over HTTP. Opening one palace
directory with an older build is a different case and is not supported: see
[Release Scope](Release-Scope.md#03--downgrading-a-palace-that-03-has-written-to).

### A 0.2 client with a 0.3 server

Every call a 0.2 client makes works as before. What the client can notice:

- **Search.** A result's `provenance` is in [provenance format 1](Provenance.md#the-object-format-1);
  the client passes it through unchanged. The server applies its own corrections to search,
  so the client gets the corrected results, without the `replaces` and `retracted` members,
  which it does not know.
- **Replicas.** A `write: both` add from a 0.2 client names no origin, so the server records
  itself as the palace where the content was first filed.
- **Change feed.** Cursors look like `cs1:<seq>`; the client passes them back unchanged. A
  cursor saved before the server was upgraded is read as a `since` time, which can deliver
  some events again and never skips one. The feed can carry three event types the client has
  not seen before: `drawer_corrected`, `drawer_correction_withdrawn` and `drawer_moved`. See
  [the change feed](#the-change-feed-get-v1changes).
- **Corrections and moves.** A 0.2 client has no tool for either.

### A 0.3 client with a 0.2 server

Everything 0.2 has works. Each 0.3 feature the server lacks is refused with an error that
names it, or is left out; none is silently dropped.

| 0.3 feature | Against a 0.2 server |
|---|---|
| `agentpalace_correct_drawer`, `agentpalace_move_drawer` | Refused before anything is sent, with an error that names the missing capability. In a `write: both` wing a remote known to lack the capability is refused before anything is stored locally. See [corrections](#drawer-corrections-drawer_corrections_v1) and [moves](#drawer-moves-drawer_moves_v1). |
| An add with `source_author` or `source_refs` | Refused, because the server would drop the attribution. A remote-only add fails with `InvalidParams`. A `write: both` add fails up front when the remote is known to lack `provenance_v1`; otherwise the replication worker records `CapabilityMissing` as a terminal failure at delivery. |
| An add without those members, KG writes, deletes, mining | Work. A replica is sent without `origin_palace_id` and `origin_filed_at`, so the server is its origin. See [replica origin](#replica-origin-replica_origin_v1). |
| Search | Works. The server's results pass through uncorrected, and their provenance is what [following provenance across hops](Provenance.md#following-provenance-across-hops) describes for an older remote. |
| `agentpalace_get_drawer` | Works: the fallback to a remote uses `GET /v1/drawers/{id}`, which 0.2 serves. |
| Change feed | Works with the server's older cursors. That remote's `resume_cursor` is `null`, and its feed is not in commit order. |

## Troubleshooting

### `remote '<name>' is unreachable ... writes do not fall back to local`
The hub is down or the URL/port is wrong. Federated writes with `write: remote`
intentionally do not fall back — fix connectivity or switch the wing to a
different target. For `write: both`, the local write still succeeds; check the
`replication` field on the MCP tool response for the failure detail.

### `remote '<name>' does not support the ingest capability`
The hub is an older build without `POST /v1/ingest/batch`. Upgrade the server.

### `remote '<name>' does not support the 'coordination' capability`
The hub is an older build without the `/v1/coordination/*` routes (pre-issue-#102-Stage-3).
Every coordination MCP tool checks this before sending a request — see [Client-side
coordination routing](#client-side-coordination-routing) — and fails with this error rather
than a confusing 404. Upgrade the server.

### `federation.coordination.<wing> may not use write: both`
A hard config-load error: coordination cannot be dual-written to two palaces because a task is
authoritative in exactly one (see the no-multi-master non-goal in
[Coordination-Phase-3-Design.md](Coordination-Phase-3-Design.md)). Use `write: local` or
`write: remote` on the `federation.coordination` entry instead — the identical `write: both`
setting on the corresponding `federation.wings` entry, for drawers, is unaffected and stays
legal.

### `federation.coordination.<key> is not in canonical wing form`
A hard config-load error: `federation.coordination` keys must already be in canonical `wing_*`
form (trimmed, lowercased, `wing_`-prefixed) — the error names the canonical spelling to use.
This is deliberately not auto-corrected: a non-canonical key never matched any resolved,
normalised wing before this check existed, so it was already inert (silently falling through to
`default_mode`), and silently rewriting it would activate a rule that was dead in the config as
written. Fix the key to its canonical form. `federation.wings` keys are not checked this way.

### Search results from a remote wing are all stale placeholders
Check whether the mapped source files have moved or changed since mining. Older
servers could also store locators with an empty root; current servers reject new
locator batches without a checkout. Adding a mapping does not rewrite stored
locator roots. Legacy empty-root rows need to be removed and mined again;
an unchanged re-mine alone can skip those rows.

### Config load warns about a missing token env var
`token_env` names a variable that is not set. Export it, or the client proceeds
unauthenticated (fine against a server with an unauthenticated entry, otherwise
401s on protected routes).

### A remote-routed write returns 422
The target is diary-shaped (`wing_agents` / `diary` room / `diary:` source). Diary
is local-only by design; no config can federate it.

### A request returns 403 with code `forbidden`
The token authenticated fine but its `scopes` do not grant the operation or wing
the request needs — distinct from a 401, which means the token itself was
missing, unrecognised, or disabled. Check the token's `scopes` entry in the
server's token file: either the `operations` list is missing the one the route
needs, or none of its `wings` cover the target wing (`"*"` covers every wing).
See [1.5 Authorization scopes](#15-authorization-scopes). `GET /v1/drawers/{id}`
and `DELETE /v1/drawers/{id}` mask this as 404 instead — see the same section.

### `version != 1` on the server
The server only accepts config schema version `1`. See
[Config Schema](Config-Schema.md).

### A coordination write returns 409 with code `revision_conflict`
The `expected_revision` you sent no longer matches the task's current revision —
another writer moved it since you last read it. The response body's
`actual_revision` field is the current value; `GET` the task (or use it directly)
and retry with that revision if the retry is still appropriate. See
[Part 7 → Revision and lease conflicts](#revision-and-lease-conflicts).

### A coordination write returns 409 with code `coordination_conflict`

If the task has `executor_affinity` assigned to another executor, use that executor
or arrange an explicit checkpoint handoff. Lease expiry cannot resolve this cause.
The lease-wait guidance below applies only to a live-lease conflict without affinity.

The write is not permitted regardless of revision: another worker's lease on the
task has not expired, the task is in a terminal state, the requested state
transition is invalid, or you are not the task's current owner. Retrying with a
fresher revision will not change the outcome — wait for the lease to expire (or
have the current owner release it) before claiming, or re-check the task's state
before transitioning. See [Part 7 → Revision and lease conflicts](#revision-and-lease-conflicts).

### A coordination route returns 404 for a task/message/artifact/result I know exists
Your token's `scopes` do not grant it visibility into that record's wing, or the
record lives in `wing_agents` (see [Part 7 → Wing is the authorization
key](#wing-is-the-authorization-key)). Per design this looks identical to the
record genuinely not existing, so check the token's `scopes` entry for the wing in
question rather than assuming the ID is wrong.

### A coordination write returns 422 with code `unscoped_not_federated`
The task (or the task owning the message/artifact/result you targeted) is still
parked on `wing_unscoped` — the reserved backfill wing coordination rows get
when they predate wings, assigned automatically by the storage upgrade path
(see `CoordinationStore::ensure_schema`). There is no real wing on such a
record to authorize federation against, so every write, claim, and idempotent
replay against it is refused outright (issue #102 Stage 8), mirroring the way
`wing_agents` diary content is refused with `diary_not_federated`. A **read**
against a `wing_unscoped` record is masked as 404 instead, so the 422 never
becomes an existence oracle. It is also never returned by a fan-out fallback
(`coordination_write_fallback`/`coordination_task_revisioned_fallback` in
`agentpalace serve --stdio`) as a soft miss — it surfaces as a hard tool error there,
deliberately, because the record is confirmed to exist on that remote. The
remedy is to move the task to a real wing (there is currently no in-place
re-home operation; recreate it under the wing you want it federated from) —
`wing_unscoped` itself can never be federated, no matter what
`federation.coordination` says about it.

The two refusals part company on one path: an **idempotent replay** whose
stored record turns out to be on the diary wing is masked as 409
`idempotency_key_conflict`, whereas an unscoped one returns this typed 422.
That is deliberate. The 409 masking exists so a replay cannot be used to probe
for records in wings the caller is not allowed to see, and `wing_unscoped` is
refused to *every* caller regardless of scope — so there is no authorization
state to disclose, and the only thing the 422 reveals is the actionable fact
that the stored task needs re-homing. See `authorize_replay_wing` in
`crates/agentpalace-server/src/lib.rs`.

### A coordination write returns 409 with code `idempotency_key_conflict`
You replayed an `idempotency_key` your token has used before, but the record
storage originally created for it lives in a wing your token cannot currently see
— most often because its `scopes` narrowed since the original write, because
the same key was reused across two different wings, or because the stored
record lives in the `wing_agents` diary wing, which no token can reach over
federation. The response deliberately does not say which wing or repeat any of
the record's content. See [Part 7 → Wing is the authorization
key](#wing-is-the-authorization-key). Use a distinct `idempotency_key` per wing
to avoid this.

One replay case is *not* masked this way: if the stored record is on
`wing_unscoped`, the response is [422 `unscoped_not_federated`](#a-coordination-write-returns-422-with-code-unscoped_not_federated)
rather than this 409, because that wing is refused to every caller and so
discloses no authorization state.

### A coordination claim/renew returns 400 for `lease_seconds`
`lease_seconds` must be a positive integer no greater than roughly 100 years'
worth of seconds. See [Part 7 → Lease and expiry clocks belong to the palace that
owns the task](#lease-and-expiry-clocks-belong-to-the-palace-that-owns-the-task).

### A coordination write returns 400 for a claimed actor field
A `created_by`/`sender`/`worker`/`actor` claim containing `:` is rejected — that
character is reserved for the `identity:claimed` encoding the server builds when
a claim disagrees with the authenticated token identity. See [Part 7 → Actor
identity is derived, not claimed](#actor-identity-is-derived-not-claimed).

## HTTP MCP endpoint

`agentpalace serve` also exposes `POST /mcp` using stateless Streamable HTTP
(protocol `2025-03-26`). It calls the same tool dispatcher as
`agentpalace serve --stdio`, including lineage binding and configured federation routing.
Requests require `Authorization: Bearer <token>`, `Content-Type: application/json`,
and `Accept: application/json, text/event-stream`. Only unrestricted tokens (no
`scopes` field) can access this full local tool surface; scoped tokens retain their
REST permissions and receive 403 on `/mcp`. HTTP MCP represents trusted local-operator
access, including local files and host assertions; do not issue these tokens to
clients that should have only REST access. All requests with an Origin header are
rejected, so this endpoint supports native MCP clients rather than browser clients.

The endpoint returns JSON for requests and 202 for notifications. GET returns 405:
there are no unsolicited SSE events, session IDs, or resumable streams. If provided,
`MCP-Protocol-Version` must be `2025-03-26`. Stdio retains its existing `2024-11-05`
protocol and needs no token file. HTTP and stdio are alternative modes of the same
executable; start separate processes if both transports are needed concurrently.
