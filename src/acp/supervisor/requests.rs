//! Request-path forwarders from the API to a session's live client.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use super::launch::{apply_mode, set_spawn_model};
use super::teardown::OrphanStop;
use super::{
    lock_recover, BroadcastSink, Supervisor, SupervisorError, WorkerKind, WORKER_READY_TIMEOUT,
};
use crate::acp::acp_client::{
    AcpClient, AcpError, CancelClaim, CancelOutcome, CarriedPrompts, PromptInput,
    ResetSessionOutcome, StopClaim,
};
use crate::acp::approvals::{ApprovalDecision, Nonce};
use crate::acp::elicitations::ElicitationResolution;
use crate::acp::event_store::AttachmentBlob;
use crate::acp::runner_lifecycle::{Lease, StopTerminal, WorkerPhase};
use crate::acp::state::{Event, TurnIdentity};

impl<S: BroadcastSink> Supervisor<S> {
    /// Wait until the session's worker is installed; false once no resume is
    /// pending or `deadline` elapses.
    pub(super) async fn wait_for_worker(&self, session_id: &str, deadline: Duration) -> bool {
        let started = Instant::now();
        loop {
            let notified = self.worker_notify.notified();
            tokio::pin!(notified);
            let has_worker = self.workers.lock().await.contains_key(session_id);
            let waiting_for_context =
                lock_recover(&self.pending_context_resets).contains(session_id);
            if has_worker && !waiting_for_context {
                return true;
            }
            if !has_worker
                && lock_recover(&self.lifecycle).phase(session_id) != WorkerPhase::Resuming
            {
                return false;
            }
            let remaining = deadline.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return false;
            }
            #[cfg(any(test, debug_assertions))]
            let notified = {
                let mut reported = false;
                std::future::poll_fn(move |cx| {
                    let result = std::future::Future::poll(notified.as_mut(), cx);
                    if result.is_pending() && !reported {
                        reported = true;
                        let _ = self.worker_waits.send(session_id.to_owned());
                    }
                    result
                })
            };
            tokio::pin!(notified);
            if tokio::time::timeout(remaining, &mut notified)
                .await
                .is_err()
            {
                return false;
            }
        }
    }

    pub(super) async fn client_for_session(
        &self,
        session_id: &str,
    ) -> Result<Arc<AcpClient>, SupervisorError> {
        self.workers
            .lock()
            .await
            .get(session_id)
            .map(|h| Arc::clone(&h.client))
            .ok_or_else(|| SupervisorError::UnknownSession(session_id.into()))
    }

    /// The session's client, after waiting out a mid-resume worker.
    async fn ready_client(&self, session_id: &str) -> Result<Arc<AcpClient>, SupervisorError> {
        self.wait_for_worker(session_id, WORKER_READY_TIMEOUT).await;
        if lock_recover(&self.pending_context_resets).contains(session_id) {
            return Err(AcpError::Spawn(
                "isolated native context initialization is not complete".into(),
            )
            .into());
        }
        let client = self.client_for_session(session_id).await?;
        if crate::process::worker_registry::stop_requested(session_id) {
            return Err(SupervisorError::spawn_cancelled(session_id));
        }
        Ok(client)
    }

    /// Await worker readiness so a caller can gate a durable side effect on it.
    pub async fn wait_until_ready(&self, session_id: &str) -> Result<(), SupervisorError> {
        self.ready_client(session_id).await.map(|_| ())
    }

    pub async fn send_prompt(
        &self,
        session_id: &str,
        text: &str,
        original: &str,
        attachments: &[AttachmentBlob],
    ) -> Result<(), SupervisorError> {
        let client = self.ready_client(session_id).await?;
        client.send_prompt_as(text, original, attachments).await?;
        Ok(())
    }

    /// Drive a conversation reset (a fresh `session/new`) for a clear command,
    /// then re-assert the session's mode.
    pub async fn reset_session_context(
        &self,
        session_id: &str,
        text: &str,
        acp_mode_id: Option<&str>,
        yolo_mode: bool,
    ) -> Result<(), SupervisorError> {
        let client = self.ready_client(session_id).await?;
        let execution = self.execution_for_session(session_id, text).await;
        self.reset_client_context(
            &client,
            session_id,
            execution.yolo_mode_id.as_deref(),
            text,
            acp_mode_id,
            yolo_mode,
        )
        .await
    }

    pub async fn reset_client_context(
        &self,
        client: &AcpClient,
        session_id: &str,
        yolo_mode_id: Option<&str>,
        text: &str,
        acp_mode_id: Option<&str>,
        yolo_mode: bool,
    ) -> Result<(), SupervisorError> {
        match client.reset_session(text).await? {
            ResetSessionOutcome::Reset { new_acp_session_id } => {
                info!(
                    target: "acp.supervisor",
                    session = %session_id,
                    new_acp_session_id = %new_acp_session_id,
                    "conversation reset: fresh session/new swapped the ACP session id"
                );
            }
            ResetSessionOutcome::Failed { message } => {
                return Err(SupervisorError::Acp(AcpError::ResetFailed(message)));
            }
            ResetSessionOutcome::Unknown { message } => {
                return Err(SupervisorError::Acp(AcpError::ResetOutcomeUnknown(message)));
            }
        }
        // An explicit persisted mode wins over the yolo bool, as on spawn.
        let mode_id = match (acp_mode_id, yolo_mode) {
            (Some(id), _) => Some(id),
            (None, true) => yolo_mode_id,
            (None, false) => None,
        };
        apply_mode(client, session_id, mode_id, "conversation reset").await;
        Ok(())
    }

    /// Cancel the current turn, or only the turn `expect` names. An
    /// already-exited agent or missing worker has no turn left: `Stale` for a
    /// named turn; an unconditional cancel is a no-op success when the agent
    /// exited and `UnknownSession` when there is no worker.
    pub async fn cancel_prompt(
        &self,
        session_id: &str,
        expect: Option<TurnIdentity>,
    ) -> Result<CancelOutcome, SupervisorError> {
        debug!(target: "acp.supervisor", session = %session_id, "turn cancel requested");
        let client = match self.ready_client(session_id).await {
            Err(SupervisorError::UnknownSession(_)) if expect.is_some() => {
                return Ok(CancelOutcome::Stale);
            }
            client => client?,
        };
        match client.cancel_prompt(expect).await {
            Ok(outcome) => Ok(outcome),
            Err(AcpError::AgentExited) if expect.is_some() => Ok(CancelOutcome::Stale),
            Err(AcpError::AgentExited) => Ok(CancelOutcome::Requested),
            Err(e) => Err(SupervisorError::Acp(e)),
        }
    }

    pub async fn live_turn_identity(&self, session_id: &str) -> Option<TurnIdentity> {
        let workers = self.workers.lock().await;
        let worker = workers.get(session_id)?;
        let identity = worker.client.live_turn_identity()?;
        (identity.generation == worker.lease.epoch()).then_some(identity)
    }

    pub async fn end_tracked_turn(&self, session_id: &str, owner: TurnIdentity) {
        if let Ok(client) = self.client_for_session(session_id).await {
            client.turns().end(Some(owner));
        }
    }

    /// Claim the live turn `expected` for a stop. A session with no worker has
    /// no turn left, so the claim is `Stale`. The returned guard releases a
    /// `Proceed` claim unless the stop calls `keep` on it.
    pub async fn claim_stop(
        &self,
        session_id: &str,
        expected: TurnIdentity,
    ) -> (CancelClaim, StopClaim) {
        match self.client_for_session(session_id).await {
            Ok(client) => client.turns().claim_stop(expected),
            Err(_) => (CancelClaim::Stale, StopClaim::default()),
        }
    }

    /// Cancel one subagent of the session; the root turn keeps running. False
    /// when the child is unknown or did not advertise `cancel`.
    pub async fn cancel_subagent(
        &self,
        session_id: &str,
        child_id: &str,
    ) -> Result<bool, SupervisorError> {
        debug!(target: "acp.supervisor", session = %session_id, child = %child_id, "subagent cancel requested");
        let client = self.ready_client(session_id).await?;
        match client.cancel_child(child_id).await {
            Ok(sent) => Ok(sent),
            Err(AcpError::AgentExited) => Ok(false),
            Err(e) => Err(SupervisorError::Acp(e)),
        }
    }

    /// Every prompt of the worker not yet consumed: those an earlier restart
    /// carried to it, then those typed since, and whether its session was
    /// already assigned (no client counts as unassigned). Call with the
    /// submission barrier held, so none is accepted after.
    pub async fn take_unconsumed_prompts(&self, session_id: &str) -> (Vec<PromptInput>, bool) {
        let mut prompts = lock_recover(&self.lifecycle)
            .current_lease(session_id)
            .and_then(|lease| lease.carried_prompts())
            .map(|carried| carried.take())
            .unwrap_or_default();
        let mut assigned = false;
        if let Ok(client) = self.client_for_session(session_id).await {
            let (unassigned, was_assigned) = client.take_unassigned_prompts();
            prompts.extend(unassigned);
            assigned = was_assigned;
        }
        (prompts, assigned)
    }

    /// Drops the prompts a restart is still handing to its replacement worker,
    /// from either side of the replacement's admission. A stop captured for
    /// another lease than the current one drops nothing.
    pub(super) fn drop_carried_prompts(
        &self,
        session_id: &str,
        captured: Option<&Lease>,
        take_orphan: bool,
        claim: impl Fn(Option<&OrphanStop>),
    ) -> (bool, Option<OrphanStop>) {
        if captured.is_some_and(|captured| {
            lock_recover(&self.lifecycle)
                .current_lease(session_id)
                .as_ref()
                != Some(captured)
        }) {
            return (false, None);
        }
        let from_orphan = {
            let mut orphans = lock_recover(&self.orphan_stops);
            if take_orphan && orphans.get(session_id).is_some_and(|owed| !owed.in_flight) {
                let owed = orphans.remove(session_id).expect("orphan was present");
                claim(Some(&owed));
                Some(owed)
            } else {
                None
            }
        };
        let from_restart = lock_recover(&self.restart_requests)
            .get(session_id)
            .is_some_and(|(.., carried)| carried.close_and_clear_with(|| claim(None)));
        let from_lease = lock_recover(&self.lifecycle)
            .current_lease(session_id)
            .and_then(|lease| lease.carried_prompts())
            .is_some_and(|carried| carried.close_and_clear_with(|| claim(None)));
        #[cfg(test)]
        if let Some(hook) = self.carried_cleared_hook.lock().unwrap().take() {
            hook();
        }
        (
            from_restart || from_lease || from_orphan.is_some(),
            from_orphan,
        )
    }

    /// Ends the turns of carried prompts that never reached a worker, under the
    /// list's lock so a stop or the replacement cannot interleave. A failed
    /// write leaves the Stopped owed: to the lease's stop debt, or, with no
    /// lease, to the periodic teardown pass.
    pub fn abandon_carried_prompts(&self, session_id: &str, carried: &CarriedPrompts) {
        let lease = lock_recover(&self.lifecycle).current_lease(session_id);
        let mut orphaned = false;
        let mut owed_to = None;
        carried.end_turns(|| {
            let persisted = self.publish_user_stopped(session_id);
            if !persisted {
                warn!(target: "acp.supervisor", session = %session_id, "abandoned carried prompts: Stopped write failed");
                match &lease {
                    Some(lease) => {
                        lease.owe_stop_completion_with(Some("user_stopped"), StopTerminal::Publish);
                        owed_to = Some(lease);
                    }
                    None => orphaned = true,
                }
            }
        });
        // Inserted after the carrier lock drops: the set never nests inside it.
        // A stop in between finds nothing to own, and the drain still settles once.
        if orphaned {
            lock_recover(&self.orphan_stops)
                .entry(session_id.to_string())
                .or_insert(OrphanStop::owed("user_stopped"));
        }
        if let Some(lease) = owed_to {
            self.park_if_retired(session_id, lease);
        }
    }

    /// A retired lease has no retry: whoever wins its debt parks the Stopped
    /// for the orphan pass. A live lease keeps the debt.
    pub(super) fn park_if_retired(&self, session_id: &str, lease: &Lease) {
        if lock_recover(&self.lifecycle).is_live(lease) {
            return;
        }
        if let Some(debt) = lease
            .pending_stop_completion()
            .filter(|debt| lease.stop_completion_done_if(debt))
        {
            lock_recover(&self.orphan_stops)
                .entry(session_id.to_string())
                .or_insert(OrphanStop::with_initiator("user_stopped", debt.initiator));
        }
    }

    pub(super) fn publish_user_stopped(&self, session_id: &str) -> bool {
        super::publish_next_persisted(
            self.sink.as_ref(),
            &self.next_seqs,
            session_id,
            &Event::Stopped {
                reason: "user_stopped".into(),
                initiator: None,
            },
        )
        .1
    }

    /// User-initiated "Force stop".
    pub async fn force_end_turn(&self, session_id: &str) {
        debug!(target: "acp.supervisor", session = %session_id, "force stop requested");
        let _ = self.drop_carried_prompts(session_id, None, false, |_| {});
        let delivered = match self.client_for_session(session_id).await {
            Ok(client) => {
                client.discard_unassigned_prompts();
                client.force_cancel().await.map_err(SupervisorError::Acp)
            }
            Err(error) => Err(error),
        };
        if let Err(error) = delivered {
            warn!(target: "acp.supervisor", session = %session_id, %error, "force stop: cancel not delivered");
        }
        self.publish_next(
            session_id,
            &Event::Stopped {
                reason: "user_forced".into(),
                initiator: None,
            },
        );
    }

    pub async fn set_mode(&self, session_id: &str, mode_id: &str) -> Result<(), SupervisorError> {
        let client = self.ready_client(session_id).await?;
        client.set_mode(mode_id).await?;
        Ok(())
    }

    /// [`Self::set_mode`], `Ok` only once the adapter accepts the mode.
    pub async fn set_mode_confirmed(
        &self,
        session_id: &str,
        mode_id: &str,
    ) -> Result<(), SupervisorError> {
        let client = self.ready_client(session_id).await?;
        client.set_mode_confirmed(mode_id).await?;
        Ok(())
    }

    pub async fn set_config_option(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
        remember: bool,
    ) -> Result<(), SupervisorError> {
        let client = self.ready_client(session_id).await?;
        client.set_config_option(config_id, value, remember).await?;
        Ok(())
    }

    /// A watchdog respawn clones the cached spawn config, which the daemon's
    /// persisted model pick never reaches.
    pub async fn refresh_cached_model(&self, session_id: &str, model: &str) {
        if let Some(WorkerKind::Runner { spawn_config }) = self
            .workers
            .lock()
            .await
            .get_mut(session_id)
            .map(|h| &mut h.kind)
        {
            set_spawn_model(spawn_config, Some(model.to_string()));
        }
    }

    /// A watchdog respawn clones the cached spawn config, which a live
    /// `model_config` pick never reaches.
    pub async fn refresh_cached_model_config(
        &self,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) {
        if let Some(WorkerKind::Runner { spawn_config }) = self
            .workers
            .lock()
            .await
            .get_mut(session_id)
            .map(|h| &mut h.kind)
        {
            spawn_config
                .default_model_config
                .insert(config_id.to_string(), value.to_string());
        }
    }

    pub async fn resolve_permission(
        &self,
        session_id: &str,
        nonce: Nonce,
        decision: ApprovalDecision,
        option_id: Option<String>,
    ) -> Result<(), SupervisorError> {
        let client = self.client_for_session(session_id).await?;
        client
            .resolve_permission(nonce, decision, option_id)
            .await?;
        Ok(())
    }

    /// The user dismissed the approval card without answering it.
    pub async fn cancel_permission(
        &self,
        session_id: &str,
        nonce: Nonce,
    ) -> Result<(), SupervisorError> {
        let client = self.client_for_session(session_id).await?;
        client.cancel_permission(nonce).await?;
        Ok(())
    }

    pub async fn forward_elicitation_callback(
        &self,
        session_id: &str,
        nonce: Nonce,
        callback_url: &str,
        blocked_ports: &[u16],
    ) -> Result<(), SupervisorError> {
        let client = {
            let workers = self.workers.lock().await;
            let worker = workers
                .get(session_id)
                .ok_or_else(|| SupervisorError::UnknownSession(session_id.into()))?;
            if worker.container.is_some() {
                return Err(AcpError::from(
                    crate::acp::acp_client::ElicitationCallbackError::Sandbox,
                )
                .into());
            }
            worker.client.clone()
        };
        client
            .forward_elicitation_callback(nonce, callback_url, blocked_ports)
            .await?;
        Ok(())
    }

    pub async fn resolve_elicitation(
        &self,
        session_id: &str,
        nonce: Nonce,
        resolution: ElicitationResolution,
    ) -> Result<(), SupervisorError> {
        let client = self.client_for_session(session_id).await?;
        client.resolve_elicitation(nonce, resolution).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::super::{ResumeKind, ResumeReservationOutcome, WorkerKind};
    use super::*;
    use crate::acp::state::AcpSessionId;
    use crate::daemon::AcpWorkerState;

    #[tokio::test(start_paused = true)]
    async fn wait_for_worker_blocks_on_a_reservation_until_it_drops() {
        let sup = Arc::new(Supervisor::new(VecSink::new()));
        assert!(
            !sup.wait_for_worker("s-1748", Duration::from_secs(60)).await,
            "with no reservation, wait_for_worker fails fast"
        );

        let reservation = reserve(
            sup.begin_resume(
                "s-1748",
                ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic,
            )
            .await,
        );
        assert!(
            sup.is_running("s-1748").await,
            "a reservation counts as running so the reconciler skips it"
        );
        assert_eq!(sup.worker_state("s-1748").await, AcpWorkerState::Resuming);
        assert!(matches!(
            sup.begin_resume(
                "s-1748",
                ResumeKind::Spawn,
                crate::process::worker_registry::ResumeAuthority::Automatic
            )
            .await
            .unwrap(),
            ResumeReservationOutcome::AlreadyPresent
        ));

        let mut entered = sup.watch_worker_waits();
        let waiter = {
            let sup = Arc::clone(&sup);
            tokio::spawn(
                async move { sup.wait_for_worker("s-1748", Duration::from_secs(60)).await },
            )
        };
        assert_eq!(entered.recv().await.unwrap(), "s-1748");
        assert!(!waiter.is_finished());
        let before = tokio::time::Instant::now();
        drop(reservation);
        let woke = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("reservation drop must notify the waiter")
            .unwrap();
        assert!(!woke);
        assert_eq!(
            tokio::time::Instant::now(),
            before,
            "the wakeup must not depend on a poll timer"
        );
        assert_eq!(sup.worker_state("s-1748").await, AcpWorkerState::Absent);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_worker_blocks_until_native_context_is_durable() {
        let sup = Arc::new(Supervisor::new(VecSink::new()));
        sup.test_install_handle(
            "s-isolated",
            AcpClient::fake_for_test_dead_connection(AcpSessionId("acp-isolated".into())),
            WorkerKind::Stdio,
            None,
        )
        .await;
        lock_recover(&sup.pending_context_resets).insert("s-isolated".into());

        let mut entered = sup.watch_worker_waits();
        let waiter = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move {
                sup.wait_for_worker("s-isolated", Duration::from_secs(60))
                    .await
            })
        };
        assert_eq!(entered.recv().await.unwrap(), "s-isolated");
        assert!(!waiter.is_finished());

        lock_recover(&sup.pending_context_resets).remove("s-isolated");
        sup.worker_notify.notify_waiters();
        assert!(tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("context acknowledgement must wake the waiter")
            .unwrap());
        sup.test_remove_worker("s-isolated").await;
    }

    #[tokio::test]
    async fn callback_refuses_runtime_sandbox_after_reattach() {
        let _home = crate::session::test_support::isolate_app_dir();
        let sup = Supervisor::new(VecSink::new());
        let (client, _) = AcpClient::fake_for_test(AcpSessionId("sandbox-callback".into()));
        sup.test_install_handle("sandbox-callback", client, WorkerKind::Attached, None)
            .await;
        sup.workers
            .lock()
            .await
            .get_mut("sandbox-callback")
            .unwrap()
            .container = Some("sandbox".into());
        assert!(matches!(
            sup.forward_elicitation_callback(
                "sandbox-callback",
                Nonce::new(),
                "http://127.0.0.1:43210/callback?state=s&code=c",
                &[],
            )
            .await,
            Err(SupervisorError::Acp(AcpError::ElicitationCallback(
                crate::acp::acp_client::ElicitationCallbackError::Sandbox,
            )))
        ));
        sup.test_remove_worker("sandbox-callback").await;
    }

    #[tokio::test]
    async fn cancel_without_a_worker_is_stale_only_when_a_turn_is_named() {
        let sup = Supervisor::new(VecSink::new());
        let named = TurnIdentity {
            generation: 1,
            ordinal: 1,
        };
        assert!(matches!(
            sup.cancel_prompt("s-gone", Some(named)).await,
            Ok(CancelOutcome::Stale)
        ));
        assert!(matches!(
            sup.cancel_prompt("s-gone", None).await,
            Err(SupervisorError::UnknownSession(_))
        ));
    }

    #[tokio::test]
    async fn requests_racing_a_force_stop_teardown_are_not_faults() {
        let sup = Supervisor::new(VecSink::new());
        sup.test_install_handle(
            "s-3401",
            AcpClient::fake_for_test_dead_connection(AcpSessionId("acp-3401".into())),
            WorkerKind::Stdio,
            None,
        )
        .await;

        assert!(
            matches!(
                sup.cancel_prompt("s-3401", None).await,
                Ok(CancelOutcome::Requested)
            ),
            "an unconditional cancel never reports a stale target"
        );
        let named = TurnIdentity {
            generation: 1,
            ordinal: 1,
        };
        assert!(
            matches!(
                sup.cancel_prompt("s-3401", Some(named)).await,
                Ok(CancelOutcome::Stale)
            ),
            "the turn a named cancel would have ended is already over"
        );
        assert!(
            matches!(
                sup.send_prompt("s-3401", "hi", "hi", &[]).await,
                Err(SupervisorError::Acp(AcpError::AgentExited))
            ),
            "a prompt that did not land keeps its typed reason"
        );
    }

    #[tokio::test]
    async fn reset_session_context_resets_then_reasserts_mode_without_clearing_on_failure() {
        let sink = VecSink::new();
        let sup = Supervisor::new(sink.clone());
        let cmds = sup.test_insert_worker_cmd_recording("s-reset").await;

        sup.reset_session_context("s-reset", "/new", None, false)
            .await
            .expect("reset ok");
        assert_eq!(
            cmds.lock().unwrap().clone(),
            vec!["reset_session"],
            "the clear alias drives a reset, not a prompt forward"
        );
        cmds.lock().unwrap().clear();
        sup.reset_session_context("s-reset", "/new", Some("plan"), false)
            .await
            .expect("reset ok");
        let deadline = Instant::now() + Duration::from_secs(2);
        while cmds.lock().unwrap().len() < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            cmds.lock().unwrap().clone(),
            vec!["reset_session", "set_mode"],
            "an explicit persisted mode is re-asserted after the reset"
        );

        sup.test_insert_worker_reset_error(
            "s-reset-busy",
            ResetSessionOutcome::Failed {
                message: "a turn is in flight; stop it before clearing the conversation".into(),
            },
        )
        .await;
        let error = sup
            .reset_session_context("s-reset-busy", "/new", None, false)
            .await
            .expect_err("busy reset must be rejected");
        assert!(
            matches!(
                &error,
                SupervisorError::Acp(AcpError::ResetFailed(message))
                    if message.contains("turn is in flight")
            ),
            "the busy classification must remain visible, got {error:?}"
        );
        assert!(
            !sink
                .frames
                .lock()
                .unwrap()
                .iter()
                .any(|(_, _, event)| matches!(event, Event::SessionCleared)),
            "a rejected reset must not publish SessionCleared"
        );
    }
}
