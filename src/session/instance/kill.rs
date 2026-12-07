//! Tearing a session down.

use super::*;
use crate::containers::RuntimeExecutionSnapshot;
use std::borrow::Cow;

struct SandboxStopTarget<'a> {
    runtime: Cow<'a, RuntimeExecutionSnapshot>,
    id: Cow<'a, str>,
}

enum SandboxStop<'a> {
    Bound {
        target: SandboxStopTarget<'a>,
        running: bool,
    },
    Unavailable(anyhow::Error),
}

fn combine_teardown_results(pane: Result<()>, native: Result<()>) -> Result<()> {
    match (pane, native) {
        (Err(pane), Err(native)) => {
            Err(native.context(format!("tmux teardown also failed: {pane:#}")))
        }
        (Err(error), _) | (_, Err(error)) => Err(error),
        (Ok(()), Ok(())) => Ok(()),
    }
}

impl Instance {
    pub(crate) fn flush_published_conversation(
        &self,
        storage: &dyn crate::session::SessionStore,
    ) -> Option<SidWrite> {
        let prime = self.prime_root_publication(true);
        self.flush_observed_conversation(storage, prime)
    }

    fn flush_observed_conversation(
        &self,
        storage: &dyn crate::session::SessionStore,
        prime: Option<crate::session::capture::PrimeRootPublication>,
    ) -> Option<SidWrite> {
        let observation = if self.prime_runtime().is_some() {
            match prime? {
                crate::session::capture::PrimeRootPublication::Ready(id) => {
                    self.prime_root_observation(id)
                }
                crate::session::capture::PrimeRootPublication::Pending(id) => {
                    if self.is_capture_excluded(
                        &id,
                        self.active_execution.as_ref().map(|active| &active.binding),
                    ) {
                        return None;
                    }
                    let expected = self.conversation_state();
                    return Some(
                        storage
                            .update(|rows, _| {
                                let Some(row) = rows.iter_mut().find(|row| row.id == self.id)
                                else {
                                    return Ok(SidWrite::Failed);
                                };
                                if !expected.matches(row) {
                                    return Ok(SidWrite::Skipped);
                                }
                                if !row.resume_intent.is_default() {
                                    return Ok(SidWrite::PinnedForeign);
                                }
                                row.set_agent_conversation(None, None, None);
                                Ok(SidWrite::Applied)
                            })
                            .unwrap_or(SidWrite::Failed),
                    );
                }
            }
        } else {
            self.final_publication_observation()?
        };
        if self.is_capture_excluded(&observation.sid, observation.source()) {
            return None;
        }
        let outcome = super::sid_persist::persist_session_with_storage(
            storage,
            &self.id,
            &observation,
            &self.conversation_state(),
        )
        .outcome;
        if outcome != SidWrite::Skipped {
            return Some(outcome);
        }
        // Retry a peer CAS once; a second divergence retains the evidence.
        let Ok(rows) = storage.load() else {
            return Some(SidWrite::Failed);
        };
        let Some(retry) = rows.into_iter().find(|row| row.id == self.id) else {
            return Some(SidWrite::Failed);
        };
        Some(
            super::sid_persist::persist_session_with_storage(
                storage,
                &self.id,
                &observation,
                &retry.conversation_state(),
            )
            .outcome,
        )
    }

    /// The conversation this pane published last, for the final flush.
    pub(super) fn final_publication_observation(
        &self,
    ) -> Option<crate::session::poller::SessionIdObservation> {
        if matches!(
            self.active_execution
                .as_ref()
                .and_then(|active| active.capture.as_ref()),
            Some(CaptureContext::Hooks(_))
        ) {
            super::execution::hook_session_observation(
                &self.id,
                self.active_execution.as_ref(),
                self.sandbox_launch.as_ref(),
                None,
            )
        } else if self.uses_pi_session_sidecar() {
            self.pi_published_conversation(true)
        } else if matches!(
            self.active_execution
                .as_ref()
                .and_then(|active| active.capture.as_ref()),
            Some(CaptureContext::Prime {
                runtime: Some(_),
                ..
            })
        ) {
            self.prime_published_conversation()
        } else {
            None
        }
    }

    pub(super) fn kill_clean_locked(&self) -> Result<()> {
        use crate::tmux::utils::{probe_pane, PaneProbe};
        self.capture_poller.stop();
        let pane = self.tmux_session().and_then(|session| {
            match probe_pane(session.name()) {
                PaneProbe::Missing => return Ok(()),
                PaneProbe::Unknown => anyhow::bail!(
                    "cannot prove tmux pane state for {} before teardown",
                    session.name()
                ),
                PaneProbe::Alive => {}
                PaneProbe::Dead => {
                    let shell = crate::session::environment::user_shell();
                    if let Err(error) = session.respawn_dead_pane(&self.project_path, Some(&shell)) {
                        tracing::warn!(target: "session.store", %error, "respawn_dead_pane failed before teardown");
                    }
                }
            }
            session.kill()?;
            std::thread::sleep(std::time::Duration::from_millis(100));
            Ok(())
        });
        let native = self
            .prime_runtime()
            .map_or(Ok(()), |runtime| runtime.cleanup());
        combine_teardown_results(pane, native)
    }

    /// A restart's teardown: the pane, then, in a sandbox, what the launch runs in its container,
    /// which the pane's runtime client doesn't take with it. A failed container stop is logged
    /// and the restart goes ahead, as teardown does.
    pub(super) fn kill_for_restart(&self) -> Result<()> {
        self.kill_clean_locked()?;
        if !self.is_sandboxed() {
            return Ok(());
        }
        if let Err(error) = self.stop_container_launch() {
            tracing::warn!(target: "session.lifecycle", session = %self.id, error = %format_args!("{error:#}"), "container stop failed before restart");
        }
        Ok(())
    }

    /// Stops what the Session's current launch runs in its container, found by the launch id
    /// its execution carries, else the record a launch with no execution left.
    fn stop_container_launch(&self) -> Result<()> {
        let (launch_id, container) = match (&self.active_execution, &self.sandbox_launch) {
            (Some(active), _) => match active.container.as_ref() {
                Some(container) => (active.launch_id.as_str(), container),
                None => return Ok(()),
            },
            (None, Some(launch)) => (launch.launch_id.as_str(), &launch.container),
            (None, None) => return Ok(()),
        };
        crate::containers::launch_stop::stop(container, launch_id).with_context(|| {
            let runtime = container
                .runtime
                .program
                .file_name()
                .map_or("docker".into(), |name| name.to_string_lossy());
            let name = &container.name;
            format!(
                "the Agent's old processes may still be running in container {name}; restart the \
                 Session to stop them, or stop the container with `{runtime} stop {name}`"
            )
        })
    }

    pub(crate) fn kill_clean_in(&self, storage: &dyn crate::session::SessionStore) -> Result<u64> {
        storage.check_available()?;
        let _lifecycle_lock = storage
            .storage()
            .acquire_instance_lifecycle_lock(&self.id)
            .context("failed to acquire instance kill lock")?;
        let mut lifecycle = self.clone();
        let generation =
            lifecycle.acquire_lifecycle_reservation(storage, LifecycleOperation::Stop, None)?;
        match self.kill_clean_locked() {
            Ok(()) => {
                lifecycle.commit_lifecycle_status(
                    storage,
                    LifecycleOperation::Stop,
                    generation,
                    Status::Stopped,
                )?;
                Ok(generation)
            }
            Err(error) => {
                if let Err(commit_error) = lifecycle.commit_lifecycle_status(
                    storage,
                    LifecycleOperation::Stop,
                    generation,
                    Status::Error,
                ) {
                    tracing::warn!(target: "session.lifecycle", session = %self.id, error = %commit_error,
                        "failed to persist Error after stop failure"
                    );
                }
                Err(error)
            }
        }
    }

    pub(crate) fn kill_locked(&self) -> Result<()> {
        self.capture_poller.stop();
        let pane = self.tmux_session().and_then(|session| session.kill());
        let native = self
            .prime_runtime()
            .map_or(Ok(()), |runtime| runtime.cleanup());
        combine_teardown_results(pane, native)
    }

    pub fn kill(&self) -> Result<()> {
        let profile = self.effective_profile();
        let storage = crate::session::storage::Storage::new(&profile, self.resolve_file_watch())
            .context("failed to open lifecycle lock storage")?;
        let _lifecycle_lock = storage
            .acquire_instance_lifecycle_lock(&self.id)
            .context("failed to acquire instance kill lock")?;
        let mut lifecycle = storage
            .load()?
            .into_iter()
            .find(|row| row.id == self.id)
            .context("session disappeared before coordinated kill")?;
        let generation =
            lifecycle.acquire_lifecycle_reservation(&storage, LifecycleOperation::Stop, None)?;
        match lifecycle
            .kill_locked()
            .and_then(|()| lifecycle.release_scope())
        {
            Ok(()) => lifecycle.commit_lifecycle_status(
                &storage,
                LifecycleOperation::Stop,
                generation,
                Status::Stopped,
            ),
            Err(error) => {
                if let Err(commit_error) = lifecycle.commit_lifecycle_status(
                    &storage,
                    LifecycleOperation::Stop,
                    generation,
                    Status::Error,
                ) {
                    tracing::warn!(target: "session.lifecycle", session = %self.id, error = %commit_error,
                        "failed to persist Error after stop failure"
                    );
                }
                Err(error)
            }
        }
    }

    /// Best-effort coordinated stop of the agent and every ancillary tmux session.
    pub fn kill_all_tmux_sessions(&self) {
        let profile = self.effective_profile();
        let storage =
            match crate::session::storage::Storage::new(&profile, self.resolve_file_watch()) {
                Ok(storage) => storage,
                Err(error) => {
                    tracing::warn!(
                        target: "session.tmux_cleanup",
                        session_id = %self.id,
                        %error,
                        "kill_all_tmux_sessions: lifecycle storage failed"
                    );
                    return;
                }
            };
        let _lifecycle_lock = match storage.acquire_instance_lifecycle_lock(&self.id) {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!(
                    target: "session.tmux_cleanup",
                    session_id = %self.id,
                    %error,
                    "kill_all_tmux_sessions: lifecycle lock failed"
                );
                return;
            }
        };
        self.stop_all_tmux_sessions_locked(&storage);
    }

    /// [`Self::kill_all_tmux_sessions`] for a caller already holding this instance's lifecycle
    /// lock, so it can commit its next state (an archive) before a peer launch or send gets in.
    pub(crate) fn stop_all_tmux_sessions_locked(&self, storage: &crate::session::storage::Storage) {
        let mut lifecycle = match storage.load().and_then(|rows| {
            rows.into_iter()
                .find(|row| row.id == self.id)
                .context("session disappeared before coordinated stop")
        }) {
            Ok(row) => row,
            Err(error) => {
                tracing::warn!(target: "session.tmux_cleanup", session_id = %self.id, %error, "kill_all_tmux_sessions: current row unavailable");
                return;
            }
        };
        if let Err(error) =
            lifecycle.acquire_lifecycle_reservation(storage, LifecycleOperation::Stop, None)
        {
            tracing::warn!(
                target: "session.tmux_cleanup",
                session_id = %self.id,
                %error,
                "kill_all_tmux_sessions: lifecycle reservation failed"
            );
            return;
        }
        let stopped = lifecycle.kill_all_tmux_sessions_locked();
        if let Err(error) = &stopped {
            tracing::warn!(target: "session.tmux_cleanup", session_id = %self.id, %error, "tmux teardown failed");
        }
        if let Err(error) = lifecycle.commit_lifecycle_status(
            storage,
            LifecycleOperation::Stop,
            lifecycle.lifecycle_generation,
            if stopped.is_ok() {
                Status::Stopped
            } else {
                Status::Error
            },
        ) {
            tracing::warn!(
                target: "session.tmux_cleanup",
                session_id = %self.id,
                %error,
                "kill_all_tmux_sessions: lifecycle commit failed"
            );
        }
    }

    /// Caller holds the per-instance lifecycle lock through teardown and commit.
    pub(crate) fn kill_all_tmux_sessions_locked(&self) -> Result<()> {
        self.kill_all_tmux_sessions_uncoordinated()
    }

    /// Caller has excluded launches for an id without a durable lifecycle row.
    pub(crate) fn kill_all_tmux_sessions_without_lifecycle_row(&self) -> Result<()> {
        self.kill_all_tmux_sessions_uncoordinated()
    }

    fn kill_all_tmux_sessions_uncoordinated(&self) -> Result<()> {
        // The ancillary sessions run their own processes, so they are reaped
        // even when the agent kill fails: short-circuiting leaks a shell per
        // failed kill. The agent failure is what the caller reports.
        let agent = (if self.is_structured() {
            Ok(false)
        } else {
            crate::tmux::AgentStop::settle_pending(&self.id)
                .context("Terminal stop retirement remains unproven")
        })
        .and_then(|_| self.kill_locked());
        let ancillary = self.kill_ancillary_tmux_sessions_locked();
        let scope = self.release_scope();
        let stopped = match (agent, ancillary) {
            (Ok(()), Ok(())) => Ok(()),
            (Ok(()), Err(ancillary)) => Err(ancillary).context("ancillary tmux teardown failed"),
            (Err(agent), Ok(())) => Err(agent),
            (Err(agent), Err(ancillary)) => Err(agent.context(format!(
                "ancillary tmux teardown also failed: {ancillary:#}"
            ))),
        };
        match (stopped, scope) {
            (Ok(()), scope) => scope,
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(scope)) => {
                Err(error.context(format!("scope retirement also failed: {scope:#}")))
            }
        }
    }

    pub(crate) fn kill_ancillary_tmux_sessions_locked(&self) -> Result<()> {
        crate::tmux::utils::kill_ancillary_sessions_for_id(&self.id)
    }

    /// Kill every tmux session owned by this instance EXCEPT the agent
    /// session (web terminal, container terminal, tool sub-sessions).
    pub fn kill_ancillary_tmux_sessions(&self) {
        let profile = self.effective_profile();
        let storage =
            match crate::session::storage::Storage::new(&profile, self.resolve_file_watch()) {
                Ok(storage) => storage,
                Err(error) => {
                    tracing::warn!(
                        target: "session.tmux_cleanup",
                        session_id = %self.id,
                        %error,
                        "kill_ancillary_tmux_sessions: lifecycle storage failed"
                    );
                    return;
                }
            };
        let _lifecycle_lock = match storage.acquire_instance_lifecycle_lock(&self.id) {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!(
                    target: "session.tmux_cleanup",
                    session_id = %self.id,
                    %error,
                    "kill_ancillary_tmux_sessions: lifecycle lock failed"
                );
                return;
            }
        };
        let mut lifecycle = self.clone();
        if let Err(error) =
            lifecycle.acquire_lifecycle_reservation(&storage, LifecycleOperation::Stop, None)
        {
            tracing::warn!(
                target: "session.tmux_cleanup",
                session_id = %self.id,
                %error,
                "kill_ancillary_tmux_sessions: lifecycle reservation failed"
            );
            return;
        }
        if let Err(error) = self.kill_ancillary_tmux_sessions_locked() {
            tracing::warn!(target: "session.tmux_cleanup", session_id = %self.id, %error, "ancillary tmux teardown failed");
        }
        if let Err(error) =
            lifecycle.release_lifecycle_reservation(&storage, LifecycleOperation::Stop)
        {
            tracing::warn!(
                target: "session.tmux_cleanup",
                session_id = %self.id,
                %error,
                "kill_ancillary_tmux_sessions: lifecycle release failed"
            );
        }
    }

    pub(crate) fn stop_resources_locked(
        &self,
        storage: &dyn crate::session::SessionStore,
        shared_tmux_suffix: bool,
    ) -> Result<crate::daemon::StopTerminalOutcome> {
        use crate::daemon::StopTerminalOutcome;

        let pane = crate::tmux::AgentStop::prepare(&self.id, &self.title, shared_tmux_suffix)?;
        let verified_sandbox_quiescence = self
            .lifecycle_reservation_is_owned(LifecycleOperation::Stop, self.lifecycle_generation)
            && self
                .lifecycle_generation
                .checked_sub(1)
                .is_some_and(|prior| self.sandbox_stop_generation == Some(prior));
        // An unresolved container does not prevent teardown of the verified host resources.
        let container = self.probe_stop_sandbox(verified_sandbox_quiescence);
        let unavailable = matches!(&container, Ok(Some(SandboxStop::Unavailable(_))));
        let previously_quiescent = self.status == Status::Stopped && verified_sandbox_quiescence;
        self.capture_poller.stop();
        let prime = self.prime_runtime();
        let retired_prime = prime.map_or(Ok(false), |runtime| {
            if unavailable
                && previously_quiescent
                && runtime.container.is_some()
                && runtime.verify_stopped().is_ok()
            {
                return Ok(true);
            }
            runtime.route_disposed()
        })?;
        let guest_absent = match prime
            .filter(|_| !retired_prime)
            .and_then(|runtime| runtime.container.as_ref())
        {
            Some(guest) => !guest.transport.container_exists(&guest.id)?,
            None => false,
        };
        let pi = self.uses_pi_session_sidecar();
        let mut flush_failed =
            !pi && !guest_absent && !retired_prime && self.flush_before_stop(storage)?;
        let native = prime.filter(|_| !retired_prime);
        let pane = pane.kill();
        let retired_pane = pane.as_ref().is_ok_and(|retired| *retired);
        combine_teardown_results(
            pane.map(drop),
            native.map_or(Ok(()), |runtime| runtime.cleanup()),
        )?;
        let retired_scope = self.release_scope_with_effect()?;
        let retired_host = retired_pane || native.is_some() || retired_scope;
        let stopped_container =
            self.finish_sandbox_stop(storage, container?, previously_quiescent && !retired_host)?;
        let outcome = if stopped_container {
            StopTerminalOutcome::StoppedWithContainer
        } else if retired_host {
            StopTerminalOutcome::Stopped
        } else {
            StopTerminalOutcome::AlreadyStopped
        };
        if pi {
            flush_failed |= matches!(
                self.flush_published_conversation(storage),
                Some(SidWrite::Failed | SidWrite::Skipped)
            );
        }
        anyhow::ensure!(
            !flush_failed,
            "could not persist final conversation publication; hook evidence retained"
        );
        Ok(outcome)
    }

    fn captured_sandbox_stop_target(&self) -> Result<Option<SandboxStopTarget<'_>>> {
        let recorded = self
            .sandbox_info
            .as_ref()
            .and_then(|info| info.container_id.as_deref());
        let active = self
            .active_execution
            .as_ref()
            .and_then(|active| active.container.as_ref());
        let launch = self.sandbox_launch.as_ref().map(|launch| &launch.container);
        let guest = self
            .prime_runtime()
            .and_then(|runtime| runtime.container.as_ref());
        let mut routes = [
            self.sandbox_pin
                .as_ref()
                .map(|pin| (&pin.runtime, pin.container_id.as_str())),
            active.map(|container| (&container.runtime, container.id.as_str())),
            launch.map(|container| (&container.runtime, container.id.as_str())),
            guest.map(|container| (&container.transport, container.id.as_str())),
        ]
        .into_iter()
        .flatten();
        let Some((runtime, id)) = routes.next() else {
            return Ok(None);
        };
        anyhow::ensure!(
            !id.is_empty() && recorded.is_none_or(|recorded| recorded == id),
            "Sandbox container identity is unresolved"
        );
        anyhow::ensure!(
            routes.all(|(other, other_id)| {
                other_id == id && other.kind == runtime.kind && other.endpoint == runtime.endpoint
            }),
            "Sandbox launch and pinned container disagree"
        );
        Ok(Some(SandboxStopTarget {
            runtime: Cow::Borrowed(runtime),
            id: Cow::Borrowed(id),
        }))
    }

    pub(super) fn preserve_sandbox_stop_pin(&mut self) {
        if self.sandbox_pin.is_none() && self.is_sandboxed() {
            if let Ok(Some(target)) = self.captured_sandbox_stop_target() {
                self.sandbox_pin = Some(SandboxPin {
                    runtime: target.runtime.into_owned(),
                    container_id: target.id.into_owned(),
                });
            }
        }
    }

    fn probe_stop_sandbox(&self, verified_quiescence: bool) -> Result<Option<SandboxStop<'_>>> {
        let Some(info) = self.sandbox_info.as_ref().filter(|info| info.enabled) else {
            return Ok(None);
        };
        if let Some(target) = self.captured_sandbox_stop_target()? {
            return match target.runtime.container_running(&target.id) {
                Ok(running) => Ok(Some(SandboxStop::Bound { running, target })),
                Err(error) if RuntimeExecutionSnapshot::is_unavailable(&error) => {
                    Ok(Some(SandboxStop::Unavailable(error)))
                }
                Err(error) => Err(error),
            };
        }
        if verified_quiescence && info.container_id.is_none() {
            return Ok(None);
        }

        let container = crate::containers::get_container_runtime();
        let runtime = RuntimeExecutionSnapshot::capture(&container)?;
        let id = match info.container_id.as_deref() {
            Some(id) => {
                runtime.verify_stop_container_id(id, false)?;
                Cow::Borrowed(id)
            }
            None => Cow::Owned(runtime.sandbox_id_from_hook_mount(&info.container_name, &self.id)?),
        };
        let running = runtime.container_running(&id)?;
        Ok(Some(SandboxStop::Bound {
            target: SandboxStopTarget {
                runtime: Cow::Owned(runtime),
                id,
            },
            running,
        }))
    }

    fn finish_sandbox_stop(
        &self,
        storage: &dyn crate::session::SessionStore,
        container: Option<SandboxStop<'_>>,
        allow_unavailable: bool,
    ) -> Result<bool> {
        let Some(container) = container else {
            return Ok(false);
        };
        let (target, running) = match container {
            SandboxStop::Bound { target, running } => (target, running),
            SandboxStop::Unavailable(_) if allow_unavailable => return Ok(false),
            SandboxStop::Unavailable(error) => return Err(error),
        };
        let running = running && target.runtime.verify_stop_container_id(&target.id, true)?;
        if self.sandbox_pin.is_none() {
            let expected_id = self
                .sandbox_info
                .as_ref()
                .and_then(|info| info.container_id.as_deref());
            storage.update(|rows, _| {
                let row = rows
                    .iter_mut()
                    .find(|row| row.id == self.id)
                    .context("Session disappeared before recording its sandbox route")?;
                anyhow::ensure!(
                    row.lifecycle_reservation_is_owned(
                        LifecycleOperation::Stop,
                        self.lifecycle_generation
                    ) && row.sandbox_pin.is_none(),
                    "Session changed before recording its sandbox route"
                );
                let info = row
                    .sandbox_info
                    .as_mut()
                    .filter(|info| info.enabled)
                    .context("Sandbox disabled before recording its route")?;
                anyhow::ensure!(
                    info.container_id.as_deref() == expected_id,
                    "Sandbox container changed before recording its route"
                );
                info.container_id = Some(target.id.to_string());
                row.sandbox_pin = Some(SandboxPin {
                    runtime: target.runtime.as_ref().clone(),
                    container_id: target.id.to_string(),
                });
                Ok(())
            })?;
        }
        if !running {
            return Ok(false);
        }
        target.runtime.stop_container(&target.id)?;
        anyhow::ensure!(
            !target.runtime.container_running(&target.id)?,
            "Sandbox container is still running"
        );
        Ok(true)
    }

    fn flush_before_stop(&self, storage: &dyn crate::session::SessionStore) -> Result<bool> {
        let prime = if self.prime_runtime().is_some() {
            self.prime_root_publication_for_stop()?
        } else {
            None
        };
        let failed = matches!(
            self.flush_observed_conversation(storage, prime),
            Some(SidWrite::Failed | SidWrite::Skipped)
        );
        anyhow::ensure!(
            self.prime_runtime().is_none() || !failed,
            "could not persist final conversation publication; native evidence retained"
        );
        Ok(failed)
    }

    /// Stops the session's scope, sweeping processes that escaped the pane.
    /// Structured sessions are released by the ACP teardown.
    pub(crate) fn release_scope(&self) -> Result<()> {
        self.release_scope_with_effect().map(drop)
    }

    fn release_scope_with_effect(&self) -> Result<bool> {
        if self.is_structured() {
            return Ok(false);
        }
        let scopes = crate::process::systemd::resolve_unknown_scopes(
            &self.id,
            self.terminal_scopes.as_deref(),
        )?;
        crate::process::systemd::retire_scopes_with_effect(&self.id, &scopes)
    }

    /// Stop the session and its sandbox container under the same lifecycle
    /// lock used by launch/restart.
    pub fn stop(&self) -> Result<()> {
        let profile = self.effective_profile();
        let storage = crate::session::storage::Storage::new(&profile, self.resolve_file_watch())
            .context("failed to open lifecycle lock storage")?;
        let _lifecycle_lock = storage
            .acquire_instance_lifecycle_lock(&self.id)
            .context("failed to acquire instance stop lock")?;
        let mut lifecycle = storage
            .load()?
            .into_iter()
            .find(|row| row.id == self.id)
            .context("session disappeared before stop")?;
        lifecycle.source_profile = profile.clone();
        let generation = lifecycle.acquire_lifecycle_reservation(
            &storage,
            LifecycleOperation::Stop,
            Some(Status::Stopped),
        )?;
        self.capture_poller.stop();
        let teardown = (|| {
            let mut current = storage
                .load()?
                .into_iter()
                .find(|row| row.id == self.id)
                .context("session disappeared during stop")?;
            current.source_profile = profile.clone();
            anyhow::ensure!(
                current.lifecycle_reservation_is_owned(LifecycleOperation::Stop, generation),
                "Session changed during stop; resources retained"
            );
            let retired_prime = current
                .prime_runtime()
                .map_or(Ok(false), |runtime| runtime.route_disposed())?;
            let flush_failed = !retired_prime && current.flush_before_stop(&storage)?;
            current.kill_locked()?;
            current.release_scope()?;
            crate::session::worktree_edit::stop_sandbox_container(
                &current.id,
                current.is_sandboxed(),
            )?;
            anyhow::ensure!(
                !flush_failed,
                "could not persist final conversation publication; hook evidence retained"
            );
            Ok(())
        })();
        match teardown {
            Ok(()) => {
                lifecycle.commit_lifecycle_status(
                    &storage,
                    LifecycleOperation::Stop,
                    generation,
                    Status::Stopped,
                )?;

                crate::hooks::cleanup_hook_status_dir(&self.id);
                Ok(())
            }
            Err(error) => {
                if let Err(commit_error) = lifecycle.commit_lifecycle_status(
                    &storage,
                    LifecycleOperation::Stop,
                    generation,
                    Status::Error,
                ) {
                    tracing::warn!(target: "session.lifecycle", session = %self.id, error = %commit_error,
                        "failed to persist Error after stop failure"
                    );
                }
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn stop_fixture_through_daemon(instance: &Instance) -> axum::http::StatusCode {
        use axum::{
            extract::{Path, State},
            Json,
        };

        let state = crate::server::test_support::build_test_app_state(vec![instance.clone()]);
        crate::server::test_support::refresh_canonical_metadata_for_test(&state).await;
        let epoch = state
            .runtime
            .publish(&state)
            .await
            .unwrap()
            .value
            .cursor
            .epoch
            .clone();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(crate::daemon::RUNTIME_EPOCH_HEADER, epoch.parse().unwrap());
        crate::server::api::stop_terminal_session(
            State(state),
            Path(instance.id.clone()),
            headers,
            Json(crate::daemon::StopTerminalBody {
                expected_profile: instance.source_profile.clone(),
            }),
        )
        .await
        .status()
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn terminal_stop_only_stops_the_pinned_container_and_checks_that_it_stopped() {
        use crate::daemon::StopTerminalOutcome;
        use std::os::unix::fs::PermissionsExt;
        crate::tmux::test_helpers::require_tmux!();

        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let _socket = crate::session::test_support::EnvGuard::set(&[(
            "AOE_TMUX_SOCKET",
            home.path().join("tmux.sock"),
        )]);
        let storage = crate::session::Storage::new_unwatched("sandbox-stop").unwrap();
        let program = home.path().join("runtime");
        std::fs::write(
            &program,
            r#"#!/bin/sh
cd -- "$(dirname -- "$0")" || exit 2
case "$*" in
    'container inspect -f {{.State.Running}} pinned-id' | 'container inspect pinned-id' | 'container inspect -f {{.Id}} pinned-id')
        if [ -f absent ] || [ "${DOCKER_HOST-}" = 'unix:///wrong-aoe-endpoint.sock' ]; then
            echo 'Error: No such container: pinned-id' >&2
            exit 1
        fi
        case "$3 $4" in
            '-f {{.State.Running}}') cat state ;;
            '-f {{.Id}}') cat observed-id ;;
        esac
        ;;
    'logs pinned-id') echo 'Error: container not found: pinned-id' >&2; exit 1 ;;
    'inspect pinned-id') echo '[]' ;;
    'container inspect aoe-sandbox-'*) ;;
    'exec pinned-id sh -c if '*) printf absent ;;
    'stop pinned-id')
        echo "$*" >> calls
        if [ ! -f keep-running ]; then echo false > state; fi
        ;;
    'stop aoe-sandbox-'*) echo "$*" >> calls ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut row = Instance::new("sandbox stop", home.path().to_str().unwrap());
        row.status = Status::Stopped;
        let mut info = super::super::test_helpers::test_sandbox("current-name", None);
        info.container_id = Some("pinned-id".into());
        row.sandbox_info = Some(info);
        row.sandbox_pin = Some(crate::session::SandboxPin {
            runtime: crate::containers::RuntimeExecutionSnapshot {
                kind: crate::session::ContainerRuntimeName::Docker,
                program,
                cwd: home.path().into(),
                endpoint: "fixture".into(),
                local_mounts: true,
                routing: vec![(
                    "DOCKER_HOST".into(),
                    Some("unix:///var/run/docker.sock".into()),
                )],
                global_arguments: Vec::new(),
            },
            container_id: "pinned-id".into(),
        });
        let state = home.path().join("state");
        let observed_id = home.path().join("observed-id");
        std::fs::write(&observed_id, "pinned-id").unwrap();
        let calls = home.path().join("calls");
        std::fs::write(&state, "invalid").unwrap();
        assert!(row.stop_resources_locked(&storage, false).is_err());
        assert!(!calls.exists(), "an unknown probe cannot authorize stop");
        std::fs::write(&state, "true").unwrap();
        assert_eq!(
            row.stop_resources_locked(&storage, false).unwrap(),
            StopTerminalOutcome::StoppedWithContainer
        );
        assert_eq!(
            row.stop_resources_locked(&storage, false).unwrap(),
            StopTerminalOutcome::AlreadyStopped
        );

        let mut retired = row.clone();
        let pin = row.sandbox_pin.as_ref().unwrap();
        let prime = crate::process::prime::PrimeRuntime::new(
            "/prime-agent".into(),
            "/workspace/agents".into(),
            Some(crate::process::prime::PrimeContainer {
                transport: pin.runtime.clone(),
                id: pin.container_id.clone(),
                cwd: "/workspace".into(),
            }),
        )
        .unwrap();
        let write_proof = |settled| {
            std::fs::write(
                prime.proof_path.as_ref().unwrap(),
                serde_json::json!({
                    "route": prime.proof_route().unwrap(),
                    "processes": [],
                    "settled": settled,
                    "epoch": "retired-guest"
                })
                .to_string(),
            )
            .unwrap();
        };
        write_proof(true);
        retired.active_execution = Some(ActiveExecution {
            launch_id: "retired-prime".into(),
            binding: crate::session::ExecutionBinding {
                agent: "prime-agent".into(),
                stores: Vec::new(),
                configuration: Vec::new(),
                cwd: "/workspace".into(),
                cwd_filesystem: "container".into(),
                filesystem: "container".into(),
                exported_default_store: None,
            },
            capture: Some(CaptureContext::PrimeStatus(prime.clone())),
            container: None,
            container_cwd: None,
        });
        assert_eq!(
            retired.stop_resources_locked(&storage, false).unwrap(),
            StopTerminalOutcome::AlreadyStopped
        );
        write_proof(false);
        std::fs::write(home.path().join("absent"), "").unwrap();
        assert_eq!(
            retired.stop_resources_locked(&storage, false).unwrap(),
            StopTerminalOutcome::Stopped
        );
        prime.verify_stopped().unwrap();
        std::fs::remove_file(home.path().join("absent")).unwrap();
        let mut apple = row.clone();
        apple.sandbox_pin.as_mut().unwrap().runtime.kind =
            crate::session::ContainerRuntimeName::AppleContainer;
        assert_eq!(
            apple.stop_resources_locked(&storage, false).unwrap(),
            StopTerminalOutcome::AlreadyStopped
        );

        std::fs::write(&state, "true").unwrap();
        std::fs::write(home.path().join("keep-running"), "").unwrap();
        assert!(row.stop_resources_locked(&storage, false).is_err());
        row.sandbox_info.as_mut().unwrap().container_id = Some("replacement-id".into());
        assert!(row.stop_resources_locked(&storage, false).is_err());
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap(),
            "stop pinned-id\nstop pinned-id\n"
        );

        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = crate::session::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let runtime = &row.sandbox_pin.as_ref().unwrap().runtime;
        std::os::unix::fs::symlink(&runtime.program, home.path().join("docker")).unwrap();
        let _path = crate::session::test_support::path_prepended(home.path());
        let _docker = crate::session::test_support::EnvGuard::unset(&[
            "DOCKER_CONTEXT",
            "DOCKER_CONFIG",
            "DOCKER_TLS",
            "DOCKER_TLS_VERIFY",
            "DOCKER_CERT_PATH",
        ])
        .and_set("DOCKER_HOST", "unix:///var/run/docker.sock");
        let original = row.sandbox_pin.take().unwrap();
        row.sandbox_info.as_mut().unwrap().container_id = Some("pinned-id".into());
        std::fs::remove_file(home.path().join("keep-running")).unwrap();
        std::fs::write(&observed_id, "replacement-id").unwrap();
        assert!(row.stop_resources_locked(&storage, false).is_err());
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap(),
            "stop pinned-id\nstop pinned-id\n"
        );
        std::fs::write(observed_id, "pinned-id").unwrap();
        row.try_acquire_lifecycle_reservation(
            LifecycleOperation::Stop,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now(),
        )
        .unwrap();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            row.stop_resources_locked(&storage, false).unwrap(),
            StopTerminalOutcome::StoppedWithContainer
        );
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap(),
            "stop pinned-id\nstop pinned-id\nstop pinned-id\n"
        );
        assert_eq!(
            storage.load().unwrap()[0]
                .sandbox_pin
                .as_ref()
                .unwrap()
                .container_id,
            "pinned-id"
        );

        let _wrong_endpoint = crate::session::test_support::EnvGuard::set(&[(
            "DOCKER_HOST",
            "unix:///wrong-aoe-endpoint.sock",
        )]);
        std::fs::write(&state, "true").unwrap();
        let pane = row.tmux_session().unwrap();
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(pane.name());
        pane.create(
            home.path().to_str().unwrap(),
            Some("exec sleep 60"),
            "default",
        )
        .unwrap();
        let error = row.stop_resources_locked(&storage, false).unwrap_err();
        assert!(
            format!("{error:#}").contains("the original sandbox may still be running"),
            "{error:#}"
        );
        assert_eq!(
            crate::tmux::utils::probe_pane(pane.name()),
            crate::tmux::utils::PaneProbe::Missing
        );
        assert!(original
            .runtime
            .container_running(&original.container_id)
            .unwrap());

        row.sandbox_info.as_mut().unwrap().container_id = None;
        let error = row.stop_resources_locked(&storage, false).unwrap_err();
        assert!(format!("{error:#}").contains("Sandbox container ownership"));
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap(),
            "stop pinned-id\nstop pinned-id\nstop pinned-id\n"
        );

        write_proof(true);
        assert_eq!(
            retired.stop_resources_locked(&storage, false).unwrap(),
            StopTerminalOutcome::StoppedWithContainer,
            "a disposed Prime route does not block stopping its still-running guest"
        );
    }

    /// Every sandboxed restart stops its launch in the container, found by its execution or by
    /// the record a launch with no execution left, also when its pane already died (the relaunch
    /// of a remain-on-exit pane); a failed stop doesn't block the restart, and an unmarked launch
    /// execs nothing.
    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::serial]
    fn a_sandboxed_restart_stops_its_launch_in_the_container() {
        use crate::tmux::test_helpers::{
            only_pane_id, pane_field, tmux_available, TmuxTestSession,
        };

        let bin = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(bin.path());
        let mut inst = Instance::new("sandboxed restart", "/tmp/aoe-sandboxed-restart");
        inst.tool = "claude".into();
        inst.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "aoe-test".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        let tmux = tmux_available();
        let session = inst.tmux_session().unwrap().name().to_owned();
        let _pane = TmuxTestSession::from_name(&session);
        for (record, name, tail, dead_pane) in [
            ("execution", "stops", "echo 'survived 0'", false),
            ("sandbox_launch", "recorded", "echo 'survived 0'", false),
            ("execution", "fails", "exit 1", false),
            ("execution", "dead-pane", "echo 'survived 0'", true),
        ] {
            if dead_pane {
                if !tmux {
                    continue;
                }
                let tmux_ok = |args: &[&str]| {
                    assert!(crate::tmux::tmux_command()
                        .args(args)
                        .output()
                        .unwrap()
                        .status
                        .success());
                };
                tmux_ok(&[
                    "-f",
                    "/dev/null",
                    "new-session",
                    "-d",
                    "-s",
                    &session,
                    "exec /bin/sleep 60",
                ]);
                let pane = only_pane_id(&session);
                tmux_ok(&["set-option", "-t", &session, "remain-on-exit", "on"]);
                tmux_ok(&["respawn-pane", "-k", "-t", &pane, "exit 17"]);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while pane_field(&pane, "#{pane_dead}") != "1" {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "fixture pane did not exit"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
            let _ = std::fs::remove_file(bin.path().join("argv"));
            let container = crate::containers::launch_stop::fake_container(bin.path(), name, tail);
            (inst.active_execution, inst.sandbox_launch) = match record {
                "execution" => (
                    Some(ActiveExecution {
                        launch_id: "launch-2".into(),
                        binding: crate::session::ExecutionBinding {
                            agent: "claude".into(),
                            stores: Vec::new(),
                            configuration: Vec::new(),
                            cwd: "/workspace".into(),
                            cwd_filesystem: "container".into(),
                            filesystem: "container".into(),
                            exported_default_store: None,
                        },
                        capture: None,
                        container: Some(container),
                        container_cwd: Some("/workspace".into()),
                    }),
                    None,
                ),
                _ => (
                    None,
                    Some(super::super::SandboxLaunch {
                        launch_id: "launch-2".into(),
                        container,
                    }),
                ),
            };
            inst.kill_for_restart().unwrap();
            let argv = crate::containers::launch_stop::recorded_argv(bin.path());
            assert_eq!(
                argv[4..],
                [
                    crate::containers::launch_stop::STOP_SCRIPT,
                    "sh",
                    "launch-2",
                    "/proc"
                ],
                "{name}"
            );
            if dead_pane {
                assert!(!inst.tmux_session().unwrap().exists_live(), "{name}");
            }
        }

        std::fs::remove_file(bin.path().join("argv")).unwrap();
        (inst.active_execution, inst.sandbox_launch) = (None, None);
        inst.kill_for_restart().unwrap();
        assert!(!bin.path().join("argv").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::serial]
    fn cached_terminal_stop_uses_the_newer_rows_scope_and_refuses_unproven_exit() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let bin = temp.path().join("manager-bin");
        std::fs::create_dir(&bin).unwrap();
        let marker = temp.path().join("manager-called");
        let manager = bin.join("systemctl");
        std::fs::write(
            &manager,
            format!(
                "#!/bin/sh\nprintf '%s\n' \"$*\" > '{}'\nexit 1\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&manager, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _path = crate::session::test_support::EnvGuard::set(&[("PATH", path.as_str())]);
        for operation in ["kill", "stop", "kill_all"] {
            let profile = "fresh-terminal-stop";
            let storage = crate::session::Storage::new_unwatched(profile).unwrap();
            let mut cached = Instance::new("cached scope", temp.path().to_str().unwrap());
            cached.source_profile = profile.into();
            storage
                .update(|rows, _| {
                    rows.push(cached.clone());
                    Ok(())
                })
                .unwrap();
            let unit = format!("aoe-session-{}-newer.scope", cached.id.replace('-', "_2d"));
            storage
                .update(|rows, _| {
                    let current = rows.iter_mut().find(|row| row.id == cached.id).unwrap();
                    current.terminal_scopes = Some(vec![
                        crate::process::worker_registry::ScopeOwnership::Owned {
                            unit: unit.clone(),
                        },
                    ]);
                    current.lifecycle_generation += 1;
                    Ok(())
                })
                .unwrap();
            let name = crate::tmux::Session::generate_name(&cached.id, &cached.title);
            let created = crate::tmux::tmux_command()
                .args(["new-session", "-d", "-s", &name, "sleep 60"])
                .output()
                .unwrap();
            assert!(
                created.status.success(),
                "{}",
                String::from_utf8_lossy(&created.stderr)
            );
            crate::tmux::refresh_session_cache();
            match operation {
                "kill_all" => cached.kill_all_tmux_sessions(),
                "stop" => {
                    cached
                        .stop()
                        .expect_err("the current scope lacks empty-cgroup proof");
                }
                "kill" => {
                    cached
                        .kill()
                        .expect_err("the current scope lacks empty-cgroup proof");
                }
                _ => unreachable!(),
            }
            assert!(
                !crate::tmux::session_exists(&name),
                "tmux teardown must really run before the manager refusal"
            );
            assert!(
                std::fs::read_to_string(&marker).unwrap().contains(&unit),
                "the authoritative newer unit, not the stale empty list, must be queried"
            );
            let current = storage
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == cached.id)
                .unwrap();
            assert_eq!(current.status, Status::Error);
            assert!(current.lifecycle_reservation.is_none());
            assert_eq!(
                current.terminal_scopes.unwrap(),
                vec![crate::process::worker_registry::ScopeOwnership::Owned { unit }]
            );
            std::fs::remove_file(&marker).unwrap();
        }
    }
    #[test]
    #[serial_test::serial]
    fn prime_cleanup_failure_still_tears_down_the_pane_and_retains_ownership() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(root.path());
        let profile = "prime-pane-cleanup-failure";
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        for clean in [false, true] {
            let mut inst = Instance::new("Prime cleanup failure", root.path().to_str().unwrap());
            inst.source_profile = profile.into();
            let runtime = crate::process::prime::PrimeRuntime::new(
                "/bin/false".into(),
                root.path().into(),
                None,
            )
            .unwrap();
            runtime.prepare().unwrap();
            inst.active_execution = Some(super::super::execution::ActiveExecution {
                launch_id: "failed-cleanup".into(),
                binding: super::super::execution::ExecutionBinding {
                    agent: "prime-agent".into(),
                    stores: vec![],
                    configuration: vec![],
                    cwd: root.path().into(),
                    cwd_filesystem: "host".into(),
                    filesystem: "host".into(),
                    exported_default_store: None,
                },
                capture: Some(CaptureContext::PrimeStatus(runtime.clone())),
                container: None,
                container_cwd: None,
            });
            storage
                .update(|instances, _| {
                    instances.push(inst.clone());
                    Ok(())
                })
                .unwrap();
            let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
            struct Pane(String);
            impl Drop for Pane {
                fn drop(&mut self) {
                    let _ = crate::tmux::tmux_command()
                        .args(["kill-session", "-t", &self.0])
                        .output();
                }
            }
            let _pane = Pane(name.clone());
            assert!(crate::tmux::tmux_command()
                .args(["new-session", "-d", "-s", &name, "sleep 60"])
                .status()
                .unwrap()
                .success());
            crate::tmux::refresh_session_cache();
            let result = if clean {
                inst.kill_clean_in(&storage).map(|_| ())
            } else {
                inst.kill()
            };
            crate::tmux::refresh_session_cache();
            assert!(result.is_err());
            assert!(
                !crate::tmux::session_exists(&name),
                "cleanup error left the pane running"
            );
            let persisted = storage
                .load()
                .unwrap()
                .into_iter()
                .find(|row| row.id == inst.id)
                .unwrap();
            assert_eq!(persisted.status, Status::Error);
            assert_eq!(
                persisted.prime_runtime().unwrap().directory,
                runtime.directory
            );
            assert!(
                runtime.directory.exists(),
                "unproven native route must remain recoverable"
            );
            std::fs::remove_dir_all(&runtime.directory).unwrap();
        }
    }

    /// Real-tmux integration for #3157.
    // Serialized for the same reason as its neighbours: it creates and kills a
    // real tmux session on the shared test server.
    #[test]
    #[serial_test::serial]
    fn retitled_session_is_still_resolved_and_torn_down() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "retitled-session-teardown";
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();

        let mut inst = Instance::new("Vikings", "/tmp/test");
        inst.source_profile = profile.to_string();
        storage
            .update(|instances, _groups| {
                instances.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let created_name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &created_name])
            .output();
        let created = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &created_name,
                "-x",
                "80",
                "-y",
                "24",
                "sleep",
                "60",
            ])
            .status();
        assert!(
            created.map(|s| s.success()).unwrap_or(false),
            "tmux new-session failed"
        );
        crate::tmux::refresh_session_cache();

        // The rename that never reached tmux.
        inst.title = "Refactor billing module".to_string();
        let derived = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        assert_ne!(derived, created_name, "the derived name must have moved");

        let session = inst.tmux_session().expect("tmux_session");
        assert_eq!(
            session.name(),
            created_name,
            "lifecycle ops must resolve onto the live session, not the new derived name"
        );
        assert!(
            session.exists(),
            "the live session is reachable under the new title, so `create` adopts it \
             rather than spawning a second agent"
        );

        inst.kill().expect("kill");
        crate::tmux::refresh_session_cache();
        assert!(
            !crate::tmux::session_exists(&created_name),
            "teardown must stop the agent that is actually running"
        );
    }
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn prime_stop_flushes_the_owned_root_before_disposal_and_retains_failed_publication_evidence(
    ) {
        use std::os::unix::fs::PermissionsExt;
        crate::tmux::test_helpers::require_tmux!();
        for (daemon, conflict, unavailable, status_only) in [
            (false, false, false, false),
            (false, true, false, false),
            (true, false, false, false),
            (true, true, false, false),
            (true, false, true, false),
            (true, false, true, true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
            let project = temp.path().join("project");
            let store = temp.path().join("prime-store");
            let sessions = store.join("sessions");
            std::fs::create_dir(&project).unwrap();
            std::fs::create_dir_all(&sessions).unwrap();
            let storage = crate::session::Storage::new_unwatched("prime-stop").unwrap();
            let sid = uuid::Uuid::new_v4().to_string();
            let transcript = sessions.join(format!("{sid}.jsonl"));
            std::fs::write(
                &transcript,
                serde_json::json!({"type":"session","id":sid,"rlmDepth":0,"cwd":project})
                    .to_string()
                    + "\n",
            )
            .unwrap();
            let observation = serde_json::json!({"sessions":[{
                "sessionId":sid,"sessionFile":transcript,"cwd":project,
                "activeSessionId":sid,"rlmDepth":0,"attachedClients":1,
                "workerState":"ready","lifecycle":"running","activity":"idle",
                "isStreaming":false,"isCompacting":false,"hasRunningSubagents":false,
                "isBashRunning":false,"isSessionActive":false
            }]});
            let at_shutdown = temp.path().join("at-shutdown.json");
            let program = temp.path().join("native-prime");
            std::fs::write(&program, format!(
                "#!/bin/sh\ncase \"$1\" in\nlist) {}; printf '%s' {};;\nshutdown) cat {} > {}; printf '%s' '{{\"failed\":[]}}';;\n*) exit 2;;\nesac\n",
                if unavailable { "exit 17" } else { ":" },
                crate::session::environment::shell_escape(&observation.to_string()),
                crate::session::environment::shell_escape(storage.sessions_path().to_str().unwrap()),
                crate::session::environment::shell_escape(at_shutdown.to_str().unwrap()),
            )).unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            let runtime =
                crate::process::prime::PrimeRuntime::new(program, store.clone(), None).unwrap();
            runtime.prepare().unwrap();
            struct PrivateRuntimeRoot(std::path::PathBuf);
            impl Drop for PrivateRuntimeRoot {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let _runtime_root = PrivateRuntimeRoot(runtime.directory.clone());
            let binding = ExecutionBinding {
                agent: "prime-agent".into(),
                stores: vec![store.clone()],
                configuration: Vec::new(),
                cwd: project.clone(),
                cwd_filesystem: "host".into(),
                filesystem: "host".into(),
                exported_default_store: None,
            };
            let mut instance = Instance::new("owned Prime root", project.to_str().unwrap());
            instance.source_profile = "prime-stop".into();
            instance.tool = "prime-agent".into();
            instance.status = Status::Running;
            instance.terminal_scopes = Some(Vec::new());
            if conflict {
                let mut pinned = binding.clone();
                pinned.cwd = temp.path().join("other-project");
                instance.resume_intent = ResumeIntent::Use(sid.clone());
                instance.resume_binding = Some(ConversationBinding {
                    session_id: sid.clone(),
                    execution: Some(pinned),
                    provenance: ConversationProvenance::Asserted,
                    transcript_path: None,
                });
                instance.set_agent_conversation(
                    Some(sid.clone()),
                    Some(ConversationBinding {
                        session_id: sid.clone(),
                        execution: Some(binding.clone()),
                        provenance: ConversationProvenance::Observed,
                        transcript_path: None,
                    }),
                    None,
                );
            }
            instance.active_execution = Some(ActiveExecution {
                launch_id: uuid::Uuid::new_v4().to_string(),
                binding,
                capture: Some(if status_only {
                    CaptureContext::PrimeStatus(runtime.clone())
                } else {
                    CaptureContext::Prime {
                        plan: crate::session::instance::PrimeAgentCapturePlan {
                            store,
                            session_dir: "sessions".into(),
                            container_session_dir: sessions,
                            container_cwd: project.to_str().unwrap().into(),
                        },
                        runtime: Some(runtime.clone()),
                    }
                }),
                container: None,
                container_cwd: None,
            });
            storage
                .update(|rows, _| {
                    rows.push(instance.clone());
                    Ok(())
                })
                .unwrap();
            let stopped = if daemon {
                let expected = if conflict || (unavailable && !status_only) {
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR
                } else {
                    axum::http::StatusCode::OK
                };
                let status = stop_fixture_through_daemon(&instance).await;
                assert_eq!(status, expected);
                status == axum::http::StatusCode::OK
            } else {
                instance.stop().is_ok()
            };
            if conflict || (unavailable && !status_only) {
                assert!(!stopped);
                assert!(
                    runtime.directory.exists(),
                    "failed persistence retains its observation route"
                );
                assert!(
                    !at_shutdown.exists(),
                    "native cleanup cannot precede successful publication persistence"
                );
                assert_eq!(
                    storage.load().unwrap()[0].resume_intent,
                    if conflict {
                        ResumeIntent::Use(sid)
                    } else {
                        ResumeIntent::Default
                    }
                );
                runtime.cleanup().unwrap();
            } else {
                assert!(stopped);
                assert!(
                    !runtime.directory.exists(),
                    "the native route is actually disposed"
                );
                let before_cleanup: Vec<Instance> =
                    serde_json::from_slice(&std::fs::read(at_shutdown).unwrap()).unwrap();
                let expected_sid = (!status_only).then_some(sid.as_str());
                assert_eq!(before_cleanup[0].agent_session_id.as_deref(), expected_sid);
                let stored = storage.load().unwrap();
                assert_eq!(stored[0].agent_session_id.as_deref(), expected_sid);
                assert_eq!(stored[0].status, Status::Stopped);
                if daemon {
                    assert_eq!(
                        stored[0].stop_resources_locked(&storage, false).unwrap(),
                        crate::daemon::StopTerminalOutcome::AlreadyStopped
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn terminal_stop_flushes_pi_publication_written_during_sandbox_stop() {
        use std::os::unix::fs::PermissionsExt;
        crate::tmux::test_helpers::require_tmux!();

        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let _socket = crate::session::test_support::EnvGuard::set(&[(
            "AOE_TMUX_SOCKET",
            home.path().join("tmux.sock").display().to_string(),
        )]);
        let mut row = Instance::new("sandbox Pi stop", home.path().to_str().unwrap());
        row.source_profile = "default".into();
        row.tool = "pi".into();
        row.status = Status::Idle;
        let mut info = super::super::test_helpers::test_sandbox("current-name", None);
        info.container_id = Some("pinned-id".into());
        row.sandbox_info = Some(info);
        super::super::test_helpers::admit_sandbox_fixture(&row);
        row.mark_pi_extension_launched_for_test();
        let Some(super::super::SessionSidecarSource::SandboxDir(sidecar)) = row.pi_sidecar_source()
        else {
            panic!("missing sandbox Pi sidecar");
        };
        let sid = "99999999-9999-4999-8999-999999999999";
        let published_path = format!("/root/.pi/agent/sessions/time_{sid}.jsonl");
        let transcript = sidecar
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("agent/sessions/time_{sid}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&sidecar).unwrap();
        std::fs::write(
            &transcript,
            format!("{{\"type\":\"session\",\"id\":\"{sid}\"}}\n"),
        )
        .unwrap();
        let program = home.path().join("runtime");
        std::fs::write(
            &program,
            format!(
                r#"#!/bin/sh
case "$*" in
    'container inspect -f {{{{.Id}}}} pinned-id') echo pinned-id ;;
    'container inspect -f {{{{.State.Running}}}} pinned-id')
        if [ -f stopped ]; then echo false; else echo true; fi ;;
    'stop pinned-id')
        echo '{sid}' > '{sidecar}/session_id'
        echo '{published_path}' > '{sidecar}/session_path'
        touch stopped ;;
    *) exit 2 ;;
esac
"#,
                sidecar = sidecar.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        row.sandbox_pin = Some(crate::session::SandboxPin {
            runtime: crate::containers::RuntimeExecutionSnapshot {
                kind: crate::session::ContainerRuntimeName::Docker,
                program,
                cwd: home.path().into(),
                endpoint: "fixture".into(),
                local_mounts: true,
                routing: Vec::new(),
                global_arguments: Vec::new(),
            },
            container_id: "pinned-id".into(),
        });
        let storage = crate::session::Storage::new_unwatched(&row.source_profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        assert_eq!(
            row.stop_resources_locked(&storage, false).unwrap(),
            crate::daemon::StopTerminalOutcome::StoppedWithContainer
        );
        let saved = storage.load().unwrap().remove(0);
        assert_eq!(saved.agent_session_id.as_deref(), Some(sid));
        assert_eq!(
            saved.pi_resumable_transcript().as_deref(),
            Some(published_path.as_str())
        );
    }

    #[test]
    #[serial_test::serial]
    fn stop_flushes_six_hour_old_pi_publication_for_builtin_and_direct_command_alias() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let published = "01a0538e-5868-7c22-84bc-40cfd7a09ab1";
        for (tool, command, already_current) in [
            ("pi", "", false),
            ("company-pi", "pi", false),
            ("pi", "", true),
        ] {
            let profile = format!("pi-old-sidecar-stop-{tool}-{already_current}");
            let mut inst = Instance::new(tool, home.path().to_str().unwrap());
            inst.source_profile = profile.clone();
            inst.tool = tool.into();
            inst.command = command.into();
            inst.detect_as = "pi".into();
            inst.agent_session_id = Some(if already_current {
                published.into()
            } else {
                "22f13307-461c-4161-908e-95a247fac750".into()
            });
            let storage = crate::session::storage::Storage::new_unwatched(&profile).unwrap();
            storage
                .update(|rows, _| {
                    rows.push(inst.clone());
                    Ok(())
                })
                .unwrap();
            let transcript = crate::session::instance::test_helpers::publish_host_pi_transcript(
                &inst.id,
                published,
                home.path(),
            );
            let sidecar = crate::hooks::ensure_instance_dir_path(&inst.id)
                .unwrap()
                .join("session_id");
            std::fs::File::options()
                .write(true)
                .open(&sidecar)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(
                    std::time::SystemTime::now() - std::time::Duration::from_secs(6 * 3600),
                ))
                .unwrap();
            assert_eq!(crate::hooks::read_hook_session_id(&inst.id), None);
            assert_eq!(
                inst.final_publication_observation()
                    .as_ref()
                    .map(|o| o.sid.as_str()),
                Some(published),
                "{tool}"
            );
            inst.stop()
                .unwrap_or_else(|error| panic!("{tool}: {error}"));
            let disk = storage.load().unwrap();
            assert_eq!(
                disk.iter()
                    .find(|row| row.id == inst.id)
                    .unwrap()
                    .agent_session_id
                    .as_deref(),
                Some(published),
                "{tool}"
            );
            assert_eq!(
                disk.iter()
                    .find(|row| row.id == inst.id)
                    .unwrap()
                    .pi_session_path
                    .as_deref(),
                transcript.to_str(),
                "{tool}, already_current={already_current}"
            );
            assert!(
                !sidecar.exists(),
                "sidecar must be cleaned after path persists"
            );
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn failed_stop_publication_keeps_hook_evidence() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let profile = "failed-stop-evidence";
        let mut inst = Instance::new("claude-stop", home.path().to_str().unwrap());
        inst.source_profile = profile.into();
        inst.tool = "claude".into();
        let sid = "22f13307-461c-4161-908e-95a247fac780";
        let launch = uuid::Uuid::new_v4().to_string();
        let sidecar = crate::hooks::ensure_instance_dir_path(&inst.id)
            .unwrap()
            .join(
                crate::hooks::session_id_leaf(Some(&launch))
                    .unwrap()
                    .as_ref(),
            );
        let mut execution = crate::session::ExecutionBinding {
            agent: "claude".into(),
            stores: vec![home.path().join("store")],
            configuration: Vec::new(),
            cwd: home.path().into(),
            cwd_filesystem: "host".into(),
            filesystem: "host".into(),
            exported_default_store: None,
        };
        inst.resume_intent = ResumeIntent::Use(sid.into());
        inst.resume_binding = Some(crate::session::ConversationBinding {
            session_id: sid.into(),
            execution: Some(execution.clone()),
            provenance: crate::session::ConversationProvenance::Asserted,
            transcript_path: None,
        });
        execution.cwd = home.path().join("elsewhere");
        inst.set_agent_conversation(
            Some(sid.into()),
            Some(crate::session::ConversationBinding {
                session_id: sid.into(),
                execution: Some(execution.clone()),
                provenance: crate::session::ConversationProvenance::Observed,
                transcript_path: None,
            }),
            None,
        );
        inst.active_execution = Some(ActiveExecution {
            launch_id: launch.clone(),
            binding: execution,
            capture: Some(CaptureContext::Hooks(sidecar.clone())),
            container: None,
            container_cwd: None,
        });
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        crate::hooks::write_session_id_via_guard(&inst.id, sid, Some(&launch)).unwrap();
        assert!(sidecar.exists());
        assert_eq!(
            stop_fixture_through_daemon(&inst).await,
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
        assert!(
            sidecar.exists(),
            "Daemon stop must retain recovery evidence"
        );
        assert!(inst.stop().is_err());
        assert!(sidecar.exists(), "stop must retain recovery evidence");
        assert_eq!(
            storage.load().unwrap()[0].resume_intent,
            ResumeIntent::Use(sid.into())
        );
    }
    #[test]
    #[serial_test::serial]
    fn stop_cleans_foreign_publication_evidence_without_changing_pin() {
        let (_guard, _base, _tmp) = crate::hooks::test_support::BaseGuard::ready();
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let profile = "stop-pinned-foreign";
        let published = "01a0538e-5868-7c22-84bc-40cfd7a09ab1";
        let pinned = "22f13307-461c-4161-908e-95a247fac750";
        let mut inst = Instance::new("pi-pinned", home.path().to_str().unwrap());
        inst.source_profile = profile.into();
        inst.tool = "pi".into();
        inst.agent_session_id = Some(pinned.into());
        inst.resume_intent = ResumeIntent::Use(pinned.into());
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        storage
            .update(|rows, _| {
                rows.push(inst.clone());
                Ok(())
            })
            .unwrap();
        let _transcript = crate::session::instance::test_helpers::publish_host_pi_transcript(
            &inst.id,
            published,
            home.path(),
        );
        let sidecar = crate::hooks::ensure_instance_dir_path(&inst.id)
            .unwrap()
            .join("session_id");
        assert!(sidecar.exists());
        assert_eq!(inst.final_publication_observation().unwrap().sid, published);
        inst.stop().unwrap();
        let row = storage
            .load()
            .unwrap()
            .into_iter()
            .find(|row| row.id == inst.id)
            .unwrap();
        assert_eq!(row.agent_session_id.as_deref(), Some(pinned));
        assert_eq!(row.resume_intent, ResumeIntent::Use(pinned.into()));
        assert_eq!(row.status, Status::Stopped);
        assert!(!sidecar.exists());
    }

    /// Agent failure must not prevent independent ancillary cleanup.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_failed_agent_kill_still_reaps_ancillary_sessions() {
        use std::os::unix::fs::PermissionsExt;
        let Ok(real_tmux) = which::which("tmux") else {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        };
        let _env_read = crate::session::test_support::EnvGuard::read_lock();
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let _socket = crate::session::test_support::EnvGuard::set(&[(
            "AOE_TMUX_SOCKET",
            temp.path().join("tmux.sock").display().to_string(),
        )]);
        crate::tmux::tool_retirement::initialize(&crate::session::get_app_dir().unwrap()).unwrap();
        let inst = Instance::new("Ancillary teardown", temp.path().to_str().unwrap());
        let agent = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let terminal = crate::tmux::TerminalSession::generate_name(&inst.id, "web terminal");
        let _agent = crate::tmux::test_helpers::TmuxTestSession::from_name(agent.clone());
        let _terminal = crate::tmux::test_helpers::TmuxTestSession::from_name(terminal.clone());
        for name in [&agent, &terminal] {
            let output = crate::tmux::tmux_command()
                .args([
                    "-f",
                    "/dev/null",
                    "new-session",
                    "-d",
                    "-s",
                    name,
                    "sleep 60",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let shim = temp.path().join("tmux");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\nblocked={}\ncase \" $* \" in\n  *\" kill-session \"*|*\" if-shell \"*)\n    case \"$*\" in\n      *\"$blocked\"*) echo 'permission denied' >&2; exit 1 ;;\n    esac\n    ;;\nesac\nexec {} \"$@\"\n",
                crate::session::environment::shell_escape(&agent),
                crate::session::environment::shell_escape(&real_tmux.to_string_lossy()),
            ),
        ).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = crate::session::test_support::path_prepended(temp.path());

        inst.kill_all_tmux_sessions_locked()
            .expect_err("the refused agent kill is reported to the caller");
        let remaining = crate::tmux::tmux_query_command()
            .args(["has-session", "-t", &format!("={terminal}")])
            .output()
            .unwrap();
        assert!(
            !remaining.status.success(),
            "the ancillary tmux session survived"
        );
        drop(path);
    }

    /// A takeover relaunch can replace the row's pane while its old poller keeps the same agent and
    /// the same absence of execution, so identity alone accepts it. The pane is what tells the two
    /// apart, and the poller goes before the pane does.
    #[test]
    #[serial_test::serial]
    fn tearing_down_a_pane_stops_the_poller_watching_it() {
        if crate::tmux::tmux_command()
            .arg("-V")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "pane-teardown-stops-poller";
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let mut inst = Instance::new("pane-teardown", "/tmp/test");
        inst.source_profile = profile.to_string();
        storage
            .update(|instances, _groups| {
                instances.push(inst.clone());
                Ok(())
            })
            .unwrap();

        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &name])
            .output();
        let created = crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", &name, "-x", "80", "-y", "24"])
            .output()
            .expect("tmux");
        assert!(created.status.success(), "the test needs a real pane");

        let mut poller = crate::session::poller::SessionPoller::new(
            name.clone(),
            inst.tool.clone(),
            inst.active_execution.clone(),
        );
        assert_eq!(
            poller.start(inst.id.clone(), Box::new(|| None), Box::new(|_| {}), None,),
            crate::session::poller::PollerSpawn::Spawned
        );
        inst.capture_poller
            .set_handle(Some(std::sync::Arc::new(std::sync::Mutex::new(poller))));
        assert!(inst.capture_poller.is_running(), "fixture: it is running");
        assert!(
            inst.active_execution.is_none(),
            "fixture: no execution on either side"
        );

        let _ = inst.kill_clean_locked();

        assert!(
            !inst.capture_poller.is_running(),
            "the poller stops before the pane it watches does"
        );
    }

    /// A TUI watching this row treats a pane that dies under a live status as an
    /// agent crash and marks it Error, so the stored status must already read
    /// Stopped when the pane receives its kill signal, as the TUI's own stop does.
    #[test]
    #[serial_test::serial]
    fn stop_stores_stopped_before_the_pane_is_killed() {
        if crate::tmux::tmux_command()
            .arg("-V")
            .output()
            .map(|o| !o.status.success())
            .unwrap_or(true)
        {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(temp.path());
        let profile = "stop-stores-stopped-first";
        let storage = crate::session::storage::Storage::new_unwatched(profile).unwrap();
        let mut inst = Instance::new("stop-order", "/tmp/test");
        inst.source_profile = profile.to_string();
        inst.status = Status::Running;
        storage
            .update(|instances, _groups| {
                instances.push(inst.clone());
                Ok(())
            })
            .unwrap();

        let name = crate::tmux::Session::generate_name(&inst.id, &inst.title);
        let _ = crate::tmux::tmux_command()
            .args(["kill-session", "-t", &name])
            .output();
        let created = crate::tmux::tmux_command()
            .args([
                "new-session",
                "-d",
                "-s",
                &name,
                "-x",
                "80",
                "-y",
                "24",
                "sleep 600",
            ])
            .output()
            .expect("tmux");
        assert!(created.status.success(), "the test needs a real pane");
        let _pane = crate::tmux::test_helpers::TmuxTestSession::from_name(name);
        crate::tmux::refresh_session_cache();

        // Read the stored rows synchronously as the first kill signal is about
        // to be sent; a pane-side trap would race the SIGKILL escalation.
        struct SnapshotAtFirstSignal {
            sessions: std::path::PathBuf,
            snapshot: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        }
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SnapshotAtFirstSignal {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if event.metadata().target() != "process.signal" {
                    return;
                }
                let mut snapshot = self.snapshot.lock().unwrap();
                if snapshot.is_none() {
                    *snapshot = Some(std::fs::read_to_string(&self.sessions).unwrap());
                }
            }
        }
        let snapshot = std::sync::Arc::default();
        let layer = SnapshotAtFirstSignal {
            sessions: storage.sessions_path().to_path_buf(),
            snapshot: std::sync::Arc::clone(&snapshot),
        };
        {
            use tracing_subscriber::layer::SubscriberExt;
            let _guard = tracing::subscriber::set_default(
                tracing_subscriber::Registry::default().with(layer),
            );
            tracing::callsite::rebuild_interest_cache();
            inst.stop().expect("stop");
        }

        let at_kill = snapshot
            .lock()
            .unwrap()
            .take()
            .expect("stop signals the pane's process tree");
        let rows: Vec<serde_json::Value> = serde_json::from_str(&at_kill).unwrap();
        let row = rows
            .iter()
            .find(|row| row["id"] == inst.id.as_str())
            .expect("the row is stored");
        assert_eq!(
            row["status"],
            serde_json::to_value(Status::Stopped).unwrap(),
            "the stored status is Stopped before the pane dies"
        );
    }
}
