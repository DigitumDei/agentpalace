# Standard Operator Guide

Native coordination state is stored in `storage.sqlite3` and follows the same backup and restore boundary as other operational SQLite data. Preserve this file to retain task revisions, leases, inbox acknowledgements, results, artifacts, idempotency records, and event cursors. See [Native local coordination](Coordination.md#recovery-and-maintenance).

This guide covers the normal Rust deployment path for the single `agentpalace` executable.

## Prerequisites

- Rust toolchain compatible with workspace `rust-version = 1.88`
- Writable home directory for `~/.agentpalace`
- Writable cache directory for embedding assets

## Build

From the `agentpalace` directory:

```bash
cargo build --release -p agentpalace-cli
```

Expected executable:

- `target/release/agentpalace`

ONNX Runtime is statically linked into this executable; no separate runtime library is required.

## First-Time Bootstrap

1. Initialize project-local room config.

```bash
target/release/agentpalace init /path/to/project
```

2. Confirm the reported startup validation status.

Expected statuses:

- `ready`
- `missing_assets`
- `partial_download`
- `corrupted_cache`

3. Ingest data.

```bash
target/release/agentpalace mine /path/to/project
```

4. Validate retrieval.

```bash
target/release/agentpalace search "auth migration"
target/release/agentpalace status
target/release/agentpalace wake-up
```

## Paths And State

Default state roots:

- global config: `~/.agentpalace/config.json`
- palace root: `~/.agentpalace/palace`
- default embeddings cache root: platform cache dir under `agentpalace/embeddings`

Set `AGENTPALACE_CONFIG_DIR` to move the `~/.agentpalace` base directory itself
(`config.json`, `projects.json`, `people_map.json`, and the default
`server_tokens.json` location all move with it) — see
[Config-Schema.md](Config-Schema.md#other-environment-variables). This is
orthogonal to `AGENTPALACE_PALACE_PATH`/`--palace`, which move only the palace
root and take precedence over it for that one path.

Presence checks used by the CLI:

- `storage.sqlite3`
- `lancedb/`

If neither exists, the CLI treats the palace as missing and prints bootstrap guidance.

### Palace ID

From 0.3 each palace has a stable ID: a UUIDv4 created the first time any binary opens it,
stored in `storage.sqlite3` (`config` table, key `palace_id`), and never rewritten. CLI
`status`, MCP `agentpalace_status` and the server's `GET /v1/info` show it, and drawer
provenance uses it to name the palace where content was first filed (see
[Provenance.md](Provenance.md)).

- Restoring a backup, or moving a palace to another machine, keeps its ID. That is intended:
  it is the same palace.
- A copy that is then used **alongside** the original, diverging from it, shares the original's
  ID, and provenance cannot tell the two apart. There is no command to regenerate the ID. For a
  genuinely separate palace, start a fresh one with `init` and mine or import into it instead of
  copying the directory.
- The ID is a label, not a credential. A remote can report any ID, and nothing is authorized by
  it.
- Upgrading to 0.3 adds the ID and starts writing the new provenance fields. Older binaries
  reject rows written by 0.3, so back up before upgrading and do not downgrade a palace that 0.3
  has written to.

## Model Acquisition And Warm Cache

Operational rule:

- Do not treat `init` as proof that assets are already present.
- Treat the startup validation status as the source of truth.
- By default both `agentpalace` and `agentpalace serve --stdio` stay offline and will not download embedding assets. The one deliberate exception is `agentpalace setup`, which runs a model warm-up phase (download-enabled) precisely because it is the step every install path executes; pass `--no-model-warmup` to skip it when you stage the cache yourself.
- Set `AGENTPALACE_EMBED_ALLOW_DOWNLOADS` to an explicit truthy value (`1`, `true`, or `yes`) on first run when you want either binary to bootstrap missing model assets into the local cache.

Recommended sequence:

1. Run `init`.
2. If validation is not `ready`, either:
   set `AGENTPALACE_EMBED_ALLOW_DOWNLOADS=1` and re-run the command to let the binary fetch missing assets, or
   run `agentpalace setup` to warm the embedding model (installer users get this for free), or
   pre-stage/repair the embedding cache out of band before relying on offline operation.
3. Run a small `mine` or `search` flow to warm the chosen profile on the target host.
4. Re-run `search` once to confirm warm-path behavior before calling the host production-ready.

Example first-run bootstrap:

```bash
AGENTPALACE_EMBED_ALLOW_DOWNLOADS=1 target/release/agentpalace mine /path/to/project
```

## MCP Deployment

The MCP binary is the Rust server entrypoint:

```bash
target/release/agentpalace serve --stdio
```

The server exposes the frozen v1 tool set listed in [Release Scope](Release-Scope.md).

Set `AGENTPALACE_LINEAGE_ID` in an MCP host's server environment to bind wake-up and identity
packets to one lineage. The binding is validated by `agentpalace serve --stdio` and cannot be overridden by
model-facing tool arguments. If its target does not exist, the response uses the palace default and
includes instructions for creating the requested lineage with `agentpalace_lineage_set`. Leave it
unset to use the palace default. See [Self-continuity](Self-Continuity.md#binding-a-lineage-to-an-mcp-client).

If the MCP host needs to bootstrap a cold cache on first start, launch it with:

```bash
AGENTPALACE_EMBED_ALLOW_DOWNLOADS=1 target/release/agentpalace serve --stdio
```

## Federation Server Deployment

To share a palace with other clients, run the federation HTTP server:

```bash
target/release/agentpalace serve --bind 127.0.0.1:8765 \
  --token-file ~/.agentpalace/server_tokens.json
```

Operational notes:

- Create the token file first — a JSON array of objects, each with `token`,
  `name`, and `enabled` keys. It is hot-reloaded, so revoking a token (set
  `enabled: false`) takes effect on the next request without a restart.
- Scope tokens with an optional `scopes` array — restrict a token to specific
  wings and operations (`read`, `write`, `delete`, `ingest`, plus three
  `coordination_*` operations reserved for a future release) instead of
  granting it everything. Omitting `scopes` keeps a token unrestricted, which
  is why token files written before this field existed still work unchanged;
  an explicit `"scopes": []` is the opposite — a deliberate lockout with no
  access at all. Like `enabled`, scope edits are picked up on the next request
  via the same hot reload — no restart needed to tighten or loosen a token's
  access. One implication is worth knowing when writing a worker token:
  `coordination_claim` also authorizes `coordination_write` on the same wing, so a
  claim-only token can create tasks and file messages, artifacts and results. It does
  not run the other way, and `coordination_read` is unaffected.
  See [Federation → 1.5 Authorization scopes](Federation.md#15-authorization-scopes)
  for the full model, including which routes reject a wing mismatch outright
  (403) versus mask it as a 404 or filter it out of an aggregate response.
- The server speaks **plain HTTP**. On any untrusted network, run it behind a
  TLS-terminating reverse proxy; never expose raw bearer tokens over the wire.
- `GET /v1/health` is unauthenticated and suitable as a liveness probe; all other
  routes require `Authorization: Bearer <token>`, and — for a scoped token — the
  right scope for that route.
- To resolve mined locator snippets server-side, map wings to local checkout paths
  via `server.checkouts` in `config.json`.
- Locator ingestion now rejects missing checkouts, differing known commits, or
  mismatched file bytes with `checkout_unavailable` (HTTP 409). Update the mapped
  checkout to the mined commit/bytes and retry. For a terminal durable rejection,
  run a fresh mine after repair; status/wake-up retain the failed record and error.
  Phase 1 of #91 adds validation/preflight, not automatic Git fetch.
- Install Git on the receiving server's PATH to enable checkout HEAD diagnostics.
  Without Git or readable Git metadata, commit diagnostics are unavailable but
  file-hash validation still runs. A committed write whose receipt was interrupted
  can finish recovery even if the checkout changes before retry.
- Cold cache bootstrap uses the same `AGENTPALACE_EMBED_ALLOW_DOWNLOADS` rule as the
  other binaries; `AGENTPALACE_STUB_EMBEDDINGS` runs the server with deterministic
  stub vectors for offline testing.

Full setup, client configuration, and the team mining workflow are in the
[Federation guide](Federation.md).

## Maintenance

The maintenance subsystem keeps the palace storage healthy by compacting
fragments, pruning old version data, and optimising vector indices. It is
**enabled by default** and both the HTTP hub (`agentpalace serve`) and stdio
MCP (`agentpalace mcp`, or the no-argument MCP entrypoint) schedule it
automatically by default. Set `background_enabled: false` to
use manual-only maintenance; the one-shot CLI command (`agentpalace maintain`)
remains available while `enabled` is `true`.

### Maintenance Tiers

Each run executes up to three tiers in order:

1. **Vector Index Optimization** — rebuilds LanceDB vector indices for
   faster approximate-nearest-neighbour search.
2. **Fragment Compaction** — merges small LanceDB fragments to reduce
   storage overhead and improve scan performance.  Triggered when the
   number of small fragments exceeds `small_fragment_threshold` (default:
   `10`).
3. **Version Retention** — removes version data rows older than
   `version_retention_hours` (default: `24`).

A tier that commits a new LanceDB table version also makes the next palace graph call
(`agentpalace_traverse`, `agentpalace_find_tunnels`, `agentpalace_graph_stats`) re-derive the
graph once, because the persisted graph snapshot is keyed by the drawers table's data version.
No action is needed. The snapshot lives in `storage.sqlite3` (`graph_documents`, key
`palace_graph:v1`) and needs no separate backup: a missing, older-format or mismatched document
is rebuilt on the next graph call. See
[Mined Storage → Palace graph snapshot](Mined-Storage.md#palace-graph-snapshot).

### Configuration Defaults

| Field | Default | Description |
|---|---|---|
| `enabled` | `true` | Master switch for all maintenance, including `agentpalace maintain`. |
| `background_enabled` | `true` | Whether HTTP and stdio MCP schedule maintenance automatically. |
| `idle_secs` | `300` | Minimum wall-clock seconds since the last write before a run starts. |
| `version_retention_hours` | `24` | Maximum age in hours for retained version rows. |
| `tail_threshold_rows` | `1024` | Row count that triggers incremental vector-index optimization. |
| `small_fragment_threshold` | `10` | Fragment count that triggers small-fragment compaction. |

### Environment Overrides

All six fields can be overridden at process start via environment
variables, which take precedence over `config.json`:

- `AGENTPALACE_MAINTENANCE_ENABLED` — true values: `1`, `true`, `TRUE`, `yes`,
  `YES`; false values: `0`, `false`, `FALSE`, `no`, `NO`. Other values are rejected.
- `AGENTPALACE_MAINTENANCE_BACKGROUND_ENABLED` — same boolean values; set it to
  `false` for manual-only maintenance while retaining `agentpalace maintain`.
- `AGENTPALACE_MAINTENANCE_IDLE_SECS` — positive integer; zero is rejected.
- `AGENTPALACE_MAINTENANCE_VERSION_RETENTION_HOURS` — positive integer;
  zero is rejected.
- `AGENTPALACE_MAINTENANCE_TAIL_THRESHOLD_ROWS` — positive integer; zero
  is rejected.
- `AGENTPALACE_MAINTENANCE_SMALL_FRAGMENT_THRESHOLD` — positive integer;
  zero is rejected.

### Idle-Only Automatic Scheduling

When `enabled` and `background_enabled` are both `true`, HTTP and stdio MCP
run maintenance alongside request handling. The scheduling rules are:

- **Startup eligibility check**: on transport startup, one maintenance
  eligibility check runs immediately.  The storage engine initialises its
  activity timestamp at open time, so the first actual run occurs only
  after the configured `idle_secs` interval has elapsed without write
  activity (subject to the lease gate — see below).
- **Loop**: after each run, the task sleeps for `idle_secs` plus a
  randomised jitter of up to 10% of `idle_secs` to desynchronise
  concurrent processes.
- **Idle reset**: storage write paths call `signal_activity()`. Read-only
  requests do not reset this timer, so regular searches and status checks
  do not prevent maintenance.
- **Not idle**: if the background task wakes from sleep and detects
  recent activity (elapsed time < `idle_secs`), it skips the run and
  goes back to sleep.
- **Write-path safety**: the engine checks activity before and between
  maintenance tiers. New write activity causes remaining tiers to be
  skipped; an already-running tier may finish alongside a write.
- **Stdio lifecycle**: EOF or a transport I/O error stops scheduling and
  signals activity. Any active pass finishes through the engine's normal
  cleanup path, releasing its lease before the transport returns. No
  maintenance worker survives a completed stdio connection. HTTP MCP uses
  the hub's existing scheduler rather than starting a second one.

The default idle interval remains 300 seconds. Connections shorter than
that interval, or continuous writes with no idle window, may still need
a planned `agentpalace maintain` run. For agents with shorter pauses between
writes, lower `maintenance.idle_secs` to match the available idle window;
automatic scheduling never bypasses the configured idle gate.

The one-shot CLI command (`agentpalace maintain`) bypasses the
process-local idle gate entirely (sets `idle_secs` to `0`) so the pass
runs immediately.  It still respects the cross-process lease.

### Cross-Process Lease Semantics

Maintenance is coordinated across concurrent processes via a single-row
SQLite advisory lease stored in the palace's `storage.sqlite3`:

- **Claim**: a process must atomically insert or update the lease row
  with its holder ID and a 5-minute TTL.  If another process holds a
  valid (non-expired) lease, the claim is denied.
- **Renewal**: while a tier is executing, the orchestrator re-asserts
  the lease every 60 seconds, extending the TTL by 5 minutes.  If
  renewal fails (e.g. the database connection is interrupted), the
  `lease_lost` flag is set and subsequent tiers are skipped.
- **Release**: after all tiers complete, the lease is released so the
  next contender can proceed immediately.
- **Expiry**: if the holding process crashes or is killed, the lease
  expires after 5 minutes and any contender can reclaim it.
- **`busy_timeout = 0`**: lease acquisition opens a dedicated SQLite
   connection with a zero busy timeout so the claim never blocks on
   database contention.  A denied lease (another process holds it) is
   returned as a non-error skip, not a retry.  Lease renewal and release
   use the normal storage connection, which may block briefly under
   contention.

This ensures that multiple hubs, CLI invocations, or a mix of both
never run maintenance simultaneously on the same palace.

### Observability

The hub exposes maintenance state through two channels:

**`GET /v1/info` (federation API)**

The `InfoResponse` body includes these maintenance fields:

| Field | Type | Description |
|---|---|---|
| `maintenance_enabled` | `bool` | Whether the subsystem is enabled. |
| `maintenance_background_enabled` | `bool` | Whether the HTTP hub schedules maintenance automatically. `false` indicates manual-only maintenance when `maintenance_enabled` is `true`. |
| `maintenance_idle_secs` | `u64` | Configured idle threshold. |
| `maintenance_last_run` | `serde_json::Value` or `null` | Full JSON-serialized [`MaintenanceRunSummary`] of the last maintenance attempt/run summary. Contains `run_id`, `started_at`, `finished_at`, `duration`, `cpu_duration`, `status`, and `tier_results`. |
| `maintenance_status` | `MaintenanceStatus` | Typed status enum: `disabled`, `idle`, `running`, `skipped { reason }`, `aborted { reason }`, `failed { message }`, `completed { status }`. Replaces the ambiguity of a null `maintenance_last_run`. |

**Structured logs**

The storage engine emits `tracing` events (`info`/`warn`/`error`) at key
points during each run, including structured fields like `tier`,
`tail_threshold`, `wall_ms`, `cpu_ms`, and `idle_secs`.  These are
visible in the hub's stderr output and can be ingested by any
`tracing`-compatible observability pipeline.

### One-Shot CLI for Large Existing Palaces

For a palace that has accumulated significant fragmentation or version
data before the maintenance subsystem was introduced (e.g. upgrading
from an older AgentPalace release), the recommended procedure is:

1. **Back up** the palace root (`storage.sqlite3` and `lancedb/`
   together) before running maintenance, in case of unexpected issues.
2. **Run the one-shot CLI command**:
   ```bash
   agentpalace maintain --palace /path/to/palace
   ```
3. **Inspect the output** for per-tier outcomes.  Tiers report
   `completed`, `skipped {reason}`, `aborted {reason}`, or `failed`.
   A `success` or `partial` overall status is expected.
4. **If you run multiple CLI processes concurrently** (e.g. in a CI
   matrix), only the first to claim the SQLite lease will execute;
   the others will report `aborted {concurrent_run}`.
5. **After the initial one-shot pass**, the hub's background maintenance
   will handle incremental compaction and pruning automatically during
   idle periods when `background_enabled` is `true`. When it is `false`,
   schedule further `agentpalace maintain` runs yourself.

The `maintain` command respects the same `enabled`, `version_retention_hours`,
`tail_threshold_rows`, and `small_fragment_threshold` settings from
`config.json` (or environment overrides).  The only difference from
background hub behaviour is that the idle gate is bypassed, so the pass
starts immediately.

## Reclaiming Space From Mined Data

`agentpalace prune` deletes mined project data from the **local** palace by scope. It
previews by default and only deletes with `--yes`:

```bash
# preview everything mined for one project
agentpalace prune --project-id github.com/acme/repo

# drop a single stale branch view
agentpalace prune --project-id github.com/acme/repo --view old-feature --yes

# drop one subtree of a branch view
agentpalace prune --project-id github.com/acme/repo --view old-feature \
  --source-prefix crates/legacy/ --yes
```

Operational notes:

- Prune refuses to run without a narrow scope: pass `--project-id`, or both `--wing` and
  `--kind`. This is deliberate — there is no "prune everything" form.
- Only the two project ingest kinds (`projects`, `projects-branch`) are reachable. Diary,
  narrative, and authored drawers cannot be pruned by this command.
- It never touches a remote palace, even for a wing routed remote.
- Data mined before the stable project-id migration is keyed by checkout path and will not
  match `--project-id`. Re-mining migrates the **canonical** rows; legacy `projects-branch`
  rows are not migrated or cleaned by any mine, so sweep those with `--wing` +
  `--kind projects-branch` after checking the preview.

### `--source-prefix` matches project-root-relative paths

The prefix is matched against the stored source key, whose trailing segment is the file
path **relative to the project root that was mined** — `crates/legacy/foo.rs`, not an
absolute or repo-parent-relative path. Two consequences worth knowing before you reach for
it:

- **Without `--view` it only touches the canonical snapshot.** Branch views are skipped
  (the view name precedes the path in the key), and the skip is reported as a `Note` line.
  Pair it with `--view` to prune inside a branch.
- **It will not clean up linked Git worktrees mined as their own project.** Those files are
  stored relative to the worktree root, so their paths look like `src/lib.rs` — a
  `--source-prefix .claude/worktrees/` scope matches nothing. A prefix like that only
  matches a palace mined *before* discovery began skipping linked worktrees, where the
  parent checkout's mine pulled the worktree in as ordinary subdirectories.

### Pruning a linked worktree

A linked worktree does **not** get its own project identity by default.
`derive_project_id` reads `origin` from the worktree, which is the repository's origin, and
`project_root_relative` resolves against the worktree's own toplevel — so the derived ID is
byte-identical to the main checkout's.

That makes `prune --project-id <repo-id> --yes` the wrong tool: it matches the whole
repository, deleting the canonical snapshot and **every** branch view along with the
worktree's rows. Scope it instead by what actually distinguishes the worktree's data:

```bash
# a worktree mined on its own branch is a branch view — prune that view
agentpalace prune --project-id github.com/acme/repo --view worktree-branch --yes
```

If you need worktrees to be independently prunable, give them a distinct identity **at mine
time** with an explicit `--project-id`; only then does a project-scoped prune isolate them.
`--wing` plus `--kind` is broader still and will cross projects sharing that wing.

Always read the `Matched: N sources` preview before adding `--yes`; a scope that matches
nothing prints `Nothing matched this scope.` rather than failing.

Full flag reference: [CLI Surface → `prune`](CLI-Surface.md#prune).

## Storage Recovery

If the palace is damaged or inconsistent:

1. Stop writes to the affected palace root.
2. Inspect whether `storage.sqlite3` and `lancedb/` both exist.
3. If only one store survived, do not assume the state is complete.
4. Restore both from the same backup point when possible.
5. Re-run ingest from source data for any interval that cannot be restored consistently.

Operational guidance:

- Back up `storage.sqlite3` and `lancedb/` together.
- Do not back up only one side of the storage layout and assume point-in-time consistency.
- Restoring a served palace from an older backup moves its change log backwards. Events
  written between the backup and the restore are gone from the feed as well as from the
  palace. **After restoring a served palace, tell every follower of `GET /v1/changes` to
  discard its cursor and re-read from a full read.** Do not rely on the server to tell them.
  A follower whose cursor is past the restored log's end gets **400 `invalid_params`**
  saying the cursor is ahead of the change log, but only until new writes carry the log
  past that cursor. After that it resumes without any error and silently misses the events
  between the restore point and its cursor. The server cannot tell the difference, because
  the restore also brings back every stored sequence marker. See
  [Federation §1.4](Federation.md#the-change-feed-get-v1changes).

The first open by a 0.3 or later binary applies migration `0013_change_log_commit_sequence`,
which rebuilds the `change_log` table in `storage.sqlite3` to add a commit sequence. The
rebuild copies every row and takes time in proportion to the change log's size. It runs in
the same transaction as any other pending migration, so an interrupted open leaves the old
table in place and the next open retries it. When several processes open the palace at
once (for example MCP servers restarted together), the first takes the write lock and the
others wait for it, up to two minutes, and then find the migration already applied. Back up
before upgrading. See
[Release Scope → Breaking Changes](Release-Scope.md#03--change-feed-ordered-by-commit-sequence-issue-191)
for what an older binary does with an upgraded palace.

The first open by a binary that includes migration `0015_change_log_fixed_width_occurred_at`
applies it. It rewrites each `change_log.occurred_at` that is not yet in the fixed-width UTC
form (see [Mined Storage → Change log](Mined-Storage.md#change-log)). It is a single `UPDATE`
over the table, so it also takes time in proportion to the change log's size, and it runs in
the same transaction, with the same two-minute wait for other openers, as `0013`.

Opening a palace reconciles interrupted ingest runs in `storage.sqlite3`'s `ingest_runs`
table. Runs untouched for more than one hour are handled as follows:

- A `pending` run is marked `failed` (`WARN marking stale pending ingest run as failed`).
  Its uncommitted drawers and diary summaries are removed.
- A `failed` diary run has its uncommitted drawers and diary summaries removed, then moves
  to the terminal `finalized` status (`WARN finalizing stale failed diary ingest run`).
  Each run logs this warning once; later opens skip it. The row and its `failed_reason`
  stay for diagnosis.

A stale `pending` diary run goes through both steps on two separate opens. The first open
removes its leftovers, marks it `failed` and logs the first warning. An open at least an
hour later selects it again as a stale failed diary run, removes any leftovers again,
finalizes it and logs the second warning. Both warnings for the same `run_id` are expected.

Older binaries ignore `finalized` rows, so downgrading does not require any cleanup.

A drawer add that hits a LanceDB error leaves one of these traces (issue #218; details in
[Mined Storage → Ingest runs and failed writes](Mined-Storage.md#ingest-runs-and-failed-writes)):

- `WARN drawer rows were added but index maintenance failed` — the add succeeded and its run
  committed; only index maintenance failed. The next write or open retries it. No action is
  needed unless the warning repeats, which points at the LanceDB indexes themselves.
- `WARN drawer add reported an error but wrote every row; committing its ingest run` — the
  LanceDB `add` returned an error but every row is stored and matches the requested drawer,
  so the run committed and the caller got success (diary writes keep their summary).
  `WARN drawer add failed after writing some rows; ...` (field `found`) or `WARN drawer add
  failed and rows under its IDs are not the requested drawers; ...` (field `mismatched`) — the
  caller got an error, the run is `failed`, and the listed rows stay. Reconcile never removes
  them for a non-diary run; delete them by ID if they are unwanted. A failed diary run's drawer
  is pruned by the stale failed diary run step above. No failed write leaves a run `pending`.
- A non-diary run in `failed` status with the write's error as `failed_reason` — usually the
  write failed before anything was added (for example a duplicate ID or wrong embedding
  dimensions); it can also be a failed `add` (see the previous item). Reconcile leaves
  failed non-diary runs alone, so a pre-existing drawer with the same ID is never deleted.

## Durable Replication Recovery

`write: both` federation routes are asynchronous and durable (issue #127): the
MCP process commits the local mutation immediately and persists a replication
intent in `replication_outbox` (inside `storage.sqlite3`), then a background
worker delivers it to the remote with a stable `operation_id`. Because the
outbox lives in the same SQLite file as the palace schema, operator backup and
recovery guidance above applies to it unchanged.

Canonical `mine` with `write: both` uses this worker too (issue #131). Each file's
exact remote payload and local recovery snapshot are staged before local replacement.
The foreground mine makes no remote calls. Start `agentpalace serve` or
`agentpalace serve --stdio` with the same palace and federation configuration to deliver it. Restarting
finishes staged local effects from durable snapshots, then resumes unacknowledged remote
records. Files not yet staged when a process crashes require another mine. Keep SQLite,
LanceDB, the outbox and receipts in the same consistent palace backup. Recovery snapshots
retain prepared content and embeddings while staged; activation atomically discards these local
snapshots and old drawer IDs, retaining a fingerprint and source metadata. Remote request content
remains in the outbox. Do not delete `ingest-locks/` files while processes run.

Observe the replication pipeline through `agentpalace_status` (and the status
embedded in `agentpalace_wake_up`):

- `replication.backlog` — pending/leased/retryable counts, the age of the oldest
  pending operation, the attempt count and last error of the oldest retryable
  operation, plus failed/cancelled totals. A non-zero `retryable_count` or
  `pending_count` means some queued write has not reached the remote yet.
- `replication.recent_terminal_failures` — the newest operations that hit an
  authoritative permanent error (e.g. HTTP 401, or a semantic/content duplicate
  with a different remote `drawer_id`). Each entry carries the `operation_id`,
  remote, mutation kind, attempt count, and `last_error`. `agentpalace_status` lists the
  newest `failure_limit` operations (default 10, at most 100). Wake-up instead groups the
  newest 100 by remote and `last_error` and reports each group once (see
  [Wake-up response budget](#wake-up-response-budget)).
- `replication.ingestion` — pending/retryable/failed/total batch counts, per-file state
  counts, oldest pending timestamp and `oldest_pending_age_seconds`. A partially failed
  batch can also be pending. Terminal entries additionally identify the batch, record
  and source path. Fix terminal rejection, then run a fresh mine; for outages, simply
  restore the remote and leave the worker running. Do not clear receipts or the outbox.
- `replication.phase_metrics` — per-phase latency aggregates
  (`duplicate_search`, `embedding`, `commit`, `outbox_wait`,
  `delivery_attempt`, `remote_acknowledge`) with count/last/total/max/avg
  millisecond statistics. These are process-local and reset on restart; they
  are also emitted as `tracing` events under target `agentpalace_metrics`.

Operational rules:

- A remote outage does **not** require re-applying the originating MCP tool
  call. The queued intent retries indefinitely with bounded exponential backoff
  and jitter; fix the remote and watch `replication.backlog` drain.
- A `recent_terminal_failures` entry is the terminal answer: the remote
  authoritatively rejected that mutation (wrong credentials, or a stable-
  identity conflict the receiver would repeat on every retry). Resubmitting the
  tool call unchanged will reproduce the same terminal result. Investigate the
  `last_error` instead.
- For MCP drawer/KG intents, startup reconciliation settles intents whose local mutation never
  committed: committed mutations are activated and delivered, uncommitted
  intents are cancelled. Uncommitted intents younger than a five-minute
  ownership grace period (measured against each row's durable `created_at`) are
  left staged instead: another MCP process may share the palace and still be
  applying that mutation, and cancelling it mid-write would make the
  originating process's activation fail and strand the mutation unreplicated.
  Abandoned rows inside that window therefore stay staged — and undeliverable —
  until a later startup reconciliation observes them past the grace period. You
  do not need to intervene for a clean shutdown, but a hard power loss mid-write
  leaves exactly this two-step recovery to the next `McpServer` start.

## Wake-up response budget

`agentpalace_wake_up` bounds its whole response (issue #146). Before this change, each section
was sized on its own and the diary had no entry ceiling, so a busy day produced a response of
about 158 KB.

### Arguments

| Argument | Default | Range | Meaning |
|---|---|---|---|
| `budget_bytes` | 16384 | 4096–262144 (clamped) | Target size of the response text |
| `diary_max` | 20 | 1–100 (clamped) | Most diary entries; the cap is `max(diary_max, diary_limit)` |
| `diary_limit` | 10 | at most 25 | Unchanged: a **minimum**, and the diary's floor under the budget |

Size is the UTF-8 byte length of the pretty-printed JSON text the tool returns. The top-level
`budget` object reports `limit_bytes`, `used_bytes` (the actual size, `budget` included),
`mandatory_bytes`, `over_budget`, and per section (`remote_changes`, `latest_changes`,
`replication_failures`, `status_wings`, `current_project_changes`, `diary`) the `bytes` of that
section's list, the entries `returned`, and the entries `omitted`. `latest_changes` also
reports `repeated_in_current_project`.

### Policy

1. **Mandatory content is never trimmed:** `identity_path`, `identity`, `identity_packet`, the
   `status` protocol and AAAK text, `palace_id`, and `budget`. The remaining fixed members
   (`total_drawers`, `palace_path`, replication backlog and metrics, diary header fields) are
   not trimmed either. `mandatory_bytes` is the response size with every trimmable section
   empty. If it exceeds the budget, wake-up returns everything mandatory whole, puts every
   other section at its floor, and sets `over_budget: true`. No value is ever cut mid-text.
2. **Caps, applied first:**
   - Diary: the newest `max(diary_max, diary_limit)` entries of the window. The window is
     unchanged: every entry last written since `diary_since`, plus older entries up to
     `diary_limit`. `diary.total` counts the whole window and `diary.showing` counts what was
     returned.
   - `status.wings`: the 30 wings with the most drawers (ties by name). `total_drawers` stays
     exact.
   - Terminal replication failures: wake-up reads the newest 100 and groups them by remote and
     `last_error`. Each group appears once in `replication.recent_terminal_failures`: it is the
     group's newest operation plus `count` and `newest_failed_at`. At most 5 groups are kept,
     newest first.
   - `latest_changes`, `current_project.changes` and `remote_changes` keep their existing
     limits. An event shown in `current_project.changes` is not repeated in `latest_changes`.
3. **Budget pass:** while the response is larger than `budget_bytes`, wake-up drops whole
   entries in this section order, oldest first within each section: `remote_changes`,
   `latest_changes`, failure groups, `status.wings` (smallest first), `current_project.changes`,
   then the diary. It stops when the response fits or every section is at its floor. The
   floors keep the project context:
   - `current_project.changes`: its 3 newest events, or all of them when there are fewer;
   - `status.wings`: the 10 wings with the most drawers, or all of them when there are fewer;
   - diary: the entries the `diary_limit` minimum guarantees.

   Every other section can go to zero. When mandatory content alone exceeds the budget, every
   section is returned at its floor. If the response is still too large at the floors,
   `over_budget` is `true`.
4. **Determinism:** the same palace state and arguments select the same entries. The default
   24-hour windows start on a whole second, and the budget measures the clock-generated
   `identity_packet.compiled_at` at its full width, so the time of the call does not move the
   cut-off. Trimming changes only the response; it never deletes or rewrites stored data.

### Retrieving what was omitted

Every section that dropped entries carries an omission object with `count` and `retrieve`.
`retrieve` holds `{tool, arguments}`: call that tool with exactly those arguments.

| Section | Omission object | `retrieve` |
|---|---|---|
| Diary | `diary.omitted` | `agentpalace_diary_read` with `since` (the wake-up window), `until` (newest omitted entry's last update, inclusive) and `last_n`. Entries already shown that share the `until` time are returned again; deduplicate them by `entry_id`. |
| Latest changes | `latest_changes_omitted` | `agentpalace_get_changes_since` with `since` (one nanosecond before the oldest dropped event) and the `limit` that reaches the newest dropped event. The result may also contain events shown under `current_project`. |
| Current project | `current_project.omitted` (also `filter_wing`) | The same call shape. The feed covers every wing, so keep events whose `details.wing` equals `filter_wing`. |
| Remote changes | `remote_changes_omitted` (also `by_remote`) | `agentpalace_get_changes_since` with the `since` and `limit` wake-up used for its fan-out. This returns the same remote pages; keep events whose `origin` is `remote:<name>`. |
| Wings | `status.wings_omitted` (also `drawers`) | `agentpalace_status` (lists every wing). |
| Failure groups | `status.replication.recent_terminal_failures_omitted` (also `operations`) | `agentpalace_status` with `failure_limit` set to the number of failures wake-up grouped. |

To compute a change section's `limit`, wake-up reads at most 10,000 change events after
`since`. A quiet project wing in a busy palace can have its dropped events spread over more
palace-wide events than that. The omission object then carries `"complete": false`
(the member is absent otherwise), and `retrieve` returns only the first 10,000 events. Page on
from the last event received with further `agentpalace_get_changes_since` calls until every
dropped event is found.

When federation is active, `agentpalace_get_changes_since` also merges remote events. Keep
`origin: "local"` events for the local sections. `replication.backlog` remains the exact count
of failed operations, including any beyond the 100 that wake-up groups.

### Compatibility

Existing arguments keep their meaning and existing response members keep their names and
shapes. Every new member is additive. There are two intentional behaviour changes:

- The default response is now bounded, so a busy day no longer returns every diary entry in the
  window. Pass larger `budget_bytes` and `diary_max` (up to 262144 and 100) for a larger
  briefing.
- `latest_changes` no longer repeats events already shown under `current_project`.

Inside wake-up, `recent_terminal_failures` holds one entry per group instead of one per
operation. `agentpalace_status` still lists individual operations.

### Measured baseline

These numbers come from the `wake_up_budget_measurement` test in
`crates/agentpalace-mcp/src/tests/wake_up_budget.rs`. Bytes are the size of the pretty-printed
response text. Token counts are a rough **approximation**, bytes / 4; the real count depends on
the model's tokenizer.

Fixtures:

- **Quiet:** the seeded test palace, 2 diary entries and 3 project changes.
- **Busy day:** 300 diary entries in the 24-hour window across 5 agents, plus project changes.
- **Many wings:** 60 extra wings.
- **Remotes:** 3 mock remotes with 8 change events each, 43 terminal failures in 7
  remote/error groups, and 10 diary entries.

The identity is the 181-byte placeholder. Status protocol and AAAK text are always
3,033 bytes.

Before this change (no total budget):

| Fixture | Total bytes | ~tokens | Diary entries (bytes) | Changes latest / project | Wings | Failures listed | Remote events (bytes) |
|---|---:|---:|---|---|---:|---:|---|
| Quiet | 9,094 | 2,273 | 2 (1,109) | 3 / 3 | 4 | 0 | – |
| Busy day | 157,689 | 39,422 | 300 (140,577) | 8 / 8 | 4 | 0 | – |
| Many wings | 9,605 | 2,401 | 0 | 3 / 3 | 63 (1,324 B) | 0 | – |
| Remotes | 26,951 | 6,737 | 10 (4,855) | 3 / 3 | 4 | 10 (4,508 B) | 24 (7,541) |

With the default budget (16384):

| Fixture | Total bytes | ~tokens | Diary entries | Changes latest / project | Wings | Failure groups | Remote events |
|---|---:|---:|---|---|---:|---:|---|
| Quiet | 8,787 | 2,196 | 2 | 0 / 3 (3 not repeated) | 4 | 0 | – |
| Busy day | 16,126 | 4,031 | 16 of 300 | 0 / 3 of 8 (floor) | 4 | 0 | – |
| Many wings | 8,635 | 2,158 | 0 | 0 / 3 | 30 (33 summed) | 0 | – |
| Remotes | 16,031 | 4,007 | 10 | 0 / 3 | 4 | 3 of 7 | 0 of 24 |

On a quiet palace the response, including the ~715-byte `budget` object, is about half the
default budget, so 16384 trims nothing there. On the busy day, the 3-change project floor and
the wings floor hold, and the diary gives way, down to 16 entries. With
`budget_bytes: 262144, diary_max: 100`, the busy day returns 100 diary entries in 58,532 bytes.
The remotes fixture returns all 24 remote events and 5 failure groups in 25,159 bytes.

Cost: one default call on the busy day rendered the response 10 times and ran 113
pretty-prints (whole response or one section, counted together). That is one render per
dropped entry plus a final one, and each render measures the response twice (actual, and with
clock timestamps at full width). In an unoptimised test build the call took 662 ms, against
958 ms before the budget, because only the capped 20 diary entries are rendered now. Renders
are bounded by the trimmable entries above the floors: up to 25 per remote, plus 25 latest
changes, 5 failure groups, 20 wings, 22 project changes and 100 diary entries.

## Troubleshooting

### `No palace found at ...`

Cause:
- No initialized palace exists at the resolved path.

Response:
- Run `init` and `mine`, or point `--palace` to the correct palace root.

### `version != 1` config failure

Cause:
- The runtime only accepts config schema version `1`.

Response:
- Rewrite the config to the frozen v1 schema or remove the file and let `init` recreate it.

### Startup validation is `partial_download` or `corrupted_cache`

Cause:
- Embedding assets are incomplete or invalid.

Response:
- Repair the selected model cache before relying on offline operation.

### Search or wake-up returns fewer results than expected

Cause:
- Wing or room filters may be narrowing the search.
- Low-CPU mode may be clamping result counts.
- Wake-up's response budget may have dropped entries (look for `omitted` objects and the
  `budget` object).

Response:
- Check the resolved profile and low-CPU settings in `config.json`.
- For wake-up, follow each omission object's `retrieve` call, or pass larger `budget_bytes` and
  `diary_max` (see [Wake-up response budget](#wake-up-response-budget)).
