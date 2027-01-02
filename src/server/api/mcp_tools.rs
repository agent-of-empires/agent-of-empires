//! `POST /api/mcp/tools`: a server's tools with their switches. Listing runs the server.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::schema::McpServer;
use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::mcp::{toggle_scope, wire_layer};
use super::mutation_guard::ElevatedMutationGuard;
use super::{api_error, AppState};
use crate::daemon::{
    McpKnownTool, McpSwitchState, McpToggleQuery, McpToolList, McpToolQuery, McpToolRow,
};
use crate::plugin::mcp_serve::PluginListing;
use crate::session::mcp::mcp_model::{self, ResolvedMcpServer, ToggleScope};
use crate::session::mcp::mcp_toggle::{self, ToggleLayer};
use crate::session::mcp::project_mcp::ProjectMcpTransport;
use crate::session::mcp::tool_policy::{self, McpToolGroup};

const LIST_TIMEOUT: Duration = Duration::from_secs(20);
const LIST_PAGES: usize = 20;
/// Above what the forwarder gives a server to end its session.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Why a server's tools are not listed.
struct ListError {
    message: String,
    no_retry: bool,
}

impl From<&str> for ListError {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

impl From<String> for ListError {
    fn from(message: String) -> Self {
        Self {
            message,
            no_retry: false,
        }
    }
}

pub async fn post_mcp_tools(
    State(state): State<Arc<AppState>>,
    _guard: ElevatedMutationGuard,
    body: Result<Json<McpToolQuery>, axum::extract::rejection::JsonRejection>,
) -> axum::response::Response {
    if let Some(response) = super::cityhall_block(&state) {
        return response;
    }
    if state.read_only {
        return super::read_only_response();
    }
    let Ok(Json(query)) = body else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "request body is not a valid MCP tool query",
        );
    };
    let scope = McpToggleQuery {
        agent: None,
        profile: query.profile,
        project: query.project,
        session: query.session,
    };
    let scope = match toggle_scope(&state, scope).await {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let known = query.known.map(|known| {
        known
            .into_iter()
            .map(|McpKnownTool { name, read_only }| (name, read_only))
            .collect()
    });
    let listed = if query.key.is_empty() {
        Ok(Vec::new())
    } else if let Some(known) = known {
        Ok(known)
    } else {
        listed_tools(&state, &scope, &query.key).await
    };
    let replaced = !query.key.is_empty() && replaced_by_project(&scope, &query.key).await;
    let also = endpoint_entry(&scope, &query.key).await;
    let mut list = tool_list(&scope, &query.key, also.as_deref(), listed);
    list.replaced_by_project = replaced;
    Json(list).into_response()
}

/// The entry a Session serves `plugin`'s `server` under, if it is also a configured server's name,
/// whose switches the endpoint applies too.
fn configured_entry(
    listings: &[PluginListing],
    plugin: &str,
    server: &str,
    configured: Option<&std::collections::BTreeSet<String>>,
) -> Option<String> {
    let entry = listings
        .iter()
        .filter(|listing| listing.plugin_id == plugin)
        .flat_map(|listing| &listing.servers)
        .find(|served| served.name == server)?;
    // As the endpoint: any name may be configured while an `mcp.json` cannot be read.
    configured
        .is_none_or(|names| names.contains(&entry.entry_key))
        .then(|| entry.entry_key.clone())
}

/// The [`configured_entry`] of a Session's plugin server `key`.
async fn endpoint_entry(scope: &ToggleScope, key: &str) -> Option<String> {
    let (plugin, server) = key.strip_prefix("plugin:")?.split_once('/')?;
    let session = scope.session_id.as_deref()?;
    let listings = crate::plugin::mcp_serve::list_plugin_servers(
        &scope.agent,
        scope.profile.as_deref(),
        scope
            .launch_cwd
            .as_deref()
            .or(scope.project_path.as_deref()),
        Some(session),
        &scope.toggles,
        scope.sandbox.clone(),
    )
    .await;
    let profile = scope.profile.clone();
    let configured =
        tokio::task::spawn_blocking(move || mcp_model::readable_server_names(profile.as_deref()))
            .await
            .unwrap_or_default();
    configured_entry(&listings, plugin, server, configured.as_ref())
}

fn tool_list(
    scope: &ToggleScope,
    key: &str,
    also: Option<&str>,
    listed: Result<Vec<(String, bool)>, ListError>,
) -> McpToolList {
    let layers = scope.toggles.tool_layers();
    let server_of = |key: &str| {
        let toggles = &scope.toggles;
        toggles.fail_closed(mcp_toggle::decide(key, &toggles.layers()))
    };
    // A server that is off has no tools on.
    let server_off = (!key.is_empty())
        .then(|| {
            std::iter::once(key)
                .chain(also)
                .map(server_of)
                .find(|server| !server.enabled)
        })
        .flatten();
    let own = scope.toggles.own_tools(scope.own_layer());
    let state = |tool: Option<&str>, group: Option<McpToolGroup>, own_value: Option<bool>| {
        let decide = |key| tool_policy::decide(key, tool, group, layers, scope.toggles.unreadable);
        // Off under either key is off, as the endpoint applies both. A default of the
        // configured entry does not hide a switch of the plugin server.
        let decision = std::iter::once(key)
            .chain(also)
            .map(decide)
            .reduce(|first, next| {
                let unset = first.decided_by == ToggleLayer::Default;
                if first.enabled && (unset || !next.enabled) {
                    next
                } else {
                    first
                }
            })
            .unwrap_or_else(|| decide(key));
        McpSwitchState {
            enabled: server_off.is_none() && decision.enabled,
            decided_by: wire_layer(
                server_off.map_or(decision.decided_by, |server| server.decided_by),
            ),
            own: own_value,
        }
    };
    let stored = own.servers.get(key);
    let group_state = |group| {
        let own_value = if key.is_empty() {
            own.all.get(group)
        } else {
            stored.and_then(|server| server.group(group))
        };
        state(None, Some(group), own_value)
    };
    let row = |name: &str, read_only: Option<bool>| {
        // As enforced: a tool without a hint counts as write.
        let group = Some(if read_only == Some(true) {
            McpToolGroup::Read
        } else {
            McpToolGroup::Write
        });
        let own_value = stored.and_then(|server| server.tools.get(name).copied());
        McpToolRow {
            name: name.to_string(),
            read_only,
            state: state(Some(name), group, own_value),
        }
    };
    let (listed, error, no_retry) = match listed {
        Ok(listed) => (listed, None, false),
        Err(error) => (Vec::new(), Some(error.message), error.no_retry),
    };
    let mut tools: Vec<McpToolRow> = listed
        .iter()
        .map(|(name, read_only)| row(name, Some(*read_only)))
        .collect();
    let unlisted: std::collections::BTreeSet<&String> = layers
        .iter()
        .filter_map(|toggles| toggles.servers.get(key))
        .flat_map(|server| server.tools.keys())
        .filter(|name| !listed.iter().any(|(listed, _)| listed == *name))
        .collect();
    tools.extend(unlisted.into_iter().map(|name| row(name, None)));
    McpToolList {
        read: group_state(McpToolGroup::Read),
        write: group_state(McpToolGroup::Write),
        tools,
        error,
        no_retry,
        replaced_by_project: false,
    }
}

async fn replaced_by_project(scope: &ToggleScope, key: &str) -> bool {
    let (scope, key) = (scope.clone(), key.to_string());
    tokio::task::spawn_blocking(move || mcp_model::replaced_by_project(&scope, &key))
        .await
        .unwrap_or_default()
}

/// `(name, read-only)` of every tool the server behind `key` offers.
async fn listed_tools(
    state: &Arc<AppState>,
    scope: &ToggleScope,
    key: &str,
) -> Result<Vec<(String, bool)>, ListError> {
    let hints = |tools: Vec<rmcp::model::Tool>| {
        tools
            .into_iter()
            .map(|tool| {
                let read_only = crate::server::mcp::read_only_hint(&tool) == Some(true);
                (tool.name.into_owned(), read_only)
            })
            .collect()
    };
    if let Some((plugin, server)) = key
        .strip_prefix("plugin:")
        .and_then(|rest| rest.split_once('/'))
    {
        let session = scope.session_id.as_deref();
        return crate::server::mcp_plugins::listed_tools(state, plugin, server, session)
            .await
            .map(hints)
            .map_err(|message| listing_error(message, scope, key));
    }
    // Without a profile the dashboard still lists the served profile's servers.
    let profile = match scope.profile.clone() {
        Some(profile) => Some(profile),
        None => state.blocking_on_served_profile(str::to_string).await.ok(),
    };
    let name = key.to_string();
    let cwd = scope.launch_cwd.clone().filter(|dir| dir.is_dir());
    let sandboxed = scope.sandbox.is_some();
    let defined = tokio::task::spawn_blocking(move || {
        let server = mcp_model::owned_server(profile.as_deref(), &name)?;
        let logins = server.1;
        let contained = sandboxed || crate::session::config::sandbox_required();
        // A launch gives a sandboxed Session no host environment to expand either.
        let env = if contained {
            Vec::new()
        } else {
            mcp_model::session_env_for_discovery(profile.as_deref())
        };
        let baseline = listing_baseline(profile.as_deref());
        Some((server.0, env, baseline, logins, contained))
    })
    .await
    .map_err(|_| "The server's configuration could not be read.".to_string())?;
    let Some((server, env, baseline, logins, contained)) = defined else {
        if key == crate::plugin::mcp_serve::AOE_SERVER_KEY {
            return Ok(hints(crate::server::mcp::session_tools(state.clone())));
        }
        return Err("No server of this name is configured.".into());
    };
    // Its code may be writable from inside the sandbox, so it never runs outside.
    let stdio = matches!(server.def.transport, ProjectMcpTransport::Stdio { .. });
    if stdio && contained {
        let target = switch_target(scope);
        let name = shell_word(key);
        return Err(ListError {
            message: format!(
                "AoE does not start this command server on the host here, since it has to run in a sandbox, so its tools are not listed. Read and write switches still apply. Switch one tool off with `aoe mcp disable {name} --tool <name>{target}`."
            ),
            no_retry: true,
        });
    }
    let token = match &logins {
        Some(id) => match state.mcp_auth.proxy_target(id).await {
            Ok((_, Ok(token))) => Some(token),
            _ => return Err("The server's login is not usable; log in again.".into()),
        },
        None => None,
    };
    let list = |token| {
        ask(
            server.clone(),
            &baseline,
            &env,
            cwd.clone(),
            token,
            LIST_TIMEOUT,
        )
    };
    let mut listed = list(token.clone()).await;
    // A token can be refused before it expires.
    if let (Err(error), Some(id), Some(token)) = (&listed, &logins, &token) {
        if error == REJECTED {
            if let Ok(fresh) = state.mcp_auth.fresh_token_forced(id, token).await {
                listed = list(Some(fresh)).await;
            }
        }
    }
    listed.map_err(|message| listing_error(message, scope, key))
}

fn shell_word(value: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-:".contains(c);
    if value.chars().all(plain) {
        value.to_string()
    } else {
        crate::session::environment::shell_escape(value)
    }
}

/// The `aoe mcp disable` options that write to the layer `scope` shows.
fn switch_target(scope: &ToggleScope) -> String {
    if let Some(id) = scope.session_id.as_deref() {
        return format!(" --session {id}");
    }
    let mut target = String::new();
    if let Some(profile) = scope.profile.as_deref() {
        if matches!(
            scope.own_layer(),
            ToggleLayer::Profile | ToggleLayer::Project
        ) {
            target.push_str(&format!(" -p {}", shell_word(profile)));
        }
    }
    if let Some(project) = scope.project_path.as_deref() {
        target.push_str(&format!(
            " --project {}",
            shell_word(&project.to_string_lossy())
        ));
    }
    target
}

const SSE: &str = "Tools of an sse server cannot be listed.";

/// The Daemon variables a host launch under `profile` would inherit. The listing gets no
/// others, so a server sees no Daemon secret here that a Session would not give it.
fn listing_baseline(profile: Option<&str>) -> Vec<(String, String)> {
    let profile = profile.unwrap_or_default();
    let mut env = crate::session::environment::inherited_host_env(profile);
    let base = crate::session::environment::HOST_BASE_ENV_KEYS.iter();
    env.extend(base.filter_map(|&key| Some((key.to_string(), std::env::var(key).ok()?))));
    env
}

/// Starts the server, or the forwarder for an http one, and pages through `tools/list`.
async fn ask(
    server: ResolvedMcpServer,
    baseline: &[(String, String)],
    env: &[(String, String)],
    cwd: Option<PathBuf>,
    token: Option<String>,
    limit: Duration,
) -> Result<Vec<(String, bool)>, String> {
    let failed = || UNANSWERED.to_string();
    let entry = crate::acp::mcp_config::project_servers_to_acp(
        vec![server],
        env,
        crate::acp::mcp_config::PluginCredentials::None,
    )
    .pop()
    .ok_or_else(failed)?;
    let http = matches!(entry, McpServer::Http(_));
    let mut command = match entry {
        McpServer::Stdio(stdio) => {
            let mut command = tokio::process::Command::new(stdio.command);
            command
                .env_clear()
                .envs(baseline.iter().map(|(name, value)| (name, value)))
                .args(stdio.args)
                .envs(env.iter().map(|(name, value)| (name, value)))
                .envs(stdio.env.into_iter().map(|v| (v.name, v.value)));
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            command
        }
        McpServer::Http(http) => {
            let scripts = tokio::task::spawn_blocking(crate::acp::mcp_tool_filter::host_scripts)
                .await
                .ok()
                .flatten()
                .ok_or_else(|| "Listing an http server takes `node`.".to_string())?;
            let mut headers: Vec<(String, String)> = http
                .headers
                .into_iter()
                .map(|header| (header.name, header.value))
                .collect();
            if let Some(token) = token {
                headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
                headers.push(("authorization".into(), format!("Bearer {token}")));
            }
            let mut command = tokio::process::Command::new(scripts.node);
            command
                .env_clear()
                .envs(baseline.iter().map(|(name, value)| (name, value)))
                .args([scripts.forwarder.as_str(), "--direct"])
                .envs(crate::acp::mcp_tool_filter::direct_env(http.url, headers));
            command
        }
        _ => return Err(SSE.to_string()),
    };
    #[cfg(unix)]
    command.process_group(0);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let deadline = tokio::time::Instant::now() + limit;
    let mut handshake = true;
    loop {
        let mut child = command
            .spawn()
            .map_err(|_| "The server could not be started.".to_string())?;
        // A server behind `npx` or a shell outlives a kill of the direct child alone.
        let _group = KillGroup(child.id());
        let mut input = child.stdin.take().ok_or_else(failed)?;
        let mut output = BufReader::new(child.stdout.take().ok_or_else(failed)?);
        let paging = page_tools(&mut input, &mut output, handshake);
        let listed = tokio::time::timeout_at(deadline, paging)
            .await
            .unwrap_or_else(|_| Err("The server did not list its tools in time.".into()));
        if http {
            // The forwarder ends the server's session once its input closes.
            drop(input);
            drop(tokio::time::timeout(CLOSE_TIMEOUT, child.wait()).await);
        }
        match listed {
            // A server may close after refusing the handshake, so it is started again.
            Err(error) if error == NO_HANDSHAKE => handshake = false,
            listed => return listed,
        }
    }
}

async fn page_tools(
    input: &mut tokio::process::ChildStdin,
    output: &mut BufReader<tokio::process::ChildStdout>,
    handshake: bool,
) -> Result<Vec<(String, bool)>, String> {
    let failed = || UNANSWERED.to_string();
    // From 2026-07-28 on there is no handshake and each request describes the client instead.
    let mut params = if handshake {
        let initialize = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "aoe", "version": env!("CARGO_PKG_VERSION")},
        }});
        send(input, &initialize).await.ok_or(NO_HANDSHAKE)?;
        answer(output, 0).await.map_err(|error| {
            if error == REJECTED {
                error
            } else {
                NO_HANDSHAKE.into()
            }
        })?;
        let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        send(input, &ready).await.ok_or_else(failed)?;
        json!({})
    } else {
        json!({"_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name": "aoe", "version": env!("CARGO_PKG_VERSION")},
        }})
    };

    let mut tools = Vec::new();
    for id in 1..=LIST_PAGES {
        let list = json!({"jsonrpc": "2.0", "id": id, "method": "tools/list", "params": params});
        send(input, &list).await.ok_or_else(failed)?;
        let result = answer(output, id).await?;
        for tool in result["tools"].as_array().ok_or_else(failed)? {
            if let Some(name) = tool["name"].as_str() {
                let read_only = tool["annotations"]["readOnlyHint"] == true;
                tools.push((name.to_string(), read_only));
            }
        }
        if result["nextCursor"].is_null() {
            return Ok(tools);
        }
        params["cursor"] = result["nextCursor"].clone();
    }
    Err(too_many_pages())
}

struct KillGroup(Option<u32>);

impl Drop for KillGroup {
    fn drop(&mut self) {
        if let Some(leader) = self.0 {
            crate::process::worker::kill_process_group(leader);
        }
    }
}

async fn send(input: &mut tokio::process::ChildStdin, message: &Value) -> Option<()> {
    input
        .write_all(format!("{message}\n").as_bytes())
        .await
        .ok()
}

const UNANSWERED: &str = "The server did not answer with its tools.";
/// Never shown: the listing is tried again without a handshake.
const NO_HANDSHAKE: &str = "no handshake";
const REJECTED: &str = "The server refused access: the login is missing or no longer valid. Log in if the server offers it, or check the headers in its entry, then press Retry.";

pub(crate) fn too_many_pages() -> String {
    format!(
        "The server has more than {LIST_PAGES} pages of tools, so the list would be incomplete."
    )
}

/// Retry cannot shorten a list, so this names the way around it.
fn listing_error(message: String, scope: &ToggleScope, key: &str) -> ListError {
    if message != too_many_pages() {
        let no_retry = message == SSE;
        return ListError { message, no_retry };
    }
    let target = switch_target(scope);
    let name = shell_word(key);
    ListError {
        message: format!(
            "{message} Switch one tool with `aoe mcp disable {name} --tool <name>{target}`."
        ),
        no_retry: true,
    }
}

/// The `result` of the answer to request `id`, skipping whatever else the server prints.
async fn answer(
    output: &mut BufReader<tokio::process::ChildStdout>,
    id: usize,
) -> Result<Value, String> {
    use tokio::io::AsyncReadExt;
    loop {
        let mut line = Vec::new();
        let read = (&mut *output)
            .take(MAX_LINE_BYTES as u64)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| UNANSWERED)?;
        if read == 0 {
            return Err(UNANSWERED.into());
        }
        let Ok(mut message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if message["id"].as_f64() == Some(id as f64) && message.get("method").is_none() {
            // The forwarder's own words for a status without a reply.
            let refused = message["error"]["message"]
                .as_str()
                .is_some_and(|text| text.ends_with("answered HTTP 401."));
            return match message.get_mut("result") {
                Some(result) => Ok(result.take()),
                None if refused => Err(REJECTED.into()),
                None => Err(UNANSWERED.into()),
            };
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::session::mcp::mcp_model::McpProvenance;
    use crate::session::mcp::project_mcp::ProjectMcpServer;
    use crate::session::mcp::tool_policy::McpToolToggles;

    #[test]
    fn a_switch_on_the_configured_entry_shows_on_the_plugins_server() {
        use crate::plugin::mcp_serve::{PluginListStatus, ServedServer};
        for prefix in [false, true] {
            let served = ServedServer::new("acme.plug", "srv".into(), prefix);
            let entry = served.entry_key.clone();
            let listings = [PluginListing {
                plugin_id: "acme.plug".into(),
                status: PluginListStatus::Offered,
                servers: vec![served],
            }];
            let none = Some(Default::default());
            assert_eq!(
                configured_entry(&listings, "acme.plug", "srv", none.as_ref()),
                None
            );
            let names = Some([entry.clone()].into());
            let also = configured_entry(&listings, "acme.plug", "srv", names.as_ref());
            assert_eq!(also.as_ref(), Some(&entry));

            let mut session = McpToolToggles::default();
            session.servers.entry(entry).or_default().write = Some(false);
            let scope = ToggleScope {
                agent: "claude".into(),
                profile: None,
                project_path: None,
                launch_cwd: None,
                repo_config: None,
                session_id: Some("s".into()),
                toggles: mcp_toggle::OwnedToggleLayers::default().with_session_tools(&session),
                sandbox: None,
            };
            let listed = Ok(vec![("put".to_string(), false)]);
            let list = tool_list(&scope, "plugin:acme.plug/srv", also.as_deref(), listed);
            assert!(!list.tools[0].state.enabled, "prefix: {prefix}");
            assert!(!list.write.enabled && list.read.enabled, "prefix: {prefix}");
            assert_eq!(list.write.own, None);

            // The configured entry's default does not hide the plugin server's own switch.
            let mut session = McpToolToggles::default();
            let own = session.servers.entry("plugin:acme.plug/srv".into());
            own.or_default().write = Some(true);
            let scope = ToggleScope {
                toggles: mcp_toggle::OwnedToggleLayers::default().with_session_tools(&session),
                ..scope
            };
            let listed = Ok(vec![("put".to_string(), false)]);
            let list = tool_list(&scope, "plugin:acme.plug/srv", also.as_deref(), listed);
            let chosen = wire_layer(ToggleLayer::Session);
            assert_eq!(list.tools[0].state.decided_by, chosen, "prefix: {prefix}");
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn listing_follows_pages_and_treats_an_unmarked_tool_as_write() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::set(&[("LISTING_SENTINEL", "leak")]);
        let script = r#"
            [ -z "$LISTING_SENTINEL" ] || exit 1
            read _; echo '{"jsonrpc":"2.0","id":0.0,"result":{}}'
            read _; read _
            echo '{"jsonrpc":"2.0","id":1.0,"result":{"tools":[{"name":"get","annotations":{"readOnlyHint":true}}],"nextCursor":"2"}}'
            read _
            echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"put"}]}}'
        "#;
        let server = ResolvedMcpServer {
            def: ProjectMcpServer {
                name: "docs".into(),
                transport: ProjectMcpTransport::Stdio {
                    command: "sh".into(),
                    args: vec!["-c".into(), script.into()],
                    env: Default::default(),
                },
            },
            provenance: McpProvenance::Global,
            shadowed: Vec::new(),
        };

        let tools = ask(
            server,
            &listing_baseline(None),
            &[],
            None,
            None,
            LIST_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(tools, [("get".into(), true), ("put".into(), false)]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_server_without_the_handshake_is_listed_with_request_metadata() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let script = r#"
            read list
            case "$list" in
                *'"initialize"'*)
                    echo '{"jsonrpc":"2.0","id":0,"error":{"code":-32601,"message":"no"}}'
                    exit ;;
                *tools/list*protocolVersion*2026-07-28*) ;;
                *) exit 1 ;;
            esac
            case "$list" in *clientCapabilities*) ;; *) exit 1 ;; esac
            echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"put"}]}}'
        "#;
        let server = ResolvedMcpServer {
            def: ProjectMcpServer {
                name: "docs".into(),
                transport: ProjectMcpTransport::Stdio {
                    command: "sh".into(),
                    args: vec!["-c".into(), script.into()],
                    env: Default::default(),
                },
            },
            provenance: McpProvenance::Global,
            shadowed: Vec::new(),
        };

        let baseline = listing_baseline(None);
        let tools = ask(server, &baseline, &[], None, None, LIST_TIMEOUT).await;
        assert_eq!(tools.unwrap(), [("put".into(), false)]);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn listing_an_http_server_ends_the_session_it_opened() {
        use std::io::{BufRead, Read, Write};

        if which::which("node").is_err() {
            eprintln!("skipping: no node");
            return;
        }
        let _guard = crate::session::test_support::isolate_app_dir();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let (ended, deleted) = std::sync::mpsc::channel();
        // `tools/list` or `delete` never answers while set.
        let silent = std::sync::Arc::new(std::sync::Mutex::new(""));
        let held = silent.clone();
        // Whether `initialized` was taken, and whether a `tools/list` overtook it.
        let order = std::sync::Arc::new((
            std::sync::Mutex::new((false, false)),
            std::sync::Condvar::new(),
        ));
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let (ended, held, order) = (ended.clone(), held.clone(), order.clone());
                std::thread::spawn(move || {
                    let mut socket = std::io::BufReader::new(socket.unwrap());
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") && socket.read_line(&mut head).unwrap() > 0 {}
                    let head = head.to_lowercase();
                    let length = head.split("content-length: ").nth(1);
                    let length = length.map_or(0, |rest| {
                        rest.split("\r\n").next().unwrap().parse().unwrap()
                    });
                    let mut body = vec![0; length];
                    socket.read_exact(&mut body).unwrap();
                    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
                    let silent = *held.lock().unwrap();
                    let (status, answer) = if head.starts_with("delete ") {
                        ended.send(()).unwrap();
                        ("200 OK", String::new())
                    } else if head.starts_with("get ") {
                        ("405 Method Not Allowed", String::new())
                    } else if body["id"].is_null() {
                        // Takes its time, so a list sent alongside it arrives first.
                        let state = order.0.lock().unwrap();
                        let window = Duration::from_millis(500);
                        let waited = order.1.wait_timeout_while(state, window, |state| !state.1);
                        waited.unwrap().0 .0 = true;
                        ("202 Accepted", String::new())
                    } else {
                        let result = json!({"tools": [{"name": "get"}]});
                        let mut answer =
                            json!({"jsonrpc": "2.0", "id": body["id"], "result": result});
                        let mut state = order.0.lock().unwrap();
                        if body["method"] == "initialize" {
                            *state = (false, false);
                        } else if !state.0 {
                            state.1 = true;
                            order.1.notify_all();
                            answer = json!({"jsonrpc": "2.0", "id": body["id"], "error": {"code": -32600, "message": "early"}});
                        }
                        ("200 OK", answer.to_string())
                    };
                    let unanswered = (silent == "delete" && head.starts_with("delete "))
                        || (silent == "tools/list" && body["method"] == "tools/list");
                    if unanswered {
                        drop(socket.read(&mut [0; 1]));
                        return;
                    }
                    let length = answer.len();
                    write!(
                        socket.get_mut(),
                        "HTTP/1.1 {status}\r\nconnection: close\r\nmcp-session-id: s1\r\ncontent-type: application/json\r\ncontent-length: {length}\r\n\r\n{answer}"
                    )
                    .unwrap();
                });
            }
        });
        let server = ResolvedMcpServer {
            def: ProjectMcpServer {
                name: "docs".into(),
                transport: ProjectMcpTransport::Http {
                    url,
                    headers: Default::default(),
                },
            },
            provenance: McpProvenance::Global,
            shadowed: Vec::new(),
        };

        let limit = Duration::from_secs(5);
        for (quiet, listed) in [("", true), ("delete", true), ("tools/list", false)] {
            *silent.lock().unwrap() = quiet;
            let baseline = listing_baseline(None);
            let asked = ask(server.clone(), &baseline, &[], None, None, limit);
            let tools = tokio::time::timeout(limit * 6, asked)
                .await
                .expect("the listing ends");
            assert_eq!(tools.is_ok(), listed, "{quiet}: {tools:?}");
            assert!(
                deleted.try_recv().is_ok(),
                "{quiet}: the session was left open"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn no_command_server_starts_on_the_host_while_a_sandbox_is_required() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let app_dir = crate::session::get_app_dir().unwrap();
        crate::session::create_profile("work").unwrap();
        std::fs::write(app_dir.join("config.toml"), "[sandbox]\nrequired = true\n").unwrap();
        let started = app_dir.join("started");
        let docs = json!({"command": "touch", "args": [started]});
        let servers = json!({"mcpServers": {"docs": docs}});
        std::fs::write(app_dir.join("mcp.json"), servers.to_string()).unwrap();
        let state = crate::server::test_support::build_test_app_state(Vec::new());
        let query = McpToggleQuery {
            profile: Some("work".into()),
            ..Default::default()
        };
        let scope = toggle_scope(&state, query).await.unwrap();

        let refused = listed_tools(&state, &scope, "docs").await.unwrap_err();

        assert!(refused.no_retry, "{}", refused.message);
        assert!(
            refused.message.contains("<name> -p work`"),
            "{}",
            refused.message
        );
        assert!(!started.exists());

        // Only the forwarder, which needs Node, connects to an http server.
        if crate::acp::mcp_tool_filter::host_scripts().is_none() {
            eprintln!("skipping: no node");
            return;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let web = json!({"type": "http", "url": url, "headers": {"X-Key": "${KEY}"}});
        let servers = json!({"mcpServers": {"web": web}});
        std::fs::write(app_dir.join("mcp.json"), servers.to_string()).unwrap();
        let config = "environment = [\"KEY=host-secret\"]\n[sandbox]\nrequired = true\n";
        std::fs::write(app_dir.join("config.toml"), config).unwrap();
        let sent = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                let read = tokio::io::AsyncReadExt::read_buf(&mut socket, &mut request).await;
                assert!(read.unwrap() > 0, "the request ended early");
            }
            String::from_utf8_lossy(&request).to_lowercase()
        });
        listed_tools(&state, &scope, "web").await.unwrap_err();
        let sent = tokio::time::timeout(LIST_TIMEOUT, sent).await;
        let sent = sent.expect("the listing connects").unwrap();
        assert!(
            sent.contains("x-key") && !sent.contains("host-secret"),
            "{sent}"
        );
    }
}
