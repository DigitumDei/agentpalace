# Self-Continuity Across Models

AgentPalace can preserve a coherent agent self while the model or harness changes. It does this
without pretending that every engine behaves identically and without letting a single session
silently rewrite identity.

The persistent self is assembled from five distinct layers:

1. **Constitution** — `identity.txt`: durable identity, values, boundaries, and the working
   relationship. It is loaded on every wake-up.
2. **Lineage** — a stable, provider-neutral identifier for the continuing collaborator. A lineage
   is not a model name or a harness session.
3. **Self-observations** — evidence-backed working patterns. A new observation is provisional:
   it shapes the next identity packet as tentative guidance straight away and lapses after 14
   days unless it is promoted to durable or retired first. Plain candidates, filed only on
   request, are kept out of the packet until promoted.
4. **Migration records** — explicit accounts of what carried over and what changed when the model
   or harness changed.
5. **Experience** — drawers, diary entries, knowledge-graph facts, and change history. These remain
   the evidence base rather than being copied wholesale into the constitution.

This separation lets memory and personality span engines while keeping engine-specific behavior
honest and revisable.

## Wake-up behavior

`agentpalace_wake_up` now includes an `identity_packet` in addition to the existing identity,
status, change, project, and diary sections. Pass `agent_name` and, when known, the current `model`
and `harness`.

The packet contains:

- `packet_version`
- the constitution and its path
- the MCP-bound lineage, or the palace default when the server has no binding
- `lineage_selection`, including the selected ID, its source, and
  `override_allowed: false`; when a bound ID is missing, it also reports the requested ID and
  creation guidance
- `promoted_observations`: durable observations that apply to the current runtime
- `provisional_observations`: the tentative section described below
- `candidates`: `null` unless `include_candidates: true`
- recent migration records
- runtime metadata and compilation time

Inside the wake-up response, the packet's constitution uses `identity_ref: "$.identity"` to point
to the existing top-level identity instead of repeating the complete text. A standalone
`agentpalace_identity_packet` response includes the constitution text directly.

Durable and provisional observations are in separate sections so a reader can always tell them
apart. `provisional_observations` contains:

| Field | Meaning |
|---|---|
| `label` | Always `tentative`. |
| `guidance` | A reminder that these are experiments: apply them, notice whether they help, then retire or promote them. |
| `observations` | Active provisional observations that apply to this lineage and runtime, newest proposal first, at most 10 by default. Each carries `label: "tentative"`, `effective_status: "provisional"`, and its `expires_at`. |
| `active_count` | How many active provisional observations apply, shown or not. |
| `omitted_count` | How many active ones were left out by the limit. When it is not zero, `omitted_note` says to call `agentpalace_identity_packet` with a larger `provisional_limit` (up to 50) to list them. |
| `expired_without_review_count` | How many provisional observations reached `expires_at` without being promoted or retired. When it is not zero, `expired_note` says so and how to list them, so forgotten experiments are noticed. |
| `expired_observations` | Present only when `agentpalace_identity_packet` is called with `include_expired: true`: the expired ones, each labelled `expired` with `effective_status: "expired"`. They are listed for review and never shape the packet. |

Wake-up's response budget never trims the identity or the identity packet. If they alone exceed
the budget, wake-up still returns them whole and sets `budget.over_budget: true`. See
[Wake-up response budget](Operator-Standard.md#wake-up-response-budget).

Provisional observations are in the default packet whether or not `include_candidates` is set.
Plain candidates are excluded by default; set `include_candidates: true` only when reviewing or
developing the self-model. If no default lineage exists, wake-up still succeeds and returns
`configured: false` with guidance and any available lineages.

Active observations are compiled into the packet each time it is built. They are never copied
into `identity.txt`, which stays the constitution.

`lineage_id` is deliberately absent from both model-facing packet tools. If a client sends it
anyway, the call is rejected. The `agent_name`, `model`, and `harness` fields describe the current
runtime for attribution and engine-scoped filtering; none of them can select a lineage.

Engine-scoped observations are included only when every model or harness constraint recorded on
the observation matches the runtime supplied to wake-up. Omitting runtime metadata therefore
does not accidentally load engine-specific behavior as universal identity.

`agentpalace_identity_packet` compiles the same structure on demand without performing the rest of
wake-up.

## Binding a lineage to an MCP client

Set `AGENTPALACE_LINEAGE_ID` in the environment of the local `agentpalace serve --stdio` process to bind that
MCP connection to one lineage. This is a host-controlled capability boundary: the model cannot
override the binding in a tool call, even if it knows another valid lineage ID. A configured ID is
syntax-checked when the server starts. If the ID does not exist in the palace, identity packet and
wake-up calls use the palace default for that response and include a `lineage_selection.message`
explaining how to create the requested lineage with `agentpalace_lineage_set`.

Different MCP clients can share the same palace while binding their separately launched server
processes to different lineages. For example, Codex can use `codex-dion` while OpenCode uses
`opencode-dion`.

Codex `config.toml`:

```toml
[mcp_servers.agentpalace]
command = "/absolute/path/to/agentpalace"
args = ["serve", "--stdio"]

[mcp_servers.agentpalace.env]
AGENTPALACE_LINEAGE_ID = "codex-dion"
```

Equivalent Codex CLI registration:

```bash
codex mcp add agentpalace --env AGENTPALACE_LINEAGE_ID=codex-dion -- /absolute/path/to/agentpalace serve --stdio
```

OpenCode V2 configuration:

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "agentpalace": {
        "type": "local",
        "command": ["/absolute/path/to/agentpalace", "serve", "--stdio"],
        "environment": {
          "AGENTPALACE_LINEAGE_ID": "opencode-dion"
        }
      }
    }
  }
}
```

Changing the binding requires editing the MCP host configuration and restarting that server
connection. When `AGENTPALACE_LINEAGE_ID` is absent, packet tools use only the palace's stored
default lineage; there is still no per-call override. When a bound lineage is newly created with
`agentpalace_lineage_set`, retry wake-up or identity-packet compilation and the binding will take
effect without changing the host configuration.

## Establishing a lineage

Use `agentpalace_lineage_set` with a stable identifier that does not name the current provider or
model. The first lineage becomes the default automatically; `set_default: true` can move the
default later.

Lineage writes are revision-checked:

- use `expected_revision: 0` to create a lineage;
- use the current revision to update one;
- a stale revision returns `success: false` with the actual revision and makes no change.

This prevents concurrent sessions from silently overwriting each other's understanding of the
continuing self.

## Developing the self-model

Adjusting how the agent works should be quick, and so should undoing it. The workflow is:

1. **Propose.** Call `agentpalace_self_observation_propose` when a pattern may describe the
   persistent self, or when you want to try a change in behavior. The observation is
   provisional and active at once.
2. **Try it in the next session.** The next wake-up or identity packet compiled from this palace
   includes it in `provisional_observations`, labelled tentative. A context that is already
   running does not receive it, because a packet is compiled when it is requested; apply the
   behavioral consequence yourself in the current session if it helps.
3. **Retire or promote.** Use `agentpalace_self_observation_review` with the current revision.
   `retire` removes it from the next compiled packet. `promote` makes it durable: it moves to
   `promoted_observations` and loses its expiry. If neither happens, it expires after 14 days.

Prefer this to editing `identity.txt` for a behavior you are still learning about: an
observation is reversible, carries its evidence, and keeps its review history.

Each proposal requires:

- a concise, falsifiable statement;
- a behavioral consequence explaining what should change while it is active;
- confidence from 0 to 1;
- one or more concrete evidence references;
- an author and lineage;
- optional counterevidence;
- optional `provisional` (default `true`; see below).

The scope controls portability. The same lineage binding and scope filtering apply to
provisional, durable, and candidate observations alike:

| Scope | Meaning |
|---|---|
| `lineage` | Applies to the named lineage across models and harnesses. |
| `shared` | A deliberately shared working pattern available to every lineage in this local palace. The owning lineage remains recorded for provenance. |
| `engine` | Applies only when the packet's runtime matches the observation's recorded model and/or harness. At least one is required. |

New observations start as `provisional` unless the proposal sets `provisional: false`, which
files a plain `candidate`: it does not influence the default identity packet, appears only with
`include_candidates: true`, and waits for review exactly as candidates always have. The propose
response says which it is: a provisional observation comes back with `active_from:
"next_packet"`, its `expires_at`, and a message saying it is active from the next compiled
packet and does not reach contexts already running.

`agentpalace_self_observation_review` takes `decision: "promote"` or `decision: "retire"`, the
current `expected_revision`, a reviewer, and a reason. It accepts provisional observations
(active or expired) and candidates:

| From | `promote` | `retire` |
|---|---|---|
| `provisional` | `promoted`: durable, `expires_at` cleared | `retired`: out of the next packet |
| `candidate` | `promoted` | `retired` |

Promoted, superseded, and retired observations cannot be reviewed again. Every review appends to
the review history with the reviewer, reason, and revision; evidence, counterevidence,
confidence, and authorship are kept unchanged through every transition. A stale
`expected_revision` is refused with `success: false` and the actual revision, and changes
nothing. Of two concurrent reviews of one observation, one applies and the other is refused
with the revision the first produced.

When a better observation replaces an older one, propose it with `supersedes_observation_id`
naming a promoted or provisional observation of the same lineage. Proposing the replacement
supersedes nothing; while it is provisional, both appear in the packet, the replacement in the
tentative section with `supersedes_observation_id` naming the one it would replace. Promoting
the replacement atomically marks the old observation `superseded`, preserving the history
without loading both accounts as current. Retiring the replacement leaves the old one as it
was. If the old observation was a provisional one that has since been retired, promoting the
replacement still succeeds and leaves the retired observation exactly as it is; the replacement
keeps `supersedes_observation_id` as history. The review response's `supersession` member
(`observation_id` and `outcome`: `superseded` or `already_retired`) says which happened. A
replacement whose predecessor was already superseded by another promoted replacement cannot be
promoted; retire it instead. This is also how a durable observation is replaced or withdrawn:
propose its replacement, try it, and promote it.

The lifecycle is:

```text
provisional --promote--> promoted --(replacement promoted)--> superseded
    |   \
    |    `--retire--> retired
    `-- (14 days pass) --> expired: still stored as provisional, out of the packet,
                           and still promotable or retirable

candidate --promote--> promoted
    `------retire----> retired
```

A provisional observation that is itself named by a promoted replacement becomes `superseded`.

### Expiry

A provisional observation expires 14 days after it was proposed unless it was promoted or retired
first. The instant is stored on the observation as `expires_at` when it is proposed, so the rule
is visible in the data. Expiry is decided by comparing `expires_at` with the current time
whenever a packet is compiled: there is no background job, and nothing is deleted or rewritten
when an observation expires. An expired observation is left out of packets, is counted in
`expired_without_review_count`, is listed with `effective_status: "expired"` (and
`label: "expired"`) wherever it is listed, and can still be promoted or retired.

Why 14 days: it spans two weekly joint reviews, so an experiment gets two chances to be looked at
before it lapses. The bound means a forgotten experiment stops shaping behavior on its own rather
than silently becoming permanent; only a deliberate promotion makes an observation durable.

### Compatibility

- **Existing candidates stay candidates.** Migration `0016_provisional_self_observations` adds
  the `provisional` status and the `expires_at` column without changing any existing row's
  status. Nothing historical is activated, by the migration or by the new code.
- **`include_candidates` keeps its meaning.** It adds plain candidates in their own section.
  Provisional observations are in the default packet whether or not it is set.
- **Existing promoted observations keep their meaning.** They are durable and have no expiry.
- **Older clients get provisional observations.** A client that calls
  `agentpalace_self_observation_propose` without the new `provisional` argument now files an
  active provisional observation instead of a candidate. That is the intended change; pass
  `provisional: false` to keep the old behavior.
- Clients that read the packet see a new `provisional_observations` section; the existing
  sections are unchanged.

## Recording a model or harness change

Use `agentpalace_migration_record` after comparing behavior across a model or harness transition.
A migration records:

- the old and new model/harness identifiers;
- a concise summary;
- continuities that still belong to the lineage;
- changes attributable to the new runtime;
- concrete evidence.

Migration records are context, not automatic identity edits. If a migration reveals a durable
pattern, propose a self-observation, try it, and review it separately. If it reveals a constitutional
change, update `identity.txt` deliberately.

## Constitution discipline

Treat `identity.txt` as a constitution, not an autobiography or an append-only session log.
`agentpalace_identity_update` accepts at most 16 KiB of content per call, while the final file may be
up to 64 KiB. Use diaries for session experience and self-observations for developing patterns so
the constitution stays compact and legible on every wake-up.

## Locality and change history

The lineage, observation, review, and migration tools are local-only and are not federated. Their
mutations appear in `agentpalace_get_changes_since` as `lineage_set`,
`self_observation_proposed`, `self_observation_reviewed`, and
`lineage_migration_recorded` events.

The implementation uses only local SQLite state and the existing local identity file. It adds no
external inference, telemetry, or network dependency.
