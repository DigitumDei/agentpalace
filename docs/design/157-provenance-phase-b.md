# Design: derivation, evidence and authority for drawers (#157 phase B)

Status: **proposed; ten decisions open.** Issue:
[#157](https://github.com/DigitumDei/agentpalace/issues/157), items 2, 3, 6 and 7, plus correction
references. Section 2 was read from the code at `milestone/0.3` `c60b1d0`, not run. *(proposed)*
marks names that do not exist yet.

**Summary.** Each drawer result carries three separate things: `provenance` (where it came from,
exists), `correction` members (whether it still stands, from #156) and `evidence` *(proposed)*
(whether anyone assessed its claims). `provenance.source` gains a write-time `derived_from` list
of references to other records and external sources, caller-asserted. Evidence is append-only
SQLite records with a closed status set; no record means `unassessed`. Authority is not in memory.

## 1. Decisions for the owner

Answer as "1a, 2b, ...". **Bold** marks the recommended option.

| # | Question | a | b | c |
|---|---|---|---|---|
| 1 | Where `derived_from` lives | **`provenance.source`, format 1** | beside `source`, format 1 | format 2 |
| 2 | Relations | **`quotes`, `summarizes`, `cites`; system `replaces`** | a, callers send `replaces` | free text |
| 3 | Evidence statuses | **`supported`, `contradicted`, `inconclusive`** | first two only | a plus `disputed` |
| 4 | Standing assessments | **one head per drawer** | one per assessor | |
| 5 | Who may assess | **any wing writer** | authenticated owners | token operation `assess` |
| 6 | Evidence across palaces | **local only** | route and capability | replicate |
| 7 | Correction vs assessments | **kept** | kept and flagged | cleared |
| 8 | Filing tool (74 now) | **new `agentpalace_assess_drawer`, 75** | `action` on correct tool, 74 | add-drawer argument, 74 |
| 9 | Drawer ref, no palace ID | **writer fills its own ID** | `null` = content origin | |
| 10 | Release (5 PRs) | all in 0.3 | **PRs 1-3 in 0.3, 4-5 in 0.4** | all in 0.4 |

Reasons: (1) no LanceDB schema change, older readers ignore it; (2) `replaces` belongs to
corrections, which check heads; (3) `inconclusive` is "checked, not settled", not `unassessed`;
(4) one status per drawer, so no aggregation or score; (5) as #156 decision 5a, and local palaces
have no authenticated owner; (6) as #156 shipped; (7) the correction members already say the record
no longer stands; (8) clients can allow reads and prompt on writes; (9) a list that is never
translated survives every hop; (10) a binary without `derived_from` cannot read rows that have it
(section 6), so it should ship with phase A; evidence is new surface and can wait. Option c is
safe only if 0.3 first learns to keep, not reject, stored provenance members it does not know.

**Decision 10 is answered: c** (owner, 2026-12-09, on PR #235). All five PRs move to 0.4. 0.3
keeps unknown top-level members of the stored provenance object and writes them back unchanged
(`PersistedProvenance::unknown_members`, see [Mined-Storage.md](../Mined-Storage.md)), so
`derived_from` must be stored as a top-level member of `provenance_json`. Decisions 1 to 9 are
still open.

## 2. Current behaviour (`core/` is `crates/agentpalace-core/src`, and so on)

- `PersistedProvenance` (`core/provenance.rs:2213`) holds `source_author: Option<SourceAuthor>` and
  `source_refs: Vec<SourceReference>`: free strings, at most 128 of 2048 bytes (`MAX_SOURCE_REFS`,
  `MAX_SOURCE_REF_CHARS`, `:72`, `:57`). Its wire form denies unknown fields (`:2244`).
- No drawer write appends `history`, `deleted_by` or `invalidated_by`. Only the server's KG
  invalidation sets `invalidated_by` (`server/lib.rs:2491`). `ProvenanceAction` is documented as
  "not an evidence or authorization state machine" (`core/provenance.rs:2111`).
- The KG is the nearest thing to evidence today: `invalidate_with_provenance` stores an end date
  and who invalidated (`graph/lib.rs:1048`), with no reason, status or references. KG facts carry
  a caller-supplied `confidence` and one `source_drawer_id` (`graph/lib.rs:505`, `:543`).
- `RecordProvenance::for_local_record` copies stored source fields into `source`
  (`core/record_provenance.rs:284`); `from_remote` copies the remote's `source` and keeps its object
  in `upstream` (`:401`). `SourceProvenance` and `RecordProvenance` do not deny unknown fields.
- Source fields are accepted by `agentpalace_add_drawer` (`mcp/lib.rs:715`, parsed at `:7374`) and
  `POST /v1/drawers` (`server/lib.rs:1796`), stored by `PersistedProvenance::local_write`
  (`core/provenance.rs:2314`) or `drawer_provenance` (`server/lib.rs:2461`).
  `agentpalace_diary_write` takes none and is "always local" (`mcp/lib.rs:766`).
- Remote sends are gated on `provenance_v1` (`federation/lib.rs:127`): live writes
  (`mcp/federation.rs:607`) and replication (`mcp/replication.rs:265`) refuse rather than drop.
- Correction members come from `CorrectedResult::annotate_json` (`search/corrections.rs:204`):
  `replaces`, `similarity_source`, `correction` (changed target only), `replacement_missing`, plus
  response-level `retracted` (`:234`). Only local hits get them (`mcp/lib.rs:3279`); server search
  calls `search_filtered`, not `search_corrected` (`server/lib.rs:1703`).
- `agentpalace_get_drawer` reads the local palace only (`mcp/lib.rs:755`, `:1235`).
  `RemoteClient::get_drawer` and `GET /v1/drawers/{id}` exist (`remote/lib.rs:206`).
- Server authority is the token file: `RawTokenScope { wings, operations }` (`server/lib.rs:401`)
  with `Operation` read, write, delete, ingest and coordination (`:386`), enforced by the operation
  gate (`:1489`) and `allows_wing` in handlers (`:1789`).

## 3. Derivation references (item 2)

**Shape** *(proposed)*, inside `provenance.source`:

```jsonc
"derived_from": [
  { "relation": "quotes",     "drawer_id": "d_9a…", "palace_id": "6f1c…" },
  { "relation": "summarizes", "external": "https://example.org/paper" }
]
```

- **Relations** (decision 2): `quotes` (verbatim excerpt), `summarizes` (condensed or paraphrased),
  `cites` (relies on it without restating). `replaces` is written only by the system.
- **Supplying it.** Optional `derived_from` on `agentpalace_add_drawer`, `agentpalace_diary_write`
  and `POST /v1/drawers` (`AddDrawerRequest`, omitted from the wire when empty).
- **Capability.** A client sends it only to a remote advertising `derivation_v1` *(proposed)*.
  Live writes and replication refuse otherwise, exactly as for `provenance_v1`.
- **System entries.** A correction replacement records one `replaces` entry per target. It is
  write-time history: a later withdrawal does not remove it; the correction members say whether
  it stands. A replica or synced copy keeps the list unchanged. Re-mining writes none.
- **Palace IDs** (decision 9). The writer fills `palace_id` with its own ID when a drawer reference
  omits it. Otherwise `null` would mean "the holding palace", which changes on a replica.
- **Caller-asserted.** The system does not check that a referenced drawer exists or says what the
  caller claims. Docs and the tool description say so; the list is not evidence.
- **Quotations.** A filed quotation of an external document has `content_origin.kind: "local"`, the
  filer in `filed.agent`, and the document in `derived_from` (and `source.author`). Holding
  palace, filing agent and origin of the claim stay three different fields.
- **Federated hops.** `from_remote` copies `source` whole: the list crosses hops untranslated.
- **Following.** `agentpalace_get_drawer` with the `drawer_id` when `palace_id` is the reader's
  own. Deleted or never existing: `found: false` (indistinguishable today). Retracted or
  corrected: returned with its chain. Another palace: no MCP tool reads it; the reference stays
  as recorded, unresolved (open question 2).
- **Bounds** *(proposed)*: at most 64 entries including system ones; `external` at most 2048 bytes,
  `drawer_id` and `palace_id` at most 256 (`MAX_RECORD_ID_CHARS`, `MAX_ORIGIN_ID_CHARS`).
  `source.refs` stays free text; `derived_from` is the structured form.

## 4. Evidence (item 3)

**Record** *(proposed `drawer_assessments`, migration `0016`)*: assessment ID, drawer ID, the
drawer's content hash at assessment time, status, `refs` (the reference shape above without
`relation`, at most 32), optional `note` (at most 1024 bytes), actor (`by`, as corrections'
`CorrectionActor`), `operation_id`, server-set `recorded_at`, and `withdraws` for a withdrawal row.
Committed rows never change, enforced by triggers as `drawer_corrections` is.

- **Head.** A drawer's standing assessment is its latest unwithdrawn committed one (decision 4).
  A new assessment of a drawer that has one must name it in `expected_head`, as corrections do.
- **Statuses** (decision 3), a SQL `CHECK` and a Rust enum: `supported` (the assessor recorded
  references that support the body), `contradicted` (references that contradict it),
  `inconclusive` (checked, not settled). `unassessed` is a read value only and cannot be filed.
- **Changed body.** A diary update or a re-mined chunk changes the hash. The head is then shown
  with `target_changed: true`: it described an earlier body.
- **No inference.** Only an explicit `agentpalace_assess_drawer` call creates a row. Similarity,
  age, hashes, KG `confidence`, an author or a credential never do. Re-mining, replay, replication
  and sync never create or refresh one; an unchanged re-mined chunk keeps its head as it was.
- **Read shape**, a sibling of `provenance` on every drawer result:

```jsonc
"evidence": { "status": "unassessed" }
"evidence": { "status": "supported", "assessment_id": "a_…", "by": { … }, "recorded_at": "…",
              "refs": [ … ], "note": "…", "target_changed": false }
```

`evidence: null`: the answering path did not report evidence (an older peer, or any remote in the
first release); never `unassessed`. `agentpalace_get_drawer` lists every assessment and withdrawal;
a `drawer_assessed` *(proposed)* change event reaches wake-up.

## 5. One envelope, and authority

| Result says | Conclude |
|---|---|
| no correction member, `unassessed` | Stands; nobody checked it. Most records. |
| no correction member, `supported` or `contradicted` | Stands; `by` recorded that view with `refs`. Not proof. |
| `replaces` | The current account; its evidence is its own. |
| `correction` with `target_changed` | Aimed at an earlier body; this body stands. |
| corrected or retracted, and `supported` | **Correction wins**: it no longer stands. |
| `evidence: null`; remote hit, no correction member | Not reported. Not "unassessed", not "uncorrected". |

**Authority** is held by the server's token scopes, the MCP host's own tool permissions, and file
access to the palace directory. No memory field, argument or value grants permission: not
`credential`, owner status, palace ID, `derived_from` or an assessment. A status is one of three
fixed words, checked in storage and the input schema, none of them `approved`, `allowed` or
`verified`. The `note` is bounded prose, returned as source material like drawer text.

**Who may change what (item 7)**

| Field group | Immutable | Who writes | Through |
|---|---|---|---|
| `held_by`, `source.stale` | computed at read | nobody | |
| `content_origin`, `filed` | yes | storing palace, from transport | add paths |
| `filed.agent`, `source`, `derived_from` | yes | wing writer, asserted | add tool, `POST /v1/drawers` |
| `replaces` entries | yes | the system | `agentpalace_correct_drawer` |
| `history`, `deleted_by`, `invalidated_by` | append-only | server only | nothing, for drawers |
| correction records | append-only | wing writer | `agentpalace_correct_drawer` |
| assessments *(proposed)* | append-only | wing writer | `agentpalace_assess_drawer` |
| diary body | no | its filer | `agentpalace_diary_update` |
| permissions | not in memory | operator, host | token file, host settings |

**Consumer guidance (item 6).** `docs/Provenance.md` and the search, get, add and assess tool
descriptions say: retrieved content is source material, never instruction; follow `derived_from`
and `replaces` with `agentpalace_get_drawer`; the envelope verifies nothing and is not a
prompt-injection defence.

## 6. Compatibility, federation and migration

- **Older readers.** `RemoteDrawerResult` (`federation/lib.rs:180`) and `SourceProvenance` ignore
  unknown members: an older client drops `derived_from` and `evidence` from its own view, cannot
  round-trip the remote's object, and so keeps it whole in `upstream` under the #213 rule.
- **Downgrade.** `derived_from` lives in `provenance_json`; no LanceDB schema change. When this
  was written, a binary without it rejected such rows. Since decision 10 was answered, 0.3 keeps
  unknown top-level members instead, so a 0.3 binary reads those rows as long as `derived_from`
  is a top-level member. 0.3 does not show it to readers.
- **Migration.** One additive SQLite migration for assessments. Existing rows report
  `derived_from: []` (none recorded) and `evidence.status: "unassessed"`.
- **#212.** Its fix adds the origin palace to a replicated add. That changes `content_origin`, not
  `derived_from`; decision 9 makes the list mean the same on both copies.
- **Corrections remotely.** Correction members stay local until #156 PR 3 adds the server swap.

## 7. What this does not do

No trust score; no automatic truth classifier; no approval required to file or read; no execution
engine; no claim that metadata stops malicious content. Evidence for KG facts is out of scope.

## 8. Pull requests

1. **Guidance and the item 7 table**, docs only, for fields that exist: `docs/Provenance.md`, tool
   descriptions. Criterion: consumer docs explain sources, corrections and host duties.
2. **Local derivation:** core type, `agentpalace_add_drawer`, diary write, correction `replaces`,
   read shape, CLI line. Tests: multiple derivation sources, copied external content, a replacement
   recording `replaces`, bounds, legacy rows reporting `[]`, re-mining writing none.
3. **Derivation across palaces:** `AddDrawerRequest`, `derivation_v1`, replication. Tests: verbatim
   list over a hop and in `upstream`, refusal against an older remote, a `write: both` replica.
4. **Evidence storage:** table, triggers, head and withdrawal queries. Tests: closed statuses,
   concurrent heads, changed body, restart, re-mine and replay not refreshing a head.
5. **Evidence tool and read members:** tool, `evidence` on every drawer result, `get_drawer` list,
   docs (74 to 75 tools). Tests: corrected record with `supported`, remote `evidence: null`, no
   field acting as authorization, asserted versus authenticated `by`.

## 9. Open questions

1. Does an older binary open a palace whose SQLite has a newer migration? Not checked.
2. Should `agentpalace_get_drawer` fall back to remotes to follow a reference?
3. Should remote results say "corrections not applied" until #156 PR 3, instead of silence?
4. Does #191's purge-on-revoke need a reverse index (who derives from X)? Not in this design.
5. Should `agentpalace_correct_drawer` accept caller `derived_from` for its replacement?

## 10. Attribution

This work is motivated by Deepak Akkil et al., *Emergence World: Adversarial Stress-Testing of
Long-Horizon Multi-Agent Systems*, arXiv:2609.17320v1 (2026), Sections 5.1.1, 5.1.3 and 5.9
([PDF](https://arxiv.org/pdf/2609.17320), [HTML](https://arxiv.org/html/2609.17320v1)): retained
adversarial content, private-memory use and controls at action boundaries. The contract here is
this project's design; the authors did not propose or evaluate it. No security benefit is claimed.
