# Design: correction and supersession for ordinary drawers (#156)

Status: **accepted; all eight decisions made 2026-12-04; implementation follows section 6.** Issue:
[#156](https://github.com/DigitumDei/agentpalace/issues/156). Section 3 was read from the code at `main`
`7a6c151`, not run. *(proposed)* marks names that do not exist yet. A **target** is the drawer being
corrected, a **replacement** holds the current account, and a **correction record** links them.

## 1. Decisions (all made 2026-12-04)

1. **Scope of 0.3. DECIDED 1a:** issue items 1, 2, 3, 6 (local and one remote palace), 7, and the
   whole-drawer part of 4. Not (b) review of dependent facts (item 5), nor (c) partial correction.
2. **Kinds. DECIDED 2a:** `superseded` (was true, the world changed), `corrected` (false from the
   start), `retracted` (withdrawn, no replacement). Not (b) adding `disputed`, nor (c) two kinds.
3. **Record store. DECIDED 3a:** an append-only SQLite table read with each query; not (b) LanceDB status.
4. **Ordinary search. DECIDED 4b:** show the replacement, labelled; not (a) mark the old hit, nor (c).
5. **Who may correct. DECIDED 5a:** anyone who may write to the target's wing; not (b) filer only, nor (c)
   delete permission to retract. Cost: any writer can hide a true drawer by retracting it ("Authority").
6. **Tool surface. DECIDED 6a:** two tools, 72 to 74: `agentpalace_correct_drawer` *(proposed)* writes,
   read-only `agentpalace_get_drawer` *(proposed)* returns one drawer by ID with its chain; separate so
   clients can allow reads and prompt on writes. Not (b) a `drawer_id` mode on `agentpalace_search`.
7. **Which drawers can be corrected. DECIDED 7b:** authored (`mcp`, `federation_write`) and diary drawers.
   Each target row pins its content hash, because `agentpalace_diary_update` rewrites a body under the
   same ID, so a correction can be shown as applying to an earlier body. Not (a), nor (c) mined drawers.
8. **Federation. DECIDED 8a:** a correction lives in its target's palace, routed like any write behind a
   new capability; `write: both` replicates it. Not (b) cross-palace corrections, nor (c) local only.

## 2. Behaviour

**Writing.** `agentpalace_correct_drawer` takes `targets` (1 to 32 drawer IDs in one wing), `kind`,
`reason` (required, bounded), replacement `content` (required unless `retracted`, refused then),
optional `valid_to` (`superseded` only: when the old fact stopped being true, named as in
`knowledge_graph_facts`), `added_by`, `operation_id` and `expected_heads` *(proposed)*: an optional map
from target ID to the correction ID the caller believes is that target's head. It files the replacement,
always in its targets' wing, and the record as one operation; it refuses an exact copy of any drawer,
not a near-duplicate of its targets. **Undo:** `action: "withdraw"` records a withdrawal; nothing is erased.

**Record** *(proposed `drawer_corrections`, plus a row per target with its content hash)*: ID, kind,
replacement or none, reason, `valid_to` (when the world changed), server-set `recorded_at`, actor
(owner, credential, asserted agent, as in provenance format 1), `operation_id`, and a pending or committed
state. A withdrawal is a later row naming the correction. Committed rows never change or disappear; a
pending row either commits or, if rejected at commit, is removed with its replacement.

**Chains and conflicts.** A drawer's **head** is the latest unwithdrawn committed record naming it;
reads follow replacements at most 16 steps. A target with a head needs an `expected_heads` entry naming
exactly that head; a headless target needs none, so omitting the map means "none is corrected". A missing
entry, an entry for a headless target, or one naming another head is a mismatch. Any mismatch, a cycle,
or a missing or mined target rejects the whole write, stores nothing, and lists each mismatching target
with its actual head. The checks run before the pending insert and again in the committing transaction,
against committed records only, so of two concurrent corrections of one target only the first commits
(the "concurrent heads" test). A withdrawal's correction must still be unwithdrawn when it commits.

**Idempotency.** `(actor, operation_id)` is unique, as in `skills`. The record is inserted pending with
a pinned replacement ID, the replacement is written to LanceDB, then the record and its change event
commit in one transaction (`commit_ingest`'s order). Pending records are ignored by head, chain, search,
duplicate-check and `agentpalace_get_drawer` reads. Same key and request complete or replay the write; a
different one conflicts. A pending record never retried is inert, and its replacement is an ordinary
drawer; PR 1 decides whether opening the palace reaps both, as `reconcile` does for stale ingest runs.

**Search and duplicates.**
- **Fetch:** the ranker is asked for `2 × limit` hits instead of `limit`; one SQLite query looks them up.
- **Swap:** a hit whose drawer has a head is swapped for its chain's end: the current account's own
  drawer (ID, wing, room, text, provenance) with a `replaces` *(proposed)* list, one entry per matched
  drawer it stands for: ID, `similarity`, kind, reason, `valid_to`, `recorded_at`, `by`, correction
  ID, and `target_changed` (that drawer's body no longer matches the pinned hash).
- **Similarity:** the result's `similarity` is the best score among the drawers it replaced, and
  `similarity_source: "replaced"` says so; both are its own when it also matched at a better rank.
- **Collapse:** a current account that is also a hit, or that several hits lead to, appears once at
  its best rank with every replaced drawer listed.
- **Retraction:** a hit whose head is a retraction is dropped and listed, without its body, in a
  response-level `retracted` *(proposed)* list (ID, wing, room, kind, reason, `recorded_at`, `by`),
  beside `results`; a hit whose chain ends in a retraction is listed the same way, as the matched
  drawer with the retraction's reason, `recorded_at` and `by`, plus the retracted chain end's ID.
- **Page:** then cut to `limit`; if swaps and drops leave fewer, the page is short, with no second fetch.
- **Scope:** replacements share their targets' wing, so a wing filter or scoped token never gets another
  wing's drawer; a room filter selects what matched, so a replacement in another room still shows.
- **Deleted replacement:** the hit stays unswapped, with `replacement_missing: true` and the correction ID.
- **CLI:** `search` prints the current account with a line "replaces <id> (<kind>)".
- **Duplicate checks:** `agentpalace_check_duplicate` and the add path are not ordinary search: a match
  on a corrected or retracted drawer is still a match, refused as today, and carries a `correction`
  member (kind, reason, correction ID, current account's ID), so an agent re-filing a retracted claim
  sees why.
- **Exact-ID read:** `agentpalace_get_drawer` returns any drawer with its full chain.

**Wake-up** shows change events, not drawer bodies, so it shows a `drawer_corrected` *(proposed)*
event carrying `wing` (or scoped tokens never see it), `room`, kind, targets and replacement.

**Authority.** `agentpalace_diary_update` is filer-only because it overwrites the body. A correction
erases nothing, names its actor and can be withdrawn. The cost of 5a: any writer can hide a true
drawer from search by retracting it; the `retracted` list names who did, and the drawer stays readable.

**No inference.** Prose corrections are not detected or migrated; nothing is inferred from recency or similarity.

## 3. Current behaviour this builds on (`mcp/` is `crates/agentpalace-mcp/src`, and so on)

- Opening a palace runs `reconcile`, which fails stale pending ingest runs and prunes their rows
  (`storage/engine.rs:75`, `346`). Only diary updates rewrite a LanceDB row in place (`engine.rs:319`),
  filer only (`mcp/lib.rs:4216`). Mined IDs come from wing, room, source key and chunk index
  (`ingest/lib.rs:4693`); re-mining overwrites them and deletes stale ones (`engine.rs:415`).
- `agentpalace_add_drawer` uses `operation_id` only on remote and `write: both` routes (`mcp/lib.rs:3484`).
- `search_with` sees only the drawer store and cuts to `limit` after ranking (`search/lib.rs:259`, `425`);
  `tool_search` caps `limit` by the low-CPU setting (`mcp/lib.rs:3185`). The combined merge
  interleaves origins by rank and drops repeated IDs, hashes and texts (`mcp/federation.rs:2994`).
- The server checks wing access on add (`server/lib.rs:1789`), serves `GET /v1/drawers/{id}`
  (`1333`), and hides wingless change events from scoped tokens (`5199`). `write: both` delivers
  in order per ordering key (`mcp/replication.rs:53`); drawer adds use the drawer ID (`mcp/lib.rs:3670`).

## 4. Compatibility, federation and migration

- **Migration:** one additive SQLite migration. No LanceDB schema change. Legacy drawers have no records.
- **Remote:** `POST /v1/drawers/corrections` *(proposed)* with receipts, advertised as
  `drawer_corrections_v1` *(proposed)*; without it the client refuses, as for `provenance_v1` source
  fields. A remote swaps its own hits before answering (`replaces` on `RemoteDrawerResult`, `retracted`
  on `DrawerSearchResponse`, both optional). The combined merge, which drops repeated drawer IDs, must
  union the `replaces` lists of the copies it collapses (`write: both` returns one per palace). An
  older remote returns unswapped hits, and the client cannot tell them from uncorrected ones.
- **`write: both`:** a new outbox mutation *(proposed)* carries the whole request, replacement content
  included, ordered by the first target's ID so it queues behind that target's pending add. A remote
  missing the target rejects it; the operation dead-letters and shows in `agentpalace_status`.
- **Related issues:** #212 (a replicated replacement names the remote as first-filing palace), #213
  (`replaces` adds bytes per swapped result), #215 (`since` filtering of the new event).

## 5. Deferred

- **Partial correction** (1a; item 4 and its criterion): drawers have no claim IDs; supersede with full text.
- **Derivation and review state** (1a; item 5 and the end-to-end criterion): only KG facts name a
  source drawer, and nothing records which summaries derive from which drawers.
- **`disputed`** and its tests (2a): needs a resolution flow.
- **Mined drawers as targets** (7b): re-mining puts other text under the same ID; fix them at the source.
- **Cross-palace corrections, older-peer catch-up and stale copies** (8a; part of item 6): need #191.

## 6. Implementation outline

1. **Storage:** tables, migration, insert/withdraw/head/chain queries, cycle and conflict checks,
   pending-then-commit with the change event, whether open reaps stale pending records.
   Docs: `docs/Mined-Storage.md`.
2. **Local MCP and CLI:** both tools; search swap, collapse, `retracted` list and page cut;
   `correction` on duplicate matches; wake-up summary; CLI line. Docs: `docs/Release-Scope.md`
   (72 to 74 tools), tool descriptions, `docs/Provenance.md`, `docs/CLI-Surface.md`.
3. **Server and federation:** route, receipts, capability, server-side swap, outbox mutation, `replaces`
   union in the combined merge. Docs: `docs/Federation.md`. Tests in each PR: kinds, old-but-valid
   drawers, chains, cycles, retries, concurrent heads, withdrawal, swap, collapse, retraction listing,
   short pages, deleted replacement, restart, `write: both` with the `replaces` union, older remote.

## 7. Attribution

This work is motivated by Deepak Akkil et al., *Emergence World: Adversarial Stress-Testing of
Long-Horizon Multi-Agent Systems*, arXiv:2609.17320v1 (2026), Section 5.1.2
([PDF](https://arxiv.org/pdf/2609.17320), [HTML](https://arxiv.org/html/2609.17320v1)). The paper reports
continued reliance on a false claim after a public correction. The relationships, storage and API in
this document are our design; the authors did not propose or evaluate them.
