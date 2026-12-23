//! `POST /api/mcp/tools`: a server's tools with their switches. Listing runs the server.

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
use crate::daemon::{McpSwitchState, McpToggleQuery, McpToolList, McpToolQuery, McpToolRow};
use crate::session::mcp::mcp_model::{self, ResolvedMcpServer, ToggleScope};
use crate::session::mcp::mcp_toggle::ToggleLayer;
use crate::session::mcp::tool_policy::{self, McpToolGroup};

const LIST_TIMEOUT: Duration = Duration::from_secs(20);
const LIST_PAGES: usize = 20;
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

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
    let listed = if query.key.is_empty() {
        Ok(Vec::new())
    } else {
        listed_tools(&state, &scope, &query.key).await
    };
    Json(tool_list(&scope, &query.key, listed)).into_response()
}

fn tool_list(
    scope: &ToggleScope,
    key: &str,
    listed: Result<Vec<(String, bool)>, String>,
) -> McpToolList {
    let layers = scope.toggles.tool_layers();
    let own = match scope.own_layer() {
        ToggleLayer::Session => 0,
        ToggleLayer::Project => 1,
        ToggleLayer::Profile => 2,
        ToggleLayer::Global | ToggleLayer::Default => 3,
    };
    let state = |tool: Option<&str>, group: Option<McpToolGroup>, own_value: Option<bool>| {
        let decision = tool_policy::decide(key, tool, group, layers, scope.toggles.unreadable);
        McpSwitchState {
            enabled: decision.enabled,
            decided_by: wire_layer(decision.decided_by),
            own: own_value,
        }
    };
    let stored = layers[own].servers.get(key);
    let group_state = |group| {
        let own_value = if key.is_empty() {
            layers[own].all.get(group)
        } else {
            stored.and_then(|server| server.group(group))
        };
        state(None, Some(group), own_value)
    };
    let row = |name: &str, read_only: Option<bool>| {
        let group = read_only.map(|read_only| {
            if read_only {
                McpToolGroup::Read
            } else {
                McpToolGroup::Write
            }
        });
        let own_value = stored.and_then(|server| server.tools.get(name).copied());
        McpToolRow {
            name: name.to_string(),
            read_only,
            state: state(Some(name), group, own_value),
        }
    };
    let (listed, error) = match listed {
        Ok(listed) => (listed, None),
        Err(error) => (Vec::new(), Some(error)),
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
    }
}

/// `(name, read-only)` of every tool the server behind `key` offers.
async fn listed_tools(
    state: &Arc<AppState>,
    scope: &ToggleScope,
    key: &str,
) -> Result<Vec<(String, bool)>, String> {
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
            .map(hints);
    }
    let profile = scope.profile.clone();
    let name = key.to_string();
    let defined = tokio::task::spawn_blocking(move || {
        let server = mcp_model::owned_server(profile.as_deref(), &name)?;
        let env = mcp_model::session_env_for_discovery(profile.as_deref());
        let logins = server.1;
        Some((server.0, env, logins))
    })
    .await
    .map_err(|_| "The server's configuration could not be read.".to_string())?;
    let Some((server, env, logins)) = defined else {
        if key == crate::plugin::mcp_serve::AOE_SERVER_KEY {
            return Ok(hints(crate::server::mcp::session_tools(state.clone())));
        }
        return Err("No server of this name is configured.".to_string());
    };
    let token = match logins {
        Some(id) => match state.mcp_auth.proxy_target(&id).await {
            Ok((_, Ok(token))) => Some(token),
            _ => return Err("The server's login is not usable; log in again.".to_string()),
        },
        None => None,
    };
    tokio::time::timeout(LIST_TIMEOUT, ask(server, &env, token))
        .await
        .map_err(|_| "The server did not list its tools in time.".to_string())?
}

/// Starts the server, or the forwarder for an http one, and pages through `tools/list`.
async fn ask(
    server: ResolvedMcpServer,
    env: &[(String, String)],
    token: Option<String>,
) -> Result<Vec<(String, bool)>, String> {
    let failed = || "The server did not answer with its tools.".to_string();
    let entry = crate::acp::mcp_config::project_servers_to_acp(
        vec![server],
        env,
        crate::acp::mcp_config::PluginCredentials::None,
    )
    .pop()
    .ok_or_else(failed)?;
    let mut command = match entry {
        McpServer::Stdio(stdio) => {
            let mut command = tokio::process::Command::new(stdio.command);
            command
                .args(stdio.args)
                .envs(stdio.env.into_iter().map(|v| (v.name, v.value)));
            command
        }
        McpServer::Http(http) => {
            let scripts = crate::acp::mcp_tool_filter::host_scripts()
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
                .args([scripts.forwarder.as_str(), "--direct"])
                .envs(crate::acp::mcp_tool_filter::direct_env(http.url, headers));
            command
        }
        _ => return Err("Tools of an sse server cannot be listed.".to_string()),
    };
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "The server could not be started.".to_string())?;
    // A server behind `npx` or a shell outlives a kill of the direct child alone.
    let _group = KillGroup(child.id());
    let mut input = child.stdin.take().ok_or_else(failed)?;
    let mut output = BufReader::new(child.stdout.take().ok_or_else(failed)?);

    let initialize = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": {"name": "aoe", "version": env!("CARGO_PKG_VERSION")},
    }});
    send(&mut input, &initialize).await.ok_or_else(failed)?;
    answer(&mut output, 0).await.ok_or_else(failed)?;
    let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    send(&mut input, &ready).await.ok_or_else(failed)?;

    let mut tools = Vec::new();
    let mut params = json!({});
    for id in 1..=LIST_PAGES {
        let list = json!({"jsonrpc": "2.0", "id": id, "method": "tools/list", "params": params});
        send(&mut input, &list).await.ok_or_else(failed)?;
        let result = answer(&mut output, id).await.ok_or_else(failed)?;
        for tool in result["tools"].as_array().ok_or_else(failed)? {
            if let Some(name) = tool["name"].as_str() {
                let read_only = tool["annotations"]["readOnlyHint"] == true;
                tools.push((name.to_string(), read_only));
            }
        }
        if result["nextCursor"].is_null() {
            break;
        }
        params = json!({"cursor": result["nextCursor"]});
    }
    Ok(tools)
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

/// The `result` of the answer to request `id`, skipping whatever else the server prints.
async fn answer(output: &mut BufReader<tokio::process::ChildStdout>, id: usize) -> Option<Value> {
    use tokio::io::AsyncReadExt;
    loop {
        let mut line = Vec::new();
        let read = (&mut *output)
            .take(MAX_LINE_BYTES as u64)
            .read_until(b'\n', &mut line)
            .await
            .ok()?;
        if read == 0 {
            return None;
        }
        let Ok(mut message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if message["id"] == id && message.get("method").is_none() {
            return message.get_mut("result").map(Value::take);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::session::mcp::mcp_model::McpProvenance;
    use crate::session::mcp::project_mcp::{ProjectMcpServer, ProjectMcpTransport};

    #[tokio::test]
    async fn listing_follows_pages_and_treats_an_unmarked_tool_as_write() {
        let script = r#"
            read _; echo '{"jsonrpc":"2.0","id":0,"result":{}}'
            read _; read _
            echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"get","annotations":{"readOnlyHint":true}}],"nextCursor":"2"}}'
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

        let tools = ask(server, &[], None).await.unwrap();
        assert_eq!(tools, [("get".into(), true), ("put".into(), false)]);
    }
}
