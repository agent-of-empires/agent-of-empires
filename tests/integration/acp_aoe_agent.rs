//! Spawns the in-tree `aoe-agent` adapter through `AcpClient` against a local
//! Anthropic-style SSE stub and checks one prompt streams back and stops, and
//! that a refused tool call reaches the model with its reason.
//!
//! Skipped when Node cannot run the TypeScript sources or the adapter's
//! dependencies are not installed; `AOE_REQUIRE_TOOLS=1` fails instead, and the
//! core-rest CI leg installs the deps so the skip cannot hide a regression.

use std::path::PathBuf;
use std::time::Duration;

use agent_of_empires::acp::acp_client::{AcpClient, SpawnConfig};
use agent_of_empires::acp::agent_registry::AgentSpec;
use agent_of_empires::acp::state::{AcpSessionId, Event};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::common::shim_node;

const STUB_TEXT: &str = "stub-reply-7c1f";
/// Outside the spawned session's `cwd`, so the daemon refuses the `Read`
/// and the `Write`.
const OUTSIDE_PATH: &str = "/etc/hosts";
/// `FsError::OutsideRoots` text, which the adapter used to drop.
const OUTSIDE_REASON: &str = "path is outside session roots";
/// Not on the PATH, so `terminal/create` fails to spawn it.
const MISSING_PROGRAM: &str = "aoe-no-such-program-7c1f";
/// `TerminalError::Io` text, which the adapter used to drop.
const MISSING_PROGRAM_REASON: &str = "io error: No such file or directory";

fn agent_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("acp-worker/aoe-agent")
}

fn ready() -> Result<(), String> {
    let node = shim_node()?;
    let output = std::process::Command::new(node)
        .arg("--version")
        .output()
        .map_err(|error| format!("cannot run node: {error}"))?;
    let version = String::from_utf8_lossy(&output.stdout);
    if !agent_of_empires::acp::node::supports_strip_types(version.trim()) {
        return Err(format!("node {} cannot strip types", version.trim()));
    }
    if !agent_dir().join("node_modules").exists() {
        return Err("aoe-agent deps missing; run `cd acp-worker/aoe-agent && npm ci`".into());
    }
    Ok(())
}

fn sse_events(events: &[serde_json::Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn sse_body() -> String {
    let events = [
        serde_json::json!({
            "type": "message_start",
            "message": {
                "id": "msg_test", "type": "message", "role": "assistant",
                "model": "claude-test", "content": [],
                "stop_reason": null, "stop_sequence": null,
                "usage": { "input_tokens": 1, "output_tokens": 0 },
            },
        }),
        serde_json::json!({
            "type": "content_block_start", "index": 0,
            "content_block": { "type": "text", "text": "" },
        }),
        serde_json::json!({
            "type": "content_block_delta", "index": 0,
            "delta": { "type": "text_delta", "text": STUB_TEXT },
        }),
        serde_json::json!({ "type": "content_block_stop", "index": 0 }),
        serde_json::json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn", "stop_sequence": null },
            "usage": { "output_tokens": 1 },
        }),
        serde_json::json!({ "type": "message_stop" }),
    ];
    sse_events(&events)
}

/// The three SSE events that start a `tool_use` block and send its input.
fn tool_use_block(
    index: usize,
    id: &str,
    name: &str,
    input: serde_json::Value,
) -> [serde_json::Value; 3] {
    [
        serde_json::json!({
            "type": "content_block_start", "index": index,
            "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} },
        }),
        serde_json::json!({
            "type": "content_block_delta", "index": index,
            "delta": { "type": "input_json_delta", "partial_json": input.to_string() },
        }),
        serde_json::json!({ "type": "content_block_stop", "index": index }),
    ]
}

/// First turn: the model asks for one of each tool, and the daemon refuses
/// all three. Each tool's `execute()` issues its own ACP method, so one
/// refused call per method proves every call site reports its reason.
fn sse_tool_use_body() -> String {
    let start = serde_json::json!({
        "type": "message_start",
        "message": {
            "id": "msg_tool", "type": "message", "role": "assistant",
            "model": "claude-test", "content": [],
            "stop_reason": null, "stop_sequence": null,
            "usage": { "input_tokens": 1, "output_tokens": 0 },
        },
    });
    let read = tool_use_block(
        0,
        "toolu_read",
        "Read",
        serde_json::json!({ "path": OUTSIDE_PATH }),
    );
    let write = tool_use_block(
        1,
        "toolu_write",
        "Write",
        serde_json::json!({ "path": OUTSIDE_PATH, "content": "clobbered" }),
    );
    // `args` makes `command` the program rather than a shell line, so
    // `terminal/create` itself fails to spawn it.
    let bash = tool_use_block(
        2,
        "toolu_bash",
        "Bash",
        serde_json::json!({ "command": MISSING_PROGRAM, "args": [] }),
    );
    let events = [
        start,
        read[0].clone(),
        read[1].clone(),
        read[2].clone(),
        write[0].clone(),
        write[1].clone(),
        write[2].clone(),
        bash[0].clone(),
        bash[1].clone(),
        bash[2].clone(),
        serde_json::json!({
            "type": "message_delta",
            "delta": { "stop_reason": "tool_use", "stop_sequence": null },
            "usage": { "output_tokens": 1 },
        }),
        serde_json::json!({ "type": "message_stop" }),
    ];
    sse_events(&events)
}

/// Read one HTTP request and return its body.
async fn read_request(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let (header_end, content_length) = loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (pos + 4, length);
        }
    };
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some(buf[header_end..header_end + content_length].to_vec())
}

async fn write_sse(stream: &mut TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn serve(mut stream: TcpStream) {
    if read_request(&mut stream).await.is_none() {
        return;
    }
    write_sse(&mut stream, &sse_body()).await;
}

/// Serves the tool-use turn first, then plain text, recording each request.
async fn serve_scripted(
    mut stream: TcpStream,
    turn: usize,
    bodies: tokio::sync::mpsc::UnboundedSender<String>,
) {
    let Some(body) = read_request(&mut stream).await else {
        return;
    };
    bodies
        .send(String::from_utf8_lossy(&body).into_owned())
        .ok();
    let reply = if turn == 0 {
        sse_tool_use_body()
    } else {
        sse_body()
    };
    write_sse(&mut stream, &reply).await;
}

async fn spawn_agent(port: u16) -> AcpClient {
    let entry = agent_dir().join("src/index.ts");
    let cwd = std::env::temp_dir();
    let config = SpawnConfig {
        launch_lease: None,
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        wrapper_substitution: None,
        agent_key: "aoe-agent".into(),
        tool: "aoe-agent".into(),
        spec: AgentSpec {
            command: shim_node()
                .expect("node prerequisite")
                .to_string_lossy()
                .into_owned(),
            args: vec![
                "--experimental-strip-types".into(),
                entry.to_string_lossy().into_owned(),
            ],
            description: "aoe-agent".into(),
            env_allowlist: None,
            plugin_env: None,
        },
        config_path: cwd.clone(),
        cwd,
        additional_dirs: vec![],
        provider_env: vec![
            ("AOE_AGENT_MODEL".into(), "claude-test".into()),
            ("ANTHROPIC_API_KEY".into(), "x".into()),
            (
                "ANTHROPIC_BASE_URL".into(),
                format!("http://127.0.0.1:{port}/v1"),
            ),
        ],
        host_environment: vec![],
        default_effort: None,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        socket_path: None,
        stored_acp_session_id: None,
        fork_from: None,
        seed_history_replay: false,
        prior_conversation: false,
        generation: 0,
        artifact_dir: None,
        proxy: None,
        degraded: None,
        adapter_compat: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    };

    AcpClient::spawn(config, AcpSessionId("aoe-agent".into()))
        .await
        .expect("spawn aoe-agent")
}

async fn collect_until_stopped(client: &mut AcpClient) -> Vec<Event> {
    let mut events: Vec<Event> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), client.next_event()).await {
            Ok(Some(event)) => {
                let stopped = matches!(event, Event::Stopped { .. });
                events.push(event);
                if stopped {
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => {}
        }
    }
    events
}

fn assert_stopped_with_reply(events: &[Event]) {
    assert!(
        events.iter().any(
            |e| matches!(e, Event::AgentMessageChunk { text, .. } if text.contains(STUB_TEXT))
        ),
        "expected a chunk containing {STUB_TEXT}; got {events:?}"
    );
    assert!(
        matches!(events.last(), Some(Event::Stopped { reason, .. }) if reason == "prompt_complete"),
        "expected Stopped(prompt_complete) last; got {events:?}"
    );
}

#[tokio::test]
#[serial_test::parallel]
async fn aoe_agent_streams_stub_reply_and_stops() {
    if let Err(reason) = ready() {
        agent_of_empires::test_require::skip_or_fail(&reason);
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stub");
    let port = listener.local_addr().unwrap().port();
    let stub = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(serve(stream));
        }
    });

    let mut client = spawn_agent(port).await;
    client.send_prompt("hello", &[]).await.expect("send_prompt");
    let events = collect_until_stopped(&mut client).await;

    let _ = client.shutdown().await;
    stub.abort();

    assert_stopped_with_reply(&events);
}

/// A refused tool call must reach the model with the daemon's reason rather
/// than the JSON-RPC message alone (#6633).
#[tokio::test]
#[serial_test::parallel]
async fn aoe_agent_tells_the_model_why_a_tool_call_failed() {
    if let Err(reason) = ready() {
        agent_of_empires::test_require::skip_or_fail(&reason);
        return;
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stub");
    let port = listener.local_addr().unwrap().port();
    let (body_tx, mut body_rx) = tokio::sync::mpsc::unbounded_channel();
    let stub = tokio::spawn(async move {
        let mut turn = 0usize;
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(serve_scripted(stream, turn, body_tx.clone()));
            turn += 1;
        }
    });

    let mut client = spawn_agent(port).await;
    client
        .send_prompt("use all three tools", &[])
        .await
        .expect("send_prompt");
    let events = collect_until_stopped(&mut client).await;

    let _ = client.shutdown().await;
    stub.abort();

    let mut bodies = Vec::new();
    while let Ok(body) = body_rx.try_recv() {
        bodies.push(body);
    }

    assert_stopped_with_reply(&events);
    assert!(
        bodies.len() >= 2,
        "expected a follow-up request after the tool result; got {bodies:?}"
    );
    let follow_up = &bodies[1];
    for reason in [OUTSIDE_REASON, MISSING_PROGRAM_REASON] {
        assert!(
            follow_up.contains(reason),
            "expected a tool result to carry \"{reason}\"; got {follow_up}"
        );
    }
    assert!(
        !follow_up.contains("Internal error"),
        "the model should not see the bare JSON-RPC message; got {follow_up}"
    );
}
