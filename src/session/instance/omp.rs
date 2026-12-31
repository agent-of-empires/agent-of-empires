//! Oh My Pi (`omp`) capture generation persistence.

use super::*;

impl Instance {
    /// Publish the capture plan's generation, or mint a tombstone generation
    /// for an OMP launch whose capture plan could not be resolved.
    pub(super) fn publish_omp_launch_generation_with_store(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        metadata: Option<&OmpCaptureMetadata>,
        expected_prior: Option<&str>,
    ) -> Result<bool> {
        if let Some(metadata) = metadata {
            return self.persist_omp_capture_generation(
                storage,
                &metadata.launch_id,
                expected_prior,
            );
        }
        if self.resolved_capture_backend() != Some(crate::agents::SessionCaptureBackend::Omp) {
            return Ok(true);
        }
        // A tombstone rejects observations carrying the previous generation.
        let tombstone = format!("tombstone-{}", Uuid::new_v4());
        self.persist_omp_capture_generation(storage, &tombstone, expected_prior)
    }

    /// CAS-persist one OMP capture generation and reload the durable winner
    /// when another writer has already advanced it.
    fn persist_omp_capture_generation(
        &mut self,
        storage: &dyn crate::session::SessionStore,
        generation: &str,
        expected_prior: Option<&str>,
    ) -> Result<bool> {
        let applied = storage.update(|instances, _| {
            let instance = instances
                .iter_mut()
                .find(|row| row.id == self.id)
                .ok_or(LifecycleReservationError::Superseded)?;
            if instance.omp_capture_generation.as_deref() != expected_prior {
                return Ok(false);
            }
            instance.omp_capture_generation = Some(generation.to_owned());
            Ok(true)
        })?;
        if applied {
            self.omp_capture_generation = Some(generation.to_owned());
            return Ok(true);
        }
        let winner = storage
            .load()?
            .into_iter()
            .find(|row| row.id == self.id)
            .ok_or(LifecycleReservationError::Superseded)?;
        self.omp_capture_generation = winner.omp_capture_generation;
        tracing::warn!(
            target: "session.store",
            instance = %self.id,
            generation,
            "OMP generation CAS failed; launch continues with capture disabled"
        );
        Ok(false)
    }
}
