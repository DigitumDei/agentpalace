# Design: one provenance format for drawer retrieval (#157 phase A)

Status: **decided.** Dion answered the open questions on 2026-11-30 (see "Decisions").
Implementation follows on this branch.
Issue: [#157](https://github.com/DigitumDei/agentpalace/issues/157), phase A as split in
[the issue comment of 2026-09-25](https://github.com/DigitumDei/agentpalace/issues/157#issuecomment-5838679761):
items 1, 4 and 5. Phase B (derivation references, evidence status, authority, correction
references with #156) is out of scope here.

## Research attribution

Issue #157 was inspired by Deepak Akkil et al., *Emergence World: Adversarial Stress-Testing of
Long-Horizon Multi-Agent Systems*, arXiv:2609.17320v1 (2026), especially sections 5.1.1, 5.1.3
and 5.9 on retained adversarial content, private-memory use and controls at action boundaries
([PDF](https://arxiv.org/pdf/2609.17320), [HTML](https://arxiv.org/html/2609.17320v1)). The paper
motivates tracing where retained information came from. The format below is an AgentPalace
design adapted from that motivation. The authors did not propose or test it, and this document
claims no security benefit for it. Metadata alone does not stop prompt injection.

## Goal

Every drawer that a retrieval path returns carries one `provenance` object with the same field
meanings everywhere: local MCP, CLI, the HTTP server, and combined (local plus remote) results
merged by the MCP client. The object separates:

- **who holds this copy** (the palace that answered),
- **where the content was first filed** (this palace or another one),
- **who filed it**, with authenticated identities kept apart from caller-asserted labels,
- **what the content cites as its source** (file, author, references, dates), and
- **what is not recorded**, stated explicitly rather than left out or guessed.

It also gives #191 a defined value for a synced copy: held locally, content from
`remote:<name>`, and the remote's own envelope kept as it was received.

## What the code does today

Each claim is labelled *traced* (read in the code at `main` 7dd887d, file and line given) or
*inferred*.

| # | Finding | Evidence |
|---|---|---|
| 1 | The types already exist. `PersistedProvenance` is stored with a drawer, and `ProvenanceResponse` is its redacted read form (owner ID and email-at-write; issuer and subject withheld). | traced, `crates/agentpalace-core/src/provenance.rs:2169`, `:2456` |
| 2 | Only HTTP-server writes populate it. Local MCP writes always store `provenance: None`, so every locally filed drawer has none. | traced, `crates/agentpalace-mcp/src/lib.rs:4928`; `crates/agentpalace-server/src/lib.rs:1967` |
| 3 | The search core puts provenance into `SearchResult`, but both local MCP search formatters drop it. Local results have no attribution at all. | traced, `crates/agentpalace-search/src/lib.rs:452`; `crates/agentpalace-mcp/src/lib.rs:3220` (combined), `:3304` (local only) |
| 4 | `added_by`, the only attribution a local drawer has, is not in `SearchResult`, so no search output shows it. The HTTP server sends `added_by: None` on every result. | traced, `crates/agentpalace-core/src/search.rs:163`; `crates/agentpalace-server/src/lib.rs:1738` |
| 5 | The HTTP server stores `added_by` in one of two shapes. It is `"<token name>:<claimed name>"` when the caller claims a name that differs from the token name, and the bare token name when no name is claimed or the claimed name equals it. Callers using a local `added_by` send it as the claimed name, so either shape can appear. In the joined form, one string mixes the credential-authenticated token identity with a caller assertion. In the bare form, the value is the credential identity and carries no caller claim at all. A claimed name containing `:` makes the joined form ambiguous. Token names have been rejected if they contain `:` since 95bbe9a (2026-09-19), but nothing on a stored row says whether that rule applied when it was written. The server does not set `creator.agent`. | traced, `crates/agentpalace-server/src/lib.rs:1790-1792`, `:644`, `:2361` |
| 6 | Every palace calls itself `StorageOrigin::Local { origin_id: "local" }`. A remote result's `storage_origin` arrives at the client as `local`, meaning local to the hub, and the client passes it through unchanged. | traced, `crates/agentpalace-server/src/lib.rs:2361`; `crates/agentpalace-mcp/src/federation.rs:2806` |
| 7 | The meaning of `StorageOrigin` is itself unclear. The enum doc says "where a record was originally created", but `PersistedProvenance.storage_origin` says "where this copy is stored". Those are two different facts, and #191 needs both. | traced, `crates/agentpalace-core/src/provenance.rs:1557`, `:2181` |
| 8 | Two origin spellings. Drawer search annotates `origin` as `local` or the bare remote name (`alpha`), while the change feed and wake-up use `remote:<name>`. `docs/Federation.md` documents both. | traced, `crates/agentpalace-mcp/src/federation.rs:2585`, `:2806`; `docs/Federation.md` lines 46 and 927 |
| 9 | No palace has a stable identifier: neither config nor `/v1/info` carries one. A multi-hop chain cannot name the original palace except by the name each hop gives its remote. Decision 5 adds a palace ID in 0.3. | traced, `crates/agentpalace-federation/src/lib.rs:15` |
| 10 | `AgentAssurance` has one variant, `CallerAsserted`. Nothing can say "authenticated" today. | traced, `crates/agentpalace-core/src/provenance.rs:1154` |
| 11 | KG query results already carry `ProvenanceResponse`. Phase A brings drawers into line with them; it leaves the KG unchanged. | traced, `crates/agentpalace-graph/src/lib.rs:509` |
| 12 | Temporal fields from #147 (`filed_at`, `date`, `ingest_mode`, mined-versus-filed labelling) and drawer IDs from #89 have shipped. Phase A reuses them and adds no second copy of either at the top level. | traced, `crates/agentpalace-core/src/search.rs:186-205`; #147 and #89 closed |
| 13 | A failed provenance serialization is silently dropped (`.ok()`), so a corrupt row looks like a legacy row. | traced, `crates/agentpalace-search/src/lib.rs:452` |


## Decisions

Dion answered the open questions on this PR on 2026-11-30:

| # | Question | Decision |
|---|---|---|
| 1 | Owner status for local writes | `"local"` for rows written by 0.3 onward; older rows stay `"unknown"` |
| 2 | Store or derive provenance for local writes | Store `PersistedProvenance` on new local writes, no backfill; derive for older rows |
| 3 | Source fields on `agentpalace_add_drawer` | Add optional `source_author` and `source_refs` |
| 4 | Drawer search `origin` spelling | Change to `remote:<name>` in 0.3, with a Breaking Changes entry |
| 5 | Stable palace ID | **Add it now, in 0.3.** The draft recommended deferring it to #191; Dion chose otherwise ("Rather add it now in 0.3") |

The sections below already reflect these decisions.

## Palace ID

Each palace gets one stable identifier, so a provenance chain can name the palace where content
was first filed, not just the name each hop gives its remote (finding 9).

- **Value.** A UUIDv4 in lowercase hyphenated form. It is generated with the `uuid` crate, which
  is already in `Cargo.lock` (1.23.1) as a transitive dependency and becomes a direct workspace
  dependency with the `v4` feature.
- **Where it lives.** In the SQLite `config` key-value table, under the key `palace_id`.
- **When it is created.** On the first open of a palace by any binary (CLI, stdio MCP or the
  server), by `INSERT OR IGNORE` followed by a read-back. Existing palaces get an ID the first
  time 0.3 opens them, and concurrent first opens converge on one value. The ID is never
  rewritten after that.
- **Where it shows.**
  - `/v1/info` gains `palace_id`. It is optional on the wire, so older peers keep working, and
    the client records it from its cached handshake.
  - `agentpalace_status` gains `palace_id`.
  - CLI `status` prints it.
- **In stored provenance.**
  - New writes store `StorageOrigin::Local { origin_id: <palace_id> }`.
  - Rows written before 0.3 carry the sentinel `"local"`, which meant "this palace" when it was
    written. At read time it resolves to the answering palace's own ID.
- **It is a label, not proof.** A remote can report any `palace_id` it likes. The ID helps follow
  provenance across hops; it does not authenticate a palace and grants nothing (rule 8).
- **Known limitation: copies share an ID.** A copied palace directory keeps its ID, which is right
  for backup, restore and moving machines. Two palaces that start from one copy and then diverge
  share an ID, and the format cannot tell them apart. Operator docs will say so. A command to
  regenerate the ID would be new CLI surface, so it is not part of phase A; it can be a
  follow-up if wanted.

## Proposed format

There is one read-side type in `agentpalace-core`, serialized as `provenance` on every drawer
result. It is assembled at read time from the stored row (stored provenance when present,
otherwise the row's columns) plus the reader's point of view.

```jsonc
"provenance": {
  "format": 1,

  // Which palace holds the copy that answered, from the reader's point of view.
  // Computed at read time, never stored, never taken from a remote.
  "held_by": { "origin": "local", "palace_id": "6f1c…" },
  //   origin is "local" or "remote:<name>"; palace_id is null when an older remote reports none

  // Where the content was first filed.
  "content_origin": {
    "kind": "local",            // "local" | "federated" | "unknown"
    "palace_id": "6f1c…",       // the palace where it was first filed, or null if unknown
    "record_id": null,          // its ID there, when it differs from this copy's drawer_id
    "via": null                 // for federated content: the reader-relative hop it came through, "remote:<name>"
  },

  "filed": {
    "at": "2026-11-27T09:15:00Z",            // filing time; for mined rows, the mining time
    "mode": "mcp",                           // ingest_mode: mcp, diary, projects, convos, federation_write, ...
    "owner": { "status": "local", "id": null, "email_at_write": null },
    //   status: "authenticated" | "local" | "unknown"
    "credential": null,                      // e.g. { "name": "alice", "assurance": "credential_authenticated" }
    "agent": { "name": "claude", "assurance": "caller_asserted" }
  },

  "source": {
    "file": "/full/path/as/stored",          // full path; the top-level source_file stays a basename
    "author": null,
    "refs": [],
    "date": "2026-11-20",                    // authored or event date, if recorded
    "stale": false                           // mined file changed since mining
  },

  "history": [], "deleted_by": null, "invalidated_by": null,   // existing redacted events, unchanged

  // Present only when the record crossed a hop: the provenance object exactly as the holding
  // palace reported it, never rewritten. Bounded depth (proposed 4), then "truncated": true.
  "upstream": null
}
```

### Rules

1. **Always present, nulls explicit.** Every drawer result has `provenance`, legacy rows included.
   Every scalar field is serialized. `null` means *not recorded*, never *none exists*. An empty
   `refs` means no references were recorded, which is not evidence that the content has no
   source. This is item 5.
2. **Never upgrade.** The owner status comes only from stored provenance:
   - `authenticated` for hub writes with owner metadata;
   - `local` for rows written through this palace's own local interface (stdio MCP or CLI) by
     0.3 or later (decision 1). It means "no account identity", not "verified local user";
   - `unknown` otherwise, which covers every row without stored provenance.

   Rows without stored provenance also report `content_origin.kind: "unknown"`. Rows written
   before 0.3 could have arrived through an import or migration, so claiming they were first
   filed here would be a guess.

   A legacy `added_by` is reported verbatim as one `caller_asserted` agent, whatever its shape
   (finding 5):
   - a local label such as `"claude"`;
   - a hub row's joined `"alice:claude"`. This is not split, because a claimed name can contain
     `:` and a row does not say whether the token-name rule applied when it was written;
   - a hub row's bare token name `"alice"`. This is really a credential identity, but it cannot be
     told apart from a claimed name, so it is still reported as an asserted label and is never
     promoted to `credential`.

   `credential` is filled only from structured stored provenance written by 0.3 or later. Under-
   claiming authentication for old rows is the safe direction. This is item 4.
3. **Credential and agent are separate fields.** `credential` is the identity that the transport
   authenticated: on the HTTP server, the token name, with assurance
   `credential_authenticated`. It identifies the holder of a token, not a human or a model.
   `agent` is what the caller claimed. New HTTP writes store both, structured (see
   "Write-side changes"). Local stdio MCP and the CLI have no credential, so `credential` is
   `null` there.
4. **Reader-relative origins.** When the MCP client merges a remote result, it sets
   `held_by: { origin: "remote:<name>", palace_id: <from the remote's /v1/info, or null> }`
   itself, using the name from its own config. It translates the remote's `content_origin` as
   follows:
   - The remote says `local` (palace P): the client reports
     `{ kind: "federated", palace_id: P, record_id: <remote drawer_id>, via: "remote:<name>" }`.
   - The remote says `federated` (first filed at palace Q as record R): the client reports
     `{ kind: "federated", palace_id: Q, record_id: R, via: "remote:<name>" }`. The palace ID
     travels end to end. The remote's own name for its earlier hop stays visible only in
     `upstream`, because that name means something only on the remote.
   - The remote says `unknown`: the client reports `{ kind: "unknown", palace_id: null,
     record_id: null, via: "remote:<name>" }`.
   - The remote sends no `format: 1` object (an older server): the client reports
     `{ kind: "federated", palace_id: null, record_id: null, via: "remote:<name>" }`, and
     `upstream` holds whatever the server sent (an old `ProvenanceResponse`, or `null`).

   The remote's object goes into `upstream` byte-for-byte as received. A hop can therefore add
   context but cannot remove the remote's statement of its sources. This satisfies the acceptance
   criterion "a federated hop does not erase that distinction".

   > **Later change (2026-12-04, issue #213):** `upstream` is now `null` when the remote's
   > format-1 object was translated without loss: one hop, the remote holds it locally under the
   > palace ID the reader reports, its content origin is `local` on that palace or `unknown`, and
   > re-serializing the parsed object gives back what the remote sent. Every other case,
   > including a remote `federated` origin, multi-hop chains and older servers, keeps the
   > remote's object verbatim as above. Nothing the remote said is dropped, so the acceptance
   > criterion still holds. See [Provenance.md](../Provenance.md#following-provenance-across-hops).
5. **#191 synced copy.** A record synced from `remote:<name>` is stored with the same
   `content_origin` the client would compute live (rule 4), with `via` recorded as the remote's
   configured name at sync time, and with the remote's object kept as `upstream`. Read back, it
   reports `held_by: { origin: "local", … }`, with everything else the same as a live remote
   result. The only visible difference between "I asked the remote" and "I read my synced copy"
   is `held_by`, which is the difference that matters. How #191 stores this is its own design;
   phase A only fixes the read shape.
6. **A locally filed quotation of an external document** has `held_by.origin: "local"` and
   `content_origin.kind: "local"`. The document is named in `source.author` and `source.refs`,
   which `agentpalace_add_drawer` can now set (decision 3). Filing a quotation makes the filer
   the filer, not the author.
7. **Re-mining is not re-verification.** For mined rows, `filed.at` is the mining time and
   `filed.mode` names the miner. The authored date stays in `source.date`. Nothing in the format
   says a claim was checked. Evidence status is phase B, and the format reserves no field for it.
8. **Not authority.** Consumer docs will state that no `provenance` field grants permission. That
   includes `credential`, `owner.status`, `palace_id`, similarity and content hashes. The format
   describes where material came from. Whether to act on it is the host's decision.
9. **Errors are not legacy.** A stored provenance value that fails to parse is logged as an error,
   and the result reports `"invalid": true` rather than passing as legacy (finding 13).

### Where it is applied in phase A

| Surface | Change |
|---|---|
| MCP `agentpalace_search` (local only and combined) | Emit `provenance` on both paths. Top-level `origin` becomes `remote:<name>` for remote results (decision 4) |
| MCP `agentpalace_check_duplicate` matches | Emit `provenance` |
| MCP `agentpalace_add_drawer` | New optional `source_author` and `source_refs` arguments (decision 3; see below) |
| MCP `agentpalace_status` | Gains `palace_id` |
| HTTP `POST /v1/drawers/search` | Emit `provenance` format 1 from the server's own point of view (`held_by.origin: local`) |
| HTTP `POST /v1/drawers` | Accept `source_author` and `source_refs`; store the credential and claimed agent as separate fields |
| HTTP `GET /v1/info` | Gains `palace_id`; advertises capability `provenance_v1` |
| MCP client merge (`federation.rs`) | Apply rule 4; handle old servers as rule 4 describes |
| CLI `search` | Human output gains `Filed by: <agent> (asserted)` and, when known, `Credential:` and `Owner:` lines; rows without stored provenance print `Owner: unknown`. No JSON output change (the CLI has no `--json` search today) |
| CLI `status` | Prints the palace ID |
| KG results | No change (they already carry `ProvenanceResponse`) |
| Change feed, wake-up, diary read, traverse | Not in phase A. The #191 cursor work uses the same `remote:<name>` spelling |

The other top-level fields (`drawer_id`, `source_file`, `filed_at`, `date`, `ingest_mode`,
`stale`) stay as they are for compatibility. The overlap with `provenance` is deliberate for one
release.

### Write-side changes

- **Local writes store provenance (decision 2).** `agentpalace_add_drawer`,
  `agentpalace_diary_write` and CLI mining store `PersistedProvenance` on every new row:
  - creator owner `local`;
  - `agent` from `added_by` (caller asserted);
  - `credential: null`;
  - content origin `Local { origin_id: <palace_id> }`;
  - any source fields given.

  Diary updates keep the stored provenance, as they do today. Older rows are not backfilled.
- **Owner status `local` (decision 1).** `OwnerIdentity` and `OwnerSummaryStatus` gain a `Local`
  variant, serialized as `"local"`.
- **Source fields (decision 3).** `agentpalace_add_drawer` gains optional `source_author` (at
  most `MAX_SOURCE_AUTHOR_CHARS`, 256 bytes) and `source_refs` (at most `MAX_SOURCE_REFS`, 128
  entries, each at most `MAX_SOURCE_REF_CHARS`, 2048 bytes). Both use the existing validators in
  `provenance.rs`.

  Remote writes forward them in `AddDrawerRequest`. That DTO does not reject unknown fields, so
  an older server would silently drop them. The client therefore sends source fields only to a
  remote that advertises `provenance_v1`. If a remote or `both` write carries source fields and
  the target lacks the capability, the write fails with a clear error rather than storing the
  drawer without its attribution. That fits the existing rule that writes do not degrade.
- **Credential and agent kept apart.** `ProvenanceHistoryEntry` gains an optional
  `credential: AgentName`, and `AgentAssurance` gains `CredentialAuthenticated`. HTTP
  `POST /v1/drawers` stores:
  - `creator.credential = <token name>`;
  - `creator.agent = <claimed added_by>`, caller asserted. It is absent when no name is claimed
    or the claimed name equals the token name.

  The legacy `added_by` column keeps its current value, in either shape from finding 5, so
  nothing that reads it breaks.
- **Palace ID.** Created and stored as described under "Palace ID".
- **`StorageOrigin` docs are corrected.** The stored field means content origin ("first filed").
  "Held by" is never stored (finding 7).
- **Downgrade risk.** The new `Local` owner variant and the new fields are read with
  `serde(default)`, so 0.3 still loads every older row. But the wire types use
  `deny_unknown_fields`, so an older binary would reject a row written by 0.3. That is
  acceptable for 0.3, and the release notes will say so.
- **Breaking change.** Combined drawer search reports `origin: "remote:<name>"` instead of the
  bare remote name (decision 4). It is listed under Breaking Changes in `docs/Release-Scope.md`.

## Tests (phase A acceptance)

- **Legacy row with no stored provenance.**
  - Reports `owner.status: unknown`, `content_origin.kind: unknown`, the verbatim asserted agent,
    and every null present.
  - Identical on local MCP, HTTP, and through a remote.
- **New local write** (MCP add, diary write, mining): stored provenance with owner `local`, the
  asserted agent, `credential: null`, and content origin set to this palace's ID.
- **Hub writes.**
  - With a token and a claimed `added_by`: `credential` authenticated, `agent` asserted, never
    merged.
  - With no claimed name, or a claimed name equal to the token: `credential` set and
    `agent: null`.
- **Legacy hub rows in all three shapes**, `"alice:claude"`, `"alice:a:b"` (claimed name with a
  colon) and bare `"alice"`: each stays one asserted label, verbatim, with `credential: null`.
- **Palace ID.**
  - Created once, stable across reopen, and the same value when two opens race on a fresh palace.
  - An existing pre-0.3 palace gets one on first open.
  - A stored `"local"` sentinel resolves to the answering palace's ID.
  - `/v1/info` and `agentpalace_status` report it.
- **Multi-hop.** For A ← B ← C, with the content first filed at C:
  - A reports `content_origin.palace_id` = C's ID and `via: "remote:<B's name at A>"`.
  - B's object sits verbatim in `upstream`. (Since #213, 2026-12-04, B's own object has
    `upstream: null`, because B's hop from C was lossless.)
  - A remote that reports no palace ID yields `palace_id: null`, not a guess.
- **Copied external content.**
  - `source.refs` and `source.author` set through `agentpalace_add_drawer` survive local MCP →
    HTTP → MCP client merge unchanged inside `upstream`. (Since #213, 2026-12-04, they survive
    in the translated `source` and `upstream` is `null` for that lossless hop.)
  - The outer object reports `kind: federated`.
  - Over-length or too many refs are rejected with the existing validation errors.
- **Source fields to an old remote.** A remote or `both` write with source fields fails with a
  clear error when the remote lacks `provenance_v1`. The same write without source fields
  succeeds.
- **Old server** (no `provenance_v1`): results report `kind: federated` with `palace_id: null`,
  and the old response sits verbatim in `upstream`.
- **Origin spelling.** Combined search reports `origin: "remote:<name>"`.
- **Stale mined file:** `source.stale: true`, `filed.mode: projects`, and `filed.at` is the mining
  time.
- **Corrupt stored provenance:** `invalid: true`, not legacy.
- **Same record seen locally and through a remote:** same field meanings. Only `held_by` and
  `content_origin.via` differ, as the rules say.

Multiple derivation sources and corrected or retracted records are phase B (item 2, #156).

## Documentation in the implementation PR

- **New `docs/Provenance.md`:** consumer guide covering:
  - the format;
  - how to follow sources, `upstream` and palace IDs across hops;
  - what `null` and each owner status mean;
  - what stays a host responsibility (authority, prompt-injection handling).

  It carries the research attribution.
- **`docs/Federation.md`:**
  - the search DTO's `provenance`, capability `provenance_v1`, rule 4;
  - `palace_id` on `/v1/info`, source fields on `POST /v1/drawers`, and the `remote:<name>`
    spelling;
  - the corrected "Local results do not include it" paragraph.
- **`docs/Release-Scope.md`:**
  - response notes for `agentpalace_search`, `agentpalace_check_duplicate` and
    `agentpalace_status`;
  - the new `agentpalace_add_drawer` arguments, with the tools' own descriptions and input
    schemas;
  - a Breaking Changes entry for the `origin` spelling and the downgrade note.
- **`docs/CLI-Surface.md`:** the new `search` and `status` output lines.
- **`docs/Mined-Storage.md`:** `provenance_json` is now populated on local writes, and the
  `palace_id` config key exists.
- **`docs/Operator-Standard.md`:** what the palace ID is, and the copied-palace limitation.

## Implementation notes

These are the places where the implementation differs from the text above, and why.

- **No `invalid: true` flag (rule 9).** The drawer store already fails closed: a stored
  `provenance_json` that does not parse makes the read return an error ("invalid drawer
  provenance", `crates/agentpalace-storage/src/lance.rs`) rather than a legacy-looking row. A
  corrupt row therefore never passes as legacy, which is what rule 9 asked for, and the format
  has no `invalid` field.
- **Long `added_by` values.** `added_by` has never been length-bounded, while an agent name in
  provenance is limited to 128 bytes. On local and hub writes, a label that does not fit is left
  out of the structured `agent` instead of failing the write. Readers then report the row's
  verbatim `added_by` as the asserted label.
- **`check_duplicate` origin spelling.** Decision 4 changes drawer *search*. The `origin` on
  `agentpalace_check_duplicate` matches, and on remote add responses, keeps the bare remote name.
  Their `provenance.held_by.origin` uses `remote:<name>`.
