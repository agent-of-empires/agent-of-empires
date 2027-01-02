//! Supervisor-authored events, each allocated the session's next seq.

use std::borrow::Cow;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tracing::info;

use super::drain::PublicationWait;
use super::sink::{write_ordered_worker, write_worker};
use super::{
    publish_next_persisted, with_publication_seq, BroadcastSink, PromptDisposition,
    PublishedPrompt, SeqMap, Supervisor, WorkerKind,
};
use crate::acp::approvals::ApprovalDecision;
use crate::acp::elicitations::ElicitationOutcome;
use crate::acp::event_sender::{AcpEventData, EventScope};
use crate::acp::event_store::{AttachmentBlob, UnresolvedBackgroundAgentLaunch};
use crate::acp::runner_lifecycle::Lease;
use crate::acp::startup_claim::StartupErrorClaim;
use crate::acp::state::{
    BackgroundAgentStatus, Event, PromptHandoffFailure, StartupCause, SubagentState,
};

/// A prompt to record and route through [`Supervisor::publish_user_prompt_with_attachments`].
#[derive(Default)]
pub struct UserPrompt<'a> {
    pub text: String,
    pub attachments: &'a [AttachmentBlob],
    /// Transcript row id first, then the ids of queued rows folded into the same turn.
    pub prompt_ids: Vec<String>,
    /// A daemon-queued rate-limit continuation rather than text the user just typed,
    /// which the transcript renders no row for (#4040).
    pub synthesized: bool,
    pub origin: crate::daemon::PromptOrigin,
    pub origin_plugin: Option<String>,
    pub origin_session: Option<String>,
    /// The execution a caller already cut the turn with; `None` looks it up.
    pub classified_as: Option<crate::acp::agent_profiles::Execution>,
}

/// The session history a notice belongs to.
pub struct NoticeFence(std::sync::Arc<super::SeqCounter>);

// A notice or summary must not overtake an allocated Retry failure, or
// each other, even when the writer queue is full. Only producers take this
// lock and they release the sequence and owner locks before submission.
fn neutral_history_order<'a>(
    counter: &'a super::SeqCounter,
    _session_id: &str,
) -> std::sync::MutexGuard<'a, ()> {
    #[cfg(any(test, debug_assertions))]
    if super::try_lock_recover(&counter.retry_history).is_none() {
        crate::acp::startup_claim::retry_test_gate::BlockingGate::wait(&format!(
            "{_session_id}#notice_order"
        ));
    }
    super::lock_recover(&counter.retry_history)
}

/// Keep neutral writes contiguous through receipt settlement, including takeover.
#[must_use]
pub struct RetryWindow(Arc<super::SeqCounter>, u64);

impl Drop for RetryWindow {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        _ = self
            .0
            .active_retry
            .compare_exchange(self.1, 0, AcqRel, Acquire);
    }
}

/// The producer-side lease fence. The writer receives only the token, never the lifecycle lock.
pub(super) struct RetryStartupLaunch<'a> {
    pub cancellation: &'a CancellationToken,
    pub pending: &'a dyn Fn() -> bool,
}

pub(super) struct ClaimedStartupReceipt {
    pub seq: u64,
    pub stored: bool,
    pub detail: Option<Box<Event>>,
    pub life: u64,
}

/// Submit and wait on one exact history. Only a launch may retry a confirmed failed
/// startup append, once. Preparation keeps its single attempt with no launch lease.
pub(super) fn publish_startup_receipt(
    sink: &impl BroadcastSink,
    next_seqs: &SeqMap,
    session_id: &str,
    claim: Option<&StartupErrorClaim>,
    event: Cow<'_, Event>,
    detail: Option<Event>,
    launch: Option<RetryStartupLaunch<'_>>,
) -> Option<ClaimedStartupReceipt> {
    #[cfg(any(test, debug_assertions))]
    use crate::acp::startup_claim::retry_test_gate::BlockingGate;
    use std::sync::atomic::Ordering::Acquire;

    super::sink::blocking_io(|| {
        #[cfg(any(test, debug_assertions))]
        BlockingGate::wait(&format!("{session_id}#fetch"));
        let pending = || launch.as_ref().is_none_or(|launch| (launch.pending)());
        if !pending() {
            return None;
        }
        let counter = super::sequence_slot(next_seqs, session_id);
        #[cfg(any(test, debug_assertions))]
        BlockingGate::wait(&format!("{session_id}#counter"));
        let _order = super::lock_recover(&counter.retry_history);
        enum Append {
            Stored(u64),
            RolledBack(u64),
            Uncertain(u64),
        }
        let submit = |event: &Event, mut expected: Option<u64>| loop {
            if !pending() {
                return None;
            }
            let seq = {
                let mut last = super::lock_recover(&counter.next);
                // A failed receipt permits one retry, not overtaking an intervening publisher.
                if counter.retired.load(Acquire) || expected.is_some_and(|seq| seq != *last) {
                    return None;
                }
                let _owned = match claim {
                    Some(claim) => Some(claim.owned()?),
                    None => None,
                };
                #[cfg(any(test, debug_assertions))]
                BlockingGate::wait(&format!("{session_id}#allocate"));
                if launch.is_some() {
                    *last // The writer spends the proposed successor only on commit.
                } else {
                    counter.allocate(&mut last)
                }
            };
            #[cfg(any(test, debug_assertions))]
            BlockingGate::wait(&format!("{session_id}#queue"));
            if !pending() {
                return None;
            }
            match sink
                .queue_startup_receipt(
                    session_id,
                    seq,
                    event.clone(),
                    Arc::clone(&counter),
                    claim.cloned(),
                    launch.as_ref().map(|launch| launch.cancellation.clone()),
                )
                .startup_result()
            {
                Ok(receipt) => {
                    return receipt.map(|(seq, stored)| {
                        if stored {
                            Append::Stored(seq)
                        } else {
                            Append::RolledBack(seq)
                        }
                    })
                }
                Err(super::sink::StartupFailure::Busy) => {
                    #[cfg(any(test, debug_assertions))]
                    BlockingGate::wait(&format!("{session_id}#allocator_busy"));
                    expected = Some(seq);
                }
                Err(super::sink::StartupFailure::Uncertain) => return Some(Append::Uncertain(seq)),
            }
        };
        // Detail is optional. The primary checks its own claim, lease and counter.
        let acknowledged = detail.and_then(|detail| match submit(&detail, None) {
            Some(Append::Stored(seq)) => Some((seq, Box::new(detail))),
            _ => None,
        });
        let expected = acknowledged.as_ref().map(|(seq, _)| *seq);
        let receipt = match submit(&event, expected)? {
            Append::RolledBack(seq) if launch.is_some() => submit(&event, Some(seq))?,
            receipt => receipt,
        };
        let (seq, stored) = match receipt {
            Append::Stored(seq) => (seq, true),
            Append::RolledBack(seq) | Append::Uncertain(seq) => (seq, false),
        };
        Some(ClaimedStartupReceipt {
            seq,
            stored,
            detail: acknowledged.map(|(_, detail)| detail),
            life: counter.life,
        })
    })
}

impl<S: BroadcastSink> Supervisor<S> {
    pub fn begin_retry_window(&self, id: &str, attempt: u64) -> RetryWindow {
        let counter = super::sequence_slot(&self.next_seqs, id);
        counter
            .active_retry
            .store(attempt, std::sync::atomic::Ordering::Release);
        RetryWindow(counter, attempt)
    }

    pub(super) fn publish_next(&self, session_id: &str, event: Event) -> u64 {
        publish_next_persisted(
            self.sink.as_ref(),
            &self.next_seqs,
            session_id,
            AcpEventData::from_host(event),
        )
        .0
    }

    /// Taken before slow work, so a notice about it is refused once the session is purged.
    pub fn notice_fence(&self, session_id: &str) -> NoticeFence {
        NoticeFence(super::sequence_slot(&self.next_seqs, session_id))
    }

    /// Wait for a notice whose sequence may be visible before it reaches the
    /// queue. Call outside the row, sequence and Retry owner locks.
    pub fn wait_for_retry_history(&self, session_id: &str) {
        let counter = super::sequence_slot(&self.next_seqs, session_id);
        super::sink::blocking_io(|| {
            #[cfg(any(test, debug_assertions))]
            if super::try_lock_recover(&counter.retry_history).is_none() {
                crate::acp::startup_claim::retry_test_gate::BlockingGate::wait(&format!(
                    "{session_id}#notice_replay"
                ));
            }
            drop(super::lock_recover(&counter.retry_history));
        });
    }

    /// Writer-confirmed neutral append failures in this history, in sequence order.
    pub fn retry_history_failed_neutral_writes(
        &self,
        session_id: &str,
        after: u64,
        through: u64,
    ) -> Vec<u64> {
        let counter = super::sequence_slot(&self.next_seqs, session_id);
        let failures = super::lock_recover(&counter.failed_neutral_writes);
        failures
            .iter()
            .copied()
            .filter(|&seq| after < seq && seq <= through)
            .collect()
    }

    /// False when the notice could not be stored.
    pub fn publish_notice(
        &self,
        fence: &NoticeFence,
        session_id: &str,
        severity: &str,
        title: &str,
        detail: &str,
    ) -> bool {
        let event = Event::SessionNotice {
            severity: severity.into(),
            title: title.into(),
            description: Some(detail.into()),
            key: None,
        };
        let counter = &fence.0;
        super::sink::blocking_io(|| {
            let _order = neutral_history_order(counter, session_id);
            if counter
                .active_retry
                .load(std::sync::atomic::Ordering::Acquire)
                != 0
            {
                return self
                    .sink
                    .queue_summary_in_life(session_id, Arc::clone(counter), event)
                    .wait();
            }
            let mut last = super::lock_recover(&counter.next);
            if counter.retired.load(std::sync::atomic::Ordering::Acquire) {
                return None;
            }
            let seq = counter.allocate(&mut last);
            drop(last);
            #[cfg(any(test, debug_assertions))]
            crate::acp::startup_claim::retry_test_gate::BlockingGate::wait(&format!(
                "{session_id}#notice_reserved"
            ));
            self.sink
                .queue_persisted_in_life(session_id, seq, event, Arc::clone(counter))
                .wait()
        })
        .is_some_and(|(_, stored)| stored)
    }

    /// Publish an `AgentStartupError` for a session whose worker never came online.
    pub fn publish_startup_error(&self, session_id: &str, message: String) {
        self.publish_startup_error_with_cause(session_id, message, None);
    }

    /// Returns false for a stale refusal, and an error when persistence must be retried.
    pub async fn try_publish_control_refusal(
        &self,
        session_id: &str,
        scope: &crate::acp::state::NativeObservationScope,
        refusal: crate::process::worker_registry::ControlAdmissionRefusal,
        originating_epoch: Option<u64>,
        slot_epoch: u64,
        registry_observed: bool,
    ) -> Result<bool, super::SupervisorError> {
        use super::SupervisorError;
        use crate::acp::runner_lifecycle::WorkerPhase;

        let workers = Arc::clone(&self.workers);
        let lifecycle = Arc::clone(&self.lifecycle);
        let next_seqs = Arc::clone(&self.next_seqs);
        let sink = Arc::clone(&self.sink);
        let session_id = session_id.to_owned();
        let scope = scope.clone();
        write_worker(
            self.sink.as_ref(),
            move || {
                let workers = workers
                    .try_lock()
                    .map_err(|_| SupervisorError::RegistryBusy)?;
                if workers.contains_key(&session_id) {
                    return Ok(false);
                }
                let lifecycle =
                    super::try_lock_recover(&lifecycle).ok_or(SupervisorError::RegistryBusy)?;
                let current = lifecycle.current_lease(&session_id);
                if lifecycle.slot_epoch(&session_id) != slot_epoch
                    || current
                        .as_ref()
                        .is_some_and(|lease| lease.cancellation().is_cancelled())
                {
                    return Ok(false);
                }
                let epoch = match lifecycle.phase(&session_id) {
                    WorkerPhase::Absent if current.is_none() => None,
                    WorkerPhase::Resuming => {
                        let Some(lease) = current.filter(|lease| {
                            originating_epoch == Some(lease.epoch())
                                && lease.spawned_runner() == refusal.owner
                                && lease
                                    .native_scope()
                                    .ok()
                                    .flatten()
                                    .is_some_and(|native| native.context == scope.context)
                        }) else {
                            return Ok(false);
                        };
                        Some(lease.epoch())
                    }
                    _ => return Ok(false),
                };
                let _native = match scope.fence.try_lock_observation_matching(|_| true) {
                    Ok(Some(guard)) => guard,
                    Ok(None) => return Err(SupervisorError::RegistryBusy),
                    Err(_) => return Ok(false),
                };
                let registry = crate::process::worker_registry::try_registry_lock(&session_id)
                    .map_err(|_| SupervisorError::NativeStoreUnavailable)?
                    .ok_or(SupervisorError::RegistryBusy)?;
                if registry
                    .stop()
                    .map_err(|_| SupervisorError::NativeStoreUnavailable)?
                    .is_some()
                {
                    return Ok(false);
                }
                let applies = if registry_observed {
                    registry.control_admission().err() == Some(refusal)
                } else {
                    registry.refusal_still_applies(&refusal)
                };
                if !applies {
                    return Ok(false);
                }
                let observed = refusal.observation();
                let subject = crate::acp::state::NativeEventSubject {
                    context: scope.context,
                    owner: refusal.owner,
                    kind: crate::acp::state::NativeSubjectEvent::AdmissionRefusal(refusal),
                };
                let event = Event::AcpConnectionUnavailable {
                    source: observed.source,
                    cause: observed.cause,
                    phase: observed.phase,
                    native_subject: Some(subject),
                };
                let mut data = AcpEventData::from_history(event);
                data.metadata.scope = EventScope::SessionCurrent;
                data.metadata.availability_denial = true;
                let seq = with_publication_seq(&next_seqs, &session_id, |seq| seq);
                drop(lifecycle);
                drop(workers);
                let persisted = match epoch {
                    Some(epoch) => {
                        sink.publish_replay_from_worker(
                            &session_id,
                            seq,
                            &data,
                            epoch,
                            Some(subject),
                            None,
                        )
                        .1
                    }
                    None => sink.publish_persisted(&session_id, seq, &data),
                };
                if persisted {
                    Ok(true)
                } else {
                    Err(SupervisorError::NativeStoreUnavailable)
                }
            },
            #[cfg(any(test, debug_assertions))]
            None,
        )
        .await
        .map_err(|_| SupervisorError::NativeStoreUnavailable)?
    }

    pub(super) async fn publish_initial_stopped(
        &self,
        session_id: &str,
        original: std::sync::Weak<crate::acp::acp_client::AcpClient>,
        epoch: u64,
        intent: uuid::Uuid,
        prompt_seq: u64,
    ) -> Result<(), super::SupervisorError> {
        let session_id: Arc<str> = session_id.into();
        loop {
            let workers = Arc::clone(&self.workers);
            let lifecycle = Arc::clone(&self.lifecycle);
            let next_seqs = Arc::clone(&self.next_seqs);
            let sink = Arc::clone(&self.sink);
            let id = Arc::clone(&session_id);
            let original = original.clone();
            let Ok(result) = write_worker(
                self.sink.as_ref(),
                move || {
                    let workers = workers
                        .try_lock()
                        .map_err(|_| PublicationWait::Workers(Arc::clone(&workers)))?;
                    let Some(handle) = workers.get(id.as_ref()) else {
                        return Ok(Err(super::SupervisorError::Superseded(id.to_string())));
                    };
                    let Some(client) = original
                        .upgrade()
                        .filter(|client| Arc::ptr_eq(client, &handle.client))
                    else {
                        return Ok(Err(super::SupervisorError::Superseded(id.to_string())));
                    };
                    let lifecycle = super::try_lock_recover(&lifecycle)
                        .ok_or_else(|| PublicationWait::Lifecycle(Arc::clone(&lifecycle)))?;
                    if lifecycle.phase(&id) != crate::acp::runner_lifecycle::WorkerPhase::Running
                        || lifecycle.current_lease(&id).as_ref() != Some(&handle.lease)
                        || handle.lease.epoch() != epoch
                        || handle.lease.cancellation().is_cancelled()
                    {
                        return Ok(Err(super::SupervisorError::Superseded(id.to_string())));
                    }
                    let scope = match handle.lease.native_scope() {
                        Ok(Some(scope)) => scope,
                        _ => return Ok(Err(super::SupervisorError::NativeStoreUnavailable)),
                    };
                    let _native = match scope.fence.try_lock_observation_matching(|row| {
                        row.status != crate::session::Status::Stopped
                            && row.archived_at.is_none()
                            && row.trashed_at.is_none()
                            && row.terminal_handoff.is_none()
                            && scope
                                .choice
                                .as_ref()
                                .is_some_and(|choice| choice.matches(row))
                    }) {
                        Ok(Some(guard)) => guard,
                        Ok(None) => {
                            return Err(PublicationWait::Observation(Arc::clone(&scope.fence)))
                        }
                        Err(_) => return Ok(Err(super::SupervisorError::NativeStoreUnavailable)),
                    };
                    match client.try_take_cancelled_initial_prompt(intent, prompt_seq) {
                        Some(true) => {}
                        Some(false) => {
                            return Ok(Err(super::SupervisorError::Superseded(id.to_string())));
                        }
                        None => return Err(PublicationWait::InitialPrompt(client)),
                    }
                    let data = AcpEventData::from_host(Event::Stopped {
                        reason: "user_stopped".into(),
                        initiator: None,
                    });
                    let seq = with_publication_seq(&next_seqs, &id, |seq| seq);
                    drop(lifecycle);
                    drop(workers);
                    Ok(if sink.publish_persisted(&id, seq, &data) {
                        Ok(())
                    } else {
                        Err(super::SupervisorError::NativeStoreUnavailable)
                    })
                },
                #[cfg(any(test, debug_assertions))]
                None,
            )
            .await
            else {
                return Err(super::SupervisorError::ControlStateUnavailable);
            };
            match result {
                Ok(result) => return result,
                Err(wait) => {
                    if !wait
                        .settled(
                            #[cfg(any(test, debug_assertions))]
                            None,
                        )
                        .await
                    {
                        return Err(super::SupervisorError::NativeStoreUnavailable);
                    }
                }
            }
        }
    }

    /// As [`Self::publish_startup_error`], naming the cause for clients that act on it.
    pub fn publish_startup_error_with_cause(
        &self,
        session_id: &str,
        message: String,
        cause: Option<StartupCause>,
    ) {
        self.publish_launch_error(session_id, message, cause, false);
    }

    /// `scheduled_wake` marks a launch that ran only to deliver a due scheduled prompt.
    pub fn publish_launch_error(
        &self,
        session_id: &str,
        message: String,
        cause: Option<StartupCause>,
        scheduled_wake: bool,
    ) {
        self.publish_next(
            session_id,
            Event::AgentStartupError {
                message,
                cause,
                scheduled_wake,
                native_subject: None,
            },
        );
    }

    /// Report a failure in Retry preparation, before a launch lease exists.
    pub fn publish_startup_error_for(
        &self,
        session_id: &str,
        message: String,
        cause: Option<StartupCause>,
        claim: StartupErrorClaim,
    ) -> Option<(u64, bool)> {
        publish_startup_receipt(
            self.sink.as_ref(),
            &self.next_seqs,
            session_id,
            Some(&claim),
            Cow::Owned(Event::AgentStartupError {
                message,
                cause,
                scheduled_wake: false,
                native_subject: None,
            }),
            None,
            None,
        )
        .map(|receipt| (receipt.seq, receipt.stored))
    }

    /// The startup error of a launch held for the sandbox login: the instruction, and the
    /// `command` and `profile` the recovery needs, as the 409 body carries them.
    pub fn publish_login_required(
        &self,
        session_id: &str,
        blocked: &crate::session::SandboxLoginRequired,
    ) {
        self.publish_startup_error_with_cause(
            session_id,
            blocked.to_string(),
            Some(blocked.startup_cause()),
        );
    }

    /// Returns whether the event was stored.
    pub fn publish_prompt_handoff_failed(
        &self,
        session_id: &str,
        row_id: String,
        failure: PromptHandoffFailure,
    ) -> bool {
        let counter = super::sequence_slot(&self.next_seqs, session_id);
        super::sink::blocking_io(|| {
            let _order = neutral_history_order(&counter, session_id);
            self.sink
                .queue_summary_in_life(
                    session_id,
                    Arc::clone(&counter),
                    Event::PromptHandoffFailed { row_id, failure },
                )
                .wait()
                .is_some_and(|(_, stored)| stored)
        })
    }

    /// Publish `Stopped { reason }` only if `expected_seq` is still the
    /// session's latest seq, so a repair decided from the log cannot land
    /// after something newer.
    pub fn publish_stopped_if_seq(
        &self,
        session_id: &str,
        reason: &str,
        expected_seq: u64,
    ) -> bool {
        self.publish_if_seq(
            session_id,
            &Event::Stopped {
                reason: reason.to_string(),
                initiator: None,
            },
            expected_seq,
        )
    }

    /// Publish any event conditionally, reporting success only after it is stored.
    pub fn publish_if_seq(&self, session_id: &str, event: &Event, expected_seq: u64) -> bool {
        self.sink
            .queue_persisted(
                session_id,
                Arc::clone(&self.next_seqs),
                AcpEventData::from_host(event.clone()),
                Some(expected_seq),
            )
            .wait()
            .is_some_and(|(_, stored)| stored)
    }

    pub async fn publish_repaired_stop_if_seq(
        &self,
        session_id: &str,
        reason: &str,
        expected_seq: u64,
        observed: Option<(&Lease, u64)>,
    ) -> bool {
        let data = AcpEventData::from_host(Event::Stopped {
            reason: reason.into(),
            initiator: None,
        });
        self.publish_repair_if_seq(session_id, data, expected_seq, observed, false)
            .await
    }

    pub async fn publish_repaired_rate_limit_if_seq(
        &self,
        session_id: &str,
        info: crate::acp::state::RateLimitInfo,
        identity: Option<Arc<crate::acp::event_sender::NativeAutonomousIdentity>>,
        expected_seq: u64,
        observed: Option<(&Lease, u64)>,
    ) -> bool {
        let mut data = AcpEventData::from_host(Event::RateLimit { info });
        if let Some(identity) = identity {
            data.metadata.autonomous_rate_limit = Some(identity);
        } else {
            data.metadata.legacy_idle_quota =
                Some(crate::acp::event_sender::LegacyIdleQuota::HostPark);
        }
        self.publish_repair_if_seq(session_id, data, expected_seq, observed, observed.is_none())
            .await
    }

    async fn publish_repair_if_seq(
        &self,
        session_id: &str,
        data: AcpEventData,
        expected_seq: u64,
        observed: Option<(&Lease, u64)>,
        close_workerless_turn: bool,
    ) -> bool {
        let lifecycle = Arc::clone(&self.lifecycle);
        let seqs = Arc::clone(&self.next_seqs);
        let sink = Arc::clone(&self.sink);
        let session_id = session_id.to_owned();
        let observed = observed.map(|(lease, admissions)| (lease.clone(), admissions));
        let attempt = move || {
            let Some(lifecycle) = super::try_lock_recover(&lifecycle) else {
                return false;
            };
            let owns_repair = match &observed {
                Some((lease, _)) => lifecycle
                    .running(&session_id)
                    .is_some_and(|(current, _)| current == *lease),
                None => lifecycle.current_lease(&session_id).is_none(),
            };
            if !owns_repair {
                return false;
            }
            let slot = super::sequence_slot(&seqs, &session_id);
            let Some(mut current) = super::try_lock_recover(&slot.next) else {
                return false;
            };
            if slot.retired.load(std::sync::atomic::Ordering::Acquire)
                || *current != expected_seq
                || observed.as_ref().is_some_and(|(lease, admissions)| {
                    lease.has_unsettled_admission()
                        || lease.admissions() != *admissions
                        || lease.retirement().publication_pending()
                })
            {
                return false;
            }
            let seq = slot.allocate(&mut current);
            // With no worker to close the park, reserve its terminal under the same fence.
            let terminal = close_workerless_turn.then(|| slot.allocate(&mut current));
            drop(current);
            drop(lifecycle);
            sink.publish_persisted(&session_id, seq, &data)
                && terminal.is_none_or(|seq| {
                    sink.publish_persisted(
                        &session_id,
                        seq,
                        &AcpEventData::from_host(Event::Stopped {
                            reason: "rate_limited".into(),
                            initiator: None,
                        }),
                    )
                })
        };
        if close_workerless_turn {
            write_ordered_worker(self.sink.as_ref(), attempt)
                .await
                .unwrap_or(false)
        } else {
            write_worker(
                self.sink.as_ref(),
                attempt,
                #[cfg(any(test, debug_assertions))]
                None,
            )
            .await
            .unwrap_or(false)
        }
    }

    pub fn publish_agent_switched(
        &self,
        session_id: &str,
        from: String,
        to: String,
        reason: String,
    ) -> u64 {
        self.publish_next(session_id, Event::AgentSwitched { from, to, reason })
    }

    /// Record a prompt the daemon withheld, so the transcript offers it again.
    /// True only once the rejection is stored. Copies of `attachments` are stored under
    /// fresh ids and the rejection's seq, so each rejection owns what its Retry reloads.
    pub fn publish_prompt_rejected(
        &self,
        session_id: &str,
        reason: &str,
        text: String,
        attachments: &[AttachmentBlob],
    ) -> bool {
        let attachments: &[AttachmentBlob] = &attachments
            .iter()
            .map(|blob| AttachmentBlob {
                id: uuid::Uuid::new_v4().to_string(),
                ..blob.clone()
            })
            .collect::<Vec<_>>();
        let event = Event::PromptRejected {
            reason: reason.to_string(),
            text,
            attachments: attachments.iter().map(AttachmentBlob::to_ref).collect(),
        };
        let Some((seq, stored)) = self
            .sink
            .queue_prompt(
                session_id,
                Arc::clone(&self.next_seqs),
                attachments,
                AcpEventData::from_host(event),
            )
            .wait()
        else {
            return false;
        };
        if !stored {
            self.sink.delete_attachments_for_seq(session_id, seq);
        }
        stored
    }

    pub fn publish_conversation_summary(
        &self,
        session_id: &str,
        text: String,
        summarized_until_seq: u64,
    ) {
        let counter = super::sequence_slot(&self.next_seqs, session_id);
        super::sink::blocking_io(|| {
            let _order = neutral_history_order(&counter, session_id);
            #[cfg(any(test, debug_assertions))]
            crate::acp::startup_claim::retry_test_gate::BlockingGate::wait(&format!(
                "{session_id}#summary_before_submit"
            ));
            // The producer lock and the writer must refer to the same history.
            let summary = Event::ConversationSummary {
                text,
                summarized_until_seq,
            };
            let _ = self
                .sink
                .queue_summary_in_life(session_id, Arc::clone(&counter), summary)
                .wait();
        });
    }

    /// `resets_at` is when the resume fired, not necessarily a reset the agent reported.
    pub fn publish_rate_limit_auto_resumed(
        &self,
        session_id: &str,
        resets_at: crate::time::Timestamp,
        manual: bool,
    ) -> Result<u64, super::SupervisorError> {
        let (seq, stored) = publish_next_persisted(
            self.sink.as_ref(),
            &self.next_seqs,
            session_id,
            AcpEventData::from_host(Event::RateLimitAutoResumed { resets_at, manual }),
        );
        stored
            .then_some(seq)
            .ok_or(super::SupervisorError::NativeStoreUnavailable)
    }

    /// Refuse a deferred release if its checked event frontier changed.
    pub fn publish_rate_limit_auto_resumed_if_seq(
        &self,
        session_id: &str,
        resets_at: crate::time::Timestamp,
        expected_seq: u64,
    ) -> Result<(), super::SupervisorError> {
        match self
            .sink
            .queue_persisted(
                session_id,
                Arc::clone(&self.next_seqs),
                AcpEventData::from_host(Event::RateLimitAutoResumed {
                    resets_at,
                    manual: true,
                }),
                Some(expected_seq),
            )
            .wait()
        {
            Some((_, true)) => Ok(()),
            Some((_, false)) => Err(super::SupervisorError::NativeStoreUnavailable),
            None => Err(super::SupervisorError::SpawnCancelled(
                session_id.to_owned(),
            )),
        }
    }

    /// Close a turn that was in flight when the previous daemon died.
    pub fn synthesize_stopped_for_orphan(&self, session_id: &str, reason: &str) {
        let seq = self.publish_next(
            session_id,
            Event::Stopped {
                reason: reason.to_string(),
                initiator: None,
            },
        );
        info!(
            target: "acp.supervisor",
            session = %session_id,
            seq,
            %reason,
            "publishing synthetic Stopped for orphaned in-flight turn"
        );
    }

    pub async fn publish_user_prompt(&self, session_id: &str, text: String) -> PromptDisposition {
        self.publish_user_prompt_with_attachments(
            session_id,
            UserPrompt {
                text,
                ..Default::default()
            },
        )
        .await
        .disposition
    }

    /// Record a `UserPromptSent` (attachments stored as blobs keyed to its seq)
    /// and decide how the caller routes the text. See [`UserPrompt`] for the fields.
    pub async fn publish_user_prompt_with_attachments(
        &self,
        session_id: &str,
        prompt: UserPrompt<'_>,
    ) -> PublishedPrompt {
        let UserPrompt {
            text,
            attachments,
            prompt_ids,
            synthesized,
            origin,
            origin_plugin,
            origin_session,
            classified_as,
        } = prompt;
        // Before any await or store, so an idle stop cannot claim the worker in between.
        let _admission = super::lock_recover(&self.lifecycle).note_admission(session_id);
        let execution = match classified_as {
            Some(execution) => execution,
            None => self.execution_for_session(session_id, &text).await,
        };
        let is_clear = execution.is_clear_command(&text);
        let disposition = if execution.drives_reset(&text) {
            PromptDisposition::ResetContext
        } else {
            PromptDisposition::Forward
        };
        let unrecorded = PublishedPrompt {
            disposition,
            seq: None,
            last_seq: None,
        };
        // The first id owns the row; queue drains preserve every folded submission id.
        let mut prompt_ids = prompt_ids.into_iter();
        let event = Event::UserPromptSent {
            text,
            attachments: attachments.iter().map(AttachmentBlob::to_ref).collect(),
            prompt_id: prompt_ids.next(),
            merged_prompt_ids: prompt_ids.collect(),
            synthesized,
            origin_plugin,
            origin_session,
            origin,
        };
        let Some((seq, persisted)) = self
            .sink
            .queue_prompt(
                session_id,
                Arc::clone(&self.next_seqs),
                attachments,
                AcpEventData::from_host(event),
            )
            .wait()
        else {
            return unrecorded;
        };
        if !persisted {
            self.sink.delete_attachments_for_seq(session_id, seq);
            #[cfg(any(test, debug_assertions))]
            self.pass_prompt_publish_gate().await;
            return unrecorded;
        }
        let last_seq = if is_clear && disposition == PromptDisposition::Forward {
            self.publish_next(session_id, Event::SessionCleared)
        } else {
            seq
        };
        #[cfg(any(test, debug_assertions))]
        self.pass_prompt_publish_gate().await;
        PublishedPrompt {
            disposition,
            seq: Some(seq),
            last_seq: Some(last_seq),
        }
    }

    /// Publish a "Send diff comments" submission; never treated as a clear command.
    /// Returns whether the event was journaled.
    pub async fn publish_user_diff_comments_prompt(
        &self,
        session_id: &str,
        intro: String,
        outro: String,
        is_multi_repo: bool,
        comments: Vec<crate::acp::state::DiffComment>,
        assembled_markdown: String,
    ) -> bool {
        let _admission = super::lock_recover(&self.lifecycle).note_admission(session_id);
        let journaled = super::publish_next_persisted(
            self.sink.as_ref(),
            &self.next_seqs,
            session_id,
            AcpEventData::from_host(Event::UserDiffCommentsPrompt {
                intro,
                outro,
                is_multi_repo,
                comments,
                assembled_markdown,
            }),
        )
        .1;
        #[cfg(any(test, debug_assertions))]
        self.pass_prompt_publish_gate().await;
        journaled
    }

    /// The execution of the session's agent, read from its worker or registry record. A session
    /// with neither predates the key and runs `claude`.
    pub async fn execution_for_session(
        &self,
        session_id: &str,
        text: &str,
    ) -> crate::acp::agent_profiles::Execution {
        use crate::acp::agent_profiles::{could_be_declared_alias, resolve};
        if let Some(pinned) = self.pinned(session_id).await {
            if !could_be_declared_alias(text) {
                return pinned.execution;
            }
            return match self.worker_agent(session_id).await {
                Some((_, profile, cwd)) => {
                    pinned
                        .live(&profile.unwrap_or_default(), &cwd)
                        .await
                        .execution
                }
                None => pinned.execution,
            };
        }
        let Some((agent_key, source_profile, cwd)) = self.worker_agent(session_id).await else {
            return resolve("claude").execution.clone();
        };
        // Only a slash command can match an alias, so other prompts skip the configuration read.
        if !crate::acp::agent_profiles::could_be_declared_alias(text) {
            return resolve(&agent_key).execution.clone();
        }
        super::SessionAgent::Worker(agent_key)
            .classify(&source_profile.unwrap_or_default(), &cwd)
            .await
            .execution
    }

    /// The registry key, source profile and cwd of the session's live runner, else of its
    /// registry record while that record's runner is alive. A dead runner's record says
    /// nothing about the agent the next spawn runs.
    async fn worker_agent(
        &self,
        session_id: &str,
    ) -> Option<(String, Option<String>, std::path::PathBuf)> {
        if let Some(handle) = self.workers.lock().await.get(session_id) {
            if let WorkerKind::Runner { spawn_config } = &handle.kind {
                return Some((
                    spawn_config.agent_key.clone(),
                    spawn_config.source_profile.clone(),
                    spawn_config.cwd.clone(),
                ));
            }
        }
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || live_record_agent(&session_id))
            .await
            .ok()
            .flatten()
            .map(|record| (record.agent_key, record.source_profile, record.cwd))
    }

    /// The agent and execution the session's runner was pinned with: the installed worker's,
    /// else that of a live runner not reattached yet, read from its record.
    pub async fn pinned(&self, session_id: &str) -> Option<super::Classified> {
        if let Some(handle) = self.workers.lock().await.get(session_id) {
            return handle.pinned.clone();
        }
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || {
            live_record_agent(&session_id).map(|record| super::launch::record_pin(&record))
        })
        .await
        .ok()
        .flatten()
    }

    /// [`Self::pinned`] for each of `session_ids` that has one.
    pub async fn pinned_executions(
        &self,
        session_ids: Vec<String>,
    ) -> std::collections::HashMap<String, super::Classified> {
        let mut pins = std::collections::HashMap::new();
        let mut unresolved = Vec::new();
        {
            let workers = self.workers.lock().await;
            for id in session_ids {
                match workers.get(&id) {
                    Some(handle) => {
                        if let Some(pin) = &handle.pinned {
                            pins.insert(id, pin.clone());
                        }
                    }
                    None => unresolved.push(id),
                }
            }
        }
        let recorded = tokio::task::spawn_blocking(move || {
            unresolved
                .into_iter()
                .filter_map(|id| {
                    let record = live_record_agent(&id)?;
                    Some((id, super::launch::record_pin(&record)))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        pins.extend(recorded);
        pins
    }

    /// The session's worker agent key; see `Self::worker_agent`.
    pub async fn worker_agent_key(&self, session_id: &str) -> Option<String> {
        #[cfg(any(test, debug_assertions))]
        let gate = self.agent_key_gate.lock().unwrap().take();
        #[cfg(any(test, debug_assertions))]
        if let Some(gate) = &gate {
            gate.before_read.wait().await;
            gate.before_read.wait().await;
        }
        let key = self.worker_agent(session_id).await.map(|(key, ..)| key);
        #[cfg(any(test, debug_assertions))]
        if let Some(gate) = gate {
            gate.after_read.wait().await;
            gate.after_read.wait().await;
        }
        key
    }

    /// Bind identity validation to the client that will receive the classified turn.
    /// Also returns the execution the receiving worker was pinned with, read with its client.
    pub async fn classified_receiver(
        &self,
        session_id: &str,
    ) -> Option<(
        std::sync::Arc<crate::acp::acp_client::AcpClient>,
        String,
        u64,
        Option<crate::acp::agent_profiles::Execution>,
    )> {
        let (client, epoch, pinned) = {
            let workers = self.workers.lock().await;
            let handle = workers.get(session_id)?;
            (
                std::sync::Arc::clone(&handle.client),
                handle.launch_epoch,
                handle.pinned.as_ref().map(|pin| pin.execution.clone()),
            )
        };
        let agent = self.worker_agent_key(session_id).await?;
        self.classified_receiver_is_ready(session_id, epoch)
            .await
            .then_some((client, agent, epoch, pinned))
    }

    pub async fn classified_receiver_is_ready(&self, session_id: &str, epoch: u64) -> bool {
        let context_pending =
            super::lock_recover(&self.pending_context_resets).contains(session_id);
        !crate::process::worker_registry::stop_requested(session_id)
            && !context_pending
            && self.is_current_launch(session_id, epoch).await
    }

    /// [`Self::worker_agent_key`] for each of `session_ids` that has one, under one workers lock,
    /// reading registry records off the runtime.
    pub async fn worker_agent_keys(
        &self,
        session_ids: Vec<String>,
    ) -> std::collections::HashMap<String, String> {
        let mut keys = std::collections::HashMap::new();
        let mut unresolved = Vec::new();
        {
            let workers = self.workers.lock().await;
            for id in session_ids {
                match workers.get(&id).map(|handle| &handle.kind) {
                    Some(WorkerKind::Runner { spawn_config }) => {
                        keys.insert(id, spawn_config.agent_key.clone());
                    }
                    _ => unresolved.push(id),
                }
            }
        }
        let recorded = tokio::task::spawn_blocking(move || {
            unresolved
                .into_iter()
                .filter_map(|id| live_record_agent(&id).map(|record| (id, record.agent_key)))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        keys.extend(recorded);
        keys
    }

    pub(super) fn cancel_orphaned_requests(&self, session_id: &str) {
        cancel_orphaned_requests_on(&*self.sink, &self.next_seqs, session_id);
    }

    /// Detach background sub-agents the previous daemon left outstanding.
    /// See [`detach_orphaned_background_agents_on`].
    pub(super) fn detach_orphaned_background_agents(&self, session_id: &str) {
        detach_orphaned_background_agents_on(
            &*self.sink,
            &self.next_seqs,
            session_id,
            WORKER_REPLACED_DETACH_WARNING,
        );
    }
}

/// Why `spawn` and the drain respawn path detach: both install a fresh worker
/// over the one whose tailer died.
pub(super) const WORKER_REPLACED_DETACH_WARNING: &str =
    "the worker that was tracking this sub-agent was replaced; tracking stopped";

/// Detach background sub-agents left running by a dead worker: its tailer died
/// with it, so nothing will ever report their outcome and the panel would show
/// them running forever (#4001). `warning` is caller-supplied because the
/// sites differ in why tracking stopped. `attach` instead resumes what it can;
/// see [`collect_resumable_background_agent_launches`].
pub(super) fn detach_orphaned_background_agents_on<S: BroadcastSink>(
    sink: &S,
    next_seqs: &Arc<SeqMap>,
    session_id: &str,
    warning: &str,
) {
    complete_stopped_worker_work(sink, next_seqs, session_id, Some(warning));
}

/// A detached runner can keep its monitors for the next attach.
pub(super) fn complete_disconnected_worker_work<S: BroadcastSink>(
    sink: &S,
    next_seqs: &Arc<SeqMap>,
    session_id: &str,
    warning: &str,
) -> bool {
    complete_worker_work(sink, next_seqs, session_id, Some(warning), true)
}

/// End tracking with the original allocation, without claiming a Native outcome.
pub(super) fn complete_stopped_worker_work<S: BroadcastSink>(
    sink: &S,
    next_seqs: &Arc<SeqMap>,
    session_id: &str,
    warning: Option<&str>,
) -> bool {
    complete_worker_work(sink, next_seqs, session_id, warning, false)
}

fn complete_worker_work<S: BroadcastSink>(
    sink: &S,
    next_seqs: &Arc<SeqMap>,
    session_id: &str,
    warning: Option<&str>,
    keep_monitors: bool,
) -> bool {
    let finish_task = |task_id, allocation| {
        publish_tracking_end(
            sink,
            next_seqs,
            session_id,
            Event::BackgroundTaskFinished {
                task_id,
                // Tracking ended; this does not prove the process died.
                status: Some(crate::acp::state::BackgroundTaskStatus::Stopped),
                exit_code: None,
                ended_at: Some(crate::time::Timestamp::now()),
            },
            allocation,
        )
    };
    let finish_agent = |agent_id, allocation| {
        publish_background_agent_detached(
            sink, next_seqs, session_id, agent_id, warning, allocation,
        )
    };
    let finish_launch = |task: crate::acp::state::BackgroundTaskLaunch| {
        (keep_monitors && task.monitor.is_some())
            || finish_task(
                task.task_id,
                task.witness.as_ref().map(|witness| witness.allocation),
            )
    };
    if let Some(store) = sink.establishment_store() {
        let (Ok(tasks), Ok(agents)) = (
            store.unresolved_background_task_launches(session_id),
            store.unresolved_background_agent_tracking_launches(session_id),
        ) else {
            return false;
        };
        if !tasks.into_iter().all(finish_launch) {
            return false;
        }
        for agent in agents {
            if !finish_agent(
                agent.agent_id,
                agent.witness.as_ref().map(|witness| witness.allocation),
            ) {
                return false;
            }
        }
    } else {
        let task_ids = sink.unresolved_background_task_ids(session_id);
        if keep_monitors && !task_ids.is_empty() {
            let Ok(tasks) = sink.unresolved_background_task_launches(session_id) else {
                return false;
            };
            if !tasks.into_iter().all(finish_launch) {
                return false;
            }
        } else if !task_ids
            .into_iter()
            .all(|task_id| finish_task(task_id, None))
        {
            return false;
        }
        for agent_id in sink.unresolved_background_agent_ids(session_id) {
            if !finish_agent(agent_id, None) {
                return false;
            }
        }
    }
    for run_id in sink.unresolved_workflow_run_ids(session_id) {
        if !publish_next_persisted(
            sink,
            next_seqs,
            session_id,
            AcpEventData::from_host(Event::WorkflowRunFinished { run_id }),
        )
        .1
        {
            return false;
        }
    }
    for event in cancelled_open_subagents(sink, session_id) {
        if !publish_next_persisted(sink, next_seqs, session_id, AcpEventData::from_host(event)).1 {
            return false;
        }
    }
    true
}

/// A dead worker's working subagents will never report their idle, so each
/// closes as cancelled.
pub(super) fn cancelled_open_subagents<S: BroadcastSink>(sink: &S, session_id: &str) -> Vec<Event> {
    sink.open_subagents(session_id)
        .into_iter()
        .map(|mut subagent| {
            subagent.state = SubagentState::Idle;
            subagent.stop_reason = Some("cancelled".into());
            Event::SubagentUpdated {
                subagent,
                at: crate::time::Timestamp::now(),
            }
        })
        .collect()
}

fn publish_background_agent_detached<S: BroadcastSink>(
    sink: &S,
    next_seqs: &Arc<SeqMap>,
    session_id: &str,
    agent_id: String,
    warning: Option<&str>,
    allocation: Option<uuid::Uuid>,
) -> bool {
    publish_tracking_end(
        sink,
        next_seqs,
        session_id,
        Event::BackgroundAgentCompleted {
            agent_id,
            status: BackgroundAgentStatus::Detached,
            tools: Vec::new(),
            result: None,
            warning: warning.map(str::to_owned),
            ended_at: crate::time::Timestamp::now(),
        },
        allocation,
    )
}

fn publish_tracking_end<S: BroadcastSink>(
    sink: &S,
    next_seqs: &Arc<SeqMap>,
    session_id: &str,
    event: Event,
    allocation: Option<uuid::Uuid>,
) -> bool {
    let mut data = AcpEventData::from_host(event);
    data.metadata.resource_ref = allocation;
    publish_next_persisted(sink, next_seqs, session_id, data).1
}

/// Missing paths are untrackable; usable paths still require their real witness at adoption.
pub(super) fn collect_resumable_background_agent_launches<S: BroadcastSink>(
    sink: &S,
    next_seqs: &Arc<SeqMap>,
    session_id: &str,
    supports_subagents: bool,
) -> anyhow::Result<Vec<UnresolvedBackgroundAgentLaunch>> {
    let (resumable, untrackable): (Vec<_>, Vec<_>) = sink
        .unresolved_background_agent_launches(session_id)?
        .into_iter()
        .partition(|l| !supports_subagents && !l.output_file.is_empty());
    let working = sink.open_subagents(session_id);
    for launch in untrackable {
        if working
            .iter()
            .any(|s| s.parent_tool_call_id.as_deref() == Some(launch.tool_call_id.as_str()))
        {
            continue;
        }
        anyhow::ensure!(
            publish_background_agent_detached(
                sink,
                next_seqs,
                session_id,
                launch.agent_id,
                Some("session reattached before this sub-agent finished; tracking stopped"),
                launch.witness.as_ref().map(|witness| witness.allocation),
            ),
            "background agent detach was not persisted"
        );
    }
    Ok(resumable)
}

/// Cancel approvals and elicitations a dead worker left unresolved in the log:
/// their responders died with it, so the cards would fail on submit.
pub(super) fn cancel_orphaned_requests_on<S: BroadcastSink>(
    sink: &S,
    next_seqs: &Arc<SeqMap>,
    session_id: &str,
) {
    let publish = |event: Event| {
        publish_next_persisted(sink, next_seqs, session_id, AcpEventData::from_host(event));
    };
    let approvals = sink.unresolved_approval_nonces(session_id);
    if !approvals.is_empty() {
        info!(
            target: "acp.supervisor",
            session = %session_id,
            stale = approvals.len(),
            "cancelling approvals orphaned by daemon restart"
        );
        for nonce in approvals {
            publish(Event::ApprovalResolved {
                nonce,
                decision: ApprovalDecision::Cancelled,
            });
        }
        publish(Event::Stopped {
            reason: "approval_cancelled_on_restart".to_string(),
            initiator: None,
        });
    }
    let elicitations = sink.unresolved_elicitation_nonces(session_id);
    if !elicitations.is_empty() {
        info!(
            target: "acp.supervisor",
            session = %session_id,
            stale = elicitations.len(),
            "cancelling elicitations orphaned by daemon restart"
        );
        for nonce in elicitations {
            publish(Event::ElicitationResolved {
                nonce,
                outcome: ElicitationOutcome::Cancelled,
                answers: Vec::new(),
            });
        }
    }
}

/// The session's registry record while its runner is alive. A record that predates
/// `agent_key` ran `claude`.
fn live_record_agent(session_id: &str) -> Option<crate::process::worker_registry::WorkerRecord> {
    crate::process::worker_registry::load(session_id)
        .ok()
        .flatten()
        .filter(crate::process::worker_registry::is_record_live)
        .map(|mut record| {
            if record.agent_key.is_empty() {
                record.agent_key = "claude".into();
            }
            record
        })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use crate::acp::approvals::Nonce;
    use crate::process::worker_registry;

    #[tokio::test]
    async fn workerless_quota_repair_leaves_the_turn_untouched_without_an_ordered_writer() {
        #[derive(Default)]
        struct InlineSink(std::sync::Mutex<Vec<Event>>);
        impl BroadcastSink for InlineSink {
            fn publish(&self, _: &str, _: u64, data: &AcpEventData) {
                self.0.lock().unwrap().push(data.event.as_ref().clone());
            }

            fn publish_persisted(&self, id: &str, seq: u64, data: &AcpEventData) -> bool {
                self.publish(id, seq, data);
                true
            }
        }

        let sink = Arc::new(InlineSink::default());
        let supervisor = Supervisor::new(sink.clone());
        assert!(
            !supervisor
                .publish_repaired_rate_limit_if_seq(
                    "workerless",
                    crate::acp::state::RateLimitInfo::undated(),
                    None,
                    0,
                    None,
                )
                .await
        );
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn tracking_cleanup_refuses_unreadable_durable_allocations() {
        let (sink, _store, _events, database) = channel_sink();
        let supervisor = Supervisor::new(sink.clone());

        let fault = rusqlite::Connection::open(database.path().join("acp.db")).unwrap();
        fault.execute_batch("DROP TABLE acp_events").unwrap();
        assert!(!complete_stopped_worker_work(
            sink.as_ref(),
            &supervisor.next_seqs,
            "tracking",
            None
        ));
    }

    #[tokio::test]
    async fn a_delayed_summary_cannot_enter_a_recreated_history() {
        use crate::acp::startup_claim::retry_test_gate::BlockingGate;
        let (sink, store, _events, _database) = channel_sink();
        let supervisor = Arc::new(Supervisor::new(sink));
        let id = "summary-history";
        let (gate, entered) = BlockingGate::arm(&format!("{id}#summary_before_submit"));
        let publisher = Arc::clone(&supervisor);
        let pending = tokio::task::spawn_blocking(move || {
            publisher.publish_conversation_summary(id, "old".into(), 1);
        });
        let deadline = std::time::Duration::from_secs(10);
        tokio::time::timeout(deadline, entered)
            .await
            .expect("summary takes the old history lock")
            .expect("gate open");
        supervisor.forget_session(id).unwrap();
        supervisor.hydrate_seqs([(id.to_owned(), 0)]);
        gate.release();
        tokio::time::timeout(deadline, pending)
            .await
            .expect("old publication finishes")
            .unwrap();
        assert_eq!(supervisor.latest_seq(id), 0);
        assert!(store.replay_from(id, 0).unwrap().is_empty());
        supervisor.publish_conversation_summary(id, "current".into(), 0);
        let events = store.replay_from(id, 0).unwrap();
        assert!(matches!(events.as_slice(), [item] if item.seq == 1
            && matches!(item.event.as_ref(), Event::ConversationSummary { text, .. } if text == "current")));
    }

    #[tokio::test]
    async fn durable_forget_clears_history_and_budget_before_restarting_the_sequence() {
        let (sink, store, mut published, _database) = channel_sink();
        let sup = Supervisor::new(sink.clone());
        sup.hydrate_seqs([("s-hydrated".to_string(), 42)]);

        sup.publish_startup_error("s-1", "boom".into());
        sup.publish_user_prompt("s-1", "first prompt".into()).await;
        let resets_at = crate::time::Timestamp::now();
        assert_eq!(
            sup.publish_rate_limit_auto_resumed("s-1", resets_at, false)
                .unwrap(),
            3
        );
        assert_eq!(
            sup.publish_next(
                "s-2",
                Event::Stopped {
                    reason: "user_stopped".into(),
                    initiator: None,
                }
            ),
            1,
            "sessions count separately"
        );
        sup.publish_user_prompt("s-hydrated", "after restart".into())
            .await;

        let frames: Vec<_> = (0..5).map(|_| published.try_recv().unwrap()).collect();
        let seqs: Vec<(&str, u64)> = frames
            .iter()
            .map(|frame| (frame.session_id.as_str(), frame.seq))
            .collect();
        assert_eq!(
            seqs,
            [
                ("s-1", 1),
                ("s-1", 2),
                ("s-1", 3),
                ("s-2", 1),
                ("s-hydrated", 43)
            ]
        );
        assert!(matches!(
            frames[1].event.as_ref(),
            Event::UserPromptSent { text, .. } if text == "first prompt"
        ));
        assert!(matches!(
            frames[2].event.as_ref(),
            Event::RateLimitAutoResumed { resets_at: ts, .. } if *ts == resets_at
        ));

        sup.forget_session("s-1").unwrap();
        sup.publish_user_prompt("s-1", "new explicit input".into())
            .await;
        let replay = store.replay_from("s-1", 0).unwrap();
        assert!(matches!(replay.as_slice(), [stored]
            if stored.seq == 1 && matches!(stored.event.as_ref(),
                Event::UserPromptSent { text, .. } if text == "new explicit input")));
        assert_eq!(
            store.rate_limit_redelivery_streak("s-1").unwrap(),
            crate::acp::event_store::ControlKnowledge::Known(0)
        );
    }

    #[test]
    fn attach_keeps_a_launch_whose_child_is_still_working() {
        use crate::acp::state::SubagentRecord;
        #[derive(Default)]
        struct Sink(std::sync::Mutex<Vec<String>>);
        impl BroadcastSink for Sink {
            fn publish(&self, _: &str, _: u64, data: &AcpEventData) {
                let event = data.event.as_ref();
                if let Event::BackgroundAgentCompleted { agent_id, .. } = event {
                    self.0.lock().unwrap().push(agent_id.clone());
                }
            }
            fn publish_persisted(&self, id: &str, seq: u64, data: &AcpEventData) -> bool {
                self.publish(id, seq, data);
                true
            }
            fn open_subagents(&self, _: &str) -> Vec<SubagentRecord> {
                let live = r#"{"session_id":"child","parent_session_id":"root",
                    "parent_tool_call_id":"tc-live","state":"running"}"#;
                vec![serde_json::from_str(live).unwrap()]
            }
            fn unresolved_background_agent_launches(
                &self,
                _: &str,
            ) -> anyhow::Result<Vec<UnresolvedBackgroundAgentLaunch>> {
                Ok(["live", "dead"]
                    .map(|id| UnresolvedBackgroundAgentLaunch {
                        agent_id: id.into(),
                        tool_call_id: format!("tc-{id}"),
                        output_file: String::new(),
                        witness: None,
                    })
                    .into())
            }
        }
        let sink = std::sync::Arc::new(Sink::default());
        let sup = Supervisor::new(sink.clone());
        collect_resumable_background_agent_launches(&*sink, &sup.next_seqs, "s-1", true).unwrap();
        assert_eq!(*sink.0.lock().unwrap(), ["dead"]);
    }

    #[tokio::test]
    async fn publish_if_seq_is_false_when_the_save_fails() {
        struct FailingSink;
        impl BroadcastSink for FailingSink {
            fn publish(&self, _: &str, _: u64, _: &AcpEventData) {}
            fn publish_persisted(&self, _: &str, _: u64, _: &AcpEventData) -> bool {
                false
            }
        }
        let sup = Supervisor::new(std::sync::Arc::new(FailingSink));
        sup.hydrate_seqs([("s-1".to_string(), 7)]);
        assert!(!sup.publish_stopped_if_seq("s-1", "rate_limited", 7));
    }

    #[tokio::test]
    async fn publish_stopped_if_seq_refuses_when_the_counter_moved() {
        let sink = VecSink::new();
        let sup = Supervisor::new(sink.clone());
        sup.hydrate_seqs([("s-1".to_string(), 7)]);

        assert!(!sup.publish_stopped_if_seq("s-1", "inferred_prompt_complete", 6));
        assert!(sink.frames.lock().unwrap().is_empty());

        assert!(sup.publish_stopped_if_seq("s-1", "inferred_prompt_complete", 7));
        let frames = sink.frames.lock().unwrap().clone();
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0].1, 8,
            "must land immediately after the observed seq"
        );
        assert!(
            matches!(&frames[0].2, Event::Stopped { reason, .. } if reason == "inferred_prompt_complete")
        );
        assert!(!sup.publish_stopped_if_seq("s-1", "inferred_prompt_complete", 7));
    }

    /// A plugin change after spawn does not reach a live worker's prompts.
    #[tokio::test]
    async fn a_live_worker_keeps_the_execution_it_was_pinned_with() {
        let sup = Supervisor::new(VecSink::new());
        sup.test_insert_worker("s-pinned").await;
        let mut execution = crate::acp::agent_profiles::resolve("claude")
            .execution
            .clone();
        execution.clear_aliases = vec!["/reset".into()];
        sup.workers.lock().await.get_mut("s-pinned").unwrap().pinned =
            Some(super::super::Classified {
                agent: "claude".into(),
                execution,
            });
        // No plugin declares `/reset` any more; the worker still resets on it.
        let executed = sup.execution_for_session("s-pinned", "/reset").await;
        assert!(executed.drives_reset("/reset") && !executed.is_clear_command("/clear"));
    }

    /// A runner alive but not reattached yet executes its record's pin, not what the current
    /// registry resolves for its agent.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_runner_before_reattach_executes_its_recorded_pin() {
        let _home = isolate_home();
        let sup = Supervisor::new(VecSink::new());
        let _live = save_agent_record("s-recorded", "claude", true);
        let mut execution = crate::acp::agent_profiles::resolve("claude")
            .execution
            .clone();
        execution.clear_aliases = vec!["/reset".into()];
        let mut record = worker_registry::load("s-recorded").unwrap().unwrap();
        record.execution = Some(execution.clone());
        worker_registry::save(&record).unwrap();
        let executed = sup.execution_for_session("s-recorded", "/reset").await;
        assert!(executed.drives_reset("/reset") && !executed.is_clear_command("/clear"));
        assert_eq!(
            sup.pinned_executions(vec!["s-recorded".into()]).await["s-recorded"].execution,
            execution
        );
        worker_registry::delete("s-recorded").ok();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_custom_agents_declared_alias_drives_a_reset_and_nothing_else_does() {
        let (_home, _tmp) = isolate_home();
        let config = crate::session::get_app_dir().unwrap().join("config.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            r#"
[session.agent_clear_alias]
bridge-clear = "/clear"
bridge-new = "/new"
claude = "/new"
inherits-claude = "/new"

[session.agent_acp_cmd]
bridge-clear = "bridge-clear acp"
bridge-new = "bridge-new acp"

[session.agent_detect_as]
inherits-claude = "claude"
"#,
        )
        .unwrap();
        // (agent key, text, disposition, SessionCleared published)
        let cases = [
            (
                "bridge-clear",
                "/clear",
                PromptDisposition::ResetContext,
                false,
            ),
            ("bridge-clear", "/new", PromptDisposition::Forward, false),
            (
                "bridge-clear",
                "clear the cache",
                PromptDisposition::Forward,
                false,
            ),
            ("bridge-new", "/new", PromptDisposition::ResetContext, false),
            ("bridge-new", "/clear", PromptDisposition::Forward, false),
            // No alias declared: the text is an ordinary prompt, as before this setting.
            ("bridge-none", "/clear", PromptDisposition::Forward, false),
            // An agent that inherits a built-in adapter has no acp command of its own, so a
            // declared alias is ignored for it rather than advertised and then forwarded as text.
            ("inherits-claude", "/new", PromptDisposition::Forward, false),
            // A built-in agent keeps its own alias whatever the map declares for it.
            ("claude", "/clear", PromptDisposition::ResetContext, false),
            ("claude", "/new", PromptDisposition::Forward, false),
        ];
        for (n, (key, text, disposition, cleared)) in cases.into_iter().enumerate() {
            let session_id = format!("alias-{n}");
            let _live = save_agent_record(&session_id, key, true);

            let sink = VecSink::new();
            let sup = Supervisor::new(sink.clone());
            assert_eq!(
                sup.publish_user_prompt(&session_id, text.into()).await,
                disposition,
                "{key} {text:?}"
            );
            let frames = sink.frames.lock().unwrap().clone();
            assert_eq!(frames.len(), if cleared { 2 } else { 1 }, "{key} {text:?}");
            worker_registry::delete(&session_id).ok();
        }
    }

    #[tokio::test]
    async fn orphaned_requests_are_cancelled_in_seq_order() {
        let sink = VecSink::new();
        let sup = Supervisor::new(sink.clone());
        sup.cancel_orphaned_requests("s-attach");
        assert!(
            sink.frames.lock().unwrap().is_empty(),
            "nothing stale, nothing published"
        );

        *sink.stale_nonces.lock().unwrap() = vec![Nonce("nonce-a".into()), Nonce("nonce-b".into())];
        *sink.stale_elicitation_nonces.lock().unwrap() = vec![Nonce("e-a".into())];
        sup.cancel_orphaned_requests("s-attach");
        let frames = sink.frames.lock().unwrap().clone();
        let summary: Vec<String> = frames
            .iter()
            .map(|(_, _, event)| match event {
                Event::ApprovalResolved { nonce, decision } => {
                    assert_eq!(*decision, ApprovalDecision::Cancelled);
                    format!("approval:{}", nonce.0)
                }
                Event::Stopped { reason, .. } => format!("stopped:{reason}"),
                Event::ElicitationResolved { nonce, outcome, .. } => {
                    assert!(matches!(outcome, ElicitationOutcome::Cancelled));
                    format!("elicitation:{}", nonce.0)
                }
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(
            summary,
            [
                "approval:nonce-a",
                "approval:nonce-b",
                "stopped:approval_cancelled_on_restart",
                "elicitation:e-a"
            ]
        );
        let seqs: Vec<u64> = frames.iter().map(|f| f.1).collect();
        assert_eq!(seqs, [1, 2, 3, 4]);
    }

    /// A queue drain folds several rows into one turn: the first id names the
    /// event and the rest ride in `merged_prompt_ids` so a client settles all of them (#5401).
    #[tokio::test]
    async fn publish_user_prompt_splits_leading_id_from_merged_ids() {
        let sink = VecSink::new();
        let sup = Supervisor::new(sink.clone());
        for ids in [vec![], vec!["a"], vec!["a", "b", "c"]] {
            let ids: Vec<String> = ids.into_iter().map(String::from).collect();
            sup.publish_user_prompt_with_attachments(
                "s-1",
                UserPrompt {
                    text: "t".into(),
                    prompt_ids: ids,
                    ..Default::default()
                },
            )
            .await;
        }

        let got: Vec<(Option<String>, Vec<String>)> = sink
            .frames
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, event)| match event {
                Event::UserPromptSent {
                    prompt_id,
                    merged_prompt_ids,
                    ..
                } => (prompt_id.clone(), merged_prompt_ids.clone()),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            got,
            [
                (None, vec![]),
                (Some("a".into()), vec![]),
                (Some("a".into()), s(&["b", "c"])),
            ]
        );
    }

    /// The published seq is the `UserPromptSent` event's, and there is none when the
    /// event did not reach the store; the text is still routed either way.
    #[tokio::test]
    async fn publish_user_prompt_reports_the_seq_it_recorded() {
        struct RefusesToPersist;
        impl BroadcastSink for RefusesToPersist {
            fn publish(&self, _: &str, _: u64, _: &crate::acp::event_sender::AcpEventData) {}
            fn publish_persisted(
                &self,
                _: &str,
                _: u64,
                _: &crate::acp::event_sender::AcpEventData,
            ) -> bool {
                false
            }
        }

        let sink = VecSink::new();
        let sup = Supervisor::new(sink.clone());
        sup.publish_user_prompt("s-1", "first".into()).await;
        let published = sup
            .publish_user_prompt_with_attachments(
                "s-1",
                UserPrompt {
                    text: "second".into(),
                    ..Default::default()
                },
            )
            .await;
        let recorded = sink.frames.lock().unwrap().last().unwrap().1;
        assert_eq!(
            published,
            PublishedPrompt {
                disposition: PromptDisposition::Forward,
                seq: Some(recorded),
                last_seq: Some(recorded),
            }
        );

        let sup = Supervisor::new(std::sync::Arc::new(RefusesToPersist));
        let published = sup
            .publish_user_prompt_with_attachments(
                "s-1",
                UserPrompt {
                    text: "lost".into(),
                    ..Default::default()
                },
            )
            .await;
        assert_eq!(
            published,
            PublishedPrompt {
                disposition: PromptDisposition::Forward,
                seq: None,
                last_seq: None,
            }
        );
    }

    /// Observes the reserved ordinal after sequence exclusion has been released for persistence.
    #[derive(Default)]
    struct LockProbeSink {
        stale_nonces: std::sync::Mutex<Vec<Nonce>>,
        seqs: std::sync::OnceLock<std::sync::Arc<SeqMap>>,
        seen: std::sync::Mutex<Vec<(u64, bool)>>,
        durable: Arc<VecSink>,
        notified: tokio::sync::Notify,
    }

    impl BroadcastSink for LockProbeSink {
        fn unresolved_approval_nonces(&self, _session_id: &str) -> Vec<Nonce> {
            self.stale_nonces.lock().unwrap().clone()
        }

        fn publish(&self, session_id: &str, seq: u64, _event: &AcpEventData) {
            let counter = super::super::sequence_slot(self.seqs.get().unwrap(), session_id);
            let Ok(current) = counter.next.try_lock() else {
                panic!("persistence must not retain sequence exclusion");
            };
            let allocated = *current == seq;
            drop(current);
            self.seen.lock().unwrap().push((seq, allocated));
        }
        fn publish_persisted(&self, session_id: &str, seq: u64, data: &AcpEventData) -> bool {
            self.publish(session_id, seq, data);
            let persisted = self.durable.publish_persisted(session_id, seq, data);
            self.notified.notify_one();
            persisted
        }
    }

    /// Records the running epoch's admission count as each prompt event is stored.
    #[derive(Default)]
    struct AdmissionProbeSink {
        lease: std::sync::OnceLock<crate::acp::runner_lifecycle::Lease>,
        seen: std::sync::Mutex<Vec<u64>>,
    }

    impl BroadcastSink for AdmissionProbeSink {
        fn publish(&self, _: &str, _: u64, data: &AcpEventData) {
            if matches!(
                data.event.as_ref(),
                Event::UserPromptSent { .. } | Event::UserDiffCommentsPrompt { .. }
            ) {
                self.seen
                    .lock()
                    .unwrap()
                    .push(self.lease.get().unwrap().admissions());
            }
        }
    }

    /// An idle stop claimed between a prompt's persistence and its admission
    /// count would stop the worker the prompt was just recorded for (#5048), so
    /// the count must already stand when the event is stored.
    #[tokio::test]
    async fn prompts_are_admitted_before_they_are_stored() {
        let sink = std::sync::Arc::new(AdmissionProbeSink::default());
        let sup = Supervisor::new(std::sync::Arc::clone(&sink));
        sup.test_insert_worker("s-1").await;
        sink.lease.set(sup.running_lease("s-1").unwrap()).unwrap();

        sup.publish_user_prompt("s-1", "typed".into()).await;
        sup.publish_user_diff_comments_prompt(
            "s-1",
            String::new(),
            String::new(),
            false,
            Vec::new(),
            "review".into(),
        )
        .await;

        assert_eq!(*sink.seen.lock().unwrap(), [1, 2]);
    }

    #[tokio::test]
    async fn each_publish_releases_the_seq_lock_before_persistence() {
        let sink = std::sync::Arc::new(LockProbeSink::default());
        let sup = Supervisor::new(std::sync::Arc::clone(&sink));
        assert!(sink.seqs.set(std::sync::Arc::clone(&sup.next_seqs)).is_ok());

        sup.publish_startup_error("s-1", "boom".into());
        sup.publish_user_prompt("s-1", "prompt".into()).await;
        assert!(sup.publish_stopped_if_seq("s-1", "user_stopped", 2));

        assert_eq!(
            *sink.seen.lock().unwrap(),
            [(1, true), (2, true), (3, true)]
        );
    }

    fn assert_allocated(sink: &LockProbeSink, site: &str) {
        let seen = sink.seen.lock().unwrap();
        assert!(!seen.is_empty(), "{site} published nothing");
        assert!(
            seen.iter().all(|(_, allocated)| *allocated),
            "{site}: {seen:?}"
        );
    }

    #[tokio::test]
    async fn a_worker_event_through_the_drain_releases_the_seq_lock_before_persistence() {
        let sink = std::sync::Arc::new(LockProbeSink::default());
        let sup = Supervisor::new(std::sync::Arc::clone(&sink));
        assert!(sink.seqs.set(std::sync::Arc::clone(&sup.next_seqs)).is_ok());
        sup.test_insert_worker("s-1").await;
        let lease = sup.running_lease("s-1").unwrap();
        let (events, inbound) = tokio::sync::mpsc::channel(1);
        let drain = sup.start_drain_task("s-1".into(), lease, inbound, None);
        events
            .send(crate::acp::event_sender::SdkEvent::Data(
                AcpEventData::from_host(Event::AgentMessageChunk {
                    text: "hi".into(),
                    message_id: None,
                }),
            ))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), sink.notified.notified())
            .await
            .expect("the drain never published");
        drain.abort();
        assert_allocated(&sink, "drain");
    }

    #[tokio::test]
    async fn a_teardown_publish_releases_the_seq_lock_before_persistence() {
        let sink = std::sync::Arc::new(LockProbeSink::default());
        let sup = Supervisor::new(std::sync::Arc::clone(&sink)).with_native_admission();
        assert!(sink.seqs.set(std::sync::Arc::clone(&sup.next_seqs)).is_ok());
        sup.complete_unowned_fenced_handoff("s-1", false)
            .await
            .unwrap();
        assert_allocated(&sink, "teardown");
    }

    #[tokio::test]
    async fn an_orphan_cleanup_publish_releases_the_seq_lock_before_persistence() {
        let sink = std::sync::Arc::new(LockProbeSink::default());
        let sup = Supervisor::new(std::sync::Arc::clone(&sink));
        assert!(sink.seqs.set(std::sync::Arc::clone(&sup.next_seqs)).is_ok());
        *sink.stale_nonces.lock().unwrap() = vec![Nonce("n".into())];
        sup.cancel_orphaned_requests("s-1");
        assert_allocated(&sink, "orphan cleanup");
    }
}
