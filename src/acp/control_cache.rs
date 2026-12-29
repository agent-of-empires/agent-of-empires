//! Live per-session control state, folded once at the publish choke point.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::event_store::control::ControlCursor;
use super::event_store::{
    last_replay_gap_end, CheckpointWrite, ControlReplay, EventStore, StoredCheckpoint,
};
use super::state::{AcpSessionId, AcpState, AgentName, Event, FOLD_VERSION};
use super::state::{NativeControlFailure, NativeEventSubject, NativeSubjectEvent};
use crate::acp::event_sender::EventMetadata;
use crate::session::Status;
use anyhow::Result;

/// Folded events between periodic checkpoints, and the longest tail a hydrate
/// replays after a checkpoint without writing a new one.
pub const CHECKPOINT_INTERVAL: u64 = 1000;

/// A session's folded control state and how far it has been folded.
#[derive(Debug, Clone)]
pub struct ControlFold {
    pub state: AcpState,
    /// Highest seq folded in.
    pub last_seq: u64,
    /// Seq of the last checkpoint taken, restored or written.
    checkpointed_seq: u64,
    checkpoint_due: bool,
    /// Starts before the contiguous replay tail require live confirmation.
    pub replay_boundary: Option<u64>,
    /// False when the log read failed, so the empty fold is not mistaken for a
    /// log with no events.
    read_ok: bool,
}

impl Default for ControlFold {
    fn default() -> Self {
        Self {
            state: AcpState::default(),
            last_seq: 0,
            checkpointed_seq: 0,
            checkpoint_due: false,
            replay_boundary: None,
            read_ok: true,
        }
    }
}

/// A checkpoint to persist, taken under the session's lock.
pub struct DueCheckpoint {
    pub last_seq: u64,
    pub sidebar_status: Status,
    pub state_json: String,
    /// The fold's `checkpointed_seq` before this was taken.
    previous: u64,
    pub gate: CheckpointGate,
}

/// Lets a fold's checkpoint be written only while its slot is live. `forget`
/// closes it once any write in progress lands, so a fold of a log that was
/// then cleared is never stored as a checkpoint of the log replacing it.
#[derive(Debug, Clone)]
pub struct CheckpointGate(Arc<Mutex<bool>>);

impl Default for CheckpointGate {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(true)))
    }
}

impl CheckpointGate {
    /// Run `write`, or return `None` once the slot was forgotten.
    pub fn write<T>(&self, write: impl FnOnce() -> T) -> Option<T> {
        let open = lock(&self.0);
        open.then(write)
    }

    fn close(&self) {
        *lock(&self.0) = false;
    }
}

/// One slot for the historical fold and bounded, non-durable native facts.
#[derive(Debug, Default)]
struct SessionSlot {
    cached: Option<ControlFold>,
    control: Option<ControlCursor>,

    native_scope: Option<crate::acp::state::NativeObservationScope>,
    load_owner: Option<crate::acp::state::NativeEventOrigin>,
    failed_availability: Option<(u64, NativeEventSubject)>,
    failed_control: Option<(u64, NativeEventSubject)>,
    original_responders: Option<crate::acp::acp_client::pending::WeakPendingResponders>,
}
/// Per-session slot.
#[derive(Debug, Default)]
struct Entry {
    fold: Mutex<SessionSlot>,
    retired: std::sync::atomic::AtomicBool,
    gate: CheckpointGate,
    /// Held while a transcript rung builds, so one builds at a time.
    rung_flight: Mutex<()>,
    /// Held while a connect seed reads, so a second one resumes from the
    /// checkpoint the first wrote.
    seed_flight: Mutex<()>,
}

type Slot = Arc<Entry>;

#[derive(Debug, Default)]
pub struct ControlStateCache {
    sessions: Mutex<HashMap<String, Slot>>,
    /// A seq per session whose sidebar status the next hydrate past it
    /// records, and that status once recorded.
    marks: Mutex<HashMap<String, (u64, Option<Status>)>>,
    /// Why each session's latest launch failed, as plugins see it, and whether a
    /// later launch has begun since, which lets any error it records replace this one.
    start_errors: Mutex<HashMap<String, (StartError, bool)>>,
}

/// A session's launch failure: a machine-stable `kind`, the user-facing `message`, and how
/// to fix it when aoe knows.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StartError {
    pub kind: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Recover a poisoned lock rather than propagating the panic: a poisoned
/// control-state mutex means some other thread panicked mid-fold, and the
/// worst case here is a stale projection, which the seq guard below evicts.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

#[derive(Default)]
pub struct OriginalDecisions {
    pub nonces: Vec<crate::acp::approvals::Nonce>,
    pub approvals: Vec<crate::acp::approvals::Approval>,
    pub elicitations: Vec<crate::acp::elicitations::Elicitation>,
}

impl OriginalDecisions {
    pub fn apply(self, state: &mut AcpState) {
        state.original_decision_nonces = self.nonces;
        for approval in self.approvals {
            if !state
                .pending_approvals
                .iter()
                .any(|pending| pending.nonce == approval.nonce)
            {
                state.pending_approvals.push(approval);
            }
        }
        for elicitation in self.elicitations {
            if !state
                .pending_elicitations
                .iter()
                .any(|pending| pending.nonce == elicitation.nonce)
            {
                state.pending_elicitations.push(elicitation);
            }
        }
    }
}

fn lock_slot(slot: &Entry) -> std::sync::MutexGuard<'_, SessionSlot> {
    match slot.fold.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            guard.control = None;
            guard.cached = None;
            slot.fold.clear_poison();
            guard
        }
    }
}

impl ControlStateCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The slot for `session_id`, creating an empty one if absent.
    fn slot(&self, session_id: &str) -> Slot {
        let mut map = lock(&self.sessions);
        Arc::clone(map.entry(session_id.to_string()).or_default())
    }

    /// Bind only from a checked, committed publication, never historical replay.
    pub fn bind_original_responders(
        &self,
        session_id: &str,
        responders: crate::acp::acp_client::pending::WeakPendingResponders,
    ) {
        let slot = self.slot(session_id);
        let mut guard = lock_slot(&slot);
        if !slot.retired.load(std::sync::atomic::Ordering::Acquire) {
            guard.original_responders = Some(responders);
        }
    }

    pub fn original_responders(
        &self,
        session_id: &str,
    ) -> Option<crate::acp::acp_client::pending::PendingResponders> {
        let slot = self.slot(session_id);
        let guard = lock_slot(&slot);
        if slot.retired.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        guard.original_responders.as_ref()?.upgrade()
    }

    pub async fn original_decisions(
        &self,
        session_id: &str,
        frontier: u64,
    ) -> Result<OriginalDecisions> {
        let mut decisions = self
            .project_original_requests(
                session_id,
                frontier,
                None,
                |event, decisions: &mut OriginalDecisions| match event {
                    Event::ApprovalRequested { approval } => {
                        decisions.nonces.push(approval.nonce.clone());
                        decisions.approvals.push(approval.clone());
                    }
                    Event::ElicitationRequested { elicitation } => {
                        decisions.nonces.push(elicitation.nonce.clone());
                        decisions.elicitations.push(elicitation.clone());
                    }
                    _ => unreachable!("checked the published request kind"),
                },
            )
            .await?;
        decisions.nonces.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(decisions)
    }

    pub async fn is_live_original_request(
        &self,
        session_id: &str,
        frontier: u64,
        event: &Arc<Event>,
    ) -> Result<bool> {
        self.project_original_requests(session_id, frontier, Some(event), |_, live| *live = true)
            .await
    }

    async fn project_original_requests<T: Default + Send + 'static>(
        &self,
        session_id: &str,
        frontier: u64,
        event: Option<&Arc<Event>>,
        project: impl Fn(&Event, &mut T) + Send + 'static,
    ) -> Result<T> {
        let Some(responders) = self.original_responders(session_id) else {
            return Ok(T::default());
        };
        let slot = self.slot(session_id);
        let publications: Vec<_> = {
            let responders = responders.lock().await;
            responders
                .values()
                .filter(|responder| responder.is_live())
                .filter_map(|responder| responder.publication.as_ref())
                .filter(|publication| {
                    publication.is_original() && publication.published_at(frontier)
                })
                .filter(|publication| {
                    event.is_none_or(|event| Arc::ptr_eq(publication.event(), event))
                })
                .map(Arc::clone)
                .collect()
        };
        if publications.is_empty() {
            return Ok(T::default());
        }
        let session_id = session_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut output = T::default();
            for publication in publications {
                let _guard = loop {
                    match publication.publication_guard() {
                        Ok(guard) => break Some(guard),
                        Err(error)
                            if error.is::<crate::process::worker_registry::RegistryBusy>() =>
                        {
                            drop(crate::process::worker_registry::acquire_registry_lock(
                                &session_id,
                            )?);
                        }
                        Err(_) => break None,
                    }
                };
                if _guard.is_none() {
                    continue;
                }
                let nonce = match publication.event().as_ref() {
                    Event::ApprovalRequested { approval } => &approval.nonce,
                    Event::ElicitationRequested { elicitation } => &elicitation.nonce,
                    _ => continue,
                };
                let map = responders.blocking_lock();
                let still_bound = {
                    let bound = lock_slot(&slot);
                    !slot.retired.load(std::sync::atomic::Ordering::Acquire)
                        && bound
                            .original_responders
                            .as_ref()
                            .and_then(|current| current.upgrade())
                            .is_some_and(|current| Arc::ptr_eq(&current, &responders))
                };
                if !still_bound
                    || !map.get(nonce).is_some_and(|responder| {
                        responder.is_live()
                            && responder.publication.as_ref().is_some_and(|current| {
                                Arc::ptr_eq(current, &publication) && current.published_at(frontier)
                            })
                    })
                {
                    continue;
                }
                project(publication.event().as_ref(), &mut output);
            }
            Ok(output)
        })
        .await?
    }

    pub fn with_control<T>(
        &self,
        session_id: &str,
        operation: impl FnOnce(&mut Option<ControlCursor>) -> T,
    ) -> T {
        loop {
            let slot = self.slot(session_id);
            let mut guard = lock_slot(&slot);
            if slot.retired.load(std::sync::atomic::Ordering::Acquire) {
                continue;
            }
            return operation(&mut guard.control);
        }
    }

    /// Hold one observed frontier through mutation; contention stays unknown.
    pub fn with_frontier<T>(
        &self,
        session_id: &str,
        frontier: u64,
        operation: impl FnOnce() -> T,
    ) -> Option<T> {
        let slot = self.sessions.try_lock().ok()?.get(session_id).cloned()?;
        let guard = slot.fold.try_lock().ok()?;
        if slot.retired.load(std::sync::atomic::Ordering::Acquire)
            || guard.cached.as_ref()?.last_seq != frontier
            || guard
                .failed_availability
                .as_ref()
                .is_some_and(|(seq, _)| *seq > frontier)
            || guard
                .failed_control
                .as_ref()
                .is_some_and(|(seq, _)| *seq > frontier)
        {
            return None;
        }
        Some(operation())
    }

    /// Fold `event` into the session's cached state, if it has one. Returns the
    /// sidebar status right after this event, so the caller can carry it with
    /// the frame instead of a later reader finding the fold already ahead.
    pub fn apply_if_cached(
        &self,
        session_id: &str,
        seq: u64,
        event: &Event,
        metadata: &EventMetadata,
    ) -> Option<Status> {
        let slot = self.slot(session_id);
        let mut guard = lock_slot(&slot);
        // A profile/incarnation scope alone is not a connection verdict. Keep
        // each historical sidebar edge unless actual native facts need projection.
        let conditional_native = guard.failed_availability.is_some()
            || guard.failed_control.is_some()
            || guard.cached.as_ref().is_some_and(|cached| {
                cached.state.native_availability.is_some()
                    || cached.state.connection_unavailable.is_some()
            });
        let cached = guard.cached.as_mut()?;
        if seq == cached.last_seq {
            // Exact repeat of the seq we already folded: a benign publish
            // retry (the store reports these as primary-key collisions).
            return None;
        }
        if seq != cached.last_seq + 1
            || cached
                .state
                .apply_scoped_event(seq, event, metadata)
                .is_err()
        {
            tracing::debug!(
                target: "acp.control_fold",
                session = %session_id,
                expected = cached.last_seq + 1,
                seq,
                "dropped a control fold that no longer follows the log"
            );
            guard.cached = None;
            return None;
        }
        cached.last_seq = seq;
        cached.checkpoint_due |= matches!(event, Event::Stopped { .. })
            || seq - cached.checkpointed_seq >= CHECKPOINT_INTERVAL;

        (!conditional_native).then(|| cached.state.sidebar_status())
    }

    /// The cached fold's sidebar status, or `None` if nothing is cached. Never
    /// hydrates; callers that need a verdict hydrate through
    /// `SessionService::fold_control_state` first.
    pub fn sidebar_status(&self, session_id: &str) -> Option<crate::session::Status> {
        let slot = self.slot(session_id);
        let guard = lock_slot(&slot);
        if guard.failed_availability.is_some()
            || guard.failed_control.is_some()
            || guard.cached.as_ref().is_some_and(|cached| {
                cached.state.native_availability.is_some()
                    || cached.state.connection_unavailable.is_some()
            })
        {
            return None;
        }
        guard.cached.as_ref().map(|c| c.state.sidebar_status())
    }

    /// The session's fold as a checkpoint, if a turn ended or enough events
    /// folded since the last one.
    pub fn take_due_checkpoint(&self, session_id: &str) -> Option<DueCheckpoint> {
        let slot = self.slot(session_id);
        let mut session = lock_slot(&slot);
        let guard = &mut session.cached;
        let cached = guard.as_mut().filter(|c| c.checkpoint_due)?;
        let state_json = cached
            .state
            .to_checkpoint()
            .inspect_err(|e| {
                tracing::warn!(target: "acp.control_fold", session = %session_id, "serialize checkpoint: {e}");
            })
            .ok()?;
        let previous = cached.checkpointed_seq;
        cached.checkpoint_due = false;
        cached.checkpointed_seq = cached.last_seq;
        Some(DueCheckpoint {
            last_seq: cached.last_seq,
            sidebar_status: cached.state.sidebar_status(),
            state_json,
            previous,
            gate: slot.gate.clone(),
        })
    }

    /// Make a checkpoint the store refused due again, unless the fold has
    /// been replaced since it was taken.
    pub fn rearm_checkpoint(&self, session_id: &str, due: &DueCheckpoint) {
        let slot = self.slot(session_id);
        let mut session = lock_slot(&slot);
        let guard = &mut session.cached;
        if let Some(cached) = guard
            .as_mut()
            .filter(|c| c.checkpointed_seq == due.last_seq)
        {
            cached.checkpoint_due = true;
            cached.checkpointed_seq = due.previous;
        }
    }

    /// Record the launch failure `event` reports, or retire it once the launch starts. A bare
    /// `AgentStartupError` doesn't replace its own launch's richer report, which it often follows.
    pub fn record_start_error(&self, session_id: &str, event: &Event) {
        let error = match event {
            Event::IncompatibleAgent { detail } => StartError {
                kind: detail.kind().into(),
                message: detail.user_message(),
                hint: detail.install_command().map(Into::into),
            },
            Event::AgentStartupError {
                message,
                cause: Some(cause),
                ..
            } => StartError {
                kind: serde_json::to_value(cause)
                    .ok()
                    .and_then(|v| v["kind"].as_str().map(Into::into))
                    .unwrap_or_default(),
                message: message.clone(),
                hint: cause.hint(),
            },
            Event::AgentStartupError {
                message,
                cause: None,
                ..
            } => {
                // A bare error keeps the richer report its own launch already recorded.
                let mut errors = lock(&self.start_errors);
                if errors.get(session_id).is_none_or(|(_, stale)| *stale) {
                    let error = StartError {
                        kind: "startup_failed".into(),
                        message: message.clone(),
                        hint: None,
                    };
                    errors.insert(session_id.to_string(), (error, false));
                }
                return;
            }
            // The launch started, so a later failure must not carry its diagnosis.
            Event::AcpSessionAssigned { .. } => {
                self.clear_start_error(session_id);
                return;
            }
            _ => return,
        };
        lock(&self.start_errors).insert(session_id.to_string(), (error, false));
    }

    /// Drop the session's start error as a new launch begins.
    pub fn clear_start_error(&self, session_id: &str) {
        lock(&self.start_errors).remove(session_id);
    }

    /// A launch begins: keep the error for a Retry that rolls back without one,
    /// but let whatever this launch records replace it.
    pub fn supersede_start_error(&self, session_id: &str) {
        if let Some((_, stale)) = lock(&self.start_errors).get_mut(session_id) {
            *stale = true;
        }
    }

    pub fn start_error(&self, session_id: &str) -> Option<StartError> {
        lock(&self.start_errors)
            .get(session_id)
            .map(|(error, _)| error.clone())
    }

    /// Drop a session's fold and start error, and close its checkpoint gate.
    pub fn forget(&self, session_id: &str) {
        self.clear_start_error(session_id);
        self.invalidate_fold(session_id);
    }

    /// Drop the control fold but keep the start error, which a failed write
    /// must not erase.
    pub fn invalidate_fold(&self, session_id: &str) {
        let slot = lock(&self.sessions).remove(session_id);
        let had = slot
            .inspect(|slot| {
                slot.retired
                    .store(true, std::sync::atomic::Ordering::Release);
                slot.gate.close();
            })
            .is_some();
        tracing::debug!(
            target: "acp.control_fold",
            session = %session_id,
            had,
            "forgot a session's control fold"
        );
    }

    /// Have the next hydrate that folds through `seq` record the sidebar status
    /// there, so a reader of that seq shares its replay.
    pub fn mark(&self, session_id: &str, seq: u64) {
        lock(&self.marks).insert(session_id.to_string(), (seq, None));
    }

    /// The marked seq, while no hydrate has recorded its status.
    pub fn unresolved_mark(&self, session_id: &str) -> Option<u64> {
        lock(&self.marks)
            .get(session_id)
            .and_then(|(seq, status)| status.is_none().then_some(*seq))
    }

    /// Record the status at the session's mark, if it is still at `seq`.
    pub fn resolve_mark(&self, session_id: &str, seq: u64, status: Status) {
        if let Some(mark) = lock(&self.marks)
            .get_mut(session_id)
            .filter(|(at, _)| *at == seq)
        {
            mark.1 = Some(status);
        }
    }

    /// The status a hydrate recorded at the session's mark.
    pub fn marked_status(&self, session_id: &str) -> Option<Status> {
        lock(&self.marks)
            .get(session_id)
            .and_then(|(_, status)| *status)
    }

    pub fn unmark(&self, session_id: &str) {
        lock(&self.marks).remove(session_id);
    }

    /// Test-only shorthand for the common case: the fold, without the read verdict.
    #[cfg(test)]
    pub fn test_hydrate(
        &self,
        session_id: &str,
        hydrate: impl FnOnce(&CheckpointGate) -> ControlFold,
    ) -> (AcpState, Option<u64>) {
        let (fold, replay_boundary, _) = self.get_or_hydrate_checked(session_id, hydrate);
        (fold.state, replay_boundary)
    }

    /// Hydrate once per session and keep the replay boundary on cache hits, but
    /// report whether the log read succeeded. A failed read is not cached, so the next call retries instead
    /// of answering from a fold that never saw the session's events.
    pub fn get_or_hydrate_checked(
        &self,
        session_id: &str,
        hydrate: impl FnOnce(&CheckpointGate) -> ControlFold,
    ) -> (ControlFold, Option<u64>, bool) {
        let slot = self.slot(session_id);
        let mut session = lock_slot(&slot);
        let guard = &mut session.cached;
        let cached = match guard.as_ref() {
            Some(cached) => cached.clone(),
            None => {
                let fold = hydrate(&slot.gate);
                if fold.read_ok {
                    *guard = Some(fold.clone());
                }
                fold
            }
        };
        let replay_boundary = cached.replay_boundary;
        let read_ok = cached.read_ok;
        (cached, replay_boundary, read_ok)
    }

    /// The session's control state and the last seq folded into it, from its
    /// checkpoint and the tail after it, without caching it. Leaves a
    /// checkpoint behind as a hydrate does, one seed per session at a time. A
    /// failed log read is an error.
    pub fn seed(
        &self,
        store: &EventStore,
        session_id: &str,
        agent: AgentName,
        model: Option<String>,
    ) -> Result<ControlFold> {
        let slot = self.slot(session_id);
        let _flight = lock(&slot.seed_flight);
        // Taken before the read, so a log cleared meanwhile is not checkpointed.
        let gate = slot.gate.clone();
        let cold = try_fold_cold(store, session_id, agent, model, None)?;
        Ok(checkpoint_cold(store, session_id, &gate, cold).0)
    }

    /// Hold the session's checkpoint gate until the returned sender is sent to
    /// or dropped, so a fold stops at its checkpoint write after reading the log.
    #[cfg(any(test, debug_assertions))]
    pub fn test_hold_gate(&self, session_id: &str) -> std::sync::mpsc::Sender<()> {
        let gate = self.slot(session_id).gate.clone();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            gate.write(|| {
                held_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
        });
        held_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("gate held");
        release_tx
    }

    /// Bring the session's transcript rungs up to its head, one build at a
    /// time; see `transcript_rung::build`. Blocking.
    pub fn ensure_transcript_rung(
        &self,
        store: &EventStore,
        session_id: &str,
    ) -> anyhow::Result<Option<u64>> {
        let slot = self.slot(session_id);
        let _flight = lock(&slot.rung_flight);
        super::transcript_rung::build(store, session_id, &slot.gate)
    }

    /// An append failure is not durable history. Retain only its original,
    /// bounded semantics, scoped just like a live native observation.
    pub fn record_failed_observation(
        &self,
        session_id: &str,
        seq: u64,
        subject: Option<NativeEventSubject>,
    ) {
        let slot = self.slot(session_id);
        let mut guard = lock_slot(&slot);
        if guard
            .cached
            .as_ref()
            .is_some_and(|cached| cached.last_seq >= seq)
        {
            return;
        }
        guard.cached = None;
        let Some(subject) = subject else { return };
        let target = match subject.kind {
            NativeSubjectEvent::ChannelReady
            | NativeSubjectEvent::ChannelUnavailable(_)
            | NativeSubjectEvent::AdmissionRefusal(_) => &mut guard.failed_availability,
            NativeSubjectEvent::PromptDiagnostic
            | NativeSubjectEvent::StartupDiagnostic
            | NativeSubjectEvent::TurnEnded => &mut guard.failed_control,
            NativeSubjectEvent::BindingObserved | NativeSubjectEvent::RuntimeObservation => return,
        };
        if target.is_none_or(|(previous, _)| previous < seq) {
            *target = Some((seq, subject));
        }
    }

    /// The session's control state, running `hydrate` on a miss.
    pub fn get_or_hydrate(
        &self,
        session_id: &str,
        hydrate: impl FnOnce() -> Result<(AcpState, u64)>,
    ) -> Result<AcpState> {
        let slot = self.slot(session_id);
        let mut guard = lock_slot(&slot);
        if let Some(cached) = guard.cached.as_ref() {
            return Ok(cached.state.clone());
        }
        let (state, last_seq) = hydrate()?;
        guard.cached = Some(ControlFold {
            state: state.clone(),
            last_seq,
            ..ControlFold::default()
        });
        Ok(state)
    }

    /// Bounded qualifiers only: preflight does not clone warm control payloads.
    pub fn native_metadata(
        &self,
        session_id: &str,
    ) -> Option<(Option<(u64, NativeEventSubject)>, u64)> {
        let slot = self.slot(session_id);
        let guard = lock_slot(&slot);
        guard.cached.as_ref().map(|cached| {
            (
                cached.state.native_availability,
                cached.state.native_control_seq,
            )
        })
    }

    /// Call under the Native observation fence for `row`.
    pub fn retry_same_load(
        &self,
        row: &crate::session::Instance,
        storage: &crate::session::Storage,
        current: Option<&crate::acp::state::CurrentNativeAvailability>,
    ) -> bool {
        use crate::acp::establishment::{
            AcpEstablishment, EstablishmentBlockReason, EstablishmentDispatch, EstablishmentTarget,
        };
        use crate::acp::state::NativeEventOrigin;

        let Some(authority) = row.acp_establishment.as_ref() else {
            return false;
        };
        let Some(attempt) = authority
            .attempt()
            .filter(|attempt| matches!(&attempt.target, EstablishmentTarget::Load { .. }))
        else {
            return false;
        };
        if !row.launch_is_finalized()
            || !attempt
                .matches_physical_source(row, storage)
                .unwrap_or(false)
            || row.validate_acp_establishment(storage).is_err()
        {
            return false;
        }
        match authority {
            AcpEstablishment::Blocked {
                reason: EstablishmentBlockReason::Rejected,
                ..
            } => return true,
            AcpEstablishment::Blocked {
                reason: EstablishmentBlockReason::Unsupported,
                ..
            } => return false,
            _ => {}
        }
        let owner_exited = |owner: crate::acp::runner_lifecycle::RunnerIdentity| {
            owner.birth_fingerprint.is_some()
                && (matches!(crate::process::process_executing(owner.pid), Ok(false))
                    || crate::process::process_birth_identity(owner.pid).is_ok_and(|birth| {
                        birth.is_some_and(|birth| {
                            Some(crate::process::process_birth_fingerprint(&birth))
                                != owner.birth_fingerprint
                        })
                    }))
        };
        // Blocking and Stop preserve the exact dispatch owner with this attempt.
        match authority {
            AcpEstablishment::Pending {
                dispatch: Some(EstablishmentDispatch::MayHaveIssuedBy(owner)),
                ..
            }
            | AcpEstablishment::Blocked {
                dispatch_owner: Some(owner),
                ..
            } => return owner_exited(*owner),
            _ => {}
        }
        let observed = current.and_then(|current| {
            let owner = current
                .owner
                .filter(|owner| owner.birth_fingerprint.is_some())?;
            let admitted = current.lease.admission()?.establishment?;
            NativeEventOrigin::owned_attempt(&admitted, Some(owner))
        });
        let same_attempt = |origin: &NativeEventOrigin| {
            NativeEventOrigin::owned_attempt(attempt, origin.owner).as_ref() == Some(origin)
                || (row.status == crate::session::Status::Stopped
                    && origin.generation.checked_add(1) == Some(attempt.generation)
                    && origin.attempt_id == attempt.id
                    && Some(origin.producer) == attempt.producer
                    && origin.same_physical_row(row, storage).unwrap_or(false))
        };
        // Missing control or registry state does not prove that the exact runner exited.
        let owner = {
            let slot = self.slot(&row.id);
            let mut guard = lock_slot(&slot);
            if let Some(observed) = observed.filter(same_attempt) {
                guard.load_owner = Some(observed);
            }
            guard
                .load_owner
                .filter(same_attempt)
                .and_then(|origin| origin.owner)
        };
        owner.is_some_and(owner_exited)
    }

    pub fn native_projection(
        &self,
        session_id: &str,
        mut historical: Option<(u64, NativeEventSubject)>,
        mut control_seq: u64,
        identity: Option<(String, crate::time::Timestamp, u64)>,
        current: Option<crate::acp::state::CurrentNativeAvailability>,
        known_prompt_wake_eligible: bool,
    ) -> Result<
        (
            crate::acp::state::NativeAvailabilityProjection,
            Option<crate::acp::establishment::EstablishmentRevision>,
        ),
        crate::acp::state::NativeObservationWait,
    > {
        let slot = self.slot(session_id);
        let scope = identity.and_then(|(profile, created_at, generation)| {
            let storage = crate::session::Storage::open_reference(&profile).ok()?;
            let context = crate::acp::state::NativeEventContext::capture_identity(
                session_id, created_at, generation, &storage,
            )
            .ok()?;
            let mut guard = lock_slot(&slot);
            if let Some(scope) = guard
                .native_scope
                .as_ref()
                .filter(|scope| scope.context == context)
            {
                return Some(scope.clone());
            }
            let scope = crate::acp::state::NativeObservationScope {
                context,
                choice: None,
                fence: crate::session::NativeInputFence::capture_route(
                    storage.profile(),
                    session_id,
                    created_at,
                    generation,
                    false,
                    Some(storage.bound_profile_identity().ok()?),
                )
                .ok()?,
            };
            guard.native_scope = Some(scope.clone());
            Some(scope)
        });
        let Some(scope) = scope else {
            return Ok(Default::default());
        };
        let scope = current
            .as_ref()
            .filter(|current| current.scope.context == scope.context)
            .map_or(scope, |current| current.scope.clone());
        let (
            _native_guard,
            (
                selected,
                establishment_revision,
                prepared_retry,
                retry_same,
                blocked,
                admitted_first_start,
            ),
        ) = match scope.fence.lock_observation_project(
            |row, storage| {
                use crate::acp::establishment::AcpEstablishment;

                let selected = scope
                    .choice
                    .as_ref()
                    .is_some_and(|choice| choice.matches(row));
                let authority = row.acp_establishment.as_ref();
                let attempt = authority.and_then(AcpEstablishment::attempt);
                let stale = match attempt {
                    Some(attempt) => !attempt.matches_physical_source(row, storage)?,
                    None => false,
                };
                let expected = if stale || row.require_resolved_acp_selection().is_err() {
                    Some(
                        crate::acp::establishment::EstablishmentExpected::capture(row, storage)?
                            .revision()?,
                    )
                } else {
                    None
                };
                let prepared_retry = if let Some(attempt) = row.prepared_acp_retry() {
                    !stale && expected.is_some() && attempt.matches_pending(row, storage)?
                } else {
                    false
                };
                let admitted_first_start = prepared_retry
                    && selected
                    && row.ensure_startable().is_ok()
                    && row.terminal_handoff.is_none()
                    && !row.is_idle_dormant()
                    && row.pending_acp_first_start().is_some_and(|attempt| {
                        current.as_ref().is_some_and(|current| {
                            !current.lease.cancellation().is_cancelled()
                                && attempt.producer == Some(current.lease.producer_id())
                                && current.lease.admission().is_some_and(|admission| {
                                    admission.generation == attempt.generation
                                        && admission.establishment.as_deref() == Some(attempt)
                                })
                        })
                    });
                let retry_same = expected.is_some()
                    && !stale
                    && self.retry_same_load(row, storage, current.as_ref());
                let blocked = matches!(authority, Some(AcpEstablishment::Blocked { .. }));
                Ok((
                    selected,
                    expected,
                    prepared_retry,
                    retry_same,
                    blocked,
                    admitted_first_start,
                ))
            },
            true,
        ) {
            Ok(Some(observation)) => observation,
            Ok(None) => return Err(crate::acp::state::NativeObservationWait::native(&scope)),
            Err(_) => return Ok(Default::default()),
        };
        let context = Some(scope.context);
        let current = match current {
            Some(mut current) if Some(current.scope.context) == context => {
                let valid =
                    current.refresh(session_id, selected)? && current.qualify_owner(session_id)?;
                valid.then_some(current)
            }
            _ => None,
        };
        let (cached_availability, cached_control_seq, failed_availability, failed_control) = {
            let guard = lock_slot(&slot);
            (
                guard
                    .cached
                    .as_ref()
                    .and_then(|cached| cached.state.native_availability),
                guard
                    .cached
                    .as_ref()
                    .map_or(0, |cached| cached.state.native_control_seq),
                guard.failed_availability,
                guard.failed_control,
            )
        };
        control_seq = control_seq.max(cached_control_seq);
        for observed in [cached_availability, failed_availability]
            .into_iter()
            .flatten()
        {
            if historical.is_none_or(|(previous, _)| observed.0 > previous) {
                historical = Some(observed);
            }
        }
        let historical_owner_current = historical.is_some_and(|(_, subject)| {
            if Some(subject.context) != context {
                return false;
            }
            match subject.kind {
                NativeSubjectEvent::ChannelUnavailable(_)
                | NativeSubjectEvent::AdmissionRefusal(_) => {
                    subject.unavailability_still_applies(session_id)
                }
                _ => subject.owner_is_current(session_id),
            }
        });
        let refusal = if context.is_some() && current.is_none() {
            crate::process::worker_registry::control_admission(session_id).err()
        } else {
            None
        };
        let mut projection = crate::acp::state::NativeAvailabilityProjection::resolve(
            historical,
            context,
            current.as_ref(),
            historical_owner_current,
            refusal,
        );
        projection.prepared_retry = prepared_retry;
        projection.retry_same = retry_same;
        // A recoverable unissued attempt can still belong to a live first
        // start. Only its qualified actor can override the retry-only gate;
        // the cached wake hint alone can outlive that actor.
        let wake_eligible = !blocked
            && if prepared_retry {
                admitted_first_start && projection.prompt_wake_eligible
            } else {
                projection.prompt_wake_eligible || known_prompt_wake_eligible
            };
        projection = projection.with_prompt_wake_eligibility(wake_eligible);
        projection.control_failure = failed_control
            .filter(|(seq, subject)| {
                *seq > control_seq
                    && Some(subject.context) == context
                    && (current
                        .as_ref()
                        .is_some_and(|current| current.owner == subject.owner)
                        || subject.owner_is_current(session_id))
            })
            .and_then(|(seq, subject)| match subject.kind {
                NativeSubjectEvent::PromptDiagnostic | NativeSubjectEvent::TurnEnded => {
                    Some((seq, NativeControlFailure::Prompt))
                }
                NativeSubjectEvent::StartupDiagnostic => Some((seq, NativeControlFailure::Startup)),
                _ => None,
            });
        Ok((projection, establishment_revision))
    }

    /// Whether the session has a hydrated fold, with no locking beyond the
    /// check itself. Lets a caller that can hydrate on demand (the live
    /// listener, via `SessionService::fold_control_state`) skip that work on
    /// every event and only pay for it on a cold session.
    pub fn is_hydrated(&self, session_id: &str) -> bool {
        let slot = self.slot(session_id);
        let guard = lock_slot(&slot);
        guard.cached.is_some()
    }
}

fn parse_checkpoint(stored: &StoredCheckpoint) -> Option<AcpState> {
    (stored.fold_version == FOLD_VERSION)
        .then(|| AcpState::from_checkpoint(&stored.state_json).ok())
        .flatten()
}

/// The session's checkpoint, its last seq and the events after it through
/// `through`, if the checkpoint is usable, the tail read succeeds and the log
/// still continues it.
pub fn checkpoint_through(
    store: &EventStore,
    session_id: &str,
    through: u64,
) -> Option<(AcpState, u64, Vec<super::event_store::StoredEvent>)> {
    let stored = store
        .load_checkpoint(session_id)
        .filter(|stored| stored.last_seq <= through)?;
    let state = parse_checkpoint(&stored)?;
    let tail = store
        .replay_through(session_id, stored.last_seq, through)
        .inspect_err(|e| {
            tracing::warn!(target: "acp.control_fold", session = %session_id, "read a checkpoint's tail: {e}");
        })
        .ok()?;
    // Checked after the tail read, so a prune racing it is caught.
    if stored.last_seq < through && store.pruned_past(session_id, stored.last_seq) {
        return None;
    }
    Some((state, stored.last_seq, tail))
}

/// Fold from a usable checkpoint or the full log, returning the sidebar
/// status at `mark` if reached. Checkpoint a full replay or a long tail.
pub fn hydrate(
    store: &EventStore,
    session_id: &str,
    agent: AgentName,
    model: Option<String>,
    mark: Option<u64>,
    gate: &CheckpointGate,
) -> (ControlFold, Option<Status>) {
    let cold = fold_cold(store, session_id, agent, model, mark);
    checkpoint_cold(store, session_id, gate, cold)
}

/// A cold fold before its checkpoint is written.
struct ColdFold {
    state: AcpState,
    last_seq: u64,
    stale: Option<StoredCheckpoint>,
    /// Seq of the checkpoint it restored (0 for none).
    since: u64,
    replay_boundary: Option<u64>,
    at_mark: Option<Status>,
    write: bool,
    /// False when the read failed, so the empty fold is not mistaken for a log
    /// with no events.
    read_ok: bool,
}

/// [`try_fold_cold`], folding nothing when the log read fails.
fn fold_cold(
    store: &EventStore,
    session_id: &str,
    agent: AgentName,
    model: Option<String>,
    mark: Option<u64>,
) -> ColdFold {
    try_fold_cold(store, session_id, agent.clone(), model.clone(), mark).unwrap_or_else(|e| {
        tracing::warn!(target: "acp.control_fold", session = %session_id, "read the log for a cold control fold: {e}");
        ColdFold {
            state: AcpState::new(AcpSessionId(session_id.to_string()), agent, model),
            last_seq: 0,
            stale: None,
            since: 0,
            replay_boundary: None,
            at_mark: None,
            write: false,
            read_ok: false,
        }
    })
}

fn try_fold_cold(
    store: &EventStore,
    session_id: &str,
    agent: AgentName,
    model: Option<String>,
    mark: Option<u64>,
) -> Result<ColdFold> {
    store.with_control_replay(session_id, |replay| {
        if let Some(stored) = &replay.checkpoint {
            if let Some(mut state) = parse_checkpoint(stored) {
                let since = stored.last_seq;
                let final_agent = replay.switched_to.as_deref().unwrap_or(&state.agent.0);
                if since <= replay.head && !replay.pruned && (since == 0 || final_agent == agent.0) {
                    state.model = model;
                    return fold_pages(&replay, state, since, mark);
                }
            }
            tracing::debug!(target: "acp.control_fold", session = %session_id, checkpoint = stored.last_seq, head = replay.head, "unusable control checkpoint");
        }
        let fresh = AcpState::new(AcpSessionId(session_id.to_string()), agent, model);
        let mut cold = fold_pages(&replay, fresh, 0, mark)?;
        cold.stale = replay.checkpoint;
        Ok(cold)
    })
}

/// Fold the events in `(since, head]` onto `state`, reading at most
/// [`CHECKPOINT_INTERVAL`] seqs at a time from one coherent snapshot.
fn fold_pages(
    replay: &ControlReplay<'_>,
    mut state: AcpState,
    since: u64,
    mark: Option<u64>,
) -> Result<ColdFold> {
    let session_id = replay.session_id;
    let head = replay.head;
    let from_checkpoint = since > 0;
    // A checkpoint may itself summarize a replay with a gap.
    let mut replay_boundary = from_checkpoint.then(|| since.saturating_add(1));
    let mut replayed = 0u64;
    let mut last_seq = since;
    let mark = mark.filter(|at| since <= *at);
    // Whether the fold holds an event at or below the mark.
    let mut reached_mark = since > 0;
    let mut at_mark = None;
    let mut after = since;
    while after < head {
        let through = head.min(after + CHECKPOINT_INTERVAL);
        // Like a live fold, an event that does not apply is skipped, and gaps
        // left by retention or undecodable rows are expected.
        let events = replay.page(after, through)?;
        replay_boundary = last_replay_gap_end(last_seq, &events).or(replay_boundary);
        for stored in events {
            let seq = stored.seq;
            match mark {
                Some(at) if seq <= at => reached_mark = true,
                Some(_) if reached_mark && at_mark.is_none() => {
                    at_mark = Some(state.sidebar_status())
                }
                _ => {}
            }
            let _ = state.apply_scoped_event(seq, &stored.event, &stored.metadata);
            last_seq = seq;
            replayed += 1;
        }
        after = through;
    }
    if let Some(fact) = &replay.autonomous {
        fact.restore_state(&mut state);
        last_seq = last_seq.max(state.last_seq);
        if mark == Some(head) {
            at_mark = Some(state.sidebar_status());
        }
    }
    if reached_mark && at_mark.is_none() && mark.is_some_and(|at| last_seq <= at) {
        at_mark = Some(state.sidebar_status());
    }
    tracing::debug!(
        target: "acp.control_fold",
        session = session_id,
        from_checkpoint,
        replayed,
        last_seq,
        "hydrated a cold control fold"
    );
    let write = if from_checkpoint {
        replayed >= CHECKPOINT_INTERVAL
    } else {
        replayed > 0
    };
    Ok(ColdFold {
        state,
        last_seq,
        stale: None,
        since,
        replay_boundary,
        at_mark,
        write,
        read_ok: true,
    })
}

fn checkpoint_cold(
    store: &EventStore,
    session_id: &str,
    gate: &CheckpointGate,
    cold: ColdFold,
) -> (ControlFold, Option<Status>) {
    let ColdFold {
        state,
        last_seq,
        stale,
        since,
        at_mark,
        write,
        replay_boundary,
        read_ok,
    } = cold;
    let mut checkpointed = since;
    if let Some(stale) = stale {
        gate.write(|| store.discard_checkpoint(session_id, &stale));
    }
    if write {
        match state.to_checkpoint() {
            Ok(json) => {
                let written = gate.write(|| {
                    store.write_checkpoint(session_id, last_seq, state.sidebar_status(), &json)
                });
                if written == Some(CheckpointWrite::Written) {
                    checkpointed = last_seq;
                }
            }
            Err(e) => {
                tracing::warn!(target: "acp.control_fold", session = %session_id, "serialize checkpoint: {e}")
            }
        }
    }
    (
        ControlFold {
            state,
            last_seq,
            checkpointed_seq: checkpointed,
            checkpoint_due: false,
            replay_boundary,
            read_ok,
        },
        at_mark,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn current() -> EventMetadata {
        EventMetadata {
            scope: crate::acp::event_sender::EventScope::SessionCurrent,
            native_origin: Some(crate::acp::state::NativeEventOrigin {
                context: serde_json::from_value(serde_json::to_value([0_u8; 32]).unwrap()).unwrap(),
                generation: 1,
                attempt_id: serde_json::from_value(serde_json::json!(uuid::Uuid::from_u128(1)))
                    .unwrap(),
                producer: uuid::Uuid::from_u128(2),
                owner: None,
            }),
            ..EventMetadata::history()
        }
    }
    use crate::acp::state::test_support::{chunk, comparable, prompt, stopped};
    use crate::acp::state::{AcpSessionId, AgentName};

    fn seed() -> AcpState {
        AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None)
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn live_first_start_admits_prompt_intent_for_its_unissued_attempt() {
        use crate::acp::acp_client::SdkTestOptions;
        use crate::acp::establishment::{AcpEstablishment, EstablishmentDispatch};
        use crate::server::managed::with_managed;
        use crate::session::Storage;
        use std::time::Duration;

        with_managed(|scope| {
            Box::pin(async move {
                let project = scope.tempdir();
                let (config, peer) = scope.native_peer(
                    project.path().to_path_buf(),
                    "gemini",
                    "gemini",
                    |request| {
                        let id = request.get("id")?;
                        let result = match request["method"].as_str()? {
                            "initialize" => serde_json::json!({
                                "protocolVersion": 1, "agentCapabilities": {}
                            }),
                            "session/new" => serde_json::json!({"sessionId": "first-native"}),
                            method => panic!("unexpected Native request: {method}"),
                        };
                        Some(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}))
                    },
                );
                let (fence, release, entered) = scope.gate();
                scope.configure_sdk(SdkTestOptions {
                    bootstrap_fence: Some(fence),
                    ..Default::default()
                });
                let live = scope.spawn(config, "first-start-composer").await.unwrap();
                tokio::time::timeout(Duration::from_secs(10), entered)
                    .await
                    .unwrap()
                    .unwrap();

                let row = Storage::open_unwatched("test")
                    .unwrap()
                    .load_instances_complete()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.id == live.id)
                    .unwrap();
                assert!(matches!(
                    row.acp_establishment.as_ref(),
                    Some(AcpEstablishment::Pending {
                        attempt,
                        dispatch: Some(EstablishmentDispatch::Unissued),
                    }) if attempt.producer == Some(live.lease.producer_id())
                ));

                let service = &scope.state.session_service;
                let active = service.native_control_observation(&live.id, None, 0).await;
                let (active, revision) = service
                    .settle_native_control_observation(&live.id, active)
                    .await;
                assert!(revision.is_some());
                assert!(active.prompt_wake_eligible && !active.ready);
                assert!(active.unavailable.is_none() && active.host_prompt_intent.is_none());
                assert!(!active.retry_same);

                let route = (row.source_profile, row.created_at, row.lifecycle_generation);
                let (unobserved, unobserved_revision) =
                    tokio::time::timeout(Duration::from_secs(10), async {
                        loop {
                            match service.acp_control_cache.native_projection(
                                &live.id,
                                None,
                                0,
                                Some(route.clone()),
                                None,
                                true,
                            ) {
                                Ok(result) => break result,
                                Err(wait) => assert!(wait.settle().await),
                            }
                        }
                    })
                    .await
                    .unwrap();
                assert_eq!(unobserved_revision, revision);
                assert!(unobserved.prepared_retry);
                assert!(!unobserved.ready && !unobserved.prompt_wake_eligible);
                assert_eq!(peer.requests(), ["initialize"]);

                release.release();
                live.ready().await;
                assert_eq!(peer.requests(), ["initialize", "session/new"]);
                live.stop_and_forget().await;
            })
        })
        .await;
    }

    #[test]
    #[serial_test::serial]
    fn projects_same_recovery_only_for_refused_or_known_gone_load() {
        use crate::acp::establishment::{
            AcpEstablishment, EstablishmentBlockReason, EstablishmentDispatch,
            EstablishmentExpected, EstablishmentRecovery, EstablishmentRecoveryAction,
        };
        use crate::session::{Instance, ResumeIntent, Storage, View};

        let home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let cache = ControlStateCache::new();
        for (intent, reason, retry_same) in [
            (
                ResumeIntent::Use("saved".into()),
                Some(EstablishmentBlockReason::Rejected),
                true,
            ),
            (
                ResumeIntent::Use("saved".into()),
                Some(EstablishmentBlockReason::OutcomeUnknown),
                false,
            ),
            (ResumeIntent::Use("saved".into()), None, false),
            (
                ResumeIntent::Fork {
                    from: "saved".into(),
                },
                Some(EstablishmentBlockReason::OutcomeUnknown),
                false,
            ),
            (
                ResumeIntent::Default,
                Some(EstablishmentBlockReason::OutcomeUnknown),
                false,
            ),
        ] {
            let mut row = Instance::new("recover", home.path().to_str().unwrap());
            row.view = View::Structured;
            row.source_profile = "default".into();
            row.resume_intent = intent;
            let fresh = matches!(&row.resume_intent, ResumeIntent::Default).then(|| {
                EstablishmentRecovery {
                    expected: EstablishmentExpected::capture(&row, &storage).unwrap(),
                    action: EstablishmentRecoveryAction::Fresh,
                }
            });
            let attempt = row.arm_acp_establishment(&storage, fresh.as_ref()).unwrap();
            if let Some(reason) = reason {
                row.block_acp_establishment(&storage, &attempt, reason)
                    .unwrap();
            } else {
                row.bind_acp_producer(&storage, &attempt, uuid::Uuid::new_v4())
                    .unwrap();
                let Some(AcpEstablishment::Pending { dispatch, .. }) = &mut row.acp_establishment
                else {
                    unreachable!("Load remains pending");
                };
                *dispatch = Some(EstablishmentDispatch::MayHaveIssued);
            }
            let id = row.id.clone();
            let route = (
                row.source_profile.clone(),
                row.created_at,
                row.lifecycle_generation,
            );
            storage
                .update(move |rows, _| {
                    *rows = vec![row];
                    Ok(())
                })
                .unwrap();

            let (projection, revision) = cache
                .native_projection(&id, None, 0, Some(route), None, true)
                .unwrap();
            assert!(revision.is_some());
            assert!(
                reason.is_none() || !projection.prompt_wake_eligible,
                "a stale admission cannot wake a blocked selection"
            );
            assert!(!projection.prepared_retry);
            assert_eq!(projection.retry_same, retry_same);
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    #[serial_test::serial]
    fn load_retry_requires_the_original_runner_to_be_gone_after_block_and_restart() {
        use crate::acp::establishment::EstablishmentBlockReason;
        use crate::acp::runner_lifecycle::RunnerIdentity;
        use crate::acp::state::NativeEventOrigin;
        use crate::session::{Instance, ResumeIntent, Status, Storage, View};

        let home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let cache = ControlStateCache::new();
        let mut row = Instance::new("recover", home.path().to_str().unwrap());
        row.view = View::Structured;
        row.source_profile = "default".into();
        row.resume_intent = ResumeIntent::Use("saved".into());
        let attempt = row.arm_acp_establishment(&storage, None).unwrap();
        let mut attempt = row
            .bind_acp_producer(&storage, &attempt, uuid::Uuid::new_v4())
            .unwrap();
        let pid = std::process::id();
        let birth = crate::process::process_birth_identity(pid)
            .unwrap()
            .unwrap();
        let mut previous_boot = birth.clone();
        previous_boot.boot_id.push_str("-previous");
        let mut owner = RunnerIdentity {
            pid,
            generation: 1,
            birth_fingerprint: Some(crate::process::process_birth_fingerprint(&birth)),
        };
        let slot = cache.slot(&row.id);
        lock_slot(&slot).load_owner = NativeEventOrigin::owned_attempt(&attempt, Some(owner));
        assert!(!cache.retry_same_load(&row, &storage, None));

        // The PID now belongs to a different process.
        owner.birth_fingerprint = Some(crate::process::process_birth_fingerprint(&previous_boot));
        lock_slot(&slot).load_owner = NativeEventOrigin::owned_attempt(&attempt, Some(owner));
        assert!(cache.retry_same_load(&row, &storage, None));

        row.status = crate::session::Status::Starting;
        row.lifecycle_generation += 1;
        row.rebase_acp_generation(&storage).unwrap();
        assert!(!cache.retry_same_load(&row, &storage, None));
        row.status = crate::session::Status::Stopped;
        assert!(cache.retry_same_load(&row, &storage, None));

        attempt.producer = Some(uuid::Uuid::new_v4());
        lock_slot(&slot).load_owner = NativeEventOrigin::owned_attempt(&attempt, Some(owner));
        assert!(!cache.retry_same_load(&row, &storage, None));

        for (birth, can_retry) in [(birth, false), (previous_boot, true)] {
            let mut row = Instance::new("recover", home.path().to_str().unwrap());
            row.view = View::Structured;
            row.source_profile = "default".into();
            row.resume_intent = ResumeIntent::Use("saved".into());
            let attempt = row.arm_acp_establishment(&storage, None).unwrap();
            let attempt = row
                .bind_acp_producer(&storage, &attempt, uuid::Uuid::new_v4())
                .unwrap();
            let owner = RunnerIdentity {
                pid,
                generation: 1,
                birth_fingerprint: Some(crate::process::process_birth_fingerprint(&birth)),
            };
            let id = row.id.clone();
            storage
                .update_complete(|rows, _| {
                    *rows = vec![row];
                    Ok(())
                })
                .unwrap();
            let _lifecycle = storage.acquire_instance_lifecycle_lock(&id).unwrap();
            attempt.persist_dispatch(&storage, Some(owner)).unwrap();

            let pending = storage.load_instances_complete().unwrap().remove(0);
            let cold_cache = ControlStateCache::new();
            assert_eq!(
                cold_cache.retry_same_load(&pending, &storage, None),
                can_retry
            );

            storage
                .update_complete(|rows, _| {
                    let row = &mut rows[0];
                    row.block_acp_establishment(
                        &storage,
                        &attempt,
                        EstablishmentBlockReason::OutcomeUnknown,
                    )?;
                    row.status = Status::Stopped;
                    row.lifecycle_generation += 1;
                    row.rebase_acp_generation(&storage)
                })
                .unwrap();

            let reopened = Storage::open_reference("default").unwrap();
            let blocked = reopened.load_instances_complete().unwrap().remove(0);
            assert_eq!(
                cold_cache.retry_same_load(&blocked, &reopened, None),
                can_retry
            );
        }
    }

    fn approval() -> Event {
        Event::ApprovalRequested {
            approval: crate::acp::approvals::Approval {
                nonce: crate::acp::approvals::Nonce("n-1".into()),
                tool_call: crate::acp::state::ToolCall {
                    prompt: None,
                    id: "tc-1".into(),
                    name: "Edit".into(),
                    kind: "edit".into(),
                    args_preview: String::new(),
                    started_at: crate::time::Timestamp::now(),
                    diffs: Vec::new(),
                    memory_recall: None,
                    tool_presentation: None,
                    parent_tool_call_id: None,
                },
                destructive: false,
                options: Vec::new(),
                choice: false,
                plan: None,
                requested_at: crate::time::Timestamp::now(),
                resolved: None,
            },
        }
    }

    /// A checkpoint whose later events retention pruned must not be resumed:
    /// it would keep state those events cleared.
    #[test]
    fn a_checkpoint_past_the_retention_cutoff_is_not_resumed() {
        const CAP: usize = 20;
        for cap in [0, CAP] {
            let store = EventStore::temporary_for_test(cap).unwrap();
            let claude = || AgentName("claude".into());
            store.record("s-1", 1, &prompt("go"), &current()).unwrap();
            store.record("s-1", 2, &approval(), &current()).unwrap();
            hydrate(
                &store,
                "s-1",
                claude(),
                None,
                None,
                &CheckpointGate::default(),
            );
            assert_eq!(store.load_checkpoint("s-1").unwrap().last_seq, 2);
            let resolved = Event::ApprovalResolved {
                nonce: crate::acp::approvals::Nonce("n-1".into()),
                decision: crate::acp::approvals::ApprovalDecision::Allow,
            };
            store.record("s-1", 3, &resolved, &current()).unwrap();
            let head = 3 + CAP as u64 + 5;
            for seq in 4..=head {
                store.record("s-1", seq, &chunk("x"), &current()).unwrap();
            }
            let mut retained = seed();
            let log = store.replay_from("s-1", 0).unwrap();
            let log_rows = log.len() as u64;
            for stored in log {
                let _ = retained.apply_scoped_event(stored.seq, &stored.event, &stored.metadata);
            }
            assert_ne!(retained.sidebar_status(), Status::Waiting, "cap {cap}");

            let (mut projected, since, tail) = checkpoint_through(&store, "s-1", head)
                .unwrap_or_else(|| (seed(), 0, store.replay_through("s-1", 0, head).unwrap()));
            assert_eq!(
                since,
                if cap == 0 { 2 } else { 0 },
                "cap {cap}: resumed from"
            );
            for stored in tail {
                let _ = projected.apply_scoped_event(stored.seq, &stored.event, &stored.metadata);
            }
            assert_eq!(
                comparable(&projected),
                comparable(&retained),
                "cap {cap}: projection"
            );

            let before = store.rows_read();
            let (fold, _) = hydrate(
                &store,
                "s-1",
                claude(),
                None,
                None,
                &CheckpointGate::default(),
            );
            let rows = store.rows_read() - before;
            assert_eq!(fold.last_seq, head, "cap {cap}");
            assert_eq!(
                comparable(&fold.state),
                comparable(&retained),
                "cap {cap}: hydrate"
            );
            if cap == 0 {
                assert_eq!(rows, head - 2, "only the tail is read");
            } else {
                assert_eq!(rows, log_rows, "the retained log is read once");
                assert_eq!(
                    store.load_checkpoint("s-1").unwrap().last_seq,
                    head,
                    "rewritten at the head"
                );
            }
        }
    }

    /// A failed log read is neither taken as a projection nor costs the
    /// checkpoint it was resuming.
    #[test]
    fn a_failed_tail_read_neither_projects_nor_drops_the_checkpoint() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let claude = || AgentName("claude".into());
        store.record("s-1", 1, &prompt("go"), &current()).unwrap();
        hydrate(
            &store,
            "s-1",
            claude(),
            None,
            None,
            &CheckpointGate::default(),
        );
        store
            .record("s-1", 2, &stopped("end_turn"), &current())
            .unwrap();
        store.test_fail_through_reads();
        assert!(checkpoint_through(&store, "s-1", 2).is_none());

        store.test_set_unavailable(true);
        let (fold, _) = hydrate(
            &store,
            "s-1",
            claude(),
            None,
            None,
            &CheckpointGate::default(),
        );
        store.test_set_unavailable(false);
        assert_eq!(fold.last_seq, 0, "nothing was read");
        assert!(
            !fold.read_ok,
            "a failed read must not report as an empty log"
        );
        assert_eq!(store.load_checkpoint("s-1").unwrap().last_seq, 1);
    }

    /// A failed hydrate is not cached, so a reader that needs a verdict sees the
    /// request once the store recovers instead of an empty fold forever.
    #[test]
    fn a_failed_hydrate_is_not_cached() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let claude = || AgentName("claude".into());
        store.record("s-1", 1, &approval(), &current()).unwrap();
        let cache = ControlStateCache::new();
        let hydrate_once = || {
            cache.get_or_hydrate_checked("s-1", |gate| {
                hydrate(&store, "s-1", claude(), None, None, gate).0
            })
        };

        store.test_set_unavailable(true);
        let (failed, _, read_ok) = hydrate_once();
        assert!(!read_ok, "the failed read is reported");
        assert!(
            failed.state.pending_approvals.is_empty(),
            "nothing was folded"
        );

        store.test_set_unavailable(false);
        let (state, _, read_ok) = hydrate_once();
        assert!(read_ok, "the retry reads the log");
        assert_eq!(
            state.state.pending_approvals.len(),
            1,
            "the unanswered approval is still pending"
        );
    }

    /// A prune-invalidated checkpoint whose prefix read fails is not replaced
    /// by a fold of the tail alone.
    #[test]
    fn a_failed_prefix_read_writes_no_tail_only_checkpoint() {
        const CAP: usize = 20;
        let store = EventStore::temporary_for_test(CAP).unwrap();
        let claude = || AgentName("claude".into());
        store.record("s-1", 1, &prompt("go"), &current()).unwrap();
        store.record("s-1", 2, &approval(), &current()).unwrap();
        hydrate(
            &store,
            "s-1",
            claude(),
            None,
            None,
            &CheckpointGate::default(),
        );
        let head = 3 + CAP as u64 + 5;
        for seq in 3..=head {
            store.record("s-1", seq, &chunk("x"), &current()).unwrap();
        }
        assert!(store.pruned_past("s-1", 2));
        store.test_fail_through_reads();
        let (fold, _) = hydrate(
            &store,
            "s-1",
            claude(),
            None,
            None,
            &CheckpointGate::default(),
        );
        assert_eq!(fold.checkpointed_seq, 0);
        assert_eq!(store.load_checkpoint("s-1").unwrap().last_seq, 2);
    }

    #[test]
    fn a_failed_second_page_preserves_the_unusable_checkpoint_and_leaves_no_cache() {
        use crate::acp::state::test_support::chunk;
        let store = EventStore::temporary_for_test(2).unwrap();
        store
            .record("s-1", 1, &approval(), &EventMetadata::history())
            .unwrap();
        store
            .record(
                "s-1",
                CHECKPOINT_INTERVAL + 1,
                &chunk("x"),
                &EventMetadata::history(),
            )
            .unwrap();
        store.write_checkpoint("s-1", 1, Status::Waiting, "{");
        store
            .hold_writer()
            .execute_batch("UPDATE acp_events SET event_json = x'ff' WHERE seq > 1")
            .unwrap();

        let cache = ControlStateCache::new();
        let (_, _, read_ok) = cache.get_or_hydrate_checked("s-1", |gate| {
            hydrate(&store, "s-1", AgentName("claude".into()), None, None, gate).0
        });
        assert_eq!(store.rows_read(), 1);
        assert!(!read_ok);
        assert!(!cache.is_hydrated("s-1"));
        assert_eq!(store.load_checkpoint("s-1").unwrap().state_json, "{");
    }

    /// A fold read before `clear_session_events` replaced the log must not be
    /// stored as a checkpoint of the new log, from a hydrate or the persister.
    #[test]
    fn a_fold_of_a_cleared_log_is_never_checkpointed() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let claude = || AgentName("claude".into());
        let old_log = [prompt("go"), chunk("x"), prompt("again")];
        let new_log = [prompt("go"), chunk("x"), stopped("end_turn")];
        for (seq, event) in (1..).zip(old_log) {
            store.record("s-1", seq, &event, &current()).unwrap();
        }
        let cache = ControlStateCache::new();
        cache.test_hydrate("s-1", |gate| {
            let cold = fold_cold(&store, "s-1", claude(), None, None);
            // As `clear_session_events`, then session/load re-emitting history.
            store.delete_session("s-1");
            cache.forget("s-1");
            for (seq, event) in (1..).zip(new_log.clone()) {
                store.record("s-1", seq, &event, &current()).unwrap();
            }
            checkpoint_cold(&store, "s-1", gate, cold).0
        });
        assert!(store.load_checkpoint("s-1").is_none(), "hydrate");
        let gate = CheckpointGate::default();
        let (ControlFold { state, .. }, _) = hydrate(&store, "s-1", claude(), None, None, &gate);
        let mut full = seed();
        for (seq, event) in (1..).zip(new_log) {
            let _ = full.apply_scoped_event(seq, &event, &current());
        }
        assert_eq!(comparable(&state), comparable(&full));

        cache.test_hydrate("s-2", |_| ControlFold::default());
        cache.apply_if_cached("s-2", 1, &stopped("end_turn"), &current());
        let due = cache.take_due_checkpoint("s-2").expect("turn ended");
        cache.forget("s-2");
        assert_eq!(
            due.gate.write(|| unreachable!("persister")),
            None,
            "persister"
        );
    }

    /// Clearing a log deletes its transcript rungs, and a build that started
    /// on the old log writes none for the log re-recorded over the same seqs.
    #[test]
    fn a_transcript_rung_never_outlives_its_log() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let record = |event: fn(&str) -> Event| {
            for seq in 1..=CHECKPOINT_INTERVAL {
                store.record("s-1", seq, &event("x"), &current()).unwrap();
            }
        };
        let cache = ControlStateCache::new();
        record(chunk);
        assert_eq!(
            cache.ensure_transcript_rung(&store, "s-1").unwrap(),
            Some(CHECKPOINT_INTERVAL)
        );
        let in_flight = cache.slot("s-1");
        // As `clear_session_events`, then session/load re-emitting history.
        store.delete_session("s-1");
        cache.forget("s-1");
        record(prompt);
        let found = crate::acp::transcript_rung::load(&store, "s-1", CHECKPOINT_INTERVAL);
        assert!(found.unwrap().is_none(), "deleted with the log");
        assert_eq!(
            crate::acp::transcript_rung::build(&store, "s-1", &in_flight.gate).unwrap(),
            None,
            "a forgotten build writes nothing"
        );
        assert!(store
            .load_transcript_checkpoint("s-1", CHECKPOINT_INTERVAL)
            .unwrap()
            .is_none());
        assert_eq!(
            cache.ensure_transcript_rung(&store, "s-1").unwrap(),
            Some(CHECKPOINT_INTERVAL),
            "the new log builds its own"
        );
    }

    #[test]
    fn hydrate_resumes_from_a_checkpoint_and_replays_everything_without_a_usable_one() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let claude = || AgentName("claude".into());
        let caps = Event::PromptCapabilities {
            image: false,
            audio: false,
            embedded_context: false,
            load_session: None,
            steering: true,
        };
        store.record("s-1", 1, &caps, &current()).unwrap();
        for seq in 2..=CHECKPOINT_INTERVAL + 1 {
            store.record("s-1", seq, &prompt("go"), &current()).unwrap();
        }
        let counted = |model: Option<String>| {
            let before = store.rows_read();
            let (fold, _) = hydrate(
                &store,
                "s-1",
                claude(),
                model,
                None,
                &CheckpointGate::default(),
            );
            (fold.state, fold.last_seq, store.rows_read() - before)
        };

        let (_, last_seq, rows) = counted(None);
        assert_eq!((last_seq, rows), (1001, 1001), "no checkpoint yet");
        assert_eq!(store.load_checkpoint("s-1").unwrap().last_seq, 1001);

        store
            .record("s-1", 1002, &stopped("end_turn"), &current())
            .unwrap();
        store
            .record("s-1", 1003, &prompt("again"), &current())
            .unwrap();
        let (state, last_seq, rows) = counted(None);
        assert_eq!((last_seq, rows), (1003, 2), "only the tail is read");
        assert!(state.steering && state.turn_active);
        let mut full = seed();
        for stored in store.replay_from("s-1", 0).unwrap() {
            let _ = full.apply_scoped_event(stored.seq, &stored.event, &stored.metadata);
        }
        assert_eq!(comparable(&state), comparable(&full));

        // The model picker changes the seed model without a log event.
        let (state, last_seq, rows) = counted(Some("opus".into()));
        assert_eq!(
            (last_seq, rows),
            (1003, 2),
            "a new model reads only the tail"
        );
        assert_eq!(state.model.as_deref(), Some("opus"));

        let cases = [
            (
                "corrupt blob",
                "UPDATE acp_control_checkpoint SET state_json = '{'",
            ),
            (
                "another fold version",
                "UPDATE acp_control_checkpoint SET fold_version = fold_version + 1",
            ),
            (
                "ahead of the log",
                "UPDATE acp_control_checkpoint SET last_seq = 5000",
            ),
        ];
        for (name, sql) in cases {
            store.hold_writer().execute_batch(sql).unwrap();
            let (_, last_seq, rows) = counted(None);
            assert_eq!((last_seq, rows), (1003, 1003), "{name}: full replay");
            let rewritten = store.load_checkpoint("s-1").unwrap();
            assert_eq!(
                (rewritten.last_seq, rewritten.fold_version),
                (1003, FOLD_VERSION),
                "{name}: rewritten"
            );
            assert!(AcpState::from_checkpoint(&rewritten.state_json).is_ok());
        }

        // Deleting the log deletes its checkpoint, on either path.
        store.delete_session("s-1");
        assert!(store.load_checkpoint("s-1").is_none());
        store.record("s-2", 1, &prompt("go"), &current()).unwrap();
        hydrate(
            &store,
            "s-2",
            claude(),
            None,
            None,
            &CheckpointGate::default(),
        );
        assert!(
            store.load_checkpoint("s-2").is_some(),
            "a full replay checkpoints"
        );
        store.delete_session_checked("s-2").unwrap();
        assert!(store.load_checkpoint("s-2").is_none());
    }

    /// A failed read is an error, not an empty fold, and leaves nothing cached.
    #[test]
    fn a_seed_whose_log_read_fails_is_an_error() {
        let store = EventStore::temporary_for_test(0).unwrap();
        store.record("s-1", 1, &prompt("go"), &current()).unwrap();
        let cache = ControlStateCache::new();
        store.test_set_unavailable(true);
        let seeded = cache.seed(&store, "s-1", AgentName("claude".into()), None);
        store.test_set_unavailable(false);
        assert!(seeded.is_err());
        assert!(!cache.is_hydrated("s-1"));
        let ControlFold {
            state, last_seq, ..
        } = cache
            .seed(&store, "s-1", AgentName("claude".into()), None)
            .unwrap();
        assert_eq!(last_seq, 1);
        assert!(state.turn_active);
    }

    /// A cold fold of a long log, by a seed with no checkpoint or a hydrate
    /// with a stale one, reads the log a page at a time and equals a fold of
    /// one read of it.
    #[test]
    fn a_cold_fold_of_a_long_log_reads_one_page_at_a_time() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let head = 20 * CHECKPOINT_INTERVAL;
        for seq in 1..=head {
            let event = match seq % 5 {
                1 => prompt("go"),
                0 => stopped("end_turn"),
                _ => chunk("x"),
            };
            store.record("s-1", seq, &event, &current()).unwrap();
        }
        let claude = || AgentName("claude".into());
        let seeded = ControlStateCache::new()
            .seed(&store, "s-1", claude(), None)
            .unwrap();
        store
            .hold_writer()
            .execute_batch("UPDATE acp_control_checkpoint SET fold_version = fold_version + 1")
            .unwrap();
        let (hydrated, _) = hydrate(
            &store,
            "s-1",
            claude(),
            None,
            None,
            &CheckpointGate::default(),
        );
        let largest = store.largest_read();

        let mut full = seed();
        for stored in store.replay_from("s-1", 0).unwrap() {
            let _ = full.apply_scoped_event(stored.seq, &stored.event, &stored.metadata);
        }
        for (name, fold) in [("seed", seeded), ("hydrate", hydrated)] {
            assert_eq!(fold.last_seq, head, "{name}");
            assert_eq!(comparable(&fold.state), comparable(&full), "{name}");
        }
        assert!(largest <= CHECKPOINT_INTERVAL, "largest read {largest}");
        assert_eq!(store.load_checkpoint("s-1").unwrap().last_seq, head);
    }

    /// An un-hydrated session must not start folding mid-stream: the
    /// handshake events that carry `steering` sit near seq 1 and never
    /// repeat, so a partial fold would tell dispatch a steerable agent is not
    /// steerable and reintroduce #2805.
    #[test]
    fn a_session_nothing_hydrated_stays_uncached() {
        let cache = ControlStateCache::new();
        cache.apply_if_cached("s-1", 42, &prompt("go"), &current());
        assert!(!cache.is_hydrated("s-1"));

        let mut hydrated = 0;
        let (state, _) = cache.test_hydrate("s-1", |_| {
            hydrated += 1;
            ControlFold::default()
        });
        assert!(!state.turn_active);
        assert_eq!(hydrated, 1);
    }

    #[test]
    fn a_hydrated_session_folds_live_without_rehydrating() {
        let cache = ControlStateCache::new();
        let mut hydrates = 0;
        let mut hydrate_count = || {
            hydrates += 1;
        };
        cache.test_hydrate("s-1", |_| {
            hydrate_count();
            ControlFold::default()
        });
        cache.apply_if_cached("s-1", 1, &prompt("go"), &current());
        let (state, _) = cache.test_hydrate("s-1", |_| {
            hydrate_count();
            ControlFold::default()
        });
        assert!(state.turn_active, "the live fold reached the reader");

        // A repeated seq is a publish retry and must not double-apply.
        cache.apply_if_cached("s-1", 2, &approval(), &current());
        cache.apply_if_cached("s-1", 2, &approval(), &current());
        let stop = stopped("user_stopped");
        cache.apply_if_cached("s-1", 3, &stop, &EventMetadata::host(&stop));
        let (state, _) = cache.test_hydrate("s-1", |_| {
            hydrate_count();
            ControlFold::default()
        });
        assert!(!state.turn_active);
        assert_eq!(state.pending_approvals.len(), 1);
        assert_eq!(hydrates, 1, "one hydrate for the session's whole life");

        // Forget drops the fold so a reused id starts clean.
        cache.forget("s-1");
        assert!(!cache.is_hydrated("s-1"));
    }
}
#[cfg(test)]
mod scoped_tests {
    use super::*;
    use crate::acp::establishment::NativeOperationCorrelation;
    use crate::acp::event_sender::EventScope;
    use crate::acp::protocol::AcpOperationMetadata;
    use crate::acp::state::{AcpSessionId, AgentName};

    fn seed() -> AcpState {
        AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None)
    }

    fn operation(correlation: NativeOperationCorrelation) -> EventMetadata {
        EventMetadata {
            scope: EventScope::OperationCurrent,
            operation: Some(AcpOperationMetadata {
                correlation,
                outcome: None,
            }),
            ..EventMetadata::history()
        }
    }

    #[test]
    fn cold_or_failed_hydration_never_creates_a_partial_fold() {
        let current = NativeOperationCorrelation::new(None);
        let cache = ControlStateCache::new();
        assert_eq!(
            cache.apply_if_cached("s-1", 42, &Event::ThinkingStarted, &operation(current)),
            None
        );
        assert!(!cache.is_hydrated("s-1"));
        assert!(cache
            .get_or_hydrate("s-1", || anyhow::bail!("unreadable retained event"))
            .is_err());
        assert!(!cache.is_hydrated("s-1"));
        let state = cache.get_or_hydrate("s-1", || Ok((seed(), 0))).unwrap();
        assert!(!state.turn_active);
        assert_eq!(state.last_seq, 0);
    }

    #[test]
    fn live_fold_preserves_callbacks_and_rejects_another_operations_terminal() {
        let current = NativeOperationCorrelation::new(None);
        let foreign = NativeOperationCorrelation::new(None);
        let cache = ControlStateCache::new();
        cache.get_or_hydrate("s-1", || Ok((seed(), 0))).unwrap();
        assert_eq!(
            cache.apply_if_cached("s-1", 1, &Event::ThinkingStarted, &operation(current)),
            Some(Status::Running)
        );
        let approval = Event::ApprovalRequested {
            approval: crate::acp::approvals::Approval {
                nonce: crate::acp::approvals::Nonce("n-1".into()),
                tool_call: crate::acp::state::ToolCall {
                    prompt: None,
                    tool_presentation: None,
                    id: "tc-1".into(),
                    name: "Edit".into(),
                    kind: "edit".into(),
                    args_preview: String::new(),
                    started_at: crate::time::Timestamp::now(),
                    diffs: Vec::new(),
                    memory_recall: None,
                    parent_tool_call_id: None,
                },
                destructive: false,
                options: Vec::new(),
                choice: false,
                plan: None,
                requested_at: crate::time::Timestamp::now(),
                resolved: None,
            },
        };
        cache.apply_if_cached("s-1", 2, &approval, &operation(current));
        assert_eq!(
            cache.apply_if_cached("s-1", 2, &approval, &operation(current)),
            None
        );
        let stopped = Event::Stopped {
            reason: "end_turn".into(),
            initiator: None,
        };
        assert_eq!(
            cache.apply_if_cached("s-1", 3, &stopped, &operation(foreign)),
            Some(Status::Waiting)
        );
        let active = cache
            .get_or_hydrate("s-1", || anyhow::bail!("live fold was evicted"))
            .unwrap();
        assert!(active.turn_active);
        assert_eq!(active.pending_approvals.len(), 1);
        assert_eq!(
            cache.apply_if_cached("s-1", 4, &stopped, &operation(current)),
            Some(Status::Idle)
        );
        let ended = cache
            .get_or_hydrate("s-1", || anyhow::bail!("live fold was evicted"))
            .unwrap();
        assert!(!ended.turn_active);
        assert_eq!(ended.pending_approvals.len(), 1);
        cache.forget("s-1");
        assert!(!cache.is_hydrated("s-1"));
    }

    #[test]
    fn a_break_in_the_sequence_evicts_instead_of_folding_wrong() {
        let current = NativeOperationCorrelation::new(None);
        for (first, second, still_cached) in
            [(1, 2, true), (1, 1, true), (1, 3, false), (5, 1, false)]
        {
            let cache = ControlStateCache::new();
            cache
                .get_or_hydrate("s-1", || Ok((seed(), first - 1)))
                .unwrap();
            cache.apply_if_cached("s-1", first, &Event::ThinkingStarted, &operation(current));
            cache.apply_if_cached(
                "s-1",
                second,
                &Event::Stopped {
                    reason: "end_turn".into(),
                    initiator: None,
                },
                &operation(current),
            );
            assert_eq!(
                cache.is_hydrated("s-1"),
                still_cached,
                "{first} -> {second}"
            );
            if still_cached {
                let state = cache
                    .get_or_hydrate("s-1", || anyhow::bail!("continuous fold was evicted"))
                    .unwrap();
                assert_eq!(state.turn_active, first == second);
                assert_eq!(state.last_seq, second);
            }
        }
    }
}
