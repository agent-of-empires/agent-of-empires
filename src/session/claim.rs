//! Durable lifecycle acquisition and commit helpers shared by every surface.

use super::{Instance, LifecycleOperation, LifecycleReservationError};
use crate::time::Timestamp;

pub(crate) fn purge_restored_row_must_be_kept(targeted_trashed: bool, still_trashed: bool) -> bool {
    targeted_trashed && !still_trashed
}

#[derive(Debug, PartialEq)]
pub(crate) enum PurgeClaimDecision {
    Claimed(u64),
    Restored,
    Busy(LifecycleOperation),
    AlreadyGone,
}

pub(crate) fn decide_purge_claim(
    all: &mut [Instance],
    id: &str,
    was_trashed: bool,
    now: Timestamp,
) -> Result<PurgeClaimDecision, LifecycleReservationError> {
    let Some(stored) = all.iter_mut().find(|instance| instance.id == id) else {
        return Ok(PurgeClaimDecision::AlreadyGone);
    };
    if purge_restored_row_must_be_kept(was_trashed, stored.is_trashed()) {
        return Ok(PurgeClaimDecision::Restored);
    }
    match stored.try_acquire_lifecycle_reservation(
        LifecycleOperation::Purge,
        Instance::LIFECYCLE_RESERVATION_TTL,
        now,
    ) {
        Ok(generation) => Ok(PurgeClaimDecision::Claimed(generation)),
        Err(LifecycleReservationError::Busy(holder)) => Ok(PurgeClaimDecision::Busy(holder)),
        Err(error) => Err(error),
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum RestoreClaimDecision {
    Claimed(u64),
    Busy(LifecycleOperation),
    AlreadyGone,
}

pub(crate) fn decide_restore_claim(
    all: &mut [Instance],
    id: &str,
    now: Timestamp,
) -> Result<RestoreClaimDecision, LifecycleReservationError> {
    let Some(stored) = all.iter_mut().find(|instance| instance.id == id) else {
        return Ok(RestoreClaimDecision::AlreadyGone);
    };
    match stored.try_acquire_lifecycle_reservation(
        LifecycleOperation::Restore,
        Instance::LIFECYCLE_RESERVATION_TTL,
        now,
    ) {
        Ok(generation) => Ok(RestoreClaimDecision::Claimed(generation)),
        Err(LifecycleReservationError::Busy(holder)) => Ok(RestoreClaimDecision::Busy(holder)),
        Err(error) => Err(error),
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum RestoreCommit {
    Committed,
    Superseded,
    AlreadyGone,
}

pub(crate) fn finalize_restore_commit(
    all: &mut [Instance],
    id: &str,
    generation: u64,
    project_path: &str,
    pre_trash_project_path: &Option<String>,
) -> RestoreCommit {
    let Some(stored) = all.iter_mut().find(|instance| instance.id == id) else {
        return RestoreCommit::AlreadyGone;
    };
    if !stored.lifecycle_reservation_is_owned(LifecycleOperation::Restore, generation) {
        return RestoreCommit::Superseded;
    }
    stored.project_path = project_path.to_string();
    stored.pre_trash_project_path = pre_trash_project_path.clone();
    stored.untrash();
    stored.status = super::Status::Stopped;
    stored.release_lifecycle_reservation_if_owned(LifecycleOperation::Restore, generation);
    RestoreCommit::Committed
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum RelocationCommit {
    Persisted,
    Superseded,
    AlreadyGone,
}

pub(crate) fn commit_trash_relocation(
    all: &mut [Instance],
    id: &str,
    generation: u64,
    relocation: &crate::session::trash::TrashRelocation,
) -> RelocationCommit {
    let Some(row) = all.iter_mut().find(|instance| instance.id == id) else {
        return RelocationCommit::AlreadyGone;
    };
    if !row.is_trashed()
        || !row.lifecycle_reservation_is_owned(LifecycleOperation::Trash, generation)
    {
        return RelocationCommit::Superseded;
    }
    row.project_path = relocation.new_project_path.clone();
    row.pre_trash_project_path = relocation.pre_trash_project_path.clone();
    row.release_lifecycle_reservation_if_owned(LifecycleOperation::Trash, generation);
    RelocationCommit::Persisted
}

/// After a lost trash race whose worktree undo failed, point the live row at
/// the holding path so the next Trash and Restore finish the move. Only while
/// the row is still the one the race left: live, same generation, no fresh
/// reservation, still at the original path with no relocation marker.
pub(crate) fn commit_failed_undo(
    all: &mut [Instance],
    id: &str,
    observed_generation: u64,
    relocation: &crate::session::trash::TrashRelocation,
) -> bool {
    let Some(row) = all.iter_mut().find(|instance| instance.id == id) else {
        return false;
    };
    if row.is_trashed()
        || row.lifecycle_generation != observed_generation
        || row.has_fresh_lifecycle_reservation(crate::time::Timestamp::now())
        || row.pre_trash_project_path.is_some()
        || relocation.pre_trash_project_path.as_deref() != Some(row.project_path.as_str())
    {
        return false;
    }
    row.project_path = relocation.new_project_path.clone();
    row.pre_trash_project_path = relocation.pre_trash_project_path.clone();
    true
}

enum UndoRecovery {
    Repointed,
    CommitUnconfirmed,
    Unchanged(&'static str),
}

/// Settle a trash race whose worktree undo failed: repoint the live row at the
/// holding path when it is safe, and return the conflict message saying which.
/// A store error is logged at warn and reported without host detail.
pub(crate) fn recover_failed_undo(
    store: &dyn crate::session::SessionStore,
    instance: &Instance,
    relocation: &crate::session::trash::TrashRelocation,
    observed_generation: u64,
    reason: &str,
) -> String {
    let holding = relocation.new_project_path.as_str();
    let original = relocation
        .pre_trash_project_path
        .as_deref()
        .unwrap_or_default();
    let recovery = if !crate::session::trash::holding_matches_registered_worktree(
        instance,
        std::path::Path::new(holding),
        std::path::Path::new(original),
    ) {
        UndoRecovery::Unchanged(
            "the holding directory exists but is not confirmed as the session's registered worktree",
        )
    } else {
        let repointed = std::cell::Cell::new(false);
        match store.update(|rows, _| {
            let applied = commit_failed_undo(rows, &instance.id, observed_generation, relocation);
            repointed.set(applied);
            Ok(applied)
        }) {
            Ok(true) => UndoRecovery::Repointed,
            Ok(false) => {
                UndoRecovery::Unchanged("the row changed since the race, so it was not repointed")
            }
            Err(error)
                if error.is::<crate::session::SessionCommitApplied>() && !repointed.get() =>
            {
                UndoRecovery::Unchanged("the row changed since the race, so it was not repointed")
            }
            Err(error) if error.is::<crate::session::SessionCommitApplied>() => {
                tracing::warn!(target: "session.trash", session = %instance.id, %error, "failed trash undo: row repointed but publication failed");
                UndoRecovery::CommitUnconfirmed
            }
            Err(error) => {
                tracing::warn!(target: "session.trash", session = %instance.id, %error, "failed trash undo: row update failed");
                UndoRecovery::Unchanged("the row update failed")
            }
        }
    };
    match recovery {
        UndoRecovery::Repointed => {
            tracing::warn!(target: "session.trash", session = %instance.id, %holding, %original, %reason, "failed trash undo: row repointed at the holding path");
            format!(
                "worktree is at {holding} and could not move back to {original}: {reason}; \
                 the session now points at it; free {original}, then Trash then Restore moves it back"
            )
        }
        UndoRecovery::CommitUnconfirmed => format!(
            "worktree is at {holding} and could not move back to {original}: {reason}; \
             the session was repointed at it but publication is unconfirmed, \
             so once {original} is free, Trash then Restore will still move it back"
        ),
        UndoRecovery::Unchanged(refusal) => {
            tracing::error!(target: "session.trash", session = %instance.id, %holding, %original, %reason, %refusal, "failed trash undo: row left unchanged");
            format!(
                "worktree could not move back to {original} from {holding}: {reason}; \
                 the session row was left unchanged ({refusal})"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Timestamp;

    fn trashed(id: &str) -> Instance {
        let mut instance = Instance::new("session", "/tmp/worktree");
        instance.id = id.to_string();
        instance.trash();
        instance
    }

    fn relocation() -> crate::session::trash::TrashRelocation {
        crate::session::trash::TrashRelocation {
            new_project_path: "/tmp/.aoe-trash/session".to_string(),
            pre_trash_project_path: Some("/tmp/worktree".to_string()),
        }
    }

    #[test]
    fn decisions_grant_or_reject_one_unified_reservation() {
        let now = Timestamp::now();
        let mut restored = trashed("restored");
        restored.untrash();
        let mut busy = trashed("busy");
        let busy_generation = busy
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Restore,
                Instance::LIFECYCLE_RESERVATION_TTL,
                now,
            )
            .unwrap();
        let mut instances = vec![trashed("free"), restored, busy];

        let purge_generation = match decide_purge_claim(&mut instances, "free", true, now).unwrap()
        {
            PurgeClaimDecision::Claimed(generation) => generation,
            outcome => panic!("unexpected purge decision: {outcome:?}"),
        };
        assert_eq!(purge_generation, 1);
        assert_eq!(
            decide_purge_claim(&mut instances, "restored", true, now).unwrap(),
            PurgeClaimDecision::Restored,
        );
        assert_eq!(
            decide_purge_claim(&mut instances, "busy", true, now).unwrap(),
            PurgeClaimDecision::Busy(LifecycleOperation::Restore),
        );
        assert_eq!(
            decide_restore_claim(&mut instances, "busy", now).unwrap(),
            RestoreClaimDecision::Busy(LifecycleOperation::Restore),
        );
        assert_eq!(busy_generation, 1);
    }

    #[test]
    fn relocation_commit_requires_exact_trash_generation() {
        let now = Timestamp::now();
        let mut row = trashed("session");
        let generation = row
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Trash,
                Instance::LIFECYCLE_RESERVATION_TTL,
                now,
            )
            .unwrap();
        let mut instances = vec![row];

        assert_eq!(
            commit_trash_relocation(&mut instances, "session", generation + 1, &relocation(),),
            RelocationCommit::Superseded,
        );
        assert_eq!(instances[0].project_path, "/tmp/worktree");
        assert_eq!(
            commit_trash_relocation(&mut instances, "session", generation, &relocation()),
            RelocationCommit::Persisted,
        );
        assert_eq!(instances[0].project_path, "/tmp/.aoe-trash/session");
        assert_eq!(instances[0].lifecycle_reservation, None);
    }

    #[test]
    fn restore_commit_requires_exact_generation() {
        let now = Timestamp::now();
        let mut row = trashed("session");
        row.status = super::super::Status::Running;
        let generation = row
            .try_acquire_lifecycle_reservation(
                LifecycleOperation::Restore,
                Instance::LIFECYCLE_RESERVATION_TTL,
                now,
            )
            .unwrap();
        let mut instances = vec![row];

        assert_eq!(
            finalize_restore_commit(
                &mut instances,
                "session",
                generation + 1,
                "/tmp/restored",
                &None,
            ),
            RestoreCommit::Superseded,
        );
        assert!(instances[0].is_trashed());
        assert_eq!(instances[0].status, super::super::Status::Running);
        assert_eq!(
            finalize_restore_commit(
                &mut instances,
                "session",
                generation,
                "/tmp/restored",
                &None,
            ),
            RestoreCommit::Committed,
        );
        assert!(!instances[0].is_trashed());
        assert_eq!(instances[0].status, super::super::Status::Stopped);
        assert_eq!(instances[0].project_path, "/tmp/restored");
        assert_eq!(instances[0].lifecycle_reservation, None);
    }
}
