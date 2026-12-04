//! CAS-guarded persistence of `agent_session_id` and `resume_intent`.

use super::*;

#[cfg(test)]
pub(super) mod test_support {
    use crate::session::storage::Storage;
    #[derive(Clone, Copy)]
    pub(super) enum Stage {
        Adoption,
        Finalize,
    }
    thread_local! { static FAIL_WRITES: std::cell::RefCell<Option<(String, bool, bool)>> = const { std::cell::RefCell::new(None) }; }
    pub(in crate::session::instance) struct WriteFailures;
    impl WriteFailures {
        pub(in crate::session::instance) fn install(
            id: String,
            adoption: bool,
            finalize: bool,
        ) -> Self {
            FAIL_WRITES.with(|slot| {
                assert!(slot.borrow().is_none());
                *slot.borrow_mut() = Some((id, adoption, finalize));
            });
            Self
        }
    }
    impl Drop for WriteFailures {
        fn drop(&mut self) {
            FAIL_WRITES.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }
    pub(super) fn apply(
        storage: &Storage,
        id: &str,
        stage: Stage,
    ) -> Option<crate::session::storage::WriteFailureGuard> {
        let fail = FAIL_WRITES.with(|slot| {
            slot.borrow()
                .as_ref()
                .filter(|(target, _, _)| target == id)
                .is_some_and(|(_, adoption, finalize)| match stage {
                    Stage::Adoption => *adoption,
                    Stage::Finalize => *finalize,
                })
        });
        fail.then(|| storage.fail_writes_for_test())
    }
}

/// Outcome of a CAS-guarded `agent_session_id` or `resume_intent` write.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidWrite {
    /// Disk matched `expected_prior`; new value committed.
    Applied,
    /// Disk diverged (peer wrote between caller's read and this write);
    /// caller should reload the in-memory mirror from disk.
    Skipped,
    /// A different durable row already owns this sid, so the lease is not up
    /// for grabs and no write occurred. The capture observation can be
    /// acknowledged; the owner keeps the id until it releases it.
    /// A pin confirmation stays `Skipped` instead: the launch that armed the pin
    /// is still waiting to prove ownership.
    OwnershipConflict,
    /// I/O failure or row gone from disk; in-memory mirror is unchanged.
    Failed,
    /// Deterministic refusal, not a race: the row pins a different
    /// conversation (`ResumeIntent::Use`), so this publication must not
    /// overwrite it. Teardown may proceed without touching the pin.
    PinnedForeign,
}

/// Result of a capture transaction, including its committed loop breaker.
#[must_use]
#[derive(Debug)]
pub(crate) struct CaptureCommit {
    pub(crate) outcome: SidWrite,
    /// Meaningful only when `outcome` is `Applied`; otherwise do not adopt it.
    pub(crate) failed_sid: Option<String>,
}

impl CaptureCommit {
    pub(crate) fn unapplied(outcome: SidWrite) -> Self {
        Self {
            outcome,
            failed_sid: None,
        }
    }
}

/// Caller contract for `persist_session_id`: whether to publish the
/// post-CAS `agent_session_id` to the tmux hidden env.
///
/// `Published`: memory reflects disk (Applied: just committed; Skipped:
/// reloaded). Caller publishes.
/// `Skip`: memory unchanged on invalid sid, storage error, or row gone.
/// Caller must not touch env.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidPersistOutcome {
    Published,
    Skip,
}

/// Compare a captured conversation with the complete snapshot read before capture.
pub(crate) fn persist_session_to_storage(
    profile: &str,
    instance_id: &str,
    observation: &crate::session::poller::SessionIdObservation,
    expected: &ConversationState,
    file_watch: &std::sync::Arc<crate::file_watch::FileWatchService>,
) -> CaptureCommit {
    let storage = match crate::session::storage::Storage::new(profile, file_watch.clone()) {
        Ok(storage) => storage,
        Err(error) => {
            tracing::warn!(target: "session.store", "Cannot open capture storage: {error}");
            return CaptureCommit::unapplied(SidWrite::Failed);
        }
    };
    persist_session_with_storage(&storage, instance_id, observation, expected, None)
}

impl Instance {
    /// Consume an explicit OMP resume pin only after the matching launch
    /// reports the already-durable sid. All three facts are checked under the
    /// storage flock so a concurrent re-pin or relaunch cannot be consumed.
    pub(crate) fn persist_omp_pin_confirmation(
        storage: &dyn crate::session::SessionStore,
        instance_id: &str,
        session_id: &str,
        generation: &str,
        selection: Option<&mut [u8; 32]>,
    ) -> Result<CaptureCommit> {
        if !is_valid_session_id(session_id) {
            return Ok(CaptureCommit::unapplied(SidWrite::Failed));
        }
        let mut next_selection = None;
        let committed = storage.update(|instances, _groups| {
            let Some(instance) = instances
                .iter_mut()
                .find(|instance| instance.id == instance_id)
            else {
                return Err(LifecycleReservationError::Superseded.into());
            };
            if let Some(expected) = selection.as_deref() {
                if instance.native_preparation_selection()? != *expected {
                    return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
                }
            }
            let intent_matches = matches!(
                &instance.resume_intent,
                ResumeIntent::Use(pinned) if pinned == session_id
            );
            if instance.agent_session_id.as_deref() != Some(session_id)
                || !intent_matches
                || instance.omp_capture_generation.as_deref() != Some(generation)
            {
                tracing::warn!(target: "session.store",
                    instance = %instance_id,
                    sid = %session_id,
                    generation = %generation,
                    disk_sid = ?instance.agent_session_id,
                    disk_intent = ?instance.resume_intent,
                    disk_generation = ?instance.omp_capture_generation,
                    "OMP pin confirmation CAS mismatch"
                );
                return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
            }
            instance.resume_intent = ResumeIntent::Default;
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

    pub(super) fn persist_session_id_with_storage(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        expected: &ConversationState,
    ) -> SidPersistOutcome {
        let expected_prior_intent = expected.intent.clone();
        let new_sid = self.agent_session_id.clone();
        if self
            .agent_session_id
            .as_deref()
            .is_some_and(|sid| !is_valid_session_id(sid))
        {
            return SidPersistOutcome::Skip;
        }
        // Cleared is a one-shot launch directive; so is Fork, unless its agent
        // mints the child and none is captured yet. Use stays durable only when
        // no pane-scoped capture backend can observe a later `/new`;
        // capture-backed agents hand ownership back to their poller.
        let promote_one_shot = self
            .conversation_state()
            .promotes_on_launch(self.launch_has_session_publisher());
        // OMP seeds its poller with the in-memory sid. Keeping the pin there
        // would suppress the first equal observation, which is the launch's
        // confirmation. Leave the durable sid intact but make this launch's
        // generation report it back through the guarded sync path.
        let await_omp_pin_confirmation = matches!(
            (&expected_prior_intent, new_sid.as_deref()),
            (ResumeIntent::Use(pinned), Some(sid)) if pinned == sid
        ) && self.resolved_capture_backend()
            == Some(crate::agents::SessionCaptureBackend::Omp)
            && self
                .omp_capture_generation
                .as_deref()
                .is_some_and(|generation| !generation.starts_with("tombstone-"));

        let instance_id = self.id.clone();
        let new_sid_for_closure = new_sid.clone();
        let expected_prior_intent_for_closure = expected_prior_intent.clone();
        let mut cleared_holder_ids = Vec::new();
        #[cfg(test)]
        let _fail_guard =
            test_support::apply(storage.storage(), &self.id, test_support::Stage::Finalize);
        let outcome = storage.update(|instances, _groups| {
            let Some(index) = instances
                .iter()
                .position(|instance| instance.id == instance_id)
            else {
                return Ok(SidWrite::Failed);
            };
            if self.lifecycle_reservation_is_owned(
                LifecycleOperation::Launch,
                self.lifecycle_generation,
            ) && !instances[index].lifecycle_reservation_is_owned(
                LifecycleOperation::Launch,
                self.lifecycle_generation,
            ) {
                return Ok(SidWrite::Skipped);
            }
            if !expected.matches(&instances[index]) {
                return Ok(SidWrite::Skipped);
            }
            if let Some(sid) = new_sid_for_closure.as_deref() {
                let binding = self
                    .agent_session_binding
                    .as_ref()
                    .filter(|binding| binding.session_id == sid);
                let source = binding
                    .filter(|binding| binding.provenance != ConversationProvenance::Unknown)
                    .and_then(|binding| binding.execution.as_ref());
                let owns = |id: Option<&str>, owner: Option<&ConversationBinding>| {
                    id == Some(sid) && crate::session::capture::owner_excludes(source, owner, sid)
                };
                let consumed_pin = binding.is_some_and(|binding| {
                    let Some(original) = expected.resume_binding.as_ref() else {
                        return false;
                    };
                    if !binding.is_known() {
                        return false;
                    }
                    match (&expected_prior_intent_for_closure, &self.resume_intent) {
                        (ResumeIntent::Use(pinned), _) if pinned == sid => original == binding,
                        (ResumeIntent::Use(pinned), ResumeIntent::Use(current)) => {
                            current == sid
                                && original.session_id == *pinned
                                && original.is_known()
                                && self.resume_binding.as_ref() == Some(binding)
                                && binding
                                    .execution
                                    .as_ref()
                                    .is_some_and(|execution| execution.agent == "hermes")
                                && binding.execution == original.execution
                                && binding.provenance == original.provenance
                                && binding.transcript_path == original.transcript_path
                        }
                        _ => false,
                    }
                });
                let refuses_transfer = |id: Option<&str>, owner: Option<&ConversationBinding>| {
                    owns(id, owner)
                        && (!consumed_pin
                            || !owner
                                .filter(|binding| binding.session_id == sid)
                                .is_some_and(ConversationBinding::is_known))
                };
                if instances
                    .iter()
                    .filter(|peer| peer.id != instance_id)
                    .any(|peer| {
                        refuses_transfer(
                            peer.agent_session_id.as_deref(),
                            peer.agent_session_binding.as_ref(),
                        ) || peer.prior_tool_session_ids.values().any(|parked| {
                            refuses_transfer(
                                parked.agent_session_id.as_deref(),
                                parked.agent_session_binding.as_ref(),
                            )
                        })
                    })
                {
                    return Ok(SidWrite::Skipped);
                }
                for peer in instances.iter_mut().filter(|peer| peer.id != instance_id) {
                    if owns(
                        peer.agent_session_id.as_deref(),
                        peer.agent_session_binding.as_ref(),
                    ) {
                        cleared_holder_ids.push(peer.id.clone());
                        peer.set_agent_conversation(None, None, None);
                        peer.resume_probe_failed_sid = None;
                    }
                    peer.prior_tool_session_ids.retain(|_, parked| {
                        if owns(
                            parked.agent_session_id.as_deref(),
                            parked.agent_session_binding.as_ref(),
                        ) {
                            parked.agent_session_id = None;
                            parked.agent_session_binding = None;
                            parked.pi_session_path = None;
                        }
                        !parked.is_empty()
                    });
                }
            }
            let instance = &mut instances[index];
            instance.set_agent_conversation(
                new_sid_for_closure.clone(),
                self.agent_session_binding.clone(),
                self.pi_session_path.clone(),
            );
            instance.active_execution = self.active_execution.clone();
            instance
                .retroactive_capture_excludes
                .clone_from(&self.retroactive_capture_excludes);
            instance.resume_probe_failed_sid = None;
            if promote_one_shot {
                instance.resume_intent = ResumeIntent::Default;
                instance.resume_binding = None;
            } else {
                instance.resume_intent = self.resume_intent.clone();
                instance.resume_binding = self.resume_binding.clone();
            }
            Ok(SidWrite::Applied)
        });

        match outcome {
            Ok(SidWrite::Applied) => {
                // Outside the flock: a live cleared holder may still advertise
                // the taken sid via AOE_CAPTURED_SESSION_ID, which
                // `build_exclusion_set` treats as ownership truth, so the new
                // owner would exclude its own sid until the holder's next
                // capture republishes. Unset it best-effort; a holder with no
                // tmux session (stopped) has no env to poison.
                for holder_id in &cleared_holder_ids {
                    let Some(tmux_name) = tmux_env_session_name_for_instance_id(holder_id) else {
                        continue;
                    };
                    if let Err(e) = crate::tmux::env::remove_hidden_env(
                        &tmux_name,
                        crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY,
                    ) {
                        tracing::warn!(target: "session.store",
                        holder = %holder_id,
                        "Failed to clear taken sid from stale holder's tmux env: {e}");
                    }
                }
                self.resume_probe_failed_sid = None;
                if promote_one_shot {
                    if let Ok(insts) = storage.load() {
                        if let Some(disk) = insts.into_iter().find(|i| i.id == self.id) {
                            self.adopt_conversation_state(disk.conversation_state());
                            self.resume_probe_failed_sid = disk.resume_probe_failed_sid;
                        }
                    }
                }
                if await_omp_pin_confirmation {
                    self.set_agent_conversation(None, None, None);
                }
                SidPersistOutcome::Published
            }
            Ok(SidWrite::Skipped)
            | Ok(SidWrite::OwnershipConflict)
            | Ok(SidWrite::PinnedForeign) => match storage.load() {
                Ok(insts) => match insts.into_iter().find(|i| i.id == self.id) {
                    Some(disk) => {
                        self.adopt_conversation_state(disk.conversation_state());
                        self.resume_probe_failed_sid = disk.resume_probe_failed_sid;
                        let disk_still_awaits_confirmation = matches!(
                            (&self.resume_intent, self.agent_session_id.as_deref()),
                            (ResumeIntent::Use(pinned), Some(sid)) if pinned == sid
                        );
                        if await_omp_pin_confirmation && disk_still_awaits_confirmation {
                            self.set_agent_conversation(None, None, None);
                        }
                        SidPersistOutcome::Published
                    }
                    None => {
                        tracing::warn!(target: "session.store",
                            "Skipped reload found no row for {}; leaving memory and env untouched",
                            self.id
                        );
                        SidPersistOutcome::Skip
                    }
                },
                Err(e) => {
                    tracing::warn!(target: "session.store",
                        "Skipped reload failed for {}: {}; leaving memory and env untouched",
                        self.id, e
                    );
                    SidPersistOutcome::Skip
                }
            },
            Ok(SidWrite::Failed) => {
                tracing::warn!(target: "session.store",
                    "Finalize persist found no instance row for {}",
                    self.id
                );
                SidPersistOutcome::Skip
            }
            Err(e) => {
                tracing::warn!(target: "session.store",
                    "Failed to persist session state for {}: {}",
                    self.id,
                    e
                );
                SidPersistOutcome::Skip
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn persist_session_id(
        &mut self,
        profile: &str,
        expected: &ConversationState,
    ) -> SidPersistOutcome {
        let Ok(storage) = crate::session::storage::Storage::new(profile, self.resolve_file_watch())
        else {
            return SidPersistOutcome::Skip;
        };
        self.persist_session_id_with_storage(&storage, expected)
    }

    /// Publish the child without changing the Fork target still being validated.
    /// Advance the finalization baseline only after the durable commit succeeds.
    pub(super) fn persist_fork_adoption(
        &self,
        profile: &str,
        expected: &mut ConversationState,
    ) -> SidPersistOutcome {
        let Some(sid) = self.agent_session_id.clone() else {
            return SidPersistOutcome::Skip;
        };
        if !is_valid_session_id(&sid) {
            tracing::warn!(target: "session.store", instance = %self.id, sid = ?sid,
                "refusing to persist an invalid forked session ID");
            return SidPersistOutcome::Skip;
        }
        let storage =
            match crate::session::storage::Storage::new(profile, self.resolve_file_watch()) {
                Ok(storage) => storage,
                Err(error) => {
                    tracing::warn!(target: "session.store", instance = %self.id, %error,
                        "failed to create storage for fork adoption");
                    return SidPersistOutcome::Skip;
                }
            };
        #[cfg(test)]
        let _fail_guard = test_support::apply(&storage, &self.id, test_support::Stage::Adoption);
        let instance_id = self.id.clone();
        let binding = self.agent_session_binding.clone();
        let pi_session_path = self.pi_session_path.clone();
        let outcome = storage.update(|instances, _groups| {
            let Some(index) = instances
                .iter()
                .position(|instance| instance.id == instance_id)
            else {
                return Ok(None);
            };
            if !expected.matches(&instances[index]) {
                return Ok(None);
            }
            instances[index].set_agent_conversation(Some(sid), binding, pi_session_path);
            // Keep the child reusable even if the process stops before finalization.
            instances[index].resume_intent = ResumeIntent::Default;
            instances[index].resume_binding = None;
            Ok(Some(instances[index].conversation_state()))
        });
        match outcome {
            Ok(Some(committed)) => {
                *expected = committed;
                SidPersistOutcome::Published
            }
            Ok(None) => SidPersistOutcome::Skip,
            Err(error) => {
                tracing::warn!(target: "session.store", instance = %self.id, %error,
                    "failed to persist fork adoption");
                SidPersistOutcome::Skip
            }
        }
    }
}

/// Whether a captured `sid` may commit over `intent`, and whether it completes
/// a pending fork. A minting fork stays pending until its child is seen, so the
/// parent id is refused; any other fork refuses capture entirely.
pub(crate) fn fork_capture_gate(
    intent: &ResumeIntent,
    expected: &ConversationState,
    sid: &str,
) -> Option<bool> {
    match intent {
        ResumeIntent::Fork { from } if expected.awaits_fork_child() => {
            (from != sid).then_some(true)
        }
        ResumeIntent::Fork { .. } => None,
        _ => Some(false),
    }
}

pub(crate) fn persist_session_with_storage(
    storage: &dyn crate::session::SessionStore,
    instance_id: &str,
    observation: &crate::session::poller::SessionIdObservation,
    expected: &ConversationState,
    selection: Option<&mut [u8; 32]>,
) -> CaptureCommit {
    use crate::session::poller::SessionIdGuard;
    let session_id = observation.sid.as_str();
    if !is_valid_session_id(session_id) {
        return CaptureCommit::unapplied(SidWrite::Failed);
    }
    if observation.execution != expected.active {
        return CaptureCommit::unapplied(SidWrite::Skipped);
    }
    let binding = observation.conversation_binding();
    let mut next_selection = None;
    let result = storage.update(|instances, _groups| {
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
        let Some(completes_fork) = fork_capture_gate(&instance.resume_intent, expected, session_id)
        else {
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
        // A pin to another conversation is a deliberate refusal, not a race:
        // report it distinctly so teardown can proceed without touching the
        // pin. Only the sid mismatch qualifies; a divergent execution binding
        // for the pinned sid stays a namespace doubt (`Skipped`).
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
        let owns = |sid: Option<&str>, owner: Option<&ConversationBinding>| {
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
        let pi_session_path = instance.observed_pi_session_path(observation);
        let instance = &mut instances[index];
        // Qualification of the same durable sid does not prove that a failed
        // resume now works. Only a different sid resets the loop breaker.
        let new_conversation = instance.agent_session_id.as_deref() != Some(session_id);
        let binding = binding.or_else(|| instance.observed_binding(observation));
        instance.set_agent_conversation(Some(session_id.into()), binding, pi_session_path);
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
    });
    match result {
        Ok(outcome) => {
            if outcome.outcome == SidWrite::Applied {
                if let (Some(selection), Some(next)) = (selection, next_selection) {
                    *selection = next;
                }
            }
            outcome
        }
        Err(error) => {
            tracing::warn!(target: "session.store", "Cannot persist captured conversation: {error}");
            CaptureCommit::unapplied(SidWrite::Failed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_watch::FileWatchService;
    use crate::session::storage::Storage;
    use crate::session::GroupTree;
    use serial_test::serial;
    use tempfile::{tempdir, TempDir};

    const VALID_SID: &str = "019342ab-1234-7def-8901-abcdef012345";

    fn expected_state(tool: &str, sid: Option<&str>, intent: ResumeIntent) -> ConversationState {
        ConversationState {
            tool: tool.to_owned(),
            session_id: sid.map(str::to_owned),
            binding: None,
            intent,
            resume_binding: None,
            active: None,
            pi_session_path: None,
        }
    }

    fn observation(sid: &str) -> crate::session::poller::SessionIdObservation {
        crate::session::poller::SessionIdObservation::unguarded(sid.to_owned())
    }
    /// Isolated home plus a profile whose sessions.json holds `insts`.
    fn seeded(
        profile: &str,
        insts: &[&Instance],
    ) -> (TempDir, crate::session::test_support::EnvGuard, Storage) {
        let temp = tempdir().unwrap();
        let guard = crate::session::test_support::isolate_home(temp.path());
        seed(profile, insts);
        (temp, guard, Storage::new_unwatched(profile).unwrap())
    }

    fn seed(profile: &str, insts: &[&Instance]) {
        let owned: Vec<Instance> = insts.iter().map(|i| (*i).clone()).collect();
        Storage::new_unwatched(profile)
            .unwrap()
            .update(|i, g| {
                *i = owned.clone();
                *g = GroupTree::new_with_groups(&owned, &[]).get_all_groups();
                Ok(())
            })
            .unwrap();
    }

    fn make_inst(profile: &str, title: &str) -> Instance {
        let mut inst = Instance::new(title, "/tmp/x");
        inst.source_profile = profile.to_string();
        inst
    }

    fn disk_sid(profile: &str, id: &str) -> Option<String> {
        Storage::new_unwatched(profile)
            .unwrap()
            .load()
            .unwrap()
            .into_iter()
            .find(|i| i.id == id)
            .unwrap()
            .agent_session_id
    }

    #[test]
    #[serial]
    fn capture_selection_witness_requires_an_applied_confirmed_cas() {
        struct CommitThenFail<'a>(&'a Storage);
        impl crate::session::SessionStore for CommitThenFail<'_> {
            fn storage(&self) -> &Storage {
                self.0
            }
            fn load(&self) -> Result<Vec<Instance>> {
                crate::session::SessionStore::load(self.0)
            }
            fn check_available(&self) -> Result<()> {
                crate::session::SessionStore::check_available(self.0)
            }
            fn configuration(
                &self,
                profile: Option<&str>,
            ) -> Result<crate::session::config::Config> {
                crate::session::SessionStore::configuration(self.0, profile)
            }
            fn commit(&self, mutation: &mut crate::session::SessionMutation<'_>) -> Result<()> {
                crate::session::SessionStore::commit(self.0, mutation)?;
                Err(crate::session::SessionCommitApplied.into())
            }
            fn managed_capture_store_is_exclusive(
                &self,
                current: &Instance,
                backend: crate::agents::SessionCaptureBackend,
                current_store: &std::path::Path,
            ) -> Result<bool> {
                crate::session::SessionStore::managed_capture_store_is_exclusive(
                    self.0,
                    current,
                    backend,
                    current_store,
                )
            }
            fn commit_sandbox_checkpoint(
                &self,
                checkpoint: crate::migrations::v027_isolate_sandbox_stores::LockedSandboxCheckpoint<
                    '_,
                >,
            ) -> Result<()> {
                crate::session::SessionStore::commit_sandbox_checkpoint(self.0, checkpoint)
            }
            fn migrate_sandbox_store(
                &self,
                id: &str,
                runtime: &crate::containers::ContainerRuntime,
            ) -> Result<()> {
                crate::session::SessionStore::migrate_sandbox_store(self.0, id, runtime)
            }
        }
        const BEFORE: &str = "22f13307-461c-4161-908e-95a247fac750";
        for case in ["applied", "foreign-before-cas", "pinned", "applied-io"] {
            let mut inst = make_inst("capture-selection-witness", case);
            inst.tool = "pi".into();
            inst.agent_session_id = Some(BEFORE.into());
            if case == "pinned" {
                inst.resume_intent = ResumeIntent::Use(BEFORE.into());
            }
            let (_temp, _home, storage) = seeded("capture-selection-witness", &[&inst]);
            let mut witness = inst.native_preparation_selection().unwrap();
            let original = witness;
            if case == "foreign-before-cas" {
                storage
                    .update(|rows, _| {
                        rows[0].extra_args = "--peer-selection".into();
                        Ok(())
                    })
                    .unwrap();
            }
            let path = format!("/tmp/transcript_{VALID_SID}.jsonl");
            let observed = crate::session::poller::SessionIdObservation::instance_sidecar(
                VALID_SID.into(),
                Some(path),
            );
            let failing = CommitThenFail(&storage);
            let store: &dyn crate::session::SessionStore = if case == "applied-io" {
                &failing
            } else {
                &storage
            };
            let commit = persist_session_with_storage(
                store,
                &inst.id,
                &observed,
                &inst.conversation_state(),
                Some(&mut witness),
            );
            let durable = storage.load().unwrap().remove(0);
            match case {
                "applied" => {
                    assert_eq!(commit.outcome, SidWrite::Applied);
                    assert_ne!(witness, original);
                    assert_eq!(witness, durable.native_preparation_selection().unwrap());
                }
                "foreign-before-cas" => {
                    assert_eq!(commit.outcome, SidWrite::Skipped);
                    assert_eq!(witness, original);
                    assert_eq!(durable.agent_session_id.as_deref(), Some(BEFORE));
                    assert_eq!(durable.extra_args, "--peer-selection");
                }
                "pinned" => {
                    assert_eq!(commit.outcome, SidWrite::PinnedForeign);
                    assert_eq!(witness, original);
                    assert_eq!(durable.resume_intent, ResumeIntent::Use(BEFORE.into()));
                }
                "applied-io" => {
                    assert_eq!(commit.outcome, SidWrite::Failed);
                    assert_eq!(witness, original);
                    assert_eq!(durable.agent_session_id.as_deref(), Some(VALID_SID));
                    assert_ne!(witness, durable.native_preparation_selection().unwrap());
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    #[serial]
    fn launch_publication_preserves_a_newer_same_sid_generation() {
        let profile = "superseded-launch-publication";
        let mut instance = make_inst(profile, "superseded");
        instance.agent_session_id = Some(VALID_SID.into());
        let (_temp, _home, storage) = seeded(profile, &[&instance]);
        let generation = instance
            .acquire_lifecycle_reservation(
                &storage,
                LifecycleOperation::Launch,
                Some(Status::Starting),
            )
            .unwrap();
        let expected = instance.conversation_state();
        storage
            .update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == instance.id).unwrap();
                row.lifecycle_generation += 1;
                row.lifecycle_reservation = None;
                row.status = Status::Running;
                row.resume_probe_failed_sid = Some(VALID_SID.into());
                Ok(())
            })
            .unwrap();
        let _ = instance.persist_session_id_with_storage(&storage, &expected);
        let stored = storage.load().unwrap().remove(0);
        assert_eq!(stored.lifecycle_generation, generation + 1);
        assert!(stored.lifecycle_reservation.is_none());
        assert_eq!(stored.status, Status::Running);
        assert_eq!(stored.agent_session_id.as_deref(), Some(VALID_SID));
        assert_eq!(stored.resume_probe_failed_sid.as_deref(), Some(VALID_SID));
        assert_eq!(stored.conversation_state(), expected);
    }
    #[test]
    #[serial]
    fn fork_publication_advances_finalization_without_overwriting_peer_changes() {
        use crate::session::{ConversationBinding, ConversationProvenance, ExecutionBinding};
        for conflict in ["none", "before", "after"] {
            let profile = "fork-finalization";
            let mut inst = make_inst(profile, "fork");
            inst.tool = "opencode".into();
            inst.resume_intent = ResumeIntent::Fork {
                from: "ses_parent".into(),
            };
            let original = inst.conversation_state();
            let (_temp, _home, storage) = seeded(profile, &[&inst]);
            let mut expected = original.clone();
            let binding = ExecutionBinding {
                agent: "opencode".into(),
                stores: vec!["/tmp/store-a".into()],
                configuration: Vec::new(),
                exported_default_store: None,
                cwd: "/tmp/x".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
            };
            inst.set_agent_conversation(
                Some(VALID_SID.into()),
                Some(ConversationBinding {
                    session_id: VALID_SID.into(),
                    execution: Some(binding.clone()),
                    provenance: ConversationProvenance::Observed,
                    transcript_path: None,
                }),
                None,
            );
            if conflict == "before" {
                storage
                    .update(|rows, _| {
                        rows[0].resume_intent = ResumeIntent::Cleared;
                        Ok(())
                    })
                    .unwrap();
            }
            let outcome = inst.persist_fork_adoption(profile, &mut expected);
            if conflict == "before" {
                assert_eq!(outcome, SidPersistOutcome::Skip);
                let mut old = inst.clone();
                old.adopt_conversation_state(original.clone());
                assert!(expected.matches(&old));
                assert_eq!(
                    storage.load().unwrap()[0].resume_intent,
                    ResumeIntent::Cleared
                );
                continue;
            }
            assert_eq!(outcome, SidPersistOutcome::Published);
            assert!(expected.matches(&storage.load().unwrap()[0]));
            assert!(matches!(inst.resume_intent, ResumeIntent::Fork { .. }));
            inst.active_execution = Some(ActiveExecution {
                launch_id: "new-launch".into(),
                binding,
                capture: None,
                container: None,
                container_cwd: None,
            });
            if conflict == "after" {
                storage
                    .update(|rows, _| {
                        rows[0].resume_intent = ResumeIntent::Cleared;
                        Ok(())
                    })
                    .unwrap();
            }
            let _ = inst.persist_session_id_with_storage(&storage, &expected);
            let disk = storage.load().unwrap();
            if conflict == "after" {
                assert_eq!(disk[0].resume_intent, ResumeIntent::Cleared);
                assert!(disk[0].active_execution.is_none());
            } else {
                assert_eq!(
                    disk[0]
                        .active_execution
                        .as_ref()
                        .map(|active| active.launch_id.as_str()),
                    Some("new-launch")
                );
                assert_eq!(disk[0].agent_session_id.as_deref(), Some(VALID_SID));
                assert_eq!(disk[0].resume_intent, ResumeIntent::Default);
            }
        }
    }

    #[test]
    #[serial]
    fn minting_fork_keeps_intent_until_the_child_is_captured() {
        const PARENT: &str = "019342ab-1234-7def-8901-abcdef000001";
        let profile = "fork-awaits-child";
        let mut inst = make_inst(profile, "fork");
        inst.tool = "codex".into();
        let parent = crate::session::ConversationBinding {
            session_id: PARENT.into(),
            execution: None,
            provenance: crate::session::ConversationProvenance::Observed,
            transcript_path: None,
        };
        inst.resume_intent = ResumeIntent::Fork {
            from: PARENT.into(),
        };
        inst.resume_binding = Some(parent.clone());
        let (_temp, _home, storage) = seeded(profile, &[&inst]);
        let expected = inst.conversation_state();
        assert!(expected.awaits_fork_child());

        // Launch finalization with no child observed keeps the fork target.
        let _ = inst.persist_session_id_with_storage(&storage, &expected);
        let row = storage.load().unwrap().remove(0);
        assert_eq!(
            row.resume_intent,
            ResumeIntent::Fork {
                from: PARENT.into()
            }
        );
        assert_eq!(row.resume_binding, Some(parent));
        assert_eq!(row.agent_session_id, None);

        // The parent id is not the child.
        let expected = row.conversation_state();
        let parent_commit =
            persist_session_with_storage(&storage, &inst.id, &observation(PARENT), &expected, None);
        assert_eq!(parent_commit.outcome, SidWrite::Skipped);
        assert!(matches!(
            storage.load().unwrap()[0].resume_intent,
            ResumeIntent::Fork { .. }
        ));

        // The captured child binds and retires the fork target in one commit.
        let commit = persist_session_with_storage(
            &storage,
            &inst.id,
            &observation(VALID_SID),
            &expected,
            None,
        );
        assert_eq!(commit.outcome, SidWrite::Applied);
        let row = storage.load().unwrap().remove(0);
        assert_eq!(row.agent_session_id.as_deref(), Some(VALID_SID));
        assert_eq!(row.resume_intent, ResumeIntent::Default);
        assert!(row.resume_binding.is_none());
    }

    #[test]
    #[serial]
    fn legacy_capture_does_not_cross_a_tool_swap() {
        let profile = "capture-tool-swap";
        let mut snapshot = make_inst(profile, "legacy");
        snapshot.tool = "claude".into();
        let expected = snapshot.conversation_state();
        let (_temp, _home, storage) = seeded(profile, &[&snapshot]);
        storage
            .update(|rows, _| {
                rows[0].tool = "codex".into();
                Ok(())
            })
            .unwrap();
        let observed =
            crate::session::poller::SessionIdObservation::instance_sidecar(VALID_SID.into(), None);
        assert_eq!(
            persist_session_with_storage(&storage, &snapshot.id, &observed, &expected, None)
                .outcome,
            SidWrite::Skipped
        );
        assert!(storage.load().unwrap()[0].agent_session_id.is_none());
    }

    #[test]
    #[serial]
    fn persist_session_to_storage_is_cas_guarded() {
        for (prior, expected, disk) in [
            (Some("old"), SidWrite::Applied, "new"),
            (Some("stale"), SidWrite::Skipped, "old"),
        ] {
            let profile = "cas-persist";
            let mut inst = make_inst(profile, "title");
            inst.agent_session_id = Some("old".to_string());
            let (_temp, _home, _) = seeded(profile, &[&inst]);
            let write = persist_session_to_storage(
                profile,
                &inst.id,
                &observation("new"),
                &expected_state(&inst.tool, prior, ResumeIntent::Default),
                &FileWatchService::noop(),
            );
            assert_eq!(write.outcome, expected);
            assert_eq!(disk_sid(profile, &inst.id).as_deref(), Some(disk));
        }
    }

    #[test]
    #[serial]
    fn captured_observation_clears_failed_marker_only_for_a_different_sid() {
        use crate::session::instance::ActiveExecution;
        use crate::session::{ConversationBinding, ExecutionBinding};

        const OTHER_SID: &str = "019342aa-2222-7eee-8fff-aaaabbbbcccc";
        for (case, qualified, prior_binding, captured_sid) in [
            ("qualified-replay", true, true, VALID_SID),
            ("binding-enrichment", true, false, VALID_SID),
            ("source-less-replay", false, true, VALID_SID),
            ("different-sid", true, true, OTHER_SID),
        ] {
            let profile = "capture-failed-marker";
            let mut inst = make_inst(profile, case);
            let source = ExecutionBinding {
                agent: "claude".into(),
                stores: vec!["/tmp/sessions/bucket".into()],
                configuration: Vec::new(),
                cwd: "/tmp/x".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            };
            inst.active_execution = Some(ActiveExecution {
                launch_id: "failed-generation".into(),
                binding: source.clone(),
                capture: None,
                container: None,
                container_cwd: None,
            });
            let mut observed = observation(captured_sid);
            observed.execution = inst.active_execution.clone();
            if qualified {
                observed.scope_to(source);
            }
            inst.agent_session_id = Some(VALID_SID.into());
            inst.agent_session_binding = prior_binding.then(|| ConversationBinding {
                session_id: VALID_SID.into(),
                ..observed
                    .conversation_binding()
                    .unwrap_or_else(|| ConversationBinding::unknown(VALID_SID))
            });
            inst.resume_probe_failed_sid = Some(VALID_SID.into());
            let (_temp, _home, storage) = seeded(profile, &[&inst]);
            let expected = inst.conversation_state();

            assert_eq!(
                persist_session_with_storage(&storage, &inst.id, &observed, &expected, None)
                    .outcome,
                SidWrite::Applied,
                "{case}"
            );
            let rows = storage.load().unwrap();
            let row = &rows[0];
            assert_eq!(
                row.agent_session_id.as_deref(),
                Some(captured_sid),
                "{case}"
            );
            if qualified {
                assert_eq!(
                    row.agent_session_binding,
                    observed.conversation_binding(),
                    "{case}"
                );
            }
            assert_eq!(
                row.resume_probe_failed_sid.as_deref(),
                (captured_sid == VALID_SID).then_some(VALID_SID),
                "{case}"
            );
        }
    }

    #[test]
    #[serial]
    fn captured_foreign_sid_cannot_replace_a_pinned_conversation() {
        const OTHER_SID: &str = "019342aa-2222-7eee-8fff-aaaabbbbcccc";
        let profile = "capture-pinned-foreign";
        let mut inst = make_inst(profile, "pinned");
        inst.agent_session_id = Some(VALID_SID.into());
        inst.resume_intent = ResumeIntent::Use(VALID_SID.into());
        let (_temp, _home, storage) = seeded(profile, &[&inst]);
        let expected = inst.conversation_state();

        assert_eq!(
            persist_session_with_storage(
                &storage,
                &inst.id,
                &observation(OTHER_SID),
                &expected,
                None
            )
            .outcome,
            SidWrite::PinnedForeign
        );
        let disk = storage.load().unwrap();
        assert_eq!(disk[0].agent_session_id.as_deref(), Some(VALID_SID));
        assert_eq!(disk[0].resume_intent, ResumeIntent::Use(VALID_SID.into()));

        assert_eq!(
            persist_session_with_storage(
                &storage,
                &inst.id,
                &observation(VALID_SID),
                &expected,
                None
            )
            .outcome,
            SidWrite::Applied,
            "the pin must still accept its own conversation"
        );
    }

    #[test]
    #[serial]
    fn omp_pin_confirmation_keeps_retrying_an_ownership_conflict() {
        use crate::session::instance::ActiveExecution;
        use crate::session::{ConversationBinding, ConversationProvenance, ExecutionBinding};

        let profile = "sid-omp-pin-conflict";
        let generation = "019342ab-1234-7def-8901-999999999999";
        let source = ExecutionBinding {
            agent: "omp".into(),
            stores: vec!["/tmp/omp-store".into()],
            configuration: Vec::new(),
            exported_default_store: Some(false),
            cwd: "/tmp/x".into(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
        };
        let conversation = ConversationBinding {
            session_id: VALID_SID.into(),
            execution: Some(source.clone()),
            provenance: ConversationProvenance::Observed,
            transcript_path: None,
        };
        let mut owner = make_inst(profile, "owner");
        owner.set_agent_conversation(Some(VALID_SID.into()), Some(conversation.clone()), None);
        let mut claimant = make_inst(profile, "pin-confirmation");
        claimant.tool = "omp".into();
        claimant.agent_session_id = Some(VALID_SID.into());
        claimant.agent_session_binding = Some(conversation.clone());
        claimant.resume_intent = ResumeIntent::Use(VALID_SID.into());
        claimant.resume_binding = Some(conversation);
        claimant.omp_capture_generation = Some(generation.into());
        claimant.active_execution = Some(ActiveExecution {
            launch_id: generation.into(),
            binding: source.clone(),
            capture: None,
            container: None,
            container_cwd: None,
        });
        let (_temp, _home, storage) = seeded(profile, &[&owner, &claimant]);
        let mut observed =
            crate::session::poller::SessionIdObservation::omp(VALID_SID.into(), generation.into());
        observed.execution = claimant.active_execution.clone();
        observed.scope_to(source);
        assert!(observed.confirms_omp_pin(&claimant.resume_intent));

        assert_eq!(
            persist_session_with_storage(
                &storage,
                &claimant.id,
                &observed,
                &claimant.conversation_state(),
                None,
            )
            .outcome,
            SidWrite::Skipped,
            "an unproven pin must remain retryable"
        );
    }

    #[test]
    #[serial]
    fn foreign_and_parked_owners_guard_published_sid_by_namespace() {
        use crate::session::instance::{ActiveExecution, PriorToolSession};
        use crate::session::{ConversationBinding, ConversationProvenance, ExecutionBinding};
        let sid = VALID_SID;
        for (namespace, expected) in [
            ("same", SidWrite::OwnershipConflict),
            ("unknown", SidWrite::OwnershipConflict),
            ("different", SidWrite::Applied),
        ] {
            let profile = "sid-parked-owner-namespace";
            let mut claimant = make_inst(profile, "claimant");
            let source = ExecutionBinding {
                agent: "omp".into(),
                stores: vec!["/tmp/sessions/bucket".into()],
                configuration: Vec::new(),
                cwd: "/tmp/x".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            };
            claimant.active_execution = Some(ActiveExecution {
                launch_id: "qualified".into(),
                binding: source.clone(),
                capture: None,
                container: None,
                container_cwd: None,
            });
            let mut parked = make_inst(profile, "parked");
            let mut other = source.clone();
            other.stores = vec!["/tmp/other-store/bucket".into()];
            let binding = if namespace == "unknown" {
                ConversationBinding::unknown(sid)
            } else {
                ConversationBinding {
                    session_id: sid.into(),
                    execution: Some(if namespace == "same" {
                        source.clone()
                    } else {
                        other
                    }),
                    provenance: ConversationProvenance::Observed,
                    transcript_path: None,
                }
            };
            parked.prior_tool_session_ids.insert(
                "omp".into(),
                PriorToolSession {
                    agent_session_id: Some(sid.into()),
                    agent_session_binding: Some(binding),
                    ..Default::default()
                },
            );
            let (_tmp, _home, storage) = seeded(profile, &[&parked, &claimant]);
            let mut observed = observation(sid);
            observed.execution = claimant.active_execution.clone();
            observed.scope_to(source);
            assert_eq!(
                persist_session_to_storage(
                    profile,
                    &claimant.id,
                    &observed,
                    &claimant.conversation_state(),
                    &FileWatchService::noop()
                )
                .outcome,
                expected,
                "{namespace}"
            );
            assert_eq!(
                disk_sid(profile, &claimant.id).as_deref(),
                (expected == SidWrite::Applied).then_some(sid),
                "{namespace}"
            );
            assert_eq!(
                storage.load().unwrap()[0].prior_tool_session_ids["omp"]
                    .agent_session_id
                    .as_deref(),
                Some(sid)
            );
        }
        let profile = "sid-foreign-on-disk";
        let mut owner = make_inst(profile, "owner");
        owner.agent_session_id = Some(sid.into());
        let claimant = make_inst(profile, "claimant");
        let (_tmp, _home, storage) = seeded(profile, &[&owner, &claimant]);
        assert_eq!(
            persist_session_with_storage(
                &storage,
                &claimant.id,
                &observation(sid),
                &claimant.conversation_state(),
                None,
            )
            .outcome,
            SidWrite::OwnershipConflict
        );
        assert_eq!(disk_sid(profile, &claimant.id), None);
        assert_eq!(disk_sid(profile, &owner.id).as_deref(), Some(sid));
    }

    #[test]
    #[serial]
    fn pi_ownership_is_stable_before_and_after_transcript_publication() {
        use crate::session::instance::{ActiveExecution, CaptureContext, SessionSidecarSource};
        use crate::session::{ConversationBinding, ConversationProvenance, ExecutionBinding};

        let sid = VALID_SID;
        let launch = "22222222-3333-4333-8444-555555555555";

        for (case, publish_transcript) in [("id-only", false), ("with-transcript", true)] {
            let (_hooks, _base, _hooks_tmp) = crate::hooks::test_support::BaseGuard::ready();
            let profile = format!("sid-pi-{case}");
            let root = tempdir().unwrap();
            // The reader canonicalizes the published path, so the capture root must be canonical
            // too: a symlinked TMPDIR otherwise fails the containment check.
            let root = crate::session::capture::canonicalize_or_raw(root.path().to_str().unwrap());
            let transcript_parent = root.join("sessions/project");
            let transcript =
                transcript_parent.join(format!("2026-01-01T00-00-00-000Z_{sid}.jsonl"));
            std::fs::create_dir_all(&transcript_parent).unwrap();
            std::fs::write(
                &transcript,
                format!("{}\n", serde_json::json!({"type": "session", "id": sid})),
            )
            .unwrap();
            let binding = ExecutionBinding {
                agent: "pi".into(),
                stores: vec![root.clone()],
                configuration: Vec::new(),
                exported_default_store: Some(false),
                cwd: root.clone(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
            };
            let owner_binding = ConversationBinding {
                session_id: sid.into(),
                execution: Some(ExecutionBinding {
                    stores: vec![transcript_parent.clone()],
                    ..binding.clone()
                }),
                provenance: ConversationProvenance::Observed,
                transcript_path: Some(transcript.clone()),
            };
            let mut owner = make_inst(&profile, "owner");
            owner.set_agent_conversation(Some(sid.into()), Some(owner_binding), None);
            let mut claimant = make_inst(&profile, "claimant");
            let sidecar_source = SessionSidecarSource::host_hooks(&claimant.id);
            claimant.active_execution = Some(ActiveExecution {
                launch_id: launch.into(),
                binding: binding.clone(),
                capture: Some(CaptureContext::Pi {
                    source: sidecar_source.clone(),
                    root: root.clone(),
                }),
                container: None,
                container_cwd: None,
            });
            let (_temp, _home, storage) = seeded(&profile, &[&owner, &claimant]);
            crate::hooks::write_session_id_via_guard(&claimant.id, sid, Some(launch)).unwrap();
            if publish_transcript {
                let sidecar = crate::hooks::ensure_instance_dir_path(&claimant.id).unwrap();
                std::fs::write(
                    sidecar.join(format!("session_path.{launch}")),
                    transcript.to_string_lossy().as_bytes(),
                )
                .unwrap();
            }
            let observed = crate::session::capture::read_pi_session_observation(
                &claimant.id,
                &sidecar_source,
                claimant.active_execution.as_ref(),
                false,
            )
            .expect("the Pi sidecar publishes a valid observation");
            // The two cases must differ, or the test would not pin the fix: only
            // a published transcript qualifies the claim.
            assert_eq!(
                observed.conversation_key().is_some(),
                publish_transcript,
                "{case} must decide ownership from the transcript, not from the id"
            );
            assert_eq!(
                observed.conversation_binding().is_some(),
                publish_transcript
            );
            assert_eq!(
                persist_session_with_storage(
                    &storage,
                    &claimant.id,
                    &observed,
                    &claimant.conversation_state(),
                    None,
                )
                .outcome,
                SidWrite::OwnershipConflict,
                "{case} must not change the one-owner decision"
            );
            assert_eq!(disk_sid(&profile, &owner.id).as_deref(), Some(sid));
            assert_eq!(disk_sid(&profile, &claimant.id), None);
        }

        let (_hooks, _base, _hooks_tmp) = crate::hooks::test_support::BaseGuard::ready();
        let profile = "sid-pi-unclaimed";
        let root = tempdir().unwrap();
        let root = root.path().to_path_buf();
        let binding = ExecutionBinding {
            agent: "pi".into(),
            stores: vec![root.clone()],
            configuration: Vec::new(),
            exported_default_store: Some(false),
            cwd: root.clone(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
        };
        let mut claimant = make_inst(profile, "claimant");
        let sidecar_source = SessionSidecarSource::host_hooks(&claimant.id);
        claimant.active_execution = Some(ActiveExecution {
            launch_id: launch.into(),
            binding: binding.clone(),
            capture: Some(CaptureContext::Pi {
                source: sidecar_source.clone(),
                root: root.clone(),
            }),
            container: None,
            container_cwd: None,
        });
        let (_temp, _home, storage) = seeded(profile, &[&claimant]);
        crate::hooks::write_session_id_via_guard(&claimant.id, sid, Some(launch)).unwrap();
        let observed = crate::session::capture::read_pi_session_observation(
            &claimant.id,
            &sidecar_source,
            claimant.active_execution.as_ref(),
            false,
        )
        .expect("the unclaimed Pi ID is capturable before publication");
        assert_eq!(
            persist_session_with_storage(
                &storage,
                &claimant.id,
                &observed,
                &claimant.conversation_state(),
                None,
            )
            .outcome,
            SidWrite::Applied,
            "an unclaimed ID remains capturable before publication"
        );
    }

    #[test]
    #[serial]
    fn known_pin_transfers_all_compatible_owners_but_not_stale_or_unknown_ones() {
        use crate::session::instance::PriorToolSession;
        use crate::session::{ConversationBinding, ConversationProvenance, ExecutionBinding};
        let profile = "sid-pin-owner-transfer";
        let sid = VALID_SID;
        let binding = ConversationBinding {
            session_id: sid.into(),
            execution: Some(ExecutionBinding {
                agent: "claude".into(),
                stores: vec!["/tmp/claude-store".into()],
                configuration: Vec::new(),
                cwd: "/tmp/x".into(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            }),
            provenance: ConversationProvenance::Asserted,
            transcript_path: None,
        };
        let mut first = make_inst(profile, "first");
        first.set_agent_conversation(Some(sid.into()), Some(binding.clone()), None);
        let mut second = make_inst(profile, "second");
        second.set_agent_conversation(Some(sid.into()), Some(binding.clone()), None);
        let mut parked = make_inst(profile, "parked");
        parked.prior_tool_session_ids.insert(
            "claude".into(),
            PriorToolSession {
                agent_session_id: Some(sid.into()),
                agent_session_binding: Some(binding.clone()),
                acp_session_id: Some("unrelated-acp".into()),
                ..Default::default()
            },
        );
        let mut pinned = make_inst(profile, "pinned");
        pinned.resume_intent = ResumeIntent::Use(sid.into());
        pinned.resume_binding = Some(binding.clone());
        let expected = pinned.conversation_state();
        let (_tmp, _home, storage) = seeded(profile, &[&first, &second, &parked, &pinned]);
        let mut live = pinned.clone();
        live.set_agent_conversation(Some(sid.into()), Some(binding.clone()), None);
        live.identity_publisher_launched = true;
        assert_eq!(
            live.persist_session_id_with_storage(&storage, &expected),
            SidPersistOutcome::Published
        );
        let disk = storage.load().unwrap();
        assert_eq!(
            disk.iter()
                .find(|row| row.id == pinned.id)
                .unwrap()
                .agent_session_id
                .as_deref(),
            Some(sid)
        );
        for owner in [&first, &second] {
            assert_eq!(
                disk.iter()
                    .find(|row| row.id == owner.id)
                    .unwrap()
                    .agent_session_id,
                None
            );
        }
        let parked_state = &disk
            .iter()
            .find(|row| row.id == parked.id)
            .unwrap()
            .prior_tool_session_ids["claude"];
        assert_eq!(parked_state.agent_session_id, None);
        assert_eq!(
            parked_state.acp_session_id.as_deref(),
            Some("unrelated-acp")
        );

        parked
            .prior_tool_session_ids
            .get_mut("claude")
            .unwrap()
            .agent_session_binding = None;
        seed(profile, &[&parked, &pinned]);
        let mut refused = pinned.clone();
        refused.set_agent_conversation(Some(sid.into()), Some(binding.clone()), None);
        assert_eq!(
            refused.persist_session_id_with_storage(&storage, &expected),
            SidPersistOutcome::Published
        );
        assert_eq!(disk_sid(profile, &pinned.id), None);
        assert_eq!(
            storage
                .load()
                .unwrap()
                .iter()
                .find(|row| row.id == parked.id)
                .unwrap()
                .prior_tool_session_ids["claude"]
                .agent_session_id
                .as_deref(),
            Some(sid)
        );

        first.agent_session_id = Some(sid.into());
        let launcher = make_inst(profile, "stale-launcher");
        seed(profile, &[&first, &launcher]);
        let mut stale = launcher.clone();
        stale.agent_session_id = Some(sid.into());
        let stale_expected = ConversationState {
            intent: ResumeIntent::Use(sid.into()),
            ..launcher.conversation_state()
        };
        assert_eq!(
            stale.persist_session_id_with_storage(&storage, &stale_expected),
            SidPersistOutcome::Published
        );
        assert_eq!(disk_sid(profile, &launcher.id), None);
        assert_eq!(disk_sid(profile, &first.id).as_deref(), Some(sid));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn persist_session_to_storage_delivers_notification_to_in_process_subscriber() {
        use crate::file_watch::{FileMatcher, WatchSpec};
        use std::time::Duration;

        let profile = "sid-persist-notify";
        let mut inst = make_inst(profile, "title");
        inst.agent_session_id = Some("old".to_string());
        let (_temp, _home, _) = seeded(profile, &[&inst]);

        let svc = FileWatchService::new().expect("init");
        let profile_dir = crate::session::get_profile_dir_path(profile).unwrap();
        let sessions_path = profile_dir.join("sessions.json");
        let (mut rx, _handle) = svc
            .subscribe_channel(
                WatchSpec {
                    dir: profile_dir,
                    matcher: FileMatcher::Exact(sessions_path),
                    debounce: Some(Duration::from_millis(75)),
                },
                4,
            )
            .expect("subscribe");

        let write = persist_session_to_storage(
            profile,
            &inst.id,
            &observation("new-sid"),
            &expected_state(&inst.tool, Some("old"), ResumeIntent::Default),
            &svc,
        );
        assert_eq!(write.outcome, SidWrite::Applied);
        let evt = tokio::time::timeout(Duration::from_millis(2_500), rx.recv())
            .await
            .expect("delivery within budget")
            .expect("dispatcher alive");
        assert_eq!(
            evt.path.file_name().and_then(|n| n.to_str()),
            Some("sessions.json")
        );
    }

    #[test]
    #[serial]
    fn persist_session_id_writes_none_atomically_when_sid_absent() {
        let temp = tempdir().unwrap();
        let profile = "persist-none-sid";
        let storage = Storage::new_for_test_path(
            profile,
            temp.path()
                .join("profiles")
                .join(profile)
                .join("sessions.json"),
        );
        let mut inst = make_inst(profile, "title");
        let on_disk = inst.clone();
        storage
            .update(|i, g| {
                *i = vec![on_disk.clone()];
                *g = GroupTree::new_with_groups(std::slice::from_ref(&on_disk), &[])
                    .get_all_groups();
                Ok(())
            })
            .unwrap();

        let outcome = inst.persist_session_id_with_storage(
            &storage,
            &expected_state(&inst.tool, None, ResumeIntent::Default),
        );
        assert_eq!(outcome, SidPersistOutcome::Published);
        let loaded = storage.load().unwrap();
        assert_eq!(
            (loaded.len(), loaded[0].agent_session_id.clone()),
            (1, None)
        );
        assert_eq!(loaded[0].resume_intent, ResumeIntent::Default);
    }

    #[test]
    #[serial]
    fn finalize_cas_loss_preserves_peer_repin_instead_of_promoting_it() {
        const PEER_SID: &str = "019342aa-2222-7eee-8fff-aaaabbbbcccc";
        let profile = "finalize-peer-repin";
        let mut inst = make_inst(profile, "pinned Claude");
        inst.tool = "claude".into();
        inst.agent_session_id = Some(VALID_SID.into());
        inst.resume_intent = ResumeIntent::Use(VALID_SID.into());
        let (_temp, _home, storage) = seeded(profile, &[&inst]);
        let expected = inst.conversation_state();

        // A peer changes only the intent while this launch is in flight. A
        // SID-only CAS would consume the peer's new pin as if this launch won.
        storage
            .update(|instances, _| {
                instances[0].resume_intent = ResumeIntent::Use(PEER_SID.into());
                Ok(())
            })
            .unwrap();
        inst.identity_publisher_launched = true;
        assert_eq!(
            inst.persist_session_id_with_storage(&storage, &expected),
            SidPersistOutcome::Published
        );
        let disk = storage.load().unwrap();
        assert_eq!(disk[0].resume_intent, ResumeIntent::Use(PEER_SID.into()));
        assert_eq!(inst.resume_intent, disk[0].resume_intent);
        assert_eq!(inst.agent_session_id, disk[0].agent_session_id);
    }
    /// Store routing is not conversation identity: a pinned conversation is still captured
    /// when its launch exports a default store the pin was recorded without.
    #[test]
    #[serial]
    fn pinned_capture_ignores_the_exported_default_store_flag() {
        let profile = "pinned-exported-default";
        let binding = |exported_default_store| crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec!["/home/me/.claude".into()],
            configuration: Vec::new(),
            exported_default_store,
            cwd: "/tmp/x".into(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
        };
        let active = crate::session::instance::ActiveExecution {
            launch_id: "launch".into(),
            binding: binding(Some(true)),
            capture: None,
            container: None,
            container_cwd: None,
        };
        let mut inst = make_inst(profile, "pinned");
        inst.agent_session_id = Some(VALID_SID.into());
        inst.resume_intent = ResumeIntent::Use(VALID_SID.into());
        inst.resume_binding = Some(crate::session::ConversationBinding {
            session_id: VALID_SID.into(),
            execution: Some(binding(None)),
            provenance: crate::session::ConversationProvenance::Asserted,
            transcript_path: None,
        });
        inst.active_execution = Some(active.clone());
        let (_temp, _home, storage) = seeded(profile, &[&inst]);
        let observation = crate::session::poller::SessionIdObservation {
            execution: Some(active),
            claim: crate::session::poller::ConversationClaim::Scoped(binding(Some(true))),
            ..observation(VALID_SID)
        };

        assert_eq!(
            persist_session_with_storage(
                &storage,
                &inst.id,
                &observation,
                &inst.conversation_state(),
                None,
            )
            .outcome,
            SidWrite::Applied
        );
    }

    #[test]
    #[serial]
    fn capture_backed_use_promotes_so_a_later_conversation_can_be_adopted() {
        let profile = "use-capture-promote";
        let mut inst = make_inst(profile, "Pinned Claude");
        inst.tool = "claude".into();
        inst.agent_session_id = Some(VALID_SID.into());
        inst.resume_intent = ResumeIntent::Use(VALID_SID.into());
        let (_temp, _home, storage) = seeded(profile, &[&inst]);

        let expected = expected_state(&inst.tool, Some(VALID_SID), inst.resume_intent.clone());
        let _ = inst.persist_session_id(profile, &expected);
        assert_eq!(
            inst.resume_intent,
            ResumeIntent::Use(VALID_SID.into()),
            "configured capture support is not enough without a launch publisher"
        );
        inst.identity_publisher_launched = true;
        let expected = expected_state(&inst.tool, Some(VALID_SID), inst.resume_intent.clone());
        let _ = inst.persist_session_id(profile, &expected);
        assert_eq!(inst.resume_intent, ResumeIntent::Default);
        assert_eq!(
            storage.load().unwrap()[0].resume_intent,
            ResumeIntent::Default
        );
        let next_sid = "019342aa-2222-7eee-8fff-aaaabbbbcccc";
        let expected = storage.load().unwrap()[0].conversation_state();
        assert_eq!(
            persist_session_with_storage(
                &storage,
                &inst.id,
                &observation(next_sid),
                &expected,
                None
            )
            .outcome,
            SidWrite::Applied
        );
        assert_eq!(disk_sid(profile, &inst.id).as_deref(), Some(next_sid));
    }

    mod publish_captured_sid {
        use super::*;
        use std::collections::HashSet;

        const PEER_SID: &str = "019342aa-2222-7eee-8fff-aaaabbbbcccc";

        /// Stand-in for the post-CAS env publish in `sync::drain_and_persist_session_ids`.
        fn publish_session_to_tmux_env(
            tmux_session_name: &str,
            instance_id: &str,
            session_id: &str,
        ) {
            for (key, value) in [
                (crate::tmux::env::AOE_INSTANCE_ID_KEY, instance_id),
                (crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY, session_id),
            ] {
                crate::tmux::env::set_hidden_env(tmux_session_name, key, value)
                    .unwrap_or_else(|e| panic!("failed to write {key} to tmux env: {e}"));
            }
        }

        struct TmuxSession(String);

        impl TmuxSession {
            fn create(id: &str, title: &str) -> Self {
                Self::create_named(crate::tmux::Session::generate_name(id, title))
            }

            fn create_terminal(id: &str, title: &str) -> Self {
                Self::create_named(crate::tmux::TerminalSession::generate_name(id, title))
            }

            fn create_named(name: String) -> Self {
                let _ = crate::tmux::tmux_command()
                    .args(["kill-session", "-t", &name])
                    .output();
                let status = crate::tmux::tmux_command()
                    .args(["new-session", "-d", "-s", &name])
                    .status()
                    .expect("failed to spawn tmux");
                assert!(status.success(), "tmux new-session failed for {}", name);
                Self(name)
            }

            fn name(&self) -> &str {
                &self.0
            }
        }

        impl Drop for TmuxSession {
            fn drop(&mut self) {
                let _ = crate::tmux::tmux_command()
                    .args(["kill-session", "-t", &self.0])
                    .output();
            }
        }

        fn no_tmux() -> bool {
            let missing = crate::tmux::tmux_command().arg("-V").output().is_err();
            if missing {
                eprintln!("Skipping: tmux not available");
            }
            missing
        }

        fn hidden_env(name: &str, key: &str) -> Option<String> {
            crate::tmux::env::get_hidden_env(name, key)
        }

        fn captured_env(name: &str) -> Option<String> {
            hidden_env(name, crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY)
        }

        fn omp_inst(profile: &str, title: &str) -> Instance {
            let mut inst = make_inst(profile, title);
            inst.tool = "omp".to_string();
            inst
        }

        #[test]
        #[serial]
        fn omp_launch_without_capture_plan_publishes_tombstone_generation() {
            let temp = tempdir().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
            let profile = "omp-plan-failure-tombstone";
            let old_generation = "omp-old-generation";
            let mut inst = omp_inst(profile, "omp-plan-failure");
            inst.omp_capture_generation = Some(old_generation.to_string());
            seed(profile, &[&inst]);

            assert!(inst
                .publish_omp_launch_generation(profile, None, Some(old_generation))
                .unwrap());
            let disk = Storage::new_unwatched(profile).unwrap().load().unwrap();
            assert!(disk[0].omp_capture_generation.is_some());
            assert_eq!(disk[0].omp_capture_generation, inst.omp_capture_generation);
            assert_ne!(
                disk[0].omp_capture_generation.as_deref(),
                Some(old_generation)
            );
            assert_eq!(
                persist_session_to_storage(
                    profile,
                    &inst.id,
                    &crate::session::poller::SessionIdObservation::omp(
                        "019342ab-1234-7def-8901-abcdef012349".into(),
                        old_generation.into(),
                    ),
                    &inst.conversation_state(),
                    &FileWatchService::noop(),
                )
                .outcome,
                SidWrite::Skipped
            );
        }

        #[test]
        #[serial]
        fn stopped_poller_flush_persists_newest_omp_observation_without_tmux() {
            let temp = tempdir().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
            let profile = "omp-restart-final-flush";
            let generation = "omp-restart-generation";
            let sid = "019342ab-1234-7def-8901-abcdef012348";
            let mut inst = omp_inst(profile, "omp-restart-flush");
            inst.omp_capture_generation = Some(generation.to_string());
            inst.status = Status::Stopped;
            seed(profile, &[&inst]);

            // A poller only serves the row it watches: `CapturePollerSlot::settle` stops a
            // thread that watches another tool, so this one is built for the row's.
            let poller = crate::session::poller::SessionPoller::new(
                "unused-tmux".to_string(),
                inst.tool.clone(),
                None,
            );
            poller.inject_test_observation(
                &inst.id,
                crate::session::poller::SessionIdObservation::omp(
                    sid.to_owned(),
                    generation.to_owned(),
                ),
            );
            inst.capture_poller
                .set_handle(Some(std::sync::Arc::new(std::sync::Mutex::new(poller))));
            inst.stop_and_flush_poller();

            assert!(inst.capture_poller.handle().is_none());
            assert_eq!(inst.agent_session_id.as_deref(), Some(sid));
            assert_eq!(disk_sid(profile, &inst.id).as_deref(), Some(sid));
        }

        #[test]
        #[serial]
        fn terminal_publish_is_visible_to_other_instances_exclusion() {
            if no_tmux() {
                return;
            }
            let mut inst = make_inst("publish-terminal", "tailscale-operator-followup");
            inst.terminal_info = Some(crate::session::TerminalInfo { created: true });
            let tmux = TmuxSession::create_terminal(&inst.id, &inst.title);
            inst.title = "renamed-after-terminal-create".to_string();

            assert_eq!(inst.tmux_env_session_name().as_deref(), Some(tmux.name()));
            assert!(tmux.name().starts_with(crate::tmux::TERMINAL_PREFIX));
            assert!(tmux.name().contains("tailscale-operator-f"));

            let agent_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            publish_session_to_tmux_env(tmux.name(), &inst.id, PEER_SID);
            assert!(captured_env(&agent_name).is_none());
            assert_eq!(
                hidden_env(tmux.name(), crate::tmux::env::AOE_INSTANCE_ID_KEY).as_deref(),
                Some(inst.id.as_str())
            );
            assert_eq!(captured_env(tmux.name()).as_deref(), Some(PEER_SID));

            let extra = HashSet::new();
            assert!(
                crate::session::capture::compose_exclusion("other-instance", &extra, None)
                    .contains(PEER_SID)
            );
            assert!(
                !crate::session::capture::compose_exclusion(&inst.id, &extra, None)
                    .contains(PEER_SID)
            );
        }

        #[test]
        #[serial]
        fn finalize_publish_applied_writes_omp_metadata() {
            if no_tmux() {
                return;
            }
            let temp = tempdir().unwrap();
            let _home_guard = crate::session::test_support::isolate_home(temp.path());

            let profile = "publish-applied";
            let mut inst = omp_inst(profile, "fpaw");
            inst.pending_host_env = vec![
                ("OMP_PROFILE".to_string(), "work".to_string()),
                ("PI_CONFIG_DIR".to_string(), "/custom".to_string()),
            ];
            let context = crate::session::capture::resolve_omp_store_layout_with_environment(
                std::collections::HashMap::from([
                    ("HOME".into(), temp.path().display().to_string()),
                    ("OMP_PROFILE".into(), "work".into()),
                    ("PI_CONFIG_DIR".into(), "/custom".into()),
                ]),
                &inst.project_path,
                &inst.omp_capture_options().unwrap(),
            )
            .unwrap();
            let plan = inst
                .resolve_omp_capture_plan(&context, None)
                .expect("OMP launch plan");
            let expected_layout = plan.layout.clone();
            seed(profile, &[&inst]);

            let tmux = TmuxSession::create(&inst.id, &inst.title);
            // Config drift after the snapshot: finalize publishes the transported plan.
            inst.pending_host_env = vec![(
                "PI_CODING_AGENT_SESSION_DIR".to_string(),
                "/must-not-be-reread".to_string(),
            )];
            inst.agent_session_id = Some(VALID_SID.to_string());
            inst.finalize_launch(
                tmux.name(),
                profile,
                &ConversationState {
                    session_id: None.map(str::to_owned),
                    intent: ResumeIntent::Default,
                    ..inst.conversation_state()
                },
                Some(crate::session::capture::OmpCaptureMetadata {
                    layout: plan.layout,
                    launched_at_ms: 1000,
                    launch_id: plan.launch_id.clone(),
                    launch_marker: plan.launch_marker.clone(),
                    routing_fingerprint: plan.routing_fingerprint.clone(),
                    container_runtime: plan.container_runtime,
                }),
                false,
            )
            .unwrap();

            assert_eq!(captured_env(tmux.name()).as_deref(), Some(VALID_SID));
            let metadata: crate::session::capture::OmpCaptureMetadata = serde_json::from_str(
                &hidden_env(tmux.name(), crate::tmux::env::AOE_OMP_CAPTURE_META_KEY)
                    .expect("typed OMP capture metadata must survive poller reconstruction"),
            )
            .unwrap();
            assert_eq!(metadata.launched_at_ms, 1000);
            assert_eq!(metadata.layout, expected_layout);
            assert!(metadata.layout.sessions.is_absolute());
            assert!(metadata.layout.terminal_sessions.is_absolute());
            assert!(metadata.layout.managed_sessions.is_absolute());
            assert_eq!(metadata.launch_id, plan.launch_id);
        }

        #[test]
        #[serial]
        fn only_a_generationless_omp_pane_backfills_legacy_metadata() {
            if no_tmux() {
                return;
            }
            let temp = tempdir().unwrap();
            let _home_guard = crate::session::test_support::isolate_home(temp.path());

            let mut inst = omp_inst("omp-legacy-metadata", "legacy-omp");
            inst.agent_session_id = Some(VALID_SID.to_string());
            let tmux = TmuxSession::create(&inst.id, &inst.title);
            let meta_key = crate::tmux::env::AOE_OMP_CAPTURE_META_KEY;
            assert!(hidden_env(tmux.name(), meta_key).is_none());

            let expected_launch = crate::tmux::Session::from_name(tmux.name())
                .created_at_ms()
                .unwrap();
            let options = inst.omp_capture_options().unwrap();
            let metadata = inst
                .omp_capture_metadata(tmux.name(), &options, None)
                .expect("legacy pane should migrate");
            assert_eq!(metadata.launched_at_ms, expected_launch);
            assert_eq!(
                metadata.launch_id,
                format!("legacy-{}-{expected_launch}", inst.id)
            );
            assert!(metadata.layout.managed_sessions.is_absolute());
            let persisted: crate::session::capture::OmpCaptureMetadata =
                serde_json::from_str(&hidden_env(tmux.name(), meta_key).expect("backfilled"))
                    .unwrap();
            assert_eq!(
                serde_json::to_value(persisted).unwrap(),
                serde_json::to_value(metadata).unwrap()
            );
            inst.omp_capture_generation = Some("modern-generation".to_string());
            assert!(inst
                .omp_capture_metadata(tmux.name(), &options, None)
                .is_none());

            // A current pane missing its hidden launch snapshot fails closed.
            let mut modern = omp_inst("omp-modern-missing-metadata", "modern-omp");
            let generation = "modern-launch-generation";
            modern.omp_capture_generation = Some(generation.to_string());
            let tmux = TmuxSession::create(&modern.id, &modern.title);
            let status = crate::tmux::tmux_command()
                .args([
                    "set-environment",
                    "-t",
                    tmux.name(),
                    crate::tmux::env::AOE_OMP_LAUNCH_ID_KEY,
                    generation,
                ])
                .status()
                .unwrap();
            assert!(status.success());
            let options = modern.omp_capture_options().unwrap();
            assert!(modern
                .omp_capture_metadata(tmux.name(), &options, None)
                .is_none());
            assert!(hidden_env(tmux.name(), meta_key).is_none());
        }

        #[test]
        #[serial]
        fn finalize_launch_publishes_the_post_cas_sid() {
            if no_tmux() {
                return;
            }
            // (label, tool, seeded disk row, disk intent, preset env, memory sid, prior sid,
            //  prior intent, want env, want memory sid, want memory intent)
            type SidCase = (
                &'static str,
                &'static str,
                Option<Option<&'static str>>,
                ResumeIntent,
                Option<&'static str>,
                &'static str,
                Option<&'static str>,
                ResumeIntent,
                Option<&'static str>,
                Option<&'static str>,
                ResumeIntent,
            );
            let cases: [SidCase; 6] = [
                (
                    "applied non-claude",
                    "opencode",
                    Some(None),
                    ResumeIntent::Default,
                    None,
                    VALID_SID,
                    None,
                    ResumeIntent::Default,
                    Some(VALID_SID),
                    Some(VALID_SID),
                    ResumeIntent::Default,
                ),
                (
                    "skipped publishes disk value",
                    "claude",
                    Some(Some(PEER_SID)),
                    ResumeIntent::Default,
                    None,
                    VALID_SID,
                    Some("stale"),
                    ResumeIntent::Default,
                    Some(PEER_SID),
                    Some(PEER_SID),
                    ResumeIntent::Default,
                ),
                (
                    "skipped with no disk sid unsets",
                    "claude",
                    Some(None),
                    ResumeIntent::Default,
                    Some("stale-leftover"),
                    VALID_SID,
                    Some("stale"),
                    ResumeIntent::Default,
                    None,
                    None,
                    ResumeIntent::Default,
                ),
                (
                    "failed leaves env and memory",
                    "claude",
                    None,
                    ResumeIntent::Default,
                    Some("stale-untouched"),
                    VALID_SID,
                    None,
                    ResumeIntent::Default,
                    Some("stale-untouched"),
                    Some(VALID_SID),
                    ResumeIntent::Default,
                ),
                (
                    "invalid sid skips publish",
                    "claude",
                    Some(None),
                    ResumeIntent::Default,
                    Some("stale-untouched"),
                    "bad sid!",
                    None,
                    ResumeIntent::Default,
                    Some("stale-untouched"),
                    Some("bad sid!"),
                    ResumeIntent::Default,
                ),
                (
                    "cleared promotes and publishes",
                    "claude",
                    Some(None),
                    ResumeIntent::Cleared,
                    None,
                    VALID_SID,
                    None,
                    ResumeIntent::Cleared,
                    Some(VALID_SID),
                    Some(VALID_SID),
                    ResumeIntent::Default,
                ),
            ];
            for (
                label,
                tool,
                disk,
                disk_intent,
                preset,
                memory,
                prior,
                prior_intent,
                want_env,
                want_sid,
                want_intent,
            ) in cases
            {
                let temp = tempdir().unwrap();
                let _home_guard = crate::session::test_support::isolate_home(temp.path());
                let profile = "publish-finalize";
                let mut inst = make_inst(profile, "fpub");
                inst.tool = tool.to_string();
                inst.resume_intent = disk_intent;
                match disk {
                    Some(sid) => {
                        inst.agent_session_id = sid.map(str::to_string);
                        seed(profile, &[&inst]);
                    }
                    None => drop(Storage::new_unwatched(profile).unwrap()),
                }
                let tmux = TmuxSession::create(&inst.id, &inst.title);
                if let Some(value) = preset {
                    crate::tmux::env::set_hidden_env(
                        tmux.name(),
                        crate::tmux::env::AOE_CAPTURED_SESSION_ID_KEY,
                        value,
                    )
                    .unwrap();
                }
                inst.agent_session_id = Some(memory.to_string());
                inst.finalize_launch(
                    tmux.name(),
                    profile,
                    &expected_state(&inst.tool, prior, prior_intent),
                    None,
                    false,
                )
                .unwrap();
                assert_eq!(captured_env(tmux.name()).as_deref(), want_env, "{label}");
                assert_eq!(inst.agent_session_id.as_deref(), want_sid, "{label}");
                assert_eq!(inst.resume_intent, want_intent, "{label}");
            }
        }
    }
}
