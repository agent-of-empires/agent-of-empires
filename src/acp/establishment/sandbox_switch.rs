//! Daemon-owned custody of a sandbox staged for one ACP establishment.

use super::{
    AcpEstablishment, EstablishmentAttempt, EstablishmentRefusal, NativeEstablishmentReceipt,
};
use crate::acp::runner_lifecycle::RunnerIdentity;
use crate::containers::{SandboxSwitchGuest, SandboxSwitchRuntime};
use crate::session::{ExecutionBinding, Instance, SandboxInfo, SandboxPin, Storage};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagedSandboxSwitch {
    pub attempt: Box<EstablishmentAttempt>,
    pub label: String,
    pub runtime: SandboxSwitchRuntime,
    pub prior_pin: Option<SandboxPin>,
    pub predecessor: Option<SandboxSwitchGuest>,
    pub target: Option<StagedSandboxTarget>,
    pub provider_switch_id: Option<String>,
    pub phase: SandboxSwitchPhase,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagedSandboxTarget {
    pub guest: SandboxSwitchGuest,
    pub info: SandboxInfo,
    pub pin: SandboxPin,
    pub launch: Option<StagedSandboxLaunch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StagedSandboxLaunch {
    pub owner: RunnerIdentity,
    pub store: Option<ExecutionBinding>,
    pub scope: crate::process::worker_registry::ScopeOwnership,
    pub prime: crate::acp::runner_lifecycle::PrimeOwnership,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxSwitchPhase {
    Preparing,
    Staged,
    Committed,
    Restored,
    Refused,
}

impl StagedSandboxSwitch {
    pub fn bind_launch(
        row: &mut Instance,
        storage: &Storage,
        exact: &EstablishmentAttempt,
        owner: RunnerIdentity,
        store: Option<ExecutionBinding>,
        scope: crate::process::worker_registry::ScopeOwnership,
        prime: crate::acp::runner_lifecycle::PrimeOwnership,
    ) -> anyhow::Result<()> {
        let Some(stage) = row.staged_sandbox_switch.as_ref() else {
            return Ok(());
        };
        anyhow::ensure!(
            stage.phase == SandboxSwitchPhase::Staged
                && stage.pending_matches(row, storage, exact)?
                && owner.birth_fingerprint.is_some(),
            EstablishmentRefusal::Unconfirmed
        );
        stage.verify_target()?;
        stage.runtime.require_running(&stage.target()?.guest)?;
        let launch = StagedSandboxLaunch {
            owner,
            store,
            scope,
            prime,
        };
        anyhow::ensure!(
            stage
                .target()?
                .launch
                .as_ref()
                .is_none_or(|current| current == &launch),
            EstablishmentRefusal::Superseded
        );
        row.staged_sandbox_switch
            .as_mut()
            .expect("checked stage")
            .target
            .as_mut()
            .expect("checked target")
            .launch = Some(launch);
        Ok(())
    }

    pub fn check_dispatch(
        &self,
        row: &Instance,
        storage: &Storage,
        exact: &EstablishmentAttempt,
        owner: Option<RunnerIdentity>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.phase == SandboxSwitchPhase::Staged
                && self.pending_matches(row, storage, exact)?
                && owner.is_some_and(|owner| self.owns_launch(owner)),
            EstablishmentRefusal::Unconfirmed
        );
        self.verify_target()?;
        self.runtime.require_running(&self.target()?.guest)
    }

    pub fn blocks_lifecycle(&self) -> bool {
        self.phase != SandboxSwitchPhase::Committed
    }

    pub fn pending_matches(
        &self,
        row: &Instance,
        storage: &Storage,
        exact: &EstablishmentAttempt,
    ) -> anyhow::Result<bool> {
        Ok(self.attempt.as_ref() == exact
            && exact.matches_pending(row, storage)?
            && self.prior_pin == row.sandbox_pin
            && row.unsaved_container.as_deref() == Some(&self.label)
            && matches!(
                self.phase,
                SandboxSwitchPhase::Preparing | SandboxSwitchPhase::Staged
            ))
    }

    pub fn target(&self) -> anyhow::Result<&StagedSandboxTarget> {
        self.target
            .as_ref()
            .ok_or_else(|| EstablishmentRefusal::Unconfirmed.into())
    }

    pub fn owns_launch(&self, owner: RunnerIdentity) -> bool {
        owner.birth_fingerprint.is_some()
            && self
                .target
                .as_ref()
                .and_then(|target| target.launch.as_ref())
                .is_some_and(|launch| launch.owner == owner)
    }

    pub fn verify_target(&self) -> anyhow::Result<()> {
        let target = self.target()?;
        anyhow::ensure!(
            self.runtime
                .inspect(&target.guest.name)?
                .is_some_and(|guest| guest.same_guest(&target.guest)),
            EstablishmentRefusal::Unconfirmed
        );
        Ok(())
    }

    pub fn matches_dispatch_owner(&self, row: &Instance, owner: RunnerIdentity) -> bool {
        match row.acp_establishment.as_ref() {
            Some(AcpEstablishment::Pending {
                dispatch: Some(super::EstablishmentDispatch::MayHaveIssuedBy(issued)),
                ..
            }) => *issued == owner,
            Some(AcpEstablishment::Pending {
                dispatch: Some(super::EstablishmentDispatch::MayHaveIssued),
                ..
            }) => matches!(self.attempt.target, super::EstablishmentTarget::New),
            _ => false,
        }
    }

    pub(super) fn ready_for_receipt(
        &self,
        row: &Instance,
        storage: &Storage,
        receipt: &NativeEstablishmentReceipt,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.phase == SandboxSwitchPhase::Staged
                && self.attempt.as_ref() == receipt.attempt.as_ref()
                && receipt.attempt.matches_pending_source(row, storage)?
                && self.prior_pin == row.sandbox_pin
                && row.unsaved_container.as_deref() == Some(&self.label)
                && self.owns_launch(receipt.owner)
                && self
                    .target()?
                    .launch
                    .as_ref()
                    .is_some_and(|launch| receipt.same_store(launch.store.as_ref()))
                && self.matches_dispatch_owner(row, receipt.owner),
            EstablishmentRefusal::Unconfirmed
        );
        Ok(())
    }

    pub fn matches_saved_pair(&self, row: &Instance) -> bool {
        self.phase == SandboxSwitchPhase::Committed
            && row.unsaved_container.is_none()
            && row.acp_establishment
                == Some(AcpEstablishment::Applied {
                    attempt_id: self.attempt.id,
                })
            && self.target.as_ref().is_some_and(|target| {
                row.sandbox_pin.as_ref() == Some(&target.pin)
                    && row.sandbox_info.as_ref() == Some(&target.info)
            })
    }

    pub fn has_replaced_guest(&self) -> bool {
        self.predecessor.as_ref().is_some_and(|old| {
            self.target
                .as_ref()
                .is_some_and(|target| !old.same_guest(&target.guest))
        })
    }
}
