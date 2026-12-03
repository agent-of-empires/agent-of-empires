//! `aoe mcp` CLI: inspect the effective MCP server set (#1996) and manage AoE-owned servers.

use anyhow::{anyhow, bail, Result};
use clap::{Subcommand, ValueEnum};
use reqwest::Method;

use super::serve::{AuthMode, DaemonStatus, ServeLaunch, ServeUrl};
use crate::daemon::{
    McpPluginListStatus, McpPluginListing, McpToggleLayer, McpToggleList, McpToggleRow,
    McpToggleTarget, McpToggleWrite, ProjectResponse,
};
use crate::server::ip_discovery::IpKind;

use crate::session::mcp::mcp_model::{resolve_surface, McpProvenance, McpSurfaceView};
use crate::session::mcp::mcp_overrides::{
    self, classify_missing, McpServerInput, McpWriteError, SecretEntry,
};
use crate::session::mcp::project_mcp::{ProjectMcpServer, ProjectMcpTransport};

#[derive(Subcommand, Debug)]
pub enum McpCommands {
    /// List the merged effective MCP server set with provenance, plus any
    /// conflicts and servers kept after removal from a native config.
    ///
    /// Toggle state and plugin-served servers come from the local daemon. When it cannot
    /// answer, or `--daemon-url` names a remote one, the list prints without them and says
    /// why.
    List(McpListArgs),
    /// Add an AoE-owned MCP server to the global mcp.json.
    Add(McpAddArgs),
    /// Edit an AoE-owned MCP server. Secrets you do not mention keep their stored value.
    Edit(McpEditArgs),
    /// Remove an AoE-owned MCP server.
    Remove(McpRemoveArgs),
    /// Turn an MCP server on. Sets the global default unless `-p/--profile`, `--project` or
    /// `--session` names a narrower layer.
    ///
    /// Only `-p/--profile` on the command line selects the profile layer;
    /// `AGENT_OF_EMPIRES_PROFILE` never does. With `--project`, the profile names whose
    /// registered project is meant.
    Enable(McpToggleArgs),
    /// Turn an MCP server off. Sets the global default unless `-p/--profile`, `--project` or
    /// `--session` names a narrower layer.
    ///
    /// Only `-p/--profile` on the command line selects the profile layer;
    /// `AGENT_OF_EMPIRES_PROFILE` never does. With `--project`, the profile names whose
    /// registered project is meant.
    Disable(McpToggleArgs),
    /// Clear a server's toggle in one layer so it inherits from the wider layers. Clears the
    /// global default unless `-p/--profile`, `--project` or `--session` names a narrower layer.
    ///
    /// Only `-p/--profile` on the command line selects the profile layer;
    /// `AGENT_OF_EMPIRES_PROFILE` never does. With `--project`, the profile names whose
    /// registered project is meant.
    Reset(McpToggleArgs),
    /// Print an MCP client config for the running daemon's `/mcp` server, ready to paste into
    /// an agent's `mcpServers` (for example a Claude Code `.mcp.json`).
    Config,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum TransportArg {
    Stdio,
    Http,
    Sse,
}

fn parse_kv(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .ok_or_else(|| "expected KEY=VALUE".to_string())
}

#[derive(clap::Args, Debug)]
pub struct McpAddArgs {
    /// Server name (letters, digits, '.', '_', '-').
    pub name: String,

    #[arg(long, value_enum, default_value = "stdio")]
    pub transport: TransportArg,

    /// Executable to run (stdio only).
    #[arg(long)]
    pub command: Option<String>,

    /// Argument for the command; repeat for several (stdio only).
    #[arg(long = "arg", allow_hyphen_values = true)]
    pub args: Vec<String>,

    /// Environment variable as KEY=VALUE; repeatable (stdio only).
    #[arg(long, value_parser = parse_kv)]
    pub env: Vec<(String, String)>,

    /// Server URL (http and sse only).
    #[arg(long)]
    pub url: Option<String>,

    /// Request header as KEY=VALUE; repeatable (http and sse only).
    #[arg(long, value_parser = parse_kv)]
    pub header: Vec<(String, String)>,
}

#[derive(clap::Args, Debug)]
pub struct McpEditArgs {
    /// Name of the AoE-owned server to edit. Its transport cannot change; remove and add instead.
    pub name: String,

    /// Replace the executable (stdio only).
    #[arg(long)]
    pub command: Option<String>,

    /// Replace all arguments; repeat for several (stdio only).
    #[arg(long = "arg", allow_hyphen_values = true)]
    pub args: Vec<String>,

    /// Remove all arguments (stdio only).
    #[arg(long, conflicts_with = "args")]
    pub clear_args: bool,

    /// Set an environment variable as KEY=VALUE; repeatable (stdio only).
    #[arg(long, value_parser = parse_kv)]
    pub env: Vec<(String, String)>,

    /// Remove an environment variable by name; repeatable (stdio only).
    #[arg(long)]
    pub unset_env: Vec<String>,

    /// Replace the URL (http and sse only).
    #[arg(long)]
    pub url: Option<String>,

    /// Set a header as KEY=VALUE; repeatable (http and sse only).
    #[arg(long, value_parser = parse_kv)]
    pub header: Vec<(String, String)>,

    /// Remove a header by name; repeatable (http and sse only).
    #[arg(long)]
    pub unset_header: Vec<String>,
}

#[derive(clap::Args, Debug)]
pub struct McpRemoveArgs {
    /// Name of the AoE-owned server to remove.
    pub name: String,
}

#[derive(clap::Args, Debug)]
pub struct McpToggleArgs {
    /// Server name as `aoe mcp list` shows it, or `plugin:<plugin id>/<server name>` for a
    /// plugin-served server.
    pub key: String,

    /// Write the layer of this registered project, given by path or name.
    #[arg(long, value_name = "PATH_OR_NAME", conflicts_with = "session")]
    pub project: Option<String>,

    /// Write the layer of this session.
    #[arg(long, value_name = "ID")]
    pub session: Option<String>,
}

#[derive(clap::Args, Debug)]
pub struct McpListArgs {
    /// Agent whose effective set to resolve. Defaults to the configured default
    /// tool. MCP forwarding is per-agent because the agent-native layer differs.
    #[arg(long)]
    pub agent: Option<String>,

    /// Output machine-readable JSON instead of a table.
    #[arg(long)]
    pub json: bool,
}

pub async fn run(profile: &str, profile_explicit: bool, command: McpCommands) -> Result<()> {
    match command {
        McpCommands::List(args) => list(profile, profile_explicit, args).await,
        McpCommands::Add(args) => add(profile, args),
        McpCommands::Edit(args) => edit(profile, args),
        McpCommands::Remove(args) => remove(profile, args),
        McpCommands::Enable(args) => toggle(profile, profile_explicit, args, Some(true)).await,
        McpCommands::Disable(args) => toggle(profile, profile_explicit, args, Some(false)).await,
        McpCommands::Reset(args) => toggle(profile, profile_explicit, args, None).await,
        McpCommands::Config => config(profile).await,
    }
}

fn remote_daemon(url: Option<&str>) -> Option<String> {
    let url = url?;
    let parsed = reqwest::Url::parse(url);
    let local = parsed.as_ref().is_ok_and(crate::daemon::is_loopback_url);
    (!local).then(|| match parsed {
        Ok(parsed) => parsed
            .host_str()
            .map(|host| match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            })
            .unwrap_or_else(|| "an unparsable address".to_string()),
        Err(_) => "an unparsable address".to_string(),
    })
}

fn toggle_request(
    profile: &str,
    profile_explicit: bool,
    args: McpToggleArgs,
    enabled: Option<bool>,
) -> Result<(McpToggleTarget, McpToggleWrite)> {
    let target = match (profile_explicit, &args.project, &args.session) {
        (_, Some(_), None) => McpToggleTarget::Project,
        (false, None, None) => McpToggleTarget::Global,
        (true, None, None) => McpToggleTarget::Profile,
        (false, None, Some(_)) => McpToggleTarget::Session,
        _ => bail!("--session takes no --profile: a session id names one session"),
    };
    let profile = (target != McpToggleTarget::Session && target != McpToggleTarget::Global)
        .then(|| profile.to_string())
        .filter(|p| !p.is_empty());
    Ok((
        target,
        McpToggleWrite {
            key: args.key,
            enabled,
            profile,
            project: args.project,
            session: args.session,
        },
    ))
}

fn percent(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[derive(Clone, Copy, PartialEq)]
enum ProjectInput {
    PathOrName,
    PathOnly,
}

fn unique_project(candidates: Vec<&ProjectResponse>, wanted: &str) -> Result<Option<String>> {
    let mut paths: Vec<&str> = candidates.iter().map(|p| p.path.as_str()).collect();
    paths.sort_unstable();
    paths.dedup();
    match paths.as_slice() {
        [] => Ok(None),
        [path] => Ok(Some((*path).to_string())),
        _ => bail!(
            "\"{wanted}\" matches more than one project ({})",
            paths.join(", ")
        ),
    }
}

fn match_project(
    projects: &[ProjectResponse],
    wanted: &str,
    input: ProjectInput,
) -> Result<Option<String>> {
    let exact = projects
        .iter()
        .filter(|p| p.path == wanted || (input == ProjectInput::PathOrName && p.name == wanted))
        .collect();
    if let Some(path) = unique_project(exact, wanted)? {
        return Ok(Some(path));
    }
    let canonical = |path: &str| {
        let path = std::path::Path::new(path);
        std::fs::canonicalize(path)
            .or_else(|_| std::path::absolute(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let target = canonical(wanted);
    unique_project(
        projects
            .iter()
            .filter(|p| canonical(&p.path) == target)
            .collect(),
        wanted,
    )
}

async fn registered_project(
    client: &crate::acp::client::HttpClient,
    profile: Option<&str>,
    wanted: &str,
    input: ProjectInput,
) -> Result<Option<String>> {
    let path = match profile {
        Some(profile) => format!("/api/projects?profile={}", percent(profile)),
        None => "/api/projects".to_string(),
    };
    let projects: Vec<ProjectResponse> =
        serde_json::from_value(client.mutate(Method::GET, &path, None).await?)?;
    match_project(&projects, wanted, input)
}

async fn toggle(
    profile: &str,
    profile_explicit: bool,
    args: McpToggleArgs,
    enabled: Option<bool>,
) -> Result<()> {
    let (target, mut write) = toggle_request(profile, profile_explicit, args, enabled)?;
    let client = crate::acp::client::HttpClient::new(
        crate::acp::client::daemon_manager::require_config_daemon().await?,
    )?;
    if let Some(wanted) = write.project.take() {
        let path = registered_project(
            &client,
            write.profile.as_deref(),
            &wanted,
            ProjectInput::PathOrName,
        )
        .await?
        .ok_or_else(|| anyhow!("no project is registered at or named \"{wanted}\""))?;
        write.project = Some(path);
    }
    let scope = match (target, &write) {
        (McpToggleTarget::Global, _) => "globally".to_string(),
        (McpToggleTarget::Profile, w) => {
            format!("for profile {}", w.profile.as_deref().unwrap_or_default())
        }
        (McpToggleTarget::Project, w) => {
            format!("for project {}", w.project.as_deref().unwrap_or_default())
        }
        (McpToggleTarget::Session, w) => {
            format!("for session {}", w.session.as_deref().unwrap_or_default())
        }
    };
    let verb = match enabled {
        Some(true) => "enable",
        Some(false) => "disable",
        None => "reset",
    };
    client
        .mutate(
            Method::PUT,
            &format!("/api/mcp/toggles/{}", target.as_str()),
            Some(serde_json::to_value(&write)?),
        )
        .await
        .map_err(|e| anyhow!("could not {verb} {} {scope}: {e}", write.key))?;
    match enabled {
        Some(on) => println!("{} is now {} {scope}", write.key, on_off(on)),
        None => println!("{} now inherits {scope}", write.key),
    }
    Ok(())
}

fn on_off(enabled: bool) -> &'static str {
    if enabled {
        "on"
    } else {
        "off"
    }
}

fn layer_name(layer: McpToggleLayer) -> &'static str {
    match layer {
        McpToggleLayer::Session => "session",
        McpToggleLayer::Project => "project",
        McpToggleLayer::Profile => "profile",
        McpToggleLayer::Global => "global",
        McpToggleLayer::Default => "default",
    }
}

fn row_state(row: &McpToggleRow) -> String {
    let mut state = match row.decided_by {
        McpToggleLayer::Default => format!("{} by default", on_off(row.enabled)),
        layer => format!("{} (set in {})", on_off(row.enabled), layer_name(layer)),
    };
    let note = match (row.unknown, row.plugin_status) {
        (_, Some(McpPluginListStatus::NoAnswer)) => Some("no answer from plugin"),
        (_, Some(McpPluginListStatus::NotRunning)) => Some("plugin not running"),
        (true, _) => Some("unknown server"),
        (false, _) => None,
    };
    if let Some(note) = note {
        state.push_str(", ");
        state.push_str(note);
    }
    state
}

fn plugin_note(status: McpPluginListStatus) -> Option<&'static str> {
    match status {
        McpPluginListStatus::Offered => None,
        McpPluginListStatus::NoAnswer => Some("no answer from plugin"),
        McpPluginListStatus::NotRunning => Some("plugin not running"),
    }
}

fn list_json(
    agent: &str,
    view: &McpSurfaceView,
    toggles: Result<&McpToggleList, &str>,
) -> serde_json::Value {
    let conflicts: Vec<_> = view
        .conflicts
        .iter()
        .map(|c| {
            serde_json::json!({
                "name": c.current.name,
                "agent": c.agent,
                "previous": c.previous.redacted_summary(),
                "current": c.current.redacted_summary(),
            })
        })
        .collect();
    serde_json::json!({
        "agent": agent,
        "effective": view.effective.iter().map(|s| s.redacted()).collect::<Vec<_>>(),
        "keptOnRemoval": view.kept_on_removal.iter().map(|s| s.redacted()).collect::<Vec<_>>(),
        "disabled": view.disabled.iter().map(|s| s.redacted()).collect::<Vec<_>>(),
        "toggles": toggles.ok().map(|list| &list.rows),
        "plugins": toggles.ok().map(|list| &list.plugins),
        "togglesError": toggles.err(),
        "layersUnreadable": toggles.ok().is_some_and(|list| list.layers_unreadable),
        "conflicts": conflicts,
        "driftPaused": view.drift_paused,
    })
}

fn list_table(agent: &str, view: &McpSurfaceView, toggles: Result<&McpToggleList, &str>) -> String {
    use std::fmt::Write;
    let rows: &[McpToggleRow] = toggles.map_or(&[], |list| &list.rows);
    let plugins: &[McpPluginListing] = toggles.map_or(&[], |list| &list.plugins);
    let row_for = |name: &str| {
        rows.iter()
            .find(|row| row.plugin_id.is_none() && !row.builtin && !row.unknown && row.key == name)
    };
    let mut out = format!("MCP servers for agent `{agent}`:\n\n");
    if let Err(error) = toggles {
        let _ = writeln!(out, "  (toggle state unavailable: {error})\n");
    }
    if toggles.is_ok_and(|list| list.layers_unreadable) {
        out.push_str(
            "  (a toggle layer could not be read: servers without an explicit choice stay off)\n\n",
        );
    }
    if view.effective.is_empty() {
        out.push_str("  (no servers forwarded)\n");
    }
    for s in &view.effective {
        let r = s.redacted();
        let _ = write!(
            out,
            "  {}  [{}]  {}",
            r.name,
            r.provenance,
            transport_detail(&r)
        );
        if !r.shadowed.is_empty() {
            let _ = write!(out, "  (shadows {})", r.shadowed.join(", "));
        }
        let state = match row_for(&r.name) {
            _ if toggles.is_err() => None,
            Some(row) if row.enabled => Some(row_state(row)),
            Some(row) => match row.shadowed_by.as_deref().or_else(|| {
                matches!(
                    s.provenance,
                    McpProvenance::ProjectLocal | McpProvenance::AgentNative { .. }
                )
                .then_some(r.provenance.as_str())
            }) {
                Some(supplier) => Some(format!(
                    "off here (set in {}), same name still comes from {supplier}",
                    layer_name(row.decided_by),
                )),
                None => Some(row_state(row)),
            },
            None => Some("on, not toggleable".to_string()),
        };
        match state {
            Some(state) => {
                let _ = writeln!(out, "  {state}");
            }
            None => out.push('\n'),
        }
    }

    if !view.kept_on_removal.is_empty() {
        out.push_str(
            "\nKept after removal from the native config (not forwarded; keep or drop):\n",
        );
        for s in &view.kept_on_removal {
            let r = s.redacted();
            let _ = writeln!(out, "  {}  {}", r.name, transport_detail(&r));
        }
    }

    let disabled: Vec<_> = view
        .disabled
        .iter()
        .filter(|s| !row_for(&s.def.name).is_some_and(|row| row.shadowed_by.is_some()))
        .filter(|s| !view.effective.iter().any(|e| e.def.name == s.def.name))
        .collect();
    let builtin_off: Vec<_> = rows
        .iter()
        .filter(|row| row.builtin && !row.enabled)
        .collect();
    if !disabled.is_empty() || !builtin_off.is_empty() {
        out.push_str("\nSwitched off by an MCP toggle (not forwarded):\n");
        for row in builtin_off {
            let _ = writeln!(out, "  {}  [built-in]  {}", row.key, row_state(row));
        }
        for s in disabled {
            let r = s.redacted();
            let state = row_for(&r.name).map_or_else(|| "off".to_string(), row_state);
            let _ = writeln!(
                out,
                "  {}  [{}]  {}  {state}",
                r.name,
                r.provenance,
                transport_detail(&r)
            );
        }
    }

    let builtin_rows: Vec<_> = rows.iter().filter(|row| row.builtin).collect();
    if !builtin_rows.is_empty() {
        out.push_str("\nBuilt-in servers:\n");
        for row in builtin_rows {
            let _ = writeln!(out, "  {}  [built-in]  {}", row.key, row_state(row));
        }
    }

    let plugin_rows: Vec<_> = rows
        .iter()
        .filter(|row| row.plugin_id.is_some() && !row.unknown)
        .collect();
    if !plugin_rows.is_empty() {
        out.push_str("\nPlugin-served servers:\n");
        for row in plugin_rows {
            let _ = writeln!(out, "  {}  {}", row.key, row_state(row));
        }
    }

    let silent: Vec<_> = plugins
        .iter()
        .filter(|p| {
            !rows
                .iter()
                .any(|row| row.plugin_id.as_deref() == Some(&p.plugin_id))
        })
        .filter_map(|p| plugin_note(p.status).map(|note| (&p.plugin_id, note)))
        .collect();
    if !silent.is_empty() {
        out.push_str("\nPlugins that listed no servers:\n");
        for (plugin_id, note) in silent {
            let _ = writeln!(out, "  {plugin_id}  {note}");
        }
    }

    let unknown: Vec<_> = rows.iter().filter(|row| row.unknown).collect();
    if !unknown.is_empty() {
        out.push_str("\nToggles matching no current server (kept until reset):\n");
        for row in unknown {
            let _ = writeln!(out, "  {}  {}", row.key, row_state(row));
        }
    }

    if !view.conflicts.is_empty() {
        out.push_str("\nConflicts (native config changed since AoE last saw it):\n");
        for c in &view.conflicts {
            let _ = writeln!(out, "  {}", c.current.name);
            let _ = writeln!(out, "    AoE:    {}", c.previous.redacted_summary());
            let _ = writeln!(out, "    native: {}", c.current.redacted_summary());
        }
    }

    if view.drift_paused {
        let _ = writeln!(
            out,
            "\nNote: drift detection is paused for `{agent}` because its native MCP \
             config has a malformed entry."
        );
    }
    out
}

fn default_agent(profile: &str) -> String {
    crate::session::config::profile_config::resolve_config_or_warn(profile)
        .session
        .default_tool
        .unwrap_or_else(|| "claude".to_string())
}

/// Turns a write failure into the CLI error, saying "read-only" when another layer owns the name.
fn write_failure(error: McpWriteError, profile: &str) -> anyhow::Error {
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let profile_opt = (!profile.is_empty()).then_some(profile);
    match classify_missing(error, &default_agent(profile), profile_opt, &cwd) {
        McpWriteError::Io(e) => e,
        McpWriteError::Exists(name) => {
            anyhow::anyhow!(
                "an AoE-owned server named \"{name}\" already exists; use `aoe mcp edit`"
            )
        }
        McpWriteError::Invalid(m) | McpWriteError::NotFound(m) | McpWriteError::ReadOnly(m) => {
            anyhow::anyhow!(m)
        }
    }
}

fn secrets(pairs: Vec<(String, String)>) -> Vec<SecretEntry> {
    pairs
        .into_iter()
        .map(|(name, value)| SecretEntry {
            name,
            value: Some(value),
        })
        .collect()
}

fn reject_flags(transport: &str, flags: &[(&str, bool)]) -> Result<()> {
    if let Some((flag, _)) = flags.iter().find(|(_, given)| *given) {
        bail!("{flag} does not apply to a {transport} server");
    }
    Ok(())
}

fn add(profile: &str, args: McpAddArgs) -> Result<()> {
    let input = match args.transport {
        TransportArg::Stdio => {
            reject_flags(
                "stdio",
                &[
                    ("--url", args.url.is_some()),
                    ("--header", !args.header.is_empty()),
                ],
            )?;
            let Some(command) = args.command else {
                bail!("--command is required for a stdio server");
            };
            McpServerInput::Stdio {
                command,
                args: args.args,
                env: secrets(args.env),
            }
        }
        TransportArg::Http | TransportArg::Sse => {
            reject_flags(
                "http/sse",
                &[
                    ("--command", args.command.is_some()),
                    ("--arg", !args.args.is_empty()),
                    ("--env", !args.env.is_empty()),
                ],
            )?;
            let Some(url) = args.url else {
                bail!("--url is required for an http or sse server");
            };
            let headers = secrets(args.header);
            if matches!(args.transport, TransportArg::Http) {
                McpServerInput::Http { url, headers }
            } else {
                McpServerInput::Sse { url, headers }
            }
        }
    };
    let server = mcp_overrides::create_global_server(&args.name, &input)
        .map_err(|e| write_failure(e, profile))?;
    println!("Added {}", server.redacted_summary());
    Ok(())
}

/// Names of `stored` minus `unset` and `set`, then `set`: kept secrets carry no value so the
/// model keeps what is stored.
fn merged_secrets(
    stored: &std::collections::BTreeMap<String, String>,
    unset: &[String],
    set: Vec<(String, String)>,
) -> Vec<SecretEntry> {
    let kept: Vec<_> = stored
        .keys()
        .filter(|k| !unset.contains(k) && !set.iter().any(|(n, _)| n == *k))
        .map(|name| SecretEntry {
            name: name.clone(),
            value: None,
        })
        .collect();
    kept.into_iter().chain(secrets(set)).collect()
}

fn edit(profile: &str, args: McpEditArgs) -> Result<()> {
    let server = mcp_overrides::update_global_server_with(&args.name, |stored| {
        let stored = stored.ok_or_else(|| {
            McpWriteError::Invalid(format!("\"{}\" in global mcp.json is malformed", args.name))
        })?;
        edit_input(stored, &args).map_err(|e| McpWriteError::Invalid(e.to_string()))
    })
    .map_err(|e| write_failure(e, profile))?;
    println!("Updated {}", server.redacted_summary());
    Ok(())
}

/// The edited definition: unset flags keep the stored value, secrets merge by name.
fn edit_input(stored: &ProjectMcpServer, args: &McpEditArgs) -> Result<McpServerInput> {
    let is_http = stored.kind() == "http";
    Ok(match stored.transport.clone() {
        ProjectMcpTransport::Stdio {
            command,
            args: old_args,
            env,
        } => {
            reject_flags(
                "stdio",
                &[
                    ("--url", args.url.is_some()),
                    ("--header", !args.header.is_empty()),
                    ("--unset-header", !args.unset_header.is_empty()),
                ],
            )?;
            McpServerInput::Stdio {
                command: args.command.clone().unwrap_or(command),
                args: if args.clear_args {
                    Vec::new()
                } else if args.args.is_empty() {
                    old_args
                } else {
                    args.args.clone()
                },
                env: merged_secrets(&env, &args.unset_env, args.env.clone()),
            }
        }
        ProjectMcpTransport::Http { url, headers } | ProjectMcpTransport::Sse { url, headers } => {
            reject_flags(
                "http/sse",
                &[
                    ("--command", args.command.is_some()),
                    ("--arg", !args.args.is_empty()),
                    ("--clear-args", args.clear_args),
                    ("--env", !args.env.is_empty()),
                    ("--unset-env", !args.unset_env.is_empty()),
                ],
            )?;
            let url = args.url.clone().unwrap_or(url);
            let headers = merged_secrets(&headers, &args.unset_header, args.header.clone());
            if is_http {
                McpServerInput::Http { url, headers }
            } else {
                McpServerInput::Sse { url, headers }
            }
        }
    })
}

fn remove(profile: &str, args: McpRemoveArgs) -> Result<()> {
    mcp_overrides::delete_global_server(&args.name).map_err(|e| write_failure(e, profile))?;
    println!("Removed {}", args.name);
    Ok(())
}

async fn list(profile: &str, profile_explicit: bool, args: McpListArgs) -> Result<()> {
    let profile = crate::session::config::effective_profile(profile);
    let agent = args.agent.unwrap_or_else(|| default_agent(&profile));
    let cwd = std::env::current_dir()?;

    let view = resolve_surface(&agent, Some(&profile), &cwd, Some(&cwd));

    let queried_profile = queried_profile(&profile, profile_explicit);
    let toggles = toggle_rows(&agent, queried_profile.as_deref(), &cwd)
        .await
        .map_err(|e| format!("{e:#}"));
    let toggles = toggles.as_ref().map_err(String::as_str);

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&list_json(&agent, &view, toggles))?
        );
    } else {
        print!("{}", list_table(&agent, &view, toggles));
    }
    Ok(())
}

fn queried_profile(profile: &str, explicit: bool) -> Option<String> {
    let known = explicit
        || crate::session::list_profiles()
            .map(|listed| listed.iter().any(|name| name == profile))
            .unwrap_or(true);
    known.then(|| profile.to_string())
}

fn toggle_query(agent: &str, profile: Option<&str>, project: Option<&str>) -> String {
    let mut query = format!("/api/mcp/toggles?agent={}", percent(agent));
    if let Some(profile) = profile {
        query.push_str(&format!("&profile={}", percent(profile)));
    }
    if let Some(project) = project {
        query.push_str(&format!("&project={}", percent(project)));
    }
    query
}

async fn toggle_rows(
    agent: &str,
    profile: Option<&str>,
    cwd: &std::path::Path,
) -> Result<McpToggleList> {
    let configured = crate::acp::client::discovery::discover_env().map(|e| e.base_url);
    if let Some(url) = remote_daemon(configured.as_deref()) {
        bail!("the daemon at {url} is remote, and this list reads this host's files");
    }
    let client = crate::acp::client::HttpClient::new(
        crate::acp::client::daemon_manager::require_config_daemon().await?,
    )?;
    let project = match profile {
        Some(profile) => {
            registered_project(
                &client,
                Some(profile),
                &cwd.to_string_lossy(),
                ProjectInput::PathOnly,
            )
            .await?
        }
        None => None,
    };
    let query = toggle_query(agent, profile, project.as_deref());
    Ok(serde_json::from_value(
        client.mutate(Method::GET, &query, None).await?,
    )?)
}

fn transport_detail(r: &crate::session::mcp::mcp_model::RedactedMcpServer) -> String {
    let mut s = match (&r.command, &r.url) {
        (Some(command), _) => {
            let mut d = format!("{} ({})", command, r.transport);
            if !r.args.is_empty() {
                d.push(' ');
                d.push_str(&r.args.join(" "));
            }
            d
        }
        (None, Some(url)) => format!("{} ({})", url, r.transport),
        (None, None) => r.transport.to_string(),
    };
    if !r.env_names.is_empty() {
        s.push_str(&format!("  [env: {}]", r.env_names.join(", ")));
    }
    if !r.header_names.is_empty() {
        s.push_str(&format!("  [headers: {}]", r.header_names.join(", ")));
    }
    s
}

/// Server name used in the printed `mcpServers` entry.
const CLIENT_ENTRY_NAME: &str = "aoe";

/// How long `aoe mcp config` waits for the daemon to answer its `/mcp` probe.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

async fn config(profile: &str) -> Result<()> {
    let pid = match super::serve::daemon_status() {
        DaemonStatus::Verified(pid) => pid,
        DaemonStatus::Absent => bail!(
            "No aoe serve daemon is running, so there is no /mcp server to connect to.\n\
             Start one with: aoe serve --daemon"
        ),
        DaemonStatus::Unverified => bail!(
            "Could not confirm that the aoe serve daemon is running: its pid file is unreadable \
             or the process check failed.\n\
             Check it with: aoe serve --status"
        ),
    };
    if let Some(launch) = super::serve::running_launch(pid) {
        if let Some(reason) = unsupported_auth(&launch) {
            bail!("{reason}");
        }
    }
    let entry = client_entry(&super::serve::read_serve_urls())?;
    let configured = crate::session::config::profile_config::resolve_config_or_warn(profile)
        .mcp
        .enabled;
    match probe_mcp(&entry).await {
        RouteProbe::Rejected(status) => bail!(rejected_message(&entry, status)),
        RouteProbe::PlaintextRefused => bail!(plaintext_refused_message(&entry)),
        probe => {
            if let Some(notice) = route_notice(&probe, configured) {
                eprintln!("{notice}");
            }
        }
    }
    println!("{}", serde_json::to_string_pretty(&entry.to_json())?);
    Ok(())
}

/// The URL and credential an MCP client uses to reach the daemon's `/mcp` route.
#[derive(Debug, PartialEq)]
struct ClientEntry {
    url: String,
    token: Option<String>,
}

impl ClientEntry {
    /// The `mcpServers` object printed for the client.
    fn to_json(&self) -> serde_json::Value {
        let mut server = serde_json::json!({ "type": "http", "url": self.url });
        if let Some(token) = &self.token {
            server["headers"] = serde_json::json!({ "Authorization": format!("Bearer {token}") });
        }
        serde_json::json!({ "mcpServers": { CLIENT_ENTRY_NAME: server } })
    }
}

/// The entry for the daemon advertised in `serve.url`. Prefers the loopback URL, which a remote
/// daemon lists second, because outside agents run on the daemon's host.
fn client_entry(urls: &[ServeUrl]) -> Result<ClientEntry> {
    let Some(chosen) = urls
        .iter()
        .find(|u| u.label.as_deref() == Some(IpKind::Loopback.label()))
        .or_else(|| urls.first())
    else {
        bail!("Daemon is running but the URL file is empty or missing.");
    };
    let base = reqwest::Url::parse(&chosen.url)
        .map_err(|e| anyhow::anyhow!("Daemon URL is not valid: {e}"))?;
    // `join` with an absolute path drops the query, so the token never lands in the URL.
    let url = base.join("/mcp")?.to_string();
    let token = super::url::extract_token(&chosen.url).map(str::to_owned);
    Ok(ClientEntry { url, token })
}

/// Why this daemon has no MCP client entry the command can print.
///
/// A passphrase wall covers every TCP caller, including loopback, and `/mcp`
/// takes that login only as a browser session cookie. A core-only daemon has
/// no TCP listener.
fn unsupported_auth(launch: &ServeLaunch) -> Option<String> {
    if launch.core_only {
        return Some(
            "The running daemon is core-only and does not listen on TCP, so it has no /mcp URL.\n\
             Start a dashboard daemon with: aoe serve --daemon"
                .into(),
        );
    }
    if !matches!(launch.auth_mode, AuthMode::Passphrase) && !launch.has_passphrase {
        return None;
    }
    let mode = if matches!(launch.auth_mode, AuthMode::Passphrase) {
        "--auth passphrase"
    } else if launch.remote {
        "--remote, which keeps a passphrase login session on top of its token"
    } else {
        "a passphrase login session on top of its token"
    };
    Some(format!(
        "The running daemon uses {mode}. /mcp accepts that login only as an aoe_session \
         cookie, not a bearer token, and the wall covers loopback callers too.\n\
         aoe mcp config cannot print a working entry for this mode. Restart the daemon with \
         --auth token and without --passphrase to give MCP clients a bearer token. A remote \
         daemon cannot drop its passphrase."
    ))
}

/// What the running daemon said about `/mcp` when probed with the printed entry.
#[derive(Debug, Clone, Copy, PartialEq)]
enum RouteProbe {
    /// The route exists and accepted the credential.
    Served,
    /// The daemon has no `/mcp` route: it started with `mcp.enabled` off.
    Absent,
    /// The daemon refused the credential the entry carries.
    Rejected(reqwest::StatusCode),
    /// The daemon answered 426: plain HTTP from a non-loopback peer, refused before auth
    /// because the daemon runs without `--dangerously-allow-plaintext-remote`.
    PlaintextRefused,
    /// The daemon's auth rate limiter answered 429 before checking the credential or routing
    /// the request, so the reply says nothing about whether `/mcp` exists.
    RateLimited,
    /// The probe could not confirm the route, including transport errors, redirects and 5xx.
    Unverified,
}

impl RouteProbe {
    fn from_status(status: reqwest::StatusCode) -> Self {
        use reqwest::StatusCode;
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Self::Rejected(status),
            // The plaintext gate runs before auth and routing, so every request gets the same.
            StatusCode::UPGRADE_REQUIRED => Self::PlaintextRefused,
            // Auth middleware rate-limits before route dispatch, even for an absent route.
            StatusCode::TOO_MANY_REQUESTS => Self::RateLimited,
            // Without the route, a `web` build's GET-only dashboard fallback answers 405.
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => Self::Absent,
            _ if status.is_server_error() || status.is_redirection() => Self::Unverified,
            _ => Self::Served,
        }
    }
}

/// POST a JSON-RPC `ping` to `/mcp` with the entry's credential. The server is stateless, so
/// the probe leaves nothing behind on the daemon.
async fn probe_mcp(entry: &ClientEntry) -> RouteProbe {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PROBE_TIMEOUT)
        .build()
    else {
        return RouteProbe::Unverified;
    };
    let mut req = client
        .post(&entry.url)
        .header("accept", "application/json, text/event-stream")
        .json(&serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }));
    if let Some(token) = &entry.token {
        req = req.bearer_auth(token);
    }
    match req.send().await {
        Ok(resp) => RouteProbe::from_status(resp.status()),
        Err(_) => RouteProbe::Unverified,
    }
}

/// The stderr note for a probe result, given the `mcp.enabled` value in `config.toml`.
/// The daemon reads that setting only at startup, so the two can disagree until a restart.
fn route_notice(probe: &RouteProbe, configured: bool) -> Option<String> {
    match (probe, configured) {
        (RouteProbe::Served, true)
        | (RouteProbe::Rejected(_), _)
        | (RouteProbe::PlaintextRefused, _) => None,
        (RouteProbe::Served, false) => Some(
            "note: the running daemon serves /mcp, but config.toml now turns mcp.enabled \
             off, so the route goes away at the next daemon restart."
                .into(),
        ),
        (RouteProbe::Absent, true) => Some(
            "warning: the running daemon does not serve /mcp. It started before \
             mcp.enabled was turned on, and reads the setting only at startup.\n\
             Apply it with: aoe serve --restart"
                .into(),
        ),
        (RouteProbe::Absent, false) => Some(
            "warning: the running daemon does not serve /mcp because mcp.enabled is off.\n\
             Turn it on in Settings or set `[mcp] enabled = true` in config.toml, then \
             run: aoe serve --restart"
                .into(),
        ),
        (RouteProbe::RateLimited, configured) => Some(format!(
            "warning: the daemon is rate-limiting authentication from this address after \
             repeated failed attempts, so this command could not confirm it serves /mcp. \
             config.toml has mcp.enabled {}, which the daemon applies only at startup.\n\
             Wait for the lockout to clear (up to 15 minutes), then run aoe mcp config again.",
            if configured { "on" } else { "off" }
        )),
        (RouteProbe::Unverified, configured) => Some(format!(
            "warning: could not confirm that the daemon serves /mcp. config.toml has \
             mcp.enabled {}, which the daemon applies only at startup.",
            if configured { "on" } else { "off" }
        )),
    }
}

/// The error for a daemon that refused the entry's plain HTTP URL with 426.
fn plaintext_refused_message(entry: &ClientEntry) -> String {
    format!(
        "The daemon answered {} with 426 tls_required: it refuses plain HTTP from a \
         non-loopback address, and serve.url lists no loopback URL for this command to use.\n\
         Restart the daemon on a loopback bind, or add --dangerously-allow-plaintext-remote \
         to its LAN or Tailscale bind.",
        entry.url
    )
}

/// The error for a daemon that refused the entry's credential on `/mcp`.
fn rejected_message(entry: &ClientEntry, status: reqwest::StatusCode) -> String {
    let cause = if entry.token.is_some() {
        "the daemon token in serve.url was not accepted; it may have just rotated, or the \
         daemon may require a passphrase login session. Run aoe mcp config again after \
         checking its auth mode"
    } else {
        "serve.url carries no token, and the daemon requires a credential this command cannot \
         provide, such as a passphrase login session"
    };
    format!(
        "The daemon answered /mcp with {status}: {cause}.\n\
         Check its auth mode with: aoe serve --status"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::mcp::mcp_model::ResolvedMcpServer;

    fn stored(args: &[&str]) -> ProjectMcpServer {
        ProjectMcpServer {
            name: "fs".into(),
            transport: ProjectMcpTransport::Stdio {
                command: "mcp-fs".into(),
                args: args.iter().map(ToString::to_string).collect(),
                env: Default::default(),
            },
        }
    }

    fn edit_args(argv: &[&str]) -> McpEditArgs {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            edit: McpEditArgs,
        }
        Wrap::try_parse_from(
            std::iter::once("t")
                .chain(["fs"])
                .chain(argv.iter().copied()),
        )
        .unwrap()
        .edit
    }

    fn stdio_args(input: McpServerInput) -> Vec<String> {
        match input {
            McpServerInput::Stdio { args, .. } => args,
            _ => panic!("stdio"),
        }
    }

    fn toggle_request_from(argv: &[&str]) -> Result<(McpToggleTarget, McpToggleWrite)> {
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from(argv)?;
        let explicit = cli.profile.is_some();
        let profile = cli.profile.unwrap_or_default();
        let Some(crate::cli::Commands::Mcp { command }) = cli.command else {
            panic!("not an mcp command: {argv:?}");
        };
        let (args, enabled) = match command {
            McpCommands::Enable(args) => (args, Some(true)),
            McpCommands::Disable(args) => (args, Some(false)),
            McpCommands::Reset(args) => (args, None),
            other => panic!("not a toggle command: {other:?}"),
        };
        toggle_request(&profile, explicit, args, enabled)
    }

    #[test]
    fn toggle_commands_write_one_layer() {
        for argv in [
            &[
                "aoe",
                "mcp",
                "disable",
                "docs",
                "--project",
                ".",
                "--session",
                "s1",
            ][..],
            &[
                "aoe",
                "mcp",
                "enable",
                "docs",
                "--profile",
                "work",
                "--session",
                "s1",
            ],
            &[
                "aoe",
                "-p",
                "work",
                "mcp",
                "reset",
                "docs",
                "--session",
                "s1",
            ],
        ] {
            assert!(toggle_request_from(argv).is_err(), "{argv:?}");
        }

        let (target, write) = toggle_request_from(&["aoe", "mcp", "disable", "docs"]).unwrap();
        assert_eq!(target, McpToggleTarget::Global);
        assert_eq!(
            serde_json::to_value(&write).unwrap(),
            serde_json::json!({ "key": "docs", "enabled": false })
        );

        let (target, write) =
            toggle_request_from(&["aoe", "mcp", "reset", "docs", "--session", "s1"]).unwrap();
        assert_eq!(target, McpToggleTarget::Session);
        assert_eq!(
            serde_json::to_value(&write).unwrap(),
            serde_json::json!({ "key": "docs", "enabled": null, "session": "s1" })
        );

        let (target, write) =
            toggle_request_from(&["aoe", "mcp", "enable", "plugin:acme.a/x", "-p", "work"])
                .unwrap();
        assert_eq!(target, McpToggleTarget::Profile);
        assert_eq!(
            serde_json::to_value(&write).unwrap(),
            serde_json::json!({ "key": "plugin:acme.a/x", "enabled": true, "profile": "work" })
        );

        let (target, write) =
            toggle_request_from(&["aoe", "mcp", "disable", "docs", "--project", "api"]).unwrap();
        assert_eq!(target, McpToggleTarget::Project);
        assert_eq!(
            serde_json::to_value(&write).unwrap(),
            serde_json::json!({ "key": "docs", "enabled": false, "project": "api" })
        );

        let (target, write) = toggle_request_from(&[
            "aoe",
            "mcp",
            "reset",
            "docs",
            "--profile",
            "work",
            "--project",
            "api",
        ])
        .unwrap();
        assert_eq!(target, McpToggleTarget::Project);
        assert_eq!(
            serde_json::to_value(&write).unwrap(),
            serde_json::json!({ "key": "docs", "enabled": null, "profile": "work", "project": "api" })
        );
    }

    #[test]
    fn an_environment_profile_never_selects_the_layer() {
        let args = |project: Option<&str>, session: Option<&str>| McpToggleArgs {
            key: "docs".into(),
            project: project.map(Into::into),
            session: session.map(Into::into),
        };
        let request = |args| {
            let (target, write) = toggle_request("work", false, args, Some(false)).unwrap();
            (target, serde_json::to_value(&write).unwrap())
        };
        assert_eq!(
            request(args(None, None)),
            (
                McpToggleTarget::Global,
                serde_json::json!({ "key": "docs", "enabled": false })
            )
        );
        assert_eq!(
            request(args(Some("api"), None)),
            (
                McpToggleTarget::Project,
                serde_json::json!({ "key": "docs", "enabled": false, "profile": "work", "project": "api" })
            )
        );
        assert_eq!(
            request(args(None, Some("s1"))),
            (
                McpToggleTarget::Session,
                serde_json::json!({ "key": "docs", "enabled": false, "session": "s1" })
            )
        );
    }

    #[test]
    fn only_a_loopback_daemon_url_is_local() {
        for (url, remote) in [
            (None, false),
            (Some("http://127.0.0.1:8080"), false),
            (Some("http://localhost:8080"), false),
            (Some("https://aoe.example.test"), true),
            (Some("http://192.168.1.5:8080"), true),
        ] {
            assert_eq!(remote_daemon(url).is_some(), remote, "{url:?}");
        }
    }

    #[test]
    fn a_remote_daemon_url_is_named_without_its_credentials() {
        assert_eq!(
            remote_daemon(Some(
                "https://user:hunter2@aoe.example.test:8443/x?token=abc"
            )),
            Some("https://aoe.example.test:8443".to_string())
        );
        assert_eq!(
            remote_daemon(Some("http://192.168.1.5/path")),
            Some("http://192.168.1.5".to_string())
        );
        assert_eq!(
            remote_daemon(Some("not a url")),
            Some("an unparsable address".to_string())
        );
    }

    #[test]
    fn a_project_is_found_by_name_or_path() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let project = |name: &str, path: &std::path::Path| crate::daemon::ProjectResponse {
            name: name.into(),
            path: path.to_string_lossy().into_owned(),
            scope: crate::daemon::ProjectScope::Global,
            default_base_branch: None,
            pinned: false,
            overrides: Default::default(),
        };
        let projects = [
            project("api", &repo),
            project("web", &dir.path().join("web")),
        ];
        let found = |wanted: &str| match_project(&projects, wanted, ProjectInput::PathOrName);
        assert_eq!(
            found("api").unwrap(),
            Some(repo.to_string_lossy().into_owned())
        );
        assert_eq!(
            found(&repo.join(".").to_string_lossy()).unwrap(),
            Some(repo.to_string_lossy().into_owned())
        );
        assert_eq!(found("nope").unwrap(), None);
    }

    #[test]
    fn a_path_input_never_resolves_to_a_project_that_merely_carries_it_as_a_name() {
        let project = |name: &str, path: &str| crate::daemon::ProjectResponse {
            name: name.into(),
            path: path.into(),
            scope: crate::daemon::ProjectScope::Global,
            default_base_branch: None,
            pinned: false,
            overrides: Default::default(),
        };
        let projects = [project("/repo", "/other"), project("repo", "/repo")];

        assert_eq!(
            match_project(&projects, "/repo", ProjectInput::PathOnly).unwrap(),
            Some("/repo".to_string())
        );
        let ambiguous = match_project(&projects, "/repo", ProjectInput::PathOrName).unwrap_err();
        assert!(
            ambiguous.to_string().contains("more than one project"),
            "{ambiguous}"
        );
        assert_eq!(
            match_project(&projects, "repo", ProjectInput::PathOrName).unwrap(),
            Some("/repo".to_string())
        );
        assert_eq!(
            match_project(&projects, "/other", ProjectInput::PathOnly).unwrap(),
            Some("/other".to_string())
        );
    }

    fn server(name: &str, provenance: McpProvenance, secret: &str) -> ResolvedMcpServer {
        ResolvedMcpServer {
            def: ProjectMcpServer {
                name: name.into(),
                transport: ProjectMcpTransport::Stdio {
                    command: format!("{name}-cmd"),
                    args: Vec::new(),
                    env: [("TOKEN".to_string(), secret.to_string())].into(),
                },
            },
            provenance,
            shadowed: Vec::new(),
        }
    }

    fn toggle_row(key: &str, enabled: bool, decided_by: McpToggleLayer) -> McpToggleRow {
        McpToggleRow {
            key: key.into(),
            plugin_id: key
                .strip_prefix("plugin:")
                .and_then(|rest| rest.split_once('/'))
                .map(|(id, _)| id.to_string()),
            builtin: false,
            enabled,
            decided_by,
            shadowed_by: None,
            unknown: false,
            plugin_status: None,
            inherited: None,
        }
    }

    fn listing() -> (McpSurfaceView, McpToggleList) {
        let native = McpProvenance::AgentNative {
            agent: "claude".into(),
        };
        let view = McpSurfaceView {
            effective: vec![
                server("docs", native.clone(), "s3cret-native"),
                server("git", McpProvenance::Global, "s3cret-git"),
                server("gh", native, "s3cret-gh"),
            ],
            kept_on_removal: Vec::new(),
            disabled: vec![
                server("docs", McpProvenance::Global, "s3cret-docs"),
                server(
                    "prof",
                    McpProvenance::Profile { name: "w".into() },
                    "s3cret-p",
                ),
            ],
            conflicts: Vec::new(),
            drift_paused: false,
        };
        let rows = vec![
            McpToggleRow {
                shadowed_by: Some("agent-native:claude".into()),
                ..toggle_row("docs", false, McpToggleLayer::Global)
            },
            McpToggleRow {
                unknown: true,
                ..toggle_row("gone", false, McpToggleLayer::Project)
            },
            toggle_row("git", true, McpToggleLayer::Default),
            McpToggleRow {
                plugin_status: Some(McpPluginListStatus::Offered),
                ..toggle_row("plugin:acme.a/search", false, McpToggleLayer::Session)
            },
            McpToggleRow {
                plugin_status: Some(McpPluginListStatus::Offered),
                unknown: true,
                ..toggle_row("plugin:acme.a/old", true, McpToggleLayer::Global)
            },
            McpToggleRow {
                plugin_status: Some(McpPluginListStatus::NoAnswer),
                ..toggle_row("plugin:acme.x/y", false, McpToggleLayer::Global)
            },
            McpToggleRow {
                plugin_status: Some(McpPluginListStatus::NotRunning),
                ..toggle_row("plugin:acme.y/z", true, McpToggleLayer::Profile)
            },
            McpToggleRow {
                unknown: true,
                ..toggle_row("plugin:acme.zzz/q", false, McpToggleLayer::Global)
            },
            toggle_row("prof", false, McpToggleLayer::Profile),
        ];
        let plugins = [
            ("acme.a", McpPluginListStatus::Offered),
            ("acme.quiet", McpPluginListStatus::NoAnswer),
            ("acme.stopped", McpPluginListStatus::NotRunning),
            ("acme.x", McpPluginListStatus::NoAnswer),
            ("acme.y", McpPluginListStatus::NotRunning),
        ]
        .into_iter()
        .map(|(plugin_id, status)| McpPluginListing {
            plugin_id: plugin_id.into(),
            status,
        })
        .collect();
        (
            view,
            McpToggleList {
                rows,
                plugins,
                layers_unreadable: false,
            },
        )
    }

    #[test]
    fn list_json_carries_the_toggle_rows() {
        let (view, list) = listing();
        let out = list_json("claude", &view, Ok(&list));
        let text = serde_json::to_string_pretty(&out).unwrap();
        assert!(!text.contains("s3cret"), "{text}");
        let toggles = out["toggles"].as_array().unwrap();
        let find = |key: &str| {
            toggles
                .iter()
                .find(|row| row["key"] == key)
                .unwrap_or_else(|| panic!("{key} missing: {text}"))
        };
        assert_eq!(find("docs")["enabled"], false);
        assert_eq!(find("docs")["decided_by"], "global");
        assert_eq!(find("docs")["shadowed_by"], "agent-native:claude");
        assert_eq!(find("git")["decided_by"], "default");
        assert_eq!(find("plugin:acme.a/search")["plugin_id"], "acme.a");
        assert_eq!(find("plugin:acme.x/y")["plugin_status"], "no_answer");
        assert_eq!(find("gone")["unknown"], true);
        assert_eq!(out["effective"].as_array().unwrap().len(), 3);
        assert_eq!(
            out["plugins"][1],
            serde_json::json!({"plugin_id": "acme.quiet", "status": "no_answer"})
        );
    }

    #[test]
    fn list_table_names_the_builtin_server_and_repeats_it_when_off() {
        let (view, mut list) = listing();
        let builtin = |enabled, layer| McpToggleRow {
            builtin: true,
            ..toggle_row("aoe", enabled, layer)
        };
        list.rows.push(builtin(true, McpToggleLayer::Default));
        let text = list_table("claude", &view, Ok(&list));
        assert!(
            text.contains("\nBuilt-in servers:\n  aoe  [built-in]  on by default\n"),
            "{text}"
        );
        assert!(!text.contains("Switched off by an MCP toggle (not forwarded):\n  aoe"));

        list.rows.pop();
        list.rows.push(builtin(false, McpToggleLayer::Session));
        let text = list_table("claude", &view, Ok(&list));
        let off = "Switched off by an MCP toggle (not forwarded):\n  aoe  [built-in]  off (set in session)\n";
        assert!(text.contains(off), "{text}");
        assert!(
            text.contains("Built-in servers:\n  aoe  [built-in]  off (set in session)\n"),
            "{text}"
        );
    }

    #[test]
    fn list_table_shows_state_deciding_layer_and_plugin_status() {
        let (view, list) = listing();
        let text = list_table("claude", &view, Ok(&list));
        assert!(!text.contains("s3cret"), "{text}");
        let line = |start: &str| {
            let found: Vec<_> = text
                .lines()
                .filter(|l| l.trim_start().starts_with(&format!("{start} ")))
                .collect();
            assert_eq!(found.len(), 1, "{start} listed once: {text}");
            found[0].to_string()
        };
        let docs = line("docs");
        assert!(docs.contains("[agent-native:claude]"), "{docs}");
        assert!(
            docs.contains(
                "off here (set in global), same name still comes from agent-native:claude"
            ),
            "{docs}"
        );
        assert!(line("git").contains("on by default"), "{text}");
        assert!(line("gh").contains("not toggleable"), "{text}");
        assert!(line("prof").contains("off (set in profile)"), "{text}");
        assert!(
            line("plugin:acme.a/search").contains("off (set in session)"),
            "{text}"
        );
        assert!(
            line("plugin:acme.a/old").contains("unknown server"),
            "{text}"
        );
        assert!(
            line("plugin:acme.x/y").contains("no answer from plugin"),
            "{text}"
        );
        assert!(
            line("plugin:acme.y/z").contains("plugin not running"),
            "{text}"
        );
        assert!(
            line("plugin:acme.zzz/q").contains("unknown server"),
            "{text}"
        );
        assert!(line("gone").contains("unknown server"), "{text}");
        assert!(line("gone").contains("off (set in project)"), "{text}");
        assert!(!text.contains("not currently offered"), "{text}");
        assert_eq!(line("acme.quiet"), "  acme.quiet  no answer from plugin");
        assert_eq!(line("acme.stopped"), "  acme.stopped  plugin not running");
        for listed in ["acme.a", "acme.x", "acme.y"] {
            assert!(
                !text
                    .lines()
                    .any(|l| l.trim_start().starts_with(&format!("{listed} "))),
                "{listed} has servers, so no status line: {text}"
            );
        }
    }

    #[test]
    fn an_unregistered_repo_server_with_a_switched_off_name_is_not_called_off() {
        let view = McpSurfaceView {
            effective: vec![server("docs", McpProvenance::ProjectLocal, "s3cret")],
            kept_on_removal: Vec::new(),
            disabled: vec![server("docs", McpProvenance::Global, "s3cret")],
            conflicts: Vec::new(),
            drift_paused: false,
        };
        let list = McpToggleList {
            rows: vec![toggle_row("docs", false, McpToggleLayer::Global)],
            plugins: Vec::new(),
            layers_unreadable: false,
        };
        let text = list_table("claude", &view, Ok(&list));
        assert!(
            text.contains("off here (set in global), same name still comes from project-local"),
            "{text}"
        );
        assert!(!text.contains("Switched off by an MCP toggle"), "{text}");
    }

    #[test]
    fn the_local_view_still_lists_when_toggle_state_is_unavailable() {
        let (view, _) = listing();
        let out = list_json("claude", &view, Err("no daemon"));
        assert_eq!(out["toggles"], serde_json::Value::Null);
        assert_eq!(out["plugins"], serde_json::Value::Null);
        assert_eq!(out["togglesError"], "no daemon");
        assert_eq!(out["effective"].as_array().unwrap().len(), 3);

        let text = list_table("claude", &view, Err("no daemon"));
        assert!(
            text.contains("toggle state unavailable: no daemon"),
            "{text}"
        );
        assert!(text.contains("git  [global]"), "{text}");
        assert!(!text.contains("not toggleable"), "{text}");
        assert!(!text.contains("by default"), "{text}");
        assert!(!text.contains("s3cret"), "{text}");
    }

    #[test]
    #[serial_test::serial]
    fn a_missing_default_profile_is_left_out_of_the_toggle_query() {
        let _guard = crate::session::test_support::isolate_app_dir();
        crate::session::create_profile("work").unwrap();
        assert_eq!(queried_profile("work", false).as_deref(), Some("work"));
        assert_eq!(queried_profile("gone", false), None);
        assert_eq!(queried_profile("gone", true).as_deref(), Some("gone"));

        assert_eq!(
            toggle_query("claude", None, None),
            "/api/mcp/toggles?agent=claude"
        );
        assert_eq!(
            toggle_query("claude", Some("work"), Some("/r")),
            "/api/mcp/toggles?agent=claude&profile=work&project=%2Fr"
        );
    }

    #[test]
    fn edit_args_keep_replace_clear_and_empty_string_differ() {
        let old = stored(&["--root", "."]);
        let run = |argv: &[&str]| stdio_args(edit_input(&old, &edit_args(argv)).unwrap());
        assert_eq!(run(&[]), ["--root", "."]);
        assert_eq!(run(&["--arg", "x"]), ["x"]);
        assert_eq!(run(&["--arg="]), [""]);
        assert!(run(&["--clear-args"]).is_empty());
    }

    #[test]
    fn clear_args_conflicts_with_arg_and_rejects_remote_servers() {
        use clap::Parser;
        #[derive(Parser)]
        struct Wrap {
            #[command(flatten)]
            edit: McpEditArgs,
        }
        assert!(Wrap::try_parse_from(["t", "fs", "--clear-args", "--arg", "x"]).is_err());

        let remote = ProjectMcpServer {
            name: "r".into(),
            transport: ProjectMcpTransport::Http {
                url: "https://e/mcp".into(),
                headers: Default::default(),
            },
        };
        assert!(edit_input(&remote, &edit_args(&["--clear-args"])).is_err());
    }

    fn serve_urls(lines: &[(Option<&str>, &str)]) -> Vec<ServeUrl> {
        lines
            .iter()
            .map(|(label, url)| ServeUrl {
                label: label.map(Into::into),
                url: (*url).into(),
            })
            .collect()
    }

    #[test]
    fn client_entry_targets_loopback_mcp_with_the_daemon_token() {
        let bearer = |url: &str, token: &str| {
            serde_json::json!({ "mcpServers": { "aoe": {
                "type": "http",
                "url": url,
                "headers": { "Authorization": format!("Bearer {token}") },
            } } })
        };
        for (what, urls, expected) in [
            (
                "localhost-only daemon",
                serve_urls(&[(None, "http://localhost:8080/?token=abc")]),
                bearer("http://localhost:8080/mcp", "abc"),
            ),
            (
                "0.0.0.0 daemon lists LAN first and localhost last",
                serve_urls(&[
                    (None, "http://192.168.1.5:8080/?token=abc"),
                    (Some("lan"), "http://10.0.0.2:8080/?token=abc"),
                    (Some("localhost"), "http://localhost:8080/?token=abc"),
                ]),
                bearer("http://localhost:8080/mcp", "abc"),
            ),
            (
                "remote daemon lists the public URL first",
                serve_urls(&[
                    (None, "https://aoe.example.test/?token=rot"),
                    (Some("localhost"), "http://127.0.0.1:8080/?token=rot"),
                ]),
                bearer("http://127.0.0.1:8080/mcp", "rot"),
            ),
            (
                "daemon without a token gate",
                serve_urls(&[(None, "http://localhost:8080/")]),
                serde_json::json!({ "mcpServers": { "aoe": {
                    "type": "http",
                    "url": "http://localhost:8080/mcp",
                } } }),
            ),
            (
                "other query parameters are dropped with the token",
                serve_urls(&[(None, "http://localhost:8080/?foo=bar&token=zzz")]),
                bearer("http://localhost:8080/mcp", "zzz"),
            ),
        ] {
            assert_eq!(client_entry(&urls).unwrap().to_json(), expected, "{what}");
        }
    }

    #[test]
    fn client_entry_rejects_a_missing_or_malformed_url_file() {
        for (what, urls) in [
            ("empty url file", serve_urls(&[])),
            ("unparseable url", serve_urls(&[(None, "not a url")])),
            (
                "malformed url carrying a token",
                serve_urls(&[(None, "http://[invalid]/?token=private-token")]),
            ),
        ] {
            let error = client_entry(&urls).unwrap_err().to_string();
            assert!(!error.contains("private-token"), "{what}: {error}");
        }
    }

    fn launch(
        auth_mode: AuthMode,
        behind_proxy: bool,
        remote: bool,
        has_passphrase: bool,
    ) -> ServeLaunch {
        ServeLaunch {
            schema: super::super::serve::SERVE_LAUNCH_SCHEMA,
            pid: 1,
            instance_id: None,
            profile: "default".into(),
            core_only: false,
            host: "127.0.0.1".into(),
            port: 8080,
            auth_mode,
            has_passphrase,
            behind_proxy,
            allow_plaintext_remote: false,
            read_only: false,
            cityhall: false,
            remote,
            tunnel_name: None,
            tunnel_url: None,
            no_tailscale: false,
            tailnet: false,
            funnel_port: None,
            allowed_host: Vec::new(),
            allowed_origin: Vec::new(),
            birth: None,
            additional_fields: serde_json::Map::new(),
        }
    }

    #[test]
    fn passphrase_wall_and_core_only_have_no_printable_entry() {
        // (auth, behind_proxy, remote, has_passphrase, unsupported). The passphrase wall covers
        // loopback, and a token daemon with a passphrase still requires the login cookie.
        for (auth, proxy, remote, has_passphrase, unsupported) in [
            (AuthMode::Passphrase, true, false, true, true),
            (AuthMode::Passphrase, false, false, true, true),
            (AuthMode::Token, true, false, false, false),
            (AuthMode::Token, false, true, true, true),
            (AuthMode::Token, false, true, false, false),
            (AuthMode::None, true, false, false, false),
            (AuthMode::None, false, false, false, false),
        ] {
            let reason = unsupported_auth(&launch(auth, proxy, remote, has_passphrase));
            assert_eq!(
                reason.is_some(),
                unsupported,
                "{auth:?} proxy={proxy} remote={remote} passphrase={has_passphrase}: {reason:?}"
            );
        }
        let reason = unsupported_auth(&launch(AuthMode::Passphrase, false, false, true)).unwrap();
        assert!(reason.contains("loopback"), "{reason}");
        assert!(reason.contains("--auth token"), "{reason}");

        let mut core = launch(AuthMode::None, false, false, false);
        core.core_only = true;
        let reason = unsupported_auth(&core).unwrap();
        assert!(reason.contains("core-only"), "{reason}");
    }

    #[test]
    fn probe_status_classifies_the_live_route() {
        use reqwest::StatusCode;
        for (status, expected) in [
            (StatusCode::OK, RouteProbe::Served),
            (StatusCode::ACCEPTED, RouteProbe::Served),
            (StatusCode::BAD_REQUEST, RouteProbe::Served),
            (StatusCode::NOT_ACCEPTABLE, RouteProbe::Served),
            (StatusCode::NOT_FOUND, RouteProbe::Absent),
            (StatusCode::METHOD_NOT_ALLOWED, RouteProbe::Absent),
            (
                StatusCode::UNAUTHORIZED,
                RouteProbe::Rejected(StatusCode::UNAUTHORIZED),
            ),
            (
                StatusCode::FORBIDDEN,
                RouteProbe::Rejected(StatusCode::FORBIDDEN),
            ),
            (StatusCode::TOO_MANY_REQUESTS, RouteProbe::RateLimited),
            (StatusCode::UPGRADE_REQUIRED, RouteProbe::PlaintextRefused),
            (StatusCode::INTERNAL_SERVER_ERROR, RouteProbe::Unverified),
            (StatusCode::SERVICE_UNAVAILABLE, RouteProbe::Unverified),
            (StatusCode::TEMPORARY_REDIRECT, RouteProbe::Unverified),
        ] {
            assert_eq!(RouteProbe::from_status(status), expected, "{status}");
        }
    }

    #[tokio::test]
    async fn probe_does_not_follow_a_redirect() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let received = Arc::new(AtomicUsize::new(0));
        let requests = received.clone();
        let redirected = Arc::new(AtomicUsize::new(0));
        let observed = redirected.clone();
        let app = axum::Router::new()
            .route(
                "/mcp",
                axum::routing::post(move || async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    axum::response::Redirect::temporary("/target")
                }),
            )
            .route(
                "/target",
                axum::routing::post(move || async move {
                    observed.fetch_add(1, Ordering::SeqCst);
                    reqwest::StatusCode::OK
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let entry = ClientEntry {
            url: format!("http://{address}/mcp"),
            token: Some("private-token".into()),
        };
        let result = probe_mcp(&entry).await;
        server.abort();
        let _ = server.await;
        assert_eq!(received.load(Ordering::SeqCst), 1);
        assert_eq!(result, RouteProbe::Unverified);
        assert_eq!(redirected.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn route_notice_follows_the_live_route_not_the_config_file() {
        let notice = |probe, configured| route_notice(&probe, configured).unwrap_or_default();
        assert_eq!(notice(RouteProbe::Served, true), "");
        // Turned off since startup: the route still works until the next restart.
        let off_since = notice(RouteProbe::Served, false);
        assert!(off_since.contains("next daemon restart"), "{off_since}");
        assert!(!off_since.contains("warning"), "{off_since}");
        // Turned on since startup: the route is still missing.
        let on_since = notice(RouteProbe::Absent, true);
        assert!(on_since.contains("started before"), "{on_since}");
        assert!(on_since.contains("aoe serve --restart"), "{on_since}");
        let off = notice(RouteProbe::Absent, false);
        assert!(off.contains("mcp.enabled is off"), "{off}");
        assert!(off.contains("aoe serve --restart"), "{off}");
        let unknown = notice(RouteProbe::Unverified, true);
        assert!(unknown.contains("could not confirm"), "{unknown}");
        assert!(unknown.contains("only at startup"), "{unknown}");
    }

    #[test]
    fn rate_limited_probe_is_not_route_evidence() {
        // A 429 comes from the auth limiter before routing, so neither configured value may
        // read as served or absent, and both must say to retry.
        for configured in [true, false] {
            let msg = route_notice(&RouteProbe::RateLimited, configured).unwrap_or_default();
            assert!(msg.starts_with("warning:"), "{msg}");
            assert!(msg.contains("could not confirm"), "{msg}");
            assert!(msg.contains("run aoe mcp config again"), "{msg}");
            assert!(!msg.contains("serves /mcp, but"), "{msg}");
            assert!(!msg.contains("does not serve"), "{msg}");
            let state = if configured {
                "enabled on"
            } else {
                "enabled off"
            };
            assert!(msg.contains(state), "{msg}");
        }
    }

    #[test]
    fn plaintext_refused_message_names_the_opt_out_without_the_token() {
        let entry = client_entry(&serve_urls(&[(
            None,
            "http://192.168.1.5:8080/?token=sekrit",
        )]))
        .unwrap();
        let msg = plaintext_refused_message(&entry);
        assert!(msg.contains("http://192.168.1.5:8080/mcp"), "{msg}");
        assert!(
            msg.contains("--dangerously-allow-plaintext-remote"),
            "{msg}"
        );
        assert!(!msg.contains("sekrit"), "{msg}");
    }

    #[test]
    fn rejected_message_names_the_missing_credential() {
        let status = reqwest::StatusCode::UNAUTHORIZED;
        let tokenless = ClientEntry {
            url: "http://127.0.0.1:8080/mcp".into(),
            token: None,
        };
        let msg = rejected_message(&tokenless, status);
        assert!(msg.contains("no token"), "{msg}");
        assert!(msg.contains("aoe serve --status"), "{msg}");
        let with_token = ClientEntry {
            token: Some("abc".into()),
            ..tokenless
        };
        let msg = rejected_message(&with_token, status);
        assert!(msg.contains("rotated"), "{msg}");
        assert!(msg.contains("passphrase login session"), "{msg}");
        assert!(!msg.contains("abc"), "the token is never echoed: {msg}");
    }
}
