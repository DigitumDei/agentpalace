# Design: correction and supersession for ordinary drawers (#156)

Status: **3, 4 decided 2026-12-04; six open.** [#156](https://github.com/DigitumDei/agentpalace/issues/156).
Section 3 was read from the code at `main` `7a6c151`, not exercised by running anything.
*(proposed)* marks names that do not exist yet. A **target** is the drawer being corrected, a
**replacement** holds the current account, and a **correction record** links them.

## 1. Decisions needed (answer the open ones as "1a, 2a, 5a, 6a, 7b, 8a")

1. **Scope of 0.3.** (a) Issue items 1, 2, 3, 6 (local and one remote palace), 7, and the whole-drawer
   part of 4. (b) (a) plus review of dependent facts (item 5). (c) (b) plus correcting one claim
   inside a drawer. **Recommend (a):** (b) and (c) need data the code does not record (section 5).
2. **Kinds.** (a) `superseded` (was true, the world changed), `corrected` (false from the start),
   `retracted` (withdrawn, no replacement). (b) (a) plus `disputed`. (c) Only `replaced` and
   `retracted`. **Recommend (a):** exactly the item 2 distinction; `disputed` needs a resolution flow.
3. **Where the record lives. DECIDED 3a (2026-12-04):** (a) an append-only SQLite table, joined in at
   read time; not (b) a status on the LanceDB row plus `provenance.invalidated_by`.
4. **Ordinary search. DECIDED 4b (2026-12-04):** (b) show the replacement, labelled, instead of the old
   hit; not (a) keep and mark the old hit with the current account inline, nor (c) mark only.
5. **Who may correct.** (a) Anyone who may write to the target's wing. (b) Only the target's filer,
   as for `agentpalace_diary_update`. (c) As (a), but retraction also needs delete permission.
   **Recommend (a):** see "Authority" in section 2.
6. **Tool surface.** Writes: one tool, `agentpalace_correct_drawer` *(proposed)*, for three kinds and
   withdrawal, not `add_drawer` arguments (its near-duplicate refusal trips on reworded corrections, and
   it ignores local `operation_id`). Reads stay separate so clients can allow reads and prompt on writes:
   (a) read-only `agentpalace_get_drawer` *(proposed)*, one drawer by ID with its chain, 72 to 74 tools;
   (b) a `drawer_id` mode on `agentpalace_search`, 72 to 73. **Recommend (a):** search requires and embeds
   a `query`; storage `get_drawer` and `GET /v1/drawers/{id}` exist; it closes item 7's exact-ID gap.
7. **Which drawers can be corrected.** (a) Authored only (`mcp`, `federation_write`). (b) (a) plus diary
   entries; the record pins the target's content hash, because `agentpalace_diary_update` rewrites the
   body under the same ID, so later updates show the correction applied to an earlier body. (c) (b) plus
   mined drawers, whose IDs come from wing, room, source key and chunk index, so re-mining puts other
   text under the same ID. **Recommend (b):** agents record claims in diaries, and diary is local-only,
   so (b) adds no federation work. Fix mined claims at the source.
8. **Federation.** (a) A correction lives in its target's palace and is routed like any write, gated
   on a new capability; `write: both` replicates it. (b) (a) plus corrections of drawers held by
   another palace. (c) Local only. **Recommend (a):** (b) needs the 0.4 local replica (#191).

## 2. Proposed behaviour (decisions 3a and 4b, and the recommendations for the open ones)

**Writing.** `agentpalace_correct_drawer` takes `targets` (1 to 32 drawer IDs in one wing), `kind`,
`reason` (required, bounded), replacement `content` (required unless `retracted`, refused then),
optional `valid_to` (`superseded` only: when the old fact stopped being true, named as in
`knowledge_graph_facts`), `added_by`, `operation_id` and `expected_head`. It files the replacement,
always in its targets' wing, and the record as one operation; it refuses an exact copy of any drawer, not a
near-duplicate of its targets. **Undo:** `action: "withdraw"` records a withdrawal; nothing is erased.

**Record** *(proposed `drawer_corrections`, plus a row per target with its content hash)*: ID, kind,
replacement or none, reason, `valid_to` (when the world changed), server-set `recorded_at`, actor
(owner, credential, asserted agent, as in provenance format 1), `operation_id`, `withdrawn_by`. Insert only.

**Chains and conflicts.** A drawer's **head** is the latest unwithdrawn record naming it; reads follow
replacements at most 16 steps. A write is rejected on a cycle, when a target's head is not named by
`expected_head` (concurrent or unaware correction), or when a target is missing or mined (decision 7).

**Idempotency.** `(actor, operation_id)` is unique, as in `skills`. The record is inserted pending with
a pinned replacement ID, the replacement is written to LanceDB, then the record and its change event
commit in one transaction (`commit_ingest`'s order). Same key and request replay; a different one conflicts.

**Search and duplicates.** Search asks the ranker for `2 × limit` hits instead of `limit` and looks
their IDs up in one SQLite query. A hit whose drawer has a head is swapped for its chain's end: the
current account's own drawer (ID, wing, room, text, provenance) with a `replaces` *(proposed)* list,
one entry per matched drawer it stands for: ID, `similarity`, kind, reason, `valid_to`, `recorded_at`,
`by`, correction ID, and `target_changed` (that drawer's body no longer matches the pinned hash). The
result's `similarity` is the best score among the drawers it replaced, and `similarity_source:
"replaced"` says so; both are its own when it also matched at a better rank. A current account that is
also a hit, or that several hits lead to, appears once at its best rank with every replaced drawer
listed. A hit whose head is a retraction is dropped and listed, without its body, in a response-level
`retracted` *(proposed)* list (ID, wing, room, kind, reason, `recorded_at`, `by`), beside `results`;
a hit whose chain ends in a retraction is listed the same way, as the matched drawer with the
retraction's reason, `recorded_at` and `by`, plus the retracted chain end's ID.
The page is then cut to `limit`; if swaps and drops leave fewer, the page is short, with no second
fetch. Replacements share their targets' wing, so a wing filter or wing-scoped token never gets a
drawer from another wing; a replacement in another room is still shown to a room-filtered search,
because the filter selects what matched. If the chain end was deleted, the hit stays unswapped and
carries `replacement_missing: true` and the correction ID. CLI `search` prints the current account
with a line "replaces <id> (<kind>)". `agentpalace_check_duplicate` and the add path are not ordinary
search: a match on a corrected or retracted drawer is still a match, refused as today, and carries a
`correction` member (kind, reason, correction ID, current account's ID), so an agent re-filing a
retracted claim sees why. `agentpalace_get_drawer` returns any drawer with its full chain.

**Wake-up** shows change events, not drawer bodies, so it shows a `drawer_corrected` *(proposed)*
event carrying `wing` (or scoped tokens never see it), `room`, kind, targets and replacement.

**Authority.** `agentpalace_diary_update` is filer-only because it overwrites the body. A correction
erases nothing, names its actor and can be withdrawn. The cost of 5a: any writer can hide a true
drawer from search by retracting it; the `retracted` list names who did, and the drawer stays readable.

**No inference.** Prose corrections are not detected or migrated; nothing is inferred from recency or
similarity. Delete is unchanged (see `replacement_missing` above).

## 3. Current behaviour this builds on (`mcp/` is `crates/agentpalace-mcp/src`, and so on)

- Provenance's `history` and `invalidated_by` are never set for drawers (`core/provenance.rs:2350` has
  no caller; only KG invalidation sets `invalidated_by`, `server/lib.rs:2491`).
- Only diary updates rewrite a LanceDB row in place (`storage/engine.rs:319`), filer only
  (`mcp/lib.rs:4216`). Mined IDs come from wing, room, source key and chunk index
  (`ingest/lib.rs:4693`); re-mining overwrites them and deletes stale ones (`engine.rs:415`).
- `self_observations` and `skills` supersede by a status column plus a review table (`sqlite.rs:204`,
  `storage/skills.rs:233`); KG facts may name a `source_drawer_id` (`sqlite.rs:115`).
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

- **Partial correction** (item 4, a criterion): drawers have no claim IDs; supersede with full text.
- **Derivation and review state** (item 5, the end-to-end criterion): only KG facts name a source
  drawer, and nothing records which summaries derive from which drawers.
- **`disputed`** and its tests: needs a resolution flow. **Mined targets:** decision 7.
- **Cross-palace corrections, older-peer catch-up and stale copies** (part of item 6): need #191.

## 6. Implementation outline

1. **Storage:** tables, migration, insert/withdraw/head/chain queries, cycle and conflict checks,
   pending-then-commit with the change event. Docs: `docs/Mined-Storage.md`.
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
