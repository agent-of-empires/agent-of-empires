//! Recovery of the daemon's exact sandbox-switch custody record.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{ensure, Context};
use tokio::sync::oneshot;

use crate::acp::establishment::{
    EstablishmentTarget, NativeEstablishmentReceipt, SandboxSwitchPhase, StagedSandboxLaunch,
    StagedSandboxSwitch,
};
use crate::acp::event_store::EstablishmentSeal;
use crate::acp::provider_switch::{
    ProviderSwitchCommand, ProviderSwitchOutcomeState, ProviderSwitchReason,
};
use crate::acp::runner_lifecycle::{
    PrimeOwnership, ProcessControl, SystemProcessControl, WorkerPhase,
};
use crate::acp::state::NativeBindingState;
use crate::containers::SandboxSwitchGuest;
use crate::process::worker_registry;
use crate::server::acp_sandbox::LaunchExclusion;
use crate::server::session_store::NativeSessionStore;
use crate::server::AppState;
use crate::session::{Instance, SessionStore};

/// Cleanup debt after commit is compatible with ordinary attachment only when
/// the row already contains the complete committed pair. Legacy labels supply
/// no authority to adopt a potentially mixed conversation and sandbox.
pub(super) fn blocks_resume(row: &Instance) -> bool {
    match row.staged_sandbox_switch.as_deref() {
        Some(stage) => !stage.matches_saved_pair(row),
        None => row.unsaved_container.is_some(),
    }
}

/// A busy row retains its switch guard in a tracked task, not in the serial
/// maintenance pass. In particular a metadata publication waiting for another
/// profile's writer cannot prevent the next session from being reconciled.
pub(crate) async fn recover_staged_sandbox_switches(state: &Arc<AppState>) {
    schedule_recovery(state, false).await;
}

/// Give try-lock recovery a bounded head start before the generic ledger replay.
/// If a task still holds custody at the deadline, startup may proceed: the
/// unsettled row fences attachment and generic Recover skips its Refused debt.
pub(crate) async fn recover_startup_sandbox_switches(state: &Arc<AppState>) {
    let completions = schedule_recovery(state, true).await;
    _ = tokio::time::timeout(
        Duration::from_secs(2),
        futures_util::future::join_all(completions),
    )
    .await;
}

async fn schedule_recovery(
    state: &Arc<AppState>,
    report_completion: bool,
) -> Vec<oneshot::Receiver<()>> {
    if state.read_only {
        return Vec::new();
    }
    let candidates: Vec<_> = state
        .instances
        .read()
        .await
        .iter()
        .filter(|row| row.staged_sandbox_switch.is_some())
        .cloned()
        .map(|mut row| {
            if let Some(info) = &mut row.sandbox_info {
                info.before_start_env.clear();
            }
            row
        })
        .collect();
    let mut completions = Vec::new();
    for expected in candidates {
        let Some(switch) = state.acp_supervisor.try_begin_switch_recovery(&expected.id) else {
            continue;
        };
        let settled = report_completion.then(|| {
            let (done, completion) = oneshot::channel();
            completions.push(completion);
            done
        });
        let state = Arc::clone(state);
        let work = state.runtime.work.clone();
        work.spawn("acp.sandbox_switch_recovery", async move {
            let Some(exclusion) = LaunchExclusion::try_acquire(state.clone(), &expected.id).await
            else {
                return;
            };
            let id = expected.id.clone();
            let result = tokio::task::spawn_blocking(move || {
                let (_switch, _exclusion) = (switch, exclusion);
                let store = NativeSessionStore::open(
                    state.clone(),
                    &expected.source_profile,
                    Some(expected.id.clone()),
                )?;
                recover_one(&state, &store, &expected)
            })
            .await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::debug!(target: "acp.supervisor", session = %id, %error,
                    "sandbox switch recovery retained its exact custody record"),
                Err(error) => tracing::warn!(target: "acp.supervisor", session = %id, %error,
                    "sandbox switch recovery task failed"),
            }
            if let Some(done) = settled {
                _ = done.send(());
            }
        });
    }
    completions
}

fn current_row(store: &NativeSessionStore, expected: &Instance) -> anyhow::Result<Instance> {
    let row = store
        .load()?
        .into_iter()
        .find(|row| row.id == expected.id)
        .ok_or(crate::session::SessionGone)?;
    ensure_current_custody(&row, expected)?;
    Ok(row)
}

fn ensure_current_custody(row: &Instance, expected: &Instance) -> anyhow::Result<()> {
    ensure!(
        row.id == expected.id
            && row.created_at == expected.created_at
            && row.source_profile == expected.source_profile
            && row.lifecycle_generation == expected.lifecycle_generation
            && row.runtime == expected.runtime
            && row.staged_sandbox_switch == expected.staged_sandbox_switch
            && row.sandbox_pin == expected.sandbox_pin
            && row.sandbox_info == expected.sandbox_info
            && row.unsaved_container == expected.unsaved_container
            && row.acp_establishment == expected.acp_establishment
            && NativeBindingState::capture(row) == NativeBindingState::capture(expected)
            && row.agent_model == expected.agent_model
            && row.acp_mode_id == expected.acp_mode_id
            && row.acp_effort == expected.acp_effort
            && row.acp_load_session_capable == expected.acp_load_session_capable
            && row.terminal_rebind_pending == expected.terminal_rebind_pending,
        "sandbox switch custody changed before recovery"
    );
    Ok(())
}

fn original_receipt(
    state: &AppState,
    row: &Instance,
    stage: &StagedSandboxSwitch,
) -> anyhow::Result<(NativeEstablishmentReceipt, EstablishmentSeal)> {
    let (receipt, seal) = state
        .acp_event_store
        .sealed_sandbox_switch_receipt(&row.id)?;
    ensure!(
        receipt.attempt.as_ref() == stage.attempt.as_ref()
            && receipt.attempt.producer.is_some()
            && stage.owns_launch(receipt.owner)
            && receipt.same_store(
                stage
                    .target()?
                    .launch
                    .as_ref()
                    .and_then(|launch| launch.store.as_ref())
            ),
        "sandbox switch has no matching original success seal"
    );
    Ok((receipt, seal))
}

fn recover_one(
    state: &Arc<AppState>,
    store: &NativeSessionStore,
    expected: &Instance,
) -> anyhow::Result<()> {
    let Some(_lifecycle) = store
        .storage()
        .try_acquire_instance_lifecycle_lock(&expected.id)?
    else {
        return Ok(());
    };
    let Some(registry) = worker_registry::try_registry_lock(&expected.id)? else {
        return Ok(());
    };
    let mut row = current_row(store, expected)?;
    let mut stage = row
        .staged_sandbox_switch
        .as_deref()
        .expect("selected custody")
        .clone();
    anyhow::ensure!(
        stage
            .attempt
            .matches_physical_source(&row, store.storage())?,
        "sandbox switch belongs to another physical session"
    );
    let record = registry.record()?;
    match stage.phase {
        SandboxSwitchPhase::Preparing | SandboxSwitchPhase::Staged => {
            if let Some(unissued) = row.unissued_acp_switch().cloned() {
                ensure!(
                    stage.attempt.same_source(&unissued)
                        && stage.attempt.destination == unissued.destination
                        && unissued.matches_pending(&row, store.storage())?
                        && row.sandbox_pin == stage.prior_pin
                        && row.unsaved_container.as_deref() == Some(stage.label.as_str()),
                    "unissued sandbox switch changed"
                );
                switching_runner_absent(state, &row, &stage, record.as_ref())?;
                // Restoring the selection and recording rollback debt precedes
                // every destructive effect, even when the guest is only partial.
                store.commit_unissued_selection(&mut |rows, _| {
                    let current = rows
                        .iter_mut()
                        .find(|current| current.id == row.id)
                        .ok_or(crate::session::SessionGone)?;
                    ensure_current_custody(current, &row)?;
                    anyhow::ensure!(
                        current.restore_unissued_acp_switch(store.storage(), &unissued)?,
                        "sandbox switch is no longer unissued"
                    );
                    Ok(())
                })?;
                row = store
                    .load()?
                    .into_iter()
                    .find(|current| current.id == row.id)
                    .ok_or(crate::session::SessionGone)?;
                stage = row
                    .staged_sandbox_switch
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("rollback custody is missing"))?
                    .clone();
            } else {
                // An original, persisted success seal is the only redo input.
                // Never attach provisionally, reconstruct a reply or issue an RPC.
                ensure!(
                    stage.phase == SandboxSwitchPhase::Staged
                        && stage.pending_matches(&row, store.storage(), &stage.attempt)?
                        && registry.stop()?.is_none()
                        && state.acp_supervisor.worker_owner(&row.id).1 == WorkerPhase::Absent
                        && row.status != crate::session::Status::Stopped,
                    "stopped, active or superseded establishment remains with its original owner"
                );
                let (receipt, seal) = original_receipt(state, &row, &stage)?;
                ensure!(
                    stage.matches_dispatch_owner(&row, receipt.owner),
                    "sealed sandbox switch no longer owns its original dispatch"
                );
                if let Some(original) = &record {
                    ensure!(
                        launch_owns_record(
                            stage.target()?.launch.as_ref().expect("sealed launch"),
                            original
                        ) && original.session_id == row.id
                            && original.source_profile.as_deref()
                                == Some(store.storage().profile()),
                        "sealed sandbox switch no longer owns its original runner"
                    );
                }
                let live_birth = crate::process::process_birth_identity(receipt.owner.pid)?
                    .as_ref()
                    .map(crate::process::process_birth_fingerprint);
                if live_birth == receipt.owner.birth_fingerprint {
                    ensure!(
                        record.is_some(),
                        "live original runner has no registered custody"
                    );
                } else {
                    switching_runner_absent(state, &row, &stage, record.as_ref())?;
                }
                stage.verify_target()?;
                store.commit_metadata_checkpoint(&mut |rows, _| {
                    let current = rows
                        .iter_mut()
                        .find(|current| current.id == row.id)
                        .ok_or(crate::session::SessionGone)?;
                    ensure_current_custody(current, &row)?;
                    ensure!(
                        stage.matches_dispatch_owner(current, receipt.owner)
                            && stage.pending_matches(current, store.storage(), &stage.attempt)?
                            && registry.stop()?.is_none()
                            && current.status != crate::session::Status::Stopped
                            && state.acp_supervisor.worker_owner(&row.id).1 == WorkerPhase::Absent,
                        "sandbox switch was stopped or superseded"
                    );
                    current.commit_acp_establishment(
                        store.storage(),
                        &receipt,
                        &seal,
                        stage.attempt.context,
                    )?;
                    Ok(())
                })?;
                // No readiness is granted here. Normal attach still certifies
                // the Applied owner and its actual native store on the new pin.
                state.acp_supervisor.request_respawn(&row.id);
                return Ok(());
            }
        }
        SandboxSwitchPhase::Committed
        | SandboxSwitchPhase::Restored
        | SandboxSwitchPhase::Refused => {}
    }
    match stage.phase {
        SandboxSwitchPhase::Committed => {
            ensure!(
                stage.matches_saved_pair(&row),
                "sandbox switch has no complete saved pair"
            );
            let (receipt, _) = original_receipt(state, &row, &stage)?;
            receipt.current_applied_postimage(&row, store.storage(), &receipt.owner)?;
            stage.verify_target()?;
            // A successor's unexplained registry ownership is not permission
            // to retire a guest selected by an older transaction.
            if let Some(record) = &record {
                ensure!(
                    record.session_id == row.id
                        && record.source_profile.as_deref() == Some(store.storage().profile())
                        && launch_owns_record(
                            stage.target()?.launch.as_ref().expect("sealed launch"),
                            record
                        ),
                    "another runner owns sandbox settlement"
                );
            } else {
                anyhow::ensure!(
                    state.acp_supervisor.worker_owner(&row.id).0.is_none(),
                    "unregistered worker retains sandbox settlement"
                );
            }
            if let Some(old) = &stage.predecessor {
                let parked = format!(
                    "old-{}",
                    crate::containers::DockerContainer::generate_name(&row.id)
                );
                ensure!(
                    !old.same_guest(&stage.target()?.guest)
                        && stage
                            .runtime
                            .inspect(&old.id)?
                            .is_none_or(|current| current.name == parked)
                        && stage.runtime.stopped_or_absent(old)?,
                    "sandbox predecessor is not proved stopped and parked"
                );
                current_row(store, &row)?;
                stage.verify_target()?;
                stage.runtime.remove_stopped_exact(old)?;
            }
            clear_debt(store, &row, &stage)?;
        }
        SandboxSwitchPhase::Restored | SandboxSwitchPhase::Refused => {
            ensure!(
                restored_pair(&row, &stage),
                "sandbox switch source is not durably restored"
            );
            if stage.phase == SandboxSwitchPhase::Refused {
                replay_refusal(state, store, &row, &stage)?;
                // Keep Refused until physical settlement also completes. A
                // crash after the ledger ACK simply repeats the idempotent ACK.
            }
            switching_runner_absent(state, &row, &stage, record.as_ref())?;
            restore_guests(store, &row, &stage)?;
            clear_debt(store, &row, &stage)?;
            if registry.stop()?.is_none() && row.status != crate::session::Status::Stopped {
                state.acp_supervisor.request_respawn(&row.id);
            }
        }
        SandboxSwitchPhase::Preparing | SandboxSwitchPhase::Staged => {
            unreachable!("pending handled above")
        }
    }
    Ok(())
}

fn switching_runner_absent(
    state: &AppState,
    row: &Instance,
    stage: &StagedSandboxSwitch,
    record: Option<&worker_registry::WorkerRecord>,
) -> anyhow::Result<()> {
    ensure!(
        state.acp_supervisor.worker_owner(&row.id).1 == WorkerPhase::Absent,
        "switching worker still owns its lease"
    );
    let control = SystemProcessControl::default();
    if let Some(launch) = stage
        .target
        .as_ref()
        .and_then(|target| target.launch.as_ref())
    {
        ensure!(
            launch.owner.birth_fingerprint.is_some()
                && !control.is_alive(launch.owner)
                && crate::process::systemd::scope_stopped(&row.id, &launch.scope)?,
            "switching native execution absence is unconfirmed"
        );
        ensure_prime_stopped(&launch.prime)?;
        if let Some(record) = record {
            ensure!(
                record.session_id == row.id
                    && record.source_profile.as_deref() == Some(row.source_profile.as_str())
                    && launch_owns_record(launch, record),
                "another runner owns this session"
            );
        }
        return Ok(());
    }
    if let Some(record) = record {
        ensure!(
            record.session_id == row.id
                && record.source_profile.as_deref() == Some(row.source_profile.as_str()),
            "runner termination belongs to another session or profile"
        );
        let owner = crate::acp::runner_lifecycle::RunnerIdentity::from_record(record);
        anyhow::ensure!(
            owner.birth_fingerprint.is_some()
                && !control.is_alive(owner)
                && crate::process::systemd::scope_stopped(&row.id, &record.scope)?,
            "native execution absence is unconfirmed"
        );
        match &record.prime_runtime {
            Some(prime) => prime.verify_stopped()?,
            None => ensure!(
                record.agent_key != "prime-agent",
                "Prime termination ownership is unresolved"
            ),
        }
    }
    Ok(())
}

fn launch_owns_record(
    launch: &StagedSandboxLaunch,
    record: &worker_registry::WorkerRecord,
) -> bool {
    launch.owner.owns_record(record)
        && launch.scope == record.scope
        && match (&launch.prime, &record.prime_runtime) {
            (PrimeOwnership::NotPrime, None) => record.agent_key != "prime-agent",
            (PrimeOwnership::Owned { runtime }, Some(saved)) => runtime.as_ref() == saved,
            _ => false,
        }
}

fn ensure_prime_stopped(prime: &PrimeOwnership) -> anyhow::Result<()> {
    match prime {
        PrimeOwnership::NotPrime => Ok(()),
        PrimeOwnership::Owned { runtime } => runtime.verify_stopped(),
        PrimeOwnership::Unresolved => {
            anyhow::bail!("native runner termination ownership is unresolved")
        }
    }
}

fn restored_pair(row: &Instance, stage: &StagedSandboxSwitch) -> bool {
    row.matches_restored_acp_establishment(&stage.attempt)
        && row.sandbox_pin == stage.prior_pin
        && row.unsaved_container.as_deref() == Some(stage.label.as_str())
}

fn replay_refusal(
    state: &AppState,
    store: &NativeSessionStore,
    row: &Instance,
    stage: &StagedSandboxSwitch,
) -> anyhow::Result<()> {
    let switch_id = stage
        .provider_switch_id
        .as_ref()
        .context("refusal has no provider switch id")?;
    let EstablishmentTarget::Load {
        session_id: native_id,
        ..
    } = &stage.attempt.target
    else {
        anyhow::bail!("only a provider Load can record an establishment refusal");
    };
    let ledger = state
        .acp_event_store
        .provider_switch_record(&row.id, switch_id)?
        .context("matching provider switch outcome is unavailable")?;
    ensure!(
        stage.attempt.is_provider_switch()
            && ledger.source_profile == store.storage().profile()
            && ledger.authorized_session_lifecycle_generation == stage.attempt.generation
            && ledger.previous_native_session_id.as_ref() == Some(native_id)
            && stage.attempt.destination.agent_provider.as_ref() == Some(&ledger.target_provider)
            && !ledger.committed,
        "refusal does not match the provider switch admission"
    );
    if ledger.state == ProviderSwitchOutcomeState::Refused
        && ledger.reason == Some(ProviderSwitchReason::LoadRefused)
    {
        return Ok(()); // Already acknowledged before this recovery pass.
    }
    ensure!(
        ledger.state == ProviderSwitchOutcomeState::Switching,
        "provider switch has a different terminal outcome"
    );
    // Use the ordinary serialized ledger transition, never a new outcome or a
    // recovery-driven validation. After an ambiguous reply, the next pass reads
    // the existing terminal record before repeating the command.
    let outcome = tokio::runtime::Handle::current().block_on(
        state
            .acp_supervisor
            .provider_switch_command(ProviderSwitchCommand::Refuse {
                session_id: row.id.clone(),
                switch_id: switch_id.clone(),
            }),
    )?;
    ensure!(
        outcome.is_some_and(
            |outcome| outcome.state == ProviderSwitchOutcomeState::Refused
                && outcome.reason == Some(ProviderSwitchReason::LoadRefused)
        ),
        "provider switch refusal has not been acknowledged"
    );
    ensure!(
        restored_pair(&current_row(store, row)?, stage),
        "restored source changed during refusal replay"
    );
    Ok(())
}

fn restore_guests(
    store: &NativeSessionStore,
    row: &Instance,
    stage: &StagedSandboxSwitch,
) -> anyhow::Result<()> {
    let usual = crate::containers::DockerContainer::generate_name(&row.id);
    let current = stage.runtime.inspect(&usual)?;
    let predecessor = stage
        .predecessor
        .as_ref()
        .map(|old| stage.runtime.inspect(&old.id))
        .transpose()?
        .flatten();
    let target = stage
        .target
        .as_ref()
        .map(|target| stage.runtime.inspect(&target.guest.id))
        .transpose()?
        .flatten();
    let removal = rollback_removal(
        stage,
        &usual,
        current.as_ref(),
        predecessor.as_ref(),
        target.as_ref(),
    )?;
    if let Some(old) = &stage.predecessor {
        // Prove restoration is possible before discarding the only other guest.
        if removal.is_some()
            || predecessor
                .as_ref()
                .is_some_and(|guest| guest.name != usual)
        {
            ensure!(
                stage.runtime.stopped_or_absent(old)?,
                "the sandbox predecessor is not proved stopped; both guests were kept"
            );
        }
    }
    current_row(store, row)?;
    if let Some(guest) = removal {
        stage.runtime.remove_exact(guest)?;
    }
    if let Some(old) = &stage.predecessor {
        current_row(store, row)?;
        stage.runtime.rename_back(old, &usual)?;
    } else {
        ensure!(
            stage.runtime.inspect(&usual)?.is_none(),
            "an unowned sandbox occupies the restored session's name"
        );
    }
    Ok(())
}

fn rollback_removal<'a>(
    stage: &StagedSandboxSwitch,
    usual: &str,
    current: Option<&'a SandboxSwitchGuest>,
    predecessor: Option<&SandboxSwitchGuest>,
    target: Option<&'a SandboxSwitchGuest>,
) -> anyhow::Result<Option<&'a SandboxSwitchGuest>> {
    if let Some(old) = &stage.predecessor {
        ensure_restorable_predecessor(old, predecessor, usual)?;
    }
    let removal = if let Some(staged) = &stage.target {
        if let Some(observed) = target {
            ensure!(
                staged.guest.same_guest(observed),
                "the staged sandbox guest changed; it was kept"
            );
        }
        target
    } else {
        current
    }
    .filter(|guest| {
        !stage
            .predecessor
            .as_ref()
            .is_some_and(|old| old.same_guest(guest))
    });
    if let Some(guest) = removal {
        ensure!(
            guest.name == usual && guest.switch_label.as_deref() == Some(stage.label.as_str()),
            "the staged guest moved or is not owned by this switch; it was kept"
        );
    }
    ensure!(
        current.is_none_or(|guest| {
            stage
                .predecessor
                .as_ref()
                .is_some_and(|old| old.same_guest(guest))
                || removal.is_some_and(|target| target.same_guest(guest))
        }),
        "an unowned sandbox occupies the restored session's name; all guests were kept"
    );
    Ok(removal)
}

fn ensure_restorable_predecessor(
    expected: &SandboxSwitchGuest,
    observed: Option<&SandboxSwitchGuest>,
    usual: &str,
) -> anyhow::Result<()> {
    let observed =
        observed.context("the sandbox predecessor is absent; the staged guest was kept")?;
    ensure!(
        expected.same_guest(observed)
            && (observed.name == usual || observed.name == format!("old-{usual}")),
        "the sandbox predecessor changed or moved; both guests were kept"
    );
    Ok(())
}

fn clear_debt(
    store: &NativeSessionStore,
    expected: &Instance,
    stage: &StagedSandboxSwitch,
) -> anyhow::Result<()> {
    store.commit_metadata_checkpoint(&mut |rows, _| {
        let row = rows
            .iter_mut()
            .find(|row| row.id == expected.id)
            .ok_or(crate::session::SessionGone)?;
        ensure_current_custody(row, expected)?;
        if stage.phase == SandboxSwitchPhase::Committed {
            ensure!(
                stage.matches_saved_pair(row),
                "saved sandbox pair changed before settlement"
            );
        } else {
            ensure!(
                restored_pair(row, stage),
                "restored sandbox pair changed before settlement"
            );
            row.unsaved_container = None;
        }
        row.staged_sandbox_switch = None;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_refuses_a_changed_native_selection_or_custody() {
        let mut expected = Instance::new("recover-switch", "/project");
        expected.source_profile = "default".into();
        expected.unsaved_container = Some("original-switch".into());
        ensure_current_custody(&expected, &expected).unwrap();
        let changes: [fn(&mut Instance); 5] = [
            |row| row.lifecycle_generation += 1,
            |row| row.source_profile = "another-profile".into(),
            |row| row.unsaved_container = Some("successor-switch".into()),
            |row| row.agent_provider = Some("successor-provider".into()),
            |row| row.acp_session_id = Some("successor-conversation".into()),
        ];
        for change in changes {
            let mut successor = expected.clone();
            change(&mut successor);
            assert!(ensure_current_custody(&successor, &expected).is_err());
        }
    }

    #[test]
    fn rollback_keeps_the_staged_guest_when_its_predecessor_cannot_be_restored() {
        let old: SandboxSwitchGuest = serde_json::from_value(serde_json::json!({
            "name": "usual", "id": "a".repeat(64), "switch_label": null,
            "engine": { "Docker": { "id": "original-engine" } },
            "apple_route": null, "incarnation": null,
        }))
        .unwrap();
        assert!(ensure_restorable_predecessor(&old, None, "usual").is_err());
        let mut parked = old.clone();
        parked.name = "old-usual".into();
        ensure_restorable_predecessor(&old, Some(&parked), "usual").unwrap();
        ensure_restorable_predecessor(&old, Some(&old), "usual").unwrap();
        for change in [("usual", "b".repeat(64)), ("moved-usual", old.id.clone())] {
            let mut changed = old.clone();
            changed.name = change.0.into();
            changed.id = change.1;
            assert!(ensure_restorable_predecessor(&old, Some(&changed), "usual").is_err());
        }
    }
}
