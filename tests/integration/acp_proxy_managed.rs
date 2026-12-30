//! Real proxy handshakes, adapter-frame ordering across retained attachment,
//! and loss of a proxy after its Native prompt was written.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::acp::acp_client::{ProxyFailurePolicy, ProxySpec, SpawnConfig};
use crate::acp::agent_compat::ProxyCompat;
use crate::acp::event_sender::EventScope;
use crate::acp::state::{
    AcpConnectionCause, AcpConnectionPhase, AcpConnectionSource, AcpConnectionUnavailability,
    Event, NativeEventOrigin, NativeEventSubject, NativeSubjectEvent, StartupCause,
    StartupErrorDetail,
};
use crate::acp::supervisor::test_support::runner_config;
use crate::process::runner::test_support::managed_runner::RunnerInspection;
use crate::server::acp_events::acp_event_listener;
use crate::server::managed::{shim_node, shim_path, shim_ready, with_managed, ManagedClient};
use crate::session::Status;

async fn proxy_config(cwd: &Path) -> SpawnConfig {
    use crate::session::environment::shell_escape_script_word;
    use std::{fs, os::unix::fs::PermissionsExt};
    let node = shim_node()
        .expect("shim prerequisite")
        .to_string_lossy()
        .into_owned();
    let shim = shim_path();
    let installed = crate::plugin::plugins_dir().unwrap().join("fake-proxy");
    if !installed.exists() {
        let source = cwd.join("proxy-plugin");
        fs::create_dir(&source).unwrap();
        let executable = source.join("proxy");
        let script = shim.with_file_name("fake-proxy.mjs");
        fs::write(
            &executable,
            format!(
                "#!/bin/sh\nexec {} {} \"$@\"\n",
                shell_escape_script_word(&node),
                shell_escape_script_word(script.to_str().unwrap()),
            ),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            source.join("aoe-plugin.toml"),
            format!(
                r#"id = "fake-proxy"
name = "Managed proxy fixture"
version = "1.0.0"
api_version = {}
capabilities = ["acp.agent.provide"]

[[agent_integrations]]
tool = "fake-proxy-fixture"

[agent_integrations.acp]
id = "fake-proxy-fixture"
display_name = "Managed proxy fixture"
failure_policy = "refuse"

[agent_integrations.acp.proxy]
command = "proxy"
protocol_version = 2
primitive_schema_version = 4
"#,
                aoe_plugin_api::API_VERSION,
            ),
        )
        .unwrap();
        crate::plugin::install::install(source.to_str().unwrap(), true, false)
            .await
            .unwrap();
    }
    let proxy_command = installed.join("proxy").canonicalize().unwrap();
    let mut config = runner_config(PathBuf::new());
    config.cwd = cwd.to_owned();
    config.config_path = cwd.to_owned();
    config.spec.command = node.clone();
    config.spec.args = vec![shim.to_string_lossy().into_owned()];
    config.proxy = Some(ProxySpec {
        plugin_id: "fake-proxy".into(),
        command: proxy_command.to_str().unwrap().to_owned(),
        args: vec!["--".into()],
        failure_policy: ProxyFailurePolicy::Refuse,
        display_name: "Fake".into(),
        compat: ProxyCompat::default(),
        adapter: None,
        bundled: None,
    });
    config
}

/// Write `(text, after_adapter_sequence)` frames; `None` stands for adapter output.
fn emit(file: &Path, sid: &str, frames: &[(&str, Option<u64>)]) {
    let lines: String = frames
        .iter()
        .map(|(text, after)| {
            let mut update = serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            });
            if let Some(after) = after {
                update["_meta"] = serde_json::json!({
                    "aoe": {"v": 3, "key": text, "after_adapter_sequence": after},
                });
            }
            let frame = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": sid, "update": update},
            });
            format!("{frame}\n")
        })
        .collect();
    write_proxy_frames(file, &lines);
}

fn write_proxy_frames(file: &Path, lines: &str) {
    let staged = file.with_extension("staged");
    std::fs::write(&staged, lines).unwrap();
    std::fs::rename(staged, file).unwrap();
}

async fn wait_for_detached_queue(inspection: &RunnerInspection, count: u64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = inspection.query("snapshot").await;
            if snapshot["attached"] == false && snapshot["queued_frames"] == count {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("runner detached with the expected replay backlog");
}

async fn next_chunk(client: &mut ManagedClient) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::AgentMessageChunk { text, .. } =
                client.next_event().await.expect("event stream open")
            {
                return text;
            }
        }
    })
    .await
    .expect("expected proxy or adapter frame")
}

/// A v9 SessionReady starts at the undeliverable adapter-frame baseline.
/// Detached replay is counted in order, not again in that baseline.
#[tokio::test]
#[serial_test::serial]
async fn a_reattach_keeps_counting_the_adapters_frames() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }
    with_managed(|scope| {
        Box::pin(async move {
            let dir = scope.tempdir();
            let file = dir.path().join("emit");
            let name = std::thread::current().name().unwrap().to_owned();
            let inspection = scope.inspect_next_runner(&name);
            let mut config = proxy_config(dir.path()).await;
            config.host_environment.push((
                "FAKE_PROXY_EMIT_FILE".into(),
                file.to_string_lossy().into_owned(),
            ));
            let mut client = scope.spawn(config, "proxy-reattach-count").await.unwrap();
            client.ready().await;
            let sid = client.selected_native_session();
            let owner = client
                .connected_runner()
                .expect("actual original proxy runner");
            emit(&file, &sid, &[("a1", None), ("a2", None)]);
            assert_eq!(next_chunk(&mut client).await, "a1");
            assert_eq!(next_chunk(&mut client).await, "a2");

            // Quiet adapter: an anchor behind the count is delivered at once.
            let mut client = scope
                .adopt_with(client, false, || wait_for_detached_queue(&inspection, 0))
                .await;
            client.ready().await;
            assert_eq!(client.connected_runner(), Some(owner));
            assert_eq!(client.selected_native_session(), sid);
            emit(&file, &sid, &[("t2", Some(2))]);
            assert_eq!(next_chunk(&mut client).await, "t2");

            // An anchor ahead of the count waits for exactly the next adapter frame.
            emit(&file, &sid, &[("t3", Some(3)), ("a3", None)]);
            assert_eq!(next_chunk(&mut client).await, "a3");
            assert_eq!(next_chunk(&mut client).await, "t3");

            let mut client = scope
                .adopt_with(client, false, || async {
                    wait_for_detached_queue(&inspection, 0).await;
                    emit(&file, &sid, &[("a4", None), ("t5", Some(5))]);
                    wait_for_detached_queue(&inspection, 2).await;
                })
                .await;
            client.ready().await;
            assert_eq!(client.connected_runner(), Some(owner));
            assert_eq!(client.selected_native_session(), sid);
            assert_eq!(next_chunk(&mut client).await, "a4");
            emit(&file, &sid, &[("a5", None)]);
            assert_eq!(next_chunk(&mut client).await, "a5");
            assert_eq!(next_chunk(&mut client).await, "t5");
            client.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_bad_or_missing_hello_is_refused() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }
    with_managed(|scope| {
        Box::pin(async move {
            for mode in ["bad-hello", "no-hello"] {
                let dir = scope.tempdir();
                let mut config = proxy_config(dir.path()).await;
                config
                    .host_environment
                    .push(("FAKE_PROXY_MODE".into(), mode.into()));
                let (id, mut events) = scope.create_observed(config, mode).await;
                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let frame = events.recv().await.expect("observer open");
                        if frame.session_id != id {
                            continue;
                        }
                        match frame.event.as_ref() {
                            Event::IncompatibleAgent { detail } => {
                                assert!(
                                    matches!(detail, StartupErrorDetail::InvalidProxyHello { .. }),
                                    "{mode}: {detail:?}",
                                );
                                break;
                            }
                            Event::AcpSessionAssigned { .. } => {
                                panic!("{mode}: refused proxy became ready");
                            }
                            _ => {}
                        }
                    }
                })
                .await
                .expect("invalid proxy hello diagnosed");
            }
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn a_proxy_exit_after_a_reported_sign_in_ends_as_the_sign_in_error() {
    if let Err(reason) = shim_ready() {
        crate::test_require::skip_or_fail(&reason);
        return;
    }
    with_managed(|scope| {
        Box::pin(async move {
            let dir = scope.tempdir();
            let file = dir.path().join("emit");
            let mut config = proxy_config(dir.path()).await;
            config.host_environment.extend([
                ("FAKE_PROXY_HANDLES".into(), "ephemeral,turn_error".into()),
                ("FAKE_PROXY_EMIT_FILE".into(), file.display().to_string()),
                ("FAKE_PROXY_EXIT_AFTER_EMIT".into(), "1".into()),
            ]);
            let original = scope.spawn(config, "proxy-sign-in").await.unwrap();
            original.ready().await;
            let sid = original.selected_native_session();
            let receipt = original
                .establishment_projection()
                .unwrap()
                .receipt_snapshot()
                .unwrap();
            let mut client = scope.adopt(original, false).await;
            client.ready().await;
            assert_eq!(client.connected_runner(), Some(receipt.owner));
            assert_eq!(client.selected_native_session(), sid);
            assert_eq!(
                client
                    .establishment_projection()
                    .unwrap()
                    .receipt_snapshot()
                    .unwrap(),
                receipt
            );

            let state = client.app_state();
            let store = &state.acp_event_store;
            let before = store.highest_seq(&client.id).unwrap();
            let mut statuses = state.status_tx.subscribe();
            let _listener = scope.spawn_helper(acp_event_listener(state.clone()));

            let frame = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": ""},
                        "_meta": {"aoe": {
                            "v": 4,
                            "key": "sign-in",
                            "ephemeral": true,
                            "turn_error": {"kind": "auth_required"},
                        }},
                    },
                },
            });
            write_proxy_frames(&file, &format!("{frame}\n"));

            tokio::time::timeout(Duration::from_secs(20), async {
                while client.next_event().await.is_some() {}
            })
            .await
            .expect("proxy exit settles the original worker drain");

            let events = store.replay_from(&client.id, before).unwrap();
            let origin = NativeEventOrigin::owned_attempt(&receipt.attempt, Some(receipt.owner))
                .expect("original Native producer");
            let unavailable = AcpConnectionUnavailability {
                source: AcpConnectionSource::Native,
                cause: AcpConnectionCause::StdoutEof,
                phase: AcpConnectionPhase::Established,
            };
            let subject = NativeEventSubject {
                context: origin.context,
                owner: Some(receipt.owner),
                kind: NativeSubjectEvent::ChannelUnavailable(unavailable),
            };
            let qualified = |entry: &crate::acp::event_store::StoredEvent| {
                entry.event.native_subject() == Some(subject)
                    && entry.metadata.scope == EventScope::SessionCurrent
                    && entry.metadata.native_origin == Some(origin)
            };
            let lost = events.iter().find(|entry| {
                matches!(
                    entry.event.as_ref(),
                    Event::AcpConnectionUnavailable {
                        source: AcpConnectionSource::Native,
                        cause: AcpConnectionCause::StdoutEof,
                        phase: AcpConnectionPhase::Established,
                        ..
                    }
                ) && qualified(entry)
                    && entry.metadata.availability_denial
            });
            let sign_in = events.iter().find(|entry| {
                matches!(
                    entry.event.as_ref(),
                    Event::AgentStartupError {
                        cause: Some(StartupCause::AuthRequired),
                        ..
                    }
                ) && qualified(entry)
            });
            assert!(
                matches!((lost, sign_in), (Some(loss), Some(auth)) if loss.seq < auth.seq),
                "{events:?}"
            );
            assert!(
                !events.iter().any(|entry| matches!(
                    entry.event.as_ref(),
                    Event::IntegrationLost { .. } | Event::AcpSessionAssigned { .. }
                )),
                "{events:?}"
            );

            let fold = state
                .session_service
                .fold_control_state(&client.id)
                .await
                .unwrap();
            assert!(fold.sign_in_required, "{events:?}");
            assert!(!fold.turn_active, "{events:?}");
            assert_eq!(fold.sidebar_status(), Status::Error, "{events:?}");

            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if state
                        .instances
                        .read()
                        .await
                        .iter()
                        .any(|row| row.id == client.id && row.status == Status::Error)
                    {
                        break;
                    }
                    statuses.recv().await.expect("status observer remains open");
                }
            })
            .await
            .expect("the qualified Native sign-in error reaches the Session row");
        })
    })
    .await;
}
