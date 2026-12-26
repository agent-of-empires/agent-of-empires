//! Puts `assets/mcp-filter/filter.mjs` in front of the servers whose tool switches the Daemon
//! cannot apply itself. An http server is reached through the forwarder's direct mode.

use std::path::Path;

use agent_client_protocol::v1::schema::{EnvVariable, McpServer, McpServerStdio};

use crate::session::mcp::plugin_socket::{container_forwarder, CONTAINER_DIR};
use crate::session::mcp::tool_policy::ServerToolPolicy;

pub const FILTER: &str = include_str!("../../assets/mcp-filter/filter.mjs");
pub const FILTER_FILE: &str = "filter.mjs";
const HOST_DIR: &str = "mcp-filter";
const DIRECT_URL_ENV: &str = "AOE_MCP_DIRECT_URL";
const DIRECT_HEADER_ENV: &str = "AOE_MCP_DIRECT_HEADER_";

/// What the forwarder's direct mode reads. The environment, not the command line, since a url
/// or header may hold a secret, and one variable each, so an agent expanding `${VAR}` in a value
/// cannot break an encoding around it.
pub fn direct_env(url: String, headers: Vec<(String, String)>) -> Vec<(String, String)> {
    let headers = headers
        .into_iter()
        .enumerate()
        .map(|(index, (name, value))| {
            (
                format!("{DIRECT_HEADER_ENV}{index}"),
                format!("{name}: {value}"),
            )
        });
    std::iter::once((DIRECT_URL_ENV.to_string(), url))
        .chain(headers)
        .collect()
}

/// How the agent's side runs the two scripts.
#[derive(Debug, Clone)]
pub struct Scripts {
    pub node: String,
    pub filter: String,
    pub forwarder: String,
}

/// The scripts inside a sandbox that reaches the Daemon's socket directory.
pub fn sandbox_scripts() -> Scripts {
    Scripts {
        node: "node".to_string(),
        filter: format!("{CONTAINER_DIR}/{FILTER_FILE}"),
        forwarder: container_forwarder(),
    }
}

/// Writes the scripts into the app directory. `None` without a `node` to run them.
pub fn host_scripts() -> Option<Scripts> {
    let node = which::which("node").ok()?.to_str()?.to_string();
    let dir = crate::session::get_app_dir().ok()?.join(HOST_DIR);
    let written = std::fs::create_dir_all(&dir)
        .and_then(|()| write_script(&dir, FILTER_FILE, FILTER))
        .and_then(|()| {
            write_script(
                &dir,
                crate::session::mcp::plugin_socket::FORWARDER_FILE,
                include_str!("../../assets/plugin-mcp/forward.mjs"),
            )
        });
    if let Err(error) = written {
        tracing::warn!(target: "acp.mcp", %error, "could not write the MCP tool filter");
        return None;
    }
    Some(Scripts {
        node,
        filter: dir.join(FILTER_FILE).to_str()?.to_string(),
        forwarder: dir
            .join(crate::session::mcp::plugin_socket::FORWARDER_FILE)
            .to_str()?
            .to_string(),
    })
}

fn write_script(dir: &Path, name: &str, content: &str) -> std::io::Result<()> {
    let path = dir.join(name);
    if std::fs::read(&path).ok().as_deref() == Some(content.as_bytes()) {
        return Ok(());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut tmp, content.as_bytes())?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Wraps every server `policy_for` restricts. One that cannot be wrapped is left out, so a
/// switched-off tool never becomes reachable; its name is returned.
pub fn filter_entries(
    servers: Vec<McpServer>,
    policy_for: impl Fn(&str) -> Option<ServerToolPolicy>,
    scripts: Option<&Scripts>,
) -> (Vec<McpServer>, Vec<String>) {
    let mut dropped = Vec::new();
    let servers = servers
        .into_iter()
        .filter_map(|server| {
            let name = match &server {
                McpServer::Stdio(s) => s.name.clone(),
                McpServer::Http(s) => s.name.clone(),
                McpServer::Sse(s) => s.name.clone(),
                _ => return Some(server),
            };
            let Some(policy) = policy_for(&name).filter(|policy| !policy.unrestricted()) else {
                return Some(server);
            };
            let wrapped = scripts.and_then(|scripts| wrap(server, &policy, scripts));
            if wrapped.is_none() {
                dropped.push(name);
            }
            wrapped
        })
        .collect();
    (servers, dropped)
}

fn wrap(server: McpServer, policy: &ServerToolPolicy, scripts: &Scripts) -> Option<McpServer> {
    let policy = serde_json::to_string(policy).ok()?;
    let mut args = vec![scripts.filter.clone(), policy];
    let (name, env) = match server {
        McpServer::Stdio(s) => {
            args.push(s.command.to_str()?.to_string());
            args.extend(s.args);
            (s.name, s.env)
        }
        McpServer::Http(s) => {
            args.extend([
                scripts.node.clone(),
                scripts.forwarder.clone(),
                "--direct".to_string(),
            ]);
            let headers = s
                .headers
                .into_iter()
                .map(|header| (header.name, header.value))
                .collect();
            let env = direct_env(s.url, headers)
                .into_iter()
                .map(|(name, value)| EnvVariable::new(name, value))
                .collect();
            (s.name, env)
        }
        _ => return None,
    };
    Some(McpServer::Stdio(
        McpServerStdio::new(name, scripts.node.clone())
            .args(args)
            .env(env),
    ))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    use agent_client_protocol::v1::schema::{McpServerHttp, McpServerSse};
    use serde_json::{json, Value};

    use super::*;

    fn read_only() -> ServerToolPolicy {
        ServerToolPolicy {
            read: true,
            write: false,
            tools: Default::default(),
        }
    }

    #[test]
    fn only_restricted_servers_are_wrapped_or_dropped() {
        let scripts = sandbox_scripts();
        let servers = vec![
            McpServer::Stdio(McpServerStdio::new("free", "f")),
            McpServer::Stdio(McpServerStdio::new("local", "l")),
            McpServer::Http(McpServerHttp::new("remote", "https://r")),
            McpServer::Sse(McpServerSse::new("events", "https://e")),
        ];
        let policy = |name: &str| (name != "free").then(read_only);
        let (kept, dropped) = filter_entries(servers.clone(), policy, Some(&scripts));
        assert_eq!(kept[0], servers[0]);
        for wrapped in &kept[1..] {
            let McpServer::Stdio(wrapped) = wrapped else {
                panic!("not wrapped: {wrapped:?}");
            };
            assert_eq!(wrapped.args[0], scripts.filter);
        }
        assert_eq!((kept.len(), dropped), (3, vec!["events".to_string()]));

        let (kept, dropped) = filter_entries(servers, policy, None);
        assert_eq!((kept.len(), dropped.len()), (1, 3));
    }

    /// A server that lists `reader` on page one and `__proto__`, a writer, on page two, and
    /// echoes every call it receives.
    const SERVER: &str = r#"
require("readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  const page = params?.cursor
    ? { tools: [{ name: "__proto__" }] }
    : { tools: [{ name: "reader", annotations: { readOnlyHint: true } }], nextCursor: "2" };
  const result = method === "tools/list" ? page : { content: [], called: params.name };
  console.log(JSON.stringify({ jsonrpc: "2.0", id, result }));
});
"#;

    #[test]
    fn the_filter_classifies_before_the_agent_lists_and_holds_back_writes() {
        let Ok(node) = which::which("node") else {
            eprintln!("skipping: no node");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let filter = dir.path().join(FILTER_FILE);
        std::fs::write(&filter, FILTER).unwrap();
        let mut child = Command::new(&node)
            .arg(&filter)
            .arg(serde_json::to_string(&read_only()).unwrap())
            .arg(&node)
            .args(["-e", SERVER])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut ask = |line: String| -> Value {
            writeln!(input, "{line}").unwrap();
            serde_json::from_str(&output.next().unwrap().unwrap()).unwrap()
        };
        let call = |tool: &str| {
            json!({"jsonrpc": "2.0", "id": tool, "method": "tools/call", "params": {"name": tool}})
                .to_string()
        };

        assert_eq!(ask(call("reader"))["result"]["called"], "reader");
        for off in ["__proto__", "constructor"] {
            assert_eq!(ask(call(off))["result"]["isError"], true, "{off}");
        }
        assert_eq!(
            ask(format!("[{}]", call("reader")))["error"]["code"],
            -32600
        );
        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let listed = ask(list.to_string());
        assert_eq!(listed["result"]["tools"][0]["name"], "reader");

        drop(input);
        child.wait().unwrap();
    }
}
