use aoe_daemon_client::{ApiErrorCode, SandboxCleanup, SandboxCleanupStatus};
use serde::{Deserialize, Serialize};

use super::{Instance, SandboxPin, Status};

/// Cleanup authority captured during Stop. Only the safe projection leaves the daemon.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCleanupRecord {
    attempt_id: String,
    stopped_generation: u64,
    profile: String,
    project_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pin: Option<SandboxPin>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    manual_recovery: bool,
}

impl std::fmt::Debug for SandboxCleanupRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxCleanupRecord")
            .field("attempt_id", &self.attempt_id)
            .field("stopped_generation", &self.stopped_generation)
            .finish_non_exhaustive()
    }
}

impl SandboxCleanupRecord {
    /// Call on the durable stopped row before dispatching its sandbox cleanup.
    pub fn for_stop(row: &Instance) -> Self {
        Self {
            attempt_id: uuid::Uuid::new_v4().to_string(),
            stopped_generation: row.lifecycle_generation,
            profile: row.source_profile.clone(),
            project_path: row.project_path.clone(),
            pin: Self::stop_pin(row).cloned(),
            manual_recovery: false,
        }
    }

    fn stop_pin(row: &Instance) -> Option<&SandboxPin> {
        let sandbox = row.sandbox_info.as_ref()?;
        let pin = row.sandbox_pin.as_ref()?;
        (sandbox.enabled
            && row.status == Status::Stopped
            && !row.source_profile.is_empty()
            && row.unsaved_container.is_none()
            && sandbox.container_id.as_deref() == Some(pin.container_id.as_str())
            && pin.supports_cleanup_retry())
        .then_some(pin)
    }

    pub fn attempt_id(&self) -> &str {
        &self.attempt_id
    }

    pub fn require_manual_recovery(&mut self) {
        self.manual_recovery = true;
    }

    /// Whether a request still names this stopped generation (even if it needs manual recovery).
    pub fn matches_request(&self, row: &Instance, attempt_id: &str) -> bool {
        !row.is_trashed()
            && self.stopped_generation == row.lifecycle_generation
            && self.attempt_id == attempt_id
    }

    /// Check the current durable row under lifecycle exclusion before using this pin.
    pub fn retry_pin(&self, row: &Instance) -> Option<&SandboxPin> {
        if row.is_trashed() {
            return None;
        }
        self.bound_pin(row, row.lifecycle_generation)
    }

    fn bound_pin(&self, row: &Instance, generation: u64) -> Option<&SandboxPin> {
        if self.manual_recovery
            || generation != self.stopped_generation
            || row.source_profile != self.profile
            || row.project_path != self.project_path
        {
            return None;
        }
        self.pin
            .as_ref()
            .filter(|pin| Some(*pin) == Self::stop_pin(row))
    }

    // Trash and Restore may carry exact cleanup authority, but they never carry a client's
    // permission to retry against the old generation. Keep the saved path and pin unchanged.
    pub(super) fn carry_through_trash_transition(row: &mut Instance, generation: u64) {
        if row
            .sandbox_cleanup
            .as_ref()
            .and_then(|record| record.bound_pin(row, row.lifecycle_generation))
            .is_none()
        {
            return;
        }
        if let Some(record) = row.sandbox_cleanup.as_mut() {
            record.stopped_generation = generation;
            record.attempt_id = uuid::Uuid::new_v4().to_string();
        }
    }

    /// Run under the lifecycle lock before changing the archive flag. Archive has
    /// reserved a new generation; Unarchive keeps the current one. Neither may
    /// mint retry authority from a row that was not already exactly bound.
    pub fn carry_through_archive_change(row: &mut Instance, previous_generation: u64) {
        let can_carry = row
            .sandbox_cleanup
            .as_ref()
            .is_some_and(|record| record.bound_pin(row, previous_generation).is_some());
        if let Some(record) = row.sandbox_cleanup.as_mut() {
            if can_carry {
                record.stopped_generation = row.lifecycle_generation;
            } else {
                record.require_manual_recovery();
            }
            record.attempt_id = uuid::Uuid::new_v4().to_string();
        }
    }

    fn status(&self, row: &Instance) -> SandboxCleanupStatus {
        if self.retry_pin(row).is_some() {
            SandboxCleanupStatus::Retryable
        } else {
            SandboxCleanupStatus::Manual
        }
    }

    pub fn projection(&self, row: &Instance) -> SandboxCleanup {
        SandboxCleanup {
            status: self.status(row),
            attempt_id: self.attempt_id.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxCleanupBlocked(SandboxCleanupStatus);

impl SandboxCleanupBlocked {
    pub(crate) const fn manual_recovery() -> Self {
        Self(SandboxCleanupStatus::Manual)
    }

    pub const fn code(self) -> ApiErrorCode {
        match self.0 {
            SandboxCleanupStatus::Retryable => ApiErrorCode::SandboxCleanupPending,
            SandboxCleanupStatus::Manual => ApiErrorCode::SandboxCleanupRecoveryRequired,
        }
    }
}

impl std::fmt::Display for SandboxCleanupBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            self.code()
                .sandbox_cleanup_message()
                .expect("sandbox cleanup refusal"),
        )
    }
}

impl std::error::Error for SandboxCleanupBlocked {}

impl Instance {
    pub fn require_sandbox_cleanup_resolved(&self) -> Result<(), SandboxCleanupBlocked> {
        match &self.sandbox_cleanup {
            Some(record) => Err(SandboxCleanupBlocked(record.status(self))),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{LifecycleOperation, LifecycleReservationError};

    fn stopped_sandbox() -> Instance {
        let mut row: Instance =
            serde_json::from_value(crate::session::persisted_instance_sample()).unwrap();
        let id = "a".repeat(64);
        row.source_profile = "default".into();
        row.status = Status::Stopped;
        row.trashed_at = None;
        row.unsaved_container = None;
        row.sandbox_pin
            .as_mut()
            .unwrap()
            .container_id
            .clone_from(&id);
        row.sandbox_info.as_mut().unwrap().container_id = Some(id);
        row.sandbox_cleanup = Some(SandboxCleanupRecord::for_stop(&row));
        row.terminal_handoff = None;
        row.lifecycle_reservation = None;
        row.pending_attach_move = None;
        row
    }

    #[test]
    fn retry_authority_does_not_follow_a_move_or_a_replacement() {
        let row = stopped_sandbox();
        let record = row.sandbox_cleanup.as_ref().unwrap();
        assert_eq!(
            record.projection(&row).status,
            SandboxCleanupStatus::Retryable
        );
        let mut different_path = row.clone();
        different_path.project_path.push_str("-moved");
        let mut different_profile = row.clone();
        different_profile.source_profile.push_str("-moved");
        let mut different_generation = row.clone();
        different_generation.lifecycle_generation += 1;
        let mut different_pin = row.clone();
        different_pin.sandbox_pin.as_mut().unwrap().runtime.program = "/changed/docker".into();
        let mut switch = row.clone();
        switch.unsaved_container = Some("unsaved".into());
        for changed in [
            different_path,
            different_profile,
            different_generation,
            different_pin,
            switch,
        ] {
            assert!(record.retry_pin(&changed).is_none());
            assert_eq!(
                record.projection(&changed).status,
                SandboxCleanupStatus::Manual
            );
        }
    }

    #[test]
    fn trash_restore_does_not_reauthorize_a_changed_cleanup_binding() {
        let now = crate::time::Timestamp::now();
        for change in ["generation", "path", "profile", "runtime", "id", "manual"] {
            let mut row = stopped_sandbox();
            let reserve = |row: &mut Instance, op| {
                let gen = row
                    .try_acquire_lifecycle_reservation(op, Instance::LIFECYCLE_RESERVATION_TTL, now)
                    .unwrap();
                assert!(row.release_lifecycle_reservation_if_owned(op, gen));
            };
            reserve(&mut row, LifecycleOperation::Trash);
            row.trash();
            match change {
                "generation" => row.lifecycle_generation += 1,
                "path" => row.project_path.push_str("-other"),
                "profile" => row.source_profile.push_str("-other"),
                "runtime" => {
                    row.sandbox_pin.as_mut().unwrap().runtime.program = "/changed/docker".into()
                }
                "id" => {
                    let id = "b".repeat(64);
                    row.sandbox_info.as_mut().unwrap().container_id = Some(id.clone());
                    row.sandbox_pin.as_mut().unwrap().container_id = id;
                }
                "manual" => row
                    .sandbox_cleanup
                    .as_mut()
                    .unwrap()
                    .require_manual_recovery(),
                _ => unreachable!(),
            }
            reserve(&mut row, LifecycleOperation::Restore);
            row.untrash();
            assert_eq!(
                row.require_sandbox_cleanup_resolved().unwrap_err().code(),
                ApiErrorCode::SandboxCleanupRecoveryRequired,
                "{change}"
            );
        }
    }

    #[test]
    fn archive_change_keeps_mismatched_cleanup_manual() {
        for change in [
            "generation",
            "path",
            "profile",
            "runtime",
            "id",
            "status",
            "manual",
        ] {
            let mut row = stopped_sandbox();
            let original = row.clone();
            let old_attempt = row
                .sandbox_cleanup
                .as_ref()
                .unwrap()
                .attempt_id()
                .to_owned();
            match change {
                "generation" => row.lifecycle_generation += 1,
                "path" => row.project_path.push_str("-other"),
                "profile" => row.source_profile.push_str("-other"),
                "runtime" => {
                    row.sandbox_pin.as_mut().unwrap().runtime.program = "/changed/docker".into()
                }
                "id" => {
                    let id = "b".repeat(64);
                    row.sandbox_info.as_mut().unwrap().container_id = Some(id.clone());
                    row.sandbox_pin.as_mut().unwrap().container_id = id;
                }
                "status" => row.status = Status::Idle,
                "manual" => row
                    .sandbox_cleanup
                    .as_mut()
                    .unwrap()
                    .require_manual_recovery(),
                _ => unreachable!(),
            }
            // Unarchive has no generation bump of its own. The old token must
            // still be rejected, and restoring the old metadata cannot grant retry.
            let generation = row.lifecycle_generation;
            SandboxCleanupRecord::carry_through_archive_change(&mut row, generation);
            let record = row.sandbox_cleanup.as_ref().unwrap();
            assert_ne!(record.attempt_id(), old_attempt, "{change}");
            assert!(!record.matches_request(&row, &old_attempt), "{change}");
            assert_eq!(
                record.projection(&row).status,
                SandboxCleanupStatus::Manual,
                "{change}"
            );
            assert!(record.retry_pin(&original).is_none(), "{change}");
        }
    }

    #[test]
    fn both_cleanup_states_block_launch_without_spending_the_generation() {
        let mut row = stopped_sandbox();
        let generation = row.lifecycle_generation;
        for code in [
            ApiErrorCode::SandboxCleanupPending,
            ApiErrorCode::SandboxCleanupRecoveryRequired,
        ] {
            let Err(LifecycleReservationError::SandboxCleanupBlocked(blocked)) = row
                .try_acquire_lifecycle_reservation(
                    LifecycleOperation::Launch,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    crate::time::Timestamp::now(),
                )
            else {
                panic!("cleanup should fence Launch");
            };
            assert_eq!(blocked.code(), code);
            assert_eq!(row.lifecycle_generation, generation);
            assert!(row.lifecycle_reservation.is_none());
            row.sandbox_cleanup
                .as_mut()
                .unwrap()
                .require_manual_recovery();
        }
    }
}
