//! Recorded application exchanges and upgrade refusals at the client boundary.

use aoe_daemon_client::runtime_read::{
    parse_hello, parse_snapshot, ApplicationFrame, StatusFreshness,
};

use super::endpoint::ReadRequestSource;
use super::pack;
use super::{map_upgrade_error, Cli, ReadOutcome, WsError};
use clap::Parser;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// A read source with no explicit profile and no environment, so the Snapshot
/// default profile is the only selector.
fn default_source() -> ReadRequestSource {
    ReadRequestSource {
        explicit_url: None,
        env_url: None,
        token: None,
        explicit_profile: None,
        env_profile: None,
    }
}

#[test]
fn the_shared_encoder_preserves_recorded_frames_byte_for_byte() {
    let frames = pack::application_frames(pack::fixture("uds-list-nominal").wire);
    for original in frames {
        let frame: ApplicationFrame = serde_json::from_slice(original.as_bytes()).unwrap();
        assert_eq!(serde_json::to_vec(&frame).unwrap(), original.as_bytes());
    }
}

#[test]
#[serial_test::parallel]
fn required_nullable_fields_reject_omission_but_accept_null() {
    let frames = pack::application_frames(pack::fixture("uds-list-nominal").wire);
    let mut hello: serde_json::Value = serde_json::from_slice(frames[0].as_bytes()).unwrap();
    let mut snapshot: serde_json::Value = serde_json::from_slice(frames[1].as_bytes()).unwrap();
    snapshot["data"]["sessions"][0]["worktree"] = serde_json::json!({
        "branch": "main", "main_repo_path": "/repo", "managed_by_aoe": false, "base_branch": null
    });
    let unobserved =
        serde_json::json!({ "kind": "unobserved", "revision": 0, "observed_at": null });
    hello["data"]["status_freshness"] = unobserved.clone();
    snapshot["data"]["status_freshness"] = unobserved;
    for (frame, paths) in [
        (
            &hello,
            vec!["/data/owner/uid", "/data/status_freshness/observed_at"],
        ),
        (
            &snapshot,
            vec![
                "/data/default_profile",
                "/data/resolved_default_profile",
                "/data/status_freshness/observed_at",
                "/data/profiles/0/projects/0/default_base_branch",
                "/data/profiles/0/projects/0/default_tool",
                "/data/sessions/0/last_accessed_at",
                "/data/sessions/0/idle_entered_at",
                "/data/sessions/0/last_error",
                "/data/sessions/0/archived_at",
                "/data/sessions/0/trashed_at",
                "/data/sessions/0/active_snoozed_until",
                "/data/sessions/0/pinned_at",
                "/data/sessions/0/agent_session_id",
                "/data/sessions/0/parent_session_id",
                "/data/sessions/0/worktree",
                "/data/sessions/0/base_branch_override",
                "/data/sessions/0/worktree/base_branch",
            ],
        ),
    ] {
        for path in paths {
            let (parent, field) = path.rsplit_once('/').unwrap();
            let mut value = frame.clone();
            value
                .pointer_mut(path)
                .unwrap_or_else(|| panic!("fixture lacks {path}"));
            let decodes = |value: &serde_json::Value| {
                let bytes = serde_json::to_vec(value).unwrap();
                if value["kind"] == "hello" {
                    parse_hello(&bytes).is_ok()
                } else {
                    parse_snapshot(&bytes).is_ok()
                }
            };
            value
                .pointer_mut(parent)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(!decodes(&value), "omission accepted: {path}");
            value.pointer_mut(parent).unwrap()[field] = serde_json::Value::Null;
            assert!(decodes(&value), "explicit null refused: {path}");
        }
    }
    for value in [
        serde_json::json!({"kind":"unobserved","revision":0,"observed_at":null}),
        serde_json::json!({"kind":"unavailable","revision":null,"observed_at":null}),
    ] {
        for field in ["revision", "observed_at"] {
            let mut omitted = value.clone();
            omitted.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<StatusFreshness>(omitted).is_err());
        }
        assert!(matches!(
            serde_json::from_value::<StatusFreshness>(value).unwrap(),
            StatusFreshness::Unobserved {
                observed_at: None,
                ..
            } | StatusFreshness::Unavailable {
                revision: None,
                observed_at: None
            }
        ));
    }
}

/// Serve one canned HTTP response on loopback and return what the upgrade did.
async fn upgrade_against(response: Vec<u8>) -> Result<(), WsError> {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address: SocketAddr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut head = [0u8; 2048];
        let read = stream.read(&mut head).await.expect("read upgrade request");
        assert_ne!(read, 0, "client disconnected before the upgrade request");
        stream.write_all(&response).await.expect("write response");
        stream.flush().await.ok();
        // The client may disconnect as soon as it receives the refusal.
        _ = stream.read(&mut head).await;
    });
    let request = format!("ws://{address}/api/runtime/read/ws")
        .into_client_request()
        .expect("request builds");
    let outcome = tokio_tungstenite::connect_async(request).await;
    server.abort();
    if let Err(error) = server.await {
        assert!(error.is_cancelled(), "{error}");
    }
    outcome.map(|_| ())
}

#[tokio::test]
#[serial_test::parallel]
async fn all_recorded_exchanges_preserve_the_cli_answers() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{protocol::Role, Message};
    let cases: &[(&str, &[&str], i32, Option<&str>)] = &[
        (
            "http-loopback-forbidden",
            &["aoe", "ls"],
            4,
            Some("unauthorized"),
        ),
        (
            "http-loopback-snapshot-schema-invalid",
            &["aoe", "list", "--json"],
            4,
            Some("schema_invalid"),
        ),
        (
            "http-loopback-status-nominal",
            &["aoe", "status", "--json"],
            0,
            None,
        ),
        (
            "http-loopback-unauthorized",
            &["aoe", "list"],
            4,
            Some("unauthorized"),
        ),
        (
            "https-unauthorized",
            &["aoe", "group", "ls"],
            4,
            Some("unauthorized"),
        ),
        (
            "http-loopback-default-missing",
            &["aoe", "status"],
            1,
            Some("default_missing"),
        ),
    ];
    for &(name, argv, exit, code) in cases {
        let fixture = pack::fixture(name);
        let cli = Cli::try_parse_from(argv).expect("recorded argv");
        let command = super::classify(cli.command.as_ref()).expect("scoped read");
        let outcome = if code == Some("unauthorized") {
            let response = fixture
                .wire
                .into_iter()
                .find(|record| record.direction == 2 && record.bytes.starts_with(b"HTTP/"))
                .expect("recorded HTTP refusal")
                .bytes;
            let failure = map_upgrade_error(
                upgrade_against(response)
                    .await
                    .expect_err("recorded denied upgrade"),
            );
            assert_eq!(failure.code(), "unauthorized", "{name}");
            ReadOutcome::from(failure)
        } else {
            let frames = pack::application_frames(fixture.wire);
            let expected = super::ExpectedPeer::Remote;
            let (client, peer) = tokio::io::duplex(64 * 1024);
            let server = tokio::spawn(async move {
                let mut socket =
                    tokio_tungstenite::WebSocketStream::from_raw_socket(peer, Role::Server, None)
                        .await;
                for frame in frames {
                    socket.send(Message::Text(frame)).await.unwrap();
                }
                socket.close(None).await.unwrap();
                while let Some(message) = socket.next().await {
                    if matches!(message, Ok(Message::Close(_))) {
                        break;
                    }
                    message.unwrap();
                }
            });
            let socket =
                tokio_tungstenite::WebSocketStream::from_raw_socket(client, Role::Client, None)
                    .await;
            let answer = super::exchange_stream(
                socket,
                tokio::time::Instant::now() + super::CONNECTION_BUDGET,
                expected,
                None,
                command,
                &default_source(),
            )
            .await;
            let outcome = match answer {
                Ok(projection) => ReadOutcome {
                    stdout: Some(projection.stdout),
                    stderr: None,
                    exit: 0,
                },
                Err(failure) => {
                    assert_eq!(Some(failure.code()), code, "{name}");
                    ReadOutcome::from(failure)
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
            outcome
        };
        assert_eq!(outcome.exit, exit, "{name}");
        assert_eq!(
            outcome.stdout.as_deref().unwrap_or("").as_bytes(),
            fixture.stdout,
            "{name}: stdout"
        );
        assert_eq!(
            outcome.stderr.as_deref().unwrap_or("").as_bytes(),
            fixture.stderr,
            "{name}: stderr"
        );
    }
}
