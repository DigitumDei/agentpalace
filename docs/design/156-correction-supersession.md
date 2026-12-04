# Design: correction and supersession for ordinary drawers (#156)

Status: **open, awaiting decisions.** Issue: [#156](https://github.com/DigitumDei/agentpalace/issues/156).
Code read at `main` `7a6c151`. Names marked *(proposed)* do not exist yet. A **target** is the drawer
being corrected, a **replacement** is the drawer holding the current account, and a **correction
record** is the stored relationship between them.

## 1. Decisions needed

Answer with one letter per item, for example "1a, 2a, 3a, 4a, 5a, 6a, 7a, 8a".

1. **Scope of 0.3.** (a) Issue items 1, 2, 3, 6 (local and one remote palace), 7, and the whole-drawer
   part of 4. (b) (a) plus review of dependent facts (item 5). (c) (b) plus correcting one claim
   inside a drawer. **Recommend (a):** (b) and (c) need data the code does not record (section 5).
2. **Kinds.** (a) `superseded` (was true, the world changed), `corrected` (false from the start),
   `retracted` (withdrawn, no replacement). (b) (a) plus `disputed`. (c) Only `replaced` and
   `retracted`. **Recommend (a):** exactly the item 2 distinction; `disputed` needs a resolution flow.
3. **Where the record lives.** (a) An append-only SQLite table in the operational store, joined in at
   read time. (b) A status on the drawer's LanceDB row plus its `provenance.invalidated_by`.
   **Recommend (a):** the target row is never rewritten, the checks and the change event commit in
   one SQLite transaction, and `docs/Provenance.md` promises provenance says nothing about truth.
4. **Ordinary search.** (a) Keep the old hit at its rank, mark it, attach the current account inline.
   (b) Hide superseded and retracted hits, show the replacement instead. (c) Mark only. **Recommend
   (a):** nothing disappears silently, and the current account arrives whatever its own similarity.
5. **Who may correct.** (a) Anyone who may write to the target's wing. (b) Only the target's filer,
   as for `agentpalace_diary_update`. (c) As (a), but retraction also needs delete permission.
   **Recommend (a):** see "Authority" in section 2.
6. **Tool surface.** (a) One new tool, `agentpalace_correct_drawer` *(proposed)*, for all three
   kinds, withdrawal and a history read by ID. (b) `supersedes`/`corrects` arguments on
   `agentpalace_add_drawer` plus a retraction tool. **Recommend (a):** both add one tool (72 to 73),
   but (b) sends corrections through the add path, whose near-duplicate refusal a reworded
   correction usually trips and which ignores `operation_id` on local-only writes.
7. **Undo.** (a) A later record withdraws a correction; nothing is erased. (b) No undo; supersede
   again. **Recommend (a):** (b) cannot restore a drawer another writer wrongly retracted.
8. **Federation.** (a) A correction lives in its target's palace and is routed like any write, gated
   on a new capability; `write: both` replicates it. (b) (a) plus corrections of drawers held by
   another palace. (c) Local only. **Recommend (a):** (b) needs the 0.4 local replica (#191).

## 2. Proposed behaviour (if the recommendations are accepted)

**Writing.** `agentpalace_correct_drawer` takes `targets` (1 to 32 drawer IDs in one wing), `kind`,
`reason` (required, bounded), replacement `content` (required for `superseded` and `corrected`,
refused for `retracted`), optional `valid_until` (`superseded` only: the date the old fact stopped
being true), `added_by`, `operation_id` and `expected_head`. It files the replacement and the record
as one operation. The replacement is refused if it exactly copies an existing drawer, but not as a
near-duplicate of its own targets. `action: "withdraw"` withdraws a named correction;
`action: "history"` returns a drawer's chain by ID (MCP has no other exact-ID drawer read).

**Record** *(proposed table `drawer_corrections`, plus one row per target)*: ID, kind, replacement or
none, reason, `valid_until` (when the world changed), server-set `recorded_at` (when it was recorded),
actor (owner, credential, asserted agent, as in provenance format 1), `operation_id`, `withdrawn_by`.
Rows are only inserted.

**Chains and conflicts.** A drawer's **head** is the latest unwithdrawn record naming it. Reads follow
replacements to the end of the chain, at most 16 steps. A write is rejected when the replacement chain
would reach a target (cycle), when a target has a head that `expected_head` does not name (concurrent
or unaware correction), or when a target is missing, a diary entry, or mined: diary entries are
rewritten in place and mined rows replaced on re-mine, so the record would point at moving content.

**Idempotency.** `(actor, operation_id)` is unique, as in `skills`. The record is inserted pending
with a pinned replacement ID, the replacement is written to LanceDB, then the record commits with its
change event in one transaction, the order `commit_ingest` uses. The same key and request replay the
first result; a different request under the key is a conflict.

**Search and duplicates.** After ranking, results are looked up by ID in one query. A result with a
head gains a `correction` member: `status`, `correction_id`, `reason`, `valid_until`, `recorded_at`,
`by`, and `current` (the chain end's ID, wing, room, text and provenance; `null` for a retraction;
ID only if it is also a result). It is absent when there is no head, like `stale` and `view`. Ranking
is unchanged. Duplicate checks refuse as today and each match carries the same member, so an agent
re-filing a retracted claim sees why. `agentpalace_search` gains `history: true` *(proposed)*,
listing every record in each hit's chain, withdrawn ones included.

**Wake-up** shows change events, not drawer bodies, so it shows a `drawer_corrected` *(proposed)*
event carrying `wing` (or scoped tokens never see it), `room`, kind, targets and replacement.

**Authority.** `agentpalace_diary_update` is filer-only because it overwrites the body. A correction
erases nothing, names its actor, sits beside the original and can be withdrawn. The cost of 5a: any
writer can mark a true drawer retracted; readers see who did, and 4a keeps the original visible.

**No inference.** Prose corrections are not detected or migrated, nothing is inferred from recency or
similarity, and legacy drawers have no head. Delete is unchanged; a deleted replacement reports
`current: null, current_missing: true`.

## 3. Current behaviour this builds on

Paths: `core/` is `crates/agentpalace-core/src`, `storage/`, `mcp/`, `search/`, `server/` likewise.

- Every drawer result carries `history`, `deleted_by`, `invalidated_by` (`core/record_provenance.rs:160`).
  Nothing sets them for drawers: `append_history` (`core/provenance.rs:2350`, cap 128) has no caller;
  only the server's KG invalidation sets `invalidated_by` (`server/lib.rs:2491`, `storage/sqlite.rs:1748`).
- A drawer is one LanceDB row with `provenance_json` (`storage/lance.rs:160`). In-place rewrite by
  `merge_insert` (`lance.rs:562`) is used only by diary updates (`storage/engine.rs:319`). Delete is hard
  (`lance.rs:589`). Re-mining deletes stale rows (`engine.rs:415`).
- `self_observations` supersede by a revision-checked status change plus an append-only review table
  (`sqlite.rs:204-238`, `2135-2239`); `skills.supersedes_version` is automatic, with
  `UNIQUE(author, idempotency_key)` (`storage/skills.rs:233-239`, `310`). KG invalidation sets
  `valid_to` in place by triple, with no reason (`sqlite.rs:1759-1825`); facts may name a
  `source_drawer_id` (`sqlite.rs:115`).
- `agentpalace_add_drawer` uses `operation_id` only on remote and `write: both` routes
  (`mcp/lib.rs:690`, `3484`, `3629`); a local retry mints a new ID and is refused as an exact
  duplicate (`3504`, `3650`). Change events are logged after the commit, errors ignored (`5006`).
- `agentpalace_diary_update` refuses any agent but the filer (`mcp/lib.rs:4216`). Wake-up returns
  identity, status, change events and diary entries (`2357-2437`).
- Results are built in `search_with`, which sees only the drawer store (`search/lib.rs:259`, `425`);
  MCP adds `stale`, `view`, provenance (`mcp/lib.rs:3322-3340`); duplicate checks are semantic (`4892`).
- The server checks wing write access on add (`server/lib.rs:1789`), gates delete separately
  (`1337`), stores keyed-add receipts (`1810-1868`), advertises `provenance_v1` and
  `changes_commit_order` (`1627-1642`), and hides wingless events from scoped tokens (`5199`).
- `write: both` stages an outbox operation with an ordering key (`mcp/lib.rs:2118`; the drawer ID
  for adds, `3670`), delivered in order per key to remotes with `idempotent_mutations`
  (`mcp/replication.rs:53`, `209-216`). Kinds: ingest, drawer add/delete, KG add/invalidate (`23`).

## 4. Compatibility, federation and migration

- **Migration:** one additive SQLite migration. No LanceDB schema change. Legacy drawers have no records.
- **Remote:** `POST /v1/drawers/corrections` *(proposed)* with receipts, advertised as
  `drawer_corrections_v1` *(proposed)*; without it the client refuses, as for `provenance_v1` source
  fields. The server annotates its own search hits via an optional `correction` on `RemoteDrawerResult`,
  which older clients ignore. An older remote sends none, indistinguishable from "no correction".
- **`write: both`:** a new outbox mutation *(proposed)* carries the whole request, replacement content
  included, ordered by the first target's ID so it queues behind that target's pending add. A remote
  missing the target rejects it; the operation dead-letters and shows in `agentpalace_status`.
- **Related issues:** #212 (a replicated replacement names the remote as first-filing palace), #213
  (`current` adds bytes per result; `history` is opt-in), #215 (`since` filtering of the new event).

## 5. Deferred

- **Partial correction** (item 4, a criterion): drawers have no claim IDs; supersede with full text.
- **Derivation and review state** (item 5, the end-to-end criterion): only KG facts name a source
  drawer, and nothing records which summaries derive from which drawers.
- **`disputed`** and its tests: needs a resolution flow. **Diary and mined targets:** see section 2.
- **Cross-palace corrections, older-peer catch-up and stale copies** (part of item 6): need #191.

## 6. Implementation outline

1. **Storage:** tables, migration, insert/withdraw/head/chain queries, cycle and conflict checks,
   pending-then-commit with the change event. Docs: `docs/Mined-Storage.md`.
2. **Local MCP:** the tool, `correction` on search and duplicate results, `history`, wake-up summary.
   Docs: `docs/Release-Scope.md` (72 to 73 tools), tool descriptions, `docs/Provenance.md`
   (corrections sit beside provenance), `docs/CLI-Surface.md` if CLI `search` prints the status.
3. **Server and federation:** route, receipts, capability, search annotation, outbox mutation.
   Docs: `docs/Federation.md`. Each PR carries its tests (kinds, old-but-valid drawers, chains,
   cycles, retries, concurrent heads, withdrawal, restart, `write: both`, older remote).

## 7. Attribution

Motivated by Deepak Akkil et al., *Emergence World: Adversarial Stress-Testing of Long-Horizon
Multi-Agent Systems*, arXiv:2609.17320v1 (2026), Section 5.1.2 ([PDF](https://arxiv.org/pdf/2609.17320),
[HTML](https://arxiv.org/html/2609.17320v1)), reports continued reliance on a false claim after a public
correction. The relationships, storage and API here are our design; the authors did not propose them.
