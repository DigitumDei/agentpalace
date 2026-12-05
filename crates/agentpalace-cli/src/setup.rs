//! `agentpalace setup` — detect installed AI coding tools and register the
//! agentpalace MCP server with each, idempotently.
//!
//! The MCP server is the local `agentpalace` binary (by default
//! the currently running executable), launched with `serve --stdio`. For each
//! supported tool we either run its own `mcp add` CLI (Claude Code, Codex,
//! Gemini CLI) or merge an entry into its JSON config file (opencode, GitHub
//! Copilot CLI, Antigravity). Cloud-only agents that cannot run a local stdio
//! server (Jules) are reported as unsupported and skipped.
//!
//! The per-tool config mechanisms (paths, schemas, CLI commands) were verified
//! against each tool's official documentation; see the PR for sources.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use agentpalace_mcp::McpProfile;
use serde_json::{Value, json};

/// All tool keys handled by `setup`, in display order.
const ALL_TOOLS: &[&str] =
    &["claude", "codex", "gemini", "opencode", "copilot", "antigravity", "jules"];

/// Options parsed from the `setup` subcommand.
pub struct SetupOptions {
    /// Override for the agentpalace binary path. When `None`, defaults to
    /// the currently running executable.
    pub mcp_path: Option<PathBuf>,
    /// Preview changes without running commands or writing files.
    pub dry_run: bool,
    /// Restrict to these tool keys (case-insensitive). `None` = all.
    pub only: Option<Vec<String>>,
    /// MCP profile to register. `Full` writes today's `serve --stdio` registration; any other
    /// profile appends `--mcp-profile <name>` to it.
    pub mcp_profile: McpProfile,
}

/// The command a harness launches: the executable plus `serve --stdio`, and
/// `--mcp-profile <name>` when the profile is not `full`.
#[derive(Debug, Clone)]
struct Launch {
    mcp: String,
    profile: McpProfile,
}

impl Launch {
    fn new(mcp: impl Into<String>, profile: McpProfile) -> Self {
        Self { mcp: mcp.into(), profile }
    }

    /// Whether a non-default profile adds arguments to the registration.
    fn restricted(&self) -> bool {
        self.profile != McpProfile::Full
    }

    /// Arguments after the executable.
    fn args(&self) -> Vec<&'static str> {
        let mut args = vec!["serve", "--stdio"];
        if self.restricted() {
            args.extend(["--mcp-profile", self.profile.as_str()]);
        }
        args
    }

    /// Executable and arguments as one display line, for dry-run text.
    fn command_line(&self) -> String {
        std::iter::once(self.mcp.as_str()).chain(self.args()).collect::<Vec<_>>().join(" ")
    }

    /// `<harness> mcp add ... -- <exe> <args>` argument vector.
    fn add_args<'a>(&'a self, prefix: &[&'a str]) -> Vec<&'a str> {
        let mut args = prefix.to_vec();
        args.push("--");
        args.push(self.mcp.as_str());
        args.extend(self.args());
        args
    }
}

/// Where `setup` looks for harnesses and their config files. Read from the process
/// environment in production; tests supply a temporary home.
#[derive(Debug, Clone)]
struct SetupEnv {
    home: Option<PathBuf>,
    config_home: Option<PathBuf>,
    codex_home: Option<PathBuf>,
    path: Option<OsString>,
    wsl_root: Option<PathBuf>,
    /// Whether to probe machine-wide install locations (Antigravity under
    /// `/Applications` or `%LOCALAPPDATA%`). Off in tests.
    system_probes: bool,
}

impl SetupEnv {
    fn from_process() -> Self {
        let home = dirs::home_dir();
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|xdg| !xdg.is_empty())
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".config")));
        let codex_home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|p| p.join(".codex")));
        Self {
            home,
            config_home,
            codex_home,
            path: std::env::var_os("PATH"),
            wsl_root: wsl_automount_root(),
            system_probes: true,
        }
    }
}

/// Outcome of attempting to configure a single tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Newly registered / config written.
    Configured,
    /// Already registered with the same entry — no change.
    AlreadyConfigured,
    /// Dry-run: what would have happened.
    WouldConfigure,
    /// Tool is not installed on this machine.
    NotInstalled,
    /// Tool exists but cannot host a local stdio MCP server.
    Unsupported,
    /// Detected and attempted, but the attempt failed.
    Failed,
}

/// Per-tool result.
#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub key: &'static str,
    pub status: Status,
    pub detail: String,
}

/// Aggregate result of a `setup` run.
pub struct SetupReport {
    pub mcp_path: PathBuf,
    pub mcp_binary_present: bool,
    pub dry_run: bool,
    pub outcomes: Vec<ToolOutcome>,
}

/// Run setup across the selected tools and return a structured report.
pub fn run_setup(opts: &SetupOptions) -> SetupReport {
    run_setup_in(opts, &SetupEnv::from_process())
}

fn run_setup_in(opts: &SetupOptions, env: &SetupEnv) -> SetupReport {
    let mcp_path = resolve_mcp_binary(opts.mcp_path.as_deref());
    let mcp_present = mcp_path.as_ref().map(|p| p.is_file()).unwrap_or(false);
    let mcp_str = mcp_path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();

    let selected: Vec<&'static str> = match &opts.only {
        Some(list) => ALL_TOOLS
            .iter()
            .copied()
            .filter(|k| list.iter().any(|s| s.trim().eq_ignore_ascii_case(k)))
            .collect(),
        None => ALL_TOOLS.to_vec(),
    };

    let launch = Launch::new(mcp_str, opts.mcp_profile);
    let outcomes =
        selected.into_iter().map(|key| handle_tool(key, &launch, opts.dry_run, env)).collect();

    SetupReport {
        mcp_path: mcp_path.unwrap_or_default(),
        mcp_binary_present: mcp_present,
        dry_run: opts.dry_run,
        outcomes,
    }
}

impl SetupReport {
    /// Render a human-readable summary for the CLI.
    pub fn render(&self) -> String {
        let width = 55;
        let mut lines = vec![
            format!("\n{}", "=".repeat(width)),
            "  AgentPalace setup".to_owned(),
            "=".repeat(width),
            format!("  MCP server: {}", self.mcp_path.display()),
        ];
        if !self.mcp_binary_present {
            lines
                .push("  ! binary not found at that path yet — tools are pointed here;".to_owned());
            lines.push("    install agentpalace there for them to launch it.".to_owned());
        }
        lines.push(String::new());

        for o in &self.outcomes {
            let glyph = match o.status {
                Status::Configured => "+",
                Status::AlreadyConfigured => "=",
                Status::WouldConfigure => "~",
                Status::NotInstalled => "-",
                Status::Unsupported => "x",
                Status::Failed => "!",
            };
            lines.push(format!("  {glyph} {:<12} {}", o.key, o.detail));
        }

        lines.push(format!("\n{}", "=".repeat(width)));
        if self.dry_run {
            lines.push("  (dry run — nothing was written)".to_owned());
        }
        lines.push(String::new());
        lines.join("\n")
    }
}

fn handle_tool(key: &'static str, launch: &Launch, dry_run: bool, env: &SetupEnv) -> ToolOutcome {
    if launch.mcp.is_empty() {
        return outcome(
            key,
            Status::Failed,
            "could not resolve a agentpalace path (no home directory; pass --mcp-path)",
        );
    }
    match key {
        "jules" => {
            // Jules is a cloud agent; it only supports a curated set of remote
            // SaaS MCP integrations configured in its web UI. No local stdio.
            if env.find_on_path("jules").is_some() {
                outcome(
                    key,
                    Status::Unsupported,
                    "cloud-only: configure MCP in the Jules web UI; it can't run a local server",
                )
            } else {
                not_installed(key)
            }
        }
        // CLI-driven tools need the binary on PATH (we run its `mcp add`); the
        // resolved path is invoked directly so npm `.cmd` shims work without a
        // `cmd /C` layer (which would mangle `^`/`%` in the MCP path on Windows).
        "claude" => match env.find_on_path("claude") {
            Some(bin) => configure_claude(&bin, launch, dry_run, env),
            None => not_installed(key),
        },
        "codex" => match env.find_on_path("codex") {
            Some(bin) => configure_codex(&bin, launch, dry_run, env),
            None => not_installed(key),
        },
        "gemini" => match env.find_on_path("gemini") {
            Some(bin) => configure_gemini(&bin, launch, dry_run, env),
            None => not_installed(key),
        },
        "opencode" => {
            if env.find_on_path("opencode").is_none() {
                return not_installed(key);
            }
            configure_opencode(launch, dry_run, env)
        }
        "copilot" => {
            if env.find_on_path("copilot").is_none() && !env.home_subdir_exists(".copilot") {
                return not_installed(key);
            }
            configure_copilot(launch, dry_run, env)
        }
        "antigravity" => {
            if !env.detect_antigravity() {
                return not_installed(key);
            }
            configure_antigravity(launch, dry_run, env)
        }
        other => outcome(other, Status::Failed, "unknown tool"),
    }
}

// ─── CLI-based tools ─────────────────────────────────────────────────────────

fn configure_claude(bin: &Path, launch: &Launch, dry_run: bool, env: &SetupEnv) -> ToolOutcome {
    if let Some(result) = migrate_json_launcher(
        "claude",
        env.home.as_ref().map(|p| p.join(".claude.json")),
        launch,
        dry_run,
    ) {
        return result;
    }
    if dry_run {
        return outcome(
            "claude",
            Status::WouldConfigure,
            format!(
                "would run: claude mcp add --scope user agentpalace -- {}",
                launch.command_line()
            ),
        );
    }
    // `claude mcp get` exits non-zero when the server is absent.
    if let Ok(out) = run_tool(bin, &["mcp", "get", "agentpalace"]) {
        if out.status.success() {
            return outcome("claude", Status::AlreadyConfigured, "already registered (user scope)");
        }
    }
    match run_add_with_config(
        bin,
        &launch.add_args(&["mcp", "add", "--scope", "user", "agentpalace"]),
    ) {
        Ok(out) if out.status.success() => {
            outcome("claude", Status::Configured, "registered via `claude mcp add --scope user`")
        }
        Ok(out) => outcome(
            "claude",
            Status::Failed,
            format!("`claude mcp add` failed: {}", stderr_snippet(&out)),
        ),
        Err(e) => outcome("claude", Status::Failed, format!("could not run claude: {e}")),
    }
}

fn configure_codex(bin: &Path, launch: &Launch, dry_run: bool, env: &SetupEnv) -> ToolOutcome {
    if let Some(result) = migrate_codex_launcher(launch, dry_run, env) {
        return result;
    }
    if dry_run {
        return outcome(
            "codex",
            Status::WouldConfigure,
            format!("would run: codex mcp add agentpalace -- {}", launch.command_line()),
        );
    }
    if let Ok(out) = run_tool(bin, &["mcp", "get", "agentpalace"]) {
        if out.status.success() {
            return outcome(
                "codex",
                Status::AlreadyConfigured,
                "already registered (~/.codex/config.toml)",
            );
        }
    }
    match run_add_with_config(bin, &launch.add_args(&["mcp", "add", "agentpalace"])) {
        Ok(out) if out.status.success() => {
            outcome("codex", Status::Configured, "registered via `codex mcp add`")
        }
        Ok(out) => outcome(
            "codex",
            Status::Failed,
            format!("`codex mcp add` failed: {}", stderr_snippet(&out)),
        ),
        Err(e) => outcome("codex", Status::Failed, format!("could not run codex: {e}")),
    }
}

fn configure_gemini(bin: &Path, launch: &Launch, dry_run: bool, env: &SetupEnv) -> ToolOutcome {
    if let Some(result) = migrate_json_launcher(
        "gemini",
        env.home.as_ref().map(|p| p.join(".gemini/settings.json")),
        launch,
        dry_run,
    ) {
        return result;
    }
    if dry_run {
        // The `full` text is kept byte-for-byte from earlier releases; a profile shows the
        // whole command that would run.
        let detail = if launch.restricted() {
            format!("would run: gemini mcp add -s user agentpalace -- {}", launch.command_line())
        } else {
            format!("would run: gemini mcp add -s user agentpalace \"{}\"", launch.mcp)
        };
        return outcome("gemini", Status::WouldConfigure, detail);
    }
    // `gemini mcp add` errors on a duplicate name, so check the list first.
    // Match the name as a token on its own line — a bare substring would
    // false-positive on `agentpalace-old` or on the `~/.agentpalace/...` binary path.
    if let Ok(out) = run_tool(bin, &["mcp", "list"]) {
        if out.status.success()
            && list_contains_server(&String::from_utf8_lossy(&out.stdout), "agentpalace")
        {
            return outcome("gemini", Status::AlreadyConfigured, "already registered (user scope)");
        }
    }
    match run_add_with_config(bin, &launch.add_args(&["mcp", "add", "-s", "user", "agentpalace"])) {
        Ok(out) if out.status.success() => {
            outcome("gemini", Status::Configured, "registered via `gemini mcp add -s user`")
        }
        Ok(out) => outcome(
            "gemini",
            Status::Failed,
            format!("`gemini mcp add` failed: {}", stderr_snippet(&out)),
        ),
        Err(e) => outcome("gemini", Status::Failed, format!("could not run gemini: {e}")),
    }
}

/// Does `gemini mcp list` output list a server named exactly `name`? Matches the
/// name as a line-leading token (after stripping status glyphs/indentation), so
/// it won't be fooled by `agentpalace-old`, `my-agentpalace`, or a command path that
/// merely contains the string.
fn list_contains_server(stdout: &str, name: &str) -> bool {
    stdout.lines().any(|line| {
        let token = line.trim_start_matches(|c: char| !c.is_alphanumeric());
        if token == name {
            return true;
        }
        match token.strip_prefix(name) {
            // Followed by a name-continuation char => a different, longer name.
            Some(rest) => !rest.starts_with(|c: char| c.is_alphanumeric() || c == '-' || c == '_'),
            None => false,
        }
    })
}

fn run_add_with_config(bin: &Path, args: &[&str]) -> io::Result<std::process::Output> {
    let config_dir = agentpalace_core::env_var("AGENTPALACE_CONFIG_DIR").ok();
    let args = add_args_with_config(args, config_dir.as_deref());
    run_tool(bin, &args.iter().map(String::as_str).collect::<Vec<_>>())
}

fn add_args_with_config(args: &[&str], config_dir: Option<&str>) -> Vec<String> {
    let mut result: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    if let Some(dir) = config_dir.filter(|dir| !dir.trim().is_empty()) {
        if let Some(delimiter) = result.iter().position(|arg| arg == "--") {
            result.splice(delimiter..delimiter, ["--env".to_owned(), format!("AGENTPALACE_CONFIG_DIR={dir}")]);
        }
    }
    result
}

// ─── Config-file tools ───────────────────────────────────────────────────────

fn configure_opencode(launch: &Launch, dry_run: bool, env: &SetupEnv) -> ToolOutcome {
    let Some(path) = env.opencode_config_path() else {
        return outcome(
            "opencode",
            Status::Failed,
            "could not resolve the opencode config directory",
        );
    };
    // opencode: top-level "mcp", stdio server is type "local" with command as
    // a single [exe, ...args] array.
    let mut command = vec![launch.mcp.as_str()];
    command.extend(launch.args());
    let entry = json!({ "type": "local", "command": command, "enabled": true });
    apply_json_for(launch, "opencode", &path, "mcp", entry, dry_run)
}

fn configure_copilot(launch: &Launch, dry_run: bool, env: &SetupEnv) -> ToolOutcome {
    let Some(path) = env.home.as_ref().map(|h| h.join(".copilot").join("mcp-config.json")) else {
        return outcome("copilot", Status::Failed, "could not resolve the home directory");
    };
    let entry = json!({
        "type": "local",
        "command": launch.mcp,
        "args": launch.args(),
        "env": {},
        "tools": ["*"],
    });
    apply_json_for(launch, "copilot", &path, "mcpServers", entry, dry_run)
}

fn configure_antigravity(launch: &Launch, dry_run: bool, env: &SetupEnv) -> ToolOutcome {
    let Some(gemini) = env.home.as_ref().map(|h| h.join(".gemini")) else {
        return outcome("antigravity", Status::Failed, "could not resolve the home directory");
    };
    let entry = json!({ "command": launch.mcp, "args": launch.args() });
    // Antigravity's MCP config location has shifted across versions: the shared
    // "central" config at ~/.gemini/config/mcp_config.json and the CLI's own
    // ~/.gemini/antigravity-cli/mcp_config.json. Write both — an extra inert
    // file is harmless, and this works whichever the installed build reads.
    let targets = [
        gemini.join("config").join("mcp_config.json"),
        gemini.join("antigravity-cli").join("mcp_config.json"),
    ];
    combine_outcomes(
        "antigravity",
        targets
            .iter()
            .map(|path| {
                apply_json_for(launch, "antigravity", path, "mcpServers", entry.clone(), dry_run)
            }),
    )
}

/// [`apply_json`], with the launched command added to the dry-run text when a profile adds
/// arguments. Under `full` the text is unchanged from earlier releases.
fn apply_json_for(
    launch: &Launch,
    key: &'static str,
    path: &Path,
    top_key: &str,
    entry: Value,
    dry_run: bool,
) -> ToolOutcome {
    let mut result = apply_json(key, path, top_key, entry, dry_run);
    if result.status == Status::WouldConfigure && launch.restricted() {
        result.detail = format!("{} (command: {})", result.detail, launch.command_line());
    }
    result
}

/// Fold several per-file outcomes (one tool writing multiple config files) into
/// one. Prefer the most "positive" status so a success isn't hidden by a
/// best-effort secondary write; concatenate the details.
fn combine_outcomes(key: &'static str, outcomes: impl Iterator<Item = ToolOutcome>) -> ToolOutcome {
    let list: Vec<ToolOutcome> = outcomes.collect();
    let has = |s: Status| list.iter().any(|o| o.status == s);
    let status = if has(Status::Configured) {
        Status::Configured
    } else if has(Status::WouldConfigure) {
        Status::WouldConfigure
    } else if has(Status::AlreadyConfigured) {
        Status::AlreadyConfigured
    } else {
        Status::Failed
    };
    let detail = list.iter().map(|o| o.detail.as_str()).collect::<Vec<_>>().join("; ");
    outcome(key, status, detail)
}

/// Read-modify-write a JSON config file, upserting one MCP server entry.
fn apply_json(
    key: &'static str,
    path: &Path,
    top_key: &str,
    entry: Value,
    dry_run: bool,
) -> ToolOutcome {
    let mut entry = entry;
    if let Ok(dir) = agentpalace_core::env_var("AGENTPALACE_CONFIG_DIR") {
        if !dir.trim().is_empty() {
            let env_key = if key == "opencode" { "environment" } else { "env" };
            entry[env_key] = json!({"AGENTPALACE_CONFIG_DIR": dir});
        }
    }
    let existing = match read_json(path) {
        Ok(v) => v,
        Err(ReadError::Io(e)) => {
            return outcome(key, Status::Failed, format!("could not read {}: {e}", path.display()));
        }
        Err(ReadError::Parse(e)) => {
            return outcome(
                key,
                Status::Failed,
                format!(
                    "{} is not valid JSON ({e}); add agentpalace manually to avoid clobbering it",
                    path.display()
                ),
            );
        }
    };

    let (merged, changed) = upsert_mcp_entry(existing, top_key, "agentpalace", &entry);
    if !changed {
        return outcome(
            key,
            Status::AlreadyConfigured,
            format!("already present in {}", path.display()),
        );
    }
    if dry_run {
        return outcome(key, Status::WouldConfigure, format!("would write {}", path.display()));
    }
    match write_json(path, &merged) {
        Ok(()) => outcome(key, Status::Configured, format!("wrote {}", path.display())),
        Err(e) => outcome(key, Status::Failed, format!("could not write {}: {e}", path.display())),
    }
}

enum ReadError {
    Io(io::Error),
    Parse(serde_json::Error),
}

/// Read a JSON file into a `Value`, or `None` when the file does not exist.
/// Attempts the read directly and treats `NotFound` as absent, rather than a
/// separate `exists()` check (which would be a TOCTOU race).
fn read_json(path: &Path) -> Result<Option<Value>, ReadError> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ReadError::Io(e)),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(&text).map(Some).map_err(ReadError::Parse)
}

fn write_json(path: &Path, value: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = serde_json::to_string_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    text.push('\n');
    // Write to a sibling temp file then rename into place, so an interrupted
    // write (crash, power loss, disk full) can't leave a tool's config
    // truncated/corrupt. rename is atomic within the same directory/filesystem.
    let tmp = path.with_extension("agentpalace-tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

/// Upsert `top_key -> name -> entry` into a JSON object, preserving every other
/// key. Returns the merged value and whether it changed (idempotency signal).
fn upsert_mcp_entry(
    existing: Option<Value>,
    top_key: &str,
    name: &str,
    entry: &Value,
) -> (Value, bool) {
    let mut root = match existing {
        Some(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    };

    // Ensure top_key holds an object.
    let had_object = root.get(top_key).map(Value::is_object).unwrap_or(false);
    if !had_object {
        root.insert(top_key.to_owned(), Value::Object(serde_json::Map::new()));
    }

    let mut changed = !had_object;
    if let Some(Value::Object(servers)) = root.get_mut(top_key) {
        if servers.get(name) != Some(entry) {
            let mut merged = servers.get(name).cloned().unwrap_or_else(|| json!({}));
            if let (Some(existing), Some(updates)) = (merged.as_object_mut(), entry.as_object()) {
                for (key, value) in updates {
                    if (key == "env" || key == "environment" || key == "args") && existing.contains_key(key) {
                        continue;
                    }
                    if key == "command" {
                        if let (Some(old), Some(new)) = (existing.get(key).and_then(Value::as_array), value.as_array()) {
                            if !old.is_empty() && !new.is_empty() {
                                let mut command = old.clone();
                                command[0] = new[0].clone();
                                existing.insert(key.clone(), Value::Array(command));
                                continue;
                            }
                        }
                    }
                    existing.insert(key.clone(), value.clone());
                }
            } else {
                merged = entry.clone();
            }
            if servers.get(name) == Some(&merged) {
                return (Value::Object(root), changed);
            }
            servers.insert(name.to_owned(), merged);
            changed = true;
        }
    }
    (Value::Object(root), changed)
}

// ─── Detection + path helpers ────────────────────────────────────────────────

fn legacy_launcher(command: &str) -> bool {
    matches!(command.rsplit(['/', '\\']).next(), Some("agentpalace-mcp" | "agentpalace-mcp.exe"))
}

fn migrate_json_launcher(
    key: &'static str,
    path: Option<PathBuf>,
    launch: &Launch,
    dry_run: bool,
) -> Option<ToolOutcome> {
    let path = path?;
    let mut document = read_json(&path).ok()??;
    let entry = document.get_mut("mcpServers")?.get_mut("agentpalace")?;
    if !legacy_launcher(entry.get("command")?.as_str()?) {
        return None;
    }
    entry["command"] = json!(launch.mcp);
    entry["args"] = json!(launch.args());
    if dry_run {
        return Some(outcome(key, Status::WouldConfigure, migrate_dry_run_detail(launch)));
    }
    Some(match write_json(&path, &document) {
        Ok(()) => outcome(
            key,
            Status::Configured,
            "migrated MCP launcher; preserved environment and other settings",
        ),
        Err(err) => {
            outcome(key, Status::Failed, format!("could not migrate {}: {err}", path.display()))
        }
    })
}

/// Dry-run text for a legacy-launcher migration. Under `full` it is unchanged from earlier
/// releases; a profile adds the command the migrated entry will launch.
fn migrate_dry_run_detail(launch: &Launch) -> String {
    if launch.restricted() {
        format!("would migrate existing MCP launcher to `{}`", launch.command_line())
    } else {
        "would migrate existing MCP launcher".to_owned()
    }
}

fn migrate_codex_launcher(launch: &Launch, dry_run: bool, env: &SetupEnv) -> Option<ToolOutcome> {
    let path = env.codex_home.as_ref()?.join("config.toml");
    migrate_codex_at_path(path, launch, dry_run)
}

fn migrate_codex_at_path(path: PathBuf, launch: &Launch, dry_run: bool) -> Option<ToolOutcome> {
    let source = fs::read_to_string(&path).ok()?;
    let mut document = source.parse::<toml_edit::DocumentMut>().ok()?;
    let entry = document.get_mut("mcp_servers")?.get_mut("agentpalace")?;
    if !legacy_launcher(entry.get("command")?.as_str()?) {
        return None;
    }
    entry["command"] = toml_edit::value(launch.mcp.as_str());
    entry["args"] = toml_edit::value(launch.args().into_iter().collect::<toml_edit::Array>());
    if dry_run {
        return Some(outcome("codex", Status::WouldConfigure, migrate_dry_run_detail(launch)));
    }
    let temporary = path.with_extension("agentpalace-tmp");
    Some(
        match fs::write(&temporary, document.to_string())
            .and_then(|()| fs::rename(&temporary, &path))
        {
            Ok(()) => outcome(
                "codex",
                Status::Configured,
                "migrated MCP launcher; preserved environment and other settings",
            ),
            Err(err) => outcome(
                "codex",
                Status::Failed,
                format!("could not migrate {}: {err}", path.display()),
            ),
        },
    )
}

impl SetupEnv {
    fn detect_antigravity(&self) -> bool {
        if self.find_on_path("antigravity").is_some() {
            return true;
        }
        if self.system_probes {
            if cfg!(target_os = "macos") && Path::new("/Applications/Antigravity.app").exists() {
                return true;
            }
            if cfg!(windows) {
                if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                    if Path::new(&local).join("Programs").join("Antigravity").exists() {
                        return true;
                    }
                }
            }
        }
        self.home.as_deref().map(antigravity_home_marker).unwrap_or(false)
    }

    fn opencode_config_path(&self) -> Option<PathBuf> {
        // opencode uses XDG even on Windows (home/.config/opencode). opencode loads
        // both opencode.json and opencode.jsonc; we only ever touch the strict-JSON
        // opencode.json so our serde_json parser and the file format always agree —
        // a hand-authored .jsonc with comments could not round-trip through it.
        Some(self.config_home.as_ref()?.join("opencode").join("opencode.json"))
    }

    fn home_subdir_exists(&self, name: &str) -> bool {
        self.home.as_ref().map(|h| h.join(name).exists()).unwrap_or(false)
    }

    /// Locate an executable named `name` on `PATH`.
    fn find_on_path(&self, name: &str) -> Option<PathBuf> {
        lookup_in_paths(name, self.path.as_deref()?, cfg!(windows), self.wsl_root.as_deref())
    }
}

/// Antigravity-owned signal under `~/.gemini`. We key on `antigravity-cli/`,
/// NOT the bare `config/` dir — the latter is shared with (and created by) the
/// Gemini CLI's migration store, so it would false-positive for Gemini-only users.
fn antigravity_home_marker(home: &Path) -> bool {
    home.join(".gemini").join("antigravity-cli").exists()
}

fn resolve_mcp_binary(override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_path {
        return Some(p.to_path_buf());
    }
    std::env::current_exe().ok()
}

#[cfg(target_os = "linux")]
fn wsl_automount_root() -> Option<PathBuf> {
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    if std::env::var_os("WSL_DISTRO_NAME").is_none()
        && !release.to_ascii_lowercase().contains("microsoft")
    {
        return None;
    }
    Some(
        fs::read_to_string("/etc/wsl.conf")
            .ok()
            .and_then(|text| parse_wsl_automount_root(&text))
            .unwrap_or_else(|| PathBuf::from("/mnt")),
    )
}

#[cfg(not(target_os = "linux"))]
fn wsl_automount_root() -> Option<PathBuf> {
    None
}

#[cfg(target_os = "linux")]
fn parse_wsl_automount_root(config: &str) -> Option<PathBuf> {
    let mut automount = false;
    for raw in config.lines() {
        let line = raw.split(['#', ';']).next().unwrap_or("").trim();
        if line.starts_with('[') && line.ends_with(']') {
            automount = line[1..line.len() - 1].trim().eq_ignore_ascii_case("automount");
        } else if automount {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim().eq_ignore_ascii_case("root") {
                    let root = PathBuf::from(value.trim().trim_matches('"'));
                    if root.is_absolute() {
                        return Some(root);
                    }
                }
            }
        }
    }
    None
}

/// Skip Windows drive mounts that WSL appends to Linux PATH, including a
/// symlinked PATH directory that resolves into a drive mount.
fn is_wsl_windows_drive_dir(dir: &Path, root: &Path) -> bool {
    let resolved_dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let resolved_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    resolved_dir.strip_prefix(resolved_root).ok().and_then(|relative| relative.components().next())
        .is_some_and(|component| match component {
            std::path::Component::Normal(name) => name.to_str().is_some_and(|part| {
                part.len() == 1 && part.as_bytes()[0].is_ascii_alphabetic()
            }),
            _ => false,
        })
}

/// PATH lookup split out for testing (no env access). On Windows, only the
/// directly launchable extensions are tried, so npm shims (`claude.cmd`,
/// `gemini.cmd`) resolve. npm installs an extensionless Bourne-shell shim
/// alongside the `.cmd` one, and a `.ps1` next to it; neither is a PE image, so
/// `CreateProcess` rejects them with "%1 is not a valid Win32 application"
/// (os error 193). Trying `""` first would therefore shadow the usable `.cmd`.
fn lookup_in_paths(
    name: &str,
    path_var: &OsStr,
    windows: bool,
    wsl_root: Option<&Path>,
) -> Option<PathBuf> {
    let exts: &[&str] = if windows { &[".exe", ".cmd", ".bat"] } else { &[""] };
    for dir in std::env::split_paths(path_var) {
        if wsl_root.is_some_and(|root| is_wsl_windows_drive_dir(&dir, root)) {
            continue;
        }
        for ext in exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

// ─── External-command plumbing ───────────────────────────────────────────────

/// Run an external tool by its already-resolved executable path, capturing
/// output. The path comes from [`find_on_path`], so on Windows it is the actual
/// shim (`claude.cmd` etc.). `std` since 1.77 launches `.cmd`/`.bat` safely
/// (re-inserting a correctly-escaped `cmd /C` internally), so every argument —
/// including the MCP path — is passed as a true argv entry, immune to cmd.exe's
/// `^`/`%`/`&` re-parsing. Invoking the path directly (rather than the bare name
/// through `cmd /C`) is therefore both simpler and safer.
fn run_tool(bin: &Path, args: &[&str]) -> io::Result<std::process::Output> {
    Command::new(bin).args(args).output()
}

fn stderr_snippet(out: &std::process::Output) -> String {
    let s = String::from_utf8_lossy(&out.stderr);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        format!("exit code {}", out.status.code().unwrap_or(-1))
    } else {
        trimmed.lines().next().unwrap_or(trimmed).to_owned()
    }
}

// ─── Outcome constructors ────────────────────────────────────────────────────

fn outcome(key: &'static str, status: Status, detail: impl Into<String>) -> ToolOutcome {
    ToolOutcome { key, status, detail: detail.into() }
}

fn not_installed(key: &'static str) -> ToolOutcome {
    outcome(key, Status::NotInstalled, "not installed (skipped)")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    #[test]
    fn custom_home_is_one_environment_argument_before_the_launcher() {
        let args = ["mcp", "add", "agentpalace", "--", "/bin/agentpalace", "serve", "--stdio"];
        let updated = super::add_args_with_config(&args, Some("/home/with spaces/palace"));
        assert_eq!(updated, ["mcp", "add", "agentpalace", "--env", "AGENTPALACE_CONFIG_DIR=/home/with spaces/palace", "--", "/bin/agentpalace", "serve", "--stdio"]);
        assert_eq!(super::add_args_with_config(&args,None),args);
    }

    #[test]
    fn setup_after_migration_preserves_custom_arguments_and_environment() {
        let existing = serde_json::json!({"mcpServers":{"agentpalace":{
            "command":"/old/agentpalace","args":["serve","--stdio","--palace","/custom/palace"],
            "env":{"TOKEN":"secret","AGENTPALACE_CONFIG_DIR":"/custom/config"}}}});
        let replacement = serde_json::json!({"command":"/new/agentpalace","args":["serve","--stdio"],"env":{}});
        let (updated,changed) = super::upsert_mcp_entry(Some(existing.clone()),"mcpServers","agentpalace",&replacement);
        assert!(changed);
        assert_eq!(updated["mcpServers"]["agentpalace"]["args"],existing["mcpServers"]["agentpalace"]["args"]);
        assert_eq!(updated["mcpServers"]["agentpalace"]["env"],existing["mcpServers"]["agentpalace"]["env"]);
        assert_eq!(updated["mcpServers"]["agentpalace"]["command"],"/new/agentpalace");
    }

    #[test]
    fn migrations_preserve_environment_and_respect_dry_run() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let source = "# keep this comment\n[mcp_servers.agentpalace]\ncommand = 'C:/bin/agentpalace-mcp.exe'\n[mcp_servers.agentpalace.env]\nAGENTPALACE_LINEAGE_ID = 'default'\n";
        std::fs::write(&path, source).unwrap();
        assert_eq!(
            super::migrate_codex_at_path(path.clone(), &full("C:/bin/agentpalace.exe"), true)
                .unwrap()
                .status,
            super::Status::WouldConfigure
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        assert_eq!(
            super::migrate_codex_at_path(path.clone(), &full("C:/bin/agentpalace.exe"), false)
                .unwrap()
                .status,
            super::Status::Configured
        );
        let updated = std::fs::read_to_string(&path).unwrap();
        assert!(updated.contains("# keep this comment"));
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(
            doc["mcp_servers"]["agentpalace"]["env"]["AGENTPALACE_LINEAGE_ID"].as_str(),
            Some("default")
        );
        assert_eq!(doc["mcp_servers"]["agentpalace"]["args"][0].as_str(), Some("serve"));
        assert!(super::migrate_codex_at_path(path, &full("C:/bin/agentpalace.exe"), false).is_none());

        let path = temp.path().join("claude.json");
        std::fs::write(&path, r#"{"mcpServers":{"agentpalace":{"command":"/bin/agentpalace-mcp","env":{"AGENTPALACE_LINEAGE_ID":"default"}}},"theme":"dark"}"#).unwrap();
        super::migrate_json_launcher("claude", Some(path.clone()), &full("/bin/agentpalace"), false)
            .unwrap();
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(doc["theme"], "dark");
        assert_eq!(doc["mcpServers"]["agentpalace"]["env"]["AGENTPALACE_LINEAGE_ID"], "default");
        assert_eq!(doc["mcpServers"]["agentpalace"]["args"], serde_json::json!(["serve", "--stdio"]));
    }

    use super::*;
    use std::ffi::OsString;

    /// Today's registration (`full` profile) for `mcp`.
    fn full(mcp: &str) -> Launch {
        Launch::new(mcp, McpProfile::Full)
    }

    #[test]
    fn upsert_creates_top_key_and_entry() {
        let entry = json!({ "command": "/bin/agentpalace" });
        let (merged, changed) = upsert_mcp_entry(None, "mcpServers", "agentpalace", &entry);
        assert!(changed);
        assert_eq!(merged["mcpServers"]["agentpalace"]["command"], "/bin/agentpalace");
    }

    #[test]
    fn upsert_is_idempotent_for_same_entry() {
        let entry = json!({ "command": "/bin/agentpalace" });
        let (first, _) = upsert_mcp_entry(None, "mcpServers", "agentpalace", &entry);
        let (_, changed) = upsert_mcp_entry(Some(first), "mcpServers", "agentpalace", &entry);
        assert!(!changed, "re-applying the same entry must report no change");
    }

    #[test]
    fn upsert_preserves_other_keys_and_servers() {
        let existing = json!({
            "theme": "dark",
            "mcpServers": { "other": { "command": "/x" } }
        });
        let entry = json!({ "command": "/bin/agentpalace" });
        let (merged, changed) = upsert_mcp_entry(Some(existing), "mcpServers", "agentpalace", &entry);
        assert!(changed);
        assert_eq!(merged["theme"], "dark", "unrelated top-level keys preserved");
        assert_eq!(merged["mcpServers"]["other"]["command"], "/x", "sibling server preserved");
        assert_eq!(merged["mcpServers"]["agentpalace"]["command"], "/bin/agentpalace");
    }

    #[test]
    fn upsert_replaces_non_object_top_key() {
        let existing = json!({ "mcpServers": "oops-a-string" });
        let entry = json!({ "command": "/c" });
        let (merged, changed) = upsert_mcp_entry(Some(existing), "mcpServers", "agentpalace", &entry);
        assert!(changed);
        assert_eq!(merged["mcpServers"]["agentpalace"]["command"], "/c");
    }

    #[test]
    fn upsert_detects_changed_command() {
        let (first, _) =
            upsert_mcp_entry(None, "mcpServers", "agentpalace", &json!({ "command": "/old" }));
        let (merged, changed) =
            upsert_mcp_entry(Some(first), "mcpServers", "agentpalace", &json!({ "command": "/new" }));
        assert!(changed, "a different command must count as a change");
        assert_eq!(merged["mcpServers"]["agentpalace"]["command"], "/new");
    }

    #[test]
    fn wsl_lookup_skips_windows_drive_and_uses_linux_cli() {
        let temp = tempfile::tempdir().unwrap();
        let mount_root = temp.path().join("mnt");
        let windows_bin = mount_root.join("c/Users/test/AppData/Roaming/npm");
        let linux_bin = temp.path().join("usr/local/bin");
        fs::create_dir_all(&windows_bin).unwrap();
        fs::create_dir_all(&linux_bin).unwrap();
        let windows_tool = windows_bin.join("gemini");
        let linux_tool = linux_bin.join("gemini");
        fs::write(&windows_tool, b"#!/bin/sh\n").unwrap();
        fs::write(&linux_tool, b"#!/bin/sh\n").unwrap();
        let path_var = std::env::join_paths([windows_bin.as_path(), linux_bin.as_path()]).unwrap();
        assert_eq!(
            lookup_in_paths("gemini", &path_var, false, None).as_deref(),
            Some(windows_tool.as_path())
        );
        assert_eq!(
            lookup_in_paths("gemini", &path_var, false, Some(&mount_root)).as_deref(),
            Some(linux_tool.as_path())
        );
        let windows_only = std::env::join_paths([windows_bin.as_path()]).unwrap();
        assert!(lookup_in_paths("gemini", &windows_only, false, Some(&mount_root)).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn wsl_lookup_skips_symlink_into_windows_drive() {
        let temp = tempfile::tempdir().unwrap();
        let mount_root = temp.path().join("windir");
        let windows_bin = mount_root.join("d/npm");
        let linux_bin = temp.path().join("native/bin");
        fs::create_dir_all(&windows_bin).unwrap();
        fs::create_dir_all(&linux_bin).unwrap();
        fs::write(windows_bin.join("codex"), b"#!/bin/sh\n").unwrap();
        let linux_tool = linux_bin.join("codex");
        fs::write(&linux_tool, b"#!/bin/sh\n").unwrap();
        let alias = temp.path().join("interop-bin");
        std::os::unix::fs::symlink(&windows_bin, &alias).unwrap();
        let path_var = std::env::join_paths([alias.as_path(), linux_bin.as_path()]).unwrap();
        assert_eq!(
            lookup_in_paths("codex", &path_var, false, Some(&mount_root)).as_deref(),
            Some(linux_tool.as_path())
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_automount_root_respects_wsl_conf_section() {
        assert_eq!(
            parse_wsl_automount_root("[interop]\nappendWindowsPath = true\n[automount]\nroot = /windir/ # fixed drives\n"),
            Some(PathBuf::from("/windir"))
        );
        assert_eq!(parse_wsl_automount_root("[automount]\nroot = /\n"), Some(PathBuf::from("/")));
        assert_eq!(parse_wsl_automount_root("[user]\nroot = /wrong\n"), None);
    }

    #[test]
    fn lookup_finds_executable_unix_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("mytool");
        std::fs::write(&exe, b"#!/bin/sh\n").unwrap();
        let path_var = OsString::from(dir.path());
        let found = lookup_in_paths("mytool", &path_var, false, None);
        assert_eq!(found.as_deref(), Some(exe.as_path()));
        assert!(lookup_in_paths("absent", &path_var, false, None).is_none());
    }

    #[test]
    fn lookup_tries_windows_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("gemini.cmd");
        std::fs::write(&shim, b"@echo off\n").unwrap();
        let path_var = OsString::from(dir.path());
        // Bare name has no match on unix-semantics, but windows-semantics finds the .cmd shim.
        assert!(lookup_in_paths("gemini", &path_var, false, None).is_none());
        assert_eq!(lookup_in_paths("gemini", &path_var, true, None).as_deref(), Some(shim.as_path()));
    }

    /// npm lays down `codex`, `codex.cmd` and `codex.ps1` side by side. Only the
    /// `.cmd` is launchable via `CreateProcess`, so the lookup must not return
    /// the extensionless sh shim just because it is tried first.
    #[test]
    fn lookup_skips_unlaunchable_npm_shims_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let sh_shim = dir.path().join("codex");
        let cmd_shim = dir.path().join("codex.cmd");
        let ps_shim = dir.path().join("codex.ps1");
        std::fs::write(&sh_shim, b"#!/bin/sh\n").unwrap();
        std::fs::write(&cmd_shim, b"@echo off\n").unwrap();
        std::fs::write(&ps_shim, b"#!/usr/bin/env pwsh\n").unwrap();
        let path_var = OsString::from(dir.path());
        assert_eq!(lookup_in_paths("codex", &path_var, true, None).as_deref(), Some(cmd_shim.as_path()));
    }

    /// A lone `.ps1` is not launchable either: reporting "not installed" beats
    /// resolving a path that can only fail with os error 193.
    #[test]
    fn lookup_ignores_lone_powershell_shim_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gemini.ps1"), b"#!/usr/bin/env pwsh\n").unwrap();
        let path_var = OsString::from(dir.path());
        assert!(lookup_in_paths("gemini", &path_var, true, None).is_none());
    }

    #[test]
    fn apply_json_writes_then_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("opencode.json");

        let first = apply_json(
            "opencode",
            &path,
            "mcp",
            json!({ "type": "local", "command": ["/m"] }),
            false,
        );
        assert_eq!(first.status, Status::Configured);
        assert!(path.is_file(), "config file created (with parent dirs)");

        let again = apply_json(
            "opencode",
            &path,
            "mcp",
            json!({ "type": "local", "command": ["/m"] }),
            false,
        );
        assert_eq!(again.status, Status::AlreadyConfigured, "second run is a no-op");
    }

    #[test]
    fn apply_json_dry_run_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-config.json");
        let res = apply_json("copilot", &path, "mcpServers", json!({ "command": "/m" }), true);
        assert_eq!(res.status, Status::WouldConfigure);
        assert!(!path.exists(), "dry run must not create the file");
    }

    #[test]
    fn apply_json_refuses_to_clobber_invalid_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let res = apply_json("copilot", &path, "mcpServers", json!({ "command": "/m" }), false);
        assert_eq!(res.status, Status::Failed);
        // File left untouched.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn gemini_list_matches_name_as_token_not_substring() {
        // Exact name (with trailing detail) and decorated lines match.
        assert!(list_contains_server(
            "agentpalace  stdio  /home/u/.agentpalace/bin/agentpalace",
            "agentpalace"
        ));
        assert!(list_contains_server("  * agentpalace: connected", "agentpalace"));
        assert!(list_contains_server("other\nagentpalace ok", "agentpalace"));
        // A different, longer name must NOT match.
        assert!(!list_contains_server("agentpalace-old  stdio", "agentpalace"));
        assert!(!list_contains_server("my-agentpalace  stdio", "agentpalace"));
        // A line that only contains the binary path (different server) must NOT match.
        assert!(!list_contains_server("github: /home/u/.agentpalace/bin/agentpalace", "agentpalace"));
        assert!(!list_contains_server("", "agentpalace"));
    }

    #[test]
    fn antigravity_marker_ignores_shared_gemini_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        // Gemini-CLI-only home: ~/.gemini/config exists, but no antigravity-cli/.
        std::fs::create_dir_all(home.join(".gemini").join("config")).unwrap();
        assert!(
            !antigravity_home_marker(home),
            "shared ~/.gemini/config must NOT imply antigravity"
        );
        // A real Antigravity home has ~/.gemini/antigravity-cli/.
        std::fs::create_dir_all(home.join(".gemini").join("antigravity-cli")).unwrap();
        assert!(antigravity_home_marker(home));
    }

    #[test]
    fn jules_is_never_configured() {
        // Whether or not `jules` is on PATH, it must never be Configured.
        let res = handle_tool("jules", &full("/home/u/.agentpalace/bin/agentpalace"), false, &SetupEnv::from_process());
        assert!(matches!(res.status, Status::Unsupported | Status::NotInstalled));
    }

    #[test]
    fn empty_mcp_path_fails_cleanly() {
        let res = handle_tool("claude", &full(""), false, &SetupEnv::from_process());
        assert_eq!(res.status, Status::Failed);
    }

    #[test]
    fn report_renders_all_statuses() {
        let report = SetupReport {
            mcp_path: PathBuf::from("/home/u/.agentpalace/bin/agentpalace"),
            mcp_binary_present: false,
            dry_run: true,
            outcomes: vec![
                outcome("claude", Status::WouldConfigure, "would run: ..."),
                outcome("jules", Status::Unsupported, "cloud-only"),
            ],
        };
        let text = report.render();
        assert!(text.contains("AgentPalace setup"));
        assert!(text.contains("binary not found"));
        assert!(text.contains("claude"));
        assert!(text.contains("dry run"));
    }

    // ─── MCP profiles (#115) ────────────────────────────────────────────────

    const HARNESSES: [&str; 6] = ["claude", "codex", "gemini", "opencode", "copilot", "antigravity"];

    /// A temporary home with every supported harness on a private PATH. Nothing outside the
    /// temporary directory is read or written, and machine-wide probes are off.
    struct FakeHarnesses {
        _dir: tempfile::TempDir,
        home: PathBuf,
        mcp: PathBuf,
        env: SetupEnv,
    }

    fn fake_harnesses() -> FakeHarnesses {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bin = dir.path().join("bin");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let ext = if cfg!(windows) { ".cmd" } else { "" };
        for name in HARNESSES {
            fs::write(bin.join(format!("{name}{ext}")), b"fake harness; never executed\n").unwrap();
        }
        let env = SetupEnv {
            home: Some(home.clone()),
            config_home: Some(home.join(".config")),
            codex_home: Some(home.join(".codex")),
            path: Some(bin.clone().into_os_string()),
            wsl_root: None,
            system_probes: false,
        };
        FakeHarnesses { mcp: bin.join("agentpalace"), _dir: dir, home, env }
    }

    fn options(
        fake: &FakeHarnesses,
        dry_run: bool,
        profile: McpProfile,
        only: Option<&[&str]>,
    ) -> SetupOptions {
        SetupOptions {
            mcp_path: Some(fake.mcp.clone()),
            dry_run,
            only: only.map(|keys| keys.iter().map(|key| (*key).to_owned()).collect()),
            mcp_profile: profile,
        }
    }

    fn detail<'a>(report: &'a SetupReport, key: &str) -> &'a ToolOutcome {
        report.outcomes.iter().find(|outcome| outcome.key == key).unwrap()
    }

    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(files_under(&path));
            } else {
                found.push(path);
            }
        }
        found
    }

    #[test]
    fn launch_arguments_follow_the_profile() {
        assert_eq!(full("/bin/ap").args(), ["serve", "--stdio"]);
        assert_eq!(
            Launch::new("/bin/ap", McpProfile::Memory).args(),
            ["serve", "--stdio", "--mcp-profile", "memory"]
        );
        assert_eq!(
            Launch::new("/bin/ap", McpProfile::Coordination)
                .add_args(&["mcp", "add", "--scope", "user", "agentpalace"]),
            [
                "mcp", "add", "--scope", "user", "agentpalace", "--", "/bin/ap", "serve", "--stdio",
                "--mcp-profile", "coordination"
            ]
        );
        assert_eq!(
            full("/bin/ap").add_args(&["mcp", "add", "-s", "user", "agentpalace"]),
            ["mcp", "add", "-s", "user", "agentpalace", "--", "/bin/ap", "serve", "--stdio"]
        );
    }

    #[test]
    fn dry_run_with_a_profile_shows_its_arguments_for_every_harness() {
        let fake = fake_harnesses();
        for profile in [McpProfile::Memory, McpProfile::Coordination] {
            let report = run_setup_in(&options(&fake, true, profile, None), &fake.env);
            let expected = format!("serve --stdio --mcp-profile {profile}");
            let rendered = report.render();
            for key in HARNESSES {
                let outcome = detail(&report, key);
                assert_eq!(outcome.status, Status::WouldConfigure, "{key}: {}", outcome.detail);
                assert!(outcome.detail.contains(&expected), "{key}: {}", outcome.detail);
                assert!(rendered.contains(&outcome.detail));
            }
            // Antigravity writes two files; both carry the command.
            assert_eq!(detail(&report, "antigravity").detail.matches(&expected).count(), 2);
            assert_eq!(detail(&report, "jules").status, Status::NotInstalled);
        }
        assert!(files_under(&fake.home).is_empty(), "a dry run must write nothing");
    }

    /// Without a profile (or with `full`) the dry-run text is exactly what earlier releases
    /// printed.
    #[test]
    fn dry_run_without_a_profile_is_unchanged() {
        let fake = fake_harnesses();
        let report = run_setup_in(&options(&fake, true, McpProfile::Full, None), &fake.env);
        let mcp = fake.mcp.to_string_lossy();
        let config = fake.home.join(".config").join("opencode").join("opencode.json");
        let copilot = fake.home.join(".copilot").join("mcp-config.json");
        let gemini = fake.home.join(".gemini");
        let expected = [
            (
                "claude",
                format!("would run: claude mcp add --scope user agentpalace -- {mcp} serve --stdio"),
            ),
            ("codex", format!("would run: codex mcp add agentpalace -- {mcp} serve --stdio")),
            ("gemini", format!("would run: gemini mcp add -s user agentpalace \"{mcp}\"")),
            ("opencode", format!("would write {}", config.display())),
            ("copilot", format!("would write {}", copilot.display())),
            (
                "antigravity",
                format!(
                    "would write {}; would write {}",
                    gemini.join("config").join("mcp_config.json").display(),
                    gemini.join("antigravity-cli").join("mcp_config.json").display()
                ),
            ),
        ];
        for (key, text) in expected {
            assert_eq!(detail(&report, key).detail, text, "{key}");
        }
        assert!(files_under(&fake.home).is_empty());
    }

    /// Config-file harnesses get the profile arguments, and a rerun with a different profile
    /// keeps the existing registration (existing `args` are never overwritten).
    #[test]
    fn json_registrations_carry_the_profile_and_reruns_keep_the_existing_entry() {
        let fake = fake_harnesses();
        let only: &[&str] = &["opencode", "copilot", "antigravity"];
        let report =
            run_setup_in(&options(&fake, false, McpProfile::Memory, Some(only)), &fake.env);
        for key in only {
            assert_eq!(detail(&report, key).status, Status::Configured, "{key}");
        }
        let mcp = fake.mcp.to_string_lossy().into_owned();
        let read = |path: &Path| -> Value {
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
        };
        let opencode_path = fake.home.join(".config").join("opencode").join("opencode.json");
        let copilot_path = fake.home.join(".copilot").join("mcp-config.json");
        let antigravity_paths = [
            fake.home.join(".gemini").join("config").join("mcp_config.json"),
            fake.home.join(".gemini").join("antigravity-cli").join("mcp_config.json"),
        ];
        assert_eq!(
            read(&opencode_path)["mcp"]["agentpalace"]["command"],
            json!([mcp, "serve", "--stdio", "--mcp-profile", "memory"])
        );
        assert_eq!(
            read(&copilot_path)["mcpServers"]["agentpalace"]["args"],
            json!(["serve", "--stdio", "--mcp-profile", "memory"])
        );
        for path in &antigravity_paths {
            assert_eq!(
                read(path)["mcpServers"]["agentpalace"]["args"],
                json!(["serve", "--stdio", "--mcp-profile", "memory"])
            );
        }

        let mut all_paths = vec![opencode_path, copilot_path];
        all_paths.extend(antigravity_paths);
        let snapshot = |paths: &[PathBuf]| {
            paths.iter().map(|path| fs::read_to_string(path).unwrap()).collect::<Vec<_>>()
        };
        let before = snapshot(&all_paths);
        for profile in [McpProfile::Coordination, McpProfile::Full] {
            let rerun = run_setup_in(&options(&fake, false, profile, Some(only)), &fake.env);
            for key in only {
                assert_eq!(detail(&rerun, key).status, Status::AlreadyConfigured, "{key}");
            }
            assert_eq!(snapshot(&all_paths), before, "a rerun must keep the existing entry");
        }
    }

    #[test]
    fn legacy_launcher_migration_writes_the_profile() {
        let temp = tempfile::tempdir().unwrap();
        let memory = Launch::new("/bin/agentpalace", McpProfile::Memory);

        let path = temp.path().join("claude.json");
        fs::write(&path, r#"{"mcpServers":{"agentpalace":{"command":"/bin/agentpalace-mcp"}}}"#)
            .unwrap();
        let dry = migrate_json_launcher("claude", Some(path.clone()), &memory, true).unwrap();
        assert_eq!(
            dry.detail,
            "would migrate existing MCP launcher to `/bin/agentpalace serve --stdio --mcp-profile memory`"
        );
        migrate_json_launcher("claude", Some(path.clone()), &memory, false).unwrap();
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            doc["mcpServers"]["agentpalace"]["args"],
            json!(["serve", "--stdio", "--mcp-profile", "memory"])
        );

        let path = temp.path().join("config.toml");
        fs::write(&path, "[mcp_servers.agentpalace]\ncommand = '/bin/agentpalace-mcp'\n").unwrap();
        let dry = migrate_codex_at_path(path.clone(), &memory, true).unwrap();
        assert!(dry.detail.contains("--mcp-profile memory"), "{}", dry.detail);
        migrate_codex_at_path(path.clone(), &memory, false).unwrap();
        let doc = fs::read_to_string(&path).unwrap().parse::<toml_edit::DocumentMut>().unwrap();
        let args = doc["mcp_servers"]["agentpalace"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(args, ["serve", "--stdio", "--mcp-profile", "memory"]);
    }
}
