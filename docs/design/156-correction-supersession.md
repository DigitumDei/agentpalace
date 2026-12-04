# Design: correction and supersession for ordinary drawers (#156)

Status: **accepted; all eight decisions made 2026-12-04; implementation follows section 6.** Issue:
[#156](https://github.com/DigitumDei/agentpalace/issues/156). Section 3 was read from the code at `main`
`7a6c151`, not run. *(proposed)* marks names that do not exist yet. A **target** is the drawer being
corrected, a **replacement** holds the current account, and a **correction record** links them.

## 1. Decisions (all made 2026-12-04)

1. **Scope of 0.3. DECIDED 1a:** issue items 1, 2, 3, 6 (local and one remote palace), 7, and the
   whole-drawer part of 4. Not (b) review of dependent facts (item 5), nor (c) partial correction.
2. **Kinds. DECIDED 2a:** `superseded` (was true, the world changed), `corrected` (false from the start),
   `retracted` (withdrawn, no replacement). Not (b) adding `disputed`, nor (c) two kinds.
3. **Record store. DECIDED 3a:** an append-only SQLite table read with each query; not (b) LanceDB status.
4. **Ordinary search. DECIDED 4b:** show the replacement, labelled; not (a) mark the old hit, nor (c).
5. **Who may correct. DECIDED 5a:** anyone who may write to the target's wing; not (b) filer only, nor (c)
   delete permission to retract. Cost: any writer can hide a true drawer by retracting it ("Authority").
6. **Tool surface. DECIDED 6a:** two tools, 72 to 74: `agentpalace_correct_drawer` *(proposed)* writes;
   read-only `agentpalace_get_drawer` *(proposed)* returns a drawer by ID with its chain, so clients can allow
   reads and prompt on writes. Not (b) a `drawer_id` mode on `agentpalace_search`.
7. **Which drawers can be corrected. DECIDED 7b:** authored (`mcp`, `federation_write`) and diary drawers.
   Each target row pins its content hash and a correction applies only to that body, because
   `agentpalace_diary_update` rewrites a body under the same ID ("Changed target"). Not (a), nor (c) mined.
8. **Federation. DECIDED 8a:** a correction lives in its target's palace, routed like any write behind a
   new capability; `write: both` replicates it. Not (b) cross-palace corrections, nor (c) local only.

## 2. Behaviour

**Writing.** `agentpalace_correct_drawer` takes `targets` (1 to 32 drawer IDs in one wing), `kind`, `reason`
(required, bounded), replacement `content` (required unless `retracted`, refused then), optional `valid_to`
(`superseded` only: when the old fact stopped being true, as in `knowledge_graph_facts`), `added_by`,
`operation_id`, and `expected_heads` *(proposed)*: an optional map from target ID to the correction ID the
caller believes is its head. It files the replacement, in its targets' wing, and the record as one operation;
it refuses an exact copy of any drawer, not a near-duplicate of its targets. **Undo:** `action: "withdraw"`.

**Record** *(proposed `drawer_corrections`, plus a row per target with its content hash)*: ID, kind,
replacement or none, reason, `valid_to`, server-set `recorded_at`, actor (owner, credential, asserted agent,
as in provenance format 1), `operation_id`, pending or committed state. A withdrawal is a later row naming the
correction. Committed rows never change; a pending row commits or, rejected at commit, goes with its replacement.

**Chains and conflicts.** A drawer's **head** is the latest unwithdrawn committed record naming it; reads
follow replacements at most 16 steps. A target with a head needs an `expected_heads` entry naming exactly
that head; a headless target needs none, so omitting the map means "none is corrected". A missing, extra or
wrong entry, a cycle, or a missing or mined target rejects the whole write, stores nothing, and lists each
mismatching target with its actual head. The checks run before the pending insert and again in the committing
transaction against committed records only, so of two concurrent corrections of one target only the first
commits (the "concurrent heads" test). A withdrawal's correction must still be unwithdrawn when it commits.

**Idempotency.** `(actor, operation_id)` is unique, as in `skills`. The record is inserted pending with a
pinned replacement ID, the replacement is written to LanceDB, then record and change event commit in one
transaction (`commit_ingest`'s order). Head, chain, search, duplicate-check and `agentpalace_get_drawer` reads
ignore pending records. Same key and request complete or replay; a different one conflicts. A pending record
never retried is inert. PR 1 decided: open deletes pending records older than the stale-run cutoff (one
hour), and the stale-run pruning removes their uncommitted replacements (`docs/Mined-Storage.md`).

**Search and duplicates.**
- **Fetch:** the ranker is asked for `2 × limit` hits instead of `limit`; one SQLite query looks them up.
- **Swap:** a hit whose drawer has a head is swapped for its chain's end: the current account's own
  drawer (ID, wing, room, text, provenance) with a `replaces` *(proposed)* list, one entry per matched
  drawer it stands for: ID, `similarity`, kind, reason, `valid_to`, `recorded_at`, `by`, correction ID.
- **Similarity:** the result's `similarity` is the best score among the drawers it replaced, and
  `similarity_source: "replaced"` says so; both are its own when it also matched at a better rank.
- **Collapse:** a current account that is also a hit, or that several hits lead to, appears once at
  its best rank with every replaced drawer listed.
- **Retraction:** a hit whose head is a retraction is dropped and listed, bodiless, in a response-level
  `retracted` *(proposed)* list (ID, wing, room, kind, reason, `recorded_at`, `by`), beside `results`;
  a hit whose chain ends in a retraction is listed the same way, as the matched drawer with the
  retraction's reason, `recorded_at` and `by`, plus the retracted chain end's ID.
- **Changed target:** a correction applies to the body it pinned. A hit whose stored content hash differs
  from the pinned one is neither swapped nor dropped: it is returned as itself with a `correction` member
  (kind, reason, `recorded_at`, `by`, correction ID, current account's ID if any, `target_changed: true`).
  This holds for all three kinds; a chain stops at the first changed link. `replaces` never carries it.
- **Page:** then cut to `limit`; if swaps and drops leave fewer, the page is short, with no second fetch.
- **Scope:** replacements share their targets' wing, so a wing filter or scoped token never gets another
  wing's drawer; a room filter selects what matched, so a replacement in another room still shows.
- **Deleted replacement:** the hit stays unswapped, with `replacement_missing: true` and the correction ID.
- **CLI:** `search` prints the current account with a line "replaces <id> (<kind>)".
- **Duplicate checks:** `agentpalace_check_duplicate` and the add path are not ordinary search: a match on
  a corrected or retracted drawer is still a match, refused as today, with a `correction` member (kind, reason,
  correction ID, current account's ID, `target_changed`), so an agent re-filing a retracted claim sees why.
- **Exact-ID read:** `agentpalace_get_drawer` returns any drawer with its full chain and `target_changed`.

**Authority.** `agentpalace_diary_update` is filer-only because it overwrites the body. A correction erases
nothing, names its actor and can be withdrawn. The cost of 5a: any writer can hide a true drawer from search
by retracting it; the `retracted` list names who did, and the drawer stays readable. Conversely, a diary
entry's filer can bring a corrected entry back into ordinary search by editing it; the marker stays on it.

**No inference.** Prose corrections are not detected or migrated; nothing is inferred from recency or similarity.
**Wake-up** shows a `drawer_corrected` event with `wing`, `room`, kind, targets and replacement; a withdrawal
appends `drawer_correction_withdrawn`.

## 3. Current behaviour this builds on (`mcp/` is `crates/agentpalace-mcp/src`, and so on)

- Opening a palace runs `reconcile`, which fails stale pending ingest runs and prunes their rows
  (`storage/engine.rs:75`, `346`). Only diary updates rewrite a LanceDB row in place (`engine.rs:319`),
  filer only (`mcp/lib.rs:4216`); the rebuilt row stores the new body's `content_hash`
  (`mcp/lib.rs:4253`, `4986`), and search results carry it (`search/lib.rs:450`).
- Mined IDs come from wing, room, source key and chunk index (`ingest/lib.rs:4693`); re-mining
  overwrites them and deletes stale ones (`engine.rs:415`).
- `search_with` sees only the drawer store and cuts to `limit` after ranking (`search/lib.rs:259`, `425`);
  `tool_search` caps `limit` (`mcp/lib.rs:3185`); the combined merge interleaves origins by rank and drops
  repeated IDs, hashes and texts (`mcp/federation.rs:2994`). The server checks wing access on add
  (`server/lib.rs:1789`), serves `GET /v1/drawers/{id}` (`1333`), hides wingless events from scoped tokens (`5199`).
- The outbox orders delivery only within one ordering key; another key's operations proceed while a
  group backs off (`storage/outbox.rs:567-613`). Drawer adds use the drawer ID as key (`mcp/lib.rs:3670`).
  Delivery retries `is_retryable` errors and fails the rest permanently (`mcp/replication.rs:137`, `173`).

## 4. Compatibility, federation and migration

- **Migration:** one additive SQLite migration. No LanceDB schema change. Legacy drawers have no records.
- **Remote:** `POST /v1/drawers/corrections` *(proposed)* with receipts, advertised as
  `drawer_corrections_v1` *(proposed)*; without it the client refuses, as for `provenance_v1` source
  fields. A remote swaps its own hits before answering (`replaces` on `RemoteDrawerResult`, `retracted` on
  `DrawerSearchResponse`, both optional). The combined merge, which drops repeated drawer IDs, must union the
  `replaces` lists of the copies it collapses (`write: both` returns one per palace). An older remote returns
  unswapped hits, and the client cannot tell them from uncorrected ones.
- **`write: both`:** a new outbox mutation *(proposed)* carries the whole request, replacement content included,
  keyed by the first target's ID. Keys do not order each other, so it can arrive before another target's add,
  or before the correction that creates its target. The remote then answers "target missing" *(proposed)*,
  distinct from other rejections. Delivery retries it while the local outbox still holds an undelivered add of
  that drawer ID, or a correction whose pinned replacement is that drawer, and fails it only when nothing pending
  can create it (for example a target never replicated): a real dead letter, shown in `agentpalace_status`.
- **Related issues:** #212 (a replicated replacement names the remote as first-filing palace), #213
  (`replaces` adds bytes per swapped result), #215 (`since` filtering of the new event).

## 5. Deferred

- **Partial correction** (1a; item 4 and its criterion): drawers have no claim IDs; supersede with full text.
- **Derivation and review state** (1a; item 5, end-to-end criterion): no derivation links are recorded.
- **`disputed`** (2a): needs a resolution flow. **Mined targets** (7b): re-mining reuses IDs; fix at source.
- **Cross-palace corrections, older-peer catch-up and stale copies** (8a; part of item 6): need #191.

## 6. Implementation outline

1. **Storage:** tables, migration, insert/withdraw/head/chain queries, cycle and conflict checks, pending-then-
   commit with the change event, whether open reaps stale pending records. Docs: `docs/Mined-Storage.md`.
2. **Local MCP and CLI:** both tools; search swap, collapse, `retracted` list, changed-target marker
   and page cut; `correction` on duplicate matches; wake-up summary; CLI line. Docs:
   `docs/Release-Scope.md` (72 to 74 tools), tool descriptions, `docs/Provenance.md`, `docs/CLI-Surface.md`.
3. **Server and federation:** route, receipts, capability, server-side swap, outbox mutation, "target missing"
   retry rule, `replaces` union. Docs: `docs/Federation.md`. Tests in each PR: kinds, old-but-valid drawers,
   chains, cycles, retries, concurrent heads, withdrawal, swap, collapse, retraction listing, a diary entry
   edited after correction (PR 2), short pages, deleted replacement, restart, `write: both` with the `replaces`
   union, a multi-target correction with one target's add delayed and a correction of a replacement delivered
   before the one creating it (PR 3), older remote.

## 7. Attribution

This work is motivated by Deepak Akkil et al., *Emergence World: Adversarial Stress-Testing of Long-Horizon
Multi-Agent Systems*, arXiv:2609.17320v1 (2026), Section 5.1.2 ([PDF](https://arxiv.org/pdf/2609.17320),
[HTML](https://arxiv.org/html/2609.17320v1)). The paper reports continued reliance on a false claim after a
public correction. The relationships, storage and API here are our design; the authors did not propose them.
