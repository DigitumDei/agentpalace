# Design: correction and supersession for ordinary drawers (#156)

Status: **open, awaiting decisions.** Issue: [#156](https://github.com/DigitumDei/agentpalace/issues/156).
Code read at `main` `7a6c151`; section 3 was read from the code, not exercised by running anything.
*(proposed)* marks names that do not exist yet. A **target** is the drawer being corrected, a
**replacement** holds the current account, and a **correction record** links them.

## 1. Decisions needed (answer as "1a, 2a, 3a, ...")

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
6. **Tool surface.** Writes: one tool, `agentpalace_correct_drawer` *(proposed)*, for the three kinds
   and withdrawal, not arguments on `agentpalace_add_drawer`, whose near-duplicate refusal a reworded
   correction trips and which ignores `operation_id` on local-only writes. Reads, kept in a separate
   tool so clients can allow reads and prompt on writes: (a) a read-only `agentpalace_get_drawer`
   *(proposed)*, one drawer by ID with its chain, 72 to 74 tools; (b) a `drawer_id` mode on
   `agentpalace_search`, 72 to 73. **Recommend (a):** search requires and embeds a `query`, so an ID
   mode would be a second tool behind one name. Storage `get_drawer` and REST `GET /v1/drawers/{id}`
   already exist, and (a) closes the exact-ID read gap for item 7.
7. **Which drawers can be corrected.** (a) Authored drawers only (`mcp`, `federation_write`).
   (b) (a) plus diary entries. The record pins the target's content hash, because
   `agentpalace_diary_update` rewrites the body under the same ID (`replace_drawer`), so a later
   update shows the correction as applying to an earlier, no longer stored body. (c) (b) plus mined
   drawers, whose IDs come from wing, room, source key and chunk index, so re-mining puts other text
   under the same ID when chunks shift and deletes the rest. **Recommend (b):** agents record claims
   in diaries, and diary is local-only, so (b) adds no federation work. Fix mined claims at the source.
8. **Federation.** (a) A correction lives in its target's palace and is routed like any write, gated
   on a new capability; `write: both` replicates it. (b) (a) plus corrections of drawers held by
   another palace. (c) Local only. **Recommend (a):** (b) needs the 0.4 local replica (#191).

## 2. Proposed behaviour (if the recommendations are accepted)

**Writing.** `agentpalace_correct_drawer` takes `targets` (1 to 32 drawer IDs in one wing), `kind`,
`reason` (required, bounded), replacement `content` (required for `superseded` and `corrected`,
refused for `retracted`), optional `valid_to` (`superseded` only: the date the old fact stopped
being true, named as in `knowledge_graph_facts`), `added_by`, `operation_id` and `expected_head`. It
files the replacement and the record as one operation. The replacement is refused if it exactly
copies an existing drawer, but not as a near-duplicate of its own targets. **Undo:**
`action: "withdraw"` records a withdrawal of a named correction; nothing is erased.

**Record** *(proposed table `drawer_corrections`, plus one row per target with its content hash)*:
ID, kind, replacement or none, reason, `valid_to` (when the world changed), server-set `recorded_at`
(when it was recorded), actor (owner, credential, asserted agent, as in provenance format 1),
`operation_id`, `withdrawn_by`. Rows are only inserted.

**Chains and conflicts.** A drawer's **head** is the latest unwithdrawn record naming it. Reads follow
replacements to the end of the chain, at most 16 steps. A write is rejected when the replacement chain
would reach a target (cycle), when a target has a head that `expected_head` does not name (concurrent
or unaware correction), or when a target is missing or mined (decision 7).

**Idempotency.** `(actor, operation_id)` is unique, as in `skills`. The record is inserted pending
with a pinned replacement ID, the replacement is written to LanceDB, then the record commits with its
change event in one transaction, the order `commit_ingest` uses. The same key and request replay the
first result; a different request under the key is a conflict.

**Search and duplicates.** After ranking, results are looked up by ID in one query. A result with a
head gains a `correction` member: `status`, `correction_id`, `reason`, `valid_to`, `recorded_at`,
`by`, `target_changed` (body differs from the pinned hash), and `current` (the chain end's ID, wing,
room, text and provenance; `null` for a retraction; ID only if also a result). It is absent when there
is no head, like `stale` and `view`. Ranking is unchanged. Duplicate checks refuse as today and each
match carries the same member. `agentpalace_get_drawer` returns the full chain, withdrawals included.

**Wake-up** shows change events, not drawer bodies, so it shows a `drawer_corrected` *(proposed)*
event carrying `wing` (or scoped tokens never see it), `room`, kind, targets and replacement.

**Authority.** `agentpalace_diary_update` is filer-only because it overwrites the body. A correction
erases nothing, names its actor, sits beside the original and can be withdrawn. The cost of 5a: any
writer can mark a true drawer retracted; readers see who did, and 4a keeps the original visible.

**No inference.** Prose corrections are not detected or migrated; nothing is inferred from recency or
similarity. Delete is unchanged; a deleted replacement reports `current: null, current_missing: true`.

## 3. Current behaviour this builds on

Paths: `core/` is `crates/agentpalace-core/src`, `storage/`, `mcp/`, `search/`, `server/` likewise.

- Every drawer result carries `history`, `deleted_by`, `invalidated_by` (`core/record_provenance.rs:160`).
  Nothing sets them for drawers: `append_history` (`core/provenance.rs:2350`, cap 128) has no caller;
  only the server's KG invalidation sets `invalidated_by` (`server/lib.rs:2491`, `storage/sqlite.rs:1748`).
- A drawer is one LanceDB row (`storage/lance.rs:160`). Only diary updates rewrite one in place
  (`lance.rs:562`, `storage/engine.rs:319`), and only the filer may (`mcp/lib.rs:4216`). Delete is
  hard (`lance.rs:589`). Mined IDs come from wing, room, source key and chunk index
  (`ingest/lib.rs:4693`); re-mining overwrites them and deletes stale ones (`engine.rs:415`).
- `self_observations` and `skills` supersede by updating a status column on the old row, with an
  append-only review table (`sqlite.rs:204-238`, `storage/skills.rs:233-239`). KG invalidation sets
  `valid_to` in place by triple, with no reason (`sqlite.rs:1759-1825`); facts may name a
  `source_drawer_id` (`sqlite.rs:115`).
- `agentpalace_add_drawer` uses `operation_id` only on remote and `write: both` routes
  (`mcp/lib.rs:690`, `3484`, `3629`). Change events are logged after the commit, errors ignored (`5006`).
- Results are built in `search_with`, which sees only the drawer store (`search/lib.rs:259`, `425`).
  Wake-up returns identity, status, change events and diary entries (`mcp/lib.rs:2357-2437`).
- The server checks wing write access on add (`server/lib.rs:1789`), gates delete separately
  (`1337`), stores keyed-add receipts (`1810-1868`), serves `GET /v1/drawers/{id}` (`1333`), and hides
  wingless events from scoped tokens (`5199`).
- `write: both` stages outbox operations delivered in order per ordering key (`mcp/lib.rs:2118`,
  `mcp/replication.rs:53`); drawer adds use the drawer ID (`mcp/lib.rs:3670`).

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
  (`current` adds bytes per corrected result), #215 (`since` filtering of the new event).

## 5. Deferred

- **Partial correction** (item 4, a criterion): drawers have no claim IDs; supersede with full text.
- **Derivation and review state** (item 5, the end-to-end criterion): only KG facts name a source
  drawer, and nothing records which summaries derive from which drawers.
- **`disputed`** and its tests: needs a resolution flow. **Mined targets:** decision 7.
- **Cross-palace corrections, older-peer catch-up and stale copies** (part of item 6): need #191.

## 6. Implementation outline

1. **Storage:** tables, migration, insert/withdraw/head/chain queries, cycle and conflict checks,
   pending-then-commit with the change event. Docs: `docs/Mined-Storage.md`.
2. **Local MCP:** both tools, `correction` on search and duplicate results, wake-up summary.
   Docs: `docs/Release-Scope.md` (72 to 74 tools), tool descriptions, `docs/Provenance.md`
   (corrections sit beside provenance), `docs/CLI-Surface.md` if CLI `search` prints the status.
3. **Server and federation:** route, receipts, capability, search annotation, outbox mutation.
   Docs: `docs/Federation.md`. Each PR carries its tests (kinds, old-but-valid drawers, chains,
   cycles, retries, concurrent heads, withdrawal, restart, `write: both`, older remote).

## 7. Attribution

This work is motivated by Deepak Akkil et al., *Emergence World: Adversarial Stress-Testing of
Long-Horizon Multi-Agent Systems*, arXiv:2609.17320v1 (2026), Section 5.1.2
([PDF](https://arxiv.org/pdf/2609.17320), [HTML](https://arxiv.org/html/2609.17320v1)). The paper reports
continued reliance on a false claim after a public correction. The relationships, storage and API in
this document are our design; the authors did not propose or evaluate them.
