//! Spawns the in-tree `aoe-agent` adapter through `AcpClient` against a local
//! Anthropic-style SSE stub and checks one prompt streams back and stops.
//!
//! Skipped when Node cannot run the TypeScript sources or the adapter's
//! dependencies are not installed, unless `AOE_REQUIRE_AOE_AGENT_TESTS` is set.

use std::path::PathBuf;
use std::time::Duration;

use agent_of_empires::acp::acp_client::{AcpClient, SpawnConfig};
use agent_of_empires::acp::agent_registry::AgentSpec;
use agent_of_empires::acp::event_sender::SdkEvent;
use agent_of_empires::acp::state::{AcpSessionId, Event};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::common::shim_node;

const STUB_TEXT: &str = "stub-reply-7c1f";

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

async fn serve(mut stream: TcpStream) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let (header_end, content_length) = loop {
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return;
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
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = sse_body();
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[tokio::test]
#[serial_test::parallel]
async fn aoe_agent_streams_stub_reply_and_stops() {
    if let Err(reason) = ready() {
        assert!(
            std::env::var_os("AOE_REQUIRE_AOE_AGENT_TESTS").is_none(),
            "aoe-agent coverage required but unavailable: {reason}"
        );
        eprintln!("skipping: {reason}");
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
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    };

    let mut client = AcpClient::spawn(config, AcpSessionId("aoe-agent".into()))
        .await
        .expect("spawn aoe-agent");
    client.send_prompt("hello", &[]).await.expect("send_prompt");

    let mut events: Vec<Event> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), client.next_event()).await {
            Ok(Some(SdkEvent::Data(data))) => {
                let event = std::sync::Arc::unwrap_or_clone(data.event);
                let stopped = matches!(event, Event::Stopped { .. });
                events.push(event);
                if stopped {
                    break;
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {}
        }
    }

    let _ = client.shutdown().await;
    stub.abort();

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
