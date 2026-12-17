//! Plugin-backed `McpRewriter`: asks each hooked worker to edit the forwarded MCP set.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use aoe_plugin_api::{
    McpRewriteScope, PluginManifest, MCP_SERVE_CAPABILITY, MCP_SERVE_MAX_PER_PLUGIN,
};
use futures_util::future::BoxFuture;

use crate::acp::mcp_rewrite::{
    apply_tracked_edit, initial_contributors, parse_edit, request_params, McpEntry,
    McpRewriteContext, McpRewriter, RewriteError, RewriteFuture, Rewritten, METHOD,
};
use crate::plugin::host::PluginHost;
use crate::plugin::mcp_serve::{
    list_with, plugin_entries, servers_for_session, PluginListing, ServedServer, CALLBACK_TIMEOUT,
};
use crate::plugin::worker_call::WorkerCall;
use crate::plugin::worker_requests::WorkerRef;
use crate::session::mcp::daemon_endpoint::{plugin_route, DaemonEndpoint};
use crate::session::mcp::project_mcp::ProjectMcpServer;

pub struct RewriteHook {
    pub plugin_id: String,
    pub timeout: Duration,
    pub order: i32,
    /// The manifest this hook was chosen from; only a worker launched from it is asked.
    pub manifest_hash: String,
    /// The plugin also holds `mcp.serve`, so its edits may add serve entries.
    pub serves: bool,
}

/// Plugins hooked for this session kind, by ascending `order` then plugin id, so chaining is deterministic.
pub fn hooks_for<'a>(
    manifests: impl Iterator<Item = (&'a PluginManifest, &'a str)>,
    sandboxed: bool,
) -> Vec<RewriteHook> {
    let mut hooks: Vec<RewriteHook> = manifests
        .filter(|(m, _)| m.capabilities.iter().any(|c| c.as_str() == "mcp.rewrite"))
        .filter_map(|(m, manifest_hash)| {
            let hook = m.hooks.as_ref()?.mcp_rewrite.as_ref()?;
            (sandboxed || hook.applies_to == McpRewriteScope::All).then(|| RewriteHook {
                plugin_id: m.id.as_str().to_string(),
                timeout: Duration::from_millis(hook.timeout_ms),
                order: hook.order,
                manifest_hash: manifest_hash.to_string(),
                serves: m
                    .capabilities
                    .iter()
                    .any(|c| c.as_str() == MCP_SERVE_CAPABILITY),
            })
        })
        .collect();
    hooks.sort_by(|a, b| (a.order, &a.plugin_id).cmp(&(b.order, &b.plugin_id)));
    hooks
}

/// Whether a session of this kind has a plugin that is sent the sandbox layout.
fn wants_layout<'a>(
    manifests: impl Iterator<Item = (&'a PluginManifest, &'a str)>,
    sandboxed: bool,
) -> bool {
    let manifests: Vec<_> = manifests.collect();
    !hooks_for(manifests.iter().copied(), sandboxed).is_empty()
        || manifests.iter().any(|(m, _)| {
            m.runtime.is_some()
                && m.capabilities
                    .iter()
                    .any(|c| c.as_str() == MCP_SERVE_CAPABILITY)
        })
}

pub async fn run_chain(
    caller: &dyn WorkerCall,
    hooks: &[RewriteHook],
    ctx: &McpRewriteContext,
    servers: Vec<ProjectMcpServer>,
) -> Result<Vec<McpEntry>, RewriteError> {
    let mut contributors = initial_contributors(ctx, &servers);
    let mut entries: Vec<McpEntry> = servers.into_iter().map(McpEntry::from).collect();
    for hook in hooks {
        let params = request_params(ctx, &entries, &contributors);
        let serving = hook.serves.then_some(hook.plugin_id.as_str());
        let edit = caller
            .call(
                WorkerRef {
                    plugin_id: &hook.plugin_id,
                    manifest_hash: &hook.manifest_hash,
                },
                METHOD,
                params,
                hook.timeout,
            )
            .await
            .map_err(|e| e.to_string())
            .and_then(|reply| parse_edit(reply, serving));
        match edit {
            Ok(mut edit) => {
                edit.add.retain(|entry| match entry {
                    McpEntry::Serve { served } => {
                        crate::plugin::mcp_serve::session_enabled(ctx, served)
                    }
                    McpEntry::Server(_) => true,
                });
                entries = apply_tracked_edit(entries, &mut contributors, &hook.plugin_id, edit)
            }
            Err(cause) => {
                caller.report_failure(&hook.plugin_id, &cause);
                return Err(RewriteError {
                    plugin: hook.plugin_id.clone(),
                    cause,
                });
            }
        }
    }
    Ok(entries)
}

/// Turns the chain's serve entries into credentialed plugin entries. Without a route to the
/// daemon they are omitted together with any same-key entry, so nothing falls back to a server
/// they replaced, and each serving plugin not already told at launch is told once.
fn resolve_served(
    caller: &dyn WorkerCall,
    entries: Vec<McpEntry>,
    endpoint: Option<&DaemonEndpoint>,
    ctx: &McpRewriteContext,
) -> Rewritten {
    let target = plugin_route(endpoint, ctx.sandbox_socket());
    let mut out = Rewritten::default();
    let mut unreachable: BTreeSet<String> = BTreeSet::new();
    let mut omitted: BTreeSet<String> = BTreeSet::new();
    let mut per_plugin: HashMap<String, usize> = HashMap::new();
    // Retained discovery entries arrive as plain servers; they count first and are never dropped.
    for entry in &entries {
        if let McpEntry::Server(server) = entry {
            if let Some(p) = ctx.plugin_served.iter().find(|p| p.server == *server) {
                *per_plugin.entry(p.plugin_id.clone()).or_default() += 1;
            }
        }
    }
    for entry in entries {
        if let McpEntry::Serve { served } = &entry {
            if ctx.ignores_mcp_servers {
                continue;
            }
            if !ctx
                .toggles
                .enabled(&crate::session::mcp::mcp_toggle::plugin_key(
                    &served.plugin_id,
                    &served.name,
                ))
            {
                continue;
            }
            let count = per_plugin.entry(served.plugin_id.clone()).or_default();
            if *count >= MCP_SERVE_MAX_PER_PLUGIN {
                continue;
            }
            *count += 1;
        }
        match (entry, target) {
            (McpEntry::Server(server), _) => out.servers.push(server),
            (McpEntry::Serve { served }, Ok((secret, route))) => {
                for p in plugin_entries(secret, route, &ctx.session_id, &[served]) {
                    out.served_by.insert(p.server.name.clone(), p.plugin_id);
                    out.servers.push(p.server);
                    out.credentials.push(p.credential);
                }
            }
            (McpEntry::Serve { served }, Err(_)) => {
                omitted.insert(served.entry_key);
                unreachable.insert(served.plugin_id);
            }
        }
    }
    out.servers.retain(|s| !omitted.contains(&s.name));
    if let Err(cause) = target {
        for plugin_id in unreachable {
            if !ctx.unreachable_notified.contains(&plugin_id) {
                caller.report_serve_failure(&plugin_id, cause.notice());
            }
        }
    }
    out
}

/// A missing worker caller fails closed, but only when a hook applies.
async fn run_hooks(
    caller: Option<&dyn WorkerCall>,
    hooks: &[RewriteHook],
    ctx: &McpRewriteContext,
    servers: Vec<ProjectMcpServer>,
    endpoint: Option<&DaemonEndpoint>,
) -> Result<Rewritten, RewriteError> {
    let Some(first) = hooks.first() else {
        return Ok(servers.into());
    };
    let Some(caller) = caller else {
        return Err(RewriteError {
            plugin: first.plugin_id.clone(),
            cause: "plugin host unavailable".into(),
        });
    };
    let entries = run_chain(caller, hooks, ctx, servers).await?;
    Ok(resolve_served(caller, entries, endpoint, ctx))
}

pub struct PluginMcpRewriter {
    host: Option<Arc<PluginHost>>,
}

impl PluginMcpRewriter {
    pub fn new(host: Option<Arc<PluginHost>>) -> Self {
        Self { host }
    }
}

impl McpRewriter for PluginMcpRewriter {
    fn rewrite<'a>(
        &'a self,
        ctx: &'a McpRewriteContext,
        servers: Vec<ProjectMcpServer>,
    ) -> RewriteFuture<'a> {
        Box::pin(async move {
            let registry = crate::plugin::registry();
            let hooks = hooks_for(
                registry
                    .active()
                    .map(|p| (&p.manifest, p.manifest_hash.as_str())),
                ctx.sandboxed(),
            );
            let caller = self.host.as_deref().map(|h| h as &dyn WorkerCall);
            let endpoint = crate::session::mcp::daemon_endpoint::daemon_endpoint();
            run_hooks(caller, &hooks, ctx, servers, endpoint.as_deref()).await
        })
    }

    fn applies(&self, sandboxed: bool) -> bool {
        let registry = crate::plugin::registry();
        wants_layout(
            registry
                .active()
                .map(|p| (&p.manifest, p.manifest_hash.as_str())),
            sandboxed,
        )
    }

    fn served_servers<'a>(
        &'a self,
        ctx: &'a McpRewriteContext,
    ) -> BoxFuture<'a, Vec<ServedServer>> {
        Box::pin(async move {
            let registry = crate::plugin::registry();
            let caller = self.host.as_deref().map(|h| h as &dyn WorkerCall);
            servers_for_session(
                caller,
                registry
                    .active()
                    .map(|p| (&p.manifest, p.manifest_hash.as_str())),
                ctx,
            )
            .await
        })
    }

    fn list_served<'a>(&'a self, ctx: &'a McpRewriteContext) -> BoxFuture<'a, Vec<PluginListing>> {
        Box::pin(async move {
            let registry = crate::plugin::registry();
            let caller = self.host.as_deref().map(|h| h as &dyn WorkerCall);
            list_with(
                caller,
                registry
                    .active()
                    .map(|p| (&p.manifest, p.manifest_hash.as_str())),
                ctx,
                CALLBACK_TIMEOUT,
            )
            .await
        })
    }

    fn report_serve_notice(&self, plugin_id: &str, message: &str) {
        if let Some(host) = &self.host {
            WorkerCall::report_serve_notice(host.as_ref(), plugin_id, message);
        }
    }

    fn report_serve_failure(&self, plugin_id: &str, message: &str) {
        if let Some(host) = &self.host {
            WorkerCall::report_serve_failure(host.as_ref(), plugin_id, message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::worker_requests::{CallTicket, WorkerRequestError};
    use crate::session::mcp::project_mcp::ProjectMcpTransport;
    use futures_util::future::BoxFuture;
    use serde_json::{json, Value};
    use std::sync::Mutex;

    fn manifest(id: &str, scope: &str, with_cap: bool, with_hook: bool) -> PluginManifest {
        let caps = if with_cap {
            "\"runtime.worker\", \"mcp.rewrite\""
        } else {
            "\"runtime.worker\""
        };
        let hook = if with_hook {
            format!("\n[hooks.mcp_rewrite]\napplies_to = \"{scope}\"\ntimeout_ms = 2000\n")
        } else {
            String::new()
        };
        PluginManifest::from_toml_str(&format!(
            "id = \"{id}\"\nname = \"N\"\nversion = \"1.0.0\"\napi_version = 24\ncapabilities = [{caps}]\n\n[runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n{hook}"
        ))
        .unwrap()
    }

    fn ids(hooks: &[RewriteHook]) -> Vec<&str> {
        hooks.iter().map(|h| h.plugin_id.as_str()).collect()
    }

    /// The sandbox layout also goes to `mcp.serve` workers, so a serving plugin needs it
    /// resolved even without a rewrite hook.
    #[test]
    fn the_layout_is_wanted_for_a_hook_or_a_serving_plugin() {
        let serving = PluginManifest::from_toml_str(
            "id = \"acme.s\"\nname = \"N\"\nversion = \"1.0.0\"\napi_version = 26\ncapabilities = [\"runtime.worker\", \"mcp.serve\"]\n\n[runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n",
        )
        .unwrap();
        let hooked = manifest("acme.h", "sandbox", true, true);
        let plain = manifest("acme.p", "sandbox", false, false);
        let wanted = |ms: &[&PluginManifest], sandboxed| {
            wants_layout(ms.iter().map(|m| (*m, "sha256:h")), sandboxed)
        };
        assert!(!wanted(&[&plain], true));
        assert!(!wanted(&[], true));
        assert!(wanted(&[&plain, &hooked], true));
        assert!(
            !wanted(&[&hooked], false),
            "a sandbox-scoped hook skips plain sessions"
        );
        assert!(wanted(&[&plain, &serving], true));
    }

    #[test]
    fn hooks_for_sorts_by_order_then_plugin_id() {
        let with_order = |id: &str, order: i32| {
            PluginManifest::from_toml_str(&format!(
                "id = \"{id}\"\nname = \"N\"\nversion = \"1.0.0\"\napi_version = 24\ncapabilities = [\"runtime.worker\", \"mcp.rewrite\"]\n\n[runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n\n[hooks.mcp_rewrite]\norder = {order}\n"
            ))
            .unwrap()
        };
        let ms = [
            with_order("acme.proxy", 1000),
            with_order("acme.b-default", 0),
            with_order("acme.a-default", 0),
            with_order("acme.early", -10),
        ];
        assert_eq!(
            ids(&hooks_for(ms.iter().map(|m| (m, "sha256:h")), true)),
            [
                "acme.early",
                "acme.a-default",
                "acme.b-default",
                "acme.proxy"
            ],
            "the proxy declared the highest order and so runs last"
        );
    }

    #[test]
    fn hooks_for_selects_by_scope_capability_and_sorts_by_id() {
        let ms = [
            manifest("acme.z", "sandbox", true, true),
            manifest("acme.a", "all", true, true),
            manifest("acme.nohook", "sandbox", true, false),
            manifest("acme.nocap", "sandbox", false, false),
        ];
        assert_eq!(
            ids(&hooks_for(ms.iter().map(|m| (m, "sha256:h")), true)),
            ["acme.a", "acme.z"]
        );
        assert_eq!(
            ids(&hooks_for(ms.iter().map(|m| (m, "sha256:h")), false)),
            ["acme.a"],
            "sandbox-scoped hook skips plain sessions"
        );
        assert_eq!(
            hooks_for(ms.iter().map(|m| (m, "sha256:h")), true)[0].timeout,
            Duration::from_millis(2000)
        );
    }

    #[test]
    fn a_hook_carries_the_manifest_hash_it_was_chosen_from() {
        let ms = [
            manifest("acme.a", "all", true, true),
            manifest("acme.b", "all", true, true),
        ];
        let hashes = ["sha256:one", "sha256:two"];
        let hooks = hooks_for(ms.iter().zip(hashes), true);
        let got: Vec<(&str, &str)> = hooks
            .iter()
            .map(|h| (h.plugin_id.as_str(), h.manifest_hash.as_str()))
            .collect();
        assert_eq!(got, [("acme.a", "sha256:one"), ("acme.b", "sha256:two")]);
    }

    #[test]
    fn hooks_for_marks_plugins_that_also_serve() {
        let serving = PluginManifest::from_toml_str(
            "id = \"acme.s\"\nname = \"N\"\nversion = \"1.0.0\"\napi_version = 26\ncapabilities = [\"runtime.worker\", \"mcp.rewrite\", \"mcp.serve\"]\n\n[runtime]\nkind = \"command\"\ncommand = [\"bin/w\"]\n\n[hooks.mcp_rewrite]\n",
        )
        .unwrap();
        let ms = [serving, manifest("acme.r", "sandbox", true, true)];
        let serves: Vec<(String, bool)> = hooks_for(ms.iter().map(|m| (m, "sha256:h")), true)
            .into_iter()
            .map(|h| (h.plugin_id, h.serves))
            .collect();
        assert_eq!(
            serves,
            [("acme.r".to_string(), false), ("acme.s".to_string(), true)]
        );
    }

    struct FakeCaller {
        replies: Mutex<Vec<Result<Value, WorkerRequestError>>>,
        seen_params: Mutex<Vec<Value>>,
        failures: Mutex<Vec<(String, String)>>,
        serve_failures: Mutex<Vec<(String, String)>>,
    }

    impl FakeCaller {
        fn new(replies: Vec<Result<Value, WorkerRequestError>>) -> Self {
            Self {
                replies: Mutex::new(replies),
                seen_params: Mutex::default(),
                failures: Mutex::default(),
                serve_failures: Mutex::default(),
            }
        }
    }

    impl WorkerCall for FakeCaller {
        fn call<'a>(
            &'a self,
            _worker: WorkerRef<'a>,
            method: &'a str,
            params: Value,
            _timeout: Duration,
        ) -> BoxFuture<'a, Result<Value, WorkerRequestError>> {
            assert_eq!(method, "mcp.rewrite");
            self.seen_params.lock().unwrap().push(params);
            let reply = self.replies.lock().unwrap().remove(0);
            Box::pin(async move { reply })
        }

        fn new_ticket(&self) -> CallTicket {
            unreachable!("the rewrite chain never names its requests")
        }

        fn call_as<'a>(
            &'a self,
            _ticket: &'a CallTicket,
            _worker: WorkerRef<'a>,
            _method: &'a str,
            _params: Value,
            _start_wait: Duration,
            _timeout: Duration,
        ) -> BoxFuture<'a, Result<Value, WorkerRequestError>> {
            unreachable!("the rewrite chain never names its requests")
        }

        fn notify_sent<'a>(
            &'a self,
            _ticket: &'a CallTicket,
            _method: &'a str,
            _params: Value,
        ) -> BoxFuture<'a, bool> {
            unreachable!("the rewrite chain sends no notifications")
        }

        fn report_failure(&self, plugin_id: &str, message: &str) {
            self.failures
                .lock()
                .unwrap()
                .push((plugin_id.to_string(), message.to_string()));
        }

        fn report_serve_failure(&self, plugin_id: &str, message: &str) {
            self.serve_failures
                .lock()
                .unwrap()
                .push((plugin_id.to_string(), message.to_string()));
        }

        fn report_serve_notice(&self, _plugin_id: &str, _message: &str) {
            unreachable!("hook edits never notify")
        }
    }

    fn hook(id: &str) -> RewriteHook {
        RewriteHook {
            plugin_id: id.into(),
            timeout: Duration::from_secs(1),
            order: 0,
            manifest_hash: "sha256:h".into(),
            serves: false,
        }
    }

    fn serving_hook(id: &str) -> RewriteHook {
        RewriteHook {
            serves: true,
            ..hook(id)
        }
    }

    fn ctx() -> McpRewriteContext {
        McpRewriteContext {
            session_id: "s".into(),
            agent: "a".into(),
            sandbox: Some(crate::acp::mcp_rewrite::McpSandbox {
                container_workdir: None,
                mounts: Vec::new(),
                plugin_socket: crate::session::mcp::daemon_endpoint::SandboxSocket::Reachable,
            }),
            profile: None,
            cwd: "/w".into(),
            plugin_served: Vec::new(),
            unreachable_notified: Vec::new(),
            ignores_mcp_servers: false,
            toggles: Default::default(),
        }
    }

    fn stdio(name: &str) -> ProjectMcpServer {
        ProjectMcpServer {
            name: name.into(),
            transport: ProjectMcpTransport::Stdio {
                command: "c".into(),
                args: vec![],
                env: Default::default(),
            },
        }
    }

    #[tokio::test]
    async fn chain_applies_edits_in_order_and_feeds_each_hook_the_previous_output() {
        let caller = FakeCaller::new(vec![
            Ok(json!({"drop":["a"],"add":[{"name":"g","type":"http","url":"http://g"}]})),
            Ok(json!({"drop":["b"]})),
        ]);
        let out = run_chain(
            &caller,
            &[hook("acme.a"), hook("acme.b")],
            &ctx(),
            vec![stdio("a"), stdio("b")],
        )
        .await
        .unwrap();
        assert_eq!(out.iter().map(McpEntry::name).collect::<Vec<_>>(), ["g"]);
        let seen = caller.seen_params.lock().unwrap();
        let names: Vec<&str> = seen[1]["servers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            ["b", "g"],
            "second hook sees the first hook's output"
        );
    }

    #[tokio::test]
    async fn chain_failure_reports_and_aborts() {
        let cases: Vec<(&str, Result<Value, WorkerRequestError>)> = vec![
            ("timeout", Err(WorkerRequestError::Timeout)),
            ("no worker", Err(WorkerRequestError::NoWorker)),
            ("rejected", Err(WorkerRequestError::Rejected)),
            ("bad shape", Ok(json!({"drop": 3}))),
        ];
        for (label, reply) in cases {
            let caller = FakeCaller::new(vec![reply]);
            let err = run_chain(
                &caller,
                &[hook("acme.a"), hook("acme.b")],
                &ctx(),
                vec![stdio("a")],
            )
            .await
            .unwrap_err();
            assert_eq!(err.plugin, "acme.a", "{label}");
            let failures = caller.failures.lock().unwrap();
            assert_eq!(failures.len(), 1, "{label}: exactly one visible report");
            assert_eq!(failures[0].0, "acme.a");
        }
    }

    /// A sandboxed session gets nothing when a hook answers with something that is not an object,
    /// including an empty array that a struct decoder would take for "no edit".
    #[tokio::test]
    async fn a_non_object_result_withholds_the_sandboxed_set() {
        struct Chain(FakeCaller);
        impl McpRewriter for Chain {
            fn rewrite<'a>(
                &'a self,
                ctx: &'a McpRewriteContext,
                servers: Vec<ProjectMcpServer>,
            ) -> RewriteFuture<'a> {
                Box::pin(async move {
                    run_hooks(Some(&self.0), &[hook("acme.a")], ctx, servers, None).await
                })
            }
        }
        for reply in [
            json!([]),
            json!([null, []]),
            json!(null),
            json!("ok"),
            json!({"add": [["x", "stdio", "c"]]}),
        ] {
            let rewriter: std::sync::Arc<dyn McpRewriter> =
                std::sync::Arc::new(Chain(FakeCaller::new(vec![Ok(reply.clone())])));
            let out = crate::acp::mcp_rewrite::rewrite_servers_with(
                Some(rewriter),
                &ctx(),
                vec![stdio("a")],
            )
            .await;
            assert!(
                out.servers.is_empty(),
                "{reply} must withhold the set, got {out:?}"
            );
        }
    }
    #[tokio::test]
    async fn no_hooks_returns_servers_unchanged_without_calling_workers() {
        let caller = FakeCaller::new(vec![]);
        let servers = vec![stdio("a")];
        let out = run_chain(&caller, &[], &ctx(), servers.clone())
            .await
            .unwrap();
        assert_eq!(out, [McpEntry::from(stdio("a"))]);
        assert!(caller.seen_params.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_host_fails_closed_only_when_a_hook_applies() {
        let servers = vec![stdio("a")];
        let err = run_hooks(None, &[hook("acme.a")], &ctx(), servers.clone(), None)
            .await
            .unwrap_err();
        assert_eq!(err.plugin, "acme.a");
        let out = run_hooks(None, &[], &ctx(), servers.clone(), None)
            .await
            .unwrap();
        assert_eq!(out, Rewritten::from(servers));
    }

    use crate::acp::mcp_rewrite::McpCredentialVar;
    use crate::plugin::mcp_serve::credential_var_name;
    use crate::session::mcp::session_credential::McpSessionSecret;
    use std::collections::BTreeMap;

    fn host_ctx() -> McpRewriteContext {
        McpRewriteContext {
            sandbox: None,
            ..ctx()
        }
    }

    fn endpoint(dir: &std::path::Path, sandbox_url: Option<&str>) -> DaemonEndpoint {
        DaemonEndpoint {
            host_url: Some("http://127.0.0.1:4321".into()),
            sandbox_url: sandbox_url.map(str::to_string),
            sandbox_socket: None,
            mcp: false,
            secret: Arc::new(McpSessionSecret::load_or_generate(&dir.join("secret")).unwrap()),
            plugin_endpoints: true,
            oauth_local_only: false,
        }
    }

    /// The entry `plugin_entries` mints for `plugin`/`name` under `key`.
    fn plugin_http(
        secret: &McpSessionSecret,
        base: &str,
        plugin: &str,
        name: &str,
        key: &str,
    ) -> ProjectMcpServer {
        let value = secret.plugin_server_credential_for(plugin, name, "s");
        let reference = format!("${{{}}}", credential_var_name(&value));
        ProjectMcpServer {
            name: key.into(),
            transport: ProjectMcpTransport::Http {
                url: format!("{base}/mcp/plugins/{plugin}/{name}"),
                headers: BTreeMap::from([
                    ("Authorization".to_string(), format!("Bearer {reference}")),
                    ("X-AoE-Session".to_string(), "s".to_string()),
                ]),
            },
        }
    }

    /// The credential variable `plugin_entries` mints for `plugin`/`name` in session `s`.
    fn plugin_cred(
        secret: &McpSessionSecret,
        plugin: &str,
        name: &str,
        key: &str,
    ) -> McpCredentialVar {
        let value = secret.plugin_server_credential_for(plugin, name, "s");
        McpCredentialVar {
            name: credential_var_name(&value),
            value,
            owner: key.into(),
            expected: plugin_http(secret, "http://127.0.0.1:4321", plugin, name, key).transport,
        }
    }

    fn served_by(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn later_hooks_see_a_serve_marker_and_never_a_credential() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), None);
        let caller = FakeCaller::new(vec![
            Ok(json!({"add":[
                {"name":"docs","serve":{}},
                {"name":"fs","serve":{"prefix":false}},
            ]})),
            Ok(json!({})),
            Ok(json!({})),
        ]);
        let hooks = [serving_hook("acme.a"), hook("acme.b"), hook("acme.c")];
        let out = run_hooks(
            Some(&caller),
            &hooks,
            &host_ctx(),
            vec![stdio("fs"), stdio("keep")],
            Some(&ep),
        )
        .await
        .unwrap();

        let seen = caller.seen_params.lock().unwrap();
        for later in &seen[1..] {
            assert_eq!(
                later["servers"],
                json!([
                    {"name":"keep","type":"stdio","command":"c"},
                    {"name":"acme_a__docs","serve":{"prefix":true},"plugin":"acme.a"},
                    {"name":"fs","serve":{"prefix":false},"plugin":"acme.a"},
                ])
            );
        }
        let base = "http://127.0.0.1:4321";
        let docs = plugin_http(&ep.secret, base, "acme.a", "docs", "acme_a__docs");
        let fs = plugin_http(&ep.secret, base, "acme.a", "fs", "fs");
        for request in seen.iter() {
            let text = request.to_string();
            for name in ["docs", "fs"] {
                let credential = ep.secret.plugin_server_credential_for("acme.a", name, "s");
                assert!(!text.contains(&credential), "{text}");
            }
        }
        assert_eq!(
            out,
            Rewritten {
                servers: vec![stdio("keep"), docs, fs],
                served_by: served_by(&[("acme_a__docs", "acme.a"), ("fs", "acme.a")]),
                credentials: vec![
                    plugin_cred(&ep.secret, "acme.a", "docs", "acme_a__docs"),
                    plugin_cred(&ep.secret, "acme.a", "fs", "fs"),
                ],
            }
        );
        assert!(caller.serve_failures.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn later_hooks_edit_serve_entries_by_key() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), None);
        let base = "http://127.0.0.1:4321";
        let add_docs = json!({"add":[{"name":"docs","serve":{}}]});
        let gateway = ProjectMcpServer {
            name: "acme_a__docs".into(),
            transport: ProjectMcpTransport::Http {
                url: "http://gateway/docs".into(),
                headers: BTreeMap::new(),
            },
        };
        let cases = [
            (
                "dropped",
                json!({"drop":["acme_a__docs"]}),
                Rewritten::default(),
            ),
            (
                "replaced by a plain add",
                json!({"add":[{"name":"acme_a__docs","type":"http","url":"http://gateway/docs"}]}),
                Rewritten::from(vec![gateway]),
            ),
            (
                "same key served by a later hook wins",
                json!({"add":[{"name":"acme_a__docs","serve":{"prefix":false}}]}),
                Rewritten {
                    servers: vec![plugin_http(
                        &ep.secret,
                        base,
                        "acme.b",
                        "acme_a__docs",
                        "acme_a__docs",
                    )],
                    served_by: served_by(&[("acme_a__docs", "acme.b")]),
                    credentials: vec![plugin_cred(
                        &ep.secret,
                        "acme.b",
                        "acme_a__docs",
                        "acme_a__docs",
                    )],
                },
            ),
        ];
        for (label, second, want) in cases {
            let caller = FakeCaller::new(vec![Ok(add_docs.clone()), Ok(second)]);
            let hooks = [serving_hook("acme.a"), serving_hook("acme.b")];
            let out = run_hooks(Some(&caller), &hooks, &host_ctx(), Vec::new(), Some(&ep))
                .await
                .unwrap();
            assert_eq!(out, want, "{label}");
        }
    }

    /// Hook-served entries take the session's route: http for the host, the socket forwarder
    /// for a sandbox whose container mounts it, else none with a notice naming the cause.
    #[tokio::test]
    async fn serve_entries_take_the_route_the_session_reaches() {
        use crate::session::mcp::daemon_endpoint::{NoRoute, PluginRoute};

        let dir = tempfile::tempdir().unwrap();
        let sandbox_url = "http://host.containers.internal:4321";
        enum Want {
            Http(&'static str),
            Stdio,
            Skipped(NoRoute),
        }
        // (case, sandboxed, container mounts the socket, endpoint: None | (url, socket), want)
        type Case<'a> = (&'a str, bool, bool, Option<(Option<&'a str>, bool)>, Want);
        let cases: Vec<Case> = vec![
            (
                "host, no endpoint",
                false,
                false,
                None,
                Want::Skipped(NoRoute::Endpoint),
            ),
            (
                "sandbox, no endpoint",
                true,
                true,
                None,
                Want::Skipped(NoRoute::Endpoint),
            ),
            (
                "sandbox, no route",
                true,
                true,
                Some((None, false)),
                Want::Skipped(if cfg!(target_os = "linux") {
                    NoRoute::Socket
                } else {
                    NoRoute::Platform
                }),
            ),
            (
                "sandbox, unmounted",
                true,
                false,
                Some((None, true)),
                Want::Skipped(NoRoute::Mount),
            ),
            (
                "host",
                false,
                false,
                Some((None, true)),
                Want::Http("http://127.0.0.1:4321"),
            ),
            (
                "sandbox, socket",
                true,
                true,
                Some((Some(sandbox_url), true)),
                Want::Stdio,
            ),
            (
                "sandbox, url fallback",
                true,
                false,
                Some((Some(sandbox_url), true)),
                Want::Http(sandbox_url),
            ),
        ];
        for (label, sandboxed, mounted, ep, want) in cases {
            use crate::session::mcp::daemon_endpoint::SandboxSocket;
            let ep = ep.map(|(url, socket)| DaemonEndpoint {
                sandbox_socket: socket
                    .then_some((|_: &str| SandboxSocket::Reachable) as fn(&str) -> SandboxSocket),
                ..endpoint(dir.path(), url)
            });
            let caller = FakeCaller::new(vec![Ok(
                json!({"add":[{"name":"fs","serve":{"prefix":false}}]}),
            )]);
            let mut c = if sandboxed { ctx() } else { host_ctx() };
            if let Some(sandbox) = c.sandbox.as_mut() {
                sandbox.plugin_socket = if mounted {
                    SandboxSocket::Reachable
                } else {
                    SandboxSocket::Unmounted
                };
            }
            let out = run_hooks(
                Some(&caller),
                &[serving_hook("acme.a")],
                &c,
                vec![stdio("fs"), stdio("keep")],
                ep.as_ref(),
            )
            .await
            .unwrap();
            let failures = caller.serve_failures.lock().unwrap().clone();
            let route = match want {
                Want::Http(base) => PluginRoute::Http(base),
                Want::Stdio => PluginRoute::Socket,
                Want::Skipped(cause) => {
                    assert_eq!(
                        out,
                        Rewritten::from(vec![stdio("keep")]),
                        "{label}: omitted, and the replaced original stays dropped"
                    );
                    assert_eq!(
                        failures,
                        [("acme.a".to_string(), cause.notice().to_string())],
                        "{label}: one notification naming the cause"
                    );
                    continue;
                }
            };
            let secret = &ep.as_ref().unwrap().secret;
            let served = ServedServer::new("acme.a", "fs".into(), false);
            let entry = plugin_entries(secret, route, "s", &[served])
                .remove(0)
                .server;
            assert_eq!(out.servers, [stdio("keep"), entry], "{label}");
            assert_eq!(out.served_by, served_by(&[("fs", "acme.a")]), "{label}");
            assert!(failures.is_empty(), "{label}");
        }
    }

    /// A plugin already told at launch is not told again by the hook path.
    #[test]
    fn unreachable_plugins_are_notified_once_per_launch() {
        let mut c = ctx();
        c.unreachable_notified = vec!["acme.a".into()];
        let caller = FakeCaller::new(vec![]);
        let serve = |plugin: &str| McpEntry::Serve {
            served: ServedServer::new(plugin, "fs".into(), true),
        };
        resolve_served(&caller, vec![serve("acme.a"), serve("acme.b")], None, &c);
        let notified: Vec<String> = caller
            .serve_failures
            .lock()
            .unwrap()
            .iter()
            .map(|(plugin, _)| plugin.clone())
            .collect();
        assert_eq!(notified, ["acme.b"]);
    }

    #[test]
    fn an_adapter_that_ignores_mcp_servers_drops_hook_served_entries_without_a_notice() {
        let mut c = ctx();
        c.ignores_mcp_servers = true;
        let caller = FakeCaller::new(vec![]);
        let entries = vec![
            McpEntry::Serve {
                served: ServedServer::new("acme.a", "fs".into(), false),
            },
            McpEntry::Server(stdio("keep")),
        ];
        let out = resolve_served(&caller, entries, None, &c);
        assert_eq!(out.servers, [stdio("keep")]);
        assert!(out.served_by.is_empty() && out.credentials.is_empty());
        assert!(caller.serve_failures.lock().unwrap().is_empty());
    }

    #[test]
    fn a_switched_off_hook_served_server_is_neither_minted_nor_reported_unreachable() {
        let mut c = ctx();
        c.toggles.global =
            std::collections::BTreeMap::from([("plugin:acme.a/fs".to_string(), false)]);
        let caller = FakeCaller::new(vec![]);
        let entries = vec![
            McpEntry::Serve {
                served: ServedServer::new("acme.a", "fs".into(), false),
            },
            McpEntry::Server(stdio("keep")),
        ];
        let out = resolve_served(&caller, entries, None, &c);
        assert_eq!(out.servers, [stdio("keep")]);
        assert!(out.credentials.is_empty());
        assert!(caller.serve_failures.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_hook_cannot_serve_a_server_the_session_switched_off() {
        let mut c = ctx();
        c.toggles.session.insert("plugin:acme.a/fs".into(), false);
        let caller = FakeCaller::new(vec![Ok(json!({"add":[
            {"name":"fs","serve":{"prefix":false}},
            {"name":"docs","serve":{}},
        ]}))]);
        let out = run_chain(&caller, &[serving_hook("acme.a")], &c, vec![stdio("fs")])
            .await
            .unwrap();
        assert_eq!(
            out.len(),
            2,
            "the original fs survives a switched-off marker"
        );
        assert_eq!(out[0], McpEntry::from(stdio("fs")));
        assert_eq!(out[1].name(), "acme_a__docs");
    }

    fn http(name: &str, url: &str) -> ProjectMcpServer {
        ProjectMcpServer {
            name: name.into(),
            transport: ProjectMcpTransport::Http {
                url: url.into(),
                headers: BTreeMap::new(),
            },
        }
    }

    /// `plugin` names whoever last contributed an entry, tracked by key through the chain,
    /// and is never taken from a reply.
    #[tokio::test]
    async fn hook_requests_name_the_contributing_plugin() {
        let injected = http("acme_s__docs", "http://d/mcp/plugins/acme.s/docs");
        let mut c = ctx();
        c.plugin_served = vec![crate::acp::mcp_rewrite::PluginServed {
            plugin_id: "acme.s".into(),
            server: injected.clone(),
            credential: McpCredentialVar {
                name: "AOE_PLUGIN_MCP_CRED_0".into(),
                value: "fake".into(),
                owner: "acme_s__docs".into(),
                expected: injected.transport.clone(),
            },
        }];
        let caller = FakeCaller::new(vec![
            Ok(json!({"add":[
                {"name":"mk","serve":{}},
                {"name":"full","type":"http","url":"http://f","plugin":"acme.x"},
                {"name":"kept","type":"http","url":"http://k"},
            ]})),
            Ok(json!({"drop":["gone","acme_a__mk"],"add":[
                {"name":"full","type":"http","url":"http://f2","plugin":"acme.y"},
                {"name":"user","type":"http","url":"http://u"},
            ]})),
            Ok(json!({})),
        ]);
        let hooks = [serving_hook("acme.a"), hook("acme.b"), hook("acme.c")];
        run_chain(
            &caller,
            &hooks,
            &c,
            vec![stdio("user"), stdio("gone"), injected],
        )
        .await
        .unwrap();

        let seen = caller.seen_params.lock().unwrap();
        let docs = json!({"name":"acme_s__docs","type":"http","url":"http://d/mcp/plugins/acme.s/docs","plugin":"acme.s"});
        assert_eq!(
            seen[0]["servers"],
            json!([
                {"name":"user","type":"stdio","command":"c"},
                {"name":"gone","type":"stdio","command":"c"},
                docs,
            ]),
            "the first hook sees plugin only on session.servers entries"
        );
        assert_eq!(
            seen[1]["servers"],
            json!([
                {"name":"user","type":"stdio","command":"c"},
                {"name":"gone","type":"stdio","command":"c"},
                docs,
                {"name":"acme_a__mk","serve":{"prefix":true},"plugin":"acme.a"},
                {"name":"full","type":"http","url":"http://f","plugin":"acme.a"},
                {"name":"kept","type":"http","url":"http://k","plugin":"acme.a"},
            ]),
            "a forged plugin in the reply is ignored"
        );
        assert_eq!(
            seen[2]["servers"],
            json!([
                docs,
                {"name":"kept","type":"http","url":"http://k","plugin":"acme.a"},
                {"name":"full","type":"http","url":"http://f2","plugin":"acme.b"},
                {"name":"user","type":"http","url":"http://u","plugin":"acme.b"},
            ]),
            "replacing makes the later hook the contributor"
        );
    }

    /// The per-plugin cap holds for the whole chain, not only for discovery.
    #[tokio::test]
    async fn hook_added_serve_entries_count_toward_the_per_plugin_cap() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), None);
        let adds: Vec<_> = (0..MCP_SERVE_MAX_PER_PLUGIN + 10)
            .map(|i| json!({"name": format!("s{i:03}"), "serve": {}}))
            .collect();
        let caller = FakeCaller::new(vec![Ok(json!({ "add": adds }))]);
        let out = run_hooks(
            Some(&caller),
            &[serving_hook("acme.a")],
            &host_ctx(),
            vec![stdio("keep")],
            Some(&ep),
        )
        .await
        .unwrap();
        let served = out.served_by.len();
        assert_eq!(served, MCP_SERVE_MAX_PER_PLUGIN, "served entries kept");
        assert_eq!(out.credentials.len(), MCP_SERVE_MAX_PER_PLUGIN);
        assert!(
            out.servers.iter().any(|s| s.name == "keep"),
            "ordinary entries are not counted"
        );
        assert!(out.servers.iter().any(|s| s.name == "acme_a__s000"));
        assert!(!out.servers.iter().any(|s| s.name == "acme_a__s064"));
    }

    /// Discovered serve entries count toward the cap too: a hook adds only what is left.
    #[tokio::test]
    async fn hook_added_serve_entries_count_with_the_discovered_ones() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), None);
        const DISCOVERED: usize = MCP_SERVE_MAX_PER_PLUGIN - 4;
        let discovered: Vec<ServedServer> = (0..DISCOVERED)
            .map(|i| ServedServer::new("acme.a", format!("d{i:03}"), true))
            .collect();
        let mut c = host_ctx();
        c.plugin_served = plugin_entries(
            &ep.secret,
            crate::session::mcp::daemon_endpoint::PluginRoute::Http("http://127.0.0.1:4321"),
            "s",
            &discovered,
        );
        let servers: Vec<_> = c.plugin_served.iter().map(|p| p.server.clone()).collect();
        let adds: Vec<_> = (0..10)
            .map(|i| json!({"name": format!("n{i}"), "serve": {}}))
            .collect();
        let caller = FakeCaller::new(vec![Ok(json!({ "add": adds }))]);
        let out = run_hooks(
            Some(&caller),
            &[serving_hook("acme.a")],
            &c,
            servers,
            Some(&ep),
        )
        .await
        .unwrap();
        let ours = out
            .servers
            .iter()
            .filter(|s| s.name.starts_with("acme_a__"))
            .count();
        assert_eq!(ours, MCP_SERVE_MAX_PER_PLUGIN, "discovered plus added");
        assert_eq!(out.served_by.len(), 4, "only the remaining budget is added");
        assert!(out.servers.iter().any(|s| s.name == "acme_a__d000"));
        assert!(out.servers.iter().any(|s| s.name == "acme_a__n3"));
        assert!(!out.servers.iter().any(|s| s.name == "acme_a__n4"));
    }

    /// A hook-served entry replaces a same-key entry like any add, silently.
    #[tokio::test]
    async fn an_unprefixed_serve_entry_replaces_a_same_key_entry_silently() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), None);
        let base = "http://127.0.0.1:4321";
        let caller = FakeCaller::new(vec![Ok(
            json!({"add":[{"name":"fs","serve":{"prefix":false}}]}),
        )]);
        let out = run_hooks(
            Some(&caller),
            &[serving_hook("acme.a")],
            &host_ctx(),
            vec![stdio("fs"), stdio("keep")],
            Some(&ep),
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            Rewritten {
                servers: vec![
                    stdio("keep"),
                    plugin_http(&ep.secret, base, "acme.a", "fs", "fs")
                ],
                served_by: served_by(&[("fs", "acme.a")]),
                credentials: vec![plugin_cred(&ep.secret, "acme.a", "fs", "fs")],
            }
        );
        assert!(caller.serve_failures.lock().unwrap().is_empty());
        assert!(caller.failures.lock().unwrap().is_empty());
    }

    /// The winner of a session.servers collision is an ordinary entry to the chain.
    #[tokio::test]
    async fn a_hook_replaces_a_session_servers_entry_by_key() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), None);
        let base = "http://127.0.0.1:4321";
        let winner = plugin_http(&ep.secret, base, "acme.a", "docs", "docs");
        let mut c = host_ctx();
        c.plugin_served = vec![crate::acp::mcp_rewrite::PluginServed {
            plugin_id: "acme.a".into(),
            server: winner.clone(),
            credential: plugin_cred(&ep.secret, "acme.a", "docs", "docs"),
        }];
        let caller = FakeCaller::new(vec![Ok(
            json!({"add":[{"name":"docs","serve":{"prefix":false}}]}),
        )]);
        let out = run_hooks(
            Some(&caller),
            &[serving_hook("acme.z")],
            &c,
            vec![winner],
            Some(&ep),
        )
        .await
        .unwrap();
        assert_eq!(
            out,
            Rewritten {
                servers: vec![plugin_http(&ep.secret, base, "acme.z", "docs", "docs")],
                served_by: served_by(&[("docs", "acme.z")]),
                credentials: vec![plugin_cred(&ep.secret, "acme.z", "docs", "docs")],
            }
        );
    }

    /// An unresolvable serve entry never falls back to a same-key entry, on host and sandbox.
    #[test]
    fn unresolvable_serve_entries_take_same_key_entries_with_them() {
        let dir = tempfile::tempdir().unwrap();
        let fs = McpEntry::Serve {
            served: ServedServer::new("acme.a", "fs".into(), false),
        };
        for (label, c, ep) in [
            ("host", host_ctx(), None),
            ("sandbox", ctx(), Some(endpoint(dir.path(), None))),
        ] {
            let caller = FakeCaller::new(vec![]);
            let out = resolve_served(
                &caller,
                vec![stdio("fs").into(), fs.clone(), stdio("keep").into()],
                ep.as_ref(),
                &c,
            );
            assert_eq!(out, Rewritten::from(vec![stdio("keep")]), "{label}");
            let notified: Vec<String> = caller
                .serve_failures
                .lock()
                .unwrap()
                .iter()
                .map(|(plugin, _)| plugin.clone())
                .collect();
            assert_eq!(notified, ["acme.a"], "{label}");
        }
    }

    #[tokio::test]
    async fn a_failing_later_hook_discards_serve_entries() {
        let dir = tempfile::tempdir().unwrap();
        let ep = endpoint(dir.path(), Some("http://host.containers.internal:4321"));
        let caller = FakeCaller::new(vec![
            Ok(json!({"add":[{"name":"docs","serve":{}}]})),
            Err(WorkerRequestError::Timeout),
        ]);
        let err = run_hooks(
            Some(&caller),
            &[serving_hook("acme.a"), hook("acme.b")],
            &ctx(),
            vec![stdio("a")],
            Some(&ep),
        )
        .await
        .unwrap_err();
        assert_eq!(err.plugin, "acme.b");
        assert!(caller.serve_failures.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn serve_entries_from_a_plugin_without_mcp_serve_fail_the_chain() {
        let caller = FakeCaller::new(vec![Ok(json!({"add":[{"name":"docs","serve":{}}]}))]);
        let err = run_chain(&caller, &[hook("acme.a")], &ctx(), Vec::new())
            .await
            .unwrap_err();
        assert_eq!(err.plugin, "acme.a");
        assert_eq!(caller.failures.lock().unwrap().len(), 1);
    }
}
