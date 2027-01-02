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
pub enum SidWrite {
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
pub struct CaptureCommit {
    pub(crate) outcome: SidWrite,
    /// Meaningful only when `outcome` is `Applied`; otherwise do not adopt it.
    pub(crate) failure: ResumeFailure,
}

impl CaptureCommit {
    pub(crate) fn unapplied(outcome: SidWrite) -> Self {
        Self {
            outcome,
            failure: ResumeFailure::default(),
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
pub enum SidPersistOutcome {
    Published,
    Skip,
}

/// Compare a captured conversation with the complete snapshot read before capture.
pub fn persist_session_to_storage(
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
    persist_session_with_storage(&storage, instance_id, observation, expected)
}

impl Instance {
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
        // Use stays durable only when no pane-scoped capture backend can observe a later `/new`.
        let mut committed = self.conversation_state();
        let promote_one_shot = committed.promote_on_launch(
            self.launch_has_session_publisher(),
            self.plugin_captures_last_launch(),
        );

        let instance_id = self.id.clone();
        let new_sid_for_closure = new_sid.clone();
        let expected_prior_intent_for_closure = expected_prior_intent.clone();
        let mut cleared_holder_ids = Vec::new();
        let mut remaining_failed_sid = None;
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
            if instances[index].has_unresolved_acp_establishment()
                || !expected.matches(&instances[index])
            {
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
            // Dispatching the same ID is not yet a successful recovery.
            if instance.agent_session_id != new_sid_for_closure {
                instance.resume_probe_failed_sid = None;
            }
            remaining_failed_sid.clone_from(&instance.resume_probe_failed_sid);
            instance.set_agent_conversation(
                new_sid_for_closure.clone(),
                self.agent_session_binding.clone(),
                self.pi_session_path.clone(),
            );
            instance.active_execution = self.active_execution.clone();
            instance
                .unresolved_launch
                .clone_from(&self.unresolved_launch);
            instance
                .retroactive_capture_excludes
                .clone_from(&self.retroactive_capture_excludes);
            instance.minted_launch.clone_from(&self.minted_launch);
            // A fallback that handed this id to no agent did not consume its absence evidence.
            let retain_unwritten = instance
                .unwritten_pin
                .as_ref()
                .zip(instance.unresolved_launch.as_ref())
                .is_some_and(|(pin, launch)| {
                    !launch.capture_current
                        && self.unwritten_pin.as_ref() == Some(pin)
                        && instance.agent_session_id.as_deref() == Some(pin.session_id.as_str())
                        && pin.launch_id == launch.launch_id
                });
            if !retain_unwritten {
                instance.unwritten_pin = None;
            }
            instance.resume_intent.clone_from(&committed.intent);
            instance
                .resume_binding
                .clone_from(&committed.resume_binding);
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
                self.resume_probe_failed_sid = remaining_failed_sid;
                if promote_one_shot {
                    if let Ok(insts) = storage.load() {
                        if let Some(disk) = insts.into_iter().find(|i| i.id == self.id) {
                            self.adopt_conversation_state(disk.conversation_state());
                            self.set_resume_failure(disk.resume_failure());
                        }
                    }
                }
                SidPersistOutcome::Published
            }
            Ok(SidWrite::Skipped)
            | Ok(SidWrite::OwnershipConflict)
            | Ok(SidWrite::PinnedForeign) => match storage.load() {
                Ok(insts) => match insts.into_iter().find(|i| i.id == self.id) {
                    Some(disk) => {
                        self.adopt_conversation_state(disk.conversation_state());
                        self.set_resume_failure(disk.resume_failure());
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
            if instances[index].has_unresolved_acp_establishment()
                || !expected.matches(&instances[index])
            {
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

pub fn persist_session_with_storage(
    storage: &dyn crate::session::SessionStore,
    instance_id: &str,
    observation: &crate::session::poller::SessionIdObservation,
    expected: &ConversationState,
) -> CaptureCommit {
    persist_session_guarded(
        storage,
        instance_id,
        observation,
        expected,
        &|_| true,
        |_| {},
    )
}

/// `persist_session_with_storage`, skipped unless `guard` accepts the live row. `applied` runs
/// on that row in the same transaction.
pub fn persist_session_guarded(
    storage: &dyn crate::session::SessionStore,
    instance_id: &str,
    observation: &crate::session::poller::SessionIdObservation,
    expected: &ConversationState,
    guard: &dyn Fn(&Instance) -> bool,
    applied: impl Fn(&mut Instance),
) -> CaptureCommit {
    let session_id = observation.sid.as_str();
    if !is_valid_session_id(session_id) {
        return CaptureCommit::unapplied(SidWrite::Failed);
    }
    if observation.execution != expected.active {
        return CaptureCommit::unapplied(SidWrite::Skipped);
    }
    let binding = observation.conversation_binding();
    let result = storage.update(|instances, _groups| {
        let Some(index) = instances
            .iter()
            .position(|instance| instance.id == instance_id)
        else {
            return Ok(CaptureCommit::unapplied(SidWrite::Failed));
        };
        let instance = &instances[index];
        if instance.has_unresolved_acp_establishment()
            || !expected.matches(instance)
            || !guard(instance)
        {
            return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
        }
        let Some(completes_fork) = fork_capture_gate(&instance.resume_intent, expected, session_id)
        else {
            return Ok(CaptureCommit::unapplied(SidWrite::Skipped));
        };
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
        if conflict {
            // A peer durably owns this sid, so the publication is a conflict to
            // retry rather than a divergence to abandon.
            return Ok(CaptureCommit::unapplied(SidWrite::OwnershipConflict));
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
        if completes_fork {
            instance.resume_intent = ResumeIntent::Default;
            instance.resume_binding = None;
        }
        applied(instance);
        Ok(CaptureCommit {
            outcome: SidWrite::Applied,
            failure: instance.resume_failure(),
        })
    });
    match result {
        Ok(outcome) => outcome,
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
            minted_launch: None,
            unresolved_launch: None,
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
                capture_plugin: None,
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
            let outcome = inst.persist_session_id_with_storage(&storage, &expected);
            assert_eq!(outcome, SidPersistOutcome::Published);
            let disk = storage.load().unwrap();
            if conflict == "after" {
                assert_eq!(disk[0].resume_intent, ResumeIntent::Cleared);
                assert!(disk[0].active_execution.is_none());
                assert!(disk[0].conversation_state().matches(&inst));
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
        let outcome = inst.persist_session_id_with_storage(&storage, &expected);
        assert_eq!(outcome, SidPersistOutcome::Published);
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
            persist_session_with_storage(&storage, &inst.id, &observation(PARENT), &expected);
        assert_eq!(parent_commit.outcome, SidWrite::Skipped);
        assert!(matches!(
            storage.load().unwrap()[0].resume_intent,
            ResumeIntent::Fork { .. }
        ));

        // The captured child binds and retires the fork target in one commit.
        let commit =
            persist_session_with_storage(&storage, &inst.id, &observation(VALID_SID), &expected);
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
            persist_session_with_storage(&storage, &snapshot.id, &observed, &expected).outcome,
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
    fn captured_foreign_sid_cannot_replace_a_pinned_conversation() {
        const OTHER_SID: &str = "019342aa-2222-7eee-8fff-aaaabbbbcccc";
        let profile = "capture-pinned-foreign";
        let mut inst = make_inst(profile, "pinned");
        inst.agent_session_id = Some(VALID_SID.into());
        inst.resume_intent = ResumeIntent::Use(VALID_SID.into());
        let (_temp, _home, storage) = seeded(profile, &[&inst]);
        let expected = inst.conversation_state();

        assert_eq!(
            persist_session_with_storage(&storage, &inst.id, &observation(OTHER_SID), &expected)
                .outcome,
            SidWrite::PinnedForeign
        );
        let disk = storage.load().unwrap();
        assert_eq!(disk[0].agent_session_id.as_deref(), Some(VALID_SID));
        assert_eq!(disk[0].resume_intent, ResumeIntent::Use(VALID_SID.into()));

        assert_eq!(
            persist_session_with_storage(&storage, &inst.id, &observation(VALID_SID), &expected)
                .outcome,
            SidWrite::Applied,
            "the pin must still accept its own conversation"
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
                capture_plugin: None,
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
            )
            .outcome,
            SidWrite::OwnershipConflict
        );
        assert_eq!(disk_sid(profile, &claimant.id), None);
        assert_eq!(disk_sid(profile, &owner.id).as_deref(), Some(sid));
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
        assert_eq!(
            inst.persist_session_id(profile, &expected),
            SidPersistOutcome::Published
        );
        assert_eq!(
            inst.resume_intent,
            ResumeIntent::Use(VALID_SID.into()),
            "configured capture support is not enough without a launch publisher"
        );
        inst.identity_publisher_launched = true;
        let expected = expected_state(&inst.tool, Some(VALID_SID), inst.resume_intent.clone());
        assert_eq!(
            inst.persist_session_id(profile, &expected),
            SidPersistOutcome::Published
        );
        assert_eq!(inst.resume_intent, ResumeIntent::Default);
        assert_eq!(
            storage.load().unwrap()[0].resume_intent,
            ResumeIntent::Default
        );
        let next_sid = "019342aa-2222-7eee-8fff-aaaabbbbcccc";
        let expected = storage.load().unwrap()[0].conversation_state();
        assert_eq!(
            persist_session_with_storage(&storage, &inst.id, &observation(next_sid), &expected)
                .outcome,
            SidWrite::Applied
        );
        assert_eq!(disk_sid(profile, &inst.id).as_deref(), Some(next_sid));
    }

    mod publish_captured_sid {
        use super::*;

        const PEER_SID: &str = "019342aa-2222-7eee-8fff-aaaabbbbcccc";

        struct TmuxSession(String);

        impl TmuxSession {
            fn create(id: &str, title: &str) -> Self {
                Self::create_named(crate::tmux::Session::generate_name(id, title))
            }

            fn create_named(name: String) -> Self {
                _ = crate::tmux::tmux_command()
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
                _ = crate::tmux::tmux_command()
                    .args(["kill-session", "-t", &self.0])
                    .output();
            }
        }

        fn no_tmux() -> bool {
            let missing = crate::tmux::tmux_command().arg("-V").output().is_err();
            if missing {
                crate::test_require::skip_or_fail("tmux not available");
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
        fn stopped_poller_flush_persists_newest_omp_observation_without_tmux() {
            let temp = tempdir().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
            let profile = "omp-restart-final-flush";
            let sid = "019342ab-1234-7def-8901-abcdef012348";
            let mut inst = omp_inst(profile, "omp-restart-flush");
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
                crate::session::poller::SessionIdObservation::instance_sidecar(
                    sid.to_owned(),
                    None,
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
