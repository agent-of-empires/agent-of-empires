//! Drain sticky poller observations through profile-bound commits, from the
//! daemon's `status_poll_loop` (#2291).
//!
//! The helper takes `&mut [Instance]` and mutates the slice's per-instance
//! agent conversation directly. It does NOT take any tokio lock and is
//! safe to call from within `spawn_blocking`. TUI callers use profile storage;
//! daemon callers provide canonical stores that publish durable changes before
//! returning. Conditional reapplication never overwrites a concurrent lifecycle.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::file_watch::FileWatchService;
use crate::session::capture::validated_session_id;
use crate::session::instance::{CaptureCommit, ConversationKey, ConversationState};
use crate::session::poller::{SessionIdGuard, SessionIdObservation};
use crate::session::storage::{CaptureStorage, SessionStore};
use crate::session::{Instance, ResumeIntent, SidWrite, Status};

/// Per-tick result of [`drain_and_persist_session_ids`]. Lists touched
/// instance IDs grouped by the persistence outcome so a caller holding an
/// auxiliary in-memory mirror (e.g. the TUI's `instances` map) can re-sync
/// each affected entry from the slice.
#[derive(Debug, Default, Clone)]
pub(crate) struct SessionIdSyncOutcome {
    /// Instances whose poller observation durably changed the conversation,
    /// confirmed an OMP pin, or stored a Pi transcript path. Only a different
    /// durable sid resets `resume_probe_failed_sid`.
    pub(crate) applied: Vec<String>,
    /// Instances whose in-memory state was reloaded from disk after a
    /// CAS-Skipped persist (peer wrote a different sid first).
    pub(crate) rolled_back: Vec<String>,
    /// Instances whose poller-observed sid was rejected, including a terminal
    /// durable ownership conflict, validation failure, matched exclusion, or
    /// failed persist. The tmux env mirror is republished from the in-memory
    /// value for these so the on_change publish is overwritten.
    pub(crate) filtered: Vec<String>,
    /// Instances whose Capture lifecycle reservation advanced the durable
    /// generation and was released during this drain.
    pub(crate) lifecycle_advanced: Vec<String>,
}

impl SessionIdSyncOutcome {
    pub(crate) fn touched(&self) -> bool {
        !self.applied.is_empty()
            || !self.rolled_back.is_empty()
            || !self.filtered.is_empty()
            || !self.lifecycle_advanced.is_empty()
    }
}

struct Update {
    id: String,
    created_at: crate::time::Timestamp,
    lifecycle_generation: u64,
    sid: String,
    expected_prior: ConversationState,
    profile: String,
    observation: SessionIdObservation,
    confirms_omp_pin: bool,
    completes_fork: bool,
}

struct Rollback {
    id: String,
    conversation: ConversationState,
    disk_failed_sid: Option<String>,
    disk_omp_capture_generation: Option<String>,
}

impl CaptureStorage<'_> {
    fn persist_pi_observation(
        &self,
        instance: &mut Instance,
        observation: &SessionIdObservation,
        selection: Option<&mut [u8; 32]>,
    ) -> anyhow::Result<bool> {
        let SessionIdGuard::InstanceSidecar {
            transcript: Some(path),
        } = &observation.guard
        else {
            return Ok(true);
        };
        if instance.agent_session_id.as_deref() != Some(observation.sid.as_str()) {
            return Ok(true);
        }
        if instance.pi_session_path.as_deref() == Some(path.as_str()) {
            return Ok(true);
        }
        let mut next_selection = None;
        let result = self.with_store(&instance.effective_profile(), |storage| {
            storage.update(|instances, _| {
                #[cfg(test)]
                anyhow::ensure!(
                    !crate::session::instance::Instance::pi_path_write_fails_for_test(),
                    "injected transcript path write failure"
                );
                if let Some(expected) = selection.as_deref() {
                    let Some(row) = instances.iter().find(|row| row.id == instance.id) else {
                        return Ok(false);
                    };
                    if row.native_preparation_selection()? != *expected {
                        return Ok(false);
                    }
                }
                let row = instances.iter_mut().find(|row| {
                    row.id == instance.id
                        && row.agent_session_id.as_deref() == Some(observation.sid.as_str())
                        && row.active_execution.as_ref() == observation.execution.as_ref()
                        && row.agent_session_binding.as_ref().is_none_or(|binding| {
                            binding.session_id == observation.sid
                                && binding.execution.as_ref() == observation.source()
                        })
                        && !row.is_capture_excluded(&observation.sid, observation.source())
                        && match &row.resume_intent {
                            ResumeIntent::Fork { .. } | ResumeIntent::Cleared => false,
                            ResumeIntent::Use(pinned) => {
                                pinned == &observation.sid
                                    && row.resume_binding.as_ref().is_none_or(|target| {
                                        target.execution.as_ref() == observation.source()
                                    })
                            }
                            ResumeIntent::Default => true,
                        }
                });
                if let Some(row) = row {
                    row.pi_session_path = Some(path.clone());
                    if selection.is_some() {
                        next_selection = Some(row.native_preparation_selection()?);
                    }
                    Ok(true)
                } else {
                    Ok(false)
                }
            })
        });
        match result {
            Ok(true) => {
                if let (Some(selection), Some(next)) = (selection, next_selection) {
                    *selection = next;
                }
                instance.pi_session_path = Some(path.clone());
                Ok(true)
            }
            // A rejected CAS means this observation no longer owns the disk row.
            Ok(false) => Ok(true),
            Err(error) if !matches!(self, Self::Scoped(_)) => {
                tracing::warn!(target: "session.sync", instance = %instance.id, %error, "Pi transcript path persistence failed");
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

/// Drain and persist captures, acquiring each session's lifecycle flock around
/// its final compare-and-set.
pub(crate) fn drain_and_persist_session_ids(
    instances: &mut [Instance],
    file_watch: &Arc<FileWatchService>,
) -> SessionIdSyncOutcome {
    drain_and_persist_session_ids_inner(instances, CaptureStorage::Profiles(file_watch), None)
        .unwrap_or_else(|error| {
            tracing::warn!(target: "session.sync", %error, "capture drain failed");
            SessionIdSyncOutcome::default()
        })
}

/// Drain a complete snapshot through caller-provided profile stores, acquiring
/// Capture lifecycle ownership just as the profile-storage variant does.
pub(crate) fn drain_and_persist_session_ids_with_stores<'a>(
    instances: &mut [Instance],
    stores: &'a dyn Fn(&str) -> anyhow::Result<&'a dyn SessionStore>,
) -> SessionIdSyncOutcome {
    drain_and_persist_session_ids_inner(instances, CaptureStorage::Provided(stores), None)
        .unwrap_or_else(|error| {
            tracing::warn!(target: "session.sync", %error, "capture drain failed");
            SessionIdSyncOutcome::default()
        })
}

/// Variant for a one-session caller that already holds its lifecycle flock.
pub(crate) fn drain_and_persist_session_ids_lifecycle_locked(
    instances: &mut [Instance],
    storage: &dyn SessionStore,
    selection: Option<&mut [u8; 32]>,
) -> anyhow::Result<SessionIdSyncOutcome> {
    assert_eq!(instances.len(), 1);
    drain_and_persist_session_ids_inner(instances, CaptureStorage::Scoped(storage), selection)
}

fn drain_and_persist_session_ids_inner(
    instances: &mut [Instance],
    stores: CaptureStorage<'_>,
    mut selection: Option<&mut [u8; 32]>,
) -> anyhow::Result<SessionIdSyncOutcome> {
    let mut updates: Vec<Update> = Vec::with_capacity(instances.len());
    let mut filtered_ids: HashSet<String> = HashSet::with_capacity(instances.len());
    let mut already_current: Vec<(String, SessionIdObservation)> = Vec::new();

    // Frozen pre-update ownership snapshot. Collision checks must read this,
    // never a map mutated mid-loop: with two pollers that transiently cross
    // streams (A reports B's id while B reports A's), a dynamic map would
    // accept or reject by slice iteration order. The snapshot rejects every
    // cross-claim deterministically (see #2708).
    let mut sid_owners: HashMap<
        &str,
        Vec<(&str, Option<crate::session::instance::ConversationKey<'_>>)>,
    > = HashMap::with_capacity(instances.len());
    for inst in instances.iter() {
        if let Some(sid) = inst.agent_session_id.as_deref() {
            sid_owners.entry(sid).or_default().push((
                inst.id.as_str(),
                inst.agent_session_binding
                    .as_ref()
                    .filter(|binding| binding.session_id == sid)
                    .and_then(crate::session::ConversationBinding::key),
            ));
        }
    }
    for inst in instances.iter() {
        let Some(observation) = drain_poller(inst) else {
            continue;
        };
        let observed_sid = observation.sid.clone();
        let Some(sid) = validated_session_id(observed_sid) else {
            acknowledge_poller_observation(inst, &observation);
            filtered_ids.insert(inst.id.clone());
            continue;
        };
        let confirms_omp_pin = observation.confirms_omp_pin(&inst.resume_intent);
        if observation.execution != inst.active_execution {
            acknowledge_poller_observation(inst, &observation);
            if !(inst.tool == "omp"
                && matches!(&inst.resume_intent, ResumeIntent::Use(pinned) if pinned == &sid)
                && !confirms_omp_pin)
            {
                filtered_ids.insert(inst.id.clone());
            }
            continue;
        }
        // Unguarded and legacy filesystem scans from a stopped session can
        // belong to a peer sharing the cwd. A generation-typed OMP result is
        // bound to the exact old pane and must remain eligible for the
        // restart's post-join final flush.
        if matches!(inst.status, Status::Stopped)
            && !matches!(&observation.guard, SessionIdGuard::OmpGeneration(_))
            && inst.agent_session_id.as_deref() != Some(sid.as_str())
        {
            tracing::debug!(
                target: "session.sync",
                instance = %inst.id,
                sid = %sid,
                "Ignoring poller-reported sid for stopped session",
            );
            acknowledge_poller_observation(inst, &observation);
            filtered_ids.insert(inst.id.clone());
            continue;
        }
        // While an explicit set-session-id pin is armed, the poller must not
        // overwrite it with an unowned fresher jsonl that the collision guard
        // below would otherwise wave through (#2708 invariant 1).
        if let ResumeIntent::Use(pinned) = &inst.resume_intent {
            if sid != *pinned {
                tracing::debug!(
                    target: "session.sync",
                    instance = %inst.id,
                    sid = %sid,
                    pinned = %pinned,
                    "Ignoring poller-reported sid: contradicts explicit set-session-id pin",
                );
                acknowledge_poller_observation(inst, &observation);
                filtered_ids.insert(inst.id.clone());
                continue;
            }
        }
        if inst.tool == "omp"
            && matches!(&inst.resume_intent, ResumeIntent::Use(pinned) if pinned == &sid)
            && !confirms_omp_pin
        {
            tracing::debug!(
                target: "session.sync",
                instance = %inst.id,
                sid = %sid,
                "Ignoring OMP observation without current typed generation",
            );
            acknowledge_poller_observation(inst, &observation);
            // A non-generation OMP pin rejection is terminal but not a state transition.
            continue;
        }
        // A guarded pin confirmation does not claim a new sid. Its disk CAS
        // verifies that this row already owns it, so stale in-memory ownership
        // and capture exclusions must not mask the launch confirmation.
        if !confirms_omp_pin {
            // Never adopt an id another instance already owns: that is the
            // same-cwd cross-assignment drift itself (#2708 symptom 1).
            if sid_owners.get(sid.as_str()).is_some_and(|owners| {
                owners.iter().any(|(owner, key)| {
                    *owner != inst.id.as_str()
                        && match (*key, observation.conversation_key()) {
                            (Some(peer), Some(captured)) => peer == captured,
                            _ => true,
                        }
                })
            }) {
                tracing::warn!(
                    target: "session.sync",
                    instance = %inst.id,
                    sid = %sid,
                    "Ignoring poller-reported sid already owned by another instance",
                );
                acknowledge_poller_observation(inst, &observation);
                filtered_ids.insert(inst.id.clone());
                continue;
            }
            if inst.is_capture_excluded(&sid, observation.source()) {
                tracing::debug!(
                    target: "session.sync",
                    instance = %inst.id,
                    sid = %sid,
                    "Ignoring poller-reported sid: in retroactive_capture_excludes",
                );
                acknowledge_poller_observation(inst, &observation);
                filtered_ids.insert(inst.id.clone());
                continue;
            }
        }
        let same_binding = observation_matches_conversation(inst, &observation, &sid);
        if inst.agent_session_id.as_deref() == Some(sid.as_str())
            && same_binding
            && !confirms_omp_pin
        {
            // The pane published the id this row already holds, so there is no sid to write.
            already_current.push((inst.id.clone(), observation));
            continue;
        }
        let expected_prior = inst.conversation_state();
        let completes_fork =
            crate::session::instance::fork_capture_gate(&inst.resume_intent, &expected_prior, &sid)
                == Some(true);
        updates.push(Update {
            id: inst.id.clone(),
            created_at: inst.created_at,
            lifecycle_generation: inst.lifecycle_generation,
            sid,
            expected_prior,
            profile: inst.source_profile.clone(),
            observation,
            confirms_omp_pin,
            completes_fork,
        });
    }

    // Reject, don't arbitrate: if two same-cwd peers both claim the same
    // currently-unowned sid in one tick (neither is in the frozen snapshot, so
    // the collision guard passed both), picking a winner by iteration order is
    // silent misassignment. Drop every claimant and defer; the next tick sees
    // the real owner's anchor advance and the collision guard resolves it (#2708).
    drop(sid_owners);
    let collisions: HashSet<String> = {
        let mut per_conversation: HashMap<(&str, ConversationKey), usize> = HashMap::new();
        let mut qualified: HashMap<&str, usize> = HashMap::new();
        let mut unqualified: HashMap<&str, usize> = HashMap::new();
        for update in &updates {
            if update.confirms_omp_pin {
                continue;
            }
            match update.observation.conversation_key() {
                Some(key) => {
                    *per_conversation
                        .entry((update.sid.as_str(), key))
                        .or_default() += 1;
                    *qualified.entry(update.sid.as_str()).or_default() += 1;
                }
                None => {
                    *unqualified.entry(update.sid.as_str()).or_default() += 1;
                }
            }
        }
        updates
            .iter()
            .filter(|update| {
                if update.confirms_omp_pin {
                    return false;
                }
                let sid = update.sid.as_str();
                match update.observation.conversation_key() {
                    // Only another claim on the very same conversation competes with this one.
                    Some(key) => per_conversation
                        .get(&(sid, key))
                        .is_some_and(|claims| *claims > 1),
                    // An unqualified claim names no conversation, so it yields to every
                    // peer claim on that id rather than race it.
                    None => {
                        unqualified.get(sid).is_some_and(|claims| *claims > 1)
                            || qualified.contains_key(sid)
                    }
                }
            })
            .map(|update| update.id.clone())
            .collect()
    };
    updates.retain(|update| {
        if collisions.contains(&update.id) {
            acknowledge_poller_observation_for(instances, &update.id, &update.observation);
            filtered_ids.insert(update.id.clone());
            false
        } else {
            true
        }
    });

    let mut path_only_applied = Vec::new();
    for (id, observation) in &already_current {
        if let Some(inst) = instances.iter_mut().find(|i| i.id == *id) {
            let observed_path = match &observation.guard {
                SessionIdGuard::InstanceSidecar {
                    transcript: Some(path),
                } => Some(path.as_str()),
                _ => None,
            };
            let path_changed =
                observed_path.is_some_and(|path| inst.pi_session_path.as_deref() != Some(path));
            if stores.persist_pi_observation(inst, observation, selection.as_deref_mut())? {
                if path_changed && inst.pi_session_path.as_deref() == observed_path {
                    path_only_applied.push(id.clone());
                }
                acknowledge_poller_observation(inst, observation);
            }
        }
    }

    if updates.is_empty() && filtered_ids.is_empty() {
        return Ok(SessionIdSyncOutcome {
            applied: path_only_applied,
            ..SessionIdSyncOutcome::default()
        });
    }

    let mut to_apply: Vec<(&Update, Option<String>)> = Vec::with_capacity(updates.len());
    let mut to_rollback: Vec<Rollback> = Vec::with_capacity(updates.len());

    let mut capture_generations: Vec<(String, u64)> = Vec::with_capacity(updates.len());
    for update in &updates {
        let persisted = stores.with_store(&update.profile, |storage| {
            let ownership = if matches!(stores, CaptureStorage::Scoped(_))
                || update.confirms_omp_pin
            {
                None
            } else {
                let lock = storage
                    .storage()
                    .acquire_instance_lifecycle_lock(&update.id)?;
                let mut conversation_changed = false;
                let generation = storage.update(|instances, _| {
                    let instance = instances
                        .iter_mut()
                        .find(|instance| instance.id == update.id)
                        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
                    anyhow::ensure!(
                        instance.created_at == update.created_at
                            && instance.lifecycle_generation == update.lifecycle_generation
                            && instance.source_profile == update.profile,
                        crate::session::LifecycleReservationError::Superseded
                    );
                    conversation_changed = !update.expected_prior.matches(instance);
                    anyhow::ensure!(
                        !conversation_changed,
                        crate::session::LifecycleReservationError::Superseded
                    );
                    instance
                        .try_acquire_lifecycle_reservation(
                            crate::session::LifecycleOperation::Capture,
                            Instance::LIFECYCLE_RESERVATION_TTL,
                            crate::time::Timestamp::now(),
                        )
                        .map_err(anyhow::Error::from)
                });
                let generation = match generation {
                    Err(error)
                        if conversation_changed
                            && error
                                .downcast_ref::<crate::session::LifecycleReservationError>()
                                == Some(&crate::session::LifecycleReservationError::Superseded) =>
                    {
                        // Cancel without a write, then retain the existing
                        // same-lifecycle CAS-loss rollback and env reconcile.
                        return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
                    }
                    result => result?,
                };
                Some((lock, generation))
            };
            let result = if update.confirms_omp_pin {
                let SessionIdGuard::OmpGeneration(generation) = &update.observation.guard else {
                    unreachable!("OMP pin confirmations require a generation guard");
                };
                Instance::persist_omp_pin_confirmation(
                    storage,
                    &update.id,
                    &update.sid,
                    generation,
                    selection.as_deref_mut(),
                )
            } else {
                persist_conversation_observation_to_store(
                    storage,
                    &update.id,
                    &update.observation,
                    &update.expected_prior,
                    selection.as_deref_mut(),
                )
            };
            if let Some((_lock, generation)) = ownership {
                storage.update(|instances, _| {
                    let instance = instances
                        .iter_mut()
                        .find(|instance| instance.id == update.id)
                        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
                    if !instance.release_lifecycle_reservation_if_owned(
                        crate::session::LifecycleOperation::Capture,
                        generation,
                    ) {
                        return Err(crate::session::LifecycleReservationError::Superseded.into());
                    }
                    Ok(())
                })?;
                capture_generations.push((update.id.clone(), generation));
            }
            result
        });
        let outcome = match persisted {
            Ok(outcome) => outcome,
            Err(error) => {
                request_poller_retry(instances, &update.id);
                if matches!(stores, CaptureStorage::Scoped(_)) {
                    return Err(error);
                }
                tracing::warn!(target: "session.sync", instance = %update.id, %error, "capture persistence failed");
                CaptureCommit::unapplied(SidWrite::Failed)
            }
        };
        match outcome.outcome {
            // Acknowledged once its transcript path is stored, in the loop below.
            SidWrite::Applied => {
                to_apply.push((update, outcome.failed_sid));
            }
            SidWrite::OwnershipConflict => {
                // The owner holds this sid until it releases it, and the loser
                // only offers a new value when its pane publishes one, so
                // re-arming here would rewrite the whole registry under flock on
                // every tick for a claim that keeps losing. Acknowledge, and leave
                // a trace: without one, a refused pane is indistinguishable from
                // one that never published.
                tracing::debug!(
                    target: "session.sync",
                    instance = %update.id,
                    sid = %update.sid,
                    "capture claim refused: another row durably owns this sid",
                );
                acknowledge_poller_observation_for(instances, &update.id, &update.observation);
                filtered_ids.insert(update.id.clone());
            }
            SidWrite::Skipped | SidWrite::PinnedForeign => {
                match stores.with_store(&update.profile, |storage| {
                    reload_skipped_from_disk(storage, &update.id)
                }) {
                    Ok(rb) => {
                        if rb.conversation.session_id.as_deref() != Some(update.sid.as_str()) {
                            acknowledge_poller_observation_for(
                                instances,
                                &update.id,
                                &update.observation,
                            );
                        }
                        to_rollback.push(rb);
                    }
                    Err(error) => {
                        if matches!(stores, CaptureStorage::Scoped(_)) {
                            return Err(error);
                        }
                        tracing::warn!(target: "session.sync", instance = %update.id, %error, "Skipped reload failed; deferring env reconcile");
                    }
                }
            }
            SidWrite::Failed => {
                request_poller_retry(instances, &update.id);
                filtered_ids.insert(update.id.clone());
            }
        }
    }
    for (id, generation) in &capture_generations {
        if let Some(inst) = instances.iter_mut().find(|instance| instance.id == *id) {
            inst.lifecycle_generation = *generation;
            inst.lifecycle_reservation = None;
        }
    }

    for (update, failed_sid) in &mut to_apply {
        if let Some(inst) = instances.iter_mut().find(|i| i.id == update.id) {
            inst.apply_conversation_observation(&update.observation);
            inst.resume_probe_failed_sid = failed_sid.take();
            if update.confirms_omp_pin || update.completes_fork {
                // This typed confirmation consumes only the intent, not its durable binding.
                inst.resume_intent = ResumeIntent::Default;
            }
            if update.completes_fork {
                inst.resume_binding = None;
            }
            // The conversation CAS already stored a path that names the same file.
            let path_committed_with_sid = matches!(
                &update.observation.guard,
                SessionIdGuard::InstanceSidecar {
                    transcript: Some(path)
                } if update.observation.pi_session_path.as_deref() == Some(path.as_str())
            );
            if path_committed_with_sid
                || stores.persist_pi_observation(
                    inst,
                    &update.observation,
                    selection.as_deref_mut(),
                )?
            {
                acknowledge_poller_observation(inst, &update.observation);
            }
        }
    }
    for rb in &to_rollback {
        if let Some(inst) = instances.iter_mut().find(|i| i.id == rb.id) {
            let update = updates
                .iter()
                .find(|update| update.id == rb.id && !update.confirms_omp_pin);
            let stale_same_sid = update.is_some_and(|update| {
                rb.conversation.session_id.as_deref() == Some(update.sid.as_str())
                    && update.observation.execution != rb.conversation.active
            });
            if stale_same_sid {
                acknowledge_poller_observation(inst, &update.unwrap().observation);
            }
            inst.adopt_conversation_state(rb.conversation.clone());
            inst.resume_probe_failed_sid = rb.disk_failed_sid.clone();
            inst.omp_capture_generation = rb.disk_omp_capture_generation.clone();
            if let Some(update) = update {
                if !stale_same_sid
                    && stores.persist_pi_observation(
                        inst,
                        &update.observation,
                        selection.as_deref_mut(),
                    )?
                {
                    acknowledge_poller_observation(inst, &update.observation);
                }
            }
        }
    }

    publish_tmux_env(instances, &to_apply, &to_rollback, &filtered_ids);

    Ok(SessionIdSyncOutcome {
        applied: path_only_applied
            .into_iter()
            .chain(to_apply.into_iter().map(|(update, _)| update.id.clone()))
            .collect(),
        rolled_back: to_rollback.into_iter().map(|r| r.id).collect(),
        filtered: filtered_ids.into_iter().collect(),
        lifecycle_advanced: capture_generations
            .iter()
            .map(|(id, _)| id.clone())
            .collect(),
    })
}

/// Bound for a non-attaching CLI launch (`aoe session start` / import
/// `--launch`) to wait for its poller. Covers the poller's first few ~2s
/// ticks (`POLL_INITIAL_INTERVAL`) while keeping the foreground bounded.
pub(crate) const CLI_SESSION_ID_CAPTURE_TIMEOUT: Duration = Duration::from_secs(8);

/// How often the bounded CLI capture re-drains the poller while waiting. Short
/// enough to land the id promptly once the poller observes it, coarse enough
/// not to busy-spin the storage flock between the poller's ~2s ticks.
const CLI_CAPTURE_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Bounded, blocking post-launch capture of `agent_session_id` for the CLI
/// one-shot launch paths.
///
/// The TUI event loop and the `aoe serve` daemon drain each instance's
/// session-id poller on every tick; a bare CLI launch has no such loop, so for
/// a capture-deferred agent (every resume-capable agent except claude and
/// preassigned opencode) the poller-observed id was never persisted and
/// resume/recovery silently broke. `finalize_launch` has already started the
/// poller by the time this runs, so this simply drives the SAME
/// [`drain_and_persist_session_ids`] path the TUI/daemon use, on a
/// single-instance slice, until the id lands or `timeout` elapses. A
/// preallocated Pi id counts as landed only once its transcript path is stored,
/// since the extension publishes the id first.
///
/// Instances with no poller (`ResumeStrategy::Unsupported`, a sandboxed agent
/// whose container is not up, or a budget-exhausted poller) impose no wait.
/// Every poller-backed exit stops and joins the producer, whose Stop boundary
/// performs one final poll, then drains the resulting correction before the
/// one-shot CLI drops the instance.
///
/// Called only from CLI one-shot paths. When `notify` is set it prints a
/// one-line waiting notice after ~1s; parallel `restart --all` workers pass
/// `false` so their notices do not interleave. The timeout note is always
/// printed when the final poll still produced no session id.
pub(crate) fn capture_launched_session_id_blocking(
    inst: &mut Instance,
    file_watch: &Arc<FileWatchService>,
    timeout: Duration,
    notify: bool,
) {
    capture_launched_session_id_with_wait(inst, file_watch, timeout, notify, std::thread::sleep);
}

fn capture_launched_session_id_with_wait(
    inst: &mut Instance,
    file_watch: &Arc<FileWatchService>,
    timeout: Duration,
    notify: bool,
    mut wait: impl FnMut(Duration),
) {
    if inst.capture_poller.handle().is_none() {
        return;
    }

    let start = Instant::now();
    let deadline = start + timeout;
    let mut notified = false;
    // A preallocated Pi id (a fork child's) is known before Pi publishes its
    // transcript path, which a restart needs for `--session`, so wait until
    // that path is stored. A known id of any other agent gives nothing to wait for.
    let path_pending = inst.pi_session_path.is_none()
        && inst.agent_session_binding.as_ref().is_some_and(|binding| {
            binding.provenance == crate::session::ConversationProvenance::Preallocated
        })
        && inst.uses_pi_session_sidecar();
    loop {
        // Reuse the fleet drain on a one-element slice. Each pass empties the
        // receiver and keeps its newest observation, so a correction queued
        // behind an obsolete value wins without an intermediate CAS write.
        // Intentionally sleepless: a pass only re-loops while it consumed a real
        // observation, and the producer poller's own poll cadence bounds how
        // fast the channel refills, so the burst self-terminates on an empty
        // channel before the outer sleep below.
        while drain_and_persist_session_ids(std::slice::from_mut(inst), file_watch).touched()
            && Instant::now() < deadline
        {}
        if (inst.agent_session_id.is_some() && (!path_pending || inst.pi_session_path.is_some()))
            || Instant::now() >= deadline
        {
            break;
        }
        if notify && !notified && start.elapsed() >= Duration::from_secs(1) {
            let awaited = if inst.agent_session_id.is_some() {
                "transcript path"
            } else {
                "session id"
            };
            eprintln!(
                "{} is up; waiting for it to report its {awaited}…",
                inst.tool
            );
            notified = true;
        }
        wait(CLI_CAPTURE_POLL_INTERVAL);
    }

    // Stop joins the producer and performs its final poll before this last
    // drain, closing the drop-time window where `/clear` or `/new` could queue
    // a replacement sid after the apparent success above.
    inst.stop_and_flush_poller();
    if inst.agent_session_id.is_none() {
        let title: String = inst.title.chars().filter(|c| !c.is_control()).collect();
        eprintln!(
            "Note: session \"{}\" ({}) did not report a session id in time; resume stays unavailable until the TUI or `aoe serve` observes it.",
            title, inst.tool
        );
        tracing::warn!(
            target: "session.sync",
            instance = %inst.id,
            tool = %inst.tool,
            "CLI launch timed out waiting for agent_session_id; resume stays unavailable until a TUI or daemon re-observes it via its own poller",
        );
    }
}

/// Lease one poller's newest observation from its sticky mailbox.
fn drain_poller(inst: &Instance) -> Option<SessionIdObservation> {
    let arc = inst.capture_poller.handle()?;
    let mut guard = match arc.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            tracing::warn!(
                target: "session.sync",
                instance = %inst.id,
                "session_id_poller mutex poisoned; recovering inner guard",
            );
            poisoned.into_inner()
        }
    };
    guard
        .latest_observation()
        .map(|(_instance_id, observation)| observation)
}

/// Drain newly queued observations into the sticky mailbox, then test the pending one without
/// cloning it. The predicate sees only the newest observation.
pub(crate) fn pending_poller_observation_matches(
    inst: &Instance,
    predicate: impl FnOnce(&SessionIdObservation) -> bool,
) -> bool {
    let Some(arc) = inst.capture_poller.handle() else {
        return false;
    };
    let mut guard = match arc.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            tracing::warn!(
                target: "session.sync",
                instance = %inst.id,
                "session_id_poller mutex poisoned; recovering inner guard",
            );
            poisoned.into_inner()
        }
    };
    guard.pending_observation_matches(predicate)
}

fn acknowledge_poller_observation(inst: &Instance, observation: &SessionIdObservation) {
    let Some(poller) = inst.capture_poller.handle() else {
        return;
    };
    let expected = (inst.id.clone(), observation.clone());
    match poller.lock() {
        Ok(mut guard) => {
            guard.acknowledge_observation(&expected);
        }
        Err(poisoned) => {
            tracing::warn!(
                target: "session.sync",
                instance = %inst.id,
                "session_id_poller mutex poisoned while acknowledging observation; recovering inner guard",
            );
            poisoned.into_inner().acknowledge_observation(&expected);
        }
    }
}

fn acknowledge_poller_observation_for(
    instances: &[Instance],
    id: &str,
    observation: &SessionIdObservation,
) {
    if let Some(inst) = instances.iter().find(|inst| inst.id == id) {
        acknowledge_poller_observation(inst, observation);
    }
}

fn request_poller_retry(instances: &[Instance], id: &str) {
    let Some(poller) = instances
        .iter()
        .find(|inst| inst.id == id)
        .and_then(|inst| inst.capture_poller.handle())
    else {
        return;
    };
    match poller.lock() {
        Ok(guard) => guard.retry_last_observation(),
        Err(poisoned) => {
            tracing::warn!(
                target: "session.sync",
                instance = %id,
                "session_id_poller mutex poisoned while requesting retry; recovering inner guard",
            );
            poisoned.into_inner().retry_last_observation();
        }
    }
}

fn observation_matches_conversation(
    instance: &Instance,
    observation: &SessionIdObservation,
    sid: &str,
) -> bool {
    match (
        observation.source(),
        instance.agent_session_binding.as_ref(),
    ) {
        (Some(source), Some(binding)) => {
            binding.session_id == sid
                && binding.execution.as_ref() == Some(source)
                && binding.transcript_path == observation.transcript_path
                && binding.provenance == crate::session::ConversationProvenance::Observed
        }
        (None, binding) => binding.is_none_or(|binding| binding.execution.is_none()),
        _ => false,
    }
}

fn persist_conversation_observation_to_store(
    storage: &dyn SessionStore,
    instance_id: &str,
    observation: &SessionIdObservation,
    expected: &ConversationState,
    selection: Option<&mut [u8; 32]>,
) -> anyhow::Result<CaptureCommit> {
    use crate::session::poller::SessionIdGuard;

    let session_id = observation.sid.as_str();
    if validated_session_id(session_id.to_string()).is_none() {
        return Ok(CaptureCommit::unapplied(SidWrite::Failed));
    }
    if observation.execution != expected.active {
        return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
    }
    let binding = observation.conversation_binding();
    let mut next_selection = None;
    let committed = storage.update(|instances, _| {
        let Some(index) = instances
            .iter()
            .position(|instance| instance.id == instance_id)
        else {
            return Ok(CaptureCommit::unapplied(SidWrite::Failed));
        };
        let instance = &instances[index];
        if let Some(expected) = selection.as_deref() {
            if instance.native_preparation_selection()? != *expected {
                return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
            }
        }
        if !expected.matches(instance) {
            return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
        }
        let Some(completes_fork) = crate::session::instance::fork_capture_gate(
            &instance.resume_intent,
            expected,
            session_id,
        ) else {
            return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
        };
        match &observation.guard {
            SessionIdGuard::OmpGeneration(generation)
                if instance.omp_capture_generation.as_ref() != Some(generation) =>
            {
                return Ok(CaptureCommit::unapplied(SidWrite::Skipped))
            }
            SessionIdGuard::OmpLegacy if instance.omp_capture_generation.is_some() => {
                return Ok(CaptureCommit::unapplied(SidWrite::Skipped))
            }
            _ => {}
        }
        if let ResumeIntent::Use(pinned) = &instance.resume_intent {
            if pinned != session_id {
                return Ok(CaptureCommit::unapplied(SidWrite::PinnedForeign));
            }
            if instance.resume_binding.as_ref().is_some_and(|target| {
                target.execution.as_ref()
                    != binding
                        .as_ref()
                        .and_then(|binding| binding.execution.as_ref())
            }) {
                return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
            }
        }
        if instance.is_capture_excluded(session_id, observation.source()) {
            return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
        }
        let owns = |sid: Option<&str>, owner: Option<&crate::session::ConversationBinding>| {
            sid == Some(session_id)
                && crate::session::capture::owner_excludes(observation.source(), owner, session_id)
        };
        let conflict = instances.iter().any(|peer| {
            peer.id != instance_id
                && (owns(
                    peer.agent_session_id.as_deref(),
                    peer.agent_session_binding.as_ref(),
                ) || peer.prior_tool_session_ids.values().any(|parked| {
                    owns(
                        parked.agent_session_id.as_deref(),
                        parked.agent_session_binding.as_ref(),
                    )
                }))
        });
        // Read before the conflict verdict: a pin confirmation is not a fresh
        // claim, so it keeps the retryable outcome instead of becoming one.
        let confirms_pin = observation.confirms_omp_pin(&instance.resume_intent);
        if conflict {
            // A peer durably owns this sid, so the publication is a conflict to
            // retry rather than a divergence to abandon. A pin confirmation is
            // exempt: the row armed the pin and must be able to re-prove it.
            return Ok(CaptureCommit::unapplied(if confirms_pin {
                SidWrite::Skipped
            } else {
                SidWrite::OwnershipConflict
            }));
        }
        let new_conversation = instance.agent_session_id.as_deref() != Some(session_id);
        let instance = &mut instances[index];
        instance.apply_conversation_observation(observation);
        if new_conversation {
            instance.resume_probe_failed_sid = None;
        }
        if confirms_pin || completes_fork {
            instance.resume_intent = ResumeIntent::Default;
            instance.resume_binding = None;
        }
        if selection.is_some() {
            next_selection = Some(instance.native_preparation_selection()?);
        }
        Ok(CaptureCommit {
            outcome: SidWrite::Applied,
            failed_sid: instance.resume_probe_failed_sid.clone(),
        })
    })?;
    if committed.outcome == SidWrite::Applied {
        if let (Some(selection), Some(next)) = (selection, next_selection) {
            *selection = next;
        }
    }
    Ok(committed)
}

fn reload_skipped_from_disk(storage: &dyn SessionStore, id: &str) -> anyhow::Result<Rollback> {
    let disk_inst = storage
        .load()?
        .into_iter()
        .find(|i| i.id == id)
        .ok_or(crate::session::LifecycleReservationError::Superseded)?;
    Ok(Rollback {
        id: id.to_string(),
        conversation: disk_inst.conversation_state(),
        disk_failed_sid: disk_inst.resume_probe_failed_sid,
        disk_omp_capture_generation: disk_inst.omp_capture_generation,
    })
}

fn publish_tmux_env(
    instances: &[Instance],
    to_apply: &[(&Update, Option<String>)],
    to_rollback: &[Rollback],
    filtered_ids: &HashSet<String>,
) {
    let touched_count = to_apply.len() + to_rollback.len() + filtered_ids.len();
    let mut set_batch: Vec<(String, String, String)> = Vec::with_capacity(touched_count);
    let mut unset_batch: Vec<(String, String)> = Vec::with_capacity(touched_count);

    let touched_ids = to_apply
        .iter()
        .map(|(update, _)| update.id.as_str())
        .chain(to_rollback.iter().map(|r| r.id.as_str()))
        .chain(filtered_ids.iter().map(|s| s.as_str()));

    for id in touched_ids {
        let Some(inst) = instances.iter().find(|i| i.id == id) else {
            continue;
        };
        let tmux_name = match inst.tmux_env_session_name() {
            Some(name) => name,
            None => continue,
        };
        // Re-assert the instance-id alongside the captured sid: this publish
        // replaced the poller's on_change pre-CAS publish (which wrote both
        // keys), and `build_exclusion_set` can only attribute a captured sid
        // to its owner when AOE_INSTANCE_ID is present on the same session.
        set_batch.push((
            tmux_name.clone(),
            crate::tmux::env::AOE_INSTANCE_ID_KEY.to_string(),
            inst.id.clone(),
        ));
        match &inst.agent_session_id {
            Some(sid) => set_batch.push((
                tmux_name,
                crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY.to_string(),
                sid.clone(),
            )),
            None => unset_batch.push((
                tmux_name,
                crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY.to_string(),
            )),
        }
    }

    if !set_batch.is_empty() {
        let refs: Vec<(&str, &str, &str)> = set_batch
            .iter()
            .map(|(s, k, v)| (s.as_str(), k.as_str(), v.as_str()))
            .collect();
        if let Err(e) = crate::tmux::env::set_hidden_env_batch(&refs) {
            tracing::warn!(target: "session.sync", "Post-CAS env publish failed: {e}");
        }
    }
    if !unset_batch.is_empty() {
        let refs: Vec<(&str, &str)> = unset_batch
            .iter()
            .map(|(s, k)| (s.as_str(), k.as_str()))
            .collect();
        if let Err(e) = crate::tmux::env::remove_hidden_env_batch(&refs) {
            tracing::warn!(target: "session.sync", "Post-CAS env unset failed: {e}");
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_watch::FileWatchService;
    use crate::session::poller::SessionPoller;
    use crate::session::storage::Storage;
    use crate::session::test_support::EnvGuard;
    use crate::session::{GroupTree, Instance};
    use serial_test::serial;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use tempfile::{tempdir, TempDir};

    /// Points `HOME` (and, on Linux/macOS, `XDG_CONFIG_HOME`) at `temp`
    /// for the current test body. See [`crate::session::test_support`]:
    /// the snapshot/restore is `EnvGuard`'s, so a non-UTF-8 prior value
    /// round-trips instead of being dropped (#2751).
    fn storage_home_guard(temp: &TempDir) -> EnvGuard {
        let pairs: Vec<(&'static str, PathBuf)> = vec![
            ("HOME", temp.path().to_path_buf()),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ("XDG_CONFIG_HOME", temp.path().join(".config")),
        ];
        EnvGuard::set(&pairs)
    }

    fn seed_instance_on_disk(profile: &str, inst: &Instance) {
        let storage = Storage::new_unwatched(profile).unwrap();
        let on_disk = inst.clone();
        storage
            .update(|i, g| {
                *i = vec![on_disk.clone()];
                *g = GroupTree::new_with_groups(std::slice::from_ref(&on_disk), &[])
                    .get_all_groups();
                Ok(())
            })
            .unwrap();
    }

    #[test]
    #[serial]
    fn drain_commit_binds_a_minting_forks_child_and_refuses_its_parent() {
        const PARENT: &str = "019342ab-1234-7def-8901-abcdef000001";
        const CHILD: &str = "019342ab-1234-7def-8901-abcdef012345";
        let temp = tempdir().unwrap();
        let _home = storage_home_guard(&temp);
        let profile = "sync-fork-child";
        let mut inst = Instance::new("fork", "/tmp/x");
        inst.source_profile = profile.into();
        inst.resume_intent = ResumeIntent::Fork {
            from: PARENT.into(),
        };
        inst.resume_binding = Some(crate::session::ConversationBinding {
            session_id: PARENT.into(),
            execution: None,
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        });
        seed_instance_on_disk(profile, &inst);
        let storage = Storage::new_unwatched(profile).unwrap();
        let expected = inst.conversation_state();
        let commit = |sid: &str| {
            persist_conversation_observation_to_store(
                &storage,
                &inst.id,
                &SessionIdObservation::unguarded(sid.to_owned()),
                &expected,
                None,
            )
            .unwrap()
            .outcome
        };

        assert_eq!(commit(PARENT), SidWrite::Skipped);
        assert!(matches!(
            storage.load().unwrap()[0].resume_intent,
            ResumeIntent::Fork { .. }
        ));
        assert_eq!(commit(CHILD), SidWrite::Applied);
        let row = storage.load().unwrap().remove(0);
        assert_eq!(row.agent_session_id.as_deref(), Some(CHILD));
        assert_eq!(row.resume_intent, ResumeIntent::Default);
        assert!(row.resume_binding.is_none());
    }

    #[test]
    #[serial]
    fn drain_clears_a_live_minting_forks_intent_on_its_child_only() {
        const PARENT: &str = "019342ab-1234-7def-8901-abcdef000001";
        const CHILD: &str = "019342ab-1234-7def-8901-abcdef012345";
        let temp = tempdir().unwrap();
        let _home = storage_home_guard(&temp);
        let profile = "sync-fork-drain";
        let mut inst = Instance::new("fork", "/tmp/x");
        inst.tool = "codex".into();
        inst.source_profile = profile.into();
        inst.agent_session_id = None;
        inst.resume_intent = ResumeIntent::Fork {
            from: PARENT.into(),
        };
        inst.resume_binding = Some(crate::session::ConversationBinding {
            session_id: PARENT.into(),
            execution: None,
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        });
        seed_instance_on_disk(profile, &inst);

        let file_watch = FileWatchService::noop();
        attach_poller_with_update(&mut inst, PARENT);
        drain_and_persist_session_ids(std::slice::from_mut(&mut inst), &file_watch);
        assert!(matches!(inst.resume_intent, ResumeIntent::Fork { .. }));

        attach_poller_with_update(&mut inst, CHILD);
        drain_and_persist_session_ids(std::slice::from_mut(&mut inst), &file_watch);
        assert_eq!(inst.agent_session_id.as_deref(), Some(CHILD));
        assert_eq!(inst.resume_intent, ResumeIntent::Default);
        assert!(inst.resume_binding.is_none());
        let row = Storage::new_unwatched(profile)
            .unwrap()
            .load()
            .unwrap()
            .remove(0);
        assert_eq!(row.agent_session_id.as_deref(), Some(CHILD));
        assert_eq!(row.resume_intent, ResumeIntent::Default);
        assert!(row.resume_binding.is_none());
    }

    fn seed_instances_on_disk(profile: &str, insts: &[&Instance]) {
        let storage = Storage::new_unwatched(profile).unwrap();
        let owned: Vec<Instance> = insts.iter().map(|i| (*i).clone()).collect();
        storage
            .update(|i, g| {
                *i = owned.clone();
                *g = GroupTree::new_with_groups(&owned, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();
    }

    fn attach_poller_with_update(inst: &mut Instance, sid: &str) {
        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        poller.inject_test_update(&inst.id, sid);
        inst.capture_poller
            .set_handle(Some(Arc::new(Mutex::new(poller))));
    }

    fn attach_poller_with_omp_update(inst: &mut Instance, sid: &str, generation: &str) {
        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        let mut observation = crate::session::poller::SessionIdObservation::omp(
            sid.to_owned(),
            generation.to_owned(),
        );
        observation.execution = inst.active_execution.clone();
        if let Some(binding) = inst
            .active_execution
            .as_ref()
            .map(|active| active.binding.clone())
        {
            observation.scope_to(binding);
        }
        poller.inject_test_observation(&inst.id, observation);
        inst.capture_poller
            .set_handle(Some(Arc::new(Mutex::new(poller))));
    }

    fn attach_poller_with_legacy_omp_update(inst: &mut Instance, sid: &str) {
        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        poller.inject_test_omp_legacy_update(&inst.id, sid);
        inst.capture_poller
            .set_handle(Some(Arc::new(Mutex::new(poller))));
    }

    fn pinned_omp_instance(profile: &str, sid: &str, generation: &str) -> Instance {
        let mut inst = Instance::new("omp-pin-title", "/tmp/x");
        inst.source_profile = profile.to_string();
        inst.tool = "omp".to_string();
        inst.agent_session_id = Some(sid.to_string());
        inst.resume_intent = ResumeIntent::Use(sid.to_string());
        inst.omp_capture_generation = Some(generation.to_string());
        let execution = crate::session::ExecutionBinding {
            agent: "omp".into(),
            stores: vec!["/native-omp-store".into()],
            configuration: Vec::new(),
            cwd: "/tmp/x".into(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        };
        let binding = crate::session::ConversationBinding {
            session_id: sid.into(),
            execution: Some(execution.clone()),
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        };
        inst.agent_session_binding = Some(binding.clone());
        inst.resume_binding = Some(crate::session::ConversationBinding {
            provenance: crate::session::ConversationProvenance::Asserted,
            ..binding
        });
        inst.active_execution = Some(crate::session::instance::ActiveExecution {
            launch_id: uuid::Uuid::new_v4().to_string(),
            binding: execution,
            capture: None,
            container: None,
            container_cwd: None,
        });
        inst
    }

    #[test]
    #[serial]
    fn exact_omp_generation_confirmation_consumes_pin_idempotently() {
        for with_witness in [false, true] {
            let temp = tempdir().unwrap();
            let _guard = storage_home_guard(&temp);
            let profile = "sync-omp-pin-exact";
            let sid = "019342ab-1234-7def-8901-abcdef012340";
            let generation = "launch-exact";
            let mut inst = pinned_omp_instance(profile, sid, generation);
            let original_resume_binding = inst.resume_binding.clone();
            seed_instance_on_disk(profile, &inst);
            attach_poller_with_omp_update(&mut inst, sid, generation);

            let mut selection = inst.native_preparation_selection().unwrap();
            let original_selection = selection;
            let file_watch = FileWatchService::noop();
            let mut instances = vec![inst];
            let outcome = if with_witness {
                let storage = Storage::new_unwatched(profile).unwrap();
                let _lifecycle = storage
                    .acquire_instance_lifecycle_lock(&instances[0].id)
                    .unwrap();
                drain_and_persist_session_ids_lifecycle_locked(
                    &mut instances,
                    &storage,
                    Some(&mut selection),
                )
                .unwrap()
            } else {
                drain_and_persist_session_ids(&mut instances, &file_watch)
            };

            assert_eq!(outcome.applied, vec![instances[0].id.clone()]);
            assert_eq!(instances[0].resume_intent, ResumeIntent::Default);
            let disk = Storage::new_unwatched(profile).unwrap().load().unwrap();
            assert_eq!(disk[0].resume_intent, ResumeIntent::Default);
            assert_eq!(disk[0].resume_binding, original_resume_binding);
            assert_eq!(
                instances[0].conversation_state(),
                disk[0].conversation_state()
            );
            if with_witness {
                assert_ne!(selection, original_selection);
                assert_eq!(selection, disk[0].native_preparation_selection().unwrap());
                assert_eq!(
                    selection,
                    instances[0].native_preparation_selection().unwrap()
                );
            }
            let acknowledged = drain_and_persist_session_ids(&mut instances, &file_watch);
            assert!(!acknowledged.touched());

            attach_poller_with_omp_update(&mut instances[0], sid, generation);
            let repeated = drain_and_persist_session_ids(&mut instances, &file_watch);
            assert!(!repeated.touched());
            let disk = Storage::new_unwatched(profile).unwrap().load().unwrap();
            assert_eq!(disk[0].resume_intent, ResumeIntent::Default);
        }
    }

    #[test]
    #[serial]
    fn stale_omp_generation_does_not_consume_pin() {
        for with_witness in [false, true] {
            let temp = tempdir().unwrap();
            let _guard = storage_home_guard(&temp);
            let profile = "sync-omp-pin-stale";
            let sid = "019342ab-1234-7def-8901-abcdef012341";
            let mut inst = pinned_omp_instance(profile, sid, "launch-current");
            seed_instance_on_disk(profile, &inst);
            attach_poller_with_omp_update(&mut inst, sid, "launch-stale");

            let mut selection = inst.native_preparation_selection().unwrap();
            let original_selection = selection;
            let file_watch = FileWatchService::noop();
            let mut instances = vec![inst];
            let outcome = if with_witness {
                let storage = Storage::new_unwatched(profile).unwrap();
                let _lifecycle = storage
                    .acquire_instance_lifecycle_lock(&instances[0].id)
                    .unwrap();
                drain_and_persist_session_ids_lifecycle_locked(
                    &mut instances,
                    &storage,
                    Some(&mut selection),
                )
                .unwrap()
            } else {
                drain_and_persist_session_ids(&mut instances, &file_watch)
            };

            assert_eq!(outcome.rolled_back, vec![instances[0].id.clone()]);
            assert_eq!(
                instances[0].resume_intent,
                ResumeIntent::Use(sid.to_string())
            );
            let disk = Storage::new_unwatched(profile).unwrap().load().unwrap();
            assert_eq!(disk[0].resume_intent, ResumeIntent::Use(sid.to_string()));
            if with_witness {
                assert_eq!(selection, original_selection);
                assert_eq!(selection, disk[0].native_preparation_selection().unwrap());
            }
        }
    }

    #[test]
    #[serial]
    fn legacy_omp_observation_does_not_consume_pin() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-omp-pin-legacy";
        let sid = "019342ab-1234-7def-8901-abcdef012342";
        let mut inst = pinned_omp_instance(profile, sid, "launch-current");
        seed_instance_on_disk(profile, &inst);
        attach_poller_with_legacy_omp_update(&mut inst, sid);

        let mut instances = vec![inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());

        assert!(!outcome.touched());
        assert_eq!(
            instances[0].resume_intent,
            ResumeIntent::Use(sid.to_string())
        );
        assert_eq!(
            Storage::new_unwatched(profile).unwrap().load().unwrap()[0].resume_intent,
            ResumeIntent::Use(sid.to_string())
        );
    }

    #[test]
    #[serial]
    fn unguarded_observation_does_not_consume_omp_pin() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-omp-pin-unguarded";
        let sid = "019342ab-1234-7def-8901-abcdef012349";
        let mut inst = pinned_omp_instance(profile, sid, "launch-current");
        seed_instance_on_disk(profile, &inst);
        attach_poller_with_update(&mut inst, sid);

        let mut instances = vec![inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());

        assert!(!outcome.touched());
        assert_eq!(
            instances[0].resume_intent,
            ResumeIntent::Use(sid.to_string())
        );
        assert_eq!(
            Storage::new_unwatched(profile).unwrap().load().unwrap()[0].resume_intent,
            ResumeIntent::Use(sid.to_string())
        );
    }

    #[test]
    #[serial]
    fn contradictory_omp_observation_does_not_consume_pin() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-omp-pin-mismatch";
        let sid = "019342ab-1234-7def-8901-abcdef012343";
        let other_sid = "019342ab-1234-7def-8901-abcdef012344";
        let generation = "launch-current";
        let mut inst = pinned_omp_instance(profile, sid, generation);
        seed_instance_on_disk(profile, &inst);
        attach_poller_with_omp_update(&mut inst, other_sid, generation);

        let mut instances = vec![inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());

        assert_eq!(outcome.filtered, vec![instances[0].id.clone()]);
        assert_eq!(
            instances[0].resume_intent,
            ResumeIntent::Use(sid.to_string())
        );
        assert_eq!(
            Storage::new_unwatched(profile).unwrap().load().unwrap()[0].resume_intent,
            ResumeIntent::Use(sid.to_string())
        );
    }

    #[test]
    #[serial]
    fn omp_pin_requires_binding_and_current_typed_generation() {
        let sid = "019342ab-1234-7def-8901-abcdef012340";
        for case in ["unbound", "stale", "legacy"] {
            let temp = tempdir().unwrap();
            let _guard = storage_home_guard(&temp);
            let profile = "sync-omp-pin-negative";
            let mut inst = pinned_omp_instance(profile, sid, "launch-current");
            if case == "unbound" {
                inst.agent_session_binding = None;
                inst.resume_binding = None;
                inst.active_execution = None;
            }
            let expected = inst.conversation_state();
            seed_instance_on_disk(profile, &inst);
            match case {
                "legacy" => attach_poller_with_legacy_omp_update(&mut inst, sid),
                "stale" => attach_poller_with_omp_update(&mut inst, sid, "launch-stale"),
                _ => attach_poller_with_omp_update(&mut inst, sid, "launch-current"),
            }
            let mut instances = vec![inst];
            let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());
            assert!(outcome.applied.is_empty(), "{case}");
            assert_eq!(instances[0].conversation_state(), expected, "{case}");
            assert_eq!(
                Storage::new_unwatched(profile).unwrap().load().unwrap()[0].conversation_state(),
                expected,
                "{case}"
            );
            assert_eq!(
                instances[0].resume_intent,
                ResumeIntent::Use(sid.into()),
                "{case}"
            );
        }
    }

    #[test]
    #[serial]
    fn omp_pin_confirmation_cas_loss_retries_sticky_observation() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-omp-pin-retry";
        let sid = "019342ab-1234-7def-8901-abcdef012345";
        let generation = "launch-observed";
        let mut inst = pinned_omp_instance(profile, sid, generation);
        let original = inst.conversation_state();
        seed_instance_on_disk(profile, &inst);
        let storage = Storage::new_unwatched(profile).unwrap();
        let peer_pin = "019342ab-1234-7def-8901-abcdef012348";
        storage
            .update(|instances, _groups| {
                instances[0].omp_capture_generation = Some("peer-launch".to_string());
                instances[0].resume_intent = ResumeIntent::Use(peer_pin.to_string());
                instances[0].resume_binding.as_mut().unwrap().session_id = peer_pin.into();
                Ok(())
            })
            .unwrap();
        attach_poller_with_omp_update(&mut inst, sid, generation);

        let file_watch = FileWatchService::noop();
        let mut instances = vec![inst];
        let lost = drain_and_persist_session_ids(&mut instances, &file_watch);
        assert_eq!(lost.rolled_back, vec![instances[0].id.clone()]);
        assert_eq!(
            instances[0].resume_intent,
            ResumeIntent::Use(peer_pin.to_string())
        );

        storage
            .update(|disk, _groups| {
                disk[0].omp_capture_generation = Some(generation.to_string());
                disk[0].resume_intent = ResumeIntent::Use(sid.to_string());
                disk[0].resume_binding = original.resume_binding.clone();
                Ok(())
            })
            .unwrap();
        instances[0].adopt_conversation_state(original);
        instances[0].omp_capture_generation = Some(generation.into());
        let retried = drain_and_persist_session_ids(&mut instances, &file_watch);
        assert_eq!(retried.applied, vec![instances[0].id.clone()]);
        assert_eq!(instances[0].resume_intent, ResumeIntent::Default);
        let disk = storage.load().unwrap();
        assert_eq!(disk[0].resume_intent, ResumeIntent::Default);
    }

    #[test]
    #[serial]
    fn stale_omp_generation_cannot_persist_after_restart() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-omp-generation";
        let stale_generation = "launch-a";
        let current_generation = "launch-b";
        let stale_sid = "019342ab-1234-7def-8901-abcdef012345";

        let mut inst = Instance::new("omp-generation-title", "/tmp/x");
        inst.source_profile = profile.to_string();
        inst.tool = "omp".to_string();
        inst.omp_capture_generation = Some(stale_generation.to_string());
        seed_instance_on_disk(profile, &inst);
        Storage::new_unwatched(profile)
            .unwrap()
            .update(|instances, _groups| {
                instances[0].omp_capture_generation = Some(current_generation.to_string());
                Ok(())
            })
            .unwrap();
        attach_poller_with_omp_update(&mut inst, stale_sid, stale_generation);

        let file_watch = FileWatchService::noop();
        let mut instances = vec![inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);

        assert!(outcome.applied.is_empty());
        assert_eq!(outcome.rolled_back, vec![instances[0].id.clone()]);
        assert_eq!(instances[0].agent_session_id, None);
        assert_eq!(
            instances[0].omp_capture_generation.as_deref(),
            Some(current_generation)
        );
        let disk = Storage::new_unwatched(profile).unwrap().load().unwrap();
        assert_eq!(disk[0].agent_session_id, None);
        let legacy_sid = "019342ab-1234-7def-8901-abcdef012346";
        attach_poller_with_legacy_omp_update(&mut instances[0], legacy_sid);
        let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);
        assert_eq!(outcome.rolled_back, vec![instances[0].id.clone()]);
        assert_eq!(instances[0].agent_session_id, None);
        let disk = Storage::new_unwatched(profile).unwrap().load().unwrap();
        assert_eq!(disk[0].agent_session_id, None);
    }

    #[test]
    #[serial]
    fn disk_generation_accepts_typed_observation_when_memory_is_stale() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-omp-disk-authority";
        let current_generation = "launch-current";
        let sid = "019342ab-1234-7def-8901-abcdef012347";

        let mut inst = Instance::new("omp-disk-authority-title", "/tmp/x");
        inst.source_profile = profile.to_string();
        inst.tool = "omp".to_string();
        inst.omp_capture_generation = Some("launch-stale-memory".to_string());
        seed_instance_on_disk(profile, &inst);
        Storage::new_unwatched(profile)
            .unwrap()
            .update(|instances, _groups| {
                instances[0].omp_capture_generation = Some(current_generation.to_string());
                Ok(())
            })
            .unwrap();
        attach_poller_with_omp_update(&mut inst, sid, current_generation);

        let file_watch = FileWatchService::noop();
        let mut instances = vec![inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);

        assert_eq!(outcome.applied, vec![instances[0].id.clone()]);
        assert_eq!(instances[0].agent_session_id.as_deref(), Some(sid));
        let disk = Storage::new_unwatched(profile).unwrap().load().unwrap();
        assert_eq!(disk[0].agent_session_id.as_deref(), Some(sid));
    }

    #[test]
    #[serial]
    fn drain_preserves_failed_marker_when_same_sid_is_qualified() {
        let sid = "019342ab-1234-7def-8901-abcdef012345";
        let other_sid = "019342aa-2222-7eee-8fff-aaaabbbbcccc";
        for (case, qualified, prior_binding, captured_sid) in [
            ("qualified-replay", true, "observed", sid),
            ("binding-enrichment", true, "missing", sid),
            ("asserted-qualification", true, "asserted", sid),
            ("source-less-replay", false, "observed", sid),
            ("different-sid", true, "observed", other_sid),
        ] {
            let temp = tempdir().unwrap();
            let _guard = storage_home_guard(&temp);
            let profile = "sync-failed-marker";
            let generation = "failed-generation";
            let mut inst = pinned_omp_instance(profile, sid, generation);
            inst.resume_intent = ResumeIntent::Default;
            inst.resume_binding = None;
            match prior_binding {
                "missing" => inst.agent_session_binding = None,
                "asserted" => {
                    inst.agent_session_binding.as_mut().unwrap().provenance =
                        crate::session::ConversationProvenance::Asserted;
                }
                _ => {}
            }
            inst.resume_probe_failed_sid = Some(sid.into());
            seed_instance_on_disk(profile, &inst);
            if qualified {
                attach_poller_with_omp_update(&mut inst, captured_sid, generation);
            } else {
                attach_poller_with_update(&mut inst, captured_sid);
            }
            let mut instances = vec![inst];

            let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());

            assert!(outcome.filtered.is_empty(), "{case}");
            assert!(outcome.rolled_back.is_empty(), "{case}");
            let disk = Storage::new_unwatched(profile).unwrap().load().unwrap();
            for row in [&instances[0], &disk[0]] {
                assert_eq!(
                    row.agent_session_id.as_deref(),
                    Some(captured_sid),
                    "{case}"
                );
                if qualified {
                    let binding = row.agent_session_binding.as_ref().unwrap();
                    assert_eq!(binding.session_id, captured_sid, "{case}");
                    assert_eq!(
                        binding.provenance,
                        crate::session::ConversationProvenance::Observed,
                        "{case}"
                    );
                }
                assert_eq!(
                    row.resume_probe_failed_sid.as_deref(),
                    (captured_sid == sid).then_some(sid),
                    "{case}"
                );
            }
        }
    }

    #[test]
    #[serial]
    fn omp_pin_confirmation_restores_durable_failed_marker_with_empty_memory_sid() {
        let sid = "019342ab-1234-7def-8901-abcdef012345";
        for memory_marker in [None, Some("stale-memory-marker")] {
            let temp = tempdir().unwrap();
            let _guard = storage_home_guard(&temp);
            let profile = "sync-omp-pin-failed-marker";
            let generation = "failed-generation";
            let mut inst = pinned_omp_instance(profile, sid, generation);
            inst.resume_probe_failed_sid = Some(sid.into());
            seed_instance_on_disk(profile, &inst);
            inst.agent_session_id = None;
            inst.agent_session_binding = None;
            inst.resume_probe_failed_sid = memory_marker.map(str::to_owned);
            attach_poller_with_omp_update(&mut inst, sid, generation);
            let mut instances = vec![inst];

            let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());

            assert_eq!(outcome.applied, vec![instances[0].id.clone()]);
            let disk = Storage::new_unwatched(profile).unwrap().load().unwrap();
            for row in [&instances[0], &disk[0]] {
                assert_eq!(row.agent_session_id.as_deref(), Some(sid));
                assert_eq!(row.resume_intent, ResumeIntent::Default);
                assert_eq!(row.resume_probe_failed_sid.as_deref(), Some(sid));
            }
            assert!(
                !drain_and_persist_session_ids(&mut instances, &FileWatchService::noop()).touched()
            );
        }
    }

    #[test]
    #[serial]
    fn drain_applied_updates_memory_and_clears_failed_sid() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);

        let profile = "sync-applied";
        let mut inst = Instance::new("sync-applied-title", "/tmp/x");
        inst.source_profile = profile.to_string();
        inst.agent_session_id = None;
        inst.resume_probe_failed_sid = Some("old-failed".to_string());
        seed_instance_on_disk(profile, &inst);

        let fresh = "019342ab-1234-7def-8901-abcdef012345";
        attach_poller_with_update(&mut inst, fresh);

        let file_watch = FileWatchService::noop();
        let mut instances = vec![inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);

        assert_eq!(outcome.applied, vec![instances[0].id.clone()]);
        assert!(outcome.rolled_back.is_empty());
        assert!(outcome.filtered.is_empty());
        assert_eq!(instances[0].agent_session_id.as_deref(), Some(fresh));
        assert_eq!(instances[0].resume_probe_failed_sid, None);

        let storage = Storage::new_unwatched(profile).unwrap();
        let loaded = storage.load().unwrap();
        assert_eq!(loaded[0].agent_session_id.as_deref(), Some(fresh));
        assert_eq!(loaded[0].resume_probe_failed_sid, None);
    }

    /// Invalid, excluded, stopped-session and pin-contradicting observations (#2709) are
    /// filtered without touching the row.
    #[test]
    #[serial]
    fn drain_filters_rejected_observations_and_leaves_state_unchanged() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let own = "019342ab-1234-7def-8901-aaaaaaaaaaaa";
        let peer = "019342ab-1234-7def-8901-bbbbbbbbbbbb";
        let excluded = "019342ab-1234-7def-8901-abcdef012345";
        let cases: [(&str, &str, fn(&mut Instance)); 4] = [
            ("validation", "bad sid!", |_| {}),
            ("excludes", excluded, |_| {}),
            ("stopped", peer, |inst| inst.status = Status::Stopped),
            ("use-pin", peer, |inst| {
                inst.resume_intent = ResumeIntent::Use(inst.agent_session_id.clone().unwrap())
            }),
        ];
        for (case, observed, configure) in cases {
            let profile = format!("sync-filtered-{case}");
            let mut inst = Instance::new("sync-filtered-title", "/tmp/x");
            inst.source_profile = profile.clone();
            inst.agent_session_id = Some(own.to_string());
            inst.retroactive_capture_excludes
                .insert(crate::session::ConversationBinding::unknown(
                    excluded.to_string(),
                ));
            configure(&mut inst);
            seed_instance_on_disk(&profile, &inst);
            attach_poller_with_update(&mut inst, observed);

            let file_watch = FileWatchService::noop();
            let mut instances = vec![inst];
            let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);

            assert_eq!(outcome.filtered, vec![instances[0].id.clone()], "{case}");
            assert!(outcome.applied.is_empty(), "{case}");
            assert!(outcome.rolled_back.is_empty(), "{case}");
            assert_eq!(
                instances[0].agent_session_id.as_deref(),
                Some(own),
                "{case}"
            );
        }
    }

    #[test]
    #[serial]
    fn drain_defers_capture_while_trash_owns_lifecycle() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let sid = "019342ab-1234-7def-8901-bbbbbbbbbbbb";
        for case in [
            "trash-owned",
            "completed-restart",
            "reused-created",
            "same-generation-pin",
        ] {
            let profile = format!("sync-{case}");
            let mut instance = Instance::new("capture snapshot", "/tmp/x");
            instance.source_profile = profile.clone();
            instance.status = Status::Running;
            instance.lifecycle_generation = 1;
            let mut durable = instance.clone();
            match case {
                "trash-owned" => {
                    durable.lifecycle_reservation = Some(crate::session::LifecycleReservation {
                        op: crate::session::LifecycleOperation::Trash,
                        generation: 1,
                        at: crate::time::Timestamp::now(),
                    });
                }
                "completed-restart" => durable.lifecycle_generation += 1,
                "reused-created" => durable.created_at += crate::time::Duration::seconds(1),
                "same-generation-pin" => durable.resume_intent = ResumeIntent::Use(sid.into()),
                _ => unreachable!(),
            }
            // The walk owns an older snapshot even when the newer row has no
            // active reservation. Reject before Capture can advance that row.
            seed_instance_on_disk(&profile, &durable);
            let storage = Storage::new_unwatched(&profile).unwrap();
            let before = std::fs::read(storage.sessions_path()).unwrap();
            attach_poller_with_update(&mut instance, sid);
            let mut instances = vec![instance];
            let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());

            if case == "same-generation-pin" {
                assert!(outcome.filtered.is_empty(), "{case}");
                assert_eq!(outcome.rolled_back, vec![instances[0].id.clone()], "{case}");
                assert_eq!(
                    instances[0].conversation_state(),
                    durable.conversation_state()
                );
            } else {
                assert_eq!(outcome.filtered, vec![instances[0].id.clone()], "{case}");
            }
            assert!(outcome.applied.is_empty(), "{case}");
            assert!(outcome.lifecycle_advanced.is_empty(), "{case}");
            assert_eq!(
                std::fs::read(storage.sessions_path()).unwrap(),
                before,
                "rejected capture wrote the durable row: {case}"
            );
            let stored = storage.load().unwrap().remove(0);
            assert_eq!(stored.created_at, durable.created_at, "{case}");
            assert_eq!(
                stored.lifecycle_generation, durable.lifecycle_generation,
                "{case}"
            );
            assert_eq!(
                stored
                    .lifecycle_reservation
                    .as_ref()
                    .map(|reservation| reservation.op),
                durable
                    .lifecycle_reservation
                    .as_ref()
                    .map(|reservation| reservation.op),
                "{case}"
            );
            assert_eq!(
                stored.conversation_state(),
                durable.conversation_state(),
                "{case}"
            );
        }
    }

    #[test]
    #[serial]
    fn drain_rejects_sid_owned_by_another_instance() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);

        let owned = "019342ab-1234-7def-8901-cccccccccccc";
        let mut owner = Instance::new("owner-title", "/tmp/x");
        owner.source_profile = "sync-collision".to_string();
        owner.agent_session_id = Some(owned.to_string());

        let mut thief = Instance::new("thief-title", "/tmp/x");
        thief.source_profile = "sync-collision".to_string();
        thief.agent_session_id = None;
        seed_instances_on_disk("sync-collision", &[&owner, &thief]);
        attach_poller_with_update(&mut thief, owned);

        let file_watch = FileWatchService::noop();
        let mut instances = vec![owner, thief];
        let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);

        assert_eq!(outcome.filtered, vec![instances[1].id.clone()]);
        assert!(outcome.applied.is_empty());
        assert_eq!(instances[0].agent_session_id.as_deref(), Some(owned));
        assert_eq!(instances[1].agent_session_id, None);
    }

    #[test]
    #[serial]
    fn drain_rejects_sid_owned_on_disk_by_unseen_peer() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);

        // Cross-process shape (#2858): another aoe process (e.g. the serve
        // daemon, while this process is the TUI) has already assigned
        // `contested` to a peer ON DISK, but this process's in-memory slice
        // predates that write, so every in-memory guard waves the claim
        // through. The flock-scoped ownership check inside
        // `persist_session_to_storage` must reject the write and the drain
        // must roll the claimant back to its disk value.
        let contested = "019342ab-1234-7def-8901-eeeeeeeeeeee";
        let profile = "sync-diskowner";

        let mut owner = Instance::new("disk-owner-title", "/tmp/x");
        owner.source_profile = profile.to_string();
        owner.agent_session_id = Some(contested.to_string());

        let mut claimant = Instance::new("claimant-title", "/tmp/x");
        claimant.source_profile = profile.to_string();
        claimant.agent_session_id = None;
        seed_instances_on_disk(profile, &[&owner, &claimant]);

        attach_poller_with_update(&mut claimant, contested);

        let file_watch = FileWatchService::noop();
        // The slice deliberately omits `owner`: its assignment exists only on
        // disk, as after a concurrent process's drain.
        let mut instances = vec![claimant];
        let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);

        assert_eq!(outcome.filtered, vec![instances[0].id.clone()]);
        assert!(outcome.rolled_back.is_empty());
        assert!(outcome.applied.is_empty());
        assert_eq!(instances[0].agent_session_id, None);
        assert_eq!(outcome.lifecycle_advanced, vec![instances[0].id.clone()]);

        let storage = Storage::new_unwatched(profile).unwrap();
        let loaded = storage.load().unwrap();
        let disk_owner = loaded
            .iter()
            .find(|i| i.title == "disk-owner-title")
            .unwrap();
        assert_eq!(disk_owner.agent_session_id.as_deref(), Some(contested));
        let disk_claimant = loaded.iter().find(|i| i.title == "claimant-title").unwrap();
        assert_eq!(
            disk_claimant.agent_session_id, None,
            "claimant must not adopt a sid a disk peer already owns"
        );
        assert_eq!(
            instances[0].lifecycle_generation,
            disk_claimant.lifecycle_generation
        );
        assert!(instances[0].lifecycle_reservation.is_none());
        let repeated = drain_and_persist_session_ids(&mut instances, &file_watch);
        assert!(!repeated.touched());
        assert!(instances[0]
            .capture_poller
            .handle()
            .unwrap()
            .lock()
            .unwrap()
            .latest_observation()
            .is_none());
    }

    #[test]
    #[serial]
    fn pi_id_only_claim_rejected_by_unseen_disk_owner_is_acknowledged() {
        use crate::session::instance::{ActiveExecution, CaptureContext, SessionSidecarSource};
        use crate::session::{ConversationBinding, ConversationProvenance, ExecutionBinding};

        let (_hooks, _base, _hooks_tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-pi-id-only-disk-owner";
        let sid = "019342ab-1234-7def-8901-eeeeeeeeeeee";
        let launch = "22222222-3333-4333-8444-555555555555";
        let root = temp.path().join("pi-root");
        let transcript_parent = root.join("sessions/project");
        let source = ExecutionBinding {
            agent: "pi".into(),
            stores: vec![root.clone()],
            configuration: Vec::new(),
            exported_default_store: Some(false),
            cwd: root.clone(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
        };
        let mut owner = Instance::new("disk-owner-title", "/tmp/x");
        owner.source_profile = profile.to_string();
        owner.set_agent_conversation(
            Some(sid.into()),
            Some(ConversationBinding {
                session_id: sid.into(),
                execution: Some(ExecutionBinding {
                    stores: vec![transcript_parent],
                    ..source.clone()
                }),
                provenance: ConversationProvenance::Observed,
                transcript_path: None,
            }),
            None,
        );
        let mut claimant = Instance::new("pi-claimant-title", "/tmp/x");
        claimant.source_profile = profile.to_string();
        claimant.tool = "pi".into();
        let sidecar_source = SessionSidecarSource::host_hooks(&claimant.id);
        claimant.active_execution = Some(ActiveExecution {
            launch_id: launch.into(),
            binding: source,
            capture: Some(CaptureContext::Pi {
                source: sidecar_source.clone(),
                root: root.clone(),
            }),
            container: None,
            container_cwd: None,
        });
        seed_instances_on_disk(profile, &[&owner, &claimant]);
        crate::hooks::write_session_id_via_guard(&claimant.id, sid, Some(launch)).unwrap();
        let observed = crate::session::capture::read_pi_session_observation(
            &claimant.id,
            &sidecar_source,
            claimant.active_execution.as_ref(),
            false,
        )
        .expect("the Pi sidecar publishes an ID-only observation");
        assert!(observed.conversation_key().is_none());

        let poller = SessionPoller::new(
            format!("test-tmux-{}", claimant.id),
            claimant.tool.clone(),
            claimant.active_execution.clone(),
        );
        poller.inject_test_observation(&claimant.id, observed);
        claimant
            .capture_poller
            .set_handle(Some(Arc::new(Mutex::new(poller))));
        let file_watch = FileWatchService::noop();
        let mut instances = vec![claimant];
        let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);
        assert_eq!(outcome.filtered, vec![instances[0].id.clone()]);
        assert!(outcome.applied.is_empty());
        assert!(outcome.rolled_back.is_empty());
        assert!(instances[0].agent_session_id.is_none());
        assert!(instances[0]
            .capture_poller
            .handle()
            .unwrap()
            .lock()
            .unwrap()
            .latest_observation()
            .is_none());
        assert!(!drain_and_persist_session_ids(&mut instances, &file_watch).touched());
    }

    #[test]
    #[serial]
    fn pi_id_only_refresh_preserves_an_existing_transcript_path() {
        use crate::session::instance::ActiveExecution;
        use crate::session::{ConversationBinding, ConversationProvenance, ExecutionBinding};

        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-pi-id-only-preserves-path";
        let sid = "019342ab-1234-7def-8901-eeeeeeeeeeee";
        let path = format!("/store/2026-01-01T00-00-00-000Z_{sid}.jsonl");
        let source = ExecutionBinding {
            agent: "pi".into(),
            stores: vec!["/store".into()],
            configuration: Vec::new(),
            exported_default_store: Some(false),
            cwd: "/tmp/x".into(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
        };
        let mut inst = Instance::new("pi-existing-path", "/tmp/x");
        inst.source_profile = profile.to_string();
        inst.tool = "pi".into();
        inst.agent_session_id = Some(sid.into());
        inst.agent_session_binding = Some(ConversationBinding {
            session_id: sid.into(),
            execution: Some(source.clone()),
            provenance: ConversationProvenance::Observed,
            transcript_path: Some(path.clone().into()),
        });
        inst.pi_session_path = Some(path.clone());
        inst.active_execution = Some(ActiveExecution {
            launch_id: "22222222-3333-4333-8444-555555555555".into(),
            binding: source,
            capture: None,
            container: None,
            container_cwd: None,
        });
        seed_instance_on_disk(profile, &inst);

        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        let mut observation =
            crate::session::poller::SessionIdObservation::instance_sidecar(sid.into(), None);
        observation.execution = inst.active_execution.clone();
        poller.inject_test_observation(&inst.id, observation);
        inst.capture_poller
            .set_handle(Some(Arc::new(Mutex::new(poller))));
        let mut instances = vec![inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());
        assert_eq!(outcome.applied, vec![instances[0].id.clone()]);
        assert_eq!(instances[0].pi_session_path.as_deref(), Some(path.as_str()));
        assert_eq!(
            Storage::new_unwatched(profile).unwrap().load().unwrap()[0]
                .pi_session_path
                .as_deref(),
            Some(path.as_str())
        );
    }

    #[test]
    #[serial]
    fn qualified_pi_claim_survives_a_same_sid_id_only_claim_in_either_order() {
        use crate::session::instance::ActiveExecution;
        use crate::session::ExecutionBinding;

        for qualified_first in [true, false] {
            let temp = tempdir().unwrap();
            let _guard = storage_home_guard(&temp);
            let profile = format!("sync-pi-qualified-and-id-only-{qualified_first}");
            let sid = "019342ab-1234-7def-8901-eeeeeeeeeeee";
            let path = format!("/store/2026-01-01T00-00-00-000Z_{sid}.jsonl");
            let source = ExecutionBinding {
                agent: "pi".into(),
                stores: vec![PathBuf::from("/store")],
                configuration: Vec::new(),
                exported_default_store: Some(false),
                cwd: "/tmp/x".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
            };
            let active = ActiveExecution {
                launch_id: "22222222-3333-4333-8444-555555555555".into(),
                binding: source.clone(),
                capture: None,
                container: None,
                container_cwd: None,
            };
            let mut qualified = Instance::new("qualified", "/tmp/x");
            qualified.source_profile = profile.to_string();
            qualified.tool = "pi".into();
            qualified.active_execution = Some(active.clone());
            let mut id_only = Instance::new("id-only", "/tmp/x");
            id_only.source_profile = profile.to_string();
            id_only.tool = "pi".into();
            id_only.active_execution = Some(active);
            seed_instances_on_disk(&profile, &[&qualified, &id_only]);

            let qualified_poller = SessionPoller::new(
                format!("test-tmux-{}", qualified.id),
                qualified.tool.clone(),
                qualified.active_execution.clone(),
            );
            let mut qualified_observation =
                crate::session::poller::SessionIdObservation::instance_sidecar(
                    sid.into(),
                    Some(path),
                );
            qualified_observation.execution = qualified.active_execution.clone();
            qualified_observation.scope_to(source);
            qualified_poller.inject_test_observation(&qualified.id, qualified_observation);
            qualified
                .capture_poller
                .set_handle(Some(Arc::new(Mutex::new(qualified_poller))));

            let id_only_poller = SessionPoller::new(
                format!("test-tmux-{}", id_only.id),
                id_only.tool.clone(),
                id_only.active_execution.clone(),
            );
            let mut id_only_observation =
                crate::session::poller::SessionIdObservation::instance_sidecar(sid.into(), None);
            id_only_observation.execution = id_only.active_execution.clone();
            id_only_poller.inject_test_observation(&id_only.id, id_only_observation);
            id_only
                .capture_poller
                .set_handle(Some(Arc::new(Mutex::new(id_only_poller))));

            let qualified_id = qualified.id.clone();
            let id_only_id = id_only.id.clone();
            let mut instances = if qualified_first {
                vec![qualified, id_only]
            } else {
                vec![id_only, qualified]
            };
            let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());
            assert_eq!(outcome.applied, vec![qualified_id.clone()]);
            assert_eq!(outcome.filtered, vec![id_only_id.clone()]);
            assert!(outcome.rolled_back.is_empty());
            assert_eq!(
                instances
                    .iter()
                    .find(|instance| instance.id == qualified_id)
                    .unwrap()
                    .agent_session_id
                    .as_deref(),
                Some(sid)
            );
            assert!(instances
                .iter()
                .find(|instance| instance.id == id_only_id)
                .unwrap()
                .agent_session_id
                .is_none());
            assert!(
                !drain_and_persist_session_ids(&mut instances, &FileWatchService::noop()).touched()
            );
        }
    }

    #[test]
    #[serial]
    fn drain_rejects_all_claimants_of_same_batch_duplicate_sid() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);

        let contested = "019342ab-1234-7def-8901-dddddddddddd";
        let mut a = Instance::new("peer-a-title", "/tmp/x");
        a.source_profile = "sync-samebatch".to_string();
        a.agent_session_id = None;
        attach_poller_with_update(&mut a, contested);

        let mut b = Instance::new("peer-b-title", "/tmp/x");
        b.source_profile = "sync-samebatch".to_string();
        b.agent_session_id = None;
        seed_instances_on_disk("sync-samebatch", &[&a, &b]);
        attach_poller_with_update(&mut b, contested);

        let file_watch = FileWatchService::noop();
        let mut instances = vec![a, b];
        let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);

        assert!(outcome.applied.is_empty());
        assert!(outcome.filtered.contains(&instances[0].id));
        assert!(outcome.filtered.contains(&instances[1].id));
        assert_eq!(instances[0].agent_session_id, None);
        assert_eq!(instances[1].agent_session_id, None);
    }

    /// A queued observation (fresh or a correction) is persisted without waiting out the
    /// timeout, and a launch without a poller returns at once (#3169).
    #[test]
    #[serial]
    fn cli_capture_drains_queued_observations_without_waiting() {
        let fresh = "019342ab-1234-7def-8901-abcdef012345";
        let corrected = "019342ab-1234-7def-8901-cccccccccccc";
        // (initial sid, poller observation, expected sid)
        for (initial, observed, expected) in [
            (None, Some(fresh), Some(fresh)),
            (Some("already-here"), Some(corrected), Some(corrected)),
            (None, None, None),
        ] {
            let temp = tempdir().unwrap();
            let _guard = storage_home_guard(&temp);
            let profile = "sync-cli-capture";
            let mut inst = Instance::new("cli-capture-title", "/tmp/x");
            inst.source_profile = profile.to_string();
            inst.agent_session_id = initial.map(str::to_string);
            seed_instance_on_disk(profile, &inst);
            if let Some(observed) = observed {
                attach_poller_with_update(&mut inst, observed);
            }

            let start = Instant::now();
            capture_launched_session_id_blocking(
                &mut inst,
                &FileWatchService::noop(),
                Duration::from_secs(30),
                false,
            );

            assert!(start.elapsed() < Duration::from_secs(1), "{observed:?}");
            assert_eq!(inst.agent_session_id.as_deref(), expected);
            let loaded = Storage::new_unwatched(profile).unwrap().load().unwrap();
            assert_eq!(
                loaded[0].agent_session_id.as_deref(),
                expected.or(initial),
                "{observed:?}"
            );
        }
    }

    // The sidecar names the pane, so a conversation started inside it with `/new` is this session's
    // and replaces the anchor.
    #[test]
    #[serial]
    fn pi_accepts_a_sidecar_retarget_and_keeps_its_poller() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);

        let profile = "sync-pi-sidecar";
        let mut inst = Instance::new("pi-sidecar-title", "/tmp/pi-sidecar");
        inst.source_profile = profile.to_string();
        inst.tool = "pi".to_string();
        inst.agent_session_id = Some("pi-launch-conversation".to_string());
        inst.mark_pi_extension_launched_for_test();
        seed_instance_on_disk(profile, &inst);

        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        poller.inject_test_sidecar_update(&inst.id, "pi-new-conversation", None);
        inst.capture_poller
            .set_handle(Some(Arc::new(Mutex::new(poller))));

        let file_watch = FileWatchService::noop();
        let mut instances = [inst];
        drain_and_persist_session_ids(&mut instances, &file_watch);

        assert_eq!(
            instances[0].agent_session_id.as_deref(),
            Some("pi-new-conversation"),
            "an attributable observation must be adopted"
        );
        assert!(
            instances[0].capture_poller.handle().is_some(),
            "a sidecar poller keeps watching for the next switch"
        );
    }

    // A captured transcript path stays pending until it is stored, whichever branch adopts its id.
    #[test]
    #[serial]
    fn a_captured_pi_transcript_path_survives_a_failed_write_on_every_branch() {
        use crate::session::instance::FAIL_PI_PATH_WRITES;
        let old = "01a05234-8889-72e2-a7c9-7ebc27b25b78";
        let new = "0192f7a1-4b3c-7d2e-9f10-aa1b2c3d4e5f";
        let path =
            format!("/home/u/.pi/agent/sessions/--proj--/2026-01-02T00-00-00-000Z_{new}.jsonl");
        // (label, sid already on disk, first write fails)
        for (label, disk_sid, fail_first) in [
            ("applied new id", old, false),
            ("applied new id, failed path write", old, true),
            ("another writer stored the id", new, false),
            ("another writer stored the id, failed path write", new, true),
        ] {
            let temp = tempdir().unwrap();
            let _guard = storage_home_guard(&temp);
            let profile = "sync-pi-path-delivery";
            let mut inst = Instance::new("pi-path-delivery", "/tmp/pi-path-delivery");
            inst.source_profile = profile.to_string();
            inst.tool = "pi".to_string();
            inst.mark_pi_extension_launched_for_test();
            let mut on_disk = inst.clone();
            on_disk.agent_session_id = Some(disk_sid.to_string());
            seed_instance_on_disk(profile, &on_disk);
            inst.agent_session_id = Some(old.to_string());

            // No sidecar exists: only the observation carries the path.
            let poller = SessionPoller::new(
                format!("test-tmux-{}", inst.id),
                inst.tool.clone(),
                inst.active_execution.clone(),
            );
            poller.inject_test_sidecar_update(&inst.id, new, Some(&path));
            inst.capture_poller
                .set_handle(Some(Arc::new(Mutex::new(poller))));
            let file_watch = FileWatchService::noop();
            let mut instances = [inst];
            let stored = || Storage::new_unwatched(profile).unwrap().load().unwrap()[0].clone();

            FAIL_PI_PATH_WRITES.with(|fail| fail.set(fail_first));
            drain_and_persist_session_ids(&mut instances, &file_watch);
            FAIL_PI_PATH_WRITES.with(|fail| fail.set(false));
            assert_eq!(stored().agent_session_id.as_deref(), Some(new), "{label}");
            if fail_first {
                assert_eq!(stored().pi_session_path, None, "{label}");
                // Recovery needs no new publication: the held observation is retried.
                drain_and_persist_session_ids(&mut instances, &file_watch);
            }
            assert_eq!(
                stored().pi_session_path.as_deref(),
                Some(path.as_str()),
                "{label}"
            );
            assert_eq!(
                instances[0].pi_session_path.as_deref(),
                Some(path.as_str()),
                "{label}: the live snapshot must retain the durable path"
            );
            let poller = instances[0].capture_poller.handle().unwrap();
            assert!(
                poller.lock().unwrap().latest_observation().is_none(),
                "{label}: a stored path acknowledges its observation"
            );
        }
    }

    #[test]
    #[serial]
    fn stop_and_flush_retries_a_final_pi_transcript_path_write() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-pi-stop-flush-retry";
        let sid = "0192f7a1-4b3c-7d2e-9f10-aa1b2c3d4e5f";
        let path = format!("/tmp/2026-01-02T00-00-00-000Z_{sid}.jsonl");
        let mut inst = Instance::new("pi-stop-flush-retry", "/tmp/pi-stop-flush-retry");
        inst.source_profile = profile.to_string();
        inst.tool = "pi".to_string();
        inst.agent_session_id = Some(sid.to_string());
        seed_instance_on_disk(profile, &inst);

        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        poller.inject_test_sidecar_update(&inst.id, sid, Some(&path));
        let poller = Arc::new(Mutex::new(poller));
        inst.capture_poller.set_handle(Some(poller.clone()));
        let fail_next = Instance::fail_next_pi_path_write_for_test();

        inst.stop_and_flush_poller();
        assert!(fail_next.was_consumed());

        assert!(inst.capture_poller.handle().is_none());
        let stored = Storage::new_unwatched(profile).unwrap().load().unwrap();
        assert_eq!(stored[0].agent_session_id.as_deref(), Some(sid));
        assert_eq!(stored[0].pi_session_path.as_deref(), Some(path.as_str()));
        assert!(poller.lock().unwrap().latest_observation().is_none());
    }

    #[test]
    #[serial]
    fn failed_pi_path_write_does_not_reattach_after_execution_change() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-pi-stale-after-failed-path";
        let sid = "0192f7a1-4b3c-7d2e-9f10-aa1b2c3d4e5f";
        let path = format!("/tmp/2026-01-02T00-00-00-000Z_{sid}.jsonl");
        let execution = crate::session::instance::ActiveExecution {
            launch_id: uuid::Uuid::new_v4().to_string(),
            binding: crate::session::ExecutionBinding {
                agent: "pi".into(),
                stores: vec!["/tmp/pi-store".into()],
                configuration: Vec::new(),
                exported_default_store: None,
                cwd: "/tmp/pi-stale-after-failed-path".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
            },
            capture: None,
            container: None,
            container_cwd: None,
        };
        let mut inst = Instance::new(
            "pi-stale-after-failed-path",
            "/tmp/pi-stale-after-failed-path",
        );
        inst.source_profile = profile.to_string();
        inst.tool = "pi".to_string();
        inst.agent_session_id = Some(sid.to_string());
        inst.active_execution = Some(execution.clone());
        inst.agent_session_binding = Some(crate::session::ConversationBinding {
            session_id: sid.to_string(),
            execution: Some(execution.binding.clone()),
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        });
        seed_instance_on_disk(profile, &inst);

        let mut observation = crate::session::poller::SessionIdObservation::instance_sidecar(
            sid.to_string(),
            Some(path.clone()),
        );
        observation.execution = Some(execution.clone());
        observation.scope_to(execution.binding.clone());
        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        poller.inject_test_observation(&inst.id, observation);
        let poller = Arc::new(Mutex::new(poller));
        inst.capture_poller.set_handle(Some(poller.clone()));

        let mut next_execution = execution;
        next_execution.launch_id = uuid::Uuid::new_v4().to_string();
        next_execution.binding.stores = vec!["/tmp/peer-pi-store".into()];
        let next_binding = crate::session::ConversationBinding {
            session_id: sid.to_string(),
            execution: Some(next_execution.binding.clone()),
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        };
        let hook_execution = next_execution.clone();
        let hook_binding = next_binding.clone();
        let hook_profile = profile.to_string();
        let fail_next = Instance::fail_next_pi_path_write_for_test();
        let _hook = Instance::set_after_final_pi_drain_hook_for_test(move |inst| {
            assert!(Instance::fail_next_pi_path_write_consumed_for_test());
            assert_eq!(inst.pi_session_path, None);
            assert!(inst.capture_poller.handle().is_some());
            assert!(crate::session::sync::pending_poller_observation_matches(
                inst,
                |observation| inst.observation_is_current_pi_path(observation),
            ));
            inst.active_execution = Some(hook_execution.clone());
            inst.agent_session_binding = Some(hook_binding.clone());
            let storage = Storage::new_unwatched(&hook_profile).unwrap();
            storage
                .update(|rows, _| {
                    rows[0].active_execution = Some(hook_execution.clone());
                    rows[0].agent_session_binding = Some(hook_binding.clone());
                    Ok(())
                })
                .unwrap();
        });

        inst.stop_and_flush_poller();
        assert!(fail_next.was_consumed());

        assert!(inst.capture_poller.handle().is_none());
        assert_eq!(inst.pi_session_path, None);
        let stored = Storage::new_unwatched(profile).unwrap().load().unwrap();
        assert_eq!(stored[0].agent_session_id.as_deref(), Some(sid));
        assert_eq!(stored[0].pi_session_path, None);
        assert_eq!(stored[0].active_execution, Some(next_execution));
        assert_eq!(stored[0].agent_session_binding, Some(next_binding));
        assert!(poller.lock().unwrap().latest_observation().is_some());
    }

    #[test]
    #[serial]
    fn pi_path_in_conversation_cas_needs_no_second_write_to_acknowledge() {
        use crate::session::instance::FAIL_PI_PATH_WRITES;
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-pi-path-in-cas";
        let sid = "0192f7a1-4b3c-7d2e-9f10-aa1b2c3d4e5f";
        let path = format!("/tmp/pi_{sid}.jsonl");
        let mut inst = Instance::new("pi-path-in-cas", "/tmp/pi-path-in-cas");
        inst.source_profile = profile.to_string();
        inst.tool = "pi".to_string();
        seed_instance_on_disk(profile, &inst);
        let mut observation = crate::session::poller::SessionIdObservation::instance_sidecar(
            sid.into(),
            Some(path.clone()),
        );
        observation.pi_session_path = Some(path.clone());
        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        poller.inject_test_observation(&inst.id, observation);
        inst.capture_poller
            .set_handle(Some(Arc::new(Mutex::new(poller))));

        FAIL_PI_PATH_WRITES.with(|fail| fail.set(true));
        let mut instances = [inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());
        FAIL_PI_PATH_WRITES.with(|fail| fail.set(false));
        assert_eq!(outcome.applied, vec![instances[0].id.clone()]);
        let stored = Storage::new_unwatched(profile).unwrap().load().unwrap();
        assert_eq!(stored[0].pi_session_path.as_deref(), Some(path.as_str()));
        assert!(instances[0]
            .capture_poller
            .handle()
            .unwrap()
            .lock()
            .unwrap()
            .latest_observation()
            .is_none());
    }

    #[test]
    #[serial]
    fn pi_transcript_does_not_follow_a_stale_same_sid_execution() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-pi-stale-path";
        let old = "01a05234-8889-72e2-a7c9-7ebc27b25b78";
        let sid = "0192f7a1-4b3c-7d2e-9f10-aa1b2c3d4e5f";
        let stale_path = format!("/tmp/old_{sid}.jsonl");
        let peer_path = format!("/tmp/peer_{sid}.jsonl");
        let mut inst = Instance::new("pi-stale-path", "/tmp/pi-stale-path");
        inst.source_profile = profile.to_string();
        inst.tool = "pi".to_string();
        inst.agent_session_id = Some(old.into());
        let execution = crate::session::instance::ActiveExecution {
            launch_id: uuid::Uuid::new_v4().to_string(),
            binding: crate::session::ExecutionBinding {
                agent: "pi".into(),
                stores: vec!["/tmp/pi-store".into()],
                configuration: Vec::new(),
                cwd: "/tmp/pi-stale-path".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            },
            capture: None,
            container: None,
            container_cwd: None,
        };
        inst.active_execution = Some(execution.clone());
        seed_instance_on_disk(profile, &inst);
        let mut peer_execution = execution.clone();
        peer_execution.launch_id = uuid::Uuid::new_v4().to_string();
        peer_execution.binding.stores = vec!["/tmp/peer-pi-store".into()];
        let storage = Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                rows[0].agent_session_id = Some(sid.into());
                rows[0].active_execution = Some(peer_execution.clone());
                rows[0].agent_session_binding = Some(crate::session::ConversationBinding {
                    session_id: sid.into(),
                    execution: Some(peer_execution.binding.clone()),
                    provenance: crate::session::ConversationProvenance::Observed,
                    transcript_path: None,
                });
                rows[0].pi_session_path = Some(peer_path.clone());
                Ok(())
            })
            .unwrap();
        let mut observation = crate::session::poller::SessionIdObservation::instance_sidecar(
            sid.into(),
            Some(stale_path),
        );
        observation.execution = Some(execution.clone());
        observation.scope_to(execution.binding);
        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        poller.inject_test_observation(&inst.id, observation);
        let old_poller = Arc::new(Mutex::new(poller));
        inst.capture_poller.set_handle(Some(old_poller.clone()));

        let mut instances = [inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &FileWatchService::noop());
        assert_eq!(outcome.rolled_back, vec![instances[0].id.clone()]);
        assert_eq!(
            instances[0].active_execution.as_ref(),
            Some(&peer_execution)
        );
        assert!(instances[0].capture_poller.handle().is_none());
        let stored = storage.load().unwrap();
        assert_eq!(stored[0].active_execution, Some(peer_execution));
        assert_eq!(
            stored[0].pi_session_path.as_deref(),
            Some(peer_path.as_str())
        );
        assert_eq!(
            instances[0].pi_session_path.as_deref(),
            Some(peer_path.as_str())
        );
        assert!(old_poller.lock().unwrap().latest_observation().is_none());
    }

    #[test]
    #[serial]
    fn stale_pi_path_observation_does_not_retry_after_the_disk_sid_changes() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);
        let profile = "sync-pi-stale-path";
        let old = "01a05234-8889-72e2-a7c9-7ebc27b25b78";
        let new = "0192f7a1-4b3c-7d2e-9f10-aa1b2c3d4e5f";
        let path =
            format!("/home/u/.pi/agent/sessions/--proj--/2026-01-02T00-00-00-000Z_{old}.jsonl");
        let mut inst = Instance::new("stale-path", temp.path().to_str().unwrap());
        inst.source_profile = profile.to_string();
        inst.tool = "pi".to_string();
        inst.agent_session_id = Some(old.to_string());
        inst.mark_pi_extension_launched_for_test();
        let mut disk = inst.clone();
        disk.agent_session_id = Some(new.to_string());
        seed_instance_on_disk(profile, &disk);

        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        poller.inject_test_sidecar_update(&inst.id, old, Some(&path));
        inst.capture_poller
            .set_handle(Some(Arc::new(Mutex::new(poller))));
        let file_watch = FileWatchService::noop();
        drain_and_persist_session_ids(std::slice::from_mut(&mut inst), &file_watch);

        let disk = Storage::new_unwatched(profile).unwrap().load().unwrap();
        assert_eq!(disk[0].agent_session_id.as_deref(), Some(new));
        assert_eq!(disk[0].pi_session_path, None);
        assert!(
            inst.capture_poller
                .handle()
                .unwrap()
                .lock()
                .unwrap()
                .latest_observation()
                .is_none(),
            "an obsolete transcript must not be retried against a different conversation"
        );
    }

    #[test]
    #[serial]
    fn pi_records_its_transcript_path_when_the_observation_repeats_its_own_id() {
        // A host Pi launch that pre-mints its id sees every poller
        // observation match the row, so nothing is ever written through the
        // sid path. The transcript path still has to land: it is the only
        // durable record of which file the conversation lives in, and the
        // sidecar it comes from does not survive a reboot.
        let (_hooks, _base, _hooks_tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);

        let profile = "sync-pi-same-sid";
        let sid = "01a05234-8889-72e2-a7c9-7ebc27b25b78";
        let mut inst = Instance::new("pi-same-sid-title", "/tmp/pi-same-sid");
        inst.source_profile = profile.to_string();
        inst.tool = "pi".to_string();
        inst.agent_session_id = Some(sid.to_string());
        inst.mark_pi_extension_launched_for_test();
        seed_instance_on_disk(profile, &inst);

        let published = "/home/u/.pi/agent/sessions/--proj--/2026-01-01T00-00-00-000Z_01a05234-8889-72e2-a7c9-7ebc27b25b78.jsonl";
        // The sidecar is already gone: only the observation carries the path.
        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        poller.inject_test_sidecar_update(&inst.id, sid, Some(published));
        inst.capture_poller
            .set_handle(Some(Arc::new(Mutex::new(poller))));

        let file_watch = FileWatchService::noop();
        let mut instances = [inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);
        assert_eq!(outcome.applied, vec![instances[0].id.clone()]);
        assert_eq!(instances[0].pi_session_path.as_deref(), Some(published));

        assert_eq!(
            instances[0].agent_session_id.as_deref(),
            Some(sid),
            "an observation that repeats the row's own id changes no sid"
        );
        let stored = Storage::new_unwatched(profile).unwrap().load().unwrap();
        assert_eq!(
            stored[0].pi_session_path.as_deref(),
            Some(published),
            "the transcript path must be durable before any teardown runs"
        );
    }

    #[test]
    #[serial]
    fn cli_capture_waits_for_a_late_poller_observation() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);

        let profile = "sync-cli-late";
        let mut inst = Instance::new("cli-capture-late-title", "/tmp/x");
        inst.source_profile = profile.to_string();
        inst.agent_session_id = None;
        seed_instance_on_disk(profile, &inst);

        let fresh = "019342ab-1234-7def-8901-abcdef999999";
        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        let poller = Arc::new(Mutex::new(poller));
        inst.capture_poller.set_handle(Some(poller.clone()));

        let inst_id = inst.id.clone();
        let mut waited = false;
        let file_watch = FileWatchService::noop();
        capture_launched_session_id_with_wait(
            &mut inst,
            &file_watch,
            Duration::from_secs(5),
            false,
            |_| {
                assert!(
                    !waited,
                    "the late observation should satisfy the next drain"
                );
                waited = true;
                poller.lock().unwrap().inject_test_update(&inst_id, fresh);
            },
        );
        assert!(
            waited,
            "capture must reach its empty-mailbox wait before publication"
        );

        assert_eq!(inst.agent_session_id.as_deref(), Some(fresh));
        assert_eq!(
            Storage::new_unwatched(profile).unwrap().load().unwrap()[0]
                .agent_session_id
                .as_deref(),
            Some(fresh)
        );
    }

    /// A Pi fork child's id is reserved at launch and Pi publishes it before
    /// its transcript path, so capture must wait for the stored path or the
    /// next restart lacks `--session`.
    #[test]
    #[serial]
    fn cli_capture_waits_for_the_transcript_path_of_a_preallocated_pi_id() {
        use crate::session::instance::{ActiveExecution, CaptureContext, SessionSidecarSource};
        use crate::session::{ConversationBinding, ConversationProvenance, ExecutionBinding};

        let sid = "01a05234-8889-72e2-a7c9-7ebc27b25b79";
        let launch = "22222222-3333-4333-8444-555555555555";
        // Wait ticks after which Pi has published (its id, its transcript path).
        for (id_tick, path_tick) in [(1, 2), (1, 1)] {
            let (_hooks, _base, _hooks_tmp) = crate::hooks::test_support::BaseGuard::ready();
            let temp = tempdir().unwrap();
            let _guard = storage_home_guard(&temp);
            let root = temp.path().join("pi-root");
            std::fs::create_dir_all(root.join("store")).unwrap();
            let root = root.canonicalize().unwrap();
            let transcript = root
                .join("store")
                .join(format!("2026-01-01T00-00-00-000Z_{sid}.jsonl"));

            let profile = format!("sync-cli-preallocated-{path_tick}");
            let mut inst = Instance::new("cli-capture-preallocated-title", root.to_str().unwrap());
            inst.source_profile = profile.clone();
            inst.tool = "pi".to_string();
            let source = SessionSidecarSource::host_hooks(&inst.id);
            let binding = ExecutionBinding {
                agent: "pi".into(),
                stores: vec![root.join("store")],
                configuration: Vec::new(),
                exported_default_store: None,
                cwd: root.clone(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
            };
            inst.active_execution = Some(ActiveExecution {
                launch_id: launch.into(),
                binding: binding.clone(),
                capture: Some(CaptureContext::Pi {
                    source: source.clone(),
                    root: root.clone(),
                }),
                container: None,
                container_cwd: None,
            });
            // The binding `start.rs` reserves for a fork child.
            inst.set_agent_conversation(
                Some(sid.into()),
                Some(ConversationBinding {
                    session_id: sid.into(),
                    execution: Some(binding),
                    provenance: ConversationProvenance::Preallocated,
                    transcript_path: None,
                }),
                None,
            );
            inst.mark_pi_extension_launched_for_test();
            seed_instance_on_disk(&profile, &inst);

            let poll = crate::session::capture::pi_sidecar_poll_fn(
                inst.id.clone(),
                source,
                inst.active_execution.clone(),
            );
            let poller = Arc::new(Mutex::new(SessionPoller::new(
                format!("test-tmux-{}", inst.id),
                inst.tool.clone(),
                inst.active_execution.clone(),
            )));
            inst.capture_poller.set_handle(Some(poller.clone()));
            let sidecar = crate::hooks::ensure_instance_dir_path(&inst.id).unwrap();

            let inst_id = inst.id.clone();
            let mut ticks = 0;
            capture_launched_session_id_with_wait(
                &mut inst,
                &FileWatchService::noop(),
                Duration::from_secs(5),
                false,
                |_| {
                    ticks += 1;
                    if ticks == id_tick {
                        crate::hooks::write_session_id_via_guard(&inst_id, sid, Some(launch))
                            .unwrap();
                    }
                    if ticks == path_tick {
                        std::fs::write(
                            &transcript,
                            format!("{}\n", serde_json::json!({"type": "session", "id": sid})),
                        )
                        .unwrap();
                        std::fs::write(
                            sidecar.join(format!("session_path.{launch}")),
                            transcript.to_str().unwrap(),
                        )
                        .unwrap();
                    }
                    if ticks <= path_tick {
                        let observation = poll().expect("Pi has published its id");
                        poller
                            .lock()
                            .unwrap()
                            .inject_test_observation(&inst_id, observation);
                    }
                },
            );

            assert_eq!(
                ticks, path_tick,
                "capture must wait for the transcript path"
            );
            assert_eq!(inst.agent_session_id.as_deref(), Some(sid));
            assert_eq!(inst.pi_session_path.as_deref(), transcript.to_str());
            assert_eq!(
                Storage::new_unwatched(&profile).unwrap().load().unwrap()[0]
                    .pi_session_path
                    .as_deref(),
                transcript.to_str()
            );
        }
    }

    /// Only a Pi transcript path that can still arrive holds the capture: a
    /// preallocated Claude fork id, or a Pi id whose path is already stored,
    /// returns on the first pass.
    #[test]
    #[serial]
    fn cli_capture_does_not_wait_for_a_known_id_without_a_pending_transcript() {
        let (_hooks, _base, _hooks_tmp) = crate::hooks::test_support::BaseGuard::ready();
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);

        let sid = "019342ab-1234-7def-8901-abcdef777777";
        // (tool, stored transcript path)
        let cases = [
            ("claude", None),
            (
                "pi",
                Some("/home/u/.pi/agent/sessions/--proj--/known.jsonl"),
            ),
        ];
        for (tool, stored_path) in cases {
            let profile = format!("sync-cli-known-{tool}");
            let mut inst = Instance::new("cli-capture-known-title", "/tmp/known");
            inst.source_profile = profile.clone();
            inst.tool = tool.to_string();
            inst.agent_session_id = Some(sid.to_string());
            inst.agent_session_binding = Some(crate::session::ConversationBinding {
                session_id: sid.to_string(),
                execution: None,
                provenance: crate::session::ConversationProvenance::Preallocated,
                transcript_path: None,
            });
            inst.pi_session_path = stored_path.map(str::to_owned);
            if tool == "pi" {
                inst.mark_pi_extension_launched_for_test();
            }
            seed_instance_on_disk(&profile, &inst);
            inst.capture_poller
                .set_handle(Some(Arc::new(Mutex::new(SessionPoller::new(
                    format!("test-tmux-{}", inst.id),
                    inst.tool.clone(),
                    inst.active_execution.clone(),
                )))));

            let mut ticks = 0;
            capture_launched_session_id_with_wait(
                &mut inst,
                &FileWatchService::noop(),
                Duration::from_secs(1),
                false,
                |_| ticks += 1,
            );
            assert_eq!(ticks, 0, "{tool} must not wait");
            assert_eq!(inst.agent_session_id.as_deref(), Some(sid), "{tool}");
        }
    }

    #[test]
    #[serial]
    fn recurring_drain_persists_newest_and_acknowledges_mailbox() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);

        let profile = "sync-cli-newest";
        let mut inst = Instance::new("cli-capture-newest-title", "/tmp/x");
        inst.source_profile = profile.to_string();
        inst.agent_session_id = None;
        seed_instance_on_disk(profile, &inst);

        let older = "019342ab-1234-7def-8901-aaaaaaaaaaaa";
        let newer = "019342ab-1234-7def-8901-bbbbbbbbbbbb";
        let poller = SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        poller.inject_test_update(&inst.id, older);
        poller.inject_test_update(&inst.id, newer);
        let poller = Arc::new(Mutex::new(poller));
        inst.capture_poller.set_handle(Some(poller.clone()));

        let file_watch = FileWatchService::noop();
        let mut instances = vec![inst];
        let outcome = drain_and_persist_session_ids(&mut instances, &file_watch);

        assert_eq!(outcome.applied, vec![instances[0].id.clone()]);
        assert_eq!(instances[0].agent_session_id.as_deref(), Some(newer));
        assert!(
            poller.lock().unwrap().latest_observation().is_none(),
            "an applied newest observation must acknowledge the sticky mailbox"
        );
    }

    #[test]
    #[serial]
    fn leased_observation_survives_stop_flush_and_stale_ack() {
        let temp = tempdir().unwrap();
        let _guard = storage_home_guard(&temp);

        let profile = "sync-sticky-stop-flush";
        let mut inst = Instance::new("sticky-stop-flush", "/tmp/x");
        inst.source_profile = profile.to_string();
        seed_instance_on_disk(profile, &inst);

        let sid = "019342ab-1234-7def-8901-cccccccccccc";
        let newer = "019342ab-1234-7def-8901-dddddddddddd";
        let poller = Arc::new(Mutex::new(SessionPoller::new(
            format!("test-tmux-{}", inst.id),
            inst.tool.clone(),
            inst.active_execution.clone(),
        )));
        poller.lock().unwrap().inject_test_update(&inst.id, sid);
        inst.capture_poller.set_handle(Some(poller.clone()));

        let stale_consumer = inst.clone();
        let leased = drain_poller(&stale_consumer).unwrap();
        assert_eq!(leased.sid, sid);

        inst.stop_and_flush_poller();
        let loaded = Storage::new_unwatched(profile).unwrap().load().unwrap();
        assert_eq!(loaded[0].agent_session_id.as_deref(), Some(sid));

        poller
            .lock()
            .unwrap()
            .inject_test_update(&stale_consumer.id, newer);
        let newer_observation = drain_poller(&stale_consumer).unwrap();
        assert_eq!(newer_observation.sid, newer);
        acknowledge_poller_observation(&stale_consumer, &leased);
        assert_eq!(
            drain_poller(&stale_consumer).unwrap(),
            newer_observation,
            "a late acknowledgement must not erase a newer observation"
        );
    }
}
