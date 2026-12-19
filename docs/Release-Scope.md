# Rust v1 Release Scope

This document defines the first Rust release surface for `agentpalace`.

## In Scope

### Executable and runtime

- `agentpalace` (`agentpalace.exe` on Windows): CLI, HTTP, and stdio MCP
- Statically linked ONNX Runtime 1.23.2 and upstream license notices

### CLI commands frozen for v1

- `init`
- `mine` — canonical, branch-delta (`--branch` / `--view` / automatic detection), and
  remote-routed mining; see Federation
- `project` — `register`, `show`, `list`, `remove`, `export` against the central registry
- `prune` — scoped deletion of mined project data from the local palace
- `search` — including `--view` scoping over repository views
- `status`
- `wake-up`
- `setup` — register the MCP server with detected AI coding tools
- `maintain` — one-shot maintenance pass (compact, prune, optimize)
- `serve` (HTTP MCP plus federation REST, or `--stdio`; see Federation below)
- `chat` — `serve`, `wait`: a loopback-only web chat between one person and local agents,
  stored as coordination tasks and messages in the local palace; agents reply with
  `agentpalace_message_send`

Full flag reference: [CLI Surface](CLI-Surface.md).

### Storage shape frozen for v1

- Palace root contains `storage.sqlite3` for operational state.
- Palace root contains `lancedb/` for drawer vectors and retrieval data.
- `storage.sqlite3` also contains provider-neutral agent lineages, self-observations
  (provisional, candidate, and reviewed), review history, and model/harness migration records
  used to compile identity packets.
- Mined project files are stored as **locator rows** (byte/line ranges resolved lazily from
  the checkout), tagged with **repository-view metadata** so canonical snapshots and branch
  deltas coexist and compose at search time. See [Mined Storage](Mined-Storage.md).

### Maintenance

- Enabled by default; runs in the background of the HTTP hub (`serve`) and on demand via
  `agentpalace maintain`. Three tiers — vector-index optimization, fragment compaction,
  version retention — coordinated by a cross-process SQLite advisory lease. See
  [Operator guide](Operator-Standard.md#maintenance).

### Runtime profiles frozen for v1

- `balanced`
- `low_cpu`

### MCP tool surface (75 tools)

| Tool | MCP profile |
|---|---|
| `agentpalace_wake_up` | memory |
| `agentpalace_status` | memory, coordination |
| `agentpalace_remote_auth_start` | memory, coordination |
| `agentpalace_remote_auth_status` | memory, coordination |
| `agentpalace_list_wings` | memory |
| `agentpalace_coordination_wings` | coordination |
| `agentpalace_list_rooms` | memory |
| `agentpalace_get_taxonomy` | memory |
| `agentpalace_get_aaak_spec` | memory |
| `agentpalace_kg_query` | memory |
| `agentpalace_kg_add` | memory |
| `agentpalace_kg_invalidate` | memory |
| `agentpalace_kg_timeline` | memory |
| `agentpalace_kg_stats` | memory |
| `agentpalace_traverse` | memory |
| `agentpalace_find_tunnels` | memory |
| `agentpalace_graph_stats` | memory |
| `agentpalace_search` | memory |
| `agentpalace_check_duplicate` | memory |
| `agentpalace_add_drawer` | memory |
| `agentpalace_delete_drawer` | memory |
| `agentpalace_move_drawer` | memory |
| `agentpalace_correct_drawer` | memory |
| `agentpalace_get_drawer` | memory |
| `agentpalace_diary_write` | memory |
| `agentpalace_diary_read` | memory |
| `agentpalace_diary_update` | memory |
| `agentpalace_get_changes_since` | memory |
| `agentpalace_identity_read` | memory |
| `agentpalace_identity_update` | memory |
| `agentpalace_task_create` | coordination |
| `agentpalace_task_list` | coordination |
| `agentpalace_task_get` | coordination |
| `agentpalace_task_claim` | coordination |
| `agentpalace_task_renew` | coordination |
| `agentpalace_task_transition` | coordination |
| `agentpalace_message_send` | coordination |
| `agentpalace_message_get` | coordination |
| `agentpalace_message_acknowledge` | coordination |
| `agentpalace_inbox_read` | coordination |
| `agentpalace_artifact_put` | coordination |
| `agentpalace_artifact_get` | coordination |
| `agentpalace_result_put` | coordination |
| `agentpalace_result_get` | coordination |
| `agentpalace_coordination_event_get` | coordination |
| `agentpalace_coordination_events` | coordination |
| `agentpalace_skill_propose` | coordination |
| `agentpalace_skill_get` | coordination |
| `agentpalace_skill_versions` | coordination |
| `agentpalace_skill_list` | coordination |
| `agentpalace_skill_record_outcome` | coordination |
| `agentpalace_skill_promote` | coordination |
| `agentpalace_skill_retire` | coordination |
| `agentpalace_skill_reviews` | coordination |
| `agentpalace_delegation_span_start` | coordination |
| `agentpalace_delegation_span_get` | coordination |
| `agentpalace_delegation_span_close` | coordination |
| `agentpalace_delegation_spans_for_task` | coordination |
| `agentpalace_delegation_checkpoint_append` | coordination |
| `agentpalace_delegation_checkpoint_get` | coordination |
| `agentpalace_delegation_trace` | coordination |
| `agentpalace_lineage_set` | memory |
| `agentpalace_self_observation_propose` | memory |
| `agentpalace_self_observation_review` | memory |
| `agentpalace_identity_packet` | memory |
| `agentpalace_migration_record` | memory |
| `agentpalace_a2a_agent_card` | coordination |
| `agentpalace_a2a_task_import` | coordination |
| `agentpalace_a2a_task_export` | coordination |
| `agentpalace_a2a_message_import` | coordination |
| `agentpalace_a2a_artifact_import` | coordination |
| `agentpalace_mcp_tasks_get` | coordination |
| `agentpalace_mcp_tasks_update` | coordination |
| `agentpalace_mcp_tasks_cancel` | coordination |
| `agentpalace_mcp_tasks_import` | coordination |

#### MCP capability profiles

`agentpalace serve --mcp-profile <memory|coordination|full>` (stdio and HTTP) selects which
of these tools one server offers. The column above gives each tool's profile:

- `memory`: 34 tools, the 31 marked `memory` plus the 3 marked `memory, coordination`.
- `coordination`: 44 tools, the 41 marked `coordination` plus the same 3 shared tools.
- `full`: all 75 tools. This is the default and the surface of a server started without the
  flag.

`tools/list` returns the profile's tools in the order of the table. A `tools/call` for a tool
outside the profile gets the same error as a name that is not a tool (`-32601`,
`Unknown tool: <name>`) and does no work. Descriptions and responses are the same under every
profile, so some text names a tool that the profile does not offer: under `coordination`, the
`protocol` text in `agentpalace_status` names memory tools, and the descriptions of
`agentpalace_inbox_read` and `agentpalace_coordination_events` name
`agentpalace_get_changes_since`. A new tool must be given a profile in
`crates/agentpalace-mcp/src/profiles.rs`, or the crate does not compile. See
[CLI Surface](CLI-Surface.md#serve) for the flag and `agentpalace setup --mcp-profile`.

The nine protocol-adapter tools (`agentpalace_a2a_*`, `agentpalace_mcp_tasks_*`) translate between
AgentPalace coordination records and the A2A and `io.modelcontextprotocol/tasks` wire models
(issue #102 Stages 9-10). They are all local-only: the import tools translate *and* persist,
which is a two-write sequence (the record, then the raw wire envelope stored as a
`protocol_envelope` artifact) with no remote transaction available to make it atomic, so no
remote path is offered rather than one that can half-apply. Neither adapter has an HTTP surface
of its own; this tool surface is the only entry point.

`agentpalace_search` results carry temporal context: `filed_at` (UTC; for mined rows the mining
time), `date` when an authored or event date was recorded, and `ingest_mode`; the response
carries `retrieved_at` and the effective `prefer` mode. `prefer` (`relevant` | `balanced` |
`recent`; default from `search.freshness.default`, shipped as `relevant`) adds a bounded ranking
lift for newer drawers without changing `similarity`. `agentpalace_add_drawer` and
`agentpalace_check_duplicate` classify each match as `exact`, `series_update` (a new run of a
recurring snapshot, which is filed rather than refused) or `near_duplicate`;
`agentpalace_add_drawer` accepts `allow_near_duplicate` and reports series members under
`similar`.

The palace graph tools (`agentpalace_traverse`, `agentpalace_find_tunnels`,
`agentpalace_graph_stats`; issue #132) group the local palace's drawers by room name; a room in
two or more wings is a tunnel, and the `general` room is left out. Each room, tunnel, traversal
step and tunnel summary carries `origin`: `mined` when every drawer in the room was written by
repository mining (ingest mode `projects` or `projects-branch`, so the room is a mined
directory), otherwise `curated`. One hand-filed drawer makes a room curated; conversation
mining (`convos`), `mcp`, `diary`, `federation_write` and every other mode count as curated.
- `agentpalace_traverse` still returns a bare array of steps, the start room first (hop 0).
  Within each hop, steps are ordered curated before mined, then by wings shared with the room
  they were reached from (`connected_via`, descending), wings the room spans (descending),
  drawer count (descending) and name. A room reachable from several rooms of the previous hop
  is reached from the one it shares most wings with. `limit` (default 50, clamped to 1-200)
  caps the steps returned, the start room included; when steps are cut, the start step
  carries `omitted` with how many. `include_mined` (default `true`) set to `false` lists and
  walks curated rooms only (the start room is always listed). Before 0.3 the order within a
  hop was drawer count, and the cap was a fixed 50.
- `agentpalace_find_tunnels` orders tunnels curated before mined, then by wings descending,
  drawer count descending and name; `include_mined` (default `true`) set to `false` drops
  mined tunnels. Before 0.3 it ordered by drawer count.
- `agentpalace_graph_stats` lists at most 10 `top_tunnels`, now **curated tunnels only by
  default**; `include_mined: true` ranks mined tunnels after them. It adds `mined_rooms` and
  `mined_tunnel_rooms`; `total_rooms`, `tunnel_rooms` and `total_edges` still count every room.

The graph is derived from projected drawer columns (wing, room, hall, date, ingest mode) and
reused while the drawer data is unchanged; see
[Mined Storage → Palace graph snapshot](Mined-Storage.md#palace-graph-snapshot).

Drawer results carry provenance format 1 (issue #157, see [Provenance.md](Provenance.md)).
Every `agentpalace_search` result, local or remote and legacy rows included, and every
`agentpalace_check_duplicate` match has a `provenance` object. It records:
- `held_by`: the palace that answered;
- `content_origin`: where the content was first filed, and on a replica when;
- `filed`: time, mode, owner status (`authenticated`, `local` or `unknown`), the
  credential and the caller-asserted agent, kept apart;
- `source`: file, author, references, date, staleness;
- `upstream`: a remote's own object, kept verbatim unless it was translated without loss, when
  it is `null` (issue #213).

`agentpalace_add_drawer` accepts optional `source_author` and `source_refs` (at most 256 bytes;
128 refs of at most 2048 bytes each). A remote or `write: both` target must advertise
`provenance_v1`, or the add fails rather than dropping them. Every new local drawer, whether
written by add, diary write or mining, stores its provenance. `agentpalace_status` reports the
palace's stable `palace_id`. Provenance describes where material came from; no field grants
permission.

`agentpalace_correct_drawer` (issue #156) marks authored or diary drawers `superseded`,
`corrected` or `retracted` without erasing them; mined drawers cannot be corrected. Superseded
and corrected file a replacement drawer in the first target's wing and room, exactly as
`agentpalace_add_drawer` files one; `action: "withdraw"` undoes a correction. A target that is
already corrected needs an `expected_heads` entry naming its head, and retries replay through an
`operation_id` (derived from the request when omitted). `agentpalace_search` then shows a
correction's current account in place of its targets (with `replaces` and, when it carries a
replaced drawer's score, `similarity_source: "replaced"`), drops retracted matches into a
`retracted` list without bodies, returns a drawer edited after correction as itself with
`correction.target_changed: true`, and marks a hit whose replacement was deleted with
`replacement_missing: true`. Swaps and drops can return fewer than `limit` results.
`agentpalace_check_duplicate` and the add path's refusal attach a `correction` member to a
corrected match. `agentpalace_get_drawer` reads one drawer by ID with its correction history,
including corrected and retracted drawers. Wake-up reports `drawer_corrected` and
`drawer_correction_withdrawn` events. Corrections follow the wing's write routing: a
`remote`-routed wing sends the correction (or withdrawal) to the remote, which must advertise
`drawer_corrections_v1` or nothing is stored, and a `write: both` wing files it locally and
replicates it through the outbox under the same correction and replacement IDs (the tool takes an
optional `wing` for targets or corrections only a remote holds). A remote with the capability
applies its own corrections to search; combined search merges `replaces` and `retracted` with
their `origin`, and an older remote's results pass through uncorrected. `agentpalace_get_drawer`
falls back to the configured remotes for an ID the local palace does not hold and reports which
palace answered (`origin`). See [the design](design/156-correction-supersession.md),
[Federation.md](Federation.md#drawer-corrections-drawer_corrections_v1) and
[Provenance.md](Provenance.md).

`agentpalace_move_drawer` (issue #88) moves one drawer to another wing and/or room (`room`
omitted keeps its room) in one atomic LanceDB write, so the drawer is in exactly one wing at every
moment; before it, the only way to move content was delete-then-add, which left it in no wing
between the two calls. The drawer keeps its ID, content, embedding, `filed_at`, `added_by` and
provenance; nothing is re-embedded, and no provenance history entry is added. A drawer ID is
opaque: the wing and room inside a generated ID are where the drawer was first filed. The
response carries `moved`, `wing`, `room`, `from_wing` and `from_room`; a drawer already in the
requested place returns `moved: false` and writes nothing. Refusals store nothing and return
`success: false` with `reason` `not_found`, `target_not_movable` (diary entries, and mined or
source-backed drawers, which the next mining run would recreate in their old place) or
`drawer_in_correction` (a target or replacement of a pending or unwithdrawn correction, named by
`correction_id`). Moving into the `diary` room or the `wing_agents` wing is an invalid argument.
A move records two `drawer_moved` change events, `direction: "out"` in the old wing and room and
`direction: "in"` in the new, each naming only its own side; wake-up shows them as "moved drawer
X out of wing/room" and "into wing/room". A move never changes which palaces hold a drawer, so
the drawer's wing and the destination wing must be stored in the same palaces: two local wings
move locally; two wings routed `remote` to the same remote send the move to that remote
(`POST /v1/drawers/moves`, which must advertise `drawer_moves_v1` or nothing is sent), and its
answer is returned with `applied_to`; two `write: both` wings of the same remote move locally and
replicate the move through the outbox (a remote known to lack the capability is refused before
anything is stored). Any other pair is refused with `reason: "cross_palace_move"` and nothing is
stored. The tool takes an optional `from_wing` for a drawer only a remote holds; it never
overrides the wing of a drawer the local palace holds (`drawer_in_another_wing`). There is no CLI
command or wing-level rename for moves in this release. When `agentpalace_add_drawer` refuses an
exact copy held by a local drawer in another wing, the refusal's `hint` names
`agentpalace_move_drawer` when that move would be supported; duplicate detection itself is
unchanged and stays palace-wide. See [Mined-Storage.md](Mined-Storage.md#moving-a-drawer) and
[Federation.md](Federation.md#drawer-moves-drawer_moves_v1).

`agentpalace_diary_update` replaces a diary entry's body and/or summary in place,
keeping its id; diary reads and wake-up order and window entries by their last update
(`last_updated_at`). Diary tools remain local-only.

`agentpalace_wake_up` returns a bounded briefing (issue #146). The whole response targets
`budget_bytes` (default 16384, clamped to 4096–262144) and reports what it kept and dropped in a
top-level `budget` object. The diary keeps the newest `max(diary_max, diary_limit)` entries
(`diary_max` default 20, at most 100); `diary_limit` stays a minimum. Dropped entries are
listed by count with a `retrieve` tool call. To support that call, `agentpalace_diary_read`
accepts an inclusive `until` bound and `agentpalace_status` accepts `failure_limit` (default 10,
at most 100). **Compatibility:** existing arguments and response members keep their meaning.
The default response is now bounded, so a busy day no longer returns every diary entry in the
window; pass larger `budget_bytes` and `diary_max` to get more. Policy and measurements:
[Operator guide](Operator-Standard.md#wake-up-response-budget).

The five self-continuity tools are local-only. `agentpalace_wake_up` compiles the MCP-bound or
palace-default lineage into an identity packet; model-facing calls cannot select or override it.
See [Self-Continuity Across Models](Self-Continuity.md).

The eight skill-registry tools and the seven delegation-telemetry tools are local-only and
are not federated. The coordination task, message, artifact, result, and event tools are
federation-aware as of issue #102 Stage 4, opt-in per wing via `federation.coordination`:
`agentpalace_task_create` routes
by the task's wing; every other ID-keyed tool (get/claim/renew/transition, message send/get/ack,
artifact/result put/get) tries local storage first and falls back to each configured remote in
name order on a local miss; and the two aggregate feeds (`agentpalace_inbox_read`,
`agentpalace_coordination_events`) always read local and, when coordination federation is
configured at all, fan out concurrently to the remotes a `federation.coordination` rule names
(plus the default remote when `default_mode` is not `local`), each with its own cursor. A read
filtered to `wing_agents` never fans out, on either feed. `agentpalace-server` exposes the same records over `/v1/coordination/*` under
the same scoped-token authorization as every other route. See
[Native Coordination](Coordination.md), [Federation](Federation.md#part-7--federated-coordination),
[Skill Registry](Skill-Registry.md), and [Delegation Telemetry](Delegation-Telemetry.md).

`agentpalace_coordination_wings` is a local discovery read. It lists the union of wings observed
in local coordination tasks and events, wings named by configured coordination routes, and the
effective default wing (even when the local palace has no coordination rows). Each entry reports
the effective write destination (`local` or `remote:<name>`), an `is_default` marker, and
provenance markers (`configured`, `in_use`, and `built_in`) identifying configured routes or a
configured default, local records, and the built-in fallback. The list describes locally known
scope; legacy `wing_unscoped` rows are excluded as a reserved pre-wing marker; it does not perform
an exhaustive scan of remote palaces.

### Federation

Added after the initial v1 freeze; now part of the shipped surface.

- `agentpalace-server` — Axum REST server exposing a palace, started via
  `agentpalace serve`. Bearer-token auth; `GET /v1/health` is public.
- `agentpalace-remote` — HTTP client (`RemoteApi` trait + `RemoteClient`).
- `agentpalace-federation` — shared wire DTOs.
- REST surface under `/v1`: `info`, `drawers` (search, check_duplicate, add, list,
  get, delete), `kg` (query, facts, facts/invalidate, timeline, stats), `taxonomy`,
  `wings`, `rooms`, `changes`, `ingest/batch` (bulk mined-chunk ingest), and — added in
  issue #102 Stage 3 — `coordination` (tasks: create/list/get/claim/renew/transition; messages:
  send/get/ack, inbox; artifacts: put/get; results: put/get; events: the cursor-paginated
  audit feed). See [Federation §1.4](Federation.md#14-rest-surface).
- Client routing (`federation` config section): per-wing and KG `local` / `remote`
  / `combined` modes with `write` target `local` / `remote` / `both`;
  durable local-first dual-write with **asynchronous, queued replication** in
  `both` mode (issue #127): the tool commits locally and returns
  `replication.status: "queued"` with a stable `operation_id`, a background
  worker delivers idempotently, and outcomes surface via `agentpalace_status`
  (`replication.backlog` / `replication.recent_terminal_failures`) and
  `replication.phase_metrics`; federated mining and `mine --branch` branch-delta
  mining.
- Structured federation outcomes (issue #127 review hardening): direct `write:
  remote` mutations whose outcome is unconfirmed return a structured
  `outcome: "unknown_outcome"` result (remote + stable `operation_id` + safe-retry
  guidance) rather than a generic internal error, and a keyed `write: both` delete
  retried after the local delete replays the original queued/terminal outbox state
  by the caller `operation_id`. Combined reads report partial failures both as
  legacy string `warnings` and as a machine-actionable `degradations` array
  (`code`, `remote`, `kind`, `error`, `classification`).
- MCP read fan-out: combined search/taxonomy/status, plus `remote_changes` in
  `agentpalace_wake_up`, remote merge in `agentpalace_get_changes_since`, and (issue #102 Stage 4)
  `remote_messages`/`remote_events` in `agentpalace_inbox_read`/`agentpalace_coordination_events`.
- Commit-ordered change feed (issue #191, 0.3): `GET /v1/changes` pages by commit sequence and
  every response carries an always-present `resume_cursor` next to `next_cursor` (capability
  `changes_commit_order`). `agentpalace_get_changes_since` reports each remote as
  `{ next_cursor, resume_cursor, count }` (or `{ unreachable: true, error }`); `resume_cursor` is
  `null` for a remote that predates the capability, and either cursor can be passed back in
  `cursors`. `agentpalace_wake_up`'s `remote_changes` entries carry the same two fields. See
  [Federation §1.4](Federation.md#the-change-feed-get-v1changes).
- Routing discovery (issue #125): when federation has remotes configured, `agentpalace_status`,
  `agentpalace_list_wings`, `agentpalace_list_rooms`, and `agentpalace_get_taxonomy` each include a
  `wing_availability` map (drawer routing *mode*, `federation.wings`, values `"local"` /
  `"remote:<name>"` / `"combined"`) and a sibling `coordination_availability` map (the effective
  task *write target*, `federation.coordination`, values `"local"` / `"remote:<name>"` only —
  `"combined"` cannot occur here because a coordination route can never resolve to `write:
  both`), both keyed by wing name. The two maps can disagree for the same wing — drawer and
  coordination routing are independent tables — and `coordination_availability`'s key set
  includes wings named only in `federation.coordination` (no drawers, no `federation.wings`
  entry), which `wing_availability` never surfaces. See
  [Federation → Discovering coordination routing](Federation.md#discovering-coordination-routing).

See [Federation](Federation.md) for the full guide.

## Breaking Changes

Changes that alter an already-shipped surface, newest first. A consumer written against the
previous shape must be updated; nothing here is additive.

### 0.3 — downgrading a palace that 0.3 has written to

This is about opening one palace directory with an older binary. A 0.2 palace and a 0.3 palace
talking over federation is a different case and works in both directions: see
[Federation → Mixed versions](Federation.md#mixed-versions-02-and-03).

Downgrading is not supported, and nothing prevents it. The migration runner of an older binary
applies the migrations it knows and does not check for ones it does not know, so the older
binary opens the palace. This is what it then does, besides the change-feed behaviour described
under [change feed ordered by commit sequence](#03--change-feed-ordered-by-commit-sequence-issue-191):

- **Drawers written by 0.3 cannot be read.** Every drawer 0.3 files locally (add, diary write,
  mining) stores provenance with the owner status `local`, and hub rows carry `credential`. An
  older binary rejects both. A read that returns such a drawer fails as a whole with
  `invalid drawer provenance`.
- **A provisional self-observation breaks reads of its lineage (issue #155).** Migration
  `0016_provisional_self_observations` adds the status `provisional`. An older binary decodes
  every observation of a lineage before it filters by status, so while one row has that status,
  listing the lineage's observations and compiling an identity packet from them fail with
  `unknown self-observation status`. Expiry rewrites nothing, so an expired provisional row
  still has the status; only promoting or retiring it changes it.
- **Corrections are ignored (issue #156).** An older binary does not read the
  `drawer_corrections` tables. A superseded or corrected drawer and its replacement both come
  back as ordinary results, and a retracted drawer comes back with its body. The correction
  rows themselves are left as they are.
- **Queued corrections and moves are failed (issues #156, #88).** An older replication worker
  cannot decode a queued correction or move. Once it reaches the remote it marks the operation
  failed (`invalid durable replication payload`) and does not deliver it.

The same holds for a process of an older binary that still has the palace open when a 0.3
process starts writing to it. When upgrading, restart every process that has the palace open.
Back up before upgrading, and do not downgrade a palace that 0.3 has written to.

### 0.3 — `agentpalace_wake_up` returns a bounded response (issue #146)

Arguments and response members keep their meaning. What changed is how much comes back when
the caller asks for nothing more:

| | Before | After |
|---|---|---|
| Whole response | each section sized on its own, no overall limit | targets `budget_bytes` (default 16384, clamped to 4096–262144), reported in a top-level `budget` object |
| Diary | every entry in the window | the newest `max(diary_max, diary_limit)` entries (`diary_max` default 20, at most 100) |
| `status.wings` in wake-up | every wing | the 30 wings with the most drawers; `total_drawers` stays exact |
| `latest_changes` | could repeat an event shown under `current_project` | does not repeat it |
| `status.replication.recent_terminal_failures` in wake-up | one entry per failed operation | one entry per group of remote and `last_error`, at most 5 groups, each with `count` and `newest_failed_at`; `agentpalace_status` still lists operations |
| Over the budget | nothing dropped | whole entries are dropped, oldest first within each section, from `remote_changes`, `latest_changes`, the replication failure groups, `status.wings`, `current_project.changes` and last the diary, never below each section's floor |

Identity, the identity packet, the protocol and AAAK text and `palace_id` are never trimmed.
Each section that dropped entries says how many and gives a `retrieve` call that returns them.

**Migrating:** a caller that relied on receiving every diary entry of the window passes a
larger `budget_bytes` and `diary_max`, or follows the `retrieve` call of the `diary.omitted`
object. Policy: [Operator guide](Operator-Standard.md#wake-up-response-budget).

### 0.3 — a new self-observation is active by default (issue #155)

| | Before | After |
|---|---|---|
| `agentpalace_self_observation_propose` without `provisional` | files a `candidate`, which shapes no identity packet until it is promoted | files a `provisional` observation: it is in the next compiled packet, labelled tentative, and lapses after 14 days unless it is promoted or retired |
| Identity packet | promoted observations; candidates only with `include_candidates: true` | the same, plus a `provisional_observations` section that is in the default packet |

**Migrating:** pass `provisional: false` to file a plain candidate as before. Existing
candidates and promoted observations are unchanged: the migration changes no row's status. See
[Self-Continuity → Compatibility](Self-Continuity.md#compatibility).

### 0.3 — palace graph order and `top_tunnels` (issue #132)

| | Before | After |
|---|---|---|
| `agentpalace_traverse`, order within a hop | drawer count, then name | curated rooms before mined ones, then wings shared with the room they were reached from, wings spanned, drawer count and name |
| `agentpalace_traverse`, size | a fixed cap of 50 steps | `limit` (default 50, clamped to 1–200); when steps are cut, the start step carries `omitted` |
| `agentpalace_find_tunnels`, order | drawer count, then name | curated tunnels before mined ones, then wings, drawer count and name |
| `agentpalace_graph_stats` `top_tunnels` | the 10 tunnels with the most drawers, mined rooms included | the 10 highest-ranked curated tunnels; mined tunnels are listed after them only with `include_mined: true` |

**Migrating:** a caller that wants mined tunnels in `top_tunnels` passes `include_mined: true`.
`total_rooms`, `tunnel_rooms` and `total_edges` still count every room. `agentpalace_traverse`
and `agentpalace_find_tunnels` also take `include_mined`, which defaults to `true` there; pass
`false` to leave mined rooms out.

### 0.3 — change feed ordered by commit sequence (issue #191)

The response shape is additive (`resume_cursor` is a new field; `next_cursor` keeps its meaning,
non-null only while more pages exist), but four behaviours of `GET /v1/changes` changed:

| | Before | After |
|---|---|---|
| Feed order and cursor position | `(occurred_at, rowid)`; an event that committed late with an earlier timestamp could fall behind a cursor and never be delivered | commit sequence (`change_log.seq`); `occurred_at` is display data and the `since` filter only |
| `since` together with `cursor` | `since` ignored | both apply |
| Cursor strings | `<rfc3339>\|<rowid>` | `cs1:<seq>`; a legacy cursor is still accepted and read as `since = <its timestamp>`, which can re-deliver events and does not skip them (see [Federation §1.4](Federation.md#the-change-feed-get-v1changes)) |
| Cursor past the end of the log (log reset, or palace restored from an older backup) | empty page, forever | 400 `invalid_params` saying to discard the cursor and start again from a full read. Best-effort only: once new writes carry the restored log past the cursor, the follower resumes silently and misses the events between the restore point and its cursor, so after a restore followers must be told to discard their cursors |

**Migrating:** treat cursors as opaque, as before. A follower that wants to keep its place
after catching up should store `resume_cursor` instead of falling back to a `since` timestamp.

**Storage and downgrade:** migration `0013_change_log_commit_sequence` rebuilds `change_log`
with a `seq INTEGER PRIMARY KEY AUTOINCREMENT` column, setting `seq` to each row's old `rowid` so
existing order is kept. It runs automatically, in the same single transaction as every other
pending migration, the first time a 0.3 binary opens the palace. The migration runner only
applies migrations it knows and does not check for unknown ones, so an older binary still opens
an upgraded palace: its change-log writes leave out `seq` and SQLite assigns it, and its
`(occurred_at, rowid)` feed reads `seq` as `rowid`. While an older server is running, its feed has
the old ordering race and issues legacy cursors, and it rejects `cs1:` cursors as invalid (400),
so followers must restart from a full read or a `since` timestamp. The other things an older
binary does with an upgraded palace are listed under
[downgrading a palace that 0.3 has written to](#03--downgrading-a-palace-that-03-has-written-to).

Migration `0015_change_log_fixed_width_occurred_at` (issue #215) rewrites `change_log.occurred_at`
into a fixed-width UTC form so that `since` filters and timestamp order are chronological; see
[Mined Storage → Change log](Mined-Storage.md#change-log). The new form is still RFC 3339, so an
older binary reads it. An older binary still writes the old variable-width form, and the
migration does not run again, so rows it writes into an upgraded palace keep the old within-a-
second comparison problem against their neighbours.

### 0.3 — drawer search `origin` spelling and provenance shape (issue #157)

| | Before | After |
|---|---|---|
| Remote result `origin` in combined `agentpalace_search` | bare remote name, e.g. `"demo"` | `"remote:demo"`, the spelling the change feed and wake-up already used |
| Remote result `provenance` | the hub's redacted `ProvenanceResponse`, passed through; absent on legacy rows and on every local result | provenance format 1 on every result; the hub's own object (old or new shape) is kept verbatim under `provenance.upstream`, except a current hub's one-hop object translated without loss, where `upstream` is `null` (#213) |
| `POST /v1/drawers/search` `provenance` (HTTP) | redacted `ProvenanceResponse`, when the row had one | provenance format 1 on every result, from the server's point of view |

The `"local"` origin value is unchanged. **Migrating:** compare remote origins against
`remote:<name>`, or strip the `remote:` prefix. Read attribution from `provenance.filed` and
`provenance.content_origin` instead of the old top-level fields of the hub's response, which
now live under `provenance.upstream` when a remote predates 0.3.

**Downgrade:** 0.3 writes stored provenance that older binaries reject: the owner status
`local`, the `credential` field and the `creator_credential` response field. Opening a palace
written by 0.3 with an older binary can fail on those rows. Back up before upgrading, and do not
downgrade a palace that 0.3 has written to. See
[downgrading a palace that 0.3 has written to](#03--downgrading-a-palace-that-03-has-written-to).

### v0.1.26 — coordination task-write responses (issue #102 Stage 4)

`agentpalace_task_claim`, `agentpalace_task_renew` and `agentpalace_task_transition` changed shape
twice in one release, in the same direction: a revision conflict is now **data**, not an error,
and the task is **nested** rather than spread across the top level.

| | Before | After |
|---|---|---|
| Success | bare task object — `{"task_id": ..., "revision": ...}` | `{"success": true, "task": {...}}` |
| Conflict | JSON-RPC error | `{"success": false, "conflict": {"expected_revision": N, "actual_revision": N \| null, "message": "..."}}` |

Two reasons this was worth breaking. A stale revision is an ordinary, expected outcome of
compare-and-swap under contention — modelling it as a transport error forced every caller to
parse an error string to distinguish "retry with the current revision" from "this genuinely
failed". And the federated path had drifted: a remote claim returned the task flattened with
`success` beside its fields, so a client written against the local shape lost the task entirely
whenever the same call fell back to a remote. Both paths now emit one envelope, pinned by a
test that drives the same assertion over each.

This matches `agentpalace_skill_promote` and `agentpalace_delegation_span_close`, which have used
the `{"success", ...}` envelope since Phase 2.

**Migrating:** read `response.task` instead of the response body, and branch on
`response.success` instead of catching a JSON-RPC error. `actual_revision` is `null` when the
record does not exist at any revision, as opposed to existing at a different one.

Note that the two Phase 2 tools above still do not describe their own response envelope in their
tool `description`, which is a pre-existing documentation gap rather than a change here.

## Explicitly Deferred Or Out Of Scope

- CLI `split` is deferred. It remains visible in help and fails with an explicit deferral
  message pointing at the [Phase 9 deferral record](rust-phase-plans/Phase09-Deferred-Commands.md).
- CLI `compress` is deferred, on the same terms as `split`.
- Federated **branch views**. `POST /v1/ingest/batch` is canonical-only; the batch DTOs carry
  no view metadata, so branch deltas stay in the client's local palace.
- AAAK reverse parsing is deferred for Rust v1.
- Automatic Wikipedia or other networked entity enrichment is out of scope.
- Python-era state inspection and import are not part of the default Rust release scope unless Phase 10 is explicitly reopened.
- OS-native installers or package-manager distributions are not defined here; the current release artifact is the Cargo-built binary set.

## Known Limitations

- Final benchmark and low-CPU signoff must be performed on the reference environment, not assumed from a generic VM.
- `init` performs embedding startup validation and reports the resulting status, but model acquisition is still an operator-managed step.
- Low-CPU mode clamps ingest, search, and wake-up limits; it is a product mode, not a claim that every host will meet target budgets automatically.

## Release Rule

If a behavior is not documented in this directory and is not covered by the frozen command or tool surface above, it should not be treated as a Rust v1 release promise.
