//! Live per-session control state, folded once at the publish choke point.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use super::event_store::{last_replay_gap_end, CheckpointWrite, EventStore, StoredCheckpoint};
use super::state::{AcpSessionId, AcpState, AgentName, Event, FOLD_VERSION};
use crate::session::Status;

/// Folded events between periodic checkpoints, and the longest tail a hydrate
/// replays after a checkpoint without writing a new one.
pub const CHECKPOINT_INTERVAL: u64 = 1000;

/// A session's folded control state and how far it has been folded.
#[derive(Debug, Clone)]
pub(crate) struct ControlFold {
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

/// Per-session slot.
#[derive(Debug, Default)]
struct Entry {
    fold: Mutex<Option<ControlFold>>,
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

impl ControlStateCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The slot for `session_id`, creating an empty one if absent.
    fn slot(&self, session_id: &str) -> Slot {
        let mut map = lock(&self.sessions);
        Arc::clone(map.entry(session_id.to_string()).or_default())
    }

    /// Fold `event` into the session's cached state, if it has one. Returns the
    /// sidebar status right after this event, so the caller can carry it with
    /// the frame instead of a later reader finding the fold already ahead.
    pub fn apply_if_cached(&self, session_id: &str, seq: u64, event: &Event) -> Option<Status> {
        let slot = self.slot(session_id);
        let mut guard = lock(&slot.fold);
        let cached = guard.as_mut()?;
        if seq == cached.last_seq {
            // Exact repeat of the seq we already folded: a benign publish
            // retry (the store reports these as primary-key collisions).
            return None;
        }
        if seq != cached.last_seq + 1 || cached.state.apply_event(seq, event.clone()).is_err() {
            tracing::debug!(
                target: "acp.control_fold",
                session = %session_id,
                expected = cached.last_seq + 1,
                seq,
                "dropped a control fold that no longer follows the log"
            );
            *guard = None;
            return None;
        }
        cached.last_seq = seq;
        cached.checkpoint_due |= matches!(event, Event::Stopped { .. })
            || seq - cached.checkpointed_seq >= CHECKPOINT_INTERVAL;
        Some(cached.state.sidebar_status())
    }

    /// The session's fold as a checkpoint, if a turn ended or enough events
    /// folded since the last one.
    pub fn take_due_checkpoint(&self, session_id: &str) -> Option<DueCheckpoint> {
        let slot = self.slot(session_id);
        let mut guard = lock(&slot.fold);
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
        let mut guard = lock(&slot.fold);
        if let Some(cached) = guard
            .as_mut()
            .filter(|c| c.checkpointed_seq == due.last_seq)
        {
            cached.checkpoint_due = true;
            cached.checkpointed_seq = due.previous;
        }
    }

    /// The cached fold's sidebar status, or `None` if nothing is cached. Never
    /// hydrates; callers that need a verdict hydrate through
    /// `SessionService::fold_control_state` first.
    pub fn sidebar_status(&self, session_id: &str) -> Option<crate::session::Status> {
        let slot = self.slot(session_id);
        let guard = lock(&slot.fold);
        guard.as_ref().map(|c| c.state.sidebar_status())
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
        let had = slot.inspect(|slot| slot.gate.close()).is_some();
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
    pub(crate) fn get_or_hydrate(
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
    pub(crate) fn get_or_hydrate_checked(
        &self,
        session_id: &str,
        hydrate: impl FnOnce(&CheckpointGate) -> ControlFold,
    ) -> (ControlFold, Option<u64>, bool) {
        let slot = self.slot(session_id);
        let mut guard = lock(&slot.fold);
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
    pub(crate) fn seed(
        &self,
        store: &EventStore,
        session_id: &str,
        agent: AgentName,
        model: Option<String>,
    ) -> rusqlite::Result<ControlFold> {
        let slot = self.slot(session_id);
        let _flight = lock(&slot.seed_flight);
        // Taken before the read, so a log cleared meanwhile is not checkpointed.
        let gate = slot.gate.clone();
        let cold = try_fold_cold(store, session_id, agent, model, None)?;
        Ok(checkpoint_cold(store, session_id, &gate, cold).0)
    }

    /// Hold the session's checkpoint gate until the returned sender is sent to
    /// or dropped, so a fold stops at its checkpoint write after reading the log.
    #[cfg(test)]
    pub(crate) fn test_hold_gate(&self, session_id: &str) -> std::sync::mpsc::Sender<()> {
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

    /// Whether the session has a hydrated fold, with no locking beyond the
    /// check itself. Lets a caller that can hydrate on demand (the live
    /// listener, via `SessionService::fold_control_state`) skip that work on
    /// every event and only pay for it on a cold session.
    pub fn is_hydrated(&self, session_id: &str) -> bool {
        let slot = self.slot(session_id);
        let guard = lock(&slot.fold);
        guard.is_some()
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
) -> Option<(AcpState, u64, Vec<(u64, Event)>)> {
    let stored = store
        .load_checkpoint(session_id)
        .filter(|stored| stored.last_seq <= through)?;
    let state = parse_checkpoint(&stored)?;
    let tail = store
        .try_replay_through(session_id, stored.last_seq, through)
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
pub(crate) fn hydrate(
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
) -> rusqlite::Result<ColdFold> {
    let restored = store.load_checkpoint(session_id).and_then(|stored| {
        let state = parse_checkpoint(&stored);
        if state.is_none() {
            tracing::debug!(target: "acp.control_fold", session = %session_id, version = stored.fold_version, "dropped an unusable control checkpoint");
            store.delete_checkpoint(session_id);
        }
        // No event sets the model, so a full replay would carry the Instance's.
        state.map(|state| (AcpState { model: model.clone(), ..state }, stored.last_seq))
    });
    let fresh = || {
        AcpState::new(
            AcpSessionId(session_id.to_string()),
            agent.clone(),
            model.clone(),
        )
    };
    let since = restored.as_ref().map_or(0, |(_, seq)| *seq);
    let (head, switched_to) = store.try_head_and_last_switch(session_id, since)?;
    let Some((state, since)) = restored else {
        return fold_pages(store, session_id, fresh(), 0, head, mark);
    };
    // Agent switches are logged, so a fold whose tail does not end on the
    // Instance's agent disagrees with it: replay in full.
    let agent_disagrees = since > 0 && switched_to.as_deref().unwrap_or(&state.agent.0) != agent.0;
    // After a prune only pinned rows survive at or below the checkpoint.
    let pruned = || since > 0 && store.pruned_past(session_id, since);
    if !(since > head || agent_disagrees || since < head && pruned()) {
        let cold = fold_pages(store, session_id, state, since, head, mark)?;
        // Checked after the tail read, so a prune racing it is caught.
        if !(cold.last_seq > since && pruned()) {
            return Ok(cold);
        }
    }
    tracing::debug!(target: "acp.control_fold", session = %session_id, checkpoint = since, head, agent_disagrees, "dropped a control checkpoint the log does not continue");
    // A partial read neither replaces nor trusts the checkpoint.
    let cold = fold_pages(store, session_id, fresh(), 0, head, mark)?;
    store.delete_checkpoint(session_id);
    Ok(cold)
}

/// Fold the events in `(since, head]` onto `state`, reading at most
/// [`CHECKPOINT_INTERVAL`] seqs at a time.
fn fold_pages(
    store: &EventStore,
    session_id: &str,
    mut state: AcpState,
    since: u64,
    head: u64,
    mark: Option<u64>,
) -> rusqlite::Result<ColdFold> {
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
        let events = store.try_replay_through(session_id, after, through)?;
        replay_boundary = last_replay_gap_end(last_seq, &events).or(replay_boundary);
        for (seq, event) in events {
            match mark {
                Some(at) if seq <= at => reached_mark = true,
                Some(_) if reached_mark && at_mark.is_none() => {
                    at_mark = Some(state.sidebar_status())
                }
                _ => {}
            }
            let _ = state.apply_event(seq, event);
            last_seq = seq;
            replayed += 1;
        }
        after = through;
    }
    if reached_mark && at_mark.is_none() && mark.is_some_and(|at| last_seq <= at) {
        at_mark = Some(state.sidebar_status());
    }
    tracing::debug!(
        target: "acp.control_fold",
        session = %session_id,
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
        since,
        at_mark,
        write,
        replay_boundary,
        read_ok,
    } = cold;
    let mut checkpointed = since;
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
    use crate::acp::state::test_support::{chunk, comparable, prompt, stopped};
    use crate::acp::state::{AcpSessionId, AgentName};

    fn seed() -> AcpState {
        AcpState::new(AcpSessionId("s-1".into()), AgentName("claude".into()), None)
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
            store.record("s-1", 1, &prompt("go")).unwrap();
            store.record("s-1", 2, &approval()).unwrap();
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
            store.record("s-1", 3, &resolved).unwrap();
            let head = 3 + CAP as u64 + 5;
            for seq in 4..=head {
                store.record("s-1", seq, &chunk("x")).unwrap();
            }
            let mut retained = seed();
            let log = store.replay_from("s-1", 0);
            let log_rows = log.len() as u64;
            for (seq, event) in log {
                let _ = retained.apply_event(seq, event);
            }
            assert_ne!(retained.sidebar_status(), Status::Waiting, "cap {cap}");

            let (mut projected, since, tail) = checkpoint_through(&store, "s-1", head)
                .unwrap_or_else(|| (seed(), 0, store.replay_through("s-1", 0, head)));
            assert_eq!(
                since,
                if cap == 0 { 2 } else { 0 },
                "cap {cap}: resumed from"
            );
            for (seq, event) in tail {
                let _ = projected.apply_event(seq, event);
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
        store.record("s-1", 1, &prompt("go")).unwrap();
        hydrate(
            &store,
            "s-1",
            claude(),
            None,
            None,
            &CheckpointGate::default(),
        );
        store.record("s-1", 2, &stopped("end_turn")).unwrap();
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
        store.record("s-1", 1, &approval()).unwrap();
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
        store.record("s-1", 1, &prompt("go")).unwrap();
        store.record("s-1", 2, &approval()).unwrap();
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
            store.record("s-1", seq, &chunk("x")).unwrap();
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

    /// A fold read before `clear_session_events` replaced the log must not be
    /// stored as a checkpoint of the new log, from a hydrate or the persister.
    #[test]
    fn a_fold_of_a_cleared_log_is_never_checkpointed() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let claude = || AgentName("claude".into());
        let old_log = [prompt("go"), chunk("x"), prompt("again")];
        let new_log = [prompt("go"), chunk("x"), stopped("end_turn")];
        for (seq, event) in (1..).zip(old_log) {
            store.record("s-1", seq, &event).unwrap();
        }
        let cache = ControlStateCache::new();
        cache.get_or_hydrate("s-1", |gate| {
            let cold = fold_cold(&store, "s-1", claude(), None, None);
            // As `clear_session_events`, then session/load re-emitting history.
            store.delete_session("s-1");
            cache.forget("s-1");
            for (seq, event) in (1..).zip(new_log.clone()) {
                store.record("s-1", seq, &event).unwrap();
            }
            checkpoint_cold(&store, "s-1", gate, cold).0
        });
        assert!(store.load_checkpoint("s-1").is_none(), "hydrate");
        let gate = CheckpointGate::default();
        let (ControlFold { state, .. }, _) = hydrate(&store, "s-1", claude(), None, None, &gate);
        let mut full = seed();
        for (seq, event) in (1..).zip(new_log) {
            let _ = full.apply_event(seq, event);
        }
        assert_eq!(comparable(&state), comparable(&full));

        cache.get_or_hydrate("s-2", |_| ControlFold::default());
        cache.apply_if_cached("s-2", 1, &stopped("end_turn"));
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
                store.record("s-1", seq, &event("x")).unwrap();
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
    fn a_checkpoint_falls_due_at_turn_end_or_after_an_interval_of_events() {
        let cache = ControlStateCache::new();
        cache.get_or_hydrate("s-1", |_| ControlFold::default());
        cache.apply_if_cached("s-1", 1, &prompt("go"));
        assert!(cache.take_due_checkpoint("s-1").is_none());
        cache.apply_if_cached("s-1", 2, &stopped("end_turn"));
        let due = cache.take_due_checkpoint("s-1").expect("turn ended");
        assert_eq!((due.last_seq, due.sidebar_status), (2, Status::Idle));
        assert!(cache.take_due_checkpoint("s-1").is_none(), "taken once");

        for seq in 3..2 + CHECKPOINT_INTERVAL {
            cache.apply_if_cached("s-1", seq, &prompt("go"));
        }
        assert!(cache.take_due_checkpoint("s-1").is_none());
        cache.apply_if_cached("s-1", 2 + CHECKPOINT_INTERVAL, &prompt("go"));
        let due = cache.take_due_checkpoint("s-1").expect("interval reached");
        assert_eq!(due.last_seq, 2 + CHECKPOINT_INTERVAL);
    }

    #[test]
    fn a_hydrated_fold_counts_the_next_interval_from_its_checkpoint() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let claude = || AgentName("claude".into());
        for seq in 1..=CHECKPOINT_INTERVAL + 2 {
            store.record("s-1", seq, &prompt("go")).unwrap();
            if seq == CHECKPOINT_INTERVAL {
                hydrate(
                    &store,
                    "s-1",
                    claude(),
                    None,
                    None,
                    &CheckpointGate::default(),
                );
            }
        }
        let cache = ControlStateCache::new();
        cache.get_or_hydrate("s-1", |gate| {
            hydrate(&store, "s-1", claude(), None, None, gate).0
        });
        for seq in CHECKPOINT_INTERVAL + 3..2 * CHECKPOINT_INTERVAL {
            cache.apply_if_cached("s-1", seq, &prompt("go"));
        }
        assert!(cache.take_due_checkpoint("s-1").is_none());
        cache.apply_if_cached("s-1", 2 * CHECKPOINT_INTERVAL, &prompt("go"));
        let due = cache
            .take_due_checkpoint("s-1")
            .expect("an interval past the checkpoint");
        assert_eq!(due.last_seq, 2 * CHECKPOINT_INTERVAL);
    }

    /// A switch logged after the checkpoint brings the fold to the Instance's
    /// new agent, so only the tail is read; agents that still disagree after
    /// the tail replay in full.
    #[test]
    fn hydrate_folds_an_agent_switch_from_the_checkpoint_tail() {
        let codex = || AgentName("codex".into());
        let switch = |to: &str| Event::AgentSwitched {
            from: "claude".into(),
            to: to.into(),
            reason: "rate_limit".into(),
        };
        // (the switch the tail logs, rows read)
        for (to, want_rows) in [("codex", 2), ("gemini", 4)] {
            let store = EventStore::temporary_for_test(0).unwrap();
            store.record("s-1", 1, &prompt("go")).unwrap();
            store.record("s-1", 2, &stopped("end_turn")).unwrap();
            hydrate(
                &store,
                "s-1",
                AgentName("claude".into()),
                None,
                None,
                &CheckpointGate::default(),
            );
            assert_eq!(store.load_checkpoint("s-1").unwrap().last_seq, 2);
            store.record("s-1", 3, &switch(to)).unwrap();
            store.record("s-1", 4, &prompt("again")).unwrap();

            let before = store.rows_read();
            let (mut hydrated, _) = hydrate(
                &store,
                "s-1",
                codex(),
                None,
                None,
                &CheckpointGate::default(),
            );
            assert_eq!(
                (hydrated.last_seq, store.rows_read() - before),
                (4, want_rows),
                "{to}"
            );
            let mut full = AcpState::new(AcpSessionId("s-1".into()), codex(), None);
            for (seq, event) in store.replay_from("s-1", 0) {
                let _ = full.apply_event(seq, event);
            }
            for fold in [&mut hydrated.state, &mut full] {
                if let Some(switch) = fold.last_agent_switch.as_mut() {
                    switch.switched_at = crate::time::Timestamp::default();
                }
            }
            assert_eq!(comparable(&hydrated.state), comparable(&full), "{to}");
        }
    }

    #[test]
    fn legacy_checkpoint_replays_the_failed_prompt_before_late_progress() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let id = "s-1";
        store.record(id, 1, &prompt("first")).unwrap();
        store.record(id, 2, &stopped("prompt_rejected")).unwrap();
        let startup_error = Event::startup_error("runner lost connection");
        let assigned = Event::AcpSessionAssigned {
            acp_session_id: "native-id".into(),
        };
        store.record(id, 3, &startup_error).unwrap();
        store.record(id, 4, &assigned).unwrap();
        let mut legacy = seed();
        legacy.apply_event(1, prompt("first")).unwrap();
        legacy.apply_event(2, stopped("end_turn")).unwrap();
        legacy.apply_event(3, startup_error).unwrap();
        legacy.apply_event(4, assigned).unwrap();
        store.write_checkpoint(id, 4, Status::Idle, &legacy.to_checkpoint().unwrap());
        store
            .hold_writer()
            .execute_batch("UPDATE acp_control_checkpoint SET fold_version = 3")
            .unwrap();
        store.record(id, 5, &Event::ThinkingStarted).unwrap();
        let (fold, _) = hydrate(
            &store,
            id,
            AgentName("claude".into()),
            None,
            None,
            &CheckpointGate::default(),
        );
        assert_eq!(fold.state.sidebar_status(), Status::Error);
        assert!(!fold.state.turn_active);
        assert!(fold.state.thinking.is_none());
        assert_eq!(
            store.checkpoint_heads()[id].sidebar_status,
            Some(Status::Error)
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
        store.record("s-1", 1, &caps).unwrap();
        for seq in 2..=CHECKPOINT_INTERVAL + 1 {
            store.record("s-1", seq, &prompt("go")).unwrap();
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

        store.record("s-1", 1002, &stopped("end_turn")).unwrap();
        store.record("s-1", 1003, &prompt("again")).unwrap();
        let (state, last_seq, rows) = counted(None);
        assert_eq!((last_seq, rows), (1003, 2), "only the tail is read");
        assert!(state.steering && state.turn_active);
        let mut full = seed();
        for (seq, event) in store.replay_from("s-1", 0) {
            let _ = full.apply_event(seq, event);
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
        store.record("s-2", 1, &prompt("go")).unwrap();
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

    /// A connect seed equals a fold of the whole log under the Instance's
    /// identity, reads only the tail after a usable checkpoint, and caches
    /// nothing.
    #[test]
    fn a_seed_folds_from_the_checkpoint_as_a_full_fold_would() {
        const CAP: usize = 20;
        let fresh = |agent: &str, model: Option<&str>| {
            AcpState::new(
                AcpSessionId("s-1".into()),
                AgentName(agent.into()),
                model.map(str::to_owned),
            )
        };
        // (cap, seed agent, seed model, checkpoint resumed)
        for (cap, agent, model, resumed) in [
            (0, "claude", None, true),
            (0, "claude", Some("opus"), true),
            (0, "codex", None, false),
            (CAP, "claude", None, false),
        ] {
            let case = format!("cap {cap}, {agent}, {model:?}");
            let store = EventStore::temporary_for_test(cap).unwrap();
            store.record("s-1", 1, &prompt("go")).unwrap();
            store.record("s-1", 2, &approval()).unwrap();
            hydrate(
                &store,
                "s-1",
                AgentName("claude".into()),
                None,
                None,
                &CheckpointGate::default(),
            );
            let head = 3 + CAP as u64 + 5;
            for seq in 3..=head {
                store.record("s-1", seq, &chunk("x")).unwrap();
            }
            let mut full = fresh(agent, model);
            for (seq, event) in store.replay_from("s-1", 0) {
                let _ = full.apply_event(seq, event);
            }

            let cache = ControlStateCache::new();
            let before = store.rows_read();
            let fold = cache
                .seed(
                    &store,
                    "s-1",
                    AgentName(agent.into()),
                    model.map(str::to_owned),
                )
                .unwrap();
            let rows = store.rows_read() - before;
            assert_eq!(fold.last_seq, head, "{case}");
            assert_eq!(comparable(&fold.state), comparable(&full), "{case}");
            assert_eq!(rows == head - 2, resumed, "{case}: rows read {rows}");
            assert!(!cache.is_hydrated("s-1"), "{case}");
            assert_eq!(
                store.load_checkpoint("s-1").unwrap().last_seq,
                if resumed { 2 } else { head },
                "{case}: a full replay leaves a checkpoint"
            );
        }
    }

    /// A failed read is an error, not an empty fold, and leaves nothing cached.
    #[test]
    fn a_seed_whose_log_read_fails_is_an_error() {
        let store = EventStore::temporary_for_test(0).unwrap();
        store.record("s-1", 1, &prompt("go")).unwrap();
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

    /// Concurrent seeds of an uncheckpointed log share one full replay.
    #[test]
    fn concurrent_seeds_replay_the_log_once() {
        let store = EventStore::temporary_for_test(0).unwrap();
        let head = 5_000;
        store.record("s-1", 1, &prompt("go")).unwrap();
        for seq in 2..=head {
            store.record("s-1", seq, &chunk("x")).unwrap();
        }
        let cache = ControlStateCache::new();
        let barrier = std::sync::Barrier::new(2);
        let before = store.rows_read();
        let seeds: Vec<_> = std::thread::scope(|scope| {
            let seed = || {
                barrier.wait();
                cache
                    .seed(&store, "s-1", AgentName("claude".into()), None)
                    .unwrap()
            };
            let handles = [scope.spawn(seed), scope.spawn(seed)];
            handles.map(|h| h.join().unwrap())
        })
        .into();
        assert_eq!(store.rows_read() - before, head);
        assert_eq!((seeds[0].last_seq, seeds[1].last_seq), (head, head));
        assert_eq!(comparable(&seeds[0].state), comparable(&seeds[1].state));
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
            store.record("s-1", seq, &event).unwrap();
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
        for (seq, event) in store.replay_from("s-1", 0) {
            let _ = full.apply_event(seq, event);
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
        cache.apply_if_cached("s-1", 42, &prompt("go"));
        assert!(!cache.is_hydrated("s-1"));

        let mut hydrated = 0;
        let (state, _) = cache.get_or_hydrate("s-1", |_| {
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
        cache.get_or_hydrate("s-1", |_| {
            hydrate_count();
            ControlFold::default()
        });
        cache.apply_if_cached("s-1", 1, &prompt("go"));
        let (state, _) = cache.get_or_hydrate("s-1", |_| {
            hydrate_count();
            ControlFold::default()
        });
        assert!(state.turn_active, "the live fold reached the reader");

        // A repeated seq is a publish retry and must not double-apply.
        cache.apply_if_cached("s-1", 2, &approval());
        cache.apply_if_cached("s-1", 2, &approval());
        cache.apply_if_cached("s-1", 3, &stopped("end_turn"));
        let (state, _) = cache.get_or_hydrate("s-1", |_| {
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

    /// Each fold reports the status right after its own event, which is what
    /// rides on the broadcast frame; a cold session or a retry reports none.
    #[test]
    fn apply_if_cached_reports_the_status_after_its_own_event() {
        let cache = ControlStateCache::new();
        assert_eq!(cache.apply_if_cached("s-1", 1, &prompt("go")), None);
        cache.get_or_hydrate("s-1", |_| ControlFold::default());
        assert_eq!(
            cache.apply_if_cached("s-1", 1, &prompt("go")),
            Some(Status::Running)
        );
        assert_eq!(
            cache.apply_if_cached("s-1", 1, &prompt("go")),
            None,
            "retry"
        );
        assert_eq!(
            cache.apply_if_cached("s-1", 2, &stopped("end_turn")),
            Some(Status::Idle)
        );
    }

    /// Anything that does not continue the sequence evicts rather than folds.
    #[test]
    fn a_break_in_the_sequence_evicts_instead_of_folding_wrong() {
        let cases: [(&str, u64, u64, bool); 4] = [
            // (name, first seq, second seq, still cached after)
            ("consecutive seqs fold", 1, 2, true),
            ("an exact repeat is a benign publish retry", 1, 1, true),
            ("a forward gap means events were missed", 1, 3, false),
            (
                "a backward jump means the seq counter was reset",
                5,
                1,
                false,
            ),
        ];
        for (name, first, second, still_cached) in cases {
            let cache = ControlStateCache::new();
            cache.get_or_hydrate("s-1", |_| ControlFold {
                last_seq: first - 1,
                ..Default::default()
            });
            cache.apply_if_cached("s-1", first, &prompt("go"));
            cache.apply_if_cached("s-1", second, &stopped("end_turn"));
            assert_eq!(cache.is_hydrated("s-1"), still_cached, "{name}");
        }
    }
}
