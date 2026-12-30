//! A proxy that reports `auth_required` and exits must end as the sign-in error, not a lost
//! integration, and the Session must stay in Error once its worker is settled.

use std::sync::Arc;
use std::time::Duration;

use agent_of_empires::acp::event_store::EventStore;
use agent_of_empires::acp::state::{AcpState, Event, StartupCause};
use agent_of_empires::acp::supervisor::{ChannelSink, Supervisor};
use agent_of_empires::server::test_support::RuntimeEnvGuard;
use agent_of_empires::session::Status;
use serial_test::serial;

use crate::common::{shim_node, shim_path, shim_ready, spawn_runner_with};

const PROXY_SPEC_JSON: &str = r#"{"plugin_id":"fake-proxy","command":"p","args":[],"failure_policy":"neutral_boot","display_name":"Fake","compat":{"agent_names":[],"min_version":null}}"#;

#[tokio::test]
#[serial]
async fn a_proxy_exit_after_a_reported_sign_in_ends_as_the_sign_in_error() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }
    let id = "proxy-sign-in";
    let mut env = RuntimeEnvGuard::read_lock();
    let node = shim_node().expect("shim prerequisite").to_str().unwrap();
    let proxy = shim_path().with_file_name("fake-proxy.mjs");
    let agent_argv = [node, proxy.to_str().unwrap(), "--", node]
        .into_iter()
        .chain([shim_path().to_str().unwrap()])
        .map(String::from)
        .collect::<Vec<_>>();
    let runner_args = [
        "--agent-key",
        "shim",
        "--generation",
        "1",
        "--proxy",
        PROXY_SPEC_JSON,
    ];
    let probe = tempfile::tempdir().unwrap();
    let emit = probe.path().join("emit");
    let vars = [
        ("FAKE_PROXY_HANDLES", "ephemeral,turn_error".to_string()),
        ("FAKE_PROXY_EMIT_FILE", emit.display().to_string()),
        ("FAKE_PROXY_EXIT_AFTER_EMIT", "1".to_string()),
    ];
    let (_socket, runner, native) = spawn_runner_with(id, &runner_args, &vars, &agent_argv).await;
    env.bind(&runner.home);

    let store = Arc::new(EventStore::open(&probe.path().join("events.db"), 1000).unwrap());
    let (tx, mut rx) = tokio::sync::broadcast::channel(64);
    let cache = Arc::new(agent_of_empires::acp::control_cache::ControlStateCache::new());
    let supervisor = Arc::new(Supervisor::new(Arc::new(ChannelSink::new(
        tx,
        store.clone(),
        cache,
    ))));
    supervisor
        .attach(id.into(), runner.home.clone(), vec![], false, None)
        .await
        .unwrap();

    let meta = serde_json::json!({"aoe": {"v": 4, "key": "k", "ephemeral": true, "turn_error": {"kind": "auth_required"}}});
    let update = serde_json::json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": ""}, "_meta": meta});
    let frame = serde_json::json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": native, "update": update}});
    let staged = emit.with_extension("staged");
    std::fs::write(&staged, format!("{frame}\n")).unwrap();
    std::fs::rename(&staged, &emit).unwrap();

    let stopped =
        |e: &Event| matches!(e, Event::Stopped { reason, .. } if reason == "user_stopped");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !store.replay_from(id, 0).iter().any(|(_, e)| stopped(e)) {
            assert!(
                !matches!(
                    rx.recv().await,
                    Err(tokio::sync::broadcast::error::RecvError::Closed)
                ),
                "event stream closed before the proxy exit settled the worker"
            );
        }
    })
    .await
    .expect("the proxy exit never settled the worker");
    let events = store.replay_from(id, 0);
    let mut state = AcpState::default();
    let mut signed_out = false;
    for (seq, event) in events.clone() {
        assert!(
            !matches!(event, Event::IntegrationLost { .. }),
            "{events:?}"
        );
        signed_out |= matches!(
            event,
            Event::AgentStartupError {
                cause: Some(StartupCause::AuthRequired),
                ..
            }
        );
        state.apply_event(seq, event).unwrap();
    }
    assert!(signed_out, "{events:?}");
    assert_eq!(state.sidebar_status(), Status::Error, "{events:?}");
    supervisor.detach_all().await;
}
