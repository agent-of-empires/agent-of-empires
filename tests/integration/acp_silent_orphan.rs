//! A managed Native prompt cannot be settled by the local silent-orphan heuristic.

use crate::acp::protocol::{AcpOriginalRequestResult, AcpPromptObservation};
use crate::acp::state::{Event, TurnIdentity};
use crate::acp::supervisor::test_support::runner_config;
use crate::server::managed::{shim_node, shim_path, with_managed, ManagedClient, ManagedScope};
use std::time::{Duration, Instant};

/// Evidence retained across every observation phase of one turn.
#[derive(Default)]
struct TurnOutcome {
    /// None means no usage arrived; Some records whether any update carried cost.
    usage_cost: Option<bool>,
    identity: Option<TurnIdentity>,
    stopped: Option<String>,
}

impl TurnOutcome {
    async fn await_activity(&mut self, client: &mut ManagedClient, marker: Option<&str>) {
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
                        if marker.is_none() {
                            return;
                        }
                    }
                    Event::TurnStarted {
                        generation,
                        ordinal,
                    } => {
                        self.identity = Some(TurnIdentity {
                            generation,
                            ordinal,
                        });
                    }
                    Event::ToolCallCompleted { content, .. }
                        if marker.is_some_and(|marker| content.contains(marker)) =>
                    {
                        return;
                    }
                    Event::Stopped { reason, .. } => {
                        panic!("turn stopped before qualifying activity: {reason}")
                    }
                    event => super::acp_midturn_resume::assert_healthy(&event),
                }
            }
        })
        .await
        .expect("qualifying native activity received");
    }

    async fn drain_turn(&mut self, client: &mut ManagedClient, deadline: Instant) {
        while Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(200), client.next_event()).await {
                Ok(Some(Event::UsageUpdated { usage })) => {
                    self.usage_cost =
                        Some(self.usage_cost.unwrap_or(false) || usage.cost.is_some());
                }
                Ok(Some(Event::TurnStarted {
                    generation,
                    ordinal,
                })) => {
                    self.identity = Some(TurnIdentity {
                        generation,
                        ordinal,
                    });
                }
                Ok(Some(Event::Stopped { reason, .. })) => {
                    self.stopped = Some(reason);
                    return;
                }
                Ok(Some(event)) => super::acp_midturn_resume::assert_healthy(&event),
                Ok(None) => panic!("ACP stream closed during watchdog observation"),
                Err(_) => continue,
            }
        }
    }
}

async fn parked_turn(scope: &mut ManagedScope, prompt: &str) -> (ManagedClient, u64) {
    let settings = [
        ("AOE_SILENT_ORPHAN_GRACE_MS", "300"),
        ("AOE_SILENT_ORPHAN_FAST_GRACE_MS", "100"),
        ("AOE_SILENT_ORPHAN_CHECK_INTERVAL_MS", "50"),
    ];
    scope.save_environment(&settings.map(|(key, _)| key));
    for (key, value) in settings {
        std::env::set_var(key, value);
    }
    let mut config = runner_config(Default::default());
    config.spec.command = shim_node().unwrap().to_string_lossy().into_owned();
    config.spec.args = vec![shim_path().to_string_lossy().into_owned()];
    let original = scope.spawn(config, "silent-orphan").await.unwrap();
    original.ready().await;
    let client = scope.adopt(original, false).await;
    client.ready().await;
    let before = client
        .app_state()
        .acp_event_store
        .highest_seq(&client.id)
        .unwrap();
    client.send_prompt(prompt, &[]).await.unwrap();
    (client, before)
}

#[tokio::test]
#[serial_test::serial]
async fn managed_silent_prompt_needs_its_original_result() {
    with_managed(|scope| {
        Box::pin(async move {
            let (mut client, before) = parked_turn(scope, "SILENCE_NO_COST trigger").await;
            let mut outcome = TurnOutcome::default();
            outcome.await_activity(&mut client, None).await;
            assert_eq!(outcome.usage_cost, Some(false));
            outcome
                .drain_turn(&mut client, Instant::now() + Duration::from_secs(1))
                .await;
            assert_eq!(outcome.stopped, None, "silence cannot settle Native input");
            let identity = outcome.identity.expect("the original turn was published");
            client
                .app_state()
                .acp_supervisor
                .cancel_prompt(&client.id, Some(identity))
                .await
                .unwrap();
            outcome
                .drain_turn(&mut client, Instant::now() + Duration::from_secs(5))
                .await;
            assert_eq!(outcome.stopped.as_deref(), Some("cancelled"));
            let retained = client
                .app_state()
                .acp_event_store
                .replay_from(&client.id, before)
                .unwrap();
            let stops: Vec<_> = retained
                .iter()
                .filter(|stored| matches!(stored.event.as_ref(), Event::Stopped { .. }))
                .collect();
            let [terminal] = stops.as_slice() else {
                panic!("expected exactly one native terminal, got {}", stops.len());
            };
            assert!(terminal.metadata.native_prompt_id.is_some());
            assert!(terminal.metadata.native_origin.is_some());
            assert!(matches!(
                terminal.metadata.prompt_observation,
                Some(AcpPromptObservation::Written { .. })
            ));
            assert_eq!(
                terminal.metadata.operation.unwrap().outcome,
                Some(AcpOriginalRequestResult::Succeeded)
            );
            client.shutdown().await.unwrap();
        })
    })
    .await;
}

#[tokio::test]
#[serial_test::serial]
async fn silent_orphan_suppressed_during_async_agent_wait() {
    with_managed(|scope| {
        Box::pin(async move {
            let (mut client, _) = parked_turn(scope, "ASYNC_AGENT_ORPHAN trigger").await;
            let mut outcome = TurnOutcome::default();
            outcome
                .await_activity(&mut client, Some("Async agent launched successfully"))
                .await;
            outcome
                .drain_turn(&mut client, Instant::now() + Duration::from_secs(2))
                .await;
            assert_eq!(outcome.stopped, None);
            client.shutdown().await.unwrap();
        })
    })
    .await;
}
