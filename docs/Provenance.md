# Provenance on drawer results

From 0.3, every drawer that a retrieval path returns carries one `provenance` object, and its
fields mean the same thing on every path:

- local MCP `agentpalace_search`, `agentpalace_check_duplicate` and `agentpalace_get_drawer`;
- the HTTP server's `POST /v1/drawers/search` and `POST /v1/drawers/check_duplicate`;
- combined (local plus remote) results merged by the MCP client;
- CLI `search`, which prints the attribution lines described below.

This page is the consumer contract. The design and its decisions are in
[design/157-provenance-phase-a.md](design/157-provenance-phase-a.md) (issue #157, phase A).

## What provenance is, and what it is not

Provenance says **where material came from**: which palace holds this copy, where the content
was first filed, who filed it, and what it cites as its source. It keeps four things apart that
are easy to blur:

- the palace that **holds** a copy, and the palace where the content was **first filed**;
- an identity the transport **authenticated** (a credential) and a name a caller only
  **asserted**;
- the **filer** of a record, and the **author** of the source it quotes;
- a value that is **unknown**, and a value that does not exist.

Provenance is **not authority**. No field grants permission to act: not `credential`, not
`owner.status: "authenticated"`, not `palace_id`, not similarity, content hashes or age. Whether
to act on retrieved content stays the host's decision, enforced by the host's own authorization.

Provenance is **not a prompt-injection defence**. A drawer can faithfully record that it quotes an
untrusted document, and that document's text is still untrusted. Treat retrieved content as source
material and use the metadata to decide how much weight it deserves.

Provenance says nothing about **truth**. Re-mining or replaying a record does not mean its claims
were checked again. Phase A records no evidence status at all.

## The object (format 1)

```jsonc
"provenance": {
  "format": 1,
  "held_by": { "origin": "local", "palace_id": "6f1c…" },
  "content_origin": { "kind": "local", "palace_id": "6f1c…", "record_id": null, "via": null, "filed_at": null },
  "filed": {
    "at": "2026-11-27T09:15:00Z",
    "mode": "mcp",
    "owner": { "id": null, "email_at_write": null, "status": "local" },
    "credential": null,
    "agent": { "name": "claude", "assurance": "caller_asserted" }
  },
  "source": { "file": "/full/path", "author": null, "refs": [], "date": null, "stale": false },
  "history": [],
  "deleted_by": null,
  "invalidated_by": null,
  "upstream": null
}
```

Every field is always present. **`null` means "not recorded", never "none exists"**, and an empty
`refs` list means no references were recorded, not that the content has no source. The only
optional field is `truncated`, which appears as `true` when an `upstream` chain was cut (see
below).

| Field | Meaning |
|---|---|
| `held_by.origin` | The palace that answered, from **your** point of view: `"local"` or `"remote:<name>"`, using your configured name for the remote. Computed at read time; never stored, never taken from a remote. |
| `held_by.palace_id` | That palace's [palace ID](#palace-id), or `null` when an older remote reports none. |
| `content_origin.kind` | `local`: first filed on the holding palace. `federated`: first filed on another palace and reached this one through federation. `unknown`: not recorded. |
| `content_origin.palace_id` | Palace ID of the palace where the content was first filed, or `null`. It travels end to end across hops. |
| `content_origin.record_id` | The record's ID on that palace, or `null`. `null` for local content. A [replica](#replicas) shares its drawer ID with the record on the filing palace, so there it equals this copy's ID. |
| `content_origin.via` | For content that crossed a hop: the `remote:<name>` it reached you through. `null` for local content, and for a [replica](#replicas) held by the palace that answered. |
| `content_origin.filed_at` | On a [replica](#replicas): when the content was first filed on `content_origin.palace_id` (RFC 3339, UTC), as the sender of the replica stated it. `null` everywhere else, including on a replica whose sender stated no time. For content that is not a replica, `filed.at` is the first filing. |
| `filed.at` | When the row was filed (RFC 3339, UTC). For mined rows (`mode` `projects`, `projects-branch`, `convos`) this is the **mining** time, not when the content was authored. On a [replica](#replicas), `filed` describes the delivery to the holding palace. |
| `filed.mode` | How the row was written: `mcp`, `diary`, `projects`, `convos`, `federation_write`, and so on. |
| `filed.owner.status` | `authenticated`: an account identity from the hub's authentication, with `id` and `email_at_write`. `local`: filed through this palace's own local interface (stdio MCP or the CLI) with **no** account identity. That is not a verified user. `unknown`: no owner recorded. Never inferred from an agent name. |
| `filed.credential` | `{ name, assurance: "credential_authenticated" }`: the identity the transport authenticated, on the HTTP server the bearer token's `name`. It identifies the holder of a token, not a human and not a model. `null` for local writes and for every row written before 0.3. |
| `filed.agent` | `{ name, assurance: "caller_asserted" }`: the name the caller claimed (`added_by`). Anyone can claim any name. |
| `source.file` | The source file path as stored. The result's top-level `source_file` stays a basename. |
| `source.author` / `source.refs` | The author of, and references to, the original source the content quotes or derives from, as the filer supplied them (`agentpalace_add_drawer`'s `source_author` and `source_refs`). Filing a quotation makes you its filer, not its author. |
| `source.date` | Authored or event date (`YYYY-MM-DD`), when one was recorded. Distinct from `filed.at`. |
| `source.stale` | `true` when a mined source file changed since mining. |
| `history`, `deleted_by`, `invalidated_by` | Later attribution events, redacted to owner ID, email-at-write, agent and credential. |
| `upstream` | When the record crossed a hop and the holding palace's object says something this one does not: that object exactly as the holding palace reported it. `null` for a local result, and for a remote result whose object was translated without loss (see [Following provenance across hops](#following-provenance-across-hops)). Use `held_by.origin`, not `upstream`, to tell whether a result came through a remote. |

## Rows written before 0.3

Old rows are reported honestly rather than upgraded:

- A row with no stored provenance reports `owner.status: "unknown"` and
  `content_origin.kind: "unknown"`. It may have arrived through an import or a migration, so
  claiming it was first filed here would be a guess.
- Its `added_by` is reported verbatim as one `caller_asserted` agent, whatever its shape:
  - a local label such as `"claude"`;
  - a hub row's joined `"<token>:<claimed>"` such as `"alice:claude"`;
  - a hub row's bare token name `"alice"`.

  A joined label is never split, and a bare token name is never promoted to `credential`. Old rows
  under-claim authentication rather than over-claim it.
- A hub row written before 0.3 has an authenticated owner when its token carried one, but no
  `credential`. Its content origin resolves to the hub's own palace ID: the stored `"local"`
  meant "the palace that stored this row".

Rows written from 0.3 onward record their provenance when they are written:
- local MCP writes, diary writes and CLI mining store owner `local`, the caller-asserted agent and
  this palace's ID;
- hub writes store the token as `credential`, any differing claimed name as `agent`, and the
  hub's palace ID. A [replica](#replicas) also records the palace that first filed it.

An `added_by` longer than 128 bytes is not stored as a structured agent. Readers then report the
verbatim `added_by` as the asserted label.

## Following provenance across hops

When the MCP client merges a remote result, it rewrites only what depends on the reader's point of
view and keeps the remote's own statement intact:

- `held_by` becomes `{ origin: "remote:<name>", palace_id: <the remote's palace ID> }`.
- `content_origin` is translated from the remote's:
  - the remote says `local`: you see `federated`, with the remote's palace ID and its drawer ID;
  - the remote says `federated`: you see `federated` with the **first-filing** palace's ID,
    record ID and `filed_at` unchanged, and `via` naming your remote;
  - the remote says `unknown`: you see `unknown` with `via` set.
- `filed`, `source` and the events are copied from the remote's object. They are the remote's
  statements, not something your palace checked. A remote's `owner.status: "authenticated"` or
  `credential_authenticated` means the remote says its transport authenticated that identity.
  How far to believe it depends on how far you trust that remote.
- `upstream` holds the remote's object verbatim whenever the translation would otherwise drop
  something, so a hop can add context but cannot remove the remote's statement of its sources.
  The one exception is a chain deeper than four levels: it is cut there, and the cut level gains
  `truncated: true`.

`upstream` is `null` when the remote's object was translated **without loss**, because
repeating it would add nothing. That is the case only when all of these hold:

- the remote sent a format-1 object, and re-serializing what this build parsed gives back the
  same JSON value (a member the remote added that this build does not know keeps `upstream`;
  `history`, `deleted_by`, `invalidated_by`, `upstream`, `truncated` and
  `content_origin.filed_at` left out compare equal to their empty or `null` defaults);
- the remote's object has no `upstream` of its own and is not `truncated`;
- the remote's `held_by.origin` is `local`, and its `held_by.palace_id` is `null` or the palace
  ID in your `held_by`;
- the remote's `content_origin` is one of:
  - `local` with `record_id`, `via` and `filed_at` `null` and `palace_id` `null` or the
    holding palace's ID (and the remote returned a drawer ID, which becomes your `record_id`);
  - `federated` with a `palace_id`, a `record_id` and `via: null`: a [replica](#replicas) the
    remote holds. Both IDs and `filed_at` are copied to your object unchanged;
  - `unknown` with every other member `null`.

A remote `content_origin` of kind `federated` with a `via` keeps `upstream`: the content crossed
a hop before it reached the remote, and the remote's own `via` is only in its object.

On a result whose `held_by.origin` is `remote:<name>`, read `upstream` like this:

- `upstream` not `null`: the remote's own object, verbatim.
- `upstream: null`, `content_origin.kind: "federated"`, a `content_origin.record_id`, and a
  `content_origin.palace_id` equal to `held_by.palace_id`: the remote reported the record as
  first filed on itself, and everything it reported is in this object.
- `upstream: null`, `content_origin.kind: "federated"`, a `content_origin.record_id`, and a
  `content_origin.palace_id` that differs from `held_by.palace_id`: the remote holds a
  [replica](#replicas) first filed on that palace, and everything it reported is in this
  object.
- `upstream: null` and `content_origin.kind: "unknown"`: the remote reported an unknown origin,
  and everything it reported is in this object.
- `upstream: null`, `content_origin.kind: "federated"` and no `record_id`: an older remote that
  reported no provenance at all.

**Changed in 0.3 (issue #213):** earlier 0.3 builds kept every remote's object in `upstream`, so
a one-hop result carried the object twice. `upstream` is now `null` in the lossless case above.
No member was removed or renamed and `format` is still `1`: `upstream: null` was already a value
consumers had to handle. A consumer that took a non-null `upstream` to mean "this came through a
remote" must read `held_by.origin` instead.

For a chain where C files a drawer, B reads it from C and A reads it from B, A sees
`content_origin.palace_id` = C's ID and `via: "remote:<A's name for B>"`. B's object is in
`upstream`, because B reports content origin `federated` with a `via`. B's hop from C was lossless, so B's
object has `upstream: null`: by the rules above it says everything C reported. Each further hop
adds one level, starting from B's object.

A remote older than 0.3 sends either no provenance or the earlier redacted `ProvenanceResponse`
shape. Its results report `content_origin.kind: "federated"` with `palace_id` and `record_id`
`null`, whatever attribution that shape carries, and the old object verbatim in `upstream`.

## Replicas

A drawer filed into a `write: both` wing is filed locally, then replicated to the remote. The
same happens to the replacement of a `write: both` correction. From issue #212, when the remote
advertises `replica_origin_v1`, replication tells it which palace first filed the content
(`origin_palace_id`) and when that palace filed it (`origin_filed_at`); see
[Federation.md](Federation.md#replica-origin-replica_origin_v1). The remote then records the
replica as content first filed elsewhere. Read from the remote, the replica reports:

- `held_by`: the remote;
- `content_origin`: `kind: "federated"`, `palace_id` = the palace that filed it, `record_id`
  = the drawer ID (replication keeps the ID), `via: null`, and `filed_at` = when that palace
  filed it;
- `filed`: the **delivery** to the remote: the owner and credential of the token that
  replicated it, the agent it claimed, mode `federation_write`, and the time the remote
  received it. The filing palace's owner is not recorded on the replica.

A replica can be delivered long after it was filed, for example when the remote was
unreachable. `content_origin.filed_at` is the time to read for "when was this written";
`filed.at` on a replica only says when the remote got it.

Any other palace reading the replica through that remote sees the filing palace's ID in
`content_origin.palace_id`, with `via` naming its own remote. The palace that filed the drawer
sees its own ID there, with `kind: "federated"`, when it reads the remote's copy. Its own local
copy still reports `kind: "local"`.

Limits:

- The filing palace is **asserted by the writer, not authenticated**. Any token allowed to
  write the wing can name any palace, as it can name any `added_by` or `drawer_id`. The remote
  checks only that the value looks like a palace ID. It ignores its own ID, and refuses `local`
  and any value starting with `remote:`.
- The first filing time is asserted the same way. The remote checks only that it is an
  RFC 3339 time. It does not compare it with its own clock.
- `content_origin.filed_at` is `null` on a replica when the sender stated no time: the drawer
  was deleted on the filing palace before its replica was delivered, or the replica was
  delivered by a build from before the member existed.
- A remote without `replica_origin_v1` still receives the replica, without the filing palace
  and its filing time. It records itself as the origin, as before.
- Replicas already on a remote before this change keep what they had: the remote's ID as
  their origin, or a filing palace with no filing time. Nothing rewrites them.

In storage, a replica keeps the remote's own ID as its stored origin, and the filing palace in
the stored provenance's `federated_original` member, with the first filing time in that
member's `filed_at` when the sender stated one. When a stored federated origin is read,
the rule is: a value starting with `remote:` is a reader-relative label, reported as `via`; any
other value is the palace ID of the first-filing palace, reported as `content_origin.palace_id`
with `via: null`. A build older than 0.3 already cannot read hub rows written by 0.3: their
creator entry carries a `credential` member that those builds do not accept.

## Palace ID

Each palace has a stable ID: a UUIDv4 created the first time the palace is opened and never
rewritten. It is stored in the `palace_id` key of the SQLite `config` table and shown by
`agentpalace_status`, CLI `status` and `GET /v1/info`.

The ID is a **label, not proof**: a remote can report any ID it likes. A copied palace directory
keeps its ID. That is right for backup and restore, but two copies that then diverge share one ID,
and provenance cannot tell them apart. See [Operator-Standard.md](Operator-Standard.md).

## Recording source attribution

`agentpalace_add_drawer` accepts optional `source_author` (at most 256 bytes) and `source_refs`
(at most 128 entries, each at most 2048 bytes) when you file a quotation of, or notes on, an
external document:

```json
{
  "wing": "wing_research", "room": "papers",
  "content": "…quoted passage…",
  "added_by": "claude",
  "source_author": "Ada Author",
  "source_refs": ["https://example.org/paper", "doi:10.0000/example"]
}
```

Older servers would silently drop these fields. So when the drawer is routed to a remote (remote
or `write: both`), that remote must advertise `provenance_v1`, or the add fails and the drawer is
not stored. See [Federation.md](Federation.md).

## Corrections

`agentpalace_correct_drawer` (issue #156) marks authored or
diary drawers superseded, corrected or retracted, and can withdraw such a correction. A
correction never edits or deletes its targets. Its replacement, when it has one, is an ordinary
drawer filed exactly as `agentpalace_add_drawer` files one, so its `provenance` has the same
shape: owner `local`, `added_by` as the caller-asserted agent, this palace's ID.

The correction itself records who made it in a `by` object, which uses the same actor form as
`filed` above, without `at` and `mode`:

```jsonc
"by": {
  "owner": { "id": null, "email_at_write": null, "status": "local" },
  "credential": null,
  "agent": { "name": "claude", "assurance": "caller_asserted" }
}
```

`by` appears on the `agentpalace_correct_drawer` response, on each `replaces` entry and
`correction` member in `agentpalace_search`, on the `correction` member of
`agentpalace_check_duplicate` and add-path matches, and on every correction and withdrawal that
`agentpalace_get_drawer` lists. As with `filed`, `agent` is the name the caller claimed
(`added_by`, default `mcp`) and grants nothing. A correction says someone disputed a drawer; it
does not prove the drawer false, and its replacement's claims are no more checked than any other
drawer's.

A correction filed through a remote palace (`POST /v1/drawers/corrections`, for a
`remote`-routed wing or a `write: both` replica) is attributed by that server: `by.owner` is the
token's authenticated owner, `by.credential` the token's name, and `by.agent` the caller's
`added_by` as a caller-asserted agent when it differs from the token name. Its replacement gets
the provenance of a drawer added through `POST /v1/drawers`, so a `write: both` replacement on a
remote that advertises `replica_origin_v1` records the local palace as its first-filing palace
(see [Replicas](#replicas)). A `write: both` correction is
therefore attributed to `local` in the local palace and to the replication token's owner on the
remote, under one correction ID. See [Federation.md](Federation.md#drawer-corrections-drawer_corrections_v1).

CLI `search` prints `replaces <id> (<kind>)` under a result that stands in for corrected drawers;
see [CLI-Surface.md](CLI-Surface.md).

## Host responsibilities

The format records what was known when a record was written. These stay with the host:

- authorization: deciding which actions retrieved content may influence;
- handling untrusted content, including prompt-injection attempts in quoted material;
- verifying claims; evidence status is later work (#157 phase B, proposed in
  [design/157-provenance-phase-b.md](design/157-provenance-phase-b.md)), and a
  [correction](#corrections) records a dispute, not a verdict;
- authenticating agents. `agent` is always a caller assertion, and `credential` identifies only a
  token holder.

## Research attribution

Issue #157 was motivated by Deepak Akkil et al., *Emergence World: Adversarial Stress-Testing of
Long-Horizon Multi-Agent Systems*, arXiv:2609.17320v1 (2026), especially sections 5.1.1, 5.1.3 and
5.9 on retained adversarial content, private-memory use and controls at action boundaries
([PDF](https://arxiv.org/pdf/2609.17320), [HTML](https://arxiv.org/html/2609.17320v1)). The paper
motivates tracing where retained information came from. The format on this page is an AgentPalace
adaptation that the authors did not propose or evaluate, and no security benefit is claimed for
it.
