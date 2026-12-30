//! End-to-end smoke test: Rust ACP client spawns a Node ACP shim agent,
//! sends a prompt, and observes structured events come back.
//!
//! Validates the structured view's plumbing without any API keys: the shim agent
//! at `acp-worker/test-shim/shim.mjs` replays a scripted sequence of
//! `session/update` notifications.
//!
//! Skipped automatically if `node` is not on PATH (structured view feature
//! requires Node anyway, so on a real structured view-enabled build environment
//! this test runs).

use std::time::Duration;

use agent_of_empires::acp::acp_client::{AcpClient, SpawnConfig};
use agent_of_empires::acp::agent_registry::AgentSpec;
use agent_of_empires::acp::approvals::{ApprovalDecision, ApprovalOption};
use agent_of_empires::acp::state::{AcpSessionId, Event};

use crate::common::{shim_path, shim_ready};
/// Permission round-trip: shim asks for permission, structured view resolves
/// allow, agent observes the selected option_id and reports back.
#[tokio::test]
#[serial_test::parallel]
async fn shim_agent_round_trips_approval_allow() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }
    let shim = shim_path();

    let cwd = std::env::temp_dir();
    let config = SpawnConfig {
        launch_lease: None,
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        wrapper_substitution: None,
        agent_key: "claude".into(),
        tool: "claude".into(),
        spec: AgentSpec {
            command: crate::common::shim_node()
                .expect("shim prerequisite")
                .to_string_lossy()
                .into_owned(),
            args: vec![shim.to_string_lossy().to_string()],
            description: "test shim".into(),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
        },
        config_path: cwd.clone(),
        cwd,
        additional_dirs: vec![],
        provider_env: vec![],
        host_environment: vec![],
        default_effort: None,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        socket_path: None,
        stored_acp_session_id: None,
        fork_from: None,
        fork_origin: None,
        sandbox_store: None,
        fork_source_store: None,
        fork_staging: None,
        fork_child: None,
        store_agent: Default::default(),
        seed_history_replay: false,
        require_load: false,
        prior_conversation: false,
        logged_subagents: Default::default(),
        generation: 0,
        artifact_dir: None,
        proxy: None,
        command_override: None,
        degraded: None,
        execution: None,
        adapter_compat: None,
        admitted: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    };

    let mut client = AcpClient::spawn(config, AcpSessionId("approve".into()))
        .await
        .expect("spawn shim agent");

    client
        .send_prompt("REQUEST_PERMISSION please", &[])
        .await
        .expect("send_prompt");

    // Auto-resolve the approval as soon as we observe the
    // ApprovalRequested event. Drain until Stopped.
    let mut events: Vec<Event> = Vec::new();
    let drain_deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < drain_deadline {
        match tokio::time::timeout(Duration::from_millis(500), client.next_event()).await {
            Ok(Some(event)) => {
                if let Event::ApprovalRequested { approval } = &event {
                    let nonce = approval.nonce.clone();
                    let resolve_client = &client;
                    resolve_client
                        .resolve_permission(nonce, ApprovalDecision::Allow, None)
                        .await
                        .expect("resolve_permission");
                }
                let stopped = matches!(event, Event::Stopped { .. });
                events.push(event);
                if stopped {
                    break;
                }
            }
            Ok(None) | Err(_) => continue,
        }
    }

    let _ = client.shutdown().await;

    let saw_request = events
        .iter()
        .any(|e| matches!(e, Event::ApprovalRequested { .. }));
    let saw_resolved = events.iter().any(|e| {
        matches!(
            e,
            Event::ApprovalResolved {
                decision: ApprovalDecision::Allow,
                ..
            }
        )
    });
    let saw_yes_outcome = events.iter().any(|e| match e {
        Event::AgentMessageChunk { text, .. } => text.contains("permission_outcome=yes"),
        _ => false,
    });

    assert!(
        saw_request,
        "expected ApprovalRequested in events; got {events:?}"
    );
    assert!(
        saw_resolved,
        "expected ApprovalResolved Allow in events; got {events:?}"
    );
    assert!(
        saw_yes_outcome,
        "shim should have echoed permission_outcome=yes; got {events:?}"
    );
}

/// #3741: an agent can put a question in the option list (pi's
/// `ask_user_question` sends N `allow_once` options). The approval must
/// carry those labels, be flagged as a choice, and resolve with the
/// option the user actually picked instead of the first allow-once.
#[tokio::test]
#[serial_test::parallel]
async fn shim_agent_round_trips_a_question_option_list() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }
    let shim = shim_path();

    let config = SpawnConfig {
        launch_lease: None,
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        generation: 0,
        wrapper_substitution: None,
        agent_key: "claude".into(),
        tool: "claude".into(),
        spec: AgentSpec {
            command: crate::common::shim_node()
                .expect("shim prerequisite")
                .to_string_lossy()
                .into_owned(),
            args: vec![shim.to_string_lossy().to_string()],
            description: "test shim".into(),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
        },
        cwd: std::env::temp_dir(),
        config_path: std::env::temp_dir(),
        additional_dirs: vec![],
        provider_env: vec![],
        host_environment: vec![],
        default_effort: None,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        socket_path: None,
        stored_acp_session_id: None,
        fork_from: None,
        fork_origin: None,
        sandbox_store: None,
        fork_source_store: None,
        fork_staging: None,
        fork_child: None,
        store_agent: Default::default(),
        seed_history_replay: false,
        require_load: false,
        prior_conversation: false,
        logged_subagents: Default::default(),
        artifact_dir: None,
        proxy: None,
        command_override: None,
        degraded: None,
        execution: None,
        adapter_compat: None,
        admitted: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    };

    let mut client = AcpClient::spawn(config, AcpSessionId("choice".into()))
        .await
        .expect("spawn shim agent");

    client
        .send_prompt("REQUEST_CHOICE please", &[])
        .await
        .expect("send_prompt");

    let mut events: Vec<Event> = Vec::new();
    let mut offered: Vec<ApprovalOption> = Vec::new();
    let mut was_choice = false;
    let drain_deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < drain_deadline {
        match tokio::time::timeout(Duration::from_millis(500), client.next_event()).await {
            Ok(Some(event)) => {
                if let Event::ApprovalRequested { approval } = &event {
                    offered = approval.options.clone();
                    was_choice = approval.choice;
                    client
                        .resolve_permission(
                            approval.nonce.clone(),
                            ApprovalDecision::Allow,
                            Some("choice-2".into()),
                        )
                        .await
                        .expect("resolve_permission");
                }
                let stopped = matches!(event, Event::Stopped { .. });
                events.push(event);
                if stopped {
                    break;
                }
            }
            Ok(None) | Err(_) => continue,
        }
    }

    let _ = client.shutdown().await;

    assert!(was_choice, "option list should classify as a question");
    assert_eq!(
        offered
            .iter()
            .map(|o| (o.option_id.as_str(), o.name.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("choice-0", "Option Alpha"),
            ("choice-1", "Option Bravo"),
            ("choice-2", "Option Charlie"),
            ("choice-3", "Option Delta"),
        ],
        "the agent's own labels must reach the approval card"
    );
    assert!(
        events.iter().any(|e| match e {
            Event::AgentMessageChunk { text, .. } => text.contains("choice_outcome=choice-2"),
            _ => false,
        }),
        "agent should have received the picked option, not the first; got {events:?}"
    );
}

/// #3741: dismissing an answer list must reach the agent as a
/// cancellation. Resolving it as a deny would be mapped back onto an
/// option by kind, so a list whose answers are all reject-kind would
/// send the first one as the user's answer.
#[tokio::test]
#[serial_test::parallel]
async fn shim_agent_sees_a_dismissed_question_as_cancelled() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }
    let shim = shim_path();

    let config = SpawnConfig {
        launch_lease: None,
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        generation: 0,
        wrapper_substitution: None,
        agent_key: "claude".into(),
        tool: "claude".into(),
        spec: AgentSpec {
            command: crate::common::shim_node()
                .expect("shim prerequisite")
                .to_string_lossy()
                .into_owned(),
            args: vec![shim.to_string_lossy().to_string()],
            description: "test shim".into(),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
        },
        cwd: std::env::temp_dir(),
        config_path: std::env::temp_dir(),
        additional_dirs: vec![],
        provider_env: vec![],
        host_environment: vec![],
        default_effort: None,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        socket_path: None,
        stored_acp_session_id: None,
        fork_from: None,
        fork_origin: None,
        sandbox_store: None,
        fork_source_store: None,
        fork_staging: None,
        fork_child: None,
        store_agent: Default::default(),
        seed_history_replay: false,
        require_load: false,
        prior_conversation: false,
        logged_subagents: Default::default(),
        artifact_dir: None,
        proxy: None,
        command_override: None,
        degraded: None,
        execution: None,
        adapter_compat: None,
        admitted: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    };

    let mut client = AcpClient::spawn(config, AcpSessionId("dismiss".into()))
        .await
        .expect("spawn shim agent");

    client
        .send_prompt("REQUEST_CHOICE please", &[])
        .await
        .expect("send_prompt");

    let mut events: Vec<Event> = Vec::new();
    let drain_deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < drain_deadline {
        match tokio::time::timeout(Duration::from_millis(500), client.next_event()).await {
            Ok(Some(event)) => {
                if let Event::ApprovalRequested { approval } = &event {
                    client
                        .cancel_permission(approval.nonce.clone())
                        .await
                        .expect("cancel_permission");
                }
                let stopped = matches!(event, Event::Stopped { .. });
                events.push(event);
                if stopped {
                    break;
                }
            }
            Ok(None) | Err(_) => continue,
        }
    }

    let _ = client.shutdown().await;

    assert!(
        events.iter().any(|e| match e {
            Event::AgentMessageChunk { text, .. } => text.contains("choice_outcome=cancelled"),
            _ => false,
        }),
        "a dismissal must not answer with an option; got {events:?}"
    );
}

/// fs round-trip: shim issues writeTextFile + readTextFile against a
/// temp dir; aoe handles them via fs_handler with sandbox enforcement;
/// shim echoes the read content back so we can assert the wire works.
#[tokio::test]
#[serial_test::parallel]
async fn shim_agent_round_trips_fs() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }
    let shim = shim_path();
    let temp = tempfile::tempdir().expect("tempdir");
    let cwd = temp.path().to_path_buf();
    let config = SpawnConfig {
        launch_lease: None,
        provider_routing: Vec::new(),
        mcp_credentials: Default::default(),
        wrapper_substitution: None,
        agent_key: "claude".into(),
        tool: "claude".into(),
        spec: AgentSpec {
            command: crate::common::shim_node()
                .expect("shim prerequisite")
                .to_string_lossy()
                .into_owned(),
            args: vec![shim.to_string_lossy().to_string()],
            description: "test shim".into(),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
        },
        cwd: cwd.clone(),
        config_path: cwd.clone(),
        additional_dirs: vec![],
        provider_env: vec![],
        host_environment: vec![],
        default_effort: None,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_mode: None,
        default_model: None,
        socket_path: None,
        stored_acp_session_id: None,
        fork_from: None,
        fork_origin: None,
        sandbox_store: None,
        fork_source_store: None,
        fork_staging: None,
        fork_child: None,
        store_agent: Default::default(),
        seed_history_replay: false,
        require_load: false,
        prior_conversation: false,
        logged_subagents: Default::default(),
        generation: 0,
        artifact_dir: None,
        proxy: None,
        command_override: None,
        degraded: None,
        execution: None,
        adapter_compat: None,
        admitted: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
    };

    let mut client = AcpClient::spawn(config, AcpSessionId("fs".into()))
        .await
        .expect("spawn shim");

    client
        .send_prompt("FS_READ_WRITE please", &[])
        .await
        .expect("send_prompt");

    let mut events: Vec<Event> = Vec::new();
    let drain_deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < drain_deadline {
        match tokio::time::timeout(Duration::from_millis(500), client.next_event()).await {
            Ok(Some(event)) => {
                let stopped = matches!(event, Event::Stopped { .. });
                events.push(event);
                if stopped {
                    break;
                }
            }
            Ok(None) | Err(_) => continue,
        }
    }

    let _ = client.shutdown().await;

    let saw_read = events.iter().any(|e| match e {
        Event::AgentMessageChunk { text, .. } => text.starts_with("fs_read=hello from shim"),
        _ => false,
    });
    assert!(
        saw_read,
        "shim should echo fs_read=hello from shim; got {events:?}"
    );
    // And the file should actually exist on disk.
    assert!(
        cwd.join("shim-roundtrip.txt").exists(),
        "shim-roundtrip.txt should exist in session cwd"
    );
}

// NOTE: the previous "aoe-binds, agent-connects" socket-transport test
// has been removed. In the worker-persistence redesign (issue #1037),
// the runner now binds the socket and the daemon connects, which the
// test cannot exercise without a real `aoe __acp-runner` binary on
// PATH (the test process's `current_exe()` is the test runner, not
// `aoe`). The downstream socket transport (ACP handshake, prompt
// round-trip, event mapping after the runner has bound the socket)
// is covered in `tests/acp_midturn_resume.rs` via a byte-proxy
// bridge that mimics what `__acp-runner` does in production.
// End-to-end coverage of the spawn path itself still wants a real
// `aoe` binary; that test belongs in `tests/e2e/` and is tracked as
// follow-up work.
