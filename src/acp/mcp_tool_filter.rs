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
const DIRECT_NAME_ENV: &str = "AOE_MCP_DIRECT_NAME_";
const DIRECT_VALUE_ENV: &str = "AOE_MCP_DIRECT_VALUE_";

/// What the forwarder's direct mode reads. The environment, not the command line, since a url
/// or header may hold a secret. A header value gets a variable to itself: some agents expand a
/// reference only as a whole value, and no encoding around it can break. The colon keeps a name
/// from being a variable name, which such an agent would replace too.
pub fn direct_env(url: String, headers: Vec<(String, String)>) -> Vec<(String, String)> {
    let headers = headers
        .into_iter()
        .enumerate()
        .flat_map(|(index, (name, value))| {
            [
                (format!("{DIRECT_NAME_ENV}{index}"), format!("{name}:")),
                (format!("{DIRECT_VALUE_ENV}{index}"), value),
            ]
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

/// Writes the scripts into the app directory. `None` without a `node` to run them. Runs
/// `node --version`, so call it off the async threads.
pub fn host_scripts() -> Option<Scripts> {
    let app_dir = crate::session::get_app_dir().ok()?;
    // The one AoE runs plugins with, else an older one, which can still run the filter.
    let node = crate::plugin::resolve_node()
        .map(|node| node.path)
        .ok()
        .or_else(|| which::which("node").ok())?
        .to_str()?
        .to_string();
    let dir = app_dir.join(HOST_DIR);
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
            unreadable: false,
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

        // omp expands a credential reference only as a whole value.
        let header = agent_client_protocol::v1::schema::HttpHeader::new("Authorization", "CRED");
        let logged_in = McpServerHttp::new("remote", "https://r").headers(vec![header]);
        let (kept, _) = filter_entries(vec![McpServer::Http(logged_in)], policy, Some(&scripts));
        let refs = crate::acp::mcp_rewrite::McpEnvRefs::WholeValue;
        assert!(crate::acp::mcp_config::references(&kept[0], refs, "CRED"));

        let (kept, dropped) = filter_entries(servers, policy, None);
        assert_eq!((kept.len(), dropped.len()), (1, 3));
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn the_scripts_run_with_the_configured_node() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = crate::session::test_support::isolate_app_dir();
        let _env = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_NODE"]);
        let dir = crate::session::get_app_dir().unwrap();
        let node = dir.join("own-node");
        std::fs::write(&node, "#!/bin/sh\necho v24.0.0\n").unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = format!("[acp]\nnode_path = {node:?}\n");
        std::fs::write(dir.join("config.toml"), config).unwrap();

        assert_eq!(host_scripts().unwrap().node, node.to_str().unwrap());
    }

    /// A server that lists `reader` on page one and `__proto__`, a writer, on page two, and
    /// echoes every call it receives.
    const SERVER: &str = r#"
require("readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  const page = params?.cursor
    ? { tools: [{ name: "__proto__" }] }
    : { tools: [{ name: "reader", annotations: { readOnlyHint: true }, max: "BIG" }], nextCursor: "2" };
  const result = method === "tools/list" ? page : { content: [{ type: "text", text: "a\u2028b" }], called: params.name, raw: line };
  const reply = JSON.stringify({ jsonrpc: "2.0", id, result });
  console.log(reply.replace('"BIG"', "12345678901234567891"));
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
        // Cancelled while still being classified: it must never reach the server.
        let held = r#"{"jsonrpc":"2.0","id":7.0,"method":"tools/call","params":{"name":"reader"}}"#;
        let cancel = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 7}});
        writeln!(input, "{held}\n{cancel}").unwrap();
        let mut ask = |line: String| -> Value {
            writeln!(input, "{line}").unwrap();
            serde_json::from_str(&output.next().unwrap().unwrap()).unwrap()
        };
        let call = |tool: &str| {
            json!({"jsonrpc": "2.0", "id": tool, "method": "tools/call", "params": {"name": tool}})
                .to_string()
        };

        assert_eq!(ask(call("reader"))["result"]["called"], "reader");
        let big = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"reader","arguments":{"n":12345678901234567891,"e":9007199254740993e0}}}"#;
        let raw = ask(big.into())["result"]["raw"].to_string();
        assert!(raw.contains("12345678901234567891"), "{raw}");
        assert!(raw.contains("9007199254740993e0"), "{raw}");
        for off in ["__proto__", "constructor"] {
            assert_eq!(ask(call(off))["result"]["isError"], true, "{off}");
        }
        assert_eq!(
            ask(format!("[{}]", call("reader")))["error"]["code"],
            -32600
        );
        let renamed = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"reader","Name":"__proto__"}}"#;
        assert_eq!(ask(renamed.into())["error"]["code"], -32600);
        let list = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let listed = ask(list.to_string());
        assert_eq!(listed["result"]["tools"][0]["name"], "reader");
        // Too large for JavaScript to hold, so the filter must not have rewritten it.
        assert_eq!(listed["result"]["tools"][0]["max"], 12345678901234567891u64);

        drop(input);
        child.wait().unwrap();
    }

    #[test]
    fn the_filter_ignores_a_list_asked_for_before_the_tools_changed() {
        let Ok(node) = which::which("node") else {
            eprintln!("skipping: no node");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let filter = dir.path().join(FILTER_FILE);
        std::fs::write(&filter, FILTER).unwrap();
        // The first list is overtaken by a change, and its cursor pages through the old tools,
        // where `t` was read-only. It now writes.
        let server = r#"
let changed = false;
require("readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const { id, method, params } = JSON.parse(line);
  const t = (readOnlyHint) => ({ tools: [{ name: "t", annotations: { readOnlyHint } }] });
  let result = { called: true };
  if (method === "tools/list") {
    result = t(Boolean(params?.cursor));
    if (!changed) {
      changed = true;
      console.log(JSON.stringify({ jsonrpc: "2.0", method: "notifications/tools/list_changed" }));
      result = { ...t(true), nextCursor: "old" };
    }
  }
  console.log(JSON.stringify({ jsonrpc: "2.0", id, result }));
});
"#;
        let list = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let next = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"cursor":"old"}}"#;
        // The filter lists for the call itself, or the agent pages on with the old cursor.
        for (lists, replies) in [(vec![], 0), (vec![list, next], 3)] {
            let mut child = Command::new(&node)
                .arg(&filter)
                .arg(serde_json::to_string(&read_only()).unwrap())
                .arg(&node)
                .args(["-e", server])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
            for line in lists {
                writeln!(input, "{line}").unwrap();
            }
            for _ in 0..replies {
                output.next().unwrap().unwrap();
            }
            let call = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"t"}}"#;
            writeln!(input, "{call}").unwrap();
            let reply = loop {
                let line = output.next().unwrap().unwrap();
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == 3 {
                    break message;
                }
            };
            assert_eq!(reply["result"]["isError"], true, "{replies}: {reply}");
            drop(input);
            child.wait().unwrap();
        }
    }

    #[test]
    fn the_filter_delivers_a_final_reply_to_an_agent_slow_to_read() {
        let Ok(node) = which::which("node") else {
            eprintln!("skipping: no node");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let filter = dir.path().join(FILTER_FILE);
        std::fs::write(&filter, FILTER).unwrap();
        // More than a pipe holds, two more replies, then gone.
        let server = r#"
const reply = (id, size) => JSON.stringify({ jsonrpc: "2.0", id, result: "x".repeat(size) }) + "\n";
console.error(process.pid);
process.stdout.write(reply(1, 300000) + reply(2, 70000) + reply(3, 40000), () => process.exit(0));
"#;
        let mut child = Command::new(&node)
            .arg(&filter)
            .arg(serde_json::to_string(&read_only()).unwrap())
            .arg(&node)
            .args(["-e", server])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pid = String::new();
        let mut errors = BufReader::new(child.stderr.take().unwrap());
        errors.read_line(&mut pid).unwrap();
        let pid = nix::unistd::Pid::from_raw(pid.trim().parse().unwrap());
        // Unread until the filter has reaped the server. Where the pipe cannot hold the rest,
        // the server only exits once read, and the wait just ends.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while nix::sys::signal::kill(pid, None).is_ok() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        let replies = BufReader::new(child.stdout.take().unwrap()).lines();
        let sizes: Vec<usize> = replies.map(|line| line.unwrap().len()).collect();
        assert!(sizes.len() == 3 && sizes[2] > 40000, "{sizes:?}");
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn the_direct_forwarder_keeps_a_temporary_redirect_to_its_own_request() {
        let Ok(node) = which::which("node") else {
            eprintln!("skipping: no node");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let forwarder = dir.path().join("forward.mjs");
        let script = include_str!("../../assets/plugin-mcp/forward.mjs");
        std::fs::write(&forwarder, script).unwrap();
        for (status, later) in [(307, "/mcp"), (308, "/moved")] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/mcp", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let mut paths = Vec::new();
                for id in [None, Some(1), Some(2)] {
                    let mut socket = BufReader::new(listener.accept().unwrap().0);
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        assert!(socket.read_line(&mut head).unwrap() > 0, "{head}");
                    }
                    paths.push(head.split(' ').nth(1).unwrap().to_string());
                    let head = head.to_lowercase();
                    let length = head.split("content-length: ").nth(1).unwrap();
                    let length = length.split("\r\n").next().unwrap().parse().unwrap();
                    std::io::Read::read_exact(&mut socket, &mut vec![0; length]).unwrap();
                    let (line, body) = match id {
                        None => (format!("{status} Moved\r\nlocation: /moved"), String::new()),
                        Some(id) => (
                            "200 OK\r\ncontent-type: application/json".to_string(),
                            format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#),
                        ),
                    };
                    let length = body.len();
                    write!(
                        socket.get_mut(),
                        "HTTP/1.1 {line}\r\nconnection: close\r\ncontent-length: {length}\r\n\r\n{body}"
                    )
                    .unwrap();
                }
                paths
            });
            let mut child = Command::new(&node)
                .arg(&forwarder)
                .arg("--direct")
                .envs(direct_env(url, Vec::new()))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
            for id in [1, 2] {
                writeln!(input, r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#).unwrap();
                let line = output.next().unwrap().unwrap();
                assert!(line.contains(r#""result""#), "{status}: {line}");
            }
            assert_eq!(
                server.join().unwrap(),
                ["/mcp", "/moved", later],
                "{status}"
            );
            drop(input);
            child.wait().unwrap();
        }
    }

    #[test]
    fn the_direct_forwarder_relays_the_server_stream_and_ends_its_session() {
        let Ok(node) = which::which("node") else {
            eprintln!("skipping: no node");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let forwarder = dir.path().join("forward.mjs");
        let script = include_str!("../../assets/plugin-mcp/forward.mjs");
        std::fs::write(&forwarder, script).unwrap();
        for streams in [true, false] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/mcp", listener.local_addr().unwrap());
            let (ended, deleted) = std::sync::mpsc::channel();
            let opened = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            std::thread::spawn(move || {
                for socket in listener.incoming() {
                    let ended = ended.clone();
                    let opened = opened.clone();
                    std::thread::spawn(move || {
                        let mut socket = BufReader::new(socket.unwrap());
                        let mut head = String::new();
                        while !head.ends_with("\r\n\r\n") {
                            assert!(socket.read_line(&mut head).unwrap() > 0, "{head}");
                        }
                        let head = head.to_lowercase();
                        let length = head.split("content-length: ").nth(1);
                        let length = length.map_or(0, |rest| {
                            rest.split("\r\n").next().unwrap().parse().unwrap()
                        });
                        let mut body = vec![0; length];
                        std::io::Read::read_exact(&mut socket, &mut body).unwrap();
                        let body: Value = serde_json::from_slice(&body).unwrap_or_default();
                        let mut reply = |status: &str, headers: &str, body: &str| {
                            write!(
                                socket.get_mut(),
                                "HTTP/1.1 {status}\r\nconnection: close\r\n{headers}\r\n{body}"
                            )
                            .unwrap();
                        };
                        let sse = "content-type: text/event-stream\r\n";
                        // With a stream, every method is also redirected, for that request only.
                        if streams && head.split(' ').nth(1) == Some("/mcp") {
                            let moved = "location: /mcp/\r\ncontent-length: 0\r\n";
                            reply("307 Temporary Redirect", moved, "");
                        } else if head.starts_with("get ") && streams {
                            let changed =
                                r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
                            let event = format!("data: {changed}\n\n");
                            // It ends; reconnects hang, drop and are refused, then it is back.
                            match opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                                0 => reply("200 OK", sse, &event),
                                1 => drop(std::io::Read::read(&mut socket, &mut [0; 1])),
                                2 => {}
                                3 => reply("503 Unavailable", "content-length: 0\r\n", ""),
                                _ => {
                                    reply("200 OK", sse, &format!("data: {changed}\r\r"));
                                    drop(std::io::Read::read(&mut socket, &mut [0; 1]));
                                }
                            }
                        } else if head.starts_with("get ") {
                            reply("405 Method Not Allowed", "content-length: 0\r\n", "");
                        } else if head.starts_with("delete ") {
                            reply("200 OK", "content-length: 0\r\n", "");
                            ended.send(head).unwrap();
                        } else if body["id"].is_null() {
                            reply("202 Accepted", "content-length: 0\r\n", "");
                        } else if body["method"] == "ping" {
                            let answer = json!({"jsonrpc": "2.0", "id": body["id"], "result": {}});
                            reply("200 OK", sse, &format!("data: {answer}\r\r"));
                            drop(std::io::Read::read(&mut socket, &mut [0; 1]));
                        } else {
                            let answer = json!({"jsonrpc": "2.0", "id": body["id"], "result": {}});
                            let answer = answer.to_string();
                            let headers = format!(
                                "content-type: application/json\r\ncontent-length: {}\r\nmcp-session-id: s1\r\n",
                                answer.len()
                            );
                            reply("200 OK", &headers, &answer);
                        }
                    });
                }
            });
            let mut child = Command::new(&node)
                .arg(&forwarder)
                .arg("--direct")
                .envs(direct_env(url, Vec::new()))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            let (printed, lines) = std::sync::mpsc::channel();
            let output = BufReader::new(child.stdout.take().unwrap());
            std::thread::spawn(move || {
                for line in output.lines() {
                    drop(printed.send(line.unwrap()));
                }
            });
            let patience = std::time::Duration::from_secs(40);
            let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
            writeln!(input, "{initialize}").unwrap();
            lines.recv_timeout(patience).unwrap();
            let ready = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
            writeln!(input, "{ready}").unwrap();
            for _ in 0..if streams { 2 } else { 0 } {
                let line = lines.recv_timeout(patience).unwrap();
                assert!(line.contains("list_changed"), "{line}");
            }
            writeln!(input, r#"{{"jsonrpc":"2.0","id":2,"method":"ping"}}"#).unwrap();
            let line = lines.recv_timeout(patience).unwrap();
            assert!(line.contains(r#""id":2"#), "{streams}: {line}");
            drop(input);
            let delete = deleted.recv_timeout(patience).unwrap();
            assert!(delete.contains("mcp-session-id: s1"), "{delete}");
            assert!(child.wait().unwrap().success());
        }
    }

    #[test]
    fn the_direct_forwarder_keeps_integers_javascript_cannot_hold() {
        let Ok(node) = which::which("node") else {
            eprintln!("skipping: no node");
            return;
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let patience = Some(std::time::Duration::from_secs(10));
            socket.set_read_timeout(patience).unwrap();
            let mut request = [0; 4096];
            let read = std::io::Read::read(&mut socket, &mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..read]).to_lowercase();
            assert!(request.contains("x-key: value\r\n"), "{request}");
            assert!(request.contains("12345678901234567892"), "{request}");
            let body = r#"{"jsonrpc":"2.0","id":9007199254740993.0,"result":{"max":12345678901234567891,"min":9007199254740993.0}}"#;
            // The stream stays open after the answer, until the forwarder drops it.
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream";
            write!(socket, "{head}\r\n\r\ndata: {body}\n\n").unwrap();
            drop(std::io::Read::read(&mut socket, &mut [0; 1]));
        });
        let dir = tempfile::tempdir().unwrap();
        let forwarder = dir.path().join("forward.mjs");
        let script = include_str!("../../assets/plugin-mcp/forward.mjs");
        std::fs::write(&forwarder, script).unwrap();
        let mut child = Command::new(node)
            .arg(&forwarder)
            .arg("--direct")
            .envs(direct_env(url, vec![("X-Key".into(), "value".into())]))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let ping = r#"{"jsonrpc":"2.0","id":9007199254740993,"method":"ping","params":{"n":12345678901234567892,"d":9007199254740993.0}}"#;
        writeln!(input, "{ping}").unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let line = output.next().unwrap().unwrap();
        assert!(line.contains("9007199254740993.0"), "{line}");
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["result"]["max"], 12345678901234567891u64);
        server.join().unwrap();
        drop(input);
        // The answer was matched to its request, so no error follows it.
        assert!(output.next().is_none());
        child.wait().unwrap();
    }
}
