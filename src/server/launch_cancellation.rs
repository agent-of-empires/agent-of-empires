//! Advisory cancellation of one exact Launch, never authority to mutate its row.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use crate::session::{Instance, LifecycleOperation, Storage};
use tokio_util::sync::CancellationToken;

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    profile: String,
    store: crate::session::StorageBindingIdentity,
    id: String,
    generation: u64,
}

impl Key {
    fn new(storage: &Storage, row: &Instance) -> anyhow::Result<Self> {
        storage.verify_bound_profile()?;
        anyhow::ensure!(
            row.source_profile == storage.profile(),
            crate::session::LifecycleReservationError::Superseded
        );
        Ok(Self {
            profile: storage.profile().to_owned(),
            store: storage.bound_storage_identity()?,
            id: row.id.clone(),
            generation: row.lifecycle_generation,
        })
    }

    fn owns(&self, rows: &[Instance]) -> bool {
        rows.iter().any(|row| {
            row.source_profile == self.profile
                && row.id == self.id
                && row.lifecycle_reservation_is_owned(LifecycleOperation::Launch, self.generation)
        })
    }
}

struct Entry {
    token: Weak<CancellationToken>,
    stopped: bool,
}

// The owning NativeRuntime supplies a stable daemon namespace. The mutable served
// profile name must not partition registrations when that profile is renamed.
#[derive(Default)]
pub(super) struct LaunchCancellations(Mutex<HashMap<Key, Entry>>);

// Drop only releases an Arc, without taking a registry/storage lock or joining work.
// A stopped identity stays fenced until canonical ownership changes, even when
// its last waiter has gone. Stale weak entries are collected on subsequent use.
pub(super) struct Registration(Arc<CancellationToken>);

impl Registration {
    pub(super) fn token(&self) -> &CancellationToken {
        &self.0
    }
}

impl LaunchCancellations {
    // Both operations require canonical read custody through the registry update.
    // This closes Stop-before-register without acquiring an engine-work flock.
    fn entry<R>(
        &self,
        storage: &Storage,
        row: &Instance,
        rows: &[Instance],
        apply: impl FnOnce(&mut Entry) -> R,
    ) -> anyhow::Result<R> {
        let key = Key::new(storage, row)?;
        anyhow::ensure!(
            key.owns(rows),
            crate::session::LifecycleReservationError::Superseded
        );
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // These canonical rows prove supersession only inside their own physical
        // binding. A different store may disappear and later return unchanged.
        entries.retain(|stored_key, entry| {
            entry.token.strong_count() != 0
                || (entry.stopped
                    && (stored_key.profile != key.profile
                        || stored_key.store != key.store
                        || stored_key.owns(rows)))
        });
        Ok(apply(entries.entry(key).or_insert_with(|| Entry {
            token: Weak::new(),
            stopped: false,
        })))
    }

    pub(super) fn register(
        &self,
        storage: &Storage,
        row: &Instance,
        rows: &[Instance],
    ) -> anyhow::Result<Registration> {
        self.entry(storage, row, rows, |entry| {
            let token = entry.token.upgrade().unwrap_or_else(|| {
                let token = Arc::new(CancellationToken::new());
                entry.token = Arc::downgrade(&token);
                token
            });
            if entry.stopped {
                token.cancel();
            }
            Registration(token)
        })
    }

    pub(super) fn cancel(
        &self,
        storage: &Storage,
        row: &Instance,
        rows: &[Instance],
    ) -> anyhow::Result<()> {
        self.entry(storage, row, rows, |entry| {
            entry.stopped = true;
            if let Some(token) = entry.token.upgrade() {
                token.cancel();
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launch(profile: &str) -> Instance {
        let mut row = Instance::new("cancel exact launch", "/tmp");
        row.source_profile = profile.into();
        row.runtime = crate::session::View::Structured;
        row.try_acquire_lifecycle_reservation(
            LifecycleOperation::Launch,
            Instance::LIFECYCLE_RESERVATION_TTL,
            crate::time::Timestamp::now(),
        )
        .unwrap();
        row
    }

    #[test]
    #[serial_test::serial]
    fn launch_cancellation_late_registration_and_last_drop_cannot_revive_stop() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let registry = LaunchCancellations::default();
        let row = launch("default");
        let rows = [row.clone()];
        registry.cancel(&storage, &row, &rows).unwrap();
        let first = registry.register(&storage, &row, &rows).unwrap();
        assert!(first.token().is_cancelled());
        drop(first);
        let late = registry.register(&storage, &row, &rows).unwrap();
        assert!(
            late.token().is_cancelled(),
            "Stop remains irrevocable with no live waiter"
        );

        let mut successor = row.clone();
        successor.lifecycle_generation += 1;
        successor.lifecycle_reservation.as_mut().unwrap().generation += 1;
        let next_rows = [successor.clone()];
        let next = registry.register(&storage, &successor, &next_rows).unwrap();
        assert!(!next.token().is_cancelled());
        assert!(registry.cancel(&storage, &row, &next_rows).is_err());
        assert!(
            !next.token().is_cancelled(),
            "a stale Stop must not cancel its successor"
        );
        assert!(registry.register(&storage, &row, &next_rows).is_err());
    }

    #[test]
    #[serial_test::serial]
    fn launch_cancellation_isolated_by_profile_runtime_and_bound_store() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let other = Storage::new_unwatched("other").unwrap();
        let registry = LaunchCancellations::default();
        let row = launch("default");
        let mut moved = row.clone();
        moved.source_profile = "other".into();
        let rows = [row.clone(), moved.clone()];
        let first = registry.register(&storage, &row, &rows).unwrap();
        let other_runtime = LaunchCancellations::default();
        let other_caller = other_runtime.register(&storage, &row, &rows).unwrap();
        let other_profile = registry.register(&other, &moved, &rows).unwrap();
        registry.cancel(&storage, &row, &rows).unwrap();
        assert!(first.token().is_cancelled());
        assert!(!other_caller.token().is_cancelled());
        assert!(!other_profile.token().is_cancelled());
        assert!(registry.register(&storage, &row, &[moved.clone()]).is_err());

        let path = crate::session::get_profile_dir_path("default").unwrap();
        let retired = path.with_file_name("retired-default");
        std::fs::rename(&path, &retired).unwrap();
        let replacement = Storage::new_unwatched("default").unwrap();
        let replacement_owner = registry.register(&replacement, &row, &rows).unwrap();
        assert!(
            !replacement_owner.token().is_cancelled(),
            "same id/generation in another root is not the stopped launch"
        );
        assert!(registry.cancel(&storage, &row, &rows).is_err());
        assert!(registry.register(&storage, &row, &rows).is_err());
        assert!(!replacement_owner.token().is_cancelled());
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn launch_cancellation_data_file_target_retarget_and_aba_keep_exact_tombstones() {
        use std::os::unix::fs::symlink;
        let _home = crate::session::test_support::isolate_app_dir();
        let root = crate::session::get_profile_dir_path("default").unwrap();
        std::fs::create_dir_all(&root).unwrap();
        for target in ["sessions-a.json", "sessions-b.json"] {
            std::fs::write(root.join(target), "[]").unwrap();
        }
        let selected = root.join("sessions.json");
        symlink("sessions-a.json", &selected).unwrap();
        let a = Storage::open_unwatched("default").unwrap();
        let registry = LaunchCancellations::default();
        let row = launch("default");
        let rows = [row.clone()];
        let token_a = registry.register(&a, &row, &rows).unwrap();
        std::fs::remove_file(&selected).unwrap();
        symlink("sessions-b.json", &selected).unwrap();
        let b = Storage::open_unwatched("default").unwrap();
        assert_eq!(
            a.bound_profile_identity().unwrap(),
            b.bound_profile_identity().unwrap()
        );
        let token_b = registry.register(&b, &row, &rows).unwrap();
        registry.cancel(&b, &row, &rows).unwrap();
        assert!(token_b.token().is_cancelled());
        assert!(
            !token_a.token().is_cancelled(),
            "Stop on the retargeted data file cannot cancel the original binding"
        );
        assert!(registry.cancel(&a, &row, &rows).is_err());
        std::fs::remove_file(&selected).unwrap();
        symlink("sessions-a.json", &selected).unwrap();
        registry.cancel(&a, &row, &rows).unwrap();
        drop(token_a);
        // B's different canonical generation must not erase A's accepted Stop
        // while a late worker can still return to A's unchanged binding.
        std::fs::remove_file(&selected).unwrap();
        symlink("sessions-b.json", &selected).unwrap();
        let mut row_b = row.clone();
        row_b.lifecycle_generation += 1;
        row_b.lifecycle_reservation.as_mut().unwrap().generation += 1;
        let rows_b = [row_b.clone()];
        let late_b = registry.register(&b, &row_b, &rows_b).unwrap();
        assert!(
            !late_b.token().is_cancelled(),
            "B's successor is independent of either stopped generation"
        );
        std::fs::remove_file(&selected).unwrap();
        symlink("sessions-a.json", &selected).unwrap();
        let late_a = registry.register(&a, &row, &rows).unwrap();
        assert!(
            late_a.token().is_cancelled(),
            "A-to-B-to-A cannot revive the accepted Stop"
        );
    }

    #[test]
    #[serial_test::serial]
    fn launch_cancellation_drop_never_waits_for_registry_custody() {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = Storage::new_unwatched("default").unwrap();
        let registry = LaunchCancellations::default();
        let row = launch("default");
        let registration = registry
            .register(&storage, &row, std::slice::from_ref(&row))
            .unwrap();
        let _held = registry.0.lock().unwrap();
        // Synchronous drop while the lock is held would deadlock if cleanup tried
        // to acquire it, as a storage-backed cancellation worker may already do.
        drop(registration);
    }
}
