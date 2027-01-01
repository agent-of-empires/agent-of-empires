//! Bind switch outcomes to an exact runner before its drain can publish.

use crate::acp::provider_switch::{
    PromptCandidate, ProviderSwitchAttachment, ProviderSwitchCommand, ProviderSwitchFence,
    ProviderSwitchOutcomeState, ProviderSwitchReason, ProviderSwitchRunner,
};
use crate::acp::runner_lifecycle::{Lease, RunnerIdentity, SwitchStart};
use crate::process::worker_registry;

use super::{lock_recover, BroadcastSink, Supervisor, SupervisorError};

pub(super) struct ProviderSwitchLaunch {
    pub(super) epoch: u64,
    pub(super) switch_id: String,
    pub(super) lifecycle_generation: u64,
    pub(super) fence: Option<ProviderSwitchFence>,
    pub(super) restored_candidate: Option<i64>,
    start_stop_version: Option<u64>,
    retiring_failed_start: bool,
}

impl<S: BroadcastSink> Supervisor<S> {
    pub fn note_provider_switch(
        &self,
        lease: &Lease,
        row: &crate::session::Instance,
        switch_id: &str,
    ) -> tokio::sync::oneshot::Receiver<SwitchStart> {
        let start_stop_version = self.launch_cancelling_stops(lease.session_id());
        lock_recover(&self.provider_switch_launches).insert(
            lease.session_id().to_owned(),
            ProviderSwitchLaunch {
                epoch: lease.epoch(),
                switch_id: switch_id.to_owned(),
                lifecycle_generation: row.lifecycle_generation,
                fence: None,
                restored_candidate: None,
                start_stop_version: Some(start_stop_version),
                retiring_failed_start: false,
            },
        );
        self.note_switch(lease, row)
    }

    fn provider_attachment(&self, epoch: u64) -> ProviderSwitchAttachment {
        ProviderSwitchAttachment {
            daemon_run_id: self.provider_switch_daemon_id.to_string(),
            lease_epoch: epoch,
        }
    }

    pub(super) async fn bind_provider_launch(
        &self,
        lease: &Lease,
        identity: Option<RunnerIdentity>,
    ) -> Result<(), SupervisorError> {
        let id = lease.session_id();
        let (launch, previous) = {
            let launches = lock_recover(&self.provider_switch_launches);
            let current = launches.get(id);
            let launch = current
                .filter(|launch| launch.epoch == lease.epoch() && launch.fence.is_none())
                .map(|launch| (launch.switch_id.clone(), launch.lifecycle_generation));
            let previous = current
                .filter(|launch| launch.epoch != lease.epoch())
                .and_then(|launch| launch.fence.clone());
            (launch, previous)
        };
        let Some((switch_id, lifecycle_generation)) = launch else {
            if let Some(fence) = previous {
                let command = if lease.switch_awaits_start() {
                    ProviderSwitchCommand::Supersede {
                        fence,
                        successor_switch_id: None,
                    }
                } else {
                    ProviderSwitchCommand::Interrupt {
                        fence,
                        reason: ProviderSwitchReason::WorkerReplaced,
                    }
                };
                self.provider_switch_command(command)
                    .await
                    .map_err(|error| provider_store_error(id, error))?;
            }
            return Ok(());
        };
        let runner = identity
            .filter(|runner| ProviderSwitchRunner::from_identity(*runner).is_some())
            .ok_or_else(|| SupervisorError::EventStoreUnavailable(id.to_owned()))?;
        let fence = ProviderSwitchFence {
            switch_id,
            session_id: id.to_owned(),
            runner,
            attachment: self.provider_attachment(lease.epoch()),
            lifecycle_generation,
        };
        let bound = self
            .provider_switch_command(ProviderSwitchCommand::Bind {
                fence: fence.clone(),
            })
            .await
            .map_err(|error| provider_store_error(id, error))?;
        let mut launches = lock_recover(&self.provider_switch_launches);
        let Some(launch) = launches
            .get_mut(id)
            .filter(|launch| launch.epoch == lease.epoch() && bound.is_some())
        else {
            return Err(SupervisorError::EventStoreUnavailable(id.to_owned()));
        };
        launch.fence = Some(fence);
        Ok(())
    }

    pub async fn provider_switch_fence(
        &self,
        id: &str,
        switch_id: &str,
    ) -> anyhow::Result<ProviderSwitchFence> {
        let running = lock_recover(&self.lifecycle).running(id);
        let launches = lock_recover(&self.provider_switch_launches);
        let fence = launches.get(id).and_then(|launch| launch.fence.as_ref());
        fence
            .filter(|fence| {
                fence.switch_id == switch_id
                    && running.as_ref().is_some_and(|(lease, identity)| {
                        lease.epoch() == fence.attachment.lease_epoch
                            && *identity == Some(fence.runner)
                    })
            })
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("provider switch no longer owns its worker"))
    }

    pub(super) async fn recover_provider_attachment(
        &self,
        lease: &Lease,
        identity: RunnerIdentity,
        native_id: &str,
        in_flight_turn: bool,
    ) -> Result<Option<PromptCandidate>, SupervisorError> {
        let id = lease.session_id();
        let records = self
            .provider_switch_records()
            .await
            .map_err(|error| provider_store_error(id, error))?;
        let mut restored = None;
        for record in records.into_iter().filter(|record| {
            record.session_id == id && record.state == ProviderSwitchOutcomeState::Pending
        }) {
            let attachment = self.provider_attachment(lease.epoch());
            let recover = self
                .provider_switch_command(ProviderSwitchCommand::Recover {
                    session_id: id.to_owned(),
                    switch_id: record.switch_id.clone(),
                    runner: Some(identity),
                    attachment: attachment.clone(),
                    native_session_id: Some(native_id.to_owned()),
                    lifecycle_generation: lease.admission().map(|admission| admission.generation),
                    // A live adopted turn needs its persisted canonical request.
                    evidence_available: !in_flight_turn || record.candidate_prompt.is_some(),
                })
                .await
                .map_err(|error| provider_store_error(id, error))?;
            if !recover.is_some_and(|outcome| outcome.state == ProviderSwitchOutcomeState::Pending)
            {
                continue;
            }
            let fence = ProviderSwitchFence {
                switch_id: record.switch_id.clone(),
                session_id: id.to_owned(),
                runner: identity,
                attachment,
                lifecycle_generation: record.authorized_session_lifecycle_generation,
            };
            restored = record.candidate_prompt;
            lock_recover(&self.provider_switch_launches).insert(
                id.to_owned(),
                ProviderSwitchLaunch {
                    epoch: lease.epoch(),
                    switch_id: record.switch_id,
                    lifecycle_generation: record.authorized_session_lifecycle_generation,
                    fence: Some(fence),
                    restored_candidate: restored.as_ref().map(|candidate| candidate.request_id),
                    start_stop_version: None,
                    retiring_failed_start: false,
                },
            );
        }
        Ok(restored)
    }

    /// The switch request owns the startup disposition, even while it retires
    /// its failed target. The exact capture must precede any managed Stop.
    pub fn capture_failed_switch_retirement(
        &self,
        lease: &Lease,
    ) -> Option<super::RetirementTarget> {
        let target = self.capture_owned_retirement(lease)?;
        if let Some(launch) = lock_recover(&self.provider_switch_launches)
            .get_mut(lease.session_id())
            .filter(|launch| launch.epoch == lease.epoch())
        {
            launch.retiring_failed_start = true;
        }
        Some(target)
    }

    pub(super) fn interrupt_retired_provider_worker(&self, lease: &Lease) {
        let id = lease.session_id();
        if lease.retiring_for_switch() {
            return;
        }
        let retirement = lock_recover(&self.provider_switch_launches)
            .get(id)
            .filter(|launch| launch.epoch == lease.epoch())
            .and_then(|launch| {
                Some((
                    launch.fence.clone()?,
                    launch
                        .start_stop_version
                        .filter(|_| launch.retiring_failed_start),
                ))
            });
        let Some((fence, failed_start_stop_version)) = retirement else {
            return;
        };
        if failed_start_stop_version.is_some_and(|version| {
            version == self.launch_cancelling_stops(id)
                && !worker_registry::stop_intent(id).is_ok_and(|intent| intent.is_some())
        }) {
            // Managed cleanup is not an interruption. Only a separate Stop can
            // preempt the request's later Refuse/Fail after its exact retirement.
            return;
        }
        let sink = std::sync::Arc::clone(&self.sink);
        let life = super::sequence_slot(&self.next_seqs, id).life;
        let id = id.to_owned();
        // The retiring drain is already joined. Preserve writer order without holding
        // up the reconciler on the receipt.
        drop(tokio::task::spawn_blocking(move || {
            let command = ProviderSwitchCommand::Interrupt {
                fence,
                reason: ProviderSwitchReason::SessionStopped,
            };
            if let Err(error) = sink.provider_switch_command(&id, life, command).wait() {
                tracing::warn!(target: "acp.supervisor", session = %id, %error, "provider switch interruption was not stored");
            }
        }));
    }

    /// Settle orphaned admissions before the first reconnect. Live, exact runners
    /// keep their pending status until attachment confirms request correlation.
    pub async fn recover_provider_switches(
        &self,
        rows: &[crate::session::Instance],
    ) -> anyhow::Result<()> {
        for record in self.provider_switch_records().await? {
            if rows.iter().any(|row| {
                row.id == record.session_id
                    && row.source_profile == record.source_profile
                    && row.staged_sandbox_switch.as_ref().is_some_and(|stage| {
                        stage.phase == crate::acp::establishment::SandboxSwitchPhase::Refused
                            && stage.provider_switch_id.as_deref()
                                == Some(record.switch_id.as_str())
                    })
            }) {
                continue;
            }
            if record.state.is_terminal() {
                continue;
            }
            let session_id = record.session_id.clone();
            let worker =
                tokio::task::spawn_blocking(move || worker_registry::load(&session_id)).await??;
            let live = worker
                .as_ref()
                .filter(|worker| worker_registry::is_record_live(worker));
            if record.state == ProviderSwitchOutcomeState::Pending
                && live.is_some_and(|worker| {
                    record
                        .bound_runner
                        .as_ref()
                        .is_some_and(|runner| runner.matches(RunnerIdentity::from_record(worker)))
                        && worker.stored_acp_session_id == record.assigned_native_session_id
                        && rows.iter().any(|row| {
                            row.id == record.session_id
                                && row.source_profile == record.source_profile
                                && row.lifecycle_generation
                                    == record.authorized_session_lifecycle_generation
                                && row.agent_provider.as_deref()
                                    == Some(record.target_provider.as_str())
                                && row.acp_session_id == record.assigned_native_session_id
                        })
                })
            {
                continue;
            }
            self.provider_switch_command(ProviderSwitchCommand::Recover {
                session_id: record.session_id,
                switch_id: record.switch_id,
                runner: None,
                attachment: self.provider_attachment(0),
                native_session_id: None,
                lifecycle_generation: None,
                evidence_available: false,
            })
            .await?;
        }
        Ok(())
    }
}

fn provider_store_error(session: &str, error: anyhow::Error) -> SupervisorError {
    tracing::warn!(target: "acp.supervisor", session, %error, "persisting provider switch outcome failed");
    SupervisorError::EventStoreUnavailable(session.to_owned())
}
