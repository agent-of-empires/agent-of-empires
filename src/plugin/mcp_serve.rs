//! Asks plugin workers which MCP servers a session gets.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use aoe_plugin_api::{
    is_valid_mcp_server_name, mcp_prefix, PluginManifest, MCP_SERVE_CAPABILITY,
    MCP_SERVE_MAX_PER_PLUGIN,
};
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::Value;

use crate::acp::mcp_rewrite::{
    context_params, McpCredentialVar, McpEnvRefs, McpRewriteContext, McpSandbox, PluginServed,
};
use crate::plugin::worker_call::WorkerCall;
use crate::plugin::worker_requests::{WorkerRef, WorkerRequestError};
use crate::session::mcp::daemon_endpoint::{plugin_route, PluginRoute};
use crate::session::mcp::plugin_socket as socket;
use crate::session::mcp::project_mcp::{ProjectMcpServer, ProjectMcpTransport};
use crate::session::mcp::session_credential::McpSessionSecret;

const METHOD: &str = "mcp.session.servers";
const LIST_METHOD: &str = "mcp.servers.list";
pub(crate) const CALLBACK_TIMEOUT: Duration = Duration::from_millis(5000);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedServer {
    pub plugin_id: String,
    pub name: String,
    pub entry_key: String,
    pub loses_collision: bool,
}

pub async fn servers_for_session<'a>(
    caller: Option<&dyn WorkerCall>,
    manifests: impl Iterator<Item = (&'a PluginManifest, &'a str)>,
    ctx: &McpRewriteContext,
) -> Vec<ServedServer> {
    servers_with_timeout(caller, manifests, ctx, CALLBACK_TIMEOUT).await
}

impl ServedServer {
    /// `prefix` keys the entry `<mcp_prefix(plugin id)>__<name>`, otherwise by the bare name.
    pub fn new(plugin_id: &str, name: String, prefix: bool) -> Self {
        let entry_key = if prefix {
            format!("{}__{}", mcp_prefix(plugin_id), name)
        } else {
            name.clone()
        };
        Self {
            plugin_id: plugin_id.to_string(),
            name,
            entry_key,
            loses_collision: false,
        }
    }

    /// Keyed under its plugin's own prefix.
    pub fn prefixed(&self) -> bool {
        self.entry_key != self.name
    }

    /// The server part of its endpoint and credential, so a request tells which entry it is.
    fn segment(&self) -> String {
        let mark = if self.prefixed() { "" } else { BARE_MARK };
        format!("{}{mark}", self.name)
    }
}

/// Ends the segment of a bare-keyed entry; no server name can hold it.
const BARE_MARK: &str = "~";

/// The server a minted entry's transport reaches, from either route `plugin_entries` writes.
pub fn served_name(transport: &ProjectMcpTransport) -> Option<&str> {
    let segment = match transport {
        ProjectMcpTransport::Http { url, .. } => url.rsplit('/').next(),
        ProjectMcpTransport::Stdio { args, .. } => args.last().map(String::as_str),
        ProjectMcpTransport::Sse { .. } => None,
    }?;
    Some(parse_segment(segment).0)
}

/// The server name in an endpoint segment, and whether its entry is bare-keyed.
pub fn parse_segment(segment: &str) -> (&str, bool) {
    match segment.strip_suffix(BARE_MARK) {
        Some(name) => (name, true),
        None => (segment, false),
    }
}

/// Serde default for the `prefix` flag of a served entry.
pub(crate) const fn prefix_by_default() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    #[serde(default = "prefix_by_default")]
    prefix: bool,
}

/// One plugin's entries with valid names, in reply order.
fn parse_names(reply: Value) -> Result<Vec<Entry>, serde_json::Error> {
    // A derived struct also accepts a positional array, so require objects explicitly.
    if reply
        .as_array()
        .is_some_and(|l| l.iter().any(|e| !e.is_object()))
    {
        return Err(serde::de::Error::custom("entries must be objects"));
    }
    let entries: Vec<Entry> = serde_json::from_value(reply)?;
    Ok(entries
        .into_iter()
        .filter(|e| is_valid_mcp_server_name(&e.name))
        .collect())
}

/// The offers for the first capped distinct keys in reply order, every distinct variant of an
/// admitted key kept so collisions between different offers stay visible.
fn offered_by_key(plugin_id: &str, entries: Vec<Entry>) -> Vec<ServedServer> {
    let mut offered: Vec<ServedServer> = Vec::new();
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for Entry { name, prefix } in entries {
        let entry = ServedServer::new(plugin_id, name, prefix);
        if !is_valid_mcp_server_name(&entry.entry_key)
            || offered
                .iter()
                .any(|s| s.entry_key == entry.entry_key && s.name == entry.name)
        {
            continue;
        }
        if keys.contains(&entry.entry_key) {
            offered.push(entry);
        } else if keys.len() < MCP_SERVE_MAX_PER_PLUGIN {
            keys.insert(entry.entry_key.clone());
            offered.push(entry);
        }
    }
    offered
}

fn collision_rank(s: &ServedServer) -> (bool, &str) {
    (!s.prefixed(), &s.plugin_id)
}

fn mark_collision_losers(offered: &mut [ServedServer], enabled: impl Fn(&ServedServer) -> bool) {
    let flags: Vec<bool> = offered
        .iter()
        .map(|s| {
            offered.iter().any(|o| {
                o.entry_key == s.entry_key && enabled(o) && collision_rank(o) < collision_rank(s)
            })
        })
        .collect();
    for (s, loses) in offered.iter_mut().zip(flags) {
        s.loses_collision = loses;
    }
}

async fn ask(
    caller: &dyn WorkerCall,
    worker: WorkerRef<'_>,
    ctx: &McpRewriteContext,
    timeout: Duration,
) -> Option<Vec<Entry>> {
    // The outer timeout bounds a caller that ignores the `call` argument.
    let reply = tokio::time::timeout(
        timeout,
        caller.call(worker, METHOD, context_params(ctx), timeout),
    )
    .await;
    let names = match reply {
        Ok(Ok(value)) => parse_names(value).ok(),
        Ok(Err(WorkerRequestError::MethodNotFound)) => return Some(Vec::new()),
        Ok(Err(_)) | Err(_) => None,
    };
    if names.is_none() {
        crate::acp::mcp_rewrite::note_unanswered();
    }
    if names.is_none() && !crate::acp::mcp_rewrite::probing() {
        caller.report_serve_failure(
            worker.plugin_id,
            "The plugin did not return a valid MCP server list; its servers are skipped for this session.",
        );
    }
    names
}

async fn servers_with_timeout<'a>(
    caller: Option<&dyn WorkerCall>,
    manifests: impl Iterator<Item = (&'a PluginManifest, &'a str)>,
    ctx: &McpRewriteContext,
    timeout: Duration,
) -> Vec<ServedServer> {
    let Some(caller) = caller else {
        return Vec::new();
    };
    let ids = serving_plugins(manifests);

    let replies = join_all(ids.iter().map(|&(plugin_id, manifest_hash)| {
        let worker = WorkerRef {
            plugin_id,
            manifest_hash,
        };
        ask(caller, worker, ctx, timeout)
    }))
    .await;
    let mut served: Vec<ServedServer> = Vec::new();
    for ((id, _), entries) in ids.iter().zip(replies) {
        served.extend(
            offered_by_key(id, entries.unwrap_or_default())
                .into_iter()
                .filter(|s| session_enabled(ctx, s)),
        );
    }

    served.sort_by(|a, b| {
        (&a.plugin_id, &a.name, &a.entry_key).cmp(&(&b.plugin_id, &b.name, &b.entry_key))
    });

    let (served, losers) = drop_collisions(served);
    for (id, keys) in losers {
        if crate::acp::mcp_rewrite::probing() {
            break;
        }
        caller.report_serve_failure(
            &id,
            &format!(
                "These MCP server keys collide with another plugin's servers and are skipped for this session: {}.",
                keys.join(", ")
            ),
        );
    }
    served
}

pub(crate) fn session_enabled(ctx: &McpRewriteContext, served: &ServedServer) -> bool {
    ctx.toggles
        .enabled(&crate::session::mcp::mcp_toggle::plugin_key(
            &served.plugin_id,
            &served.name,
        ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginListStatus {
    Offered,
    NoAnswer,
    NotRunning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginListing {
    pub plugin_id: String,
    pub status: PluginListStatus,
    pub servers: Vec<ServedServer>,
}

fn listing_params(ctx: &McpRewriteContext) -> Value {
    let mut params = context_params(ctx);
    if ctx.session_id.is_empty() {
        if let Some(map) = params.as_object_mut() {
            map.remove("session_id");
        }
    }
    params
}

pub async fn list_with<'a>(
    caller: Option<&dyn WorkerCall>,
    manifests: impl Iterator<Item = (&'a PluginManifest, &'a str)>,
    ctx: &McpRewriteContext,
    timeout: Duration,
) -> Vec<PluginListing> {
    let ids = serving_plugins(manifests);
    let answers = join_all(ids.iter().map(|&(plugin_id, manifest_hash)| async move {
        let Some(caller) = caller else {
            return Err(PluginListStatus::NotRunning);
        };
        let worker = WorkerRef {
            plugin_id,
            manifest_hash,
        };
        let ticket = caller.new_ticket();
        let reply = tokio::time::timeout(
            timeout,
            caller.call_as(
                &ticket,
                worker,
                LIST_METHOD,
                listing_params(ctx),
                Duration::ZERO,
                timeout,
            ),
        )
        .await;
        match reply {
            Ok(Ok(value)) => parse_names(value)
                .ok()
                .filter(|entries| !entries.is_empty())
                .ok_or(PluginListStatus::NoAnswer),
            Ok(Err(WorkerRequestError::NoWorker)) => Err(PluginListStatus::NotRunning),
            Ok(Err(_)) | Err(_) => Err(PluginListStatus::NoAnswer),
        }
    }))
    .await;
    let mut offered: Vec<ServedServer> = Vec::new();
    let mut listings: Vec<PluginListing> = Vec::new();
    for ((plugin_id, _), answer) in ids.iter().zip(answers) {
        let status = match answer {
            Ok(entries) => {
                offered.extend(offered_by_key(plugin_id, entries));
                PluginListStatus::Offered
            }
            Err(status) => status,
        };
        listings.push(PluginListing {
            plugin_id: plugin_id.to_string(),
            status,
            servers: Vec::new(),
        });
    }
    offered.sort_by(|a, b| {
        (&a.plugin_id, &a.name, &a.entry_key).cmp(&(&b.plugin_id, &b.name, &b.entry_key))
    });
    mark_collision_losers(&mut offered, |s| session_enabled(ctx, s));
    for served in offered {
        if let Some(listing) = listings
            .iter_mut()
            .find(|l| l.plugin_id == served.plugin_id)
        {
            listing.servers.push(served);
        }
    }
    listings
}

pub async fn list_plugin_servers(
    agent: &str,
    profile: Option<&str>,
    cwd: Option<&std::path::Path>,
    session: Option<&str>,
    toggles: &crate::session::mcp::mcp_toggle::OwnedToggleLayers,
    sandbox: Option<McpSandbox>,
) -> Vec<PluginListing> {
    let ctx = McpRewriteContext {
        session_id: session.unwrap_or_default().to_string(),
        agent: agent.to_string(),
        sandbox,
        profile: profile.map(str::to_string),
        cwd: cwd.map(Into::into).unwrap_or_default(),
        plugin_served: Vec::new(),
        unreachable_notified: Vec::new(),
        ignores_mcp_servers: false,
        env_refs: crate::acp::agent_profiles::resolve(agent).mcp_env_refs,
        toggles: toggles.clone(),
    };
    crate::acp::mcp_rewrite::listed_servers(&ctx).await
}

fn serving_plugins<'a>(
    manifests: impl Iterator<Item = (&'a PluginManifest, &'a str)>,
) -> Vec<(&'a str, &'a str)> {
    let mut ids: Vec<(&str, &str)> = manifests
        .filter(|(m, _)| m.runtime.is_some())
        .filter(|(m, _)| {
            m.capabilities
                .iter()
                .any(|c| c.as_str() == MCP_SERVE_CAPABILITY)
        })
        .map(|(m, hash)| (m.id.as_str(), hash))
        .collect();
    ids.sort_unstable();
    ids.dedup_by_key(|(id, _)| *id);
    ids
}

/// The plugin entries for a session, and the plugins told it cannot reach them.
/// Workers are asked even without a route, so only plugins that offered servers are told.
pub async fn session_plugin_entries(ctx: &McpRewriteContext) -> (Vec<PluginServed>, Vec<String>) {
    if ctx.ignores_mcp_servers {
        return (Vec::new(), Vec::new());
    }
    let served = crate::acp::mcp_rewrite::served_servers(ctx).await;
    let refs = minting_refs(ctx.env_refs);
    let endpoint = crate::session::mcp::daemon_endpoint::daemon_endpoint();
    match plugin_route(endpoint.as_deref(), ctx.sandbox_socket()) {
        Ok((secret, route)) => (
            plugin_entries(secret, refs, route, &ctx.session_id, &served),
            Vec::new(),
        ),
        Err(cause) => {
            let mut plugins: Vec<String> = served.into_iter().map(|s| s.plugin_id).collect();
            plugins.dedup();
            for plugin_id in &plugins {
                crate::acp::mcp_rewrite::report_serve_failure(plugin_id, cause.notice());
            }
            (Vec::new(), plugins)
        }
    }
}

/// The reference style to mint entries with. Launch drops and reports every entry for an agent
/// that takes none before projecting, so its style never reaches the agent.
pub(crate) fn minting_refs(env_refs: Option<McpEnvRefs>) -> McpEnvRefs {
    env_refs.unwrap_or(McpEnvRefs::Braced)
}

/// One entry per served server, authenticated with the credential for exactly that server,
/// which the entry names by reference and `PluginServed::credential` carries by value.
pub fn plugin_entries(
    secret: &McpSessionSecret,
    refs: McpEnvRefs,
    route: PluginRoute<'_>,
    session_id: &str,
    served: &[ServedServer],
) -> Vec<PluginServed> {
    // Plugin ids and validated server names are URL-path safe as they are.
    served
        .iter()
        .map(|s| {
            let segment = s.segment();
            let value = secret.plugin_server_credential_for(&s.plugin_id, &segment, session_id);
            let (minted, transport) = match route {
                PluginRoute::Http(base_url) => {
                    let minted = refs.authorization(&value);
                    let transport = ProjectMcpTransport::Http {
                        url: format!("{base_url}/mcp/plugins/{}/{segment}", s.plugin_id),
                        headers: [
                            ("Authorization".to_string(), minted.text.clone()),
                            ("X-AoE-Session".to_string(), session_id.to_string()),
                        ]
                        .into(),
                    };
                    (minted, transport)
                }
                PluginRoute::Socket => {
                    let minted = refs.stdio_env(&value);
                    let transport = ProjectMcpTransport::Stdio {
                        command: "node".to_string(),
                        args: vec![
                            socket::container_forwarder(),
                            socket::container_socket(),
                            s.plugin_id.clone(),
                            segment,
                        ],
                        env: [
                            (socket::TOKEN_ENV.to_string(), minted.text.clone()),
                            (socket::SESSION_ENV.to_string(), session_id.to_string()),
                        ]
                        .into(),
                    };
                    (minted, transport)
                }
            };
            PluginServed {
                plugin_id: s.plugin_id.clone(),
                credential: McpCredentialVar::for_entry(
                    s.entry_key.clone(),
                    transport.clone(),
                    minted,
                ),
                server: ProjectMcpServer {
                    name: s.entry_key.clone(),
                    transport,
                },
            }
        })
        .collect()
}

/// The key of the daemon's own MCP server in a session's set, and the id its provenance
/// carries.
pub const AOE_SERVER_KEY: &str = "aoe";

/// The daemon's own `/mcp` server for one session, authenticated with that session's scoped
/// credential, over HTTP: the host URL for a host session, the sandbox URL for a sandbox. The
/// plugin socket never carries it, since that forwarder serves plugin endpoints only, so a
/// sandbox without a sandbox URL gets none even when the socket is reachable.
pub fn aoe_entry(
    endpoint: Option<&crate::session::mcp::daemon_endpoint::DaemonEndpoint>,
    sandbox: Option<crate::session::mcp::daemon_endpoint::SandboxSocket>,
    session_id: &str,
    refs: McpEnvRefs,
) -> Option<PluginServed> {
    let endpoint = endpoint.filter(|e| e.mcp)?;
    let base_url = match sandbox {
        None => endpoint.host_url.as_deref()?,
        Some(_) => endpoint.sandbox_url.as_deref()?,
    };
    let secret = &endpoint.secret;
    let value = secret.scoped_mcp_credential_for(session_id);
    let minted = refs.authorization(&value);
    let transport = ProjectMcpTransport::Http {
        url: format!("{base_url}/mcp"),
        headers: [
            ("Authorization".to_string(), minted.text.clone()),
            ("X-AoE-Session".to_string(), session_id.to_string()),
        ]
        .into(),
    };
    Some(PluginServed {
        plugin_id: AOE_SERVER_KEY.to_string(),
        credential: McpCredentialVar::for_entry(
            AOE_SERVER_KEY.to_string(),
            transport.clone(),
            minted,
        ),
        server: ProjectMcpServer {
            name: AOE_SERVER_KEY.to_string(),
            transport,
        },
    })
}

/// Prefix of the environment variables that carry minted plugin credentials.
pub(crate) const CREDENTIAL_VAR_PREFIX: &str = "AOE_PLUGIN_MCP_CRED_";

/// Prefix for an agent that takes the whole value as the reference. `AUTH` makes omp treat the
/// variable as an inherited credential when it decides which stdio servers it may share
/// between sessions, so a process started by one session never serves another.
pub(crate) const WHOLE_VALUE_VAR_PREFIX: &str = "AOE_PLUGIN_MCP_CRED_AUTH_";

/// The variable holding one minted credential. Derived from the credential, a 256-bit
/// secret, so the name cannot be computed from public data such as plugin and server names;
/// it is unique per (plugin, server, session) and the same on every launch.
pub(crate) fn credential_var_name(credential: &str) -> String {
    var_name(CREDENTIAL_VAR_PREFIX, credential)
}

/// The variable holding one minted credential for an agent that takes a whole value as the
/// reference. Derived from the variable's value, so the HTTP header and the bare socket token
/// of one credential get different names.
pub(crate) fn whole_value_var_name(value: &str) -> String {
    var_name(WHOLE_VALUE_VAR_PREFIX, value)
}

fn var_name(prefix: &str, credential: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(credential.as_bytes());
    let tag: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix}{tag}")
}

/// A key several plugins produce goes to a prefixed entry over an unprefixed one, so no
/// plugin can take another's namespace, then to the lowest plugin id, since serving has no
/// `order`. Returns the survivors and each losing plugin's lost keys.
fn drop_collisions(
    served: Vec<ServedServer>,
) -> (Vec<ServedServer>, BTreeMap<String, Vec<String>>) {
    let mut winner: HashMap<String, (bool, String)> = HashMap::new();
    for s in &served {
        let (bare, plugin_id) = collision_rank(s);
        let best = winner
            .entry(s.entry_key.clone())
            .or_insert_with(|| (bare, plugin_id.to_string()));
        if (bare, plugin_id) < (best.0, best.1.as_str()) {
            *best = (bare, plugin_id.to_string());
        }
    }
    let mut losers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let kept = served
        .into_iter()
        .filter(|s| {
            let (bare, plugin_id) = collision_rank(s);
            let best = &winner[&s.entry_key];
            let won = (bare, plugin_id) == (best.0, best.1.as_str());
            if !won && best.1 != s.plugin_id {
                losers
                    .entry(s.plugin_id.clone())
                    .or_default()
                    .push(s.entry_key.clone());
            }
            won
        })
        .collect();
    (kept, losers)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::acp::mcp_rewrite::{McpEntry, McpRewriter, RewriteError, RewriteFuture};
    use crate::plugin::worker_requests::CallTicket;
    use crate::session::mcp::project_mcp::ProjectMcpServer;
    use futures_util::future::BoxFuture;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::Mutex;

    pub(crate) type Reply = Result<Value, WorkerRequestError>;

    #[derive(Default)]
    pub(crate) struct FakeCaller {
        /// Missing plugin: the call never resolves.
        replies: Mutex<HashMap<String, Reply>>,
        pub(crate) calls: Mutex<Vec<(String, Value)>>,
        pub(crate) start_waits: Mutex<Vec<Duration>>,
        pub(crate) failures: Mutex<Vec<String>>,
        pub(crate) notices: Mutex<Vec<(String, String)>>,
    }

    impl FakeCaller {
        pub(crate) fn with(replies: Vec<(&str, Reply)>) -> Self {
            Self {
                replies: Mutex::new(replies.into_iter().map(|(p, r)| (p.into(), r)).collect()),
                ..Self::default()
            }
        }
    }

    impl WorkerCall for FakeCaller {
        fn call<'a>(
            &'a self,
            worker: WorkerRef<'a>,
            method: &'a str,
            params: Value,
            _timeout: Duration,
        ) -> BoxFuture<'a, Reply> {
            assert!(matches!(method, "mcp.session.servers" | "mcp.servers.list"));
            assert_eq!(worker.manifest_hash, "sha256:h");
            let plugin_id = worker.plugin_id;
            self.calls.lock().unwrap().push((plugin_id.into(), params));
            match self.replies.lock().unwrap().remove(plugin_id) {
                Some(reply) => Box::pin(async move { reply }),
                None => Box::pin(std::future::pending()),
            }
        }

        fn new_ticket(&self) -> CallTicket {
            CallTicket::new("h-test".into())
        }

        fn call_as<'a>(
            &'a self,
            _ticket: &'a CallTicket,
            worker: WorkerRef<'a>,
            method: &'a str,
            params: Value,
            start_wait: Duration,
            timeout: Duration,
        ) -> BoxFuture<'a, Reply> {
            assert_eq!(method, "mcp.servers.list");
            self.start_waits.lock().unwrap().push(start_wait);
            self.call(worker, method, params, timeout)
        }

        fn notify_sent<'a>(
            &'a self,
            _ticket: &'a CallTicket,
            _method: &'a str,
            _params: Value,
        ) -> BoxFuture<'a, bool> {
            unreachable!()
        }

        fn report_failure(&self, _plugin_id: &str, _message: &str) {
            unreachable!()
        }

        fn report_serve_failure(&self, plugin_id: &str, _message: &str) {
            self.failures.lock().unwrap().push(plugin_id.into());
        }

        fn report_serve_notice(&self, plugin_id: &str, message: &str) {
            self.notices
                .lock()
                .unwrap()
                .push((plugin_id.into(), message.into()));
        }
    }

    /// Manifest validation already rejects `mcp.serve` without a runtime worker.
    pub(crate) fn manifest(id: &str, serve: bool) -> PluginManifest {
        let caps = if serve {
            "\"runtime.worker\", \"mcp.serve\""
        } else {
            "\"runtime.worker\""
        };
        PluginManifest::from_toml_str(&format!(
            "id = \"{id}\"\nname = \"N\"\nversion = \"1.0.0\"\napi_version = 26\ncapabilities = [{caps}]\n\n[runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n"
        ))
        .unwrap()
    }

    pub(crate) fn names(list: &[&str]) -> Reply {
        Ok(Value::Array(
            list.iter().map(|n| json!({"name": n})).collect(),
        ))
    }

    /// Serves through the real callback against a fake worker, records each hook request,
    /// and passes the servers through (or fails the hook).
    pub(crate) struct ServingRewriter {
        caller: FakeCaller,
        manifests: Vec<PluginManifest>,
        fail_hook: bool,
        edit: Option<fn(Vec<ProjectMcpServer>) -> Vec<ProjectMcpServer>>,
        pub(crate) requests: Mutex<Vec<Value>>,
        skipped: Mutex<Vec<(String, String)>>,
    }

    impl ServingRewriter {
        pub(crate) fn new(replies: Vec<(&str, Reply)>, fail_hook: bool) -> std::sync::Arc<Self> {
            Self::build(replies, fail_hook, None)
        }

        pub(crate) fn call_params(&self) -> Vec<(String, Value)> {
            self.caller.calls.lock().unwrap().clone()
        }

        /// Like `new`, but the hook returns `edit(servers)` instead of the servers it got.
        pub(crate) fn editing(
            replies: Vec<(&str, Reply)>,
            edit: fn(Vec<ProjectMcpServer>) -> Vec<ProjectMcpServer>,
        ) -> std::sync::Arc<Self> {
            Self::build(replies, false, Some(edit))
        }

        fn build(
            replies: Vec<(&str, Reply)>,
            fail_hook: bool,
            edit: Option<fn(Vec<ProjectMcpServer>) -> Vec<ProjectMcpServer>>,
        ) -> std::sync::Arc<Self> {
            let manifests = replies.iter().map(|(id, _)| manifest(id, true)).collect();
            std::sync::Arc::new(Self {
                caller: FakeCaller::with(replies),
                manifests,
                fail_hook,
                edit,
                requests: Mutex::new(Vec::new()),
                skipped: Mutex::new(Vec::new()),
            })
        }

        pub(crate) fn worker_calls(&self) -> usize {
            self.caller.calls.lock().unwrap().len()
        }

        pub(crate) fn notices(&self) -> Vec<(String, String)> {
            self.caller.notices.lock().unwrap().clone()
        }

        /// The `report_serve_failure` calls, `(plugin, message)`.
        pub(crate) fn skipped(&self) -> Vec<(String, String)> {
            self.skipped.lock().unwrap().clone()
        }
    }

    impl McpRewriter for ServingRewriter {
        fn rewrite<'a>(
            &'a self,
            ctx: &'a McpRewriteContext,
            servers: Vec<ProjectMcpServer>,
        ) -> RewriteFuture<'a> {
            let entries: Vec<McpEntry> = servers.iter().cloned().map(McpEntry::from).collect();
            let contributors = crate::acp::mcp_rewrite::initial_contributors(ctx, &servers);
            self.requests
                .lock()
                .unwrap()
                .push(crate::acp::mcp_rewrite::request_params(
                    ctx,
                    &entries,
                    &contributors,
                ));
            let out = if self.fail_hook {
                Err(RewriteError {
                    plugin: "acme.hook".into(),
                    cause: "failed".into(),
                })
            } else {
                Ok(self
                    .edit
                    .map_or(servers.clone(), |edit| edit(servers))
                    .into())
            };
            Box::pin(std::future::ready(out))
        }

        fn served_servers<'a>(
            &'a self,
            ctx: &'a McpRewriteContext,
        ) -> BoxFuture<'a, Vec<ServedServer>> {
            Box::pin(servers_for_session(
                Some(&self.caller),
                self.manifests.iter().map(|m| (m, "sha256:h")),
                ctx,
            ))
        }

        fn list_served<'a>(
            &'a self,
            ctx: &'a McpRewriteContext,
        ) -> BoxFuture<'a, Vec<PluginListing>> {
            Box::pin(list_with(
                Some(&self.caller),
                self.manifests.iter().map(|m| (m, "sha256:h")),
                ctx,
                CALLBACK_TIMEOUT,
            ))
        }

        fn report_serve_notice(&self, plugin_id: &str, message: &str) {
            self.caller.report_serve_notice(plugin_id, message);
        }

        fn report_serve_failure(&self, plugin_id: &str, message: &str) {
            self.skipped
                .lock()
                .unwrap()
                .push((plugin_id.into(), message.into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::acp::mcp_rewrite::McpSandbox;
    use serde_json::json;

    fn ctx(sandboxed: bool) -> McpRewriteContext {
        McpRewriteContext {
            session_id: "s1".into(),
            agent: "claude".into(),
            sandbox: sandboxed.then(|| McpSandbox {
                container_workdir: Some("/work".into()),
                mounts: Vec::new(),
                plugin_socket: crate::session::mcp::daemon_endpoint::SandboxSocket::Reachable,
            }),
            profile: Some("p".into()),
            cwd: "/w".into(),
            plugin_served: Vec::new(),
            unreachable_notified: Vec::new(),
            ignores_mcp_servers: false,
            env_refs: Some(crate::acp::mcp_rewrite::McpEnvRefs::Braced),
            toggles: Default::default(),
        }
    }

    async fn run(
        caller: &FakeCaller,
        manifests: &[PluginManifest],
        timeout: Duration,
    ) -> Vec<ServedServer> {
        servers_with_timeout(
            Some(caller),
            manifests.iter().map(|m| (m, "sha256:h")),
            &ctx(false),
            timeout,
        )
        .await
    }

    const SHORT: Duration = Duration::from_millis(50);

    fn keys(out: &[ServedServer]) -> Vec<&str> {
        out.iter().map(|s| s.entry_key.as_str()).collect()
    }

    /// `prefix` defaults to true; `false` keys the entry by the bare name. Dedup is by key.
    #[tokio::test]
    async fn prefix_chooses_the_entry_key() {
        let cases = [
            ("default", json!([{"name": "a"}]), vec![("a", "acme_a__a")]),
            (
                "explicit true",
                json!([{"name": "a", "prefix": true}]),
                vec![("a", "acme_a__a")],
            ),
            (
                "explicit false",
                json!([{"name": "a", "prefix": false}]),
                vec![("a", "a")],
            ),
            (
                "both forms are distinct keys",
                json!([{"name": "a", "prefix": false}, {"name": "a"}]),
                vec![("a", "a"), ("a", "acme_a__a")],
            ),
            (
                "same key twice",
                json!([{"name": "a", "prefix": false}, {"name": "a", "prefix": false}]),
                vec![("a", "a")],
            ),
            (
                "prefixed beats unprefixed on one key, prefixed first",
                json!([{"name": "x"}, {"name": "acme_a__x", "prefix": false}]),
                vec![("x", "acme_a__x")],
            ),
            (
                "prefixed beats unprefixed on one key, unprefixed first",
                json!([{"name": "acme_a__x", "prefix": false}, {"name": "x"}]),
                vec![("x", "acme_a__x")],
            ),
        ];
        for (label, reply, want) in cases {
            let caller = FakeCaller::with(vec![("acme.a", Ok(reply))]);
            let out = run(&caller, &[manifest("acme.a", true)], CALLBACK_TIMEOUT).await;
            let got: Vec<(&str, &str)> = out
                .iter()
                .map(|s| (s.name.as_str(), s.entry_key.as_str()))
                .collect();
            assert_eq!(got, want, "{label}");
            assert!(out.iter().all(|s| s.plugin_id == "acme.a"), "{label}");
            assert!(caller.failures.lock().unwrap().is_empty(), "{label}");
        }
    }

    #[tokio::test]
    async fn invalid_names_are_dropped_and_duplicates_deduped() {
        let caller = FakeCaller::with(vec![(
            "acme.a",
            names(&["ok", "bad name", "a/b", "ok", ""]),
        )]);
        let out = run(&caller, &[manifest("acme.a", true)], CALLBACK_TIMEOUT).await;
        assert_eq!(keys(&out), ["acme_a__ok"]);
    }

    #[tokio::test]
    async fn only_the_first_64_valid_names_are_kept() {
        let all: Vec<String> = (0..65).map(|i| format!("s{i:02}")).collect();
        let refs: Vec<&str> = all.iter().map(String::as_str).collect();
        let caller = FakeCaller::with(vec![("acme.a", names(&refs))]);
        let out = run(&caller, &[manifest("acme.a", true)], CALLBACK_TIMEOUT).await;
        assert_eq!(out.len(), 64);
        assert!(out.iter().all(|s| s.name != "s64"));
    }

    #[tokio::test]
    async fn failures_contribute_nothing_and_notify_once() {
        let cases: Vec<(&str, Option<Reply>)> = vec![
            ("error", Some(Err(WorkerRequestError::Rejected))),
            ("no worker", Some(Err(WorkerRequestError::NoWorker))),
            ("superseded", Some(Err(WorkerRequestError::Superseded))),
            ("timeout", None),
            ("not an array", Some(Ok(json!({"name": "a"})))),
            ("string entries", Some(Ok(json!(["a"])))),
            (
                "unknown field",
                Some(Ok(json!([{"name": "a", "url": "x"}]))),
            ),
            ("positional entry", Some(Ok(json!([["a", false]])))),
            ("missing name", Some(Ok(json!([{}])))),
            (
                "shadow is no longer a field",
                Some(Ok(json!([{"name": "a", "shadow": true}]))),
            ),
            (
                "prefix not a bool",
                Some(Ok(json!([{"name": "a", "prefix": "no"}]))),
            ),
            (
                "prefix null",
                Some(Ok(json!([{"name": "a", "prefix": null}]))),
            ),
        ];
        for (label, reply) in cases {
            let replies = reply.map(|r| vec![("acme.a", r)]).unwrap_or_default();
            let caller = FakeCaller::with(replies);
            let out = run(&caller, &[manifest("acme.a", true)], SHORT).await;
            assert!(out.is_empty(), "{label}");
            assert_eq!(*caller.failures.lock().unwrap(), ["acme.a"], "{label}");
        }
    }

    /// A rewrite-only worker that never implemented the method offers nothing, silently.
    #[tokio::test]
    async fn method_not_found_offers_nothing_without_notification() {
        let caller = FakeCaller::with(vec![
            ("acme.a", Err(WorkerRequestError::MethodNotFound)),
            ("acme.b", Err(WorkerRequestError::Rejected)),
        ]);
        let ms = [manifest("acme.a", true), manifest("acme.b", true)];
        let out = run(&caller, &ms, CALLBACK_TIMEOUT).await;
        assert!(out.is_empty());
        assert_eq!(*caller.failures.lock().unwrap(), ["acme.b"]);
    }

    #[tokio::test]
    async fn one_failing_plugin_does_not_affect_another() {
        let caller = FakeCaller::with(vec![
            ("acme.bad", Err(WorkerRequestError::Rejected)),
            ("acme.good", names(&["g"])),
        ]);
        let ms = [manifest("acme.bad", true), manifest("acme.good", true)];
        let out = run(&caller, &ms, CALLBACK_TIMEOUT).await;
        assert_eq!(keys(&out), ["acme_good__g"]);
        assert_eq!(*caller.failures.lock().unwrap(), ["acme.bad"]);
    }

    #[tokio::test]
    async fn request_params_describe_the_session() {
        let caller = FakeCaller::with(vec![("acme.a", names(&[]))]);
        let ms = [manifest("acme.a", true)];
        servers_with_timeout(
            Some(&caller),
            ms.iter().map(|m| (m, "sha256:h")),
            &ctx(true),
            CALLBACK_TIMEOUT,
        )
        .await;
        let (plugin, params) = caller.calls.lock().unwrap()[0].clone();
        assert_eq!(plugin, "acme.a");
        assert_eq!(
            params,
            json!({
                "session_id": "s1",
                "agent": "claude",
                "sandboxed": true,
                "profile": "p",
                "cwd": "/w",
                "sandbox": {"container_workdir": "/work", "mounts": []},
            })
        );

        let caller = FakeCaller::with(vec![("acme.a", names(&[]))]);
        run(&caller, &ms, CALLBACK_TIMEOUT).await;
        let params = caller.calls.lock().unwrap()[0].1.clone();
        assert_eq!(params["sandboxed"], false);
        assert!(params.get("sandbox").is_none());
    }

    #[tokio::test]
    async fn plugins_without_the_capability_are_never_called() {
        let caller = FakeCaller::default();
        let ms = [manifest("acme.nocap", false)];
        let out = run(&caller, &ms, CALLBACK_TIMEOUT).await;
        assert!(out.is_empty());
        assert!(caller.calls.lock().unwrap().is_empty());
        assert!(caller.failures.lock().unwrap().is_empty());
    }

    fn served(plugin_id: &str, name: &str) -> ServedServer {
        ServedServer::new(plugin_id, name.into(), true)
    }

    #[tokio::test]
    async fn a_switched_off_winner_leaves_the_contested_key_to_the_next_plugin() {
        let caller = FakeCaller::with(vec![
            ("acme.a", Ok(json!([{"name": "docs", "prefix": false}]))),
            ("acme.b", Ok(json!([{"name": "docs", "prefix": false}]))),
        ]);
        let ms = [manifest("acme.a", true), manifest("acme.b", true)];
        let mut context = ctx(false);
        context
            .toggles
            .global
            .insert("plugin:acme.a/docs".into(), false);

        let out = servers_with_timeout(
            Some(&caller),
            ms.iter().map(|m| (m, "sha256:h")),
            &context,
            CALLBACK_TIMEOUT,
        )
        .await;

        let got: Vec<(&str, &str)> = out
            .iter()
            .map(|s| (s.plugin_id.as_str(), s.entry_key.as_str()))
            .collect();
        assert_eq!(got, [("acme.b", "docs")]);
        assert!(caller.failures.lock().unwrap().is_empty());
    }

    /// Each loser loses only the contested entry and is told once.
    #[tokio::test]
    async fn a_contested_key_goes_to_the_lowest_plugin_id() {
        let caller = FakeCaller::with(vec![
            (
                "acme.b",
                Ok(json!([{"name": "docs", "prefix": false}, {"name": "own"}])),
            ),
            (
                "acme.a",
                Ok(json!([{"name": "docs", "prefix": false}, {"name": "x"}])),
            ),
            (
                "acme.c",
                Ok(
                    json!([{"name": "acme_a__x", "prefix": false}, {"name": "docs", "prefix": false}]),
                ),
            ),
        ]);
        let ms = [
            manifest("acme.c", true),
            manifest("acme.b", true),
            manifest("acme.a", true),
        ];
        let out = run(&caller, &ms, CALLBACK_TIMEOUT).await;
        let got: Vec<(&str, &str)> = out
            .iter()
            .map(|s| (s.plugin_id.as_str(), s.entry_key.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("acme.a", "docs"),
                ("acme.a", "acme_a__x"),
                ("acme.b", "acme_b__own"),
            ]
        );
        assert_eq!(*caller.failures.lock().unwrap(), ["acme.b", "acme.c"]);
    }

    #[test]
    fn plugin_entries_point_at_the_daemon_with_a_credential_reference() {
        use crate::session::mcp::project_mcp::{ProjectMcpServer, ProjectMcpTransport};

        let dir = tempfile::tempdir().unwrap();
        let secret = McpSessionSecret::load_or_generate(&dir.path().join("secret")).unwrap();
        let out = plugin_entries(
            &secret,
            McpEnvRefs::Braced,
            PluginRoute::Http("http://127.0.0.1:4321"),
            "sess-1",
            &[served("acme.a", "docs"), served("acme.b", "git.v2")],
        );
        let entry = |plugin: &str, name: &str| {
            let value = secret.plugin_server_credential_for(plugin, name, "sess-1");
            let var = credential_var_name(&value);
            let key = format!("{}__{}", mcp_prefix(plugin), name);
            let transport = ProjectMcpTransport::Http {
                url: format!("http://127.0.0.1:4321/mcp/plugins/{plugin}/{name}"),
                headers: [
                    ("Authorization".to_string(), format!("Bearer ${{{var}}}")),
                    ("X-AoE-Session".to_string(), "sess-1".to_string()),
                ]
                .into(),
            };
            PluginServed {
                plugin_id: plugin.into(),
                server: ProjectMcpServer {
                    name: key.clone(),
                    transport: transport.clone(),
                },
                credential: McpCredentialVar {
                    name: var,
                    value,
                    owner: key,
                    expected: transport,
                },
            }
        };
        assert_eq!(out, [entry("acme.a", "docs"), entry("acme.b", "git.v2")]);
        let again = plugin_entries(
            &secret,
            McpEnvRefs::Braced,
            PluginRoute::Http("http://127.0.0.1:4321"),
            "sess-1",
            &[served("acme.a", "docs"), served("acme.b", "git.v2")],
        );
        assert_eq!(
            again, out,
            "every launch derives the same entries and pairs"
        );
        let serialized = format!("{:?}", out.iter().map(|p| &p.server).collect::<Vec<_>>());
        for p in &out {
            assert!(!serialized.contains(&p.credential.value));
        }
    }

    /// Sandboxes reach the socket through the mounted forwarder. The entry holds a reference:
    /// an entry `env` is serialized into the agent's command line, so a value there is
    /// readable by every local user.
    #[test]
    fn socket_entries_run_the_forwarder_with_a_credential_reference() {
        use crate::session::mcp::plugin_socket::{SESSION_ENV, TOKEN_ENV};

        let dir = tempfile::tempdir().unwrap();
        let secret = McpSessionSecret::load_or_generate(&dir.path().join("secret")).unwrap();
        let docs = ServedServer::new("acme.a", "docs".into(), false);
        let out = plugin_entries(
            &secret,
            McpEnvRefs::Braced,
            PluginRoute::Socket,
            "sess-1",
            &[docs],
        );
        let value = secret.plugin_server_credential_for("acme.a", "docs~", "sess-1");
        let var = credential_var_name(&value);
        let transport = ProjectMcpTransport::Stdio {
            command: "node".into(),
            args: vec![
                "/aoe/plugin-mcp/forward.mjs".into(),
                "/aoe/plugin-mcp/mcp.sock".into(),
                "acme.a".into(),
                "docs~".into(),
            ],
            env: [
                (TOKEN_ENV.to_string(), format!("${{{var}}}")),
                (SESSION_ENV.to_string(), "sess-1".to_string()),
            ]
            .into(),
        };
        assert_eq!(
            out,
            [PluginServed {
                plugin_id: "acme.a".into(),
                server: ProjectMcpServer {
                    name: "docs".into(),
                    transport: transport.clone(),
                },
                credential: McpCredentialVar {
                    name: var,
                    value,
                    owner: "docs".into(),
                    expected: transport,
                },
            }]
        );
    }

    /// The name comes from the credential, so public inputs cannot predict it.
    #[test]
    fn the_aoe_entry_points_at_the_daemons_mcp_with_the_scoped_credential_reference() {
        use crate::session::mcp::daemon_endpoint::{DaemonEndpoint, SandboxSocket};
        use crate::session::mcp::project_mcp::ProjectMcpTransport;

        let dir = tempfile::tempdir().unwrap();
        let secret = std::sync::Arc::new(
            McpSessionSecret::load_or_generate(&dir.path().join("secret")).unwrap(),
        );
        let endpoint = |mcp: bool, sandbox_url: Option<&str>, socket: bool| DaemonEndpoint {
            host_url: Some("http://127.0.0.1:4321".into()),
            sandbox_url: sandbox_url.map(str::to_string),
            sandbox_socket: socket
                .then_some((|_: &str| SandboxSocket::Reachable) as fn(&str) -> SandboxSocket),
            mcp,
            secret: secret.clone(),
            plugin_endpoints: true,
            oauth_local_only: false,
        };

        let entry = aoe_entry(
            Some(&endpoint(true, None, false)),
            None,
            "sess-1",
            McpEnvRefs::Braced,
        )
        .unwrap();
        let value = secret.scoped_mcp_credential_for("sess-1");
        let var = credential_var_name(&value);
        let transport = ProjectMcpTransport::Http {
            url: "http://127.0.0.1:4321/mcp".into(),
            headers: [
                ("Authorization".to_string(), format!("Bearer ${{{var}}}")),
                ("X-AoE-Session".to_string(), "sess-1".to_string()),
            ]
            .into(),
        };
        assert_eq!(entry.server.name, AOE_SERVER_KEY);
        assert_eq!(entry.server.transport, transport);
        assert_eq!(entry.credential.value, value);
        assert!(entry.credential.owns(AOE_SERVER_KEY, &transport));
        assert!(!format!("{:?}", entry.server).contains(&value));

        let sandbox_url = Some("http://host.containers.internal:4321");
        let with_socket = aoe_entry(
            Some(&endpoint(true, sandbox_url, true)),
            Some(SandboxSocket::Reachable),
            "sess-1",
            McpEnvRefs::Braced,
        )
        .expect("a reachable plugin socket does not hide the sandbox HTTP route");
        let ProjectMcpTransport::Http { url, .. } = with_socket.server.transport else {
            panic!("the entry is HTTP even beside a socket");
        };
        assert_eq!(url, "http://host.containers.internal:4321/mcp");
        let sandboxed = aoe_entry(
            Some(&endpoint(true, sandbox_url, false)),
            Some(SandboxSocket::Unmounted),
            "sess-1",
            McpEnvRefs::Braced,
        )
        .unwrap();
        let ProjectMcpTransport::Http { url, .. } = sandboxed.server.transport else {
            panic!("a sandbox reaches /mcp over HTTP");
        };
        assert_eq!(url, "http://host.containers.internal:4321/mcp");

        for (case, endpoint, sandbox) in [
            ("no endpoint", None, None),
            ("/mcp off", Some(endpoint(false, None, false)), None),
            (
                "a sandbox on the plugin socket, which forwards plugin endpoints only",
                Some(endpoint(true, None, true)),
                Some(SandboxSocket::Reachable),
            ),
            (
                "a sandbox with no route",
                Some(endpoint(true, None, false)),
                Some(SandboxSocket::Unmounted),
            ),
        ] {
            assert!(
                aoe_entry(endpoint.as_ref(), sandbox, "sess-1", McpEnvRefs::Braced).is_none(),
                "{case}"
            );
        }
    }

    /// `omp acp` replaces a value that is exactly an environment variable name with its value,
    /// so its entries carry the bare name and the variable carries the header's value.
    #[test]
    fn whole_value_references_keep_the_credential_out_of_the_entry() {
        use crate::session::mcp::plugin_socket::{SESSION_ENV, TOKEN_ENV};

        let dir = tempfile::tempdir().unwrap();
        let secret = McpSessionSecret::load_or_generate(&dir.path().join("secret")).unwrap();
        let value = secret.plugin_server_credential_for("acme.a", "docs", "sess-1");
        let web = plugin_entries(
            &secret,
            McpEnvRefs::WholeValue,
            PluginRoute::Http("http://127.0.0.1:4321"),
            "sess-1",
            &[served("acme.a", "docs")],
        )
        .remove(0);
        let ProjectMcpTransport::Http { headers, .. } = &web.server.transport else {
            panic!("http entry");
        };
        let auth = &headers["Authorization"];
        assert_eq!(auth, &web.credential.name, "{headers:?}");
        assert_eq!(web.credential.value, format!("Bearer {value}"));
        assert!(web.credential.owns(&web.server.name, &web.server.transport));

        let sock = plugin_entries(
            &secret,
            McpEnvRefs::WholeValue,
            PluginRoute::Socket,
            "sess-1",
            &[served("acme.a", "docs")],
        )
        .remove(0);
        let ProjectMcpTransport::Stdio { env, .. } = &sock.server.transport else {
            panic!("forwarder entry");
        };
        assert_eq!(env[TOKEN_ENV], sock.credential.name);
        assert_eq!(env[SESSION_ENV], "sess-1");
        assert_eq!(
            sock.credential.value, value,
            "the forwarder gets the bare token"
        );
        assert_ne!(
            sock.credential.name, web.credential.name,
            "one variable cannot hold both the bare token and the bearer"
        );
        assert!(!format!("{:?}", (web.server, sock.server)).contains(&value));
    }

    #[test]
    fn credential_var_names_are_valid_unique_stable_and_unguessable() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let secret = McpSessionSecret::load_or_generate(&dir.path().join("secret")).unwrap();
        let tuples = [
            ("acme.a", "docs", "s1"),
            ("acme.a", "git", "s1"),
            ("acme.b", "docs", "s1"),
            ("acme.a", "docs", "s2"),
        ];
        let names: Vec<String> = tuples
            .iter()
            .map(|(p, n, sess)| {
                credential_var_name(&secret.plugin_server_credential_for(p, n, sess))
            })
            .collect();
        let unique: std::collections::BTreeSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
        for name in &names {
            assert!(name.starts_with(CREDENTIAL_VAR_PREFIX), "{name}");
            assert!(
                crate::session::environment::is_valid_env_key(name),
                "{name}"
            );
        }
        let again =
            credential_var_name(&secret.plugin_server_credential_for("acme.a", "docs", "s1"));
        assert_eq!(names[0], again);
        // The scheme before this one hashed the public plugin id and server name.
        for (plugin, server, _) in tuples {
            let mut hash = Sha256::new();
            for part in [plugin, server] {
                hash.update((part.len() as u32).to_be_bytes());
                hash.update(part.as_bytes());
            }
            let tag: String = hash.finalize()[..8]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let guess = format!("{CREDENTIAL_VAR_PREFIX}{tag}");
            assert!(!names.contains(&guess), "{guess}");
        }
    }
}

#[cfg(test)]
mod listing_tests {
    use super::test_support::*;
    use super::*;
    use crate::acp::mcp_rewrite::test_support::SlotGuard;
    use serde_json::json;

    fn ctx() -> McpRewriteContext {
        McpRewriteContext {
            session_id: String::new(),
            agent: "claude".into(),
            sandbox: None,
            profile: Some("p".into()),
            cwd: "/w".into(),
            plugin_served: Vec::new(),
            unreachable_notified: Vec::new(),
            ignores_mcp_servers: false,
            env_refs: Some(crate::acp::mcp_rewrite::McpEnvRefs::Braced),
            toggles: Default::default(),
        }
    }

    fn listing(plugin_id: &str, status: PluginListStatus, names: &[&str]) -> PluginListing {
        PluginListing {
            plugin_id: plugin_id.into(),
            status,
            servers: names
                .iter()
                .map(|n| ServedServer::new(plugin_id, (*n).into(), true))
                .collect(),
        }
    }

    #[tokio::test]
    async fn list_plugin_servers_reports_each_plugin_answer_without_notifying() {
        let caller = FakeCaller::with(vec![
            ("acme.a", names(&["docs"])),
            ("acme.b", names(&[])),
            ("acme.c", Err(WorkerRequestError::MethodNotFound)),
            ("acme.d", Err(WorkerRequestError::Rejected)),
            ("acme.e", Ok(json!({"x": 1}))),
            ("acme.f", Err(WorkerRequestError::NoWorker)),
        ]);
        let ms = [
            manifest("acme.f", true),
            manifest("acme.e", true),
            manifest("acme.d", true),
            manifest("acme.c", true),
            manifest("acme.b", true),
            manifest("acme.a", true),
            manifest("acme.g", false),
        ];
        let out = list_with(
            Some(&caller),
            ms.iter().map(|m| (m, "sha256:h")),
            &ctx(),
            CALLBACK_TIMEOUT,
        )
        .await;
        assert_eq!(
            out,
            [
                listing("acme.a", PluginListStatus::Offered, &["docs"]),
                listing("acme.b", PluginListStatus::NoAnswer, &[]),
                listing("acme.c", PluginListStatus::NoAnswer, &[]),
                listing("acme.d", PluginListStatus::NoAnswer, &[]),
                listing("acme.e", PluginListStatus::NoAnswer, &[]),
                listing("acme.f", PluginListStatus::NotRunning, &[]),
            ]
        );
        assert!(caller.failures.lock().unwrap().is_empty());
        assert_eq!(
            *caller.start_waits.lock().unwrap(),
            [Duration::ZERO; 6],
            "listing never waits for a starting worker"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn list_plugin_servers_carries_the_session_id() {
        let rewriter = ServingRewriter::new(vec![("acme.a", names(&["docs"]))], false);
        let _slot = SlotGuard::install(rewriter.clone());

        let sandbox = McpSandbox {
            container_workdir: Some("/work".into()),
            mounts: Vec::new(),
            plugin_socket: crate::session::mcp::daemon_endpoint::SandboxSocket::Unchecked,
        };
        list_plugin_servers(
            "claude",
            None,
            None,
            Some("s1"),
            &Default::default(),
            Some(sandbox),
        )
        .await;

        let params = rewriter.call_params();
        assert_eq!(params[0].1["session_id"], "s1");
        assert_eq!(params[0].1["profile"], Value::Null);
        assert_eq!(params[0].1["sandboxed"], true);
    }
}
