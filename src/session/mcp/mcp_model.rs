//! Resolver for the effective MCP server set, shared by forwarding and every display surface.
//!
//! Layers, lowest first: agent-native, global, per-profile, project-local; higher
//! wins per server name. Display must go through [`ResolvedMcpServer::redacted`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::BufReader;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Deserializer, Serialize};
use tracing::warn;

use super::mcp_toggle::{OwnedToggleLayers, ToggleDecision, ToggleLayer};
use super::project_mcp::{
    convert_standard, load_standard_mcp_servers, ProjectMcpServer, ProjectMcpTransport,
    StandardRawServer,
};
use crate::plugin::mcp_serve::{PluginListStatus, PluginListing};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpProvenance {
    AgentNative {
        agent: String,
    },
    Global,
    Profile {
        name: String,
    },
    ProjectLocal,
    /// Vanished from the agent's native config; shown but not forwarded until kept or dropped.
    KeptOnRemoval {
        agent: String,
    },
    /// Served by a plugin through the daemon; injected at launch only.
    Plugin {
        plugin_id: String,
    },
}

impl McpProvenance {
    pub fn label(&self) -> String {
        match self {
            McpProvenance::AgentNative { agent } => format!("agent-native:{agent}"),
            McpProvenance::Global => "global".to_string(),
            McpProvenance::Profile { name } => format!("profile:{name}"),
            McpProvenance::ProjectLocal => "project-local".to_string(),
            McpProvenance::KeptOnRemoval { agent } => format!("kept-on-removal:{agent}"),
            McpProvenance::Plugin { plugin_id } => format!("plugin:{plugin_id}"),
        }
    }
}

pub struct McpLayer {
    pub provenance: McpProvenance,
    pub servers: Vec<ProjectMcpServer>,
}

/// A winning definition plus the lower layers it shadowed, lowest first.
#[derive(Debug, Clone)]
pub struct ResolvedMcpServer {
    pub def: ProjectMcpServer,
    pub provenance: McpProvenance,
    pub shadowed: Vec<McpProvenance>,
}

impl ResolvedMcpServer {
    /// The only display view: env and header values are reduced to their names.
    pub fn redacted(&self) -> RedactedMcpServer {
        let mut view = RedactedMcpServer {
            name: self.def.name.clone(),
            transport: self.def.kind(),
            command: None,
            args: Vec::new(),
            url: None,
            env_names: Vec::new(),
            header_names: Vec::new(),
            provenance: self.provenance.label(),
            shadowed: self.shadowed.iter().map(McpProvenance::label).collect(),
        };
        match &self.def.transport {
            ProjectMcpTransport::Stdio { command, args, env } => {
                view.command = Some(command.clone());
                view.args = args.clone();
                view.env_names = env.keys().cloned().collect();
            }
            ProjectMcpTransport::Http { url, headers }
            | ProjectMcpTransport::Sse { url, headers } => {
                view.url = Some(url.clone());
                view.header_names = headers.keys().cloned().collect();
            }
        }
        view
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RedactedMcpServer {
    pub name: String,
    pub transport: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env_names: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub header_names: Vec<String>,
    pub provenance: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shadowed: Vec<String>,
}

/// Merges `layers` (lowest first) per server name; output is name-sorted.
pub fn resolve(layers: Vec<McpLayer>) -> Vec<ResolvedMcpServer> {
    let mut by_name: BTreeMap<String, ResolvedMcpServer> = BTreeMap::new();
    for layer in layers {
        for server in layer.servers {
            let provenance = layer.provenance.clone();
            match by_name.get_mut(&server.name) {
                Some(existing) => {
                    let shadowed = std::mem::replace(&mut existing.provenance, provenance);
                    existing.shadowed.push(shadowed);
                    existing.def = server;
                }
                None => {
                    let resolved = ResolvedMcpServer {
                        def: server,
                        provenance,
                        shadowed: Vec::new(),
                    };
                    by_name.insert(resolved.def.name.clone(), resolved);
                }
            }
        }
    }
    by_name.into_values().collect()
}

/// Names and transports only, safe for logs.
pub fn summarize(servers: &[ResolvedMcpServer]) -> String {
    summarize_defs(servers.iter().map(|s| &s.def))
}

/// Names and transports only, safe for logs.
pub fn summarize_defs<'a>(defs: impl IntoIterator<Item = &'a ProjectMcpServer>) -> String {
    defs.into_iter()
        .map(|d| format!("{}({})", d.name, d.kind()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Static assignments and bare `HOME` overrides for native discovery.
/// Spawn also includes values from `before_session`.
pub fn session_env_for_discovery(profile: Option<&str>) -> Vec<(String, String)> {
    discovery_environment(resolved_profile_config(profile).environment)
}

pub(crate) fn discovery_environment(entries: Vec<String>) -> Vec<(String, String)> {
    let entries: Vec<_> = entries
        .into_iter()
        .filter(|entry| entry.contains('=') || entry == "HOME")
        .collect();
    crate::session::environment::resolve_host_environment_pairs(&entries)
}

fn resolved_profile_config(profile: Option<&str>) -> crate::session::config::Config {
    crate::session::config::profile_config::resolve_config_or_warn(
        &crate::session::config::effective_profile(profile.unwrap_or_default()),
    )
}

/// Whether the session behind `scope` takes AoE's minted MCP credentials. A custom agent that
/// runs its base adapter through `agent_detect_as` takes them as the base does, the same way a
/// launch resolves it.
fn takes_mcp_credentials(scope: &ToggleScope) -> bool {
    let profile =
        crate::session::config::effective_profile(scope.profile.as_deref().unwrap_or_default());
    let config = match scope.local_config_path() {
        Some(path) => {
            crate::session::config::repo_config::resolve_config_with_repo_or_warn(&profile, path)
        }
        None => crate::session::config::profile_config::resolve_config_or_warn(&profile),
    };
    let adapter = crate::acp::pick_acp_agent_name(
        &crate::acp::AgentRegistry::with_defaults(),
        &config.session,
        &config.acp,
        &scope.agent,
        None,
    );
    crate::acp::agent_profiles::resolve(&adapter)
        .mcp_env_refs
        .is_some()
}

thread_local! {
    static UNREADABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SKIPPED: std::cell::RefCell<BTreeSet<String>> = const { std::cell::RefCell::new(BTreeSet::new()) };
}

/// Runs `load` and says whether a source failed to load, so its servers are missing rather
/// than removed, and which native entries were skipped as malformed.
pub(crate) fn noting_unreadable<T>(load: impl FnOnce() -> T) -> (T, bool, BTreeSet<String>) {
    UNREADABLE.set(false);
    SKIPPED.with_borrow_mut(BTreeSet::clear);
    let out = load();
    (out, UNREADABLE.replace(false), SKIPPED.take())
}

/// For a source outside this module that failed to load inside [`noting_unreadable`].
pub(crate) fn mark_unreadable() {
    UNREADABLE.set(true);
}

/// A broken source must never block a spawn: warn and contribute nothing.
fn or_warn<T: Default>(result: Result<T>, source: &str) -> T {
    result.unwrap_or_else(|e| {
        warn!(target: "acp.mcp", error = %format_args!("{e:#}"), "failed to load {source} MCP config; contributing none from it");
        UNREADABLE.set(true);
        T::default()
    })
}

/// Where the agent-native layer is read from.
#[derive(Clone, Copy, Default)]
pub struct NativeInput<'a> {
    /// The environment the agent launches with, and the store directory pinned for it.
    pub session_env: &'a [(String, String)],
    pub config_override: Option<&'a Path>,
    /// The owning plugin's answer, used instead of the built-in reader even when it failed.
    pub provider: Option<&'a Result<NativeRead>>,
}

/// The agent's servers for this session context. Launch forwards them, except native ones
/// the adapter loads itself. Project-local servers are included only when the repo is
/// trusted at the file's current fingerprint.
pub fn resolve_effective(
    agent_key: &str,
    profile: Option<&str>,
    cwd: &Path,
    repo_config_path: &Path,
    native: &NativeInput,
    toggles: &OwnedToggleLayers,
) -> Vec<ResolvedMcpServer> {
    let [global, per_profile] = owned_layers(profile).map(|layer| McpLayer {
        servers: layer
            .servers
            .into_iter()
            .filter(|server| toggles.server_enabled(&server.name))
            .collect(),
        ..layer
    });
    resolve(vec![
        native_layer(agent_key, profile, native, Some(cwd)),
        global,
        per_profile,
        McpLayer {
            provenance: McpProvenance::ProjectLocal,
            servers: or_warn(trusted_project_servers(repo_config_path), "project-local"),
        },
    ])
}

fn native_layer(
    agent_key: &str,
    profile: Option<&str>,
    input: &NativeInput,
    cwd: Option<&Path>,
) -> McpLayer {
    let native = read_native_layer(agent_key, profile, input, cwd).map(|read| {
        SKIPPED.with_borrow_mut(|skipped| skipped.extend(read.skipped.iter().cloned()));
        read.into_enabled()
    });
    McpLayer {
        provenance: McpProvenance::AgentNative {
            agent: agent_key.to_string(),
        },
        servers: or_warn(native, &format!("native ({agent_key})")),
    }
}

/// The provider's answer or its failure, else the built-in reader's.
pub fn read_native_layer(
    agent_key: &str,
    profile: Option<&str>,
    input: &NativeInput,
    cwd: Option<&Path>,
) -> Result<NativeRead> {
    match input.provider {
        Some(Ok(read)) => Ok(read.clone()),
        Some(Err(e)) => bail!("{e:#}"),
        None => load_native_mcp_servers_checked_from_home(
            agent_key,
            profile,
            input.session_env,
            input.config_override,
            cwd,
        ),
    }
}

fn owned_layers(profile: Option<&str>) -> [McpLayer; 2] {
    let global = crate::session::get_app_dir().and_then(|dir| load_global_mcp_servers(&dir));
    let per_profile = crate::session::get_profile_dir_path(profile.unwrap_or_default())
        .and_then(|dir| load_standard_mcp_servers(&dir.join("mcp.json")));
    [
        McpLayer {
            provenance: McpProvenance::Global,
            servers: or_warn(global, "global"),
        },
        McpLayer {
            provenance: McpProvenance::Profile {
                name: profile.unwrap_or_default().to_string(),
            },
            servers: or_warn(per_profile, "per-profile"),
        },
    ]
}

fn trusted_project_servers(repo_config_path: &Path) -> Result<Vec<ProjectMcpServer>> {
    use crate::session::config::repo_config::{is_repo_trusted, repo_config_source_path};
    let source = repo_config_source_path(repo_config_path);
    let servers = super::project_mcp::load_project_mcp_servers(&source)?;
    if servers.is_empty() {
        return Ok(servers);
    }
    let hash = super::project_mcp::fingerprint(&servers);
    if is_repo_trusted(&source, None, Some(&hash))? {
        return Ok(servers);
    }
    warn!(
        target: "acp.mcp",
        repo = %source.display(),
        count = servers.len(),
        "skipping project-local MCP servers: repo not trusted at this .mcp.json fingerprint; review and approve by creating a session for this repo in the TUI or CLI"
    );
    Ok(Vec::new())
}

pub fn resolve_disabled(
    profile: Option<&str>,
    toggles: &OwnedToggleLayers,
) -> Vec<ResolvedMcpServer> {
    resolve(owned_layers(profile).into())
        .into_iter()
        .filter(|server| !toggles.server_enabled(&server.def.name))
        .collect()
}

pub struct McpSurfaceView {
    /// The [`resolve_effective`] set.
    pub effective: Vec<ResolvedMcpServer>,
    /// Not forwarded until the user keeps (promotes to global) or drops them.
    pub kept_on_removal: Vec<ResolvedMcpServer>,
    pub disabled: Vec<ResolvedMcpServer>,
    pub conflicts: Vec<super::mcp_state::McpConflict>,
    /// The [`NativeRead::store`] the drift below is about.
    pub native_store: String,
    /// Drift detection paused because the native config was not read in full; `kept_on_removal` and `conflicts` are empty.
    pub drift_paused: bool,
}

/// The management-surface view: the effective set plus drift reconciled
/// against (and recorded in) the drift store. `provider` is the owning plugin's answer.
pub fn resolve_surface(
    agent: &str,
    profile: Option<&str>,
    cwd: &Path,
    toggle_project: Option<&Path>,
    provider: Option<&Result<NativeRead>>,
) -> McpSurfaceView {
    let toggles =
        super::mcp_toggle::load_toggle_layers(&Default::default(), profile, toggle_project);
    resolve_surface_with(agent, profile, cwd, &toggles, provider)
}

pub fn resolve_surface_with(
    agent: &str,
    profile: Option<&str>,
    cwd: &Path,
    toggles: &OwnedToggleLayers,
    provider: Option<&Result<NativeRead>>,
) -> McpSurfaceView {
    let session_env = session_env_for_discovery(profile);
    let native = NativeInput {
        session_env: &session_env,
        config_override: None,
        provider,
    };
    let effective = resolve_effective(agent, profile, cwd, cwd, &native, toggles);
    let disabled = resolve_disabled(profile, toggles);
    let read = read_native_layer(agent, profile, &native, None);
    let native_store = read.as_ref().map(|r| r.store.clone()).unwrap_or_default();
    let reconcile = read
        .and_then(|read| super::mcp_state::reconcile_agent(agent, &read))
        .unwrap_or_else(|e| {
            warn!(target: "acp.mcp", agent = %agent, error = %e, "failed to reconcile MCP drift store");
            super::mcp_state::McpReconcile {
                paused: matches!(provider, Some(Err(_))),
                ..Default::default()
            }
        });
    let kept_on_removal = reconcile
        .removed
        .into_iter()
        .map(|def| ResolvedMcpServer {
            def,
            provenance: McpProvenance::KeptOnRemoval {
                agent: agent.to_string(),
            },
            shadowed: Vec::new(),
        })
        .collect();
    McpSurfaceView {
        effective,
        kept_on_removal,
        disabled,
        conflicts: reconcile.conflicts,
        native_store,
        drift_paused: reconcile.paused,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToggleRowKind {
    Server,
    PluginServer { plugin_id: String },
    Builtin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToggleRow {
    pub key: String,
    pub kind: ToggleRowKind,
    pub enabled: bool,
    pub decided_by: ToggleLayer,
    pub stored: Option<ToggleDecision>,
    pub shadowed_by: Option<McpProvenance>,
    pub unknown: bool,
    pub plugin_status: Option<PluginListStatus>,
    pub loses_collision: bool,
    pub inherited: Option<ToggleDecision>,
}

#[derive(Debug, Clone, Default)]
pub struct ToggleScope {
    pub agent: String,
    pub profile: Option<String>,
    pub project_path: Option<PathBuf>,
    pub launch_cwd: Option<PathBuf>,
    pub repo_config: Option<PathBuf>,
    pub session_id: Option<String>,
    pub toggles: OwnedToggleLayers,
    pub sandbox: Option<crate::acp::mcp_rewrite::McpSandbox>,
}

impl ToggleScope {
    fn native_cwd(&self) -> Option<&Path> {
        self.launch_cwd.as_deref().or(self.project_path.as_deref())
    }

    fn local_config_path(&self) -> Option<&Path> {
        self.repo_config.as_deref().or(self.project_path.as_deref())
    }

    fn own_layer(&self) -> ToggleLayer {
        if self.session_id.is_some() {
            ToggleLayer::Session
        } else if self.project_path.is_some() {
            ToggleLayer::Project
        } else if self.profile.is_some() {
            ToggleLayer::Profile
        } else {
            ToggleLayer::Global
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginStatus {
    pub plugin_id: String,
    pub status: PluginListStatus,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToggleView {
    pub rows: Vec<ToggleRow>,
    pub plugins: Vec<PluginStatus>,
    pub layers_unreadable: bool,
}

pub async fn toggle_rows(scope: ToggleScope) -> ToggleView {
    let listings = crate::plugin::mcp_serve::list_plugin_servers(
        &scope.agent,
        scope.profile.as_deref(),
        scope.native_cwd(),
        scope.session_id.as_deref(),
        &scope.toggles,
        scope.sandbox.clone(),
    )
    .await;
    let layers_unreadable = scope.toggles.unreadable;
    let plugins = listings
        .iter()
        .map(|listing| PluginStatus {
            plugin_id: listing.plugin_id.clone(),
            status: listing.status,
        })
        .collect();
    let rows = provided_rows(scope, listings).await.unwrap_or_else(|e| {
        if e.is_panic() {
            std::panic::resume_unwind(e.into_panic());
        }
        Vec::new()
    });
    ToggleView {
        rows,
        plugins,
        layers_unreadable,
    }
}

async fn provided_rows(
    scope: ToggleScope,
    listings: Vec<PluginListing>,
) -> Result<Vec<ToggleRow>, tokio::task::JoinError> {
    let scope = std::sync::Arc::new(scope);
    let (switched_off, provider) = crate::plugin::native_data::read_mcp_settled(|| {
        let scope = scope.clone();
        tokio::task::spawn_blocking(move || {
            let switched_off = !scope
                .toggles
                .enabled(crate::plugin::mcp_serve::AOE_SERVER_KEY)
                || !resolve_disabled(scope.profile.as_deref(), &scope.toggles).is_empty();
            let call = switched_off
                .then(|| {
                    crate::plugin::native_data::surface_mcp_call(
                        &scope.agent,
                        scope.profile.as_deref(),
                        scope.native_cwd(),
                    )
                })
                .flatten();
            (switched_off, call)
        })
    })
    .await?;
    tokio::task::spawn_blocking(move || {
        let provider = switched_off
            .then(|| {
                provider.if_current(&scope.agent, scope.profile.as_deref(), scope.native_cwd())
            })
            .flatten();
        rows_for(&scope, &listings, switched_off, provider.as_ref())
    })
    .await
}

/// `switched_off`: some row is off, so the layers that may still supply its name are read.
fn rows_for(
    scope: &ToggleScope,
    listings: &[PluginListing],
    switched_off: bool,
    provider: Option<&Result<NativeRead>>,
) -> Vec<ToggleRow> {
    let profile = scope.profile.as_deref();
    let layers = scope.toggles.layers();
    let own = scope.own_layer();
    let row = |key: &str, kind: ToggleRowKind| {
        let raw = super::mcp_toggle::decide(key, &layers);
        let decision = scope.toggles.fail_closed(raw);
        ToggleRow {
            key: key.to_string(),
            kind,
            enabled: decision.enabled,
            decided_by: decision.decided_by,
            stored: scope.toggles.overridden_by_fail_closed(raw),
            shadowed_by: None,
            unknown: false,
            plugin_status: None,
            loses_collision: false,
            inherited: (raw.decided_by == own)
                .then(|| super::mcp_toggle::decide_above(key, &layers, own))
                .flatten()
                .map(|decision| scope.toggles.fail_closed(decision)),
        }
    };
    let mut rows: BTreeMap<String, ToggleRow> = BTreeMap::new();

    let owned = resolve(owned_layers(profile).into());
    let aoe_key = crate::plugin::mcp_serve::AOE_SERVER_KEY;
    let suppliers = if switched_off {
        let session_env = session_env_for_discovery(profile);
        let project_local = McpLayer {
            provenance: McpProvenance::ProjectLocal,
            servers: scope
                .local_config_path()
                .map(|path| or_warn(trusted_project_servers(path), "project-local"))
                .unwrap_or_default(),
        };
        let native = native_layer(
            &scope.agent,
            profile,
            &NativeInput {
                session_env: &session_env,
                config_override: None,
                provider,
            },
            scope.native_cwd(),
        );
        resolve(vec![native, project_local])
    } else {
        Vec::new()
    };
    for server in owned {
        let name = &server.def.name;
        if name.starts_with("plugin:") {
            continue;
        }
        let mut r = row(name, ToggleRowKind::Server);
        if !r.enabled {
            r.shadowed_by = suppliers
                .iter()
                .find(|s| &s.def.name == name)
                .map(|s| s.provenance.clone());
        }
        rows.insert(name.clone(), r);
    }

    for listing in listings {
        for served in &listing.servers {
            let key = super::mcp_toggle::plugin_key(&served.plugin_id, &served.name);
            let mut r = row(
                &key,
                ToggleRowKind::PluginServer {
                    plugin_id: served.plugin_id.clone(),
                },
            );
            r.plugin_status = Some(listing.status);
            r.loses_collision = served.loses_collision
                && rows.get(&key).is_none_or(|earlier| earlier.loses_collision);
            rows.insert(key, r);
        }
    }

    if !rows.contains_key(aoe_key) && takes_mcp_credentials(scope) {
        let mut r = row(aoe_key, ToggleRowKind::Builtin);
        if !r.enabled {
            r.shadowed_by = suppliers
                .iter()
                .find(|s| s.def.name == aoe_key)
                .map(|s| s.provenance.clone());
        }
        rows.insert(aoe_key.to_string(), r);
    }

    let known: BTreeSet<String> = rows.keys().cloned().collect();
    for (_, key) in super::mcp_toggle::unknown_keys(&layers, &known) {
        if rows.contains_key(key) {
            continue;
        }
        let plugin_id = key
            .strip_prefix("plugin:")
            .and_then(|rest| rest.split_once('/'))
            .map(|(plugin_id, _)| plugin_id);
        let status = plugin_id.and_then(|id| {
            listings
                .iter()
                .find(|l| l.plugin_id == id)
                .map(|l| l.status)
        });
        let kind = match plugin_id {
            Some(plugin_id) => ToggleRowKind::PluginServer {
                plugin_id: plugin_id.to_string(),
            },
            None => ToggleRowKind::Server,
        };
        let mut r = row(key, kind);
        r.plugin_status = status;
        r.unknown = !matches!(
            status,
            Some(PluginListStatus::NoAnswer | PluginListStatus::NotRunning)
        );
        rows.insert(key.to_string(), r);
    }
    rows.into_values().collect()
}

pub fn load_global_mcp_servers(app_dir: &Path) -> Result<Vec<ProjectMcpServer>> {
    load_standard_mcp_servers(&app_dir.join("mcp.json"))
}

/// Native config readers AoE knows, by home-relative path. AoE never writes these.
enum NativeMcpConfig {
    /// Standard `mcpServers` JSON (Claude).
    StandardJson(&'static str),
    /// Transport chosen by which of `command` / `httpUrl` / `url` is present.
    GeminiJson(&'static str),
    /// `[mcp_servers.<name>]` tables with an optional boolean `enabled`.
    CodexToml(&'static str),
}

fn native_config_for(agent_key: &str) -> Option<NativeMcpConfig> {
    match agent_key {
        "claude" | "claude-code" => Some(NativeMcpConfig::StandardJson(".claude.json")),
        "gemini" => Some(NativeMcpConfig::GeminiJson(".gemini/settings.json")),
        "codex" => Some(NativeMcpConfig::CodexToml(".codex/config.toml")),
        _ => None,
    }
}

/// Disabled definitions stay in `servers` so drift sees them as present.
/// `skipped` names malformed entries, which pause drift detection.
#[derive(Clone, Default)]
pub struct NativeRead {
    pub servers: Vec<ProjectMcpServer>,
    pub disabled_names: BTreeSet<String>,
    pub skipped: Vec<String>,
    /// The config file read, after the plugin that read it if one did, which keys drift
    /// state. Empty for an unknown agent
    /// or a path that kept changing during the read; nothing is reconciled then.
    pub store: String,
}

impl NativeRead {
    fn into_enabled(self) -> Vec<ProjectMcpServer> {
        let disabled = self.disabled_names;
        self.servers
            .into_iter()
            .filter(|server| !disabled.contains(&server.name))
            .collect()
    }
}

/// Reads an agent's native config. A missing file or unknown agent yields nothing;
/// an unparseable file is an error; malformed entries are skipped. Only the Claude
/// and Codex readers honor `config_dir`; only Claude's reads `cwd`, for the
/// servers `/mcp` disabled in that project.
fn read_native(
    agent_key: &str,
    home: &Path,
    config_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<NativeRead> {
    let path = native_config_path(agent_key, home, config_dir).unwrap_or_default();
    read_native_at(agent_key, path, cwd)
}

/// Parses the file `native_config_path` or [`served_native_path`] named.
pub fn read_native_at(agent_key: &str, path: PathBuf, cwd: Option<&Path>) -> Result<NativeRead> {
    read_native_bound(agent_key, path, cwd, |_| {})
}

/// `around_open` lets a test change the path before (`false`) and after (`true`) each open.
fn read_native_bound(
    agent_key: &str,
    path: PathBuf,
    cwd: Option<&Path>,
    around_open: impl FnMut(bool),
) -> Result<NativeRead> {
    let Some(config) = native_config_for(agent_key) else {
        return Ok(NativeRead::default());
    };
    let (file, store) = open_native(&path, around_open)
        .with_context(|| format!("opening native MCP config at {}", path.display()))?;
    let mut read = match (file, config) {
        (None, _) => NativeRead::default(),
        (Some(file), NativeMcpConfig::StandardJson(_)) => read_json::<ClaudeConfigFile, _>(
            file,
            &path,
            |f| {
                let disabled = cwd
                    .and_then(Path::to_str)
                    .and_then(|cwd| f.projects.get(cwd))
                    .and_then(Option::as_ref)
                    .map(|project| project.disabled_mcp_servers.iter().cloned().collect())
                    .unwrap_or_default();
                (f.mcp_servers, disabled)
            },
            convert_standard,
        )?,
        (Some(file), NativeMcpConfig::GeminiJson(_)) => read_json::<GeminiConfigFile, _>(
            file,
            &path,
            |f| (f.mcp_servers, BTreeSet::new()),
            convert_gemini,
        )?,
        (Some(file), NativeMcpConfig::CodexToml(_)) => read_codex_toml(file, &path)?,
    };
    read.store = store;
    Ok(read)
}

/// Opens the configured path and names the store of the file that was opened;
/// `None` is a missing file. Agents replace their config by rename, so a mismatch
/// is retried. A path that never settles gets no store but can still be launched.
fn open_native(
    path: &Path,
    mut around_open: impl FnMut(bool),
) -> std::io::Result<(Option<File>, String)> {
    let mut tries = 5;
    loop {
        let key = resolve_config_path(path, false).ok();
        around_open(false);
        let file = match File::open(path) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        around_open(true);
        let bound = match (&file, &key) {
            (Some(file), Some(key)) => names_file(key, file),
            (Some(_), None) => false,
            (None, Some(key)) => matches!(
                key.symlink_metadata(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            ),
            // An unopenable path does not resolve, and is keyed as written.
            (None, None) => true,
        };
        if bound && resolve_config_path(path, false).ok() == key {
            return Ok((file, encode_key(key.as_deref().unwrap_or(path))));
        }
        tries -= 1;
        if tries == 0 {
            warn!(target: "acp.mcp", path = %path.display(), "native MCP config kept changing; not reconciling it");
            return Ok((file, String::new()));
        }
    }
}

/// Whether `key` itself is the opened file, which a later switch back cannot fake.
#[cfg(unix)]
fn names_file(key: &Path, file: &File) -> bool {
    use std::os::unix::fs::MetadataExt;
    matches!(
        (key.symlink_metadata(), file.metadata()),
        (Ok(named), Ok(open)) if (named.dev(), named.ino()) == (open.dev(), open.ino())
    )
}

/// Stable std has no file identity here, so the key comparison is the only check.
#[cfg(not(unix))]
fn names_file(_key: &Path, _file: &File) -> bool {
    true
}

/// The drift-store identity of a native config file, lossless for any path.
pub fn store_key(path: &Path) -> String {
    match resolve_config_path(path, false) {
        Ok(resolved) => encode_key(&resolved),
        Err(_) => encode_key(path),
    }
}

/// [`store_key`], but fails where that one guesses, for a key that gets persisted.
pub(crate) fn try_store_key(path: &Path) -> std::io::Result<String> {
    resolve_config_path(path, true).map(|resolved| encode_key(&resolved))
}

// One key per file: a symlinked config directory must not get a second snapshot.
fn resolve_config_path(path: &Path, strict: bool) -> std::io::Result<PathBuf> {
    // Ask the OS about the path as written: following and the fallback below
    // drop a trailing `/` or `.` and climb past errors. `NotFound` alone can hide
    // that requirement. A folder is never a config file, so none gets persisted.
    match path.metadata() {
        Ok(found) if strict && found.is_dir() => {
            return Err(std::io::ErrorKind::IsADirectory.into())
        }
        Err(error)
            if error.kind() != std::io::ErrorKind::NotFound || links_to_a_directory(path) =>
        {
            return Err(error)
        }
        _ => {}
    }
    let followed = follow_links(path, strict)?;
    Ok(crate::session::capture::canonicalize_allowing_missing_leaf(&followed).unwrap_or(followed))
}

/// Whether the link chain at `path` names its target with a trailing `/` or `/.`,
/// so it can never be the bare file.
fn links_to_a_directory(path: &Path) -> bool {
    let mut link = path.to_path_buf();
    for _ in 0..32 {
        let Ok(target) = std::fs::read_link(&link) else {
            break;
        };
        let bytes = target.as_os_str().as_encoded_bytes();
        if bytes.ends_with(b"/") || bytes.ends_with(b"/.") {
            return true;
        }
        link.pop();
        link.push(target);
    }
    false
}

fn encode_key(path: &Path) -> String {
    match path.to_str() {
        Some(path) => path.to_owned(),
        // Hex has no separator and a joined config path does, so no UTF-8 key equals this.
        None => format!(
            "bytes:{}",
            super::mcp_auth::hex(path.as_os_str().as_encoded_bytes())
        ),
    }
}

/// The native config file an agent reads, if AoE knows one.
pub(crate) fn native_config_path(
    agent_key: &str,
    home: &Path,
    config_dir: Option<&Path>,
) -> Option<PathBuf> {
    Some(match native_config_for(agent_key)? {
        NativeMcpConfig::StandardJson(rel) => config_dir.unwrap_or(home).join(rel),
        NativeMcpConfig::GeminiJson(rel) => home.join(rel),
        NativeMcpConfig::CodexToml(rel) => match config_dir {
            Some(dir) => dir.join("config.toml"),
            None => home.join(rel),
        },
    })
}

/// The config file selected by a provider's resolved store route, not a second
/// interpretation of the launch environment. Claude's unexported store keeps
/// its user JSON beside the store; exporting even the default store moves it inside.
pub(crate) fn native_store_config_path(
    agent_key: &str,
    dir: &Path,
    exported: bool,
) -> Option<PathBuf> {
    let relative = match native_config_for(agent_key)? {
        NativeMcpConfig::StandardJson(relative)
        | NativeMcpConfig::GeminiJson(relative)
        | NativeMcpConfig::CodexToml(relative) => Path::new(relative),
    };
    let declaration = crate::session::capture::store::declared_store(agent_key)?;
    if let Ok(within_store) = relative.strip_prefix(&declaration.default_dir) {
        Some(dir.join(within_store))
    } else {
        Some(if exported { dir } else { dir.parent()? }.join(relative))
    }
}

/// Replaces each symlink with its target, dangling ones too, so deleting a
/// target does not change the store key. Fails when `..` follows a missing component or a non-directory:
/// that path cannot be opened, so it must not share another file's key. `strict`
/// also fails on a link that cannot be looked up or is past the budget.
fn follow_links(path: &Path, strict: bool) -> std::io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    // One budget for the whole path, so link loops end.
    push_following(&mut resolved, path, &mut 32, strict)?;
    Ok(resolved)
}

fn push_following(
    resolved: &mut PathBuf,
    path: &Path,
    hops: &mut u8,
    strict: bool,
) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    for part in path.components() {
        match part {
            Component::CurDir => {}
            // The prefix holds no links, so popping it is safe.
            Component::ParentDir => match resolved.components().next_back() {
                Some(Component::Normal(_)) => {
                    if !resolved.symlink_metadata()?.is_dir() {
                        return Err(Error::other("`..` follows a non-directory"));
                    }
                    resolved.pop();
                }
                Some(Component::RootDir) => {}
                _ => resolved.push(".."),
            },
            // An absolute part replaces what `resolved` holds.
            Component::Prefix(_) | Component::RootDir => resolved.push(part),
            Component::Normal(name) => {
                resolved.push(name);
                match std::fs::read_link(&resolved) {
                    Ok(target) if *hops > 0 => {
                        *hops -= 1;
                        resolved.pop();
                        push_following(resolved, &target, hops, strict)?;
                    }
                    Ok(_) if strict => return Err(Error::other("too many symbolic links")),
                    // `InvalidInput` means not a link.
                    Err(error)
                        if strict
                            && !matches!(
                                error.kind(),
                                ErrorKind::NotFound | ErrorKind::InvalidInput
                            ) =>
                    {
                        return Err(error)
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

/// Enabled native servers under an injected `home`.
pub fn load_native_mcp_servers(agent_key: &str, home: &Path) -> Result<Vec<ProjectMcpServer>> {
    read_native(agent_key, home, None, None).map(NativeRead::into_enabled)
}

pub fn load_native_mcp_servers_checked_from_home(
    agent_key: &str,
    profile: Option<&str>,
    session_env: &[(String, String)],
    native_config_override: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<NativeRead> {
    let path = served_native_path(agent_key, profile, session_env, native_config_override)?;
    read_native_at(agent_key, path, cwd)
}

/// The native config file a launch reads, without opening it. Empty for an unknown agent.
pub fn served_native_path(
    agent_key: &str,
    profile: Option<&str>,
    session_env: &[(String, String)],
    native_config_override: Option<&Path>,
) -> Result<PathBuf> {
    let home = session_env
        .iter()
        .rfind(|(key, _)| key == "HOME")
        .map(|(_, value)| PathBuf::from(value))
        .filter(|home| home.is_absolute())
        .or_else(dirs::home_dir)
        .context("could not resolve home dir for native MCP config")?;
    let explicit = resolved_profile_config(profile)
        .session
        .agent_config_dir_for(agent_key, &home);
    let reads_env = matches!(
        native_config_for(agent_key),
        Some(NativeMcpConfig::StandardJson(_))
    );
    let native_config_override = matches!(agent_key, "claude" | "claude-code" | "codex")
        .then_some(native_config_override)
        .flatten()
        .map(Path::to_path_buf);
    let config_dir = pick_native_config_dir(
        native_config_override,
        explicit,
        reads_env,
        session_env,
        std::env::var_os("CLAUDE_CONFIG_DIR"),
    );
    Ok(native_config_path(agent_key, &home, config_dir.as_deref()).unwrap_or_default())
}

/// The directory the launched agent reads its native config from: a selected
/// Claude store, the exact-tool agent config directory setting, then
/// CLAUDE_CONFIG_DIR from the session env (last entry wins), then from the
/// daemon env, else the home default.
fn pick_native_config_dir(
    native_config_override: Option<PathBuf>,
    explicit: Option<PathBuf>,
    reads_claude_config_dir: bool,
    session_env: &[(String, String)],
    daemon_env: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    if native_config_override.is_some() || explicit.is_some() || !reads_claude_config_dir {
        return native_config_override.or(explicit);
    }
    // A relative path would resolve differently for the daemon and the agent.
    let usable = |dir: PathBuf| dir.is_absolute().then_some(dir);
    session_env
        .iter()
        .rev()
        .find(|(key, _)| key == "CLAUDE_CONFIG_DIR")
        .and_then(|(_, value)| usable(PathBuf::from(value)))
        .or_else(|| daemon_env.map(PathBuf::from).and_then(usable))
}

/// Converts entries individually so one bad entry in a config AoE does not own
/// does not discard the others.
fn convert_tolerant<R>(
    servers: BTreeMap<String, R>,
    path: &Path,
    convert: impl Fn(String, R) -> Result<ProjectMcpServer>,
) -> NativeRead {
    let mut read = NativeRead::default();
    for (name, raw) in servers {
        match convert(name.clone(), raw) {
            Ok(server) => read.servers.push(server),
            Err(e) => {
                warn!(
                    target: "acp.mcp",
                    server = %name,
                    path = %path.display(),
                    error = %e,
                    "skipping malformed MCP server in native config"
                );
                read.skipped.push(name);
            }
        }
    }
    read
}

/// Converts the standard `.mcp.json` entries a plugin read from the store at `source`.
pub(crate) fn read_standard_entries(
    servers: BTreeMap<String, serde_json::Value>,
    source: &Path,
) -> NativeRead {
    convert_tolerant(servers, source, |name, entry| {
        // The serde error can quote a secret value.
        let Ok(raw) = serde_json::from_value(entry) else {
            bail!("not a standard MCP server entry");
        };
        convert_standard(name, raw)
    })
}

/// Streams the file so a large `~/.claude.json` is parsed without materializing history.
fn read_json<F: serde::de::DeserializeOwned, R>(
    file: File,
    path: &Path,
    split: impl FnOnce(F) -> (BTreeMap<String, R>, BTreeSet<String>),
    convert: impl Fn(String, R) -> Result<ProjectMcpServer>,
) -> Result<NativeRead> {
    let parsed: F = serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("parsing native MCP config at {}", path.display()))?;
    let (servers, disabled_names) = split(parsed);
    let mut read = convert_tolerant(servers, path, convert);
    read.disabled_names = disabled_names;
    Ok(read)
}

/// `~/.claude.json`: user-level servers plus the per-project state `/mcp` writes.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeConfigFile {
    #[serde(default)]
    mcp_servers: BTreeMap<String, StandardRawServer>,
    #[serde(default)]
    projects: BTreeMap<String, Option<ClaudeProject>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeProject {
    #[serde(default, deserialize_with = "lenient_names")]
    disabled_mcp_servers: Vec<String>,
}

/// Another project's malformed list must not drop every server definition.
/// Within a list, non-string entries are skipped so the valid names still apply.
fn lenient_names<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|item| match item {
                serde_json::Value::String(name) => Some(name),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiConfigFile {
    #[serde(default)]
    mcp_servers: BTreeMap<String, GeminiRawServer>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiRawServer {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    http_url: Option<String>,
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

fn convert_gemini(name: String, raw: GeminiRawServer) -> Result<ProjectMcpServer> {
    let transport = match (raw.command, raw.http_url, raw.url) {
        (Some(command), None, None) => ProjectMcpTransport::Stdio {
            command,
            args: raw.args,
            env: raw.env,
        },
        (None, Some(url), None) => ProjectMcpTransport::Http {
            url,
            headers: raw.headers,
        },
        (None, None, Some(url)) => ProjectMcpTransport::Sse {
            url,
            headers: raw.headers,
        },
        (None, None, None) => {
            bail!("MCP server \"{name}\" has none of \"command\", \"httpUrl\", \"url\"")
        }
        _ => bail!("MCP server \"{name}\" sets more than one of \"command\", \"httpUrl\", \"url\""),
    };
    Ok(ProjectMcpServer { name, transport })
}

#[derive(Debug, Deserialize)]
struct CodexConfigFile {
    #[serde(default)]
    mcp_servers: BTreeMap<String, CodexRawServer>,
}

#[derive(Debug, Deserialize)]
struct CodexRawServer {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    enabled: Option<toml::Value>,
}

fn convert_codex(name: String, raw: CodexRawServer) -> Result<ProjectMcpServer> {
    if !matches!(raw.enabled, None | Some(toml::Value::Boolean(_))) {
        bail!("MCP server \"{name}\" has non-boolean \"enabled\"");
    }
    let transport = match (raw.command, raw.url) {
        (Some(command), None) => ProjectMcpTransport::Stdio {
            command,
            args: raw.args,
            env: raw.env,
        },
        (None, Some(url)) => ProjectMcpTransport::Http {
            url,
            headers: raw.headers,
        },
        (None, None) => bail!("MCP server \"{name}\" has neither \"command\" nor \"url\""),
        (Some(_), Some(_)) => bail!("MCP server \"{name}\" sets both \"command\" and \"url\""),
    };
    Ok(ProjectMcpServer { name, transport })
}

fn read_codex_toml(file: File, path: &Path) -> Result<NativeRead> {
    let text = std::io::read_to_string(file)
        .with_context(|| format!("reading native MCP config at {}", path.display()))?;
    let parsed: CodexConfigFile = toml::from_str(&text)
        .with_context(|| format!("parsing native MCP config at {}", path.display()))?;
    let disabled_names = parsed
        .mcp_servers
        .iter()
        .filter(|(_, raw)| matches!(raw.enabled, Some(toml::Value::Boolean(false))))
        .map(|(name, _)| name.clone())
        .collect();
    let mut read = convert_tolerant(parsed.mcp_servers, path, convert_codex);
    read.disabled_names = disabled_names;
    Ok(read)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(servers: &[ProjectMcpServer]) -> Vec<&str> {
        servers.iter().map(|s| s.name.as_str()).collect()
    }

    fn resolved_names(servers: &[ResolvedMcpServer]) -> Vec<&str> {
        servers.iter().map(|s| s.def.name.as_str()).collect()
    }

    fn write(home: &Path, rel: &str, contents: &str) {
        let path = home.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    fn stdio_command(server: &ProjectMcpServer) -> &str {
        match &server.transport {
            ProjectMcpTransport::Stdio { command, .. } => command,
            other => panic!("expected stdio, got {other:?}"),
        }
    }

    fn layer(provenance: McpProvenance, json: &str) -> McpLayer {
        McpLayer {
            provenance,
            servers: super::super::project_mcp::parse_standard_mcp_servers(json).unwrap(),
        }
    }

    fn native_claude() -> McpProvenance {
        McpProvenance::AgentNative {
            agent: "claude".into(),
        }
    }

    /// A temp HOME with `CLAUDE_CONFIG_DIR` cleared so a developer's own export is not read.
    fn set_tmp_home() -> (tempfile::TempDir, crate::session::test_support::EnvGuard) {
        let dir = tempfile::tempdir().unwrap();
        let guard = crate::session::test_support::EnvGuard::unset(&["CLAUDE_CONFIG_DIR"])
            .and_set("HOME", dir.path())
            .and_set("XDG_CONFIG_HOME", dir.path().join(".config"));
        (dir, guard)
    }

    #[test]
    #[serial_test::serial]
    fn native_servers_follow_the_profile_home() {
        let (home, _env) = set_tmp_home();
        let office = home.path().join("office");
        write(
            home.path(),
            ".claude.json",
            r#"{"mcpServers":{"personal-docs":{"command":"/bin/true"}}}"#,
        );
        write(
            &office,
            ".claude.json",
            r#"{"mcpServers":{"office-docs":{"command":"/bin/true"}}}"#,
        );
        let assignment = format!("HOME={}", office.display());
        for (profile, entries, expected) in [
            ("office", vec![assignment.as_str()], "office-docs"),
            (
                "inherited",
                vec![assignment.as_str(), "HOME"],
                "personal-docs",
            ),
        ] {
            write(
                &crate::session::get_profile_dir(profile).unwrap(),
                "config.toml",
                &format!("environment = {entries:?}"),
            );
            let view = resolve_surface("claude", Some(profile), home.path(), None, None);
            assert_eq!(resolved_names(&view.effective), vec![expected], "{profile}");
        }
    }

    #[test]
    fn native_config_dir_precedence_follows_the_session_environment() {
        let p = |s: &str| Some(PathBuf::from(s));
        let daemon = || Some(std::ffi::OsString::from("/daemon"));
        let cases: [(&str, Option<PathBuf>, bool, &[(&str, &str)], _, _); 8] = [
            (
                "explicit wins",
                p("/explicit"),
                true,
                &[("CLAUDE_CONFIG_DIR", "/profile")],
                daemon(),
                p("/explicit"),
            ),
            (
                "profile beats daemon",
                None,
                true,
                &[("CLAUDE_CONFIG_DIR", "/profile")],
                daemon(),
                p("/profile"),
            ),
            (
                "relative ignored",
                None,
                true,
                &[("CLAUDE_CONFIG_DIR", "relative/dir")],
                daemon(),
                p("/daemon"),
            ),
            (
                "last entry wins",
                None,
                true,
                &[
                    ("CLAUDE_CONFIG_DIR", "/profile"),
                    ("CLAUDE_CONFIG_DIR", "/minted"),
                ],
                daemon(),
                p("/minted"),
            ),
            (
                "daemon fallback",
                None,
                true,
                &[("OTHER", "x")],
                daemon(),
                p("/daemon"),
            ),
            ("home default", None, true, &[], None, None),
            (
                "empty falls through",
                None,
                true,
                &[("CLAUDE_CONFIG_DIR", "")],
                daemon(),
                p("/daemon"),
            ),
            (
                "non-claude ignores env",
                None,
                false,
                &[("CLAUDE_CONFIG_DIR", "/profile")],
                daemon(),
                None,
            ),
        ];
        for (label, explicit, reads, env, daemon_env, expected) in cases {
            let env: Vec<_> = env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            assert_eq!(
                pick_native_config_dir(None, explicit, reads, &env, daemon_env),
                expected,
                "{label}"
            );
        }
        assert_eq!(
            pick_native_config_dir(
                p("/selected"),
                p("/explicit"),
                true,
                &[("CLAUDE_CONFIG_DIR".into(), "/session".into())],
                daemon(),
            ),
            p("/selected")
        );
    }

    #[test]
    fn resolve_merges_by_precedence_with_shadow_chain() {
        assert!(resolve(vec![]).is_empty());
        let profile = McpProvenance::Profile {
            name: "rust".into(),
        };
        let merged = resolve(vec![
            layer(
                native_claude(),
                r#"{ "mcpServers": { "fs": { "command": "n" }, "zebra": { "command": "z" } } }"#,
            ),
            layer(
                McpProvenance::Global,
                r#"{ "mcpServers": { "fs": { "command": "g" }, "alpha": { "command": "a" } } }"#,
            ),
            layer(
                profile.clone(),
                r#"{ "mcpServers": { "fs": { "command": "p" } } }"#,
            ),
        ]);
        assert_eq!(resolved_names(&merged), vec!["alpha", "fs", "zebra"]);
        let fs = &merged[1];
        assert_eq!(stdio_command(&fs.def), "p");
        assert_eq!(fs.provenance, profile);
        assert_eq!(fs.shadowed, vec![native_claude(), McpProvenance::Global]);
        assert_eq!(
            fs.redacted().shadowed,
            vec!["agent-native:claude", "global"]
        );
        assert_eq!(merged[1].redacted().provenance, "profile:rust");
    }

    #[test]
    fn redacted_view_and_summary_keep_names_drop_secret_values() {
        let merged = resolve(vec![layer(
            McpProvenance::Global,
            r#"{ "mcpServers": {
                "fs": { "command": "mcp-fs", "args": ["--root", "."], "env": { "TOKEN": "SUPER_SECRET_DO_NOT_LEAK" } },
                "remote": { "type": "http", "url": "https://e/mcp", "headers": { "Authorization": "Bearer HEADER_SECRET_DO_NOT_LEAK" } }
            } }"#,
        )]);
        assert_eq!(summarize(&merged), "fs(stdio), remote(http)");

        let stdio = merged[0].redacted();
        assert_eq!(stdio.transport, "stdio");
        assert_eq!(stdio.command.as_deref(), Some("mcp-fs"));
        assert_eq!(stdio.args, vec!["--root", "."]);
        assert_eq!(stdio.env_names, vec!["TOKEN"]);
        assert_eq!(stdio.provenance, "global");
        let remote = merged[1].redacted();
        assert_eq!(remote.transport, "http");
        assert_eq!(remote.url.as_deref(), Some("https://e/mcp"));
        assert_eq!(remote.header_names, vec!["Authorization"]);

        let json = serde_json::to_string(&[stdio, remote]).unwrap();
        assert!(!json.contains("SECRET_DO_NOT_LEAK"), "{json}");
    }

    #[test]
    #[serial_test::serial]
    fn surface_keep_on_removal_then_keep_or_drop() {
        let (home, _env) = set_tmp_home();
        let cwd = home.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let claude_json = home.path().join(".claude.json");
        std::fs::write(
            &claude_json,
            r#"{ "mcpServers": { "fs": { "command": "c" }, "kept": { "command": "k" }, "dropped": { "command": "d" } } }"#,
        )
        .unwrap();
        let view = resolve_surface("claude", None, &cwd, None, None);
        assert_eq!(view.effective.len(), 3);
        assert!(view.kept_on_removal.is_empty() && view.conflicts.is_empty() && !view.drift_paused);

        std::fs::write(
            &claude_json,
            r#"{ "mcpServers": { "fs": { "command": "c" } } }"#,
        )
        .unwrap();
        let view = resolve_surface("claude", None, &cwd, None, None);
        assert_eq!(resolved_names(&view.effective), vec!["fs"]);
        assert_eq!(
            resolved_names(&view.kept_on_removal),
            vec!["dropped", "kept"]
        );
        assert_eq!(
            view.kept_on_removal[0].provenance.label(),
            "kept-on-removal:claude"
        );

        let store = &view.native_store;
        assert!(super::super::mcp_state::keep_removed("claude", store, "kept").unwrap());
        super::super::mcp_state::forget_native("claude", store, "dropped").unwrap();
        let view = resolve_surface("claude", None, &cwd, None, None);
        assert!(view.kept_on_removal.is_empty());
        assert_eq!(resolved_names(&view.effective), vec!["fs", "kept"]);
        assert_eq!(view.effective[1].provenance, McpProvenance::Global);
    }

    /// Only the Claude reader honors `config_dir`, and an injected home ignores
    /// an ambient `CLAUDE_CONFIG_DIR`.
    #[test]
    fn native_claude_reads_config_dir_over_injected_home() {
        let home = tempfile::tempdir().unwrap();
        let config_dir = tempfile::tempdir().unwrap();
        let stray = tempfile::tempdir().unwrap();
        for (dir, name) in [
            (&home, "from-home"),
            (&config_dir, "from-config-dir"),
            (&stray, "from-env"),
        ] {
            write(
                dir.path(),
                ".claude.json",
                &format!(r#"{{ "mcpServers": {{ "{name}": {{ "command": "x" }} }} }}"#),
            );
        }
        let _guard = crate::session::test_support::EnvGuard::set(&[(
            "CLAUDE_CONFIG_DIR",
            stray.path().to_path_buf(),
        )]);
        let read = read_native("claude", home.path(), Some(config_dir.path()), None).unwrap();
        assert_eq!(names(&read.servers), vec!["from-config-dir"]);
        assert_eq!(
            names(&load_native_mcp_servers("claude", home.path()).unwrap()),
            vec!["from-home"]
        );
    }

    #[test]
    #[serial_test::serial]
    fn drift_is_kept_per_native_store() {
        use super::super::mcp_state::{forget_native, reconcile_agent};
        let (home, _env) = set_tmp_home();
        let [a, b] = ["a", "b"].map(|dir| home.path().join(dir));
        let reconcile = |dir: &Path, servers: &str| {
            write(
                dir,
                ".claude.json",
                &format!(r#"{{"mcpServers":{{{servers}}}}}"#),
            );
            let read = read_native("claude", home.path(), Some(dir), None).unwrap();
            (reconcile_agent("claude", &read).unwrap(), read.store)
        };
        reconcile(&a, r#""fs":{"command":"a"}"#);
        let (other, _) = reconcile(&b, r#""fs":{"command":"b"}"#);
        assert!(other.conflicts.is_empty() && other.removed.is_empty());

        let (gone_a, store_a) = reconcile(&a, "");
        reconcile(&b, "");
        assert_eq!(gone_a.removed.len(), 1);
        forget_native("claude", &store_a, "fs").unwrap();
        assert!(reconcile(&a, "").0.removed.is_empty());
        assert_eq!(reconcile(&b, "").0.removed.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_config_dir_shares_its_store_key() {
        let tmp = tempfile::tempdir().unwrap();
        let [real, link] = ["real", "link"].map(|dir| tmp.path().join(dir));
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let key =
            |dir: &Path| store_key(&native_config_path("claude", tmp.path(), Some(dir)).unwrap());
        assert_eq!(key(&link), key(&real));
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_config_symlink_keeps_its_target_store_key() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target.json");
        std::os::unix::fs::symlink("target.json", tmp.path().join(".claude.json")).unwrap();
        let key = || store_key(&native_config_path("claude", tmp.path(), None).unwrap());
        std::fs::write(&target, "{}").unwrap();
        let before = key();
        std::fs::remove_file(&target).unwrap();
        assert_eq!(key(), before);
        assert_eq!(Path::new(&before).file_name(), target.file_name());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_inside_a_link_target_resolves_while_its_target_is_away() {
        let tmp = tempfile::tempdir().unwrap();
        let [dirlink, away] = ["dirlink", "away/x"].map(|dir| tmp.path().join(dir));
        std::os::unix::fs::symlink(&away, &dirlink).unwrap();
        std::os::unix::fs::symlink(dirlink.join("file"), tmp.path().join(".claude.json")).unwrap();
        let key = || store_key(&native_config_path("claude", tmp.path(), None).unwrap());
        let during = key();
        std::fs::create_dir_all(&away).unwrap();
        assert_eq!(key(), during);
        assert_eq!(
            Path::new(&during),
            away.canonicalize().unwrap().join("file")
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_config_targets_have_distinct_store_keys() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        // APFS rejects non-UTF-8 file names, but not such a symlink target.
        let [a, b] = [("a", &b"t\xff"[..]), ("b", &b"t\xfe"[..])].map(|(dir, target)| {
            let dir = tmp.path().join(dir);
            std::fs::create_dir(&dir).unwrap();
            let target = tmp.path().join(std::ffi::OsStr::from_bytes(target));
            std::os::unix::fs::symlink(target, dir.join(".claude.json")).unwrap();
            store_key(&native_config_path("claude", tmp.path(), Some(&dir)).unwrap())
        });
        // Lossy keys of the two targets would be equal.
        assert!(a.starts_with("bytes:") && b.starts_with("bytes:"));
        assert_ne!(a, b);
    }

    #[cfg(unix)]
    #[test]
    fn an_unopenable_config_path_neither_reads_nor_keys_another_file() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "real.json",
            r#"{"mcpServers":{"fs":{"command":"c"}}}"#,
        );
        let link = tmp.path().join(".claude.json");
        std::os::unix::fs::symlink("missing/../real.json", &link).unwrap();
        let read = read_native("claude", tmp.path(), None, None).unwrap();
        assert!(read.servers.is_empty());
        assert_ne!(read.store, store_key(&tmp.path().join("real.json")));

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("real.json/", &link).unwrap();
        assert_ne!(store_key(&link), store_key(&tmp.path().join("real.json")));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_path_switched_during_a_read_never_crosses_stores() {
        let app = crate::session::test_support::isolate_app_dir();
        let root = app.path().canonicalize().unwrap();
        for name in ["a", "b"] {
            let native = format!(r#"{{"mcpServers":{{"{name}":{{"command":"c"}}}}}}"#);
            write(&root, name, &native);
        }
        let link = root.join(".claude.json");
        let point = |target: &str| {
            crate::session::test_support::remove_fixture_file_if_present(&link);
            std::os::unix::fs::symlink(target, &link).unwrap();
        };
        let read = |hook: &mut dyn FnMut(bool)| {
            point("a");
            read_native_bound("claude", link.clone(), None, hook).unwrap()
        };
        // Away and back around every open, to another file and to none.
        for away in ["b", "gone"] {
            let unbound = read(&mut |opened| point(if opened { "a" } else { away }));
            assert_eq!(unbound.store, "", "{away}");
            crate::session::mcp::mcp_state::reconcile_agent("claude", &unbound).unwrap();
        }
        let state = crate::session::get_app_dir()
            .unwrap()
            .join("mcp_state.json");
        assert!(!state.exists());

        let mut once = true;
        let bound = read(&mut |opened| {
            if opened && std::mem::take(&mut once) {
                point("b");
            }
        });
        assert_eq!(bound.store, store_key(&root.join("b")));
        assert_eq!(names(&bound.servers), ["b"]);
    }

    #[test]
    fn codex_reads_the_declared_config_dir_instead_of_home() {
        let home = tempfile::tempdir().unwrap();
        let declared = tempfile::tempdir().unwrap();
        write(
            home.path(),
            ".codex/config.toml",
            "[mcp_servers.home]\ncommand = \"h\"\n",
        );
        write(
            declared.path(),
            "config.toml",
            "[mcp_servers.declared]\ncommand = \"d\"\n",
        );
        let read = |dir: Option<&Path>| {
            read_native("codex", home.path(), dir, None)
                .unwrap()
                .servers
        };
        assert_eq!(names(&read(Some(declared.path()))), vec!["declared"]);
        assert_eq!(names(&read(None)), vec!["home"]);
    }

    #[test]
    #[serial_test::serial]
    fn codex_enabled_toggle_preserves_drift_and_restores_effective_server() {
        let (home, _env) = set_tmp_home();
        let cwd = home.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        for enabled in [true, false, true] {
            write(
                home.path(),
                ".codex/config.toml",
                &format!("[mcp_servers.toggle]\ncommand = \"toggle\"\nenabled = {enabled}\n"),
            );
            let view = resolve_surface("codex", None, &cwd, None, None);
            let expected: &[&str] = if enabled { &["toggle"] } else { &[] };
            assert_eq!(resolved_names(&view.effective), expected);
            assert!(view.kept_on_removal.is_empty());
            assert!(view.conflicts.is_empty(), "re-enabling must not conflict");
            assert!(!view.drift_paused);
        }
    }

    #[test]
    #[serial_test::serial]
    fn claude_disabled_servers_are_per_project_and_keep_drift_state() {
        let (home, _env) = set_tmp_home();
        let cwd = home.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let other = home.path().join("other");
        let servers = r#""mcpServers": {
            "fs": { "command": "mcp-fs" },
            "pagerduty": { "type": "http", "url": "https://e/mcp" }
        }"#;
        // (disabled list for `cwd`, disabled list for another project, expected forwarded)
        let cases: [(&str, &str, &[&str]); 4] = [
            ("[]", "[]", &["fs", "pagerduty"]),
            (r#"["pagerduty"]"#, "[]", &["fs"]),
            ("[]", r#"["pagerduty", "fs"]"#, &["fs", "pagerduty"]),
            (r#"["gone"]"#, "[]", &["fs", "pagerduty"]),
        ];
        for (mine, theirs, expected) in cases {
            write(
                home.path(),
                ".claude.json",
                &format!(
                    r#"{{ {servers}, "projects": {{
                        {cwd:?}: {{ "disabledMcpServers": {mine} }},
                        {other:?}: {{ "disabledMcpServers": {theirs} }}
                    }} }}"#
                ),
            );
            let view = resolve_surface("claude", None, &cwd, None, None);
            assert_eq!(resolved_names(&view.effective), expected);
            assert!(view.kept_on_removal.is_empty(), "disabled is not removed");
            assert!(view.conflicts.is_empty());
            assert!(!view.drift_paused);
        }

        write(home.path(), ".claude.json", &format!("{{ {servers} }}"));
        let view = resolve_surface("claude", None, &cwd, None, None);
        assert_eq!(resolved_names(&view.effective), ["fs", "pagerduty"]);
    }

    fn toggles(pairs: &[(&str, bool)]) -> super::super::mcp_toggle::McpToggles {
        pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }

    fn write_servers(path: PathBuf, servers: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!(r#"{{ "mcpServers": {{ {servers} }} }}"#)).unwrap();
    }

    fn row(key: &str, enabled: bool, decided_by: ToggleLayer) -> ToggleRow {
        ToggleRow {
            key: key.into(),
            kind: ToggleRowKind::Server,
            enabled,
            decided_by,
            stored: None,
            shadowed_by: None,
            unknown: false,
            plugin_status: None,
            loses_collision: false,
            inherited: None,
        }
    }

    fn plugin_row(
        key: &str,
        plugin_id: &str,
        enabled: bool,
        decided_by: ToggleLayer,
        status: Option<PluginListStatus>,
    ) -> ToggleRow {
        ToggleRow {
            kind: ToggleRowKind::PluginServer {
                plugin_id: plugin_id.into(),
            },
            plugin_status: status,
            ..row(key, enabled, decided_by)
        }
    }

    fn builtin_row(enabled: bool, decided_by: ToggleLayer) -> ToggleRow {
        ToggleRow {
            kind: ToggleRowKind::Builtin,
            ..row("aoe", enabled, decided_by)
        }
    }

    fn scope(profile: Option<&str>, toggles: OwnedToggleLayers) -> ToggleScope {
        ToggleScope {
            agent: "claude".into(),
            profile: profile.map(str::to_string),
            toggles,
            ..Default::default()
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn toggle_rows_list_owned_and_plugin_servers_with_the_deciding_layer() {
        use crate::acp::mcp_rewrite::test_support::SlotGuard;
        use crate::plugin::mcp_serve::test_support::{names, ServingRewriter};

        let (_home, _env) = set_tmp_home();
        write_servers(
            crate::session::get_app_dir().unwrap().join("mcp.json"),
            r#""docs": { "command": "d" },
               "hall": { "type": "http", "url": "https://hall", "_aoe": { "managed_by": "cityhall" } }"#,
        );
        write_servers(
            crate::session::get_profile_dir_path("work")
                .unwrap()
                .join("mcp.json"),
            r#""prof": { "command": "p" }"#,
        );
        let _slot = SlotGuard::install(ServingRewriter::new(
            vec![("acme.a", names(&["search"]))],
            false,
        ));

        let rows = toggle_rows(scope(
            Some("work"),
            OwnedToggleLayers {
                session: toggles(&[("plugin:acme.a/search", false)]),
                profile: toggles(&[("prof", false)]),
                global: toggles(&[("docs", false)]),
                ..Default::default()
            },
        ))
        .await
        .rows;

        assert_eq!(
            rows,
            [
                builtin_row(true, ToggleLayer::Default),
                row("docs", false, ToggleLayer::Global),
                row("hall", true, ToggleLayer::Default),
                plugin_row(
                    "plugin:acme.a/search",
                    "acme.a",
                    false,
                    ToggleLayer::Session,
                    Some(PluginListStatus::Offered)
                ),
                ToggleRow {
                    inherited: Some(ToggleDecision {
                        enabled: true,
                        decided_by: ToggleLayer::Default
                    }),
                    ..row("prof", false, ToggleLayer::Profile)
                },
            ]
        );
    }

    /// A custom agent that runs its base adapter through `agent_detect_as` gets the built-in
    /// `aoe` row the base gets, since a launch sends it the server. A tool no adapter serves
    /// follows the configured default agent, as a launch does.
    #[tokio::test]
    #[serial_test::serial]
    async fn toggle_rows_show_the_builtin_server_for_a_wrapper_of_an_agent_that_takes_credentials()
    {
        let (_home, _env) = set_tmp_home();
        crate::session::update_config(|c| {
            c.session
                .agent_detect_as
                .insert("work-omp".into(), "omp".into());
        })
        .unwrap();
        let keys = |scope: ToggleScope| async move {
            let rows = toggle_rows(scope).await.rows;
            rows.into_iter().map(|r| r.key).collect::<Vec<_>>()
        };
        let mut omp_wrapper = scope(None, OwnedToggleLayers::default());
        omp_wrapper.agent = "work-omp".into();
        assert!(keys(omp_wrapper).await.iter().any(|k| k == "aoe"));

        let mut opencode = scope(None, OwnedToggleLayers::default());
        opencode.agent = "opencode".into();
        assert!(!keys(opencode).await.iter().any(|k| k == "aoe"));

        // A tool no adapter serves picks the configured default, as a launch does.
        crate::session::update_config(|c| {
            c.acp.default_agent = Some("opencode".into());
        })
        .unwrap();
        let mut unsupported = scope(None, OwnedToggleLayers::default());
        unsupported.agent = "work-other".into();
        assert!(!keys(unsupported).await.iter().any(|k| k == "aoe"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn toggle_rows_mark_a_disabled_server_another_layer_still_supplies() {
        let (home, _env) = set_tmp_home();
        write_servers(
            crate::session::get_app_dir().unwrap().join("mcp.json"),
            r#""docs": { "command": "d" }, "git": { "command": "g" }"#,
        );
        write_servers(
            home.path().join(".claude.json"),
            r#""docs": { "command": "native" }, "git": { "command": "native" }"#,
        );

        let rows = toggle_rows(scope(
            None,
            OwnedToggleLayers {
                global: toggles(&[("docs", false)]),
                ..Default::default()
            },
        ))
        .await
        .rows;

        assert_eq!(
            rows,
            [
                builtin_row(true, ToggleLayer::Default),
                ToggleRow {
                    shadowed_by: Some(native_claude()),
                    ..row("docs", false, ToggleLayer::Global)
                },
                row("git", true, ToggleLayer::Default),
            ]
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn toggle_rows_follow_the_fail_closed_launch_decision() {
        let (_home, _env) = set_tmp_home();
        write_servers(
            crate::session::get_app_dir().unwrap().join("mcp.json"),
            r#""docs": { "command": "d" }, "git": { "command": "g" }"#,
        );
        let mut in_session = scope(
            None,
            OwnedToggleLayers {
                session: toggles(&[("git", true)]),
                unreadable: true,
                ..Default::default()
            },
        );
        in_session.session_id = Some("s1".into());
        let view = toggle_rows(in_session).await;
        assert!(view.layers_unreadable);
        let find = |key: &str| view.rows.iter().find(|r| r.key == key).unwrap();
        assert!(!find("docs").enabled);
        assert_eq!(find("docs").decided_by, ToggleLayer::Default);
        assert!(!find("aoe").enabled);
        let git = find("git");
        assert!(git.enabled);
        assert_eq!(git.decided_by, ToggleLayer::Session);
        assert!(
            !git.inherited.unwrap().enabled,
            "resetting would leave it off"
        );
    }

    #[test]
    #[serial_test::serial]
    fn toggle_rows_surface_drops_disabled_servers_from_effective() {
        let (home, _env) = set_tmp_home();
        let cwd = home.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        write_servers(
            crate::session::get_app_dir().unwrap().join("mcp.json"),
            r#""docs": { "command": "d" }, "git": { "command": "g" }"#,
        );
        crate::session::update_config(|c| c.mcp.toggles = toggles(&[("docs", false)])).unwrap();

        let view = resolve_surface("claude", None, &cwd, None, None);

        assert_eq!(resolved_names(&view.effective), ["git"]);
        assert_eq!(resolved_names(&view.disabled), ["docs"]);
        assert_eq!(view.disabled[0].provenance, McpProvenance::Global);
    }
}
