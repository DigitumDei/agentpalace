# Rust CLI Surface Freeze

This is the frozen command surface for `agentpalace` v1.

## Global Flag

- `--palace <PATH>`
  Overrides the palace path for the current invocation. During `init`, this also updates the global `config.json` palace path.

## Commands

### `auth login|logout`

OAuth is opt-in per configured remote. `auth login --remote <NAME>
--resource-metadata <URL> [--mode browser|device|auto]` performs
protected-resource and authorization-server discovery, then selects the
configured or explicitly requested login mode. `browser` uses one native-client
PKCE flow; `device` uses RFC 8628 device authorization when the issuer advertises it; `auto` chooses the
browser/callback path when usable and otherwise selects device authorization.
The mode is selected once per foreground login, so automatic selection does not
repeatedly launch a browser after the callback path is known to be unavailable.
The default configured mode is `auto`. The CLI stores grants through the
platform OS credential store, or only in memory when `allow_in_memory` is
explicitly enabled. Background and MCP requests never
open a browser; they return an actionable authentication-required result.

`auth logout --remote <NAME> [--issuer <ISSUER>]` discovers the issuer from the
configured remote's RFC 9728 challenge by default, then removes the stored grant
for that issuer and the remote's exact OAuth resource. `--issuer` remains an
explicit override for recovery when the remote cannot serve discovery. The
resource is the configured `url` as written, so `https://hub.example/api` and
`https://hub.example/api/` are different grants (the REST transport's
trailing-slash normalization is not used for credential lookup). Before
deleting, logout fetches the issuer's RFC 8414 metadata when available,
validates it against the remote, and revokes the grant at the advertised
revocation endpoint; revocation is best effort and the local delete happens
regardless. Output reports both outcomes: `OAuth session cleared.` or
`No stored OAuth session matched this remote and issuer; nothing was cleared.`,
followed by whether the grant was revoked, not revoked (no validated revocation
endpoint), or revocation failed.

Both subcommands exit `0` on success and `1` when the operation fails,
including when the credential store is unavailable, holds a corrupt record, or
reports a backend failure — a store failure is never reported as "no session".
Credentials and tokens are never command-line arguments or config values.

### `migrate`

Offline MemPalace upgrade, also invoked by both installers. Requires
`--mcp-path <final-executable-path>`. Optional `--from <old-home>` and
`--to <new-home>` default to `~/.mempalace` and `~/.agentpalace`; `--dry-run`
previews without writing. `--skip-cache` leaves the legacy model cache untouched
while migrating the home and supported MCP registrations. The applying command
checks for running servers only when the old home exists, using `ps` (`tasklist` on
Windows) or, on Linux without `ps`, `/proc`; if neither works it exits 1 before
changing anything and names the missing tool. A missing old home also
leaves any legacy cache untouched. Internal file symlinks are materialized;
directory, external, broken, and cyclic links are rejected when copied. Failures exit 1.
See [Migration](Migration.md) for conflicts, custom paths, and rollback.

### `init <dir>`

Purpose:
- Detect rooms from the project's safe source directories.
- Register the project centrally under the configured AgentPalace base directory.
- Initialize the default global config tree if needed.
- Run embedding startup validation and report the status.

Flags:
- `--yes`
  Permit replacing an existing repository-local config when `--repo-config` is
  also supplied.
- `--repo-config`
  Also write a portable repository-local `agentpalace.yaml`. Without this flag,
  `init` does not modify repository files.
- `--project-id <STRING>`
  Use an explicit durable identity when the repository has no usable Git
  origin. The same option is available on `mine` and `project register`.

Notes:
- Wing name is derived from the directory name, lowercased with spaces and hyphens normalized to underscores.
- Room detection derives from the same safe source set mining uses: Git-backed
  checkouts use the tracked index, and non-Git directories use the
  ignore-aware filesystem walk, so ignored, untracked, secret-shaped,
  tracked-symlink, and linked-worktree files never produce rooms. A Git-backed
  root whose index
  cannot be enumerated fails discovery rather than silently falling back to a
  filesystem walk. A `general` room is always included.
- The summary's file count reports the number of eligible project sources in
  that same safe set — the files `mine` would actually ingest — rather than a
  raw directory traversal, so ignored/untracked/secret-shaped files are not
  counted.
- The central registry is stored at `<base-dir>/projects.json` (normally
  `~/.agentpalace/projects.json`) and uses normalized Git origin identity when
  available, with checkout paths as discovery aliases.

### `mine <dir>`

Purpose:
- Ingest project files or conversation exports into the palace.

Flags:
- `--mode <projects|convos>`
- `--wing <STRING>`
- `--project-id <STRING>`
  Select a centralized declaration explicitly. This takes precedence over a
  repository-local compatibility file.
- `--agent <STRING>` default: `agentpalace`
- `--limit <N>` default: `0`, meaning no explicit limit
- `--dry-run`
- `--extract <exchange|general>` default: `exchange`
- `--reindex`
  Re-process files that were previously ingested and are unchanged on disk by bypassing the unchanged-content skip. In `projects` mode this converts existing content rows to locator rows — use it as the one-time migration step after upgrading a palace from pre-locator storage.
- `--branch`
  Force a branch-delta mine: only files changed vs the merge-base with the default branch (plus untracked files). Always writes to the local palace regardless of federation routing. Uses the `projects-branch` source-key namespace so branch rows never collide with a canonical mine; keys include stable project identity and the view name. Unsupported for `--mode convos`. Conflicts with `--full` and with `--view canonical`.
- `--view <NAME>`
  Explicit view/ref name for this mine, overriding automatic detection. `--view canonical`
  forces a full canonical mine and is equivalent to `--full`. Any other value mines a branch
  delta stored under that view name.
- `--full`
  Force a full canonical mine, ignoring automatic branch detection. Equivalent to
  `--view canonical`. Conflicts with `--view`.
- `--batch-size <N>` default: unset
  Largest batch to process at once; lower it to bound peak memory and CPU on low-spec machines. For a local mine it caps the number of chunks embedded per batch (default: a file's chunks are embedded together). For a remote-routed mine it caps the number of files per `POST /v1/ingest/batch` request (default: `64`); the ~4 MiB per-request byte cap still applies as an independent guardrail. `0` or omitted keeps the defaults.

Automatic view detection (`--mode projects` only):

- The checkout is classified before mining:
  - **Canonical** — HEAD is on the repository's default branch → full canonical mine.
  - **Branch** — HEAD is on any other branch, or detached (view name
    `detached-<12-hex>` derived from the repository toplevel path) → branch-delta mine
    under that view name.
  - **Non-Git**, or a repository with no resolvable default branch → full mine, preserving
    pre-view behaviour.
- `--full` / `--view canonical` force canonical; `--branch` / `--view <name>` force a branch
  delta. An explicit selector always wins over detection.
- An **automatically** detected branch mine requires an existing canonical snapshot for the
  project, and the lookup queries the **local** palace only. This guard does not apply when
  `--branch` or `--view` was passed explicitly. If no local snapshot exists the command
  exits non-zero with `automatic branch mining requires an existing canonical snapshot`,
  followed by recovery advice that depends on the wing's route:
  - **Local wing** — `mine the canonical checkout first or use --full to intentionally
    replace it`.
  - **Wing whose canonical mines route to a remote** (`mode: remote`, or `combined` with
    `write: remote`) — ``wing `<name>` routes canonical mines to a remote, so --full cannot
    create the local snapshot this check needs; pass --branch or --view <name> to mine the
    branch delta deliberately``. `--full` is not a fix there: it is a canonical mine, so it
    would push to the remote and never create the local snapshot the guard wants.
  - `combined` with `write: both` gets the local-wing message, because that route still
    performs the full local mine and so does leave a local snapshot behind.

  See [Federation guide](Federation.md#part-4--branch-aware-mining).
- The resolved view name is echoed in the mine summary as `View: <name>`; canonical mines
  print no `View` line.

Behavior:
- `projects` uses the project ingest path.
- `convos` uses the conversation ingest path.
- In `convos` mode, discovery walks the conversation directory honouring only
  the worktree ignore files (nested `.gitignore`/`.agentpalaceignore` and the
  built-in skip directories), then applies the `.txt`/`.md`/`.json`/`.jsonl`
  extension filter. It deliberately does **not** load the repository-level
  exclude sources (`$GIT_DIR/info/exclude`, `core.excludesFile`) and does not
  apply the project secret-path denylist, so conversation discovery never
  depends on git state or spawns git subprocesses. See
  [Mined-Storage.md#conversation-discovery](Mined-Storage.md#conversation-discovery).
- In `projects` mode, source discovery honours git: a Git-backed root mines the
  tracked index only (`git ls-files`), so ignored and untracked working-tree
  files (e.g. `.env`, `*.local.json`, build output) are never ingested. A
  `.gitignore` never suppresses a tracked file; `.agentpalaceignore` is the
  explicit additional exclusion and is deny-only — it outranks a nested
  `.gitignore` `!` negation in filesystem and branch walks. Symlinks are
  rejected outright before
  any eligibility check or file read, so a link that escapes the discovery
  root can never pull its target's content into the palace. Independently of
  git, a path-based **secret
  denylist** (issue #95) withholds secret-shaped paths — `.env`/`*.env`,
  `*.kubeconfig*`, SSH private keys (`id_rsa`, `id_ed25519`, `id_ecdsa`,
  `id_dsa` — exact name, so public keys and prefix collisions stay
  discoverable), keystores (`*.pfx`/`*.p12`/`*.jks`), `.npmrc`/`.netrc`,
  `*.tfstate`/`*.tfvars`, `secrets*.json`, `*.local.json` — before any content
  is read, in both Git-index and filesystem discovery. These are counted like
  any skipped candidate and shown in the mine summary as `Secrets withheld: N`
  with one `<path> — secret-shaped path (<reason>)` line per withheld file
  (never the file content). Non-Git directories fall back to a filesystem
  walk that honours `.gitignore` and `.agentpalaceignore` at every level with
  git-compatible semantics (nesting, `!` negation, anchoring, and globs) plus
  the `core.excludesFile` global excludes file. Branch-delta mines
  (`--branch` / `--view <name>`) union the tracked-index set with the
  untracked, non-ignored filesystem walk, so a changed tracked file is never
  lost to `.gitignore`; that walk excludes every tracked index path before
  reading it, so rejected tracked symlinks cannot re-enter from the filesystem.
  It honours
  `$GIT_DIR/info/exclude` too — both repository-level sources at git's
  precedence, anchored at the Git toplevel (a rooted `/secret.md` excludes
  only the toplevel `secret.md`, never `sub/secret.md`). Linked git worktrees
  are always excluded from mining. A
  Git-backed root whose Git detection or index cannot be read fails discovery
  with a `GitIndexUnavailable` error rather than falling back to a filesystem
  walk, so a git-read failure can never leak untracked or ignored content into a
  canonical mine. See
  [Mined-Storage.md#discovery-rules](Mined-Storage.md#discovery-rules).
- A canonical mine's `Files discovered` count is the same effective source
  population that `init` and `project register` report, so the three commands
  agree on what would be ingested. Branch-delta mines are the deliberate
  exception: their filesystem walk also picks up untracked, non-ignored files.
- Project resolution checks explicit CLI values, optional repository-local
  config, the central project registry, and then derived defaults. A project
  can therefore be mined without `agentpalace.yaml`.
- In low-CPU mode, ingest batching is clamped by the resolved low-CPU runtime config. An explicit `--batch-size` overrides that clamp (it takes precedence over the low-CPU default).
- `--reindex` bypasses the unchanged-content skip in both `projects` and `convos` modes.
- When the wing's federation route targets a remote palace (mode `remote`, or mode `combined` with `write: remote`) and `--branch` is not set, the CLI prepares chunks locally and pushes them to `POST /v1/ingest/batch` on the remote server. The remote must advertise the `"ingest"` capability in `GET /v1/info`; older servers that lack this endpoint return a 404, which surfaces as a `RemoteRejected` error with a prompt to upgrade.
- Canonical `combined` / `write: both` mines stage each exact prepared file and local recovery snapshot before replacing the local source. They print `Remote replication: durably queued` and a batch ID without waiting on the network. Run `agentpalace serve` (HTTP or `--stdio`) against the same palace to deliver and recover unfinished records. Check `agentpalace_status` → `replication.ingestion` for progress. Branch views remain local; see [Federation guide](Federation.md#durable-canonical-mining-write-both).
- Remote-only mining preflights each locator-backed batch when the server advertises `ingest_preflight`, sending paths and hashes before chunk text. Missing or mismatched remote checkouts produce one actionable error and a nonzero exit. Earlier completed batches remain applied. Durable `write: both` records validate on the receiver; checkout rejection appears in status/wake-up as a terminal failure. See [checkout preflight](Federation.md#checkout-preflight-issue-91-phase-1).
- Branch-delta mining is always local. Any resolved branch view — whether from `--branch`, `--view <name>`, or automatic detection — overrides a remote route for the wing. Only canonical mines are eligible for federated batch ingest.

### `project <register|show|list|remove|export>`

Purpose:
- Inspect and manage centralized project declarations.

Commands:
- `project register <dir> [--wing <STRING>]` registers or updates a project
  using existing repository rules when present, otherwise detected room rules.
- `project register --project-id <STRING>` supplies an explicit identity for a
  repository without an origin.
- `project show <dir>` displays the declaration resolved for a checkout.
- `project list` lists registered project identities and wings.
- `project remove <project-id>` removes one registry entry.
- `project export <project-id> [--dir <PATH>] --repo-config` writes the
  centralized declaration as a portable repository-local override.

`project register --repo-config` additionally emits a portable repository-local
`agentpalace.yaml`.

`project register` derives rooms from the same safe source set `init` and a
canonical mine use (tracked index for Git-backed roots, the ignore-aware
filesystem walk otherwise), and its output reports the same eligible source
count as `init`'s summary — the files a canonical mine would actually ingest —
so ignored, untracked, secret-shaped, tracked-symlink, and linked-worktree
files are neither counted nor turned into rooms.

### `search <query>`

Purpose:
- Semantic retrieval with optional wing and room filters.

Flags:
- `--wing <STRING>`
- `--room <STRING>`
- `--results <N>` default: `5`
- `--view <NAME>`
  Scope the search to a repository view. Omitted (or `canonical`) searches canonical
  snapshots and excludes branch views. A branch name composes that branch's changed paths
  over the canonical snapshot. `full` searches every stored repository view independently.
- `--prefer <relevant|balanced|recent>`
  How much drawer age weighs in ranking. Omitted, the `search.freshness.default` config
  value applies (default `relevant`: pure semantic order). `balanced` and `recent` give newer
  drawers a bounded lift (at most 0.05 and 0.20) over near-equal matches, measured within each
  drawer's wing, room and source label (wing and room when it has no label); mined,
  locator-backed and diary drawers never receive it. The printed `Match:` score
  is unchanged. See [Config Schema](Config-Schema.md#search).

Behavior:
- Each result prints its drawer ID as `ID:     <drawer_id>` on the line after `Source:`, the
  same value MCP `agentpalace_search` returns as `drawer_id`, so a found drawer can be passed
  to MCP `agentpalace_delete_drawer`. The CLI has no command that deletes a drawer by ID.
  The line is omitted for a result that has no drawer ID.
- Each result prints when it was written: `Filed:  YYYY-MM-DD HH:MM UTC`, or `Mined:` for
  rows from `projects`/`convos` mining (whose time is the mining time, not when the content
  was authored), plus `Dated:  YYYY-MM-DD` when the drawer records an authored date. Age is
  context, not proof that a drawer is current or obsolete; `stale` (source changed since
  mining) is a separate signal.
- Each result prints its attribution from provenance (issue #157, see
  [Provenance.md](Provenance.md)), each line saying how far it can be trusted:
  - `Filed by: <agent> (asserted)`: the caller-asserted `added_by`. Omitted when none was
    recorded.
  - `Credential: <name> (authenticated)`: only for rows filed through a hub token from 0.3 on.
  - `Owner:  local`, `Owner:  unknown`, or `Owner:  <owner_id> (authenticated)`. Rows written
    before 0.3 print `unknown`.

  None of these lines is authorization.
- Drawer corrections (issue #156, filed with MCP `agentpalace_correct_drawer`) apply as they do
  in MCP `agentpalace_search`: a corrected drawer is replaced by its current account, which is
  printed once and says what it stands for with one line per matched drawer after its `ID:`
  line, `      replaces <drawer_id> (<kind>)`, where kind is `superseded` or `corrected`. A
  match whose body changed after it was corrected is printed as itself with
  `      Correction: <kind> by <correction_id> (target changed since; shown as itself)`, and
  one whose replacement drawer was deleted is printed as itself with
  `      Replacement missing: <correction_id>`. Retracted matches are not printed as results;
  they are listed after them under
  `  Retracted matches (withdrawn by a correction; bodies not shown):` as
  `  retracted <drawer_id> (<wing> / <room>): <reason>`. Swaps and drops can print fewer
  results than `--results`. The CLI has no command that files or withdraws a correction.
- In low-CPU mode, the requested result count is clamped to the effective low-CPU search limit.
- Search fails with a non-zero result if no palace exists at the resolved palace path.
- With a branch view selected, each canonical row whose `(wing, source_file)` is also present
  in the branch view is replaced by the branch row, and branch tombstones (`path_state:
  "deleted"`) hide the canonical row entirely. Overlay composition runs over the candidate
  window and widens the vector query (up to 10× the requested limit) so a low-scoring branch
  replacement shadows its canonical path without dropping unrelated results.

### `prune`

Purpose:
- Delete mined project/source data from the **local** palace by scope. Previews by default;
  deletes only with `--yes`. Never touches a remote palace, and never targets diary,
  narrative, or authored drawers — only the two project ingest kinds.

Flags:
- `--project-id <STRING>` (alias `--project`)
  The project as identified at mine time (explicit `--project-id` or the derived repo id).
- `--wing <STRING>`
  Wing to scope to. Taken from the project registry when `--project-id` is registered;
  required otherwise, and required when scoping by `--wing` + `--kind`.
- `--kind <projects|projects-branch>`
  Restrict to one ingest kind. Default: both project kinds.
- `--view <NAME>`
  Restrict to a single branch view; implies the `projects-branch` kind and excludes the
  canonical snapshot. Requires `--project-id`.
- `--source-prefix <PREFIX>`
  Restrict to source paths under this normalized prefix, matched against paths relative to
  the mined project root, e.g. `crates/legacy/`. Without `--view` this narrows the canonical
  snapshot only. Requires `--project-id`.
- `--dry-run`
  Preview only; never delete. This is already the behavior when `--yes` is absent.
- `--yes`
  Actually delete the matched sources.

Scope rules (prune refuses to run without a narrow scope):
- Pass `--project-id`, **or** both `--wing` and `--kind`. A bare `--wing` (or a bare `--kind`)
  is rejected, so the scope can never widen to every project or every kind.
- `--view` and `--source-prefix` both require `--project-id`, because the branch and path
  segments follow the project root key inside the source key.
- `--source-prefix` without `--view` skips branch views rather than over-matching (the branch
  segment precedes the path); the skip is reported as a `Note` line in the output.

Behavior:
- Prints the resolved scope (wing, kinds, project, view, path prefix, notes), the matched
  source count and drawer count, and up to 20 matched source keys followed by
  `… and N more`.
- Without `--yes`, ends with `Preview only — re-run with --yes to delete.` and exits `0`.
- With `--yes`, deletes each resolved source-key prefix across both stores and reports
  `Removed: N sources, M drawers`.
- Exit codes: `0` on success (including "nothing matched"); `2` for a scope that is too broad,
  invalid, or selects nothing; `1` when no palace exists at the resolved path.

Known limitations:
- A `write: remote` mine uploads eligible files without sweeping stale remote rows.
  A complete unlimited `write: both` canonical mine replicates removals found in its local
  manifest, but cannot sweep remote-only historical files. `prune` remains local-only.
- Project data mined **before** the stable project-id migration is keyed by a checkout-path
  hash rather than `hash("project:<id>")`, so `--project-id` does not match those legacy
  rows. Re-mining migrates the **canonical** ones. Legacy `projects-branch` rows are never
  migrated or cleaned — ingest's legacy handling is canonical-only and the branch cleanup
  pass scans the stable prefix — so they persist and still appear in `view: "full"`
  searches. Sweep those with an explicit `--wing` + `--kind projects-branch` scope after
  confirming the preview. See
  [Mined Storage → Source keys](Mined-Storage.md#source-keys).

### `status`

Purpose:
- Show wing and room drawer counts from the current palace.
- Counts stream only wing and room metadata; drawer bodies, embeddings, and mined source files are not loaded.

Behavior:
- Prints the palace's stable ID as `Palace ID: <uuid>` under the header. The ID is created the
  first time any binary opens the palace and is never rewritten (see
  [Provenance.md](Provenance.md#palace-id)).
- Returns a non-zero result with guidance if no palace exists.

### `wake-up`

Purpose:
- Render L0 + L1 wake-up context for the whole palace or a single wing.

Flags:
- `--wing <STRING>`

Behavior:
- Default L1 assembly uses the search crate default and is then clamped by low-CPU limits when enabled.
- L1 selection streams ranking metadata and retains only the configured number of candidates before loading bodies and resolving source locators. The existing weight, room, date, filing time, source basename, chunk, and ID ordering applies to both plain-text and AAAK stories. Ranking metadata still requires a scan; memory use no longer grows with the total size of drawer bodies or embeddings.
- If no palace exists, the command returns a non-zero result with the expected bootstrap guidance.

### `setup`

Purpose:
- Detect which supported AI coding tools are installed and register the agentpalace MCP server (`agentpalace serve --stdio`) with each, idempotently.
- Warm and verify the embedding model so the very next `agentpalace serve --stdio` start succeeds even with no `AGENTPALACE_EMBED_ALLOW_DOWNLOADS` set.

Flags:
- `--dry-run`
  Preview what would change — print the command that would run / file that would be written for each detected tool — without running anything or writing any file. The embedding model warm-up is skipped.
- `--mcp-path <PATH>` default: the currently running executable
  Absolute path to the `agentpalace` executable that tools are pointed at. A warning is printed if the binary is not present there yet (tools are still configured to launch it once installed).
- `--tools <LIST>` default: all
  Comma-separated subset of tool keys to limit setup to: `claude,codex,gemini,opencode,copilot,antigravity,jules`.
- `--no-model-warmup`
  Skip the embedding-model warm-up and offline startup check entirely. For air-gapped operators who stage the model cache themselves.
- `--mcp-profile <memory|coordination|full>` default: `full`
  MCP tool profile to register (see `serve --mcp-profile`). With `memory` or `coordination`, every registration that setup writes or runs, and its `--dry-run` text, launches `agentpalace serve --stdio --mcp-profile <name>`. With `full` or no flag, registrations and dry-run text are the same as in earlier releases (`agentpalace serve --stdio`). Any other value is a usage error (exit code 2).

Behavior:
- Under WSL, PATH-based detection for `claude`, `codex`, `gemini`, `opencode`,
  `copilot`, `antigravity`, and `jules` ignores candidates under Windows drive
  mounts (`/mnt/<drive>` or the configured automount root), including symlinked
  PATH entries. Tools with other detection methods may still be detected by those
  methods.
- Per-tool mechanism (verified against each tool's official docs):
  - **claude / codex / gemini** — registered via the tool's own CLI (`claude mcp add --scope user`, `codex mcp add`, `gemini mcp add -s user`), at user/global scope. Requires the tool's binary on `PATH`. Idempotent: an existing `agentpalace` server is detected and left as-is. The binary is invoked by its resolved path (including the npm `.cmd` shim on Windows), so arguments — including the MCP path — are passed as real argv entries rather than re-parsed by `cmd.exe`.
  - **opencode** — merges a `mcp.agentpalace` entry (`type: "local"`, `command` an array of the executable followed by its arguments) into `~/.config/opencode/opencode.json` (XDG path, the same on Windows).
  - **copilot** — merges a `mcpServers.agentpalace` entry into `~/.copilot/mcp-config.json`.
  - **antigravity** — merges a `mcpServers.agentpalace` entry into both `~/.gemini/config/mcp_config.json` and `~/.gemini/antigravity-cli/mcp_config.json` (the config location differs across Antigravity versions; writing both is harmless). Detection keys off the antigravity-owned `~/.gemini/antigravity-cli/` directory (not the bare `~/.gemini/config/`, which is shared with the Gemini CLI).
  - **jules** — reported as unsupported and skipped: it is a cloud agent that only allows a curated set of remote MCP integrations configured in its web UI, so it cannot run a local stdio server.
- JSON merges preserve all other keys and are idempotent (re-running reports "already configured"). If an existing config file is not valid JSON, setup refuses to clobber it and reports a failure for that tool.
- Re-running setup with a different `--mcp-profile` does not change an existing `agentpalace` registration. Claude, Codex, and Gemini report it as already registered and run no command. The JSON merges keep the existing `args` (for opencode, the existing arguments after the executable), so the old profile stays. To change the profile, remove the registration (for example `claude mcp remove agentpalace`, or delete the `agentpalace` entry from the JSON file) and run setup again. A legacy `agentpalace-mcp` launcher that setup migrates gets the arguments of the profile given.
- Tools that are not installed are skipped with a note. Tool registration is best-effort across tools; per-tool status is shown in the summary.
- Embedding-model warm-up (unless `--dry-run` or `--no-model-warmup`):
  1. Initialises a download-enabled provider so missing model assets are fetched on a fresh machine (a no-op on a warm cache). The profile and cache are resolved the same way `agentpalace serve --stdio` resolves them at startup.
  2. Re-initialises with downloads disabled — exactly how `agentpalace serve --stdio` starts by default — proving the cache is complete before the MCP server is ever launched.
  3. Prints a summary (model, cache path, warm and offline-check status). If the offline check fails, the command prints the remediation explicitly and exits non-zero. The installers (`install.sh`/`install.ps1`) treat that as a warning — the install itself has already succeeded — and print their own remediation, so a no-network fresh install still completes.
- Exit codes:
  - `0` — tools registered/checked; when a warm-up ran, the model is usable offline.
  - `1` — the embedding model is not usable offline (warm-up ran and the offline startup check failed), with the remediation printed.

### `maintain`

Purpose:
- Run a single maintenance pass (compact, prune, optimize) against the current
  palace using the configured settings.  This is a one-shot CLI invocation
  intended for initial backfill on large existing palaces and for
  out-of-band troubleshooting; the HTTP hub (`serve`) runs maintenance
  automatically in the background.

Flags:
- (none beyond the global `--palace` flag)

Behavior:
- When maintenance is **disabled** in configuration, the command prints a
  message to that effect and exits 0.
- When maintenance is **enabled**, the command runs all three tiers:
  1. **Vector Index Optimization** — rebuilds LanceDB vector indices for
     faster ANN search.
   2. **Fragment Compaction** — merges small LanceDB fragments to reduce
      storage and improve scan performance.  Triggered when the number of
      small fragments exceeds `small_fragment_threshold` (default: 10).
  3. **Version Retention** — purges version rows older than
     `version_retention_hours` (default: 24).
- The one-shot CLI bypasses the process-local idle gate (`idle_secs` is
  treated as 0) so the pass runs immediately, but respects all other
  configured thresholds and the `enabled` flag.
- Cross-process lease coordination applies: the command acquires a SQLite
  advisory lease with a 5-minute TTL.  If another process (e.g. the hub
  or another CLI invocation) already holds the lease, the command exits
  with a "concurrent run" status rather than duplicating work.
- Prints a formatted summary including run ID, start/end timestamps,
  wall-clock and CPU duration, per-tier outcomes, and overall status.
- Exit codes:
  - `0` — all tiers completed successfully, or at least one tier was
    skipped (non-critical).  Also `0` when maintenance is disabled.
  - `1` — at least one tier failed or was aborted.

### `serve`

Purpose:
- Serve MCP at `/mcp` and the federation REST API over HTTP, or MCP over stdio. See the [Federation guide](Federation.md) for the full
  setup.

Flags:
- `--stdio`: serve newline-delimited MCP on stdin/stdout, without opening an HTTP port
  or reading a token file. Conflicts with `--bind` and `--token-file`. Requests may run concurrently; complete response lines are serialized and
  can arrive out of order, so match responses by JSON-RPC `id`. EOF drains admitted
  requests before closing stdout. Lease maintenance can overtake a slow memory call;
  see [Low-CPU operation](Operator-Low-CPU.md) for admission and worker limits.
- `--bind <ADDR>`
  Socket address to listen on, e.g. `127.0.0.1:8765`. Default: `server.bind` from
  `config.json`, falling back to `127.0.0.1:8765`.
- `--token-file <PATH>`
  Path to the bearer-token JSON file. Default: `server.token_file` from
  `config.json`, falling back to `~/.agentpalace/server_tokens.json`.
- `--mcp-profile <memory|coordination|full>` default: `full`
  Which MCP tools this server offers, over stdio and over HTTP `/mcp`. `memory`
  offers drawers, search, diary, wake-up, the knowledge graph, the palace graph,
  the change feed, identity, lineage, self-observations, migration records and the
  AAAK spec. `coordination` offers tasks, messages, artifacts, results,
  coordination events and wings, skills, delegation telemetry, and the A2A and MCP
  Tasks tools. Both offer `agentpalace_status`, `agentpalace_remote_auth_start` and
  `agentpalace_remote_auth_status`. `full` offers every tool and is the surface of a
  server started without the flag. The per-tool list is in
  [Release Scope](Release-Scope.md#mcp-capability-profiles). `tools/list` returns
  only the profile's tools, in the usual order. A `tools/call` for a tool outside the
  profile gets the same JSON-RPC error as a name that is not a tool (`-32601`,
  `Unknown tool: <name>`) and does no work. The profile does not change the
  federation REST routes or what the server loads at startup: every profile opens
  the same storage and embedding model. Any other value is a usage error (exit
  code 2). There is no config field or environment variable for the profile.

Behavior:
- The token file is a JSON array of objects, each with `token`, `name`, and
  `enabled` keys; it is hot-reloaded on each request, and tokens are hashed in
  memory.
- `GET /v1/health` is unauthenticated; all other `/v1` routes require
  `Authorization: Bearer <token>`.
- The server speaks plain HTTP and prints a warning to that effect — front it with
  TLS termination on untrusted networks.
- Honors `AGENTPALACE_STUB_EMBEDDINGS` (deterministic stub provider) for offline dev
  testing.
- Runs until interrupted; shuts down gracefully on Ctrl-C.

### `chat serve|wait`

Purpose:
- A local chat between one person and the agents on this machine. `chat serve` hosts a web
  page; agents listen with `chat wait` and reply with the `agentpalace_message_send` MCP
  tool. There is no chat-specific send command. The
  [`agentpalace-chat` skill](../skills/agentpalace-chat/SKILL.md) tells a harness how to use
  them.

Model:
- A chat room is a coordination task in the chosen wing whose title starts with `[chat] `.
  A chat line is a coordination message on that task with kind `chat` and payload
  `{"text": …}`, addressed to the shared recipient `agentpalace:chat`. Rooms and lines are
  therefore visible to the ordinary coordination tools (`agentpalace_task_list`,
  `agentpalace_inbox_read` with `recipient: "agentpalace:chat"`, `agentpalace_coordination_events`).
- Starting a room also writes a first message of kind `chat_started` (payload
  `{"text": "<name> started \"<topic>\""}`), so listeners hear of a room before anyone speaks.
- A room is open while its task is `pending`. Ending it transitions the task to `cancelled`
  and then writes one last message of kind `chat_ended` (payload
  `{"text": "<name> ended the chat"}`); the page then accepts no further lines for it. Ending
  a room again is safe and never writes a second notice.
- An agent's reply is an `agentpalace_message_send` call with `task_id` set to the room,
  `recipient: "agentpalace:chat"`, `kind: "chat"`, `payload: {"text": …}` and a fresh
  `idempotency_key`. That tool does not check that the task is an open chat room.
- Both subcommands read and write the local palace's `storage.sqlite3` directly. They
  never contact a configured remote, whatever the wing's coordination route is, and need no
  embedding model. They return the missing-palace error when the palace does not exist.

`chat serve` flags:
- `--bind <ADDR>`: address to listen on. Default `127.0.0.1:8766`. Must be a loopback
  address; any other address exits `1` without binding.
- `--name <NAME>`: your name in the chat. Default: the `USERNAME` or `USER` environment
  variable, else `human`.

`chat serve` behavior:
- Serves a single self-contained page at `/` (no external assets) and a JSON API under
  `/api` for that page. The API is not a stable interface.
- There is no authentication. Requests whose `Host` is not `localhost` or a loopback IP, or
  whose `Origin` does not match the `Host`, get `403`.
- The default view lists every open chat across all wings, newest activity first, with its
  wing, last speaker, last message time, and active listeners. Closed chats are hidden
  behind the "Show closed" toggle, and the wing box is an optional filter (separate from the
  wing field used to start a new chat).
- The wing picker lists wings that hold drawers (read once at startup) and wings that hold
  coordination records; any other wing name can be typed.
- Typing `@` in the message box suggests names to call on: everyone who has written a chat
  line in the room's wing or is currently listening to it, the `<harness>` part of each
  `<harness>-<project>` name, `all` and `everyone`.
- Runs until interrupted; shuts down gracefully on Ctrl-C.

`chat wait` flags:
- `--agent <NAME>` (required): the waiting agent's name. Its own lines never wake it. By
  convention `<harness>-<project>` (for example `claude-suns_apart`), so that several
  sessions of one harness can be told apart.
- `--wing <WING>`: listen to one wing. Default: every wing. A wait on a misspelt wing
  would block without ever hearing a chat, so the name is checked first. Existing wings
  whose names differ from it only in punctuation or case (`wing_sunsapart`,
  `wing_suns_apart`) are all listened to as one wing, with a note on stderr. A name that
  matches no wing holding drawers or coordination records exits `1` before waiting. If the
  drawer store cannot be read, the wait goes ahead on the name as given.
- `--after <CURSOR>`: resume after the `cursor` of the previous output; everything after it
  is delivered, including lines and the end notice of a room that has since ended. Default
  (also `--after 0`): the start of every room that is open when the wait begins; rooms that
  end while it waits are still reported.
- `--cursor-file <PATH>`: read the cursor from this file instead of `--after`, and save the
  printed cursor back to it before printing, so the command line is the same on every call
  (some harnesses remember a command approval only for an exact command line). A missing
  file behaves like no `--after`; its folder is created when the cursor is first saved.
  The file is written to a temporary file and renamed into place, only once there is a
  result, so a wait that is killed leaves the previous cursor; if it cannot be saved the
  wait exits `1` without printing. A file that does not hold a number exits `1`. Cannot be
  combined with `--after`.
- `--timeout <SECONDS>`: stop waiting after this long. Default: wait indefinitely.
- `--wake-all`: wake on every line from someone else.

`chat wait` behavior:
- Checks the local inbox index every two seconds and prints one line of JSON when a line
  needs the agent: one from the person who started the room (including the `chat_started`
  notice), or one from anyone else that contains `@<agent>`, `@all`, or `@everyone`
  (case-insensitive), or the `chat_ended` notice of a room. For an agent named
  `<harness>-<project>`, `@<harness>` also counts, so `@claude` reaches every Claude
  session and `@claude-suns_apart` only that one. Lines that do not wake the agent are held back and delivered with the next one
  that does.
- Writes a best-effort local presence heartbeat file under `<palace>/chat-listeners/` on
  start, every 10 seconds while waiting, and right before returning a delivery. `chat serve`
  treats listeners seen within 90 seconds as active (covering the brief gap between wake,
  reply, and re-wait) and removes files older than 360 seconds when reading.
- Output: `{"cursor": <int>, "timed_out": false, "rooms": [{"room", "wing", "topic", "open",
  "started_by", "started_at", "messages": [{"sequence", "kind", "from", "text", "at"}]}]}`,
  where `kind` is `chat`, `chat_started` or `chat_ended`. `sequence` and `cursor` count every
  coordination message in the palace, so gaps between chat lines are normal. At most the latest 100 lines per room are printed;
  `earlier_omitted` counts the rest.
- On timeout it prints `{"cursor": <int>, "timed_out": true, "rooms": []}` and exits `0`.
  The cursor does not move past held-back lines, so they are read again on the next call.

### Deferred Commands

These commands are intentionally visible but not shipped as working Rust v1 functionality:

- `split`
- `compress`

Each returns a non-zero result and prints a pointer to the Phase 9 deferral decision record
(`docs/rust-phase-plans/Phase09-Deferred-Commands.md`). See that record for the rationale and
the current boundary of the deferred commands.

## Exit Behavior

- Successful command execution returns exit code `0`.
- Deferred-command and missing-palace flows return a non-zero result with explicit guidance.
- Clap parse failures still use Clap's normal non-zero error flow.

## Upgrading from separate executables

The only executable is now `agentpalace` (`agentpalace.exe` on Windows). Run
`agentpalace setup` after upgrading. Standard legacy Claude, Codex, and Gemini
registrations are migrated while preserving their environment and other settings;
JSON-based integrations are merged idempotently. Custom client launchers must use
`agentpalace` with arguments `["serve", "--stdio"]`. Existing running MCP processes
continue until the client restarts. `--mcp-path` overrides the executable path;
setup always adds `serve --stdio`, followed by `--mcp-profile <name>` when
`--mcp-profile memory` or `--mcp-profile coordination` is given.
