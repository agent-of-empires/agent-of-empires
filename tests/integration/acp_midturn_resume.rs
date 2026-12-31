//! Mid-turn `aoe serve` reattach through the production runner around a Node
//! ACP shim, so the real `AcpClient::attach`, control connection, and ACP
//! `initialize` path are exercised. It asserts:
//!
//! 1. `attach` with `in_flight_turn = true` synthesizes
//!    `Event::Stopped { reason: "reattach_idle" }` after the configured
//!    grace when the runner has no activity or completion to replay, and
//!    inbound activity disarms it.
//!
//! 2. A completion cached while detached preserves its native reason only
//!    when durable state still marks the turn in flight. A clean client
//!    shutdown also releases the runner for the next attachment.
//!
//! Skipped automatically if `node` is not on PATH.
//!
//! `AOE_RESUME_IDLE_GRACE_MS` and `AOE_RESUME_IDLE_CHECK_INTERVAL_MS` tune the
//! watchdog only in debug builds, hence the `cfg(debug_assertions)` in `main.rs`.

use std::time::{Duration, Instant};

use agent_of_empires::acp::acp_client::{AcpClient, CancelClaim};
use agent_of_empires::acp::state::{AcpSessionId, Event, TurnIdentity};

use crate::common::{shim_ready, spawn_runner_with_shim};

async fn drain_for_stopped_reason(client: &mut AcpClient, deadline: Instant) -> Option<String> {
    while Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), client.next_event()).await {
            Ok(Some(Event::Stopped { reason, .. })) => return Some(reason),
            Ok(Some(_)) => continue,
            Ok(None) => panic!("ACP stream closed during reattach observation"),
            Err(_) => continue,
        }
    }
    None
}

#[tokio::test]
#[serial_test::serial]
async fn attach_in_flight_synthesizes_reattach_idle_stopped() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }

    // Shorten the watchdog grace and tick from the production defaults.
    let _env = crate::common::EnvGuard::from_pairs(&[
        ("AOE_RESUME_IDLE_GRACE_MS", "200"),
        ("AOE_RESUME_IDLE_CHECK_INTERVAL_MS", "50"),
    ]);

    // The runner must announce the same session id the daemon attaches
    // with; the control handshake verifies it.
    const SESSION: &str = "midturn-true";
    let (socket_path, _runner) = spawn_runner_with_shim(SESSION, &[]).await;

    let mut client = AcpClient::attach(
        socket_path,
        std::env::temp_dir(),
        vec![],
        "test-acp-session-id".into(),
        true, // in_flight_turn
        AcpSessionId("midturn-true".into()),
        None,
        "claude".into(),
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("attach in_flight=true");

    let (identity, stopped) = tokio::time::timeout(Duration::from_secs(3), async {
        let mut identity = None;
        loop {
            match client.next_event().await.expect("reattach event stream") {
                Event::TurnStarted {
                    generation,
                    ordinal,
                } => {
                    identity = Some(TurnIdentity {
                        generation,
                        ordinal,
                    })
                }
                Event::Stopped { reason, .. } => {
                    break (identity.expect("adopted turn started"), reason)
                }
                _ => {}
            }
        }
    })
    .await
    .expect("resume idle terminal");
    let (claim, _) = client.turns().claim_stop(identity);
    let _ = client.shutdown().await;

    assert_eq!(stopped, "reattach_idle");
    assert_eq!(claim, CancelClaim::Stale);
}

/// #1216: once the runner forwards any notification after reattach, the
/// in-flight turn is observable, so normal mid-turn silence (Task
/// subagents, slow Bash, reasoning gaps) must NOT trip the watchdog. The
/// shim emits one unsolicited chunk early, then goes silent well past
/// the grace; the watchdog must disarm on that first notification rather
/// than synthesize a spurious `reattach_idle` Stopped.
#[tokio::test]
#[serial_test::serial]
async fn attach_in_flight_disarms_after_first_inbound_notification() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }

    // Release the notification only after the intended client attaches.
    let _env = crate::common::EnvGuard::from_pairs(&[
        ("AOE_RESUME_IDLE_GRACE_MS", "800"),
        ("AOE_RESUME_IDLE_CHECK_INTERVAL_MS", "50"),
    ]);

    let release_dir = tempfile::tempdir().expect("notification release directory");
    let release = release_dir.path().join("release");
    let session_id = "test-acp-session-id";
    // The runner must announce the same session id the daemon attaches
    // with; the control handshake verifies it.
    const SESSION: &str = "midturn-disarm";
    let (socket_path, _runner) = spawn_runner_with_shim(
        SESSION,
        &[
            ("SHIM_PRESEED_SESSION_ID", session_id.to_string()),
            ("SHIM_EMIT_UNSOLICITED_NOTIF", "0".to_string()),
            (
                "SHIM_UNSOLICITED_RELEASE_FILE",
                release.display().to_string(),
            ),
        ],
    )
    .await;

    let mut client = AcpClient::attach(
        socket_path,
        std::env::temp_dir(),
        vec![],
        session_id.into(),
        true, // in_flight_turn
        AcpSessionId("midturn-disarm".into()),
        None,
        "claude".into(),
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("attach in_flight=true");

    std::fs::write(&release, b"release").expect("release notification after attachment");
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match client.next_event().await.expect("reattached stream open") {
                Event::AgentMessageChunk { text, .. }
                    if text == "mid-turn chunk after reattach" =>
                {
                    break
                }
                Event::Stopped { reason, .. } => panic!("stopped before notification: {reason}"),
                _ => {}
            }
        }
    })
    .await
    .expect("final attachment received the intended notification");
    let stopped =
        drain_for_stopped_reason(&mut client, Instant::now() + Duration::from_millis(1600)).await;
    let _ = client.shutdown().await;

    assert!(
        stopped.is_none(),
        "watchdog must disarm after the first inbound notification; mid-turn silence is not an orphan; got Stopped reason={stopped:?}"
    );
}

async fn replay_completion_after_disconnect(
    session: &str,
    in_flight_turn: bool,
    prompt: &str,
    expect_validation: bool,
) -> Option<String> {
    use agent_of_empires::acp::provider_switch::{PromptValidationKind, PromptValidationOrigin};

    let completion_dir = tempfile::tempdir().expect("completion observation directory");
    let completed = completion_dir.path().join("completed");
    let completion_release = completion_dir.path().join("release-completion");
    let acp_session_id = "cached-native".to_string();
    let (socket_path, _runner) = spawn_runner_with_shim(
        session,
        &[
            ("SHIM_PRESEED_SESSION_ID", acp_session_id.clone()),
            (
                "AOE_E2E_PROMPT_COMPLETED_FILE",
                completed.display().to_string(),
            ),
            (
                "SHIM_PROMPT_COMPLETION_RELEASE_FILE",
                completion_release.display().to_string(),
            ),
        ],
    )
    .await;
    // Capture the actual runner-assigned candidate, not an id inferred from a local token.
    let mut sending = AcpClient::attach(
        socket_path.clone(),
        std::env::temp_dir(),
        vec![],
        acp_session_id.clone(),
        false,
        AcpSessionId(session.into()),
        None,
        "claude".into(),
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("attach original prompt sender");
    let origin = PromptValidationOrigin {
        seq: 42,
        kind: PromptValidationKind::User,
    };
    sending
        .send_prompt_observing(prompt, prompt, &[], Some(origin))
        .await
        .expect("dispatch real user prompt");
    let candidate = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match sending
                .next_event()
                .await
                .expect("original sender event stream")
            {
                Event::ProviderPromptStarted { candidate } => break candidate,
                Event::Stopped { .. } => panic!("completion escaped its release gate"),
                _ => {}
            }
        }
    })
    .await
    .expect("canonical prompt start");
    assert_eq!(candidate.origin, origin);
    assert_eq!(candidate.native_session_id, acp_session_id);
    sending
        .shutdown()
        .await
        .expect("detach original prompt sender");
    std::fs::write(&completion_release, b"release").expect("release completion after detach");

    tokio::time::timeout(Duration::from_secs(10), async {
        while std::fs::read(&completed).ok().as_deref() != Some(b"queued") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("runner queued detached completion before reattachment");
    let mut resumed = AcpClient::attach(
        socket_path.clone(),
        std::env::temp_dir(),
        vec![],
        acp_session_id.clone(),
        in_flight_turn,
        AcpSessionId(session.into()),
        None,
        "claude".into(),
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        in_flight_turn.then_some(candidate.clone()),
    )
    .await
    .expect("resume after detached completion");
    let reason = if in_flight_turn {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut observed = false;
            loop {
                match resumed
                    .next_event()
                    .await
                    .expect("adopted prompt event stream")
                {
                    Event::ProviderPromptCompleted { request_id } => {
                        assert_eq!(request_id, candidate.request_id);
                        observed = true;
                    }
                    Event::Stopped {
                        reason,
                        prompt_response,
                        ..
                    } => {
                        assert!(observed, "canonical completion must precede its terminal");
                        assert_eq!(prompt_response.is_some(), expect_validation);
                        if let Some(evidence) = prompt_response {
                            assert_eq!(evidence.request_id, candidate.request_id);
                            assert_eq!(evidence.original_turn_identity, candidate.turn);
                            assert_eq!(evidence.origin, candidate.origin);
                            assert_eq!(evidence.native_session_id, candidate.native_session_id);
                            assert_eq!(evidence.raw_stop_reason, "end_turn");
                        }
                        break Some(reason);
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("adopted canonical completion terminal")
    } else {
        drain_for_stopped_reason(&mut resumed, Instant::now() + Duration::from_millis(1200)).await
    };
    resumed.shutdown().await.expect("shutdown resumed client");
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        while resumed.next_event().await.is_some() {}
    })
    .await;
    assert!(closed.is_ok(), "resumed client detached cleanly");

    let reopened = AcpClient::attach(
        socket_path,
        std::env::temp_dir(),
        vec![],
        acp_session_id,
        false,
        AcpSessionId(session.into()),
        None,
        "claude".into(),
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
    )
    .await
    .expect("runner accepts a new daemon after clean shutdown");
    reopened.shutdown().await.expect("shutdown reopened client");
    reason
}

#[tokio::test]
#[serial_test::parallel]
async fn cached_raw_end_turn_preserves_real_prompt_provenance_after_attach() {
    shim_ready().expect("model-free ACP shim must be installed for this regression");
    let reason = replay_completion_after_disconnect(
        "cached-prompt-evidence",
        true,
        "real user message",
        true,
    )
    .await;
    assert_eq!(reason.as_deref(), Some("prompt_complete"));
}

#[tokio::test]
#[serial_test::parallel]
async fn cached_completion_obeys_durable_in_flight_state_on_attach() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }

    let adopted = replay_completion_after_disconnect(
        "cached-completion-live",
        true,
        "MAX_TOKENS detached completion",
        false,
    )
    .await;
    assert_eq!(
        adopted.as_deref(),
        Some("max_tokens"),
        "an adopted turn must surface the runner's cached native completion"
    );

    let durable = replay_completion_after_disconnect(
        "cached-completion-durable",
        false,
        "MAX_TOKENS detached completion",
        false,
    )
    .await;
    assert!(
        durable.is_none(),
        "an already-durable terminal must suppress the stale cached completion, got {durable:?}"
    );
}
