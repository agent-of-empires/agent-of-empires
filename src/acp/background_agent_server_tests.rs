use crate::acp::background_agent::{spawn_tailer, ActiveAgents, TailerStart, TranscriptSource};
use crate::acp::event_sender::EventSender;
use crate::acp::event_sender::SdkEvent;
use crate::acp::state::{BackgroundAgentStatus, Event};
use crate::server::managed::with_managed;
use crate::server::task_transcript_server_tests::resource_test_support::{
    self as fixture, AgentFixture,
};
#[cfg(debug_assertions)]
use std::future::Future;
use std::sync::Arc;

#[tokio::test]
#[serial_test::serial]
async fn spawn_tailer_is_a_noop_when_the_agent_id_is_already_active() {
    with_managed(|scope| {
        Box::pin(async move {
            let f = AgentFixture::new(scope).await;
            let active = Arc::<ActiveAgents>::default();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<SdkEvent>(8);
            let events: EventSender = tx.clone().into();
            spawn_tailer(
                ("dup".into(), f.path.to_str().unwrap().into()),
                TranscriptSource::Host,
                events.clone(),
                Arc::clone(&active),
                TailerStart::Live,
                Arc::clone(&f.authority),
                None,
            )
            .await;
            let first = active.owner_for_test("dup").expect("first owner allocated");
            spawn_tailer(
                ("dup".into(), f.path.to_str().unwrap().into()),
                TranscriptSource::Host,
                events.clone(),
                Arc::clone(&active),
                TailerStart::Live,
                Arc::clone(&f.authority),
                None,
            )
            .await;
            let second = active.owner_for_test("dup").expect("owner retained");
            assert!(
                Arc::ptr_eq(&first, &second),
                "same resource must not replace its active reader"
            );
            assert_eq!(
                first.authority.witness().unwrap().allocation,
                f.authority.witness().unwrap().allocation
            );
            active.clear();
            drop(events);
            drop(tx);
            assert!(
                fixture::closed(&mut rx).await.is_empty(),
                "duplicate must not publish progress or completion"
            );
            assert!(active.is_empty());
        })
    })
    .await;
}

#[cfg(debug_assertions)]
fn contend_at_tailer_phases<'a>(
    active: &'a ActiveAgents,
    session_id: &'a str,
) -> impl Future<Output = ()> + 'a {
    use crate::process::worker_registry::{try_registry_lock, RegistryBusy};
    use tokio::sync::oneshot;

    let gates = [
        ("registration", &active.test_registration),
        ("initial read", &active.test_initial_read),
        ("recurring read", &active.test_recurring_read),
    ]
    .map(|(phase, hook)| {
        let (ready, ready_wait) = oneshot::channel();
        let (release, release_wait) = oneshot::channel();
        *hook.lock().unwrap() = Some((ready, release_wait));
        (phase, ready_wait, release)
    });
    async move {
        for (phase, ready, release) in gates {
            ready
                .await
                .unwrap_or_else(|_| panic!("tailer never reached {phase}"));
            // Hold only the registry so the authority can reach its registry try-lock.
            let exclusion = fixture::retry_registry_busy(async || {
                try_registry_lock(session_id)?.ok_or_else(|| RegistryBusy.into())
            })
            .await;
            let (busy, observed_busy) = oneshot::channel();
            *active.test_registry_busy.lock().unwrap() = Some(busy);
            release.send(()).unwrap();
            observed_busy
                .await
                .unwrap_or_else(|_| panic!("{phase} never observed RegistryBusy"));
            if phase == "registration" {
                assert!(
                    active.is_empty(),
                    "busy registration cannot install an owner"
                );
            }
            drop(exclusion);
        }
    }
}

#[cfg(debug_assertions)]
#[tokio::test]
#[serial_test::serial]
async fn tailer_completes_after_registration_and_read_registry_contention() {
    with_managed(|scope| {
        Box::pin(async move {
            use std::time::Duration;

            let f = AgentFixture::new(scope).await;
            let witness = f.authority.witness().unwrap();
            std::fs::write(
                &f.path,
                concat!(
                    r#"{"type":"assistant","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"finished despite contention"}]}}"#,
                    "\n",
                ),
            )
            .unwrap();
            let active = Arc::<ActiveAgents>::default();
            let contend = contend_at_tailer_phases(&active, witness.session_id.as_str());
            let (tx, mut rx) = tokio::sync::mpsc::channel::<SdkEvent>(8);
            let events: EventSender = tx.into();
            let start = spawn_tailer(
                ("dup".into(), f.path.to_str().unwrap().into()),
                TranscriptSource::Host,
                events,
                Arc::clone(&active),
                TailerStart::Resumed,
                Arc::clone(&f.authority),
                None,
            );
            tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(start, contend);
            })
            .await
            .expect("one tailer spawn retries registration and both reads");
            let completion = fixture::next(&mut rx).await;
            assert!(matches!(
                completion.event.as_ref(),
                Event::BackgroundAgentCompleted {
                    agent_id,
                    status: BackgroundAgentStatus::Completed,
                    result: Some(result),
                    ..
                } if agent_id == "dup" && result == "finished despite contention"
            ));
            assert_eq!(completion.metadata.resource_ref, Some(witness.allocation));
            assert!(fixture::closed(&mut rx).await.is_empty());
            assert!(active.is_empty());
        })
    })
    .await;
}
