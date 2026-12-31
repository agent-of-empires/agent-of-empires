//! The silent-orphan watchdog (#1240) behind a real `__acp-runner` and the Node
//! test shim, parked in the `agentclientprotocol/claude-agent-acp#688` shape:
//! the adapter stops without returning the `PromptResponse`.
//!
//! A turn that never wrapped up is cancelled and reported as `prompt_orphaned`;
//! pending off-protocol work (an async agent) suppresses that. The other shapes
//! are cases of `watchdog_scenarios` in `acp_client/watchdog.rs`.
//!
//! A scenario that depends on a `usage_update` asserts the daemon received
//! it, so a fixture the schema rejects cannot quietly pass (#3811).
//!
//! Skipped automatically if `node` is missing. The grace is tunable only in
//! debug builds, hence the `cfg(debug_assertions)` in `main.rs`.

use std::time::{Duration, Instant};

use agent_of_empires::acp::acp_client::AcpClient;
use agent_of_empires::acp::state::{AcpSessionId, Event};
use serial_test::serial;

use crate::common::{shim_ready, spawn_runner_with_shim};

use crate::common::EnvGuard;

/// Evidence retained across every observation phase of one turn.
#[derive(Default)]
struct TurnOutcome {
    /// None means no usage arrived; Some records whether any update carried cost.
    usage_cost: Option<bool>,
    stopped: Option<String>,
}

impl TurnOutcome {
    async fn await_activity(&mut self, client: &mut AcpClient, marker: Option<&str>) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match client
                    .next_event()
                    .await
                    .expect("ACP stream open before activity")
                {
                    Event::UsageUpdated { usage } => {
                        self.usage_cost =
                            Some(self.usage_cost.unwrap_or(false) || usage.cost.is_some());
                        if marker.is_none() && usage.cost.is_some() {
                            return;
                        }
                    }
                    Event::ToolCallCompleted { content, .. }
                        if marker.is_some_and(|needle| content.contains(needle)) =>
                    {
                        return;
                    }
                    Event::Stopped { reason, .. } => {
                        panic!("turn stopped before qualifying activity: {reason}")
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("qualifying native activity received");
    }

    async fn drain_turn(&mut self, client: &mut AcpClient, deadline: Instant) {
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), client.next_event()).await {
                Ok(Some(Event::UsageUpdated { usage })) => {
                    self.usage_cost =
                        Some(self.usage_cost.unwrap_or(false) || usage.cost.is_some());
                }
                Ok(Some(Event::Stopped { reason, .. })) => {
                    self.stopped = Some(reason);
                    return;
                }
                Ok(Some(_)) => continue,
                Ok(None) => panic!("ACP stream closed during watchdog observation"),
                Err(_) => continue,
            }
        }
    }
}

#[tokio::test]
#[serial]
async fn synthetic_end_turn_cannot_validate_a_real_prompt_candidate() {
    use agent_of_empires::acp::provider_switch::{PromptValidationKind, PromptValidationOrigin};

    shim_ready().expect("model-free ACP shim must be installed for this regression");
    let _env = EnvGuard::from_pairs(&[
        ("AOE_SILENT_ORPHAN_GRACE_MS", "300"),
        ("AOE_SILENT_ORPHAN_FAST_GRACE_MS", "100"),
        ("AOE_SILENT_ORPHAN_CHECK_INTERVAL_MS", "50"),
    ]);
    let native = "orphan-proof";
    let (socket, _runner) =
        spawn_runner_with_shim(native, &[("SHIM_PRESEED_SESSION_ID", native.into())]).await;
    let mut client = AcpClient::attach(
        socket,
        std::env::temp_dir(),
        vec![],
        native.into(),
        false,
        AcpSessionId(native.into()),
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
    .expect("attach orphan test runner");
    let text = "COST_THEN_SILENCE";
    let origin = PromptValidationOrigin {
        seq: 42,
        kind: PromptValidationKind::User,
    };
    client
        .send_prompt_observing(text, text, &[], Some(origin))
        .await
        .expect("dispatch real user prompt");
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut started = false;
        let mut cost_seen = false;
        loop {
            match client
                .next_event()
                .await
                .expect("watchdog observation stream")
            {
                Event::ProviderPromptStarted { candidate } => {
                    assert_eq!(candidate.origin, origin);
                    started = true;
                }
                Event::UsageUpdated { usage } => cost_seen |= usage.cost.is_some(),
                Event::ProviderPromptCompleted { .. } => {
                    panic!("the shim never sends a raw response")
                }
                Event::Stopped {
                    reason,
                    prompt_response,
                    ..
                } => {
                    assert!(
                        started && cost_seen,
                        "the watchdog must end a real, accounted turn"
                    );
                    assert_eq!(reason, "prompt_complete");
                    assert!(
                        prompt_response.is_none(),
                        "synthetic EndTurn is not provider acceptance"
                    );
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("silent-orphan watchdog terminal");
    client.shutdown().await.expect("detach orphan test client");
}

/// The genuine wedge: the adapter streams a chunk and a cost-less
/// mid-turn `usage_update`, then goes silent without ever wrapping up.
/// Nothing arms the fast grace, so the base grace expires and the
/// watchdog cancels the turn and reports `prompt_orphaned`.
#[tokio::test]
#[serial]
async fn silent_orphan_fires_when_the_turn_never_wraps_up() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }

    // Base grace tight, fast grace far longer: only the no-cost path can
    // fire inside the drain, so a usage frame that wrongly armed the fast
    // grace would not be mistaken for this one.
    let _env = EnvGuard::from_pairs(&[
        ("AOE_SILENT_ORPHAN_GRACE_MS", "300"),
        ("AOE_SILENT_ORPHAN_FAST_GRACE_MS", "5000"),
        ("AOE_SILENT_ORPHAN_CHECK_INTERVAL_MS", "50"),
    ]);

    let preseed = "silent-orphan-no-cost";
    let (socket_path, _tmp) =
        spawn_runner_with_shim(preseed, &[("SHIM_PRESEED_SESSION_ID", preseed.to_string())]).await;

    let client = AcpClient::attach(
        socket_path,
        std::env::temp_dir(),
        vec![],
        preseed.to_string(),
        false,
        AcpSessionId("silent-orphan-no-cost".into()),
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
    .expect("attach for no-cost silent-orphan test");

    let mut client = client;
    client
        .send_prompt("SILENCE_NO_COST trigger", &[])
        .await
        .expect("send prompt");

    let mut outcome = TurnOutcome::default();
    outcome
        .drain_turn(&mut client, Instant::now() + Duration::from_secs(15))
        .await;
    let _ = client.shutdown().await;

    assert_eq!(
        outcome.usage_cost,
        Some(false),
        "the fixture's cost-less UsageUpdate must reach the daemon and carry no cost"
    );
    assert_eq!(
        outcome.stopped.as_deref(),
        Some("prompt_orphaned"),
        "a turn that never wrapped up must be cancelled and reported as an orphan"
    );
}

/// #1360: a `ToolCallUpdate` whose completion content carries the Claude
/// SDK marker `"Async agent launched successfully"` must flip the prompt
/// loop's sticky off-protocol state so the watchdog promotes its effective
/// grace to at least `OFF_PROTOCOL_WORK_GRACE_FLOOR` (30 minutes). Without
/// the fix, the watchdog would fire ~300ms after the completion; with it,
/// the test window stays silent.
#[tokio::test]
#[serial]
async fn silent_orphan_suppressed_during_async_agent_wait() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }

    // Base grace 300ms; if the async detection works, effective grace
    // jumps to OFF_PROTOCOL_WORK_GRACE_FLOOR (30 minutes), so a 2s drain
    // must see no `prompt_orphaned`. The fast grace is set tight so a
    // wrongly ordered effective_grace branch (cost-seen > off-protocol)
    // would still false-fire and fail the assertion.
    let _env = EnvGuard::from_pairs(&[
        ("AOE_SILENT_ORPHAN_GRACE_MS", "300"),
        ("AOE_SILENT_ORPHAN_FAST_GRACE_MS", "100"),
        ("AOE_SILENT_ORPHAN_CHECK_INTERVAL_MS", "50"),
    ]);

    let preseed = "silent-orphan-async-agent";
    let (socket_path, _tmp) =
        spawn_runner_with_shim(preseed, &[("SHIM_PRESEED_SESSION_ID", preseed.to_string())]).await;

    let client = AcpClient::attach(
        socket_path,
        std::env::temp_dir(),
        vec![],
        preseed.to_string(),
        false,
        AcpSessionId("silent-orphan-async-agent".into()),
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
    .expect("attach for async-agent silent-orphan test");

    let mut client = client;
    client
        .send_prompt("ASYNC_AGENT_ORPHAN trigger", &[])
        .await
        .expect("send prompt");

    let mut outcome = TurnOutcome::default();
    outcome
        .await_activity(&mut client, Some("Async agent launched successfully"))
        .await;
    outcome
        .drain_turn(&mut client, Instant::now() + Duration::from_secs(2))
        .await;
    let _ = client.shutdown().await;

    assert!(
        outcome.stopped.is_none(),
        "silent-orphan watchdog must stay suppressed while async-agent is running; saw Stopped reason={:?}",
        outcome.stopped
    );
}
