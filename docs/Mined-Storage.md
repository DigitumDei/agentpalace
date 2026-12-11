# Mined Storage — Locator Model

This page covers how project files are stored after mining, how snippet text is
recovered at read time, backwards compatibility, file discovery rules, and notes
relevant to federation.

## Storage model

When `mine` ingests a valid-UTF-8 project file, each chunk is stored as a
**locator row**: a `DrawerRecord` whose `content` field is persisted empty and
whose `locator` field records enough information to re-derive the chunk text from
the original file at read time.

Non-UTF-8 text files (e.g. Latin-1 encoded) that pass the binary sniff continue
to store chunk text verbatim with no locator.
Conversation exports, diary entries, and authored drawers always store content
verbatim, regardless of encoding.

### Provenance and the palace ID

From 0.3 every newly written drawer stores provenance in the drawer table's nullable
`provenance_json` column (issue #157, see [Provenance.md](Provenance.md)):
- **Local writes** (MCP add, diary write, and `mine` for projects and conversations): owner
  `local`, `added_by` as a caller-asserted agent, and this palace's ID as the content origin.
- **Hub writes:** also the authenticated owner and the token's name as the credential.

`added_by` keeps its existing value and format. Re-mining a file writes fresh rows whose
`filed_at` is the new mining time. That is not a statement that their content was checked
again.

**Members a build does not know.** The stored object can gain members in a later release. A
build keeps every top-level member it does not know: the row is read, and when the row is
written back (a move, a diary update, a knowledge-graph invalidation) those members are
written back unchanged. The build gives them no meaning and does not report them on any
result. This is what lets 0.3 open a palace that a later release has written to. Two limits:

- Only top-level members are kept. An unknown member nested inside a known one (for example
  inside `creator` or `federated_original`), or an unknown value of a known member, still
  fails the read of that row. A later release that must stay readable by 0.3 adds stored
  members at the top level.
- Releases before 0.3 that read `provenance_json` reject unknown members.

The palace's stable ID lives in the SQLite `config` table under the key `palace_id`. It is a
UUIDv4 created with `INSERT OR IGNORE` the first time any binary opens the palace and never
rewritten. A copied palace keeps its ID.

### Operational self-continuity records

Self-continuity data is operational state, not mined vector content. Migration
`0009_agent_lineages` creates four tables in `storage.sqlite3`; migration
`0016_provisional_self_observations` rebuilds the two observation tables to add the
`provisional` status and the `expires_at` column:

| Table | Purpose |
|---|---|
| `agent_lineages` | Stable provider-neutral lineage identity, description, default selection, and optimistic revision. A partial unique index permits only one default lineage. |
| `self_observations` | Candidate, provisional, promoted, superseded, or retired observations with scope, behavioral consequence, confidence, evidence, counterevidence, runtime metadata, revision, and `expires_at`. A `CHECK` requires `expires_at` on every provisional row and forbids it on candidate and promoted rows; retired and superseded rows keep whatever they had. |
| `self_observation_reviews` | Append-only review history recording each status transition, reviewer, reason, revision, and time. |
| `lineage_migrations` | Evidence-backed records of continuity and change across model or harness transitions. |

Foreign keys keep observations and migrations attached to an existing lineage.
Promoting an observation that names `supersedes_observation_id` updates the old
(promoted or provisional) observation and writes both review records in the same
SQLite transaction; an old observation that is already retired is left unchanged. Lineage writes and observation reviews use expected revisions;
conflicts make no change and return the actual revision to the MCP caller. A review
takes the write lock before it reads, so of two concurrent reviews of one observation
the second waits, sees the first one's revision, and is refused with it.

A provisional observation's `expires_at` is its proposal time plus 14 days, stored when
it is proposed and cleared when it is promoted. Expiry is evaluated against the current
time whenever a packet is compiled: no background job runs, and an expired row keeps
status `provisional` until it is reviewed. Migration 0016 copies every existing row with
its status, revision and timestamps unchanged and `expires_at` NULL, so no historical
candidate becomes active.

These records are compiled with `identity.txt` at read time. They do not add rows
to LanceDB, do not require embeddings, and are not federated. See
[Self-Continuity Across Models](Self-Continuity.md) for the lifecycle and wake-up
semantics.

### Change log

The `change_log` SQLite table records one row per write event (`drawer_added`,
`drawer_moved`, `kg_fact_added`, and so on) and backs `GET /v1/changes`, wake-up's recent changes and
`agentpalace_get_changes_since`. Migration `0013_change_log_commit_sequence` rebuilds it
with `seq INTEGER PRIMARY KEY AUTOINCREMENT`, a commit sequence that SQLite assigns in
commit order, ahead of the existing columns (`change_id` unique, `event_type`,
`occurred_at`, `entity_id`, `actor`, `details_json`, `operation_id`). Existing rows get
their old implicit `rowid` as `seq`, so their order is unchanged, and both indexes
(`idx_change_log_occurred_at`, `idx_change_log_operation_event`) are recreated. The
federated feed pages by `seq`; `occurred_at` is when the write's request started and is
used for display, `since` filters, and the timestamp order of `agentpalace_get_changes_since`
(local half) and wake-up's recent changes. Nothing deletes from the table.

`occurred_at` is stored as UTC with a fixed nine-digit fraction, for example
`2026-06-01T10:00:00.500000000Z`, and every `since` bound is encoded the same way before
comparing, because these queries compare and sort the column as text. Earlier releases wrote
RFC 3339 with a variable-width fraction (none when the nanoseconds were zero, trailing zeros
trimmed otherwise), whose text order is not time order within a second (issue #215).
Migration `0015_change_log_fixed_width_occurred_at` rewrites existing rows into the fixed form
in one `UPDATE` at open: the fraction digits are kept and right-padded with zeros, so each
instant is unchanged, and rows already in the fixed form are skipped. A value that is not
RFC 3339 in the shape the encoder writes is left as it is. The fixed form is still RFC 3339, so
older binaries read it.

### Ingest runs and failed writes

Every drawer write that goes through `StorageEngine::commit_ingest` (MCP add, hub writes,
replicated ingest, `mine`) first records a `pending` row in `ingest_runs` with one manifest
entry per drawer, then writes the drawers to LanceDB, then marks the run `committed`. A
committed run's manifest is what reconcile treats as the drawer's owner.

A LanceDB write has three steps: checks (embedding dimensions, the existing-ID lookup, the
duplicate check, an `Overwrite` delete, building the record batch), the `add` call, and index
maintenance on the scalar and vector indexes. What a failure does depends on the step
(issue #218):

- **Index maintenance fails after the `add`.** The rows are written, so the write succeeds
  and the run commits. The error is logged as a warning (`drawer rows were added but index
  maintenance failed`); the next write, or `ensure_schema` at the next open, retries it.
  `DuplicateStrategy::Ignore` runs no index maintenance.
- **The `add` call fails under `DuplicateStrategy::Error`.** The `add` may have made rows
  visible before failing, so the rows stored under the request's drawer IDs are read back and
  checked against the requested drawers, not just their IDs: each must have the requested
  content hash, wing, room, source file and `added_by` (a writer racing between the duplicate
  check and the `add` can store a different drawer under the same ID).
  - Every requested drawer stored and every row matching: the run commits and the write
    succeeds, with a warning (`drawer add reported an error but wrote every row; committing
    its ingest run`).
  - Nothing stored: the run is marked `failed` and the caller gets the error.
  - Only some stored, a row that does not match, or the read fails: the run is marked `failed`
    and the caller gets the error, with a warning naming the IDs found (`drawer add failed
    after writing some rows`), the mismatching IDs (`rows under its IDs are not the requested
    drawers`), or the read error. Rows already stored stay in LanceDB and stay visible to
    search and the duplicate check; nothing prunes them. Remove them by ID if unwanted.
- **A check fails before the `add`, or the `add` fails under `Ignore` or `Overwrite`.** The
  run is marked `failed` with the error as `failed_reason`, as before.

Diary writes (`StorageEngine::commit_diary_ingest`, used by `agentpalace_diary_write` with
`DuplicateStrategy::Error`) follow the same rules for their single drawer. An index failure
after the `add`, or a failed `add` whose row is stored and matches, commits the run and keeps
the diary summary. Any other failure deletes the summary written with the run, marks the run
`failed` and returns the error. Unlike other failed runs, a stale failed diary run is pruned
at open: its drawer, if no committed run lists it, and any leftover summary are removed and the
run moves to `finalized`.

No write error leaves a run `pending`. Reconcile, at open, prunes only the drawers of stale
`pending` runs (interrupted writes) and of stale `failed` diary runs, and never a drawer that
a committed run lists. It does not prune other failed runs, for two reasons. A run that failed
its duplicate check names a drawer that already existed, possibly a legacy or imported drawer
that no committed run lists, and pruning by that run would delete it. And the MCP and server
add paths' duplicate search reads LanceDB and sees every stored row whatever its run's state,
so a retry after a failed
add is refused as a duplicate of the leftover row; pruning that row later would lose content
the caller believes is stored. See [Operator Standard](Operator-Standard.md) for the stale
cutoff and the log lines.

### Drawer corrections

Correction, supersession and retraction of authored and diary drawers (issue #156; design in
[design/156-correction-supersession.md](design/156-correction-supersession.md)) are recorded in
two SQLite tables created by migration `0014_drawer_corrections`. LanceDB is unchanged: a
replacement is an ordinary drawer, and no drawer row is rewritten.

| Table | Purpose |
|---|---|
| `drawer_corrections` | One row per correction (`action = 'correct'`, `kind` one of `superseded`, `corrected`, `retracted`) or withdrawal (`action = 'withdraw'`, `withdraws_id` names the correction). Also holds wing, room, the pinned `replacement_id` and its content hash, reason, `valid_to` (date, `superseded` only), the actor as JSON (owner, asserted agent, credential), `idempotency_scope` and `operation_id` (unique together), `request_hash`, `state` (`pending` or `committed`), `commit_seq`, the committing `ingest_run_id`, `created_at` and `recorded_at`. |
| `drawer_correction_targets` | One row per target: `target_id`, the target body's `content_hash` pinned when the correction is begun, the `expected_head` the caller named, and `position` in the request. Indexed on `target_id`. |

Partial unique indexes allow a drawer to be the replacement of at most one correction and a
correction to have at most one committed withdrawal; CHECK constraints enforce the enums and the
kind rules (a retraction has no replacement; only `superseded` has `valid_to`). Timestamps use
the fixed-width nine-digit-fraction encoding, and order is always `commit_seq`, never time.

**Pending, then committed.** A correction is inserted `pending`, with its targets and the
replacement's drawer ID pinned, after the targets are checked in LanceDB (they must exist, be in
the request's wing, and have `ingest_mode` `mcp`, `federation_write` or `diary`). The replacement
is then written to LanceDB under its own pending ingest run. The write never deletes or rewrites a
row: a drawer already stored under the pinned ID with the pinned content hash (an earlier
attempt's write) is reused, and one with another hash is refused untouched while the correction
stays pending. If the LanceDB write fails, the run stays pending too, so a retry uses a new run
and the stale-run pruning removes anything the failed write left. One SQLite transaction then
re-checks heads and cycles against committed rows, commits the ingest run, sets
`state = 'committed'`, the next `commit_seq` and `recorded_at`, and appends the change event.
Rejected at that point, the same transaction deletes the pending row instead; only after it
commits is the replacement drawer deleted and its run marked failed. If the row is already gone
when that transaction runs (reaped, or rejected by another attempt), the drawer is left under its
pending run for the stale-run pruning, because the released ID may since belong to another
correction's committed replacement. The only update a row ever receives is pending to committed;
triggers refuse any update or delete of a committed row.
A withdrawal is a new row, inserted committed in one transaction with its event; it writes
nothing to LanceDB, and the withdrawn correction's replacement stays an ordinary drawer.

**Heads.** A drawer's head is the committed `correct` row naming it as a target, with no
committed withdrawal, that has the highest `commit_seq`. Pending rows are invisible to head,
chain, history and conflict reads; only the `(idempotency_scope, operation_id)` lookup sees them.
Chain reads follow heads through replacements for at most 16 steps.

**Reaping on open.** `reconcile` deletes pending rows whose `created_at` is older than the stale
cutoff it uses for ingest runs (one hour). It deletes no drawer itself: an uncommitted
correction's replacement run is still pending, because the run commits only with the correction,
so the stale-run pruning removes that drawer as an interrupted ingest. A replacement committed by
a later attempt under another run is a committed manifest entry and survives.

**Events.** A commit appends `drawer_corrected` (`entity_id` the correction ID, `actor` the
asserted agent) with details `wing`, `room`, `kind`, `correction_id`, `targets` and
`replacement` (null for a retraction). A withdrawal appends `drawer_correction_withdrawn` with
`wing`, `room`, `kind` (the withdrawn correction's kind), `correction_id` (the withdrawal's ID),
`withdraws`, `targets` and `replacement`. Both carry `<idempotency_scope>:<operation_id>` as the
event's `operation_id`.

**Derived operation IDs.** When the MCP tool is called without an `operation_id`, it uses
`derived:<request hash>`: for a correction, the same hash `begin_correction` stores (kind, wing,
sorted targets, expected heads, trimmed reason, `valid_to`, and the replacement's room and
content hash, but not its proposed drawer ID); for a withdrawal, the hash of the withdrawn
correction ID, its wing and the trimmed reason. An identical retry therefore replays or resumes rather than
filing twice. Callers may not supply an ID with the `derived:` prefix. `correction_by_operation`
looks a row up by `(actor scope, operation_id)` including pending rows, so a resumed attempt can
exclude its own pinned replacement from the exact-copy check.

### Moving a drawer

`StorageEngine::move_drawer`, behind the MCP tool `agentpalace_move_drawer` (issue #88), moves
one drawer to another wing and/or room. It reads the row in every view, sets `wing` and `room`
and writes the row back with `replace_drawer`, the update-only `merge_insert` on `id` that
`diary_update` uses: one table version, never an insert and never delete-then-add, so the drawer
is in exactly one wing at every moment. A row that vanished between the read and the write is
reported `not_found` and nothing is inserted. A drawer already in the requested wing and room is
not written at all.

Moves on one storage engine are serialized, so each move's read, checks and write form one
decision against other moves. A caller that authorized the move against the drawer's current
wing (the federation server's `POST /v1/drawers/moves`) passes that wing as `expected_wing`. A
drawer no longer in that wing is then reported `not_found` and left where it is, and the write
itself is a conditional merge (`target.wing = <expected wing>`), so a writer outside this
engine cannot slip a move in between either. A refused conditional merge changes no row,
although LanceDB may still record an empty table version. A move between two `write: both`
wings also passes the room it read as `expected_room`, so the condition becomes
`target.wing = <wing> AND target.room = <room>`. A drawer whose room changed in between,
for example through another process on the same palace, is reported `not_found` too. Other
local moves pass no expected place.

**What a move changes.** Only the `wing` and `room` columns. The drawer keeps its ID, content,
content hash, embedding, `filed_at`, `added_by`, `source_file`, stored provenance and every other
column; nothing is re-embedded and no provenance history entry is added (the change events below
are the record of the move). A drawer ID is opaque: the wing and room spelled inside a generated
ID (`drawer_<wing>_<room>_...`) are where the drawer was first filed, not where it is now. No code
derives a drawer's place from its ID; every read uses the row's `wing` and `room` columns.

**What a move does not touch, and why it need not.** Ingest run manifests list drawer IDs,
source files and content hashes, not places, and reconcile matches committed drawer IDs, so a
move followed by reconcile leaves the drawer in its new wing. The knowledge graph links facts to
`source_drawer_id` only, and the palace graph and tunnels are derived from the stored rows at
read time. Search indexes are maintained by LanceDB on the update. Mutation receipts and outbox
operations are not rewritten: a completed receipt replays its original response, which names the
wing at the time of that write. A drawer's queued add still names the wing it was filed in; a
move between two `write: both` wings queues its own `drawer_move` operation, ordered after that
add, which moves the remote copy (see [Federation.md](Federation.md#drawer-moves-drawer_moves_v1)).

**Refusals.** Nothing is written when a move is refused:

- `not_found`: no such drawer in the local palace;
- `target_not_movable`: a diary entry (`ingest_mode` `diary`, the `diary` room, or the
  `wing_agents` wing; its `diary_summaries` row belongs to the entry), or a mined, imported or
  source-backed drawer (an `ingest_mode` other than `mcp` or `federation_write`, which is the
  correction code's mined-target rule, or any locator or view metadata), which the next mining
  run would recreate in its old place. Branch-view rows are mined rows and are refused;
- `drawer_in_correction`: the drawer is a target or the replacement of a pending correction, or of
  a committed correction with no committed withdrawal. Committed correction records store their
  wing and room and never change, so moving such a drawer would leave them wrong. A drawer whose
  correction was withdrawn moves. The check and the LanceDB write are not one transaction; a
  correction begun between them is not seen;
- a destination in the `diary` room or the `wing_agents` wing, which hold diary entries only.

**Events.** After the write, one SQLite transaction appends two `drawer_moved` events, both with
`entity_id` the drawer ID and `actor` the caller-asserted `moved_by` (default `mcp`): one with
details `{"wing": <old wing>, "room": <old room>, "direction": "out"}` and one, stamped one
nanosecond later because a change ID is the event time plus the entity, with the new wing and room
and `"direction": "in"`. Each names only its own side, so a reader scoped to one wing does not
learn the other wing's name from the change feed (the drawer ID itself still spells the wing it
was first filed in). A move made through the federation server's `POST /v1/drawers/moves` adds
`by` to both events' details: the authenticated owner, the token as credential and the asserted
agent. If appending the events fails, the move stands and the tool reports success with a
`warning`; a crash between the LanceDB write and that transaction leaves a moved drawer with no
events.

A move never changes which palaces hold a drawer: across federated wings it is supported only
when both wings are stored in the same palaces, and the federation server runs this same storage
move for `POST /v1/drawers/moves` (see
[Federation.md](Federation.md#drawer-moves-drawer_moves_v1)). Moves have no CLI command, and there
is no wing-level rename: a wing is migrated by moving its drawers one at a time.

### Diary entry timespans

Diary bodies live in LanceDB like other drawers; their mutable state lives in the
`diary_summaries` SQLite table so updates never rewrite unrelated Lance rows.
Migration `0012_diary_summary_last_updated_at` adds a nullable
`last_updated_at TEXT` (RFC 3339) column. `diary_write` sets it to the entry's
`filed_at`; `diary_update` sets it to the update time (server clock, never caller
supplied). Rows written before the migration keep `NULL`, which reads as
`filed_at`, so no backfill is needed. An entry spans `filed_at..last_updated_at`:
diary reads and wake-up sort by the last update and include an entry in a `since`
window when its last update falls inside it.

`diary_update` first sets the summary and `last_updated_at` in one SQLite statement,
then replaces the body with a single update-only LanceDB `merge_insert` on `id` (one
table version; never inserts, never delete-then-add). If the body write fails, the
stored body still differs from the requested one, so retrying the same request
rewrites both; the reverse order would leave a new body with stale metadata that a
retry would treat as a no-op.
The entry's `diary:<id>` ingest manifest keeps the original content hash; reconcile
matches committed drawer ids, not hashes.

### Palace graph snapshot

The palace graph behind `agentpalace_traverse`, `agentpalace_find_tunnels` and
`agentpalace_graph_stats` (issue #132) is derived from the canonical view of the drawers table
(branch-view `projects-branch` rows excluded, as for search), reading only the `wing`, `room`,
`hall`, `date` and `ingest_mode` columns; bodies and embeddings are never read. A room is
`mined` when every drawer in it has ingest mode `projects` or `projects-branch`
(`agentpalace_core::REPOSITORY_MINED_INGEST_MODES`), otherwise `curated`.

The derived snapshot is persisted in the `graph_documents` SQLite table under the key
`palace_graph:v1` as `{ "format": 2, "data_version": "...", "snapshot": { ... } }`. No
migration adds it: the table already existed. `data_version` is the drawers table's data
version, `lance:v<table version>:t<commit time in nanoseconds>`, read from the latest committed
LanceDB manifest. Every committed write (add, delete, move or replace, diary write or update,
mining, prune) creates a new table version, so the token changes. The commit time is part of
the token so that a drawers table rebuilt from scratch, whose version numbers start again, never
matches an older document.

On each graph tool call the MCP server reads the current data version and then:

1. uses its in-memory snapshot if that was derived or loaded for exactly this version;
2. otherwise uses the persisted document if it has `format` 2 and exactly this `data_version`;
3. otherwise derives the graph, keeps it in memory, and overwrites the persisted document.

The version is read before deriving. A write that lands during a derivation can only make the
snapshot newer than the version it is filed under, and that version is never current again, so
a snapshot is never served for data it does not describe. This holds across processes: a server
whose in-memory snapshot predates another process's write sees a new version and re-derives
(or loads the document the other process persisted for that version). Index optimisation,
compaction and version pruning may create a table version without changing rows; the next
graph call then re-derives once. A document written by an older build (a bare snapshot with no
`format` or `data_version`) is ignored and replaced. A failure to read or write the document is
logged as `WARN palace graph snapshot persistence failed` and never fails the tool call. A
drawer store that cannot report a data version derives the graph on every call.

### Locator fields

| Field | Type | Description |
|---|---|---|
| `byte_start` | `u64` | Byte offset of the first byte of the chunk in the original file (inclusive). |
| `byte_end` | `u64` | Byte offset one past the last byte of the chunk (exclusive). |
| `line_start` | `u32` | 1-based line number of the first line of the chunk. |
| `line_end` | `u32` | 1-based line number of the last line of the chunk. |
| `file_hash` | `String` | BLAKE3 hex digest of the full original file bytes at mine time. |
| `resolve_root` | `String` | Absolute checkout root on the palace host that owns the row. |
| `commit_hash` | `Option<String>` | Git commit SHA at mine time (`git rev-parse HEAD`); absent outside a git repo. |

`byte_start..byte_end` into the original file bytes is guaranteed to equal the
chunk text used for embedding and for computing the row's `content_hash`.

Files larger than 200,000 bytes are chunked from the first 200,000 bytes only.
Byte offsets are still relative to the full (untruncated) file, so `file_hash`
covers the complete original bytes and remains a valid integrity check even for
truncated files.

## Lazy resolution and stale semantics

Snippet text is never shipped in the stored row. It is resolved palace-side at
read time — during search, recall, wake-up, and any REST endpoint that returns
drawer content. There are three outcomes:

| Outcome | Condition | `stale` key in JSON |
|---|---|---|
| **Fresh** | File readable; `hash(current bytes) == file_hash`; byte slice decodes as UTF-8. | Absent |
| **Stale — best-effort text** | Hash mismatch; byte range still in-bounds and valid UTF-8 in the current file. | `"stale": true` |
| **Stale — placeholder** | File missing or unreadable, OR hash mismatch and range out-of-bounds or not valid UTF-8. | `"stale": true` |

Placeholder text takes the form `[stale] <source_file> missing; re-run mine`
or `[stale] <source_file> changed since mining; re-run mine`.

The `stale` JSON key is only present when `true`. Non-stale results are
byte-identical to pre-locator search output, so MCP clients and federation
receivers require no changes for the common case.

Resolution is **always palace-side**. Before any result crosses a federation
wire (or an MCP tool response), the owning palace resolves locators from its
own disk. `RemoteDrawerResult` carries an optional `stale` field (serde default;
wire-compatible in both directions) that is populated server-side.

## Backwards compatibility and migration

### Schema migration on open

LanceDB tables gain seven new nullable locator columns (`locator_byte_start`,
`locator_byte_end`, `locator_line_start`, `locator_line_end`,
`locator_file_hash`, `locator_resolve_root`, `locator_commit`) on first open
after upgrade. The migration uses `add_columns` with `CAST(NULL AS …)`
expressions — it is idempotent, requires no data rewrite, and completes without
downtime.

Tables also gain eight new nullable view-metadata columns (`view_repo_id`,
`view_name`, `view_source_path`, `view_head_commit`, `view_base_ref`,
`view_merge_base`, `view_worktree_id`, `view_path_state`) via the same
migration mechanism. These are populated on new project mines. Old rows read
back with `view_metadata: None` and continue to use the legacy `hall = "view:<name>"` convention for view scoping.

### View-metadata fields

| Field | Type | Description |
|---|---|---|
| `repo_id` | `String` | The project identity resolved at mine time — see below. |
| `view_name` | `Option<String>` | `None` for a canonical (default-branch) snapshot; the branch or detached-HEAD view name otherwise. |
| `source_path` | `String` | Absolute project checkout path on the palace host that owns the row. |
| `head_commit` | `Option<String>` | `git rev-parse HEAD` at mine time. |
| `base_ref` | `Option<String>` | Base/integration ref — the default branch name. |
| `merge_base` | `Option<String>` | Merge-base commit between the view and `base_ref`. |
| `worktree_id` | `String` | Stable worktree identity (hash of the canonicalized checkout path). |
| `path_state` | `String` | `"present"`, or `"deleted"` for a tombstone row whose source file was removed on the branch. |

`repo_id` is whatever project identity the mine resolved, stored verbatim — it is **not**
always a normalized remote URL:

| How the project was identified | `repo_id` value |
|---|---|
| Explicit `--project-id <id>` (or a registered project selected by one) | that string, exactly as given — e.g. `local/my-project` |
| Derived, repository root, `origin` present | normalized remote URL — `github.com/acme/repo` |
| Derived, project root is a repo subdirectory (monorepo) | `<normalized-origin>#<project-root>` — e.g. `github.com/acme/repo#services/api` |
| Derived, no usable `origin` | `wing:<wing>` |

Anything correlating view metadata back to a project must accept all four shapes; assuming
a bare remote URL computes the wrong identity for explicit-ID and monorepo projects.

### Old rows keep working

Rows written before the locator upgrade read back with `locator: None` and their
stored `content` intact. No data is lost and no manual step is required.

Rows written before 0.3 keep `provenance_json` empty (or the hub's earlier shape) and are not
backfilled. Readers report them with owner and content origin `unknown`, and their `added_by`
verbatim as a caller-asserted label. A palace opened by 0.3 gains its `palace_id` on that first
open.

Rows written before the view-metadata upgrade read back with
`view_metadata: None`. View-scoped search filters (`--view <name>` or
`view: "branch_name"` in the API) still match legacy rows via a
`view_name IS NULL AND hall = 'view:<name>'` fallback in the SQL filter, so
existing branch-delta mines remain searchable without re-mining.

### Converting old rows to locator rows

Run `mine --reindex <dir>` to re-mine a directory and replace content rows with
locator rows:

```bash
agentpalace mine /path/to/project --reindex
```

`--reindex` bypasses the unchanged-content skip that would normally leave
already-ingested files alone. After re-mining, chunks for valid-UTF-8 files
store empty content and a full locator.

### Populating view-metadata on legacy branch rows

Run `mine --branch --reindex <dir>` to re-mine a branch delta and populate the
`view_*` columns on the re-ingested drawers. The `hall = "view:<name>"` field
remains set on legacy rows that are not re-mined; the new columns are preferred
when present.

### Non-UTF-8 fallback

Files that are valid according to file discovery rules but whose bytes are not
valid UTF-8 always use the legacy stored-content path. Re-mining them with
`--reindex` does not convert them to locator rows.

## Discovery rules

`mine --mode projects` discovers eligible sources in one of two ways:

- **Git-backed roots** enumerate the tracked index (`git ls-files`): only
  tracked index files are mined (this includes staged, uncommitted entries,
  but never untracked or ignored working-tree content). Ignored and untracked
  working-tree content (`.gitignore`d files such as `.env`, local editor
  overrides like `*.local.json`, and build output) never enters the source set
  because it is simply absent from the index. A `.gitignore` does **not**
  suppress a tracked file: tracked paths remain tracked even after an ignore
  pattern is added. `.agentpalaceignore` is the explicit additional exclusion and
  applies to tracked files, including nested files at any depth: it is read from
  the root and from every ancestor directory of each tracked path (in
  root-to-leaf order), so an intermediate scope such as `a/.agentpalaceignore`
  applies to `a/b/file.rs` just as `a/b`'s own file does, and deeper scopes take
  precedence over shallower ones. Independently
  of git, the secret-path denylist still applies to tracked index paths: a
  secret-shaped file that was committed (e.g. a tracked `.env`) is withheld and
  reported, never mined. Tracked **symlinks are rejected outright**, before any
  eligibility check or file read: a symlink can point outside the discovery
  root, and its target's content must never be mined under an in-repo path.
  Branch-delta
  mines (`--branch` / `--view <name>`) are the deliberate exception: their source
  set is the union of the canonical tracked-index set and the untracked,
  non-ignored filesystem walk, so that new branch work is captured before it is
  committed *and* a changed tracked file is never lost to `.gitignore`. Because
  tracked files come from the index, a branch edit to a tracked `generated/schema.rs`
  still produces a branch row even when `generated/` is listed in `.gitignore`.
  The filesystem half is strictly untracked-only: it excludes **all** index
  paths before any file read, including rejected tracked symlinks, so it cannot
  reintroduce an external symlink target.

  The tracked-index guarantee is strict: a Git-backed root whose Git detection
  or index enumeration fails (`git rev-parse` / `git ls-files`) fails discovery
  with a `GitIndexUnavailable` error rather than silently falling back to a
  filesystem walk, so untracked or ignored working-tree content can never leak
  into a canonical mine through a failed git read. In this canonical path the
  filesystem walk is used only for roots that are not Git-backed.

- **Non-Git directories** use a filesystem walk that honors `.gitignore` and
  `.agentpalaceignore` files at every directory level with git-compatible
  semantics: nested files are scoped to their own directory, `!` patterns
  re-include previously excluded paths, patterns containing a `/` are anchored
  to the ignore file's directory (unanchored patterns match the basename at any
  depth), and `*`, `?`, `[...]`, and `**` globs follow git's rules. Git-only
  details are preserved exactly: a leading `\#` or `\!` escapes a literal
  hash/bang that would otherwise open a comment or a negation, a trailing `/**`
  matches everything *inside* the named directory but not the directory itself
  (so `abc/**` + `!abc/keep.md` keeps `abc/keep.md`, as in git), and a trailing
  space is ignored unless it is escaped (`foo\ ` targets a filename literally
  ending in a space). The global excludes file (`core.excludesFile`, defaulting
  to `$XDG_CONFIG_HOME/git/ignore`, or `~/.config/git/ignore`) also applies,
  since it is user-level git configuration rather than a repository concept.
  A missing global excludes file is treated as empty, as in git. An unreadable
  one — a permission failure or a path that is not a regular file — is also
  treated as empty rather than aborting discovery; this is an intentional
  robustness divergence from git, which exits fatally when an exclude file
  cannot be opened.

The repository-level exclude sources are honored at git's precedence:
`$GIT_DIR/info/exclude` (Git-backed roots only) and the global excludes file
(`core.excludesFile`) for every filesystem walk, including non-Git roots. A
relative `core.excludesFile` is resolved from the Git worktree toplevel (or the
discovery root for a non-Git walk). As in git, `.agentpalaceignore` outranks
`.gitignore`, which outranks `info/exclude`, which outranks the global excludes
file. The `.agentpalaceignore` exclusion is
deny-only and takes precedence over a `.gitignore` **across scopes**: a deeper
`.gitignore` `!` negation can never clear a parent `.agentpalaceignore` rule,
which is exactly what the operator explicitly excluded from discovery. Both
repository-level sources are purely additive and never override the
`.agentpalaceignore` local protection. Their patterns are anchored at the Git
**toplevel** (as in git, where `info/exclude` and the global file resolve
leading `/` against the worktree root), so mining a subdirectory of a
repository matches them against the Git-relative path: a rooted `/secret.md`
excludes only the toplevel `secret.md`, never `sub/secret.md`. Both are
optional files: a missing `info/exclude` or global excludes file is treated as
empty, as in git; one that exists but cannot be read (a permission failure or
a directory in place of the file) is treated as empty too, rather than failing
discovery — an intentional robustness divergence from git, which exits
fatally when an exclude file cannot be opened. Repository-level excludes never
apply to tracked index files: a tracked path stays eligible even when an
exclude file names it.

These linked-worktree rules apply only to project discovery. Linked Git
worktrees reported by `git worktree list --porcelain` are always skipped,
preventing duplicate checkout content from being mined; conversation
discovery does not skip them, because conversation directories are not
checkouts and its walk does not consult git state or spawn git subprocesses.

### Conversation discovery

`mine --mode convos` walks the conversation directory with the same worktree
ignore handling as the non-Git project walk: nested `.gitignore`/
`.agentpalaceignore` files (git-compatible semantics) and the built-in skip
directories apply, so an export can exclude files explicitly. The scope is
deliberately narrower than project discovery:

- The repository-level exclude sources (`$GIT_DIR/info/exclude` and the
  `core.excludesFile` global file) are **not** loaded. Conversation exports are
  not code, so user-level git exclusion config never silently filters them, and
  conversation discovery does not depend on git state or spawn git
  subprocesses.
- The project secret-path denylist is **not** applied. Conversation discovery
  keeps its extension-only filter, so a secret-shaped file with an accepted
  conversation extension (for example `.env.json`) is still discovered.
- Linked Git worktrees are not consulted (conversation directories are not
  checkouts). The `.txt` `.md` `.json` `.jsonl` extension filter is applied
  after the worktree ignore rules.

The following directory names are always skipped: `.git`, `node_modules`,
`__pycache__`, `.venv`, `venv`, `env`, `dist`, `build`, `.next`, `coverage`,
`.agentpalace`.

Room detection during `init` and `project register` uses the same safe source
set: rooms are derived from the directories that hold eligible sources, so
ignored, untracked, secret-shaped, tracked-symlink, and linked-worktree files
never produce rooms. Both commands also report the same eligible source count — the number of
files in that safe set — which matches the `Files discovered` line of a
canonical `mine` (branch-delta mines deliberately add untracked, non-ignored
files and so report a larger set).

### Accepted extensions

The following extensions are accepted (case-insensitive match on the normalized
lowercase extension with leading dot):

| Category | Extensions |
|---|---|
| Text / markup | `.txt` `.md` `.html` `.xml` `.csv` `.json` `.yaml` `.yml` `.toml` `.ini` `.cfg` `.conf` `.properties` |
| Web / frontend | `.js` `.ts` `.jsx` `.tsx` `.css` `.vue` `.svelte` `.astro` |
| Systems languages | `.rs` `.c` `.h` `.cc` `.cpp` `.cxx` `.hh` `.hpp` `.m` `.mm` `.zig` `.nim` |
| JVM / Android | `.java` `.kt` `.kts` `.scala` `.sbt` `.groovy` `.gradle` |
| .NET | `.cs` `.fs` `.fsi` `.fsx` |
| Scripting / dynamic | `.py` `.rb` `.php` `.lua` `.pl` `.pm` `.r` `.jl` `.dart` |
| Shell | `.sh` `.bash` `.zsh` `.fish` `.ps1` `.psm1` `.psd1` `.bat` `.cmd` |
| Functional / BEAM | `.ex` `.exs` `.erl` `.hrl` `.clj` `.cljc` `.cljs` `.edn` |
| Mobile / other | `.swift` `.go` |
| SQL / data | `.sql` |
| IaC / config | `.tf` `.tfvars` `.hcl` `.proto` `.graphql` `.gql` `.dockerfile` |

### Extensionless basenames

The following extensionless file names are always accepted: `Dockerfile`,
`Makefile`, `Rakefile`, `Gemfile`, `Jenkinsfile`, `Vagrantfile`.

### Shebang detection

An extensionless file not in the basename allowlist is accepted if its first 256
bytes begin with `#!`.

### Binary sniff

Every candidate file (including extension- and basename-matched files) is
rejected if any of the first 8 KiB of bytes is a NUL byte (`0x00`). This
excludes misnamed binaries, compiled outputs, and other non-text data.

### Always-skipped files in project discovery

The following files are never discovered by **project** discovery — the
canonical Git-index path, the branch-delta filesystem walk, and the non-Git
filesystem walk — regardless of extension. **Conversation** discovery is the
deliberate exception: it applies only its `.txt`/`.md`/`.json`/`.jsonl`
extension filter, so none of these rules apply there, and a file such as a
`.env.json` or `package-lock.json` sitting in a conversation directory is still
discovered (see [Conversation discovery](#conversation-discovery)).

- **Secrets** (the path-based secret denylist, matched case-insensitively on
  the file name **before any content is read**, in both Git-index and
  filesystem discovery):
  - `.env` / `.env.*` — process-environment files, plus `*.env` (an exact
    `.env` prefix is required, so `.envrc` and `.environment` are not matched)
  - `*.kubeconfig*` — Kubernetes configuration files
  - `id_rsa`, `id_ed25519`, `id_ecdsa`, `id_dsa` — SSH private keys (matched
    on the exact name, case-insensitively; public keys such as `id_ed25519.pub`
    and unrelated names such as `id_dsa_notes.md` are not withheld)
  - `*.pfx`, `*.p12`, `*.jks` — keystores and truststores
  - `.npmrc`, `.netrc` — package/registry credential files
  - `*.tfstate`, `*.tfvars` — Terraform state and variable files
  - `secrets*.json` — JSON secret bundles
  - `*.local.json` — local override/config files that commonly hold credentials
- **Lockfiles**: `package-lock.json`, `Cargo.lock`, `yarn.lock`,
  `pnpm-lock.yaml`, `poetry.lock`, `composer.lock`, `Gemfile.lock`
- **Palace config**: `agentpalace.yaml`, `agentpalace.yml`, `mempal.yaml`,
  `mempal.yml`, `.gitignore`

Every secret-denylist exclusion is counted in the run's discovery metrics (the
`Files ignored` line / `ProjectSourceDiscovery.skipped`) exactly like any other
skipped candidate, and is also emitted as an **operator-visible skip record**
with the withheld path and a short reason — but never any file content. The
mine summary reports these as `Secrets withheld: N` followed by one
`<path> — secret-shaped path (<reason>)` line per path, so an operator can see
what was withheld rather than having to audit after the fact.

## Federation notes

- **Resolution is palace-side.** The palace that owns a mined row resolves the
  snippet from its local checkout before returning it to any client or remote
  peer. Clients and federated palaces receive plain text; they do not need access
  to the source checkout.
- **`resolve_root` is re-rootable.** Byte/line ranges and `source_file` are
  relative to the checkout root; the absolute path is stored separately. The
  bulk-ingest endpoint lets the receiving palace fill in its own checkout path
  via `server.checkouts`.
- **`content_hash` is the dedupe key.** The row's `content_hash` is computed
  from the real chunk text even though that text is not persisted.
  Branch-delta mining identifies identical chunks across branches by this hash.
- **`commit_hash` anchors invalidation.** Recording the git SHA at mine time
  provides the reference point for merge-base invalidation of branch deltas.

## Federated mining

When a **canonical** mine's wing routes to `mode: remote` (or `mode: combined`
with `write: remote`), running `mine <dir>` routes to the remote palace instead
of writing locally. When the route resolves to `mode: combined` with
`write: both`, exact prepared files are durably staged before local commit and
subsequently delivered by the replication worker (see [Federation guide](Federation.md#write-both--durable-local-first-dual-write-semantics)).

A mine that resolves to a **branch view** — via `--branch`, `--view <name>`, or
automatic detection on a non-canonical checkout — never routes remote. It always
writes to the local palace, whatever the wing's route says.

### Remote-only flow

1. The CLI runs full project discovery, chunking, byte/line-offset calculation,
   and room detection locally — the same pipeline as a local mine — but skips
   embedding and storage (`prepare_project_batch`).
2. It calls `GET /v1/info` on the remote server and requires `"ingest"` in the
   capabilities list. If the capability is absent the run fails with a clear
   message asking the operator to upgrade the remote server (old servers return
   404 for the new route, which produces a `RemoteRejected` error).
3. The prepared files are split into request batches (see [Batching](#batching)
   below) and sent to `POST /v1/ingest/batch`.
4. The server embeds each chunk with its own embedding model and commits the
   drawers using the same pending-run / replace-source machinery as a local mine.
5. Per-file results (`ingested`, `skipped_unchanged`, `failed`) are aggregated
   and printed in the same mine-summary format as a local run.

If the remote is unreachable and the route is `remote` or `combined` with
`write: remote`, the run fails with an explicit error. There is no silent
fallback to local storage (matching the write semantics of other federated
operations). For `write: both`, the CLI reports a durable batch ID. Delivery errors and
progress appear in `agentpalace_status` under `replication.ingestion`; see the
[durability and recovery contract](Federation.md#durable-canonical-mining-write-both).

If the current git branch differs from the repository's default branch, `mine`
prints a warning line before sending. The run is not blocked.

Dry-run mode (`--dry-run`) prepares the batch and prints the plan without
sending any network requests.

### Wire format

Request body for `POST /v1/ingest/batch`:

```
IngestBatchRequest {
    wing:        String,           // target wing name
    repo_id:     String,           // machine-independent repo identity
    agent:       Option<String>,   // client-declared agent name
    commit_hash: Option<String>,   // git SHA at mine time
    files:       Vec<IngestFileDto>,
}
```

Each `IngestFileDto`:

```
IngestFileDto {
    relative_path: String,         // project-root-relative, forward slashes
                                   // (= repo-root-relative when mining a whole
                                   //  repo; server.checkouts must use that root)
    content_hash:  String,         // skip-unchanged key
    file_hash:     Option<String>, // BLAKE3 of full file bytes; None => content rows
    chunks:        Vec<IngestChunkDto>,
}
```

Each `IngestChunkDto`:

```
IngestChunkDto {
    chunk_index: u32,
    room:        String,
    text:        String,           // server embeds this
    // present together iff file_hash is Some:
    byte_start:  Option<u64>,
    byte_end:    Option<u64>,
    line_start:  Option<u32>,
    line_end:    Option<u32>,
}
```

Response body `IngestBatchResponse`:

```
IngestBatchResponse {
    files:    Vec<IngestFileResult>,
    warnings: Vec<String>,         // non-fatal warnings; checkout failures are HTTP errors
}
```

Each `IngestFileResult`:

```
IngestFileResult {
    relative_path:   String,
    status:          String,   // "ingested" | "skipped_unchanged" | "failed"
    drawers_written: usize,    // 0 for skipped or failed
    error:           Option<String>,
}
```

### Repo identity and source keys

`repo_id` is derived from the git remote URL of `origin` and normalized to a
machine-independent form by `derive_repo_id` / `normalize_git_remote_url`:

- Trailing `.git` and trailing `/` are stripped.
- SCP-style `git@host:path` becomes `host/path`.
- URL-style `scheme://[user@]host[:port]/path` becomes `host/path` (port
  dropped; host lowercased; path case preserved).

Examples from the test suite:

| Remote URL | Normalized `repo_id` |
|---|---|
| `git@github.com:Acme/Repo.git` | `github.com/Acme/Repo` |
| `https://github.com/acme/repo.git/` | `github.com/acme/repo` |
| `ssh://git@Host.Example:2222/team/repo` | `host.example/team/repo` |
| `https://user@gitlab.com/a/b` | `gitlab.com/a/b` |

When no `origin` remote is configured, `repo_id` falls back to
`wing:<wing_name>`.

The server computes the source key for each file as:

```
projects:{wing}:{blake3_hex(repo_id)}:{relative_path}
```

This is the same shape as the local canonical key
(`projects:{wing}:{blake3_hex("project:" + repo_id)}:{relative_path}`, see
[Source keys](#source-keys)); the hash input differs because the two keyspaces
live in separate palaces and are never compared directly. What matters is that
both are derived from repository identity rather than a machine-local checkout
path: two clients pushing the same repository to the same remote wing converge on
identical source keys and identical drawer ids.

Federated batches are **always canonical**. The server stamps
`view_name: None` on every row it ingests through this endpoint, and the batch
DTOs carry no view metadata — branch views stay in the client's local palace.

Drawer ids follow the same formula as local mining:

```
{wing}/{room}/{first-12-of-blake3_hex(source_key)}-{chunk_index:04}
```

### Hub-side stale semantics

The receiving server stores **locator rows** (not chunk text) for files where
`file_hash` is present. The `resolve_root` field of every locator row is filled
from `server.checkouts[wing]` (see [Config-Schema.md](Config-Schema.md)).

- **Checkout mapped:** locators resolve fresh text from the server's local
  checkout.
- **Checkout not mapped:** locator-backed batches fail with HTTP 409
  `checkout_unavailable` before writing drawers. Mismatched known commits or file
  hashes also reject the batch. Clients use a content-free preflight when the
  server advertises `ingest_preflight`; the server rechecks on ingestion.
  Existing stale rows are not rewritten. Later changes to a mapped checkout can
  still make previously valid locators stale.

Files whose `file_hash` is `None` (non-UTF-8 fallback) are stored as legacy
content rows — chunk text is persisted verbatim with no locator.

### Skip and replace semantics

Processing is per-file:

- If `get_ingested_file(source_key)` returns a record whose `content_hash`
  matches the request file's `content_hash`, the file is reported
  `skipped_unchanged` (no embedding, no storage write).
- Otherwise the server embeds all chunks, then calls `replace_source_drawers`,
  which commits the new drawers and deletes any stale drawer ids for the same
  source key (handles files that shrank between mines).

One `mine_batch` change event is appended per request when at least one file
was ingested. The event carries `repo_id`, `files_ingested`, `files_skipped`,
`files_failed`, `drawers_written`, and `commit_hash` in its details.

### Batching

To stay within the server's body limit, the client flushes a new request batch
when either limit is reached:

| Limit | Value |
|---|---|
| Files per batch | 64 |
| Chunk text per batch | ~4 MiB (4 × 1 024 × 1 024 bytes) |

The server applies a 16 MiB body size limit to `POST /v1/ingest/batch` (axum's
default is 2 MiB; all other routes keep the default).

### `relative_path` sanitization

The server validates `relative_path` on every file before processing:

- Must not be empty.
- Must not start with `/` (absolute path).
- Must not contain `\` (backslash).
- Must not contain `:` (Windows drive letter or scheme).
- Must not contain `..` path segments (directory traversal).
- Must not contain a `.git` path segment (prevents reading `.git/config` or
  credentials back through locator resolution).

Files that fail validation are reported as `"failed"` with a descriptive error;
the rest of the batch continues processing.

### Diary guard

The server rejects any request targeting the diary wing (`wing_agents`) or any
chunk whose room is the diary room (`diary`) with HTTP 422 and error code
`diary_not_federated`. Diary entries are always palace-local.

## Repository views

Every project mine writes into exactly one **view** of the repository:

- The **canonical** view is the default-branch snapshot. It uses the `projects`
  ingest kind and carries `view_name: None`.
- A **branch** view is a delta against the canonical snapshot. It uses the
  `projects-branch` ingest kind and carries `view_name: Some(<name>)`.

### Automatic view detection

`mine --mode projects` classifies the checkout before ingesting, via
`detect_checkout_view`:

| Checkout | Detected view | Result |
|---|---|---|
| HEAD is on the repository's default branch | `Canonical` | full canonical mine |
| HEAD is on any other branch | `Branch { view_name: <branch> }` | branch-delta mine |
| Detached HEAD | `Branch { view_name: "detached-<12-hex>" }` | branch-delta mine; the hex is a hash of the repository toplevel path |
| Not a Git repository, or no resolvable default branch | `NonGit` / `Canonical` | full mine (pre-view behaviour preserved) |

The default branch is resolved by trying `git symbolic-ref --short
refs/remotes/origin/HEAD`, then the literal `main`, then `master` — the first
reference `git rev-parse --verify` accepts wins.

> **No resolvable default branch means every checkout looks canonical.** A repository
> whose integration branch is named something else (`trunk`, `develop`) and which has no
> `origin` falls into the `(None, _)` arm, which returns `Canonical` deliberately: without
> an integration ref there is no safe delta baseline, so the pre-view behaviour of mining
> the checkout in full is preserved. The consequence is that a plain `mine` on a feature
> branch of such a repository **overwrites the canonical snapshot** with that branch's
> contents rather than storing a view. Pass `--branch` or `--view <name>` explicitly on
> those repositories.

Explicit selectors override detection: `--full` and `--view canonical` force a
canonical mine; `--branch` and `--view <name>` force a branch-delta mine.
`--full` conflicts with `--view`, and `--branch` conflicts with `--view canonical`.

An **automatically** detected branch mine additionally requires that a canonical
snapshot already exists for the project. Without one the run fails rather than
silently storing a delta with nothing to overlay; pass `--full` to mine the whole
checkout instead. Explicit `--branch` / `--view` bypasses this guard.

### Source keys

Canonical rows:

```
projects:{wing}:{blake3_hex("project:" + repo_id)}:{relative_path}
```

Branch rows add the view name as its own segment, so branch views neither collide
with the canonical snapshot nor with each other:

```
projects-branch:{wing}:{blake3_hex("project:" + repo_id)}:{view_name}:{relative_path}
```

The root key is derived from the **stable project identity** (`repo_id` — the
normalized git origin, an explicit `--project-id`, or `wing:<wing>`), not from the
local checkout path. Two checkouts of the same repository on the same machine
therefore converge on the same keys.

> **Legacy keys, and the limits of the migration.** Rows mined before the stable
> project-id migration used `blake3_hex(<absolute checkout path>)` as the root key.
>
> **Canonical legacy rows migrate on the next mine.** Ingest computes the legacy key
> alongside the stable one, removes the old row when it replaces it, and sweeps the
> remaining legacy prefix for paths no longer present.
>
> **Branch legacy rows do not.** That whole path is gated on `branch_name.is_none()`, and
> the branch cleanup pass scans only the stable-project prefix, so legacy
> `projects-branch` rows are neither migrated nor removed by re-mining. They stay in the
> palace and can still surface in `view: "full"` searches. Remove them explicitly with a
> `--wing` + `--kind projects-branch` prune after checking the preview —
> `prune --project-id` cannot select them, because it builds the stable-identity prefix
> these rows were never keyed under. See [CLI Surface → `prune`](CLI-Surface.md#prune).

> **Local canonical re-mine purges stale stable rows.** In addition to the legacy sweep
> above, an unlimited **local** canonical mine (`mine <dir>`, no `--limit`, not `--dry-run`)
> enumerates the current stable prefix
> `projects:{wing}:{blake3_hex("project:" + repo_id)}:` and removes any row whose
> relative path is **not** in the freshly discovered eligible source set. This is what
> makes the discovery safety policy (tracked-index-only population, the secret-path
> denylist, and symlink rejection) retroactive: content that a re-mine now
> excludes — a secret denylisted by name, or a file that only lives outside the tracked
> index — has its previously mined manifests and drawers removed rather than left
> searchable. To avoid treating a sparse or partial working tree as an authoritative
> deletion snapshot, the purge is skipped when any tracked index path is absent from
> disk. The purge is scoped to the current project identity, so re-mining one
> project in a wing never touches another project's rows in the same wing. Rows are
> removed only on an unlimited run; a `--limit` deliberately leaves out-of-limit paths
> in place, and a secret removed this way is reported in `Sources removed: N`.
>
> **Remote canonical mines are additive.** A wing routed with `write: remote` uploads
> the currently eligible files but does not reconcile or delete stale remote rows.
> With `write: both`, removals discovered from the local canonical manifest are also
> durably replicated, in order with updates to the same source. Remote-only historical
> rows absent from the local manifest cannot be swept; `prune` remains local-only.

### Overlay composition at search time

Search is view-scoped rather than view-blind:

- No `view` (or `view: "canonical"`) — canonical rows only; branch views are
  excluded.
- `view: "<branch>"` — the branch view is composed **over** the canonical
  snapshot. For each `(wing, source_file)` present in the branch view, the branch
  row replaces the canonical row. A branch row with `path_state: "deleted"` (a
  tombstone) removes the path from the result set entirely.
- `view: "full"` — every stored repository view is searched independently, with no
  composition.

`(wing, source_file)` is the composition key rather than `repo_id`, so mixed-version
replicas that do not share durable repository IDs still compose correctly.

Because a branch replacement can score lower than the canonical row it shadows,
search widens the candidate window (doubling up to 10× the requested limit) and
re-composes until a full result page survives filtering. Overlay lookups are bounded
to the source files present in the current candidate window, so composing a view never
loads the whole branch.

### Tombstones

On a branch-delta mine, files deleted on the branch relative to the merge-base are
recorded as tombstone rows: a drawer under the branch source key with
`path_state: "deleted"` and the fixed content `Deleted branch path tombstone`. A
tombstone hides its path in **every** room of the view, not just the room it is
stored in.

Tombstones are durable and idempotent — an unchanged tombstone is left in place
across runs and is not counted in `Sources removed`.

## Branch-delta mining

`mine --branch` mines only the files that differ from the repository's default
branch, making it efficient for ongoing branch work. Automatic detection produces
the same result on a non-canonical checkout without the flag.

### Delta computation

1. The default branch reference is resolved by trying, in order:
   - `git symbolic-ref --short refs/remotes/origin/HEAD`
   - literal `main`
   - literal `master`
   The first reference that `git rev-parse --verify` accepts is used.
   If none resolves, `mine --branch` exits with an error.

2. The merge-base commit between the default branch reference and `HEAD` is
   computed with `git merge-base`.

3. The delta set is the union of:
   - Files changed or added in the working tree relative to the merge-base
     (`git diff --name-only --diff-filter=d <merge-base>`).
   - Untracked files (`git ls-files --others --exclude-standard`).

   Uncommitted edits are intentionally included — the purpose is to embed
   exactly what you are working on, not just what is committed.

4. Paths reported by git are repo-root-relative. When the project root is a
   subdirectory of the repo, paths are re-relativized to the project root;
   paths outside the project root are dropped.

### Source-key namespace

Branch runs use the `projects-branch` namespace and carry the view name as a key
segment — see [Source keys](#source-keys) above. This ensures branch rows never
collide with a canonical mine of the same wing, nor with another branch view,
allowing all of them to coexist in one palace and be composed at search time.

### Cleanup pass

On every branch-delta run, after ingesting the delta, the CLI lists all source
keys under `projects-branch:{wing}:{root_key}:{view_name}:` and replaces drawers
for any file whose key is **not** in the current delta and is **not** a live
tombstone (file reverted to base). The replacement is an empty commit — it
removes stale drawers without leaving orphaned rows. The count of removed sources
is reported as `Sources removed: N` in the mine summary.

Files deleted on the branch are not simply dropped: they are replaced by
tombstone rows (see [Tombstones](#tombstones)) so they keep shadowing the
canonical snapshot. An unchanged tombstone is left in place and does not count
towards `Sources removed`.

This means the branch store is always consistent with the current delta: rebase,
merge, or reverting a file immediately cleans up the previously mined drawers on
the next run.

### Branch-delta is always local

A resolved branch view overrides the wing's federation route — whether it came
from `--branch`, `--view <name>`, or automatic detection. Even if the wing is
configured as `mode: remote` or `mode: combined` with `write: remote`, a branch
mine always writes to the local palace; only canonical mines are eligible for
federated batch ingest. The intended workflow is:

- Team or CI mines the full repository into the **remote** shared palace via
  the normal `mine` command (remote route).
- Each developer mines their local branch delta into their **local** palace.
- When search runs over a combined wing, both sides are merged. The
  `content_hash` deduplication ensures chunks that appear in both the remote
  full mine and the local branch delta are not double-counted.

`--branch` is not supported for conversation (`--mode convos`) mining; using
both together exits with an error.
