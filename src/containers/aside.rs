//! Keeps the container a new one replaces until the new one is up and recorded, so no failure
//! on the way loses what the old one holds outside its mounts.
//!
//! Everything is told from the container names, which derive from the session's: nothing about
//! an aside container is stored.

use super::container_interface::RECREATE;
use super::error::{DockerError, Result};
use super::{ContainerConfig, DockerContainer, Teardown};

#[derive(Clone, Copy)]
pub(crate) enum Aside {
    /// Replaced by a launch. Without a new container, the next launch takes it back.
    Replaced,
    /// Never runs again: its mounts predate a store move, or no label says which agent it was
    /// built for. It is kept only until a new container is up.
    Retired,
}

impl Aside {
    /// Outside [`super::SANDBOX_NAME_PREFIX`], so a listing by that prefix leaves them out.
    fn name(self, container: &str) -> String {
        match self {
            Self::Replaced => format!("old-{container}"),
            Self::Retired => format!("moved-{container}"),
        }
    }
}

/// Every name a replaced container of `container`'s session may have.
pub(super) fn names(container: &str) -> [String; 2] {
    [Aside::Replaced, Aside::Retired].map(|aside| aside.name(container))
}

impl DockerContainer {
    fn aside_exists(&self, aside: Aside) -> Result<bool> {
        Ok(self.runtime.supports_rename()
            && self.runtime.does_container_exist(&aside.name(&self.name))?)
    }

    fn has_aside(&self) -> Result<bool> {
        Ok(self.aside_exists(Aside::Replaced)? || self.aside_exists(Aside::Retired)?)
    }

    /// Whether the session has a container under any of its names.
    pub(crate) fn exists_under_any_name(&self) -> Result<bool> {
        Ok(self.exists()? || self.has_aside()?)
    }

    /// Refuses on a runtime that cannot keep the old container next to a new one.
    pub(crate) fn ensure_replaceable(&self) -> Result<()> {
        if self.runtime.supports_rename() {
            return Ok(());
        }
        Err(DockerError::ContainerKept(format!(
            "This session needs a new sandbox container. {} cannot keep the old one until the \
             new one works, so AoE kept the old one and did not start the session. To go on, \
             {RECREATE}. That deletes the files the session wrote outside its mounts",
            self.runtime.base.name
        )))
    }

    /// Puts the containers in order at the start of a launch, whatever an earlier one left.
    /// `recorded` is the container id the session's row holds.
    pub(crate) fn recover_aside(&mut self, recorded: Option<&str>) -> Result<()> {
        self.aside = self.has_aside()?;
        if !self.aside {
            return Ok(());
        }
        if recorded.is_some() && self.exists()? && recorded == Some(self.id()?.as_str()) {
            self.settle_aside();
        } else {
            self.restore_aside()?;
        }
        self.aside = self.has_aside()?;
        Ok(())
    }

    /// Takes a replaced container back, unless the one in its place has ever run: that one may
    /// be in use, so both stay.
    fn restore_aside(&self) -> Result<()> {
        if self.exists()? {
            if !self.runtime.never_started(&self.name)? {
                return Ok(());
            }
            self.remove(false)?;
        }
        if self.aside_exists(Aside::Replaced)? {
            self.runtime
                .rename(&Aside::Replaced.name(&self.name), &self.name)?;
        }
        Ok(())
    }

    /// Frees the container's name for a new one. Refuses a running container.
    pub(crate) fn set_aside(&mut self, aside: Aside) -> Result<()> {
        self.ensure_replaceable()?;
        if self.has_aside()? {
            return Err(DockerError::ContainerKept(format!(
                "An earlier start left this session with two sandbox containers, and AoE cannot \
                 tell which one you need. Both are kept. Remove {name}, or the one named \
                 old-{name} or moved-{name}, then start the session again",
                name = self.name
            )));
        }
        let to = aside.name(&self.name);
        self.runtime.rename(&self.name, &to)?;
        // A rename does not refuse a container that came up since it was seen stopped.
        match self.runtime.is_container_running(&to) {
            Ok(false) => {
                self.aside = true;
                Ok(())
            }
            running => {
                self.runtime.rename(&to, &self.name)?;
                running?;
                Err(DockerError::ContainerKept(
                    "The sandbox container was started meanwhile, so AoE kept it. Stop it, then \
                     try again"
                        .into(),
                ))
            }
        }
    }

    /// [`Self::set_aside`] for a store move: whatever container the session has must not run
    /// on its old mounts again.
    pub(crate) fn retire(&mut self) -> Result<()> {
        if self.exists()? {
            return self.set_aside(Aside::Retired);
        }
        if self.aside_exists(Aside::Replaced)? {
            self.runtime.rename(
                &Aside::Replaced.name(&self.name),
                &Aside::Retired.name(&self.name),
            )?;
        }
        Ok(())
    }

    /// [`Self::create`], taking the replaced container back when the new one does not come up.
    pub(crate) fn create_replacing(&self, config: &ContainerConfig) -> Result<(String, bool)> {
        let built = self.create(config);
        if !self.aside {
            return built;
        }
        let error = match built {
            Ok((id, created)) => {
                if self.is_running()? {
                    return Ok((id, created));
                }
                if created {
                    self.remove_created(&id)?;
                }
                DockerError::StartFailed("the new container stopped right away".into())
            }
            Err(error) => error,
        };
        if let Err(error) = self.restore_aside() {
            tracing::warn!(target: "containers.runtime", name = %self.name, %error,
                "could not take the replaced container back; the next launch tries again");
        }
        Err(error)
    }

    /// Removes the replaced container, once the session's row records the new one. A failure
    /// only leaves it for the next launch.
    pub fn settle_aside(&self) {
        if !self.aside {
            return;
        }
        if let Err(error) = self.remove_asides(true) {
            tracing::warn!(target: "containers.runtime", name = %self.name, %error,
                "could not remove the replaced container; the next launch tries again");
            return;
        }
        self.reclaim_stranded_volumes();
    }

    /// Does nothing while a replaced container still holds the volumes.
    pub(crate) fn reclaim_stranded_volumes(&self) {
        if let Some((session_id, volumes)) = &self.stranded_volumes {
            self.remove_stranded_named_ignore_volumes(session_id, volumes);
        }
    }

    /// Undoes a create the session's row never recorded.
    pub fn abandon_created(&self, id: &str, session_gone: bool) -> Result<()> {
        self.remove_created(id)?;
        if !self.aside {
            return Ok(());
        }
        if session_gone {
            return self.remove_asides(true).map(|_| ());
        }
        self.restore_aside()
    }

    /// Whether there was one to remove.
    fn remove_asides(&self, force: bool) -> Result<bool> {
        let mut removed = false;
        if !self.runtime.supports_rename() {
            return Ok(removed);
        }
        for aside in names(&self.name) {
            match self.runtime.remove(&aside, force) {
                Ok(()) => removed = true,
                Err(DockerError::ContainerNotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(removed)
    }

    /// Removes the container and any it replaced.
    pub(super) fn remove_every_name(&self, force: bool) -> Teardown {
        let removed = super::classify_removal(self.remove(force));
        if matches!(removed, Teardown::Failed(_)) {
            return removed;
        }
        match self.remove_asides(force) {
            Ok(true) => Teardown::Removed,
            Ok(false) => removed,
            Err(error) => Teardown::Failed(error),
        }
    }
}
