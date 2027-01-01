//! Keeps the container a new one replaces until the new one is up and recorded, so no failure
//! on the way loses what the old one holds outside its mounts.
//!
//! Everything is told from the container names, which derive from the session's: nothing about
//! an aside container is stored.

use super::container_interface::RECREATE;
use super::error::{sanitize_stderr, DockerError, Result};
use super::{
    ContainerConfig, ContainerRuntime, DockerContainer, RuntimeExecutionSnapshot, Teardown,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContainerSlots {
    pub usual: Option<String>,
    pub asides: Vec<(String, String)>,
}

impl ContainerSlots {
    pub(crate) fn ids(&self) -> impl Iterator<Item = &str> {
        self.usual
            .iter()
            .chain(self.asides.iter().map(|(_, id)| id))
            .map(String::as_str)
    }
}

/// A transient guard for a resolved client path, including a symlink or binary replaced
/// between observations. Commands still use the original invocation path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlotExecutable {
    path: std::path::PathBuf,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    file: (u64, u64),
}

impl SlotExecutable {
    pub(crate) fn read(route: &RuntimeExecutionSnapshot) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        let path = route.program.canonicalize()?;
        let metadata = path.metadata()?;
        Ok(Self {
            path,
            modified: metadata.modified()?,
            #[cfg(unix)]
            file: (metadata.dev(), metadata.ino()),
        })
    }

    pub(crate) fn matches(&self, route: &RuntimeExecutionSnapshot) -> bool {
        Self::read(route).ok().as_ref() == Some(self)
    }
}

pub(crate) enum Aside {
    /// Replaced by a launch. Without a new container, the next launch takes it back.
    Replaced,
    /// Set aside by a switch away from the agent this identity names, which no label of its own
    /// says. Only a launch of that agent takes it back.
    BuiltFor(String),
    /// Never runs again: its mounts predate a move of the store or worktree or an attached repo,
    /// or nothing says which agent it was built for. It is kept only until a new one is up.
    Retired,
}

impl Aside {
    /// Outside [`super::SANDBOX_NAME_PREFIX`], so a listing by that prefix leaves them out.
    pub(super) fn name(&self, container: &str) -> String {
        use sha2::{Digest, Sha256};
        match self {
            Self::Replaced => format!("old-{container}"),
            Self::BuiltFor(identity) => {
                let digest = Sha256::digest(identity);
                let hex: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
                format!("tool-{hex}-{container}")
            }
            Self::Retired => format!("moved-{container}"),
        }
    }
}

/// The names of the containers set aside for `container`, listed with `command`.
pub(super) fn list(
    runtime: &ContainerRuntime,
    command: &mut std::process::Command,
    container: &str,
) -> Result<Vec<String>> {
    if !runtime.supports_rename() {
        return Ok(Vec::new());
    }
    let filter = format!("name={container}");
    command.args(["ps", "-a", "--filter", &filter, "--format", "{{.Names}}"]);
    let output = runtime.base.probe_output(command)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        runtime.base.classify_probe_failure(&stderr)?;
        return Err(DockerError::InspectFailed(sanitize_stderr(&stderr)));
    }
    let listed = String::from_utf8_lossy(&output.stdout);
    let names = listed.split(['\n', ',']).map(str::trim);
    Ok(names
        .filter(|name| {
            name.strip_suffix(container).is_some_and(|prefix| {
                matches!(prefix, "old-" | "moved-") || prefix.starts_with("tool-")
            })
        })
        .map(str::to_owned)
        .collect())
}

/// Maps a failure of the runtime to `text`, which says what became of the container. The raw
/// cause goes to the log. An error that already says what to do stays as it is.
pub(crate) fn plainly(text: &'static str) -> impl FnOnce(DockerError) -> DockerError {
    move |error| match error {
        DockerError::CreateFailed(_)
        | DockerError::StartFailed(_)
        | DockerError::StopFailed(_)
        | DockerError::RemoveFailed(_)
        | DockerError::RenameFailed(_)
        | DockerError::InspectFailed(_)
        | DockerError::IoError(_) => {
            tracing::warn!(target: "containers.runtime", %error, "{text}");
            DockerError::ContainerKept(text.into())
        }
        error => error,
    }
}

pub(crate) const NOT_STOPPED: &str =
    "AoE could not stop the old sandbox container, so it kept it and did not start a new one. \
     Run `aoe logs` for the cause";

const NOT_SET_ASIDE: &str =
    "AoE could not set the old sandbox container aside, so it kept it and did not start a new \
     one. Run `aoe logs` for the cause";

const NOT_NAMED_BACK: &str =
    "AoE could not give the session's old sandbox container its name back. The container and \
     its files are kept. Run `aoe logs` for the cause";

const NOT_CREATED: &str =
    "The new sandbox container could not be started. AoE kept the old container and its files. \
     Run `aoe logs` for the cause";

const STOPPED_AT_ONCE: &str =
    "The new sandbox container stopped right after it started. AoE kept the old container and \
     its files. Run `aoe logs` for what to do";

const NOT_CHECKED: &str =
    "AoE could not check that the new sandbox container runs. AoE kept the old container and its \
     files. Run `aoe logs` for the cause";

pub(super) fn two_containers(container: &str, asides: &[String]) -> DockerError {
    DockerError::ContainerKept(format!(
        "An earlier start left this session with more than one sandbox container, and AoE cannot \
         tell which one you need, so it kept them all: {container}, {}. Remove the ones you do \
         not need, then try again",
        asides.join(", ")
    ))
}

const REMOVAL_LOSS: &str = "That deletes the files the session wrote outside its mounted \
                            folders, including anything installed in the container.";

/// The refusal of a runtime that cannot keep the container while its mounts change.
fn cannot_keep(runtime: &ContainerRuntime) -> DockerError {
    DockerError::ContainerRemovalRequired(format!(
        "{} cannot keep this session's sandbox container while the session's folders change, so \
         AoE left the folders as they are. To go on, AoE has to stop and remove the container. \
         {REMOVAL_LOSS}",
        runtime.base.name,
    ))
}

/// [`two_containers`] for a change to the session's folders.
fn cannot_keep_several() -> DockerError {
    DockerError::ContainerRemovalRequired(format!(
        "An earlier start left this session with more than one sandbox container, so AoE left \
         the session's folders as they are. To go on, AoE has to stop and remove these \
         containers. {REMOVAL_LOSS}"
    ))
}

/// The question before a change to the session's folders, whatever the runtime can keep.
pub(crate) fn needs_new_container() -> DockerError {
    DockerError::ContainerRemovalRequired(format!(
        "This change gives the session different folders, and its sandbox container cannot \
         follow. Nothing has changed yet. If you go on, AoE stops the container, and the session \
         gets a new one when it next starts. {REMOVAL_LOSS}"
    ))
}

impl DockerContainer {
    fn asides(&self) -> Result<Vec<String>> {
        list(&self.runtime, &mut self.runtime.base.command(), &self.name)
    }

    /// The ID of the container under the usual name, and the name and ID of each one set aside.
    pub(crate) fn every_container(&self) -> Result<ContainerSlots> {
        let id = |name: &str| match self.runtime.inspect_container_id(name) {
            Ok(id) => Ok(Some(id)),
            Err(DockerError::ContainerNotFound(_)) => Ok(None),
            Err(error) => Err(error),
        };
        let mut asides = Vec::new();
        for name in self.asides()? {
            if let Some(id) = id(&name)? {
                asides.push((name, id));
            }
        }
        Ok(ContainerSlots {
            usual: id(&self.name)?,
            asides,
        })
    }

    /// Whether the session has a container under any of its names.
    pub fn exists_under_any_name(&self) -> Result<bool> {
        Ok(self.exists()? || !self.asides()?.is_empty())
    }

    /// Refuses, before anything is stopped, when the container cannot be set aside: the runtime
    /// cannot keep it next to a new one, or an earlier one is still aside.
    pub(crate) fn ensure_replaceable(&self) -> Result<()> {
        if self.runtime.supports_rename() {
            let asides = self.asides()?;
            if asides.is_empty() {
                return Ok(());
            }
            return Err(two_containers(&self.name, &asides));
        }
        if !self.keep.is_empty() && self.keep.contains(&self.id()?) {
            return Err(self.returned_container_recovery());
        }
        Err(DockerError::CannotReplace(format!(
            "This session needs a new sandbox container. {} cannot keep the old one until the \
             new one works, so AoE kept the old one and did not start the session. To go on, \
             {RECREATE}. That deletes the files the session wrote outside its mounts",
            self.runtime.base.name
        )))
    }

    /// Apple Container cannot park a returned guest next to its replacement. Repeated starts
    /// must not turn preservation into destructive consent.
    fn returned_container_recovery(&self) -> DockerError {
        DockerError::CannotReplace(format!(
            "AoE kept the returned sandbox container named {} and its files. {} cannot set it \
             aside for a replacement. Back up any files saved outside its mounted folders, \
             then explicitly stop and remove that exact container (`container stop {}` then \
             `container delete {}`), and retry the session. Removing it deletes those files",
            self.name, self.runtime.base.name, self.name, self.name
        ))
    }

    /// Whether a switch to the agent that `identity` names has to set the container aside: not
    /// when there is none, or when it was built for that agent. Refuses when it cannot be.
    pub(crate) fn yields_to_agent(&self, identity: &str) -> Result<bool> {
        if !self.exists()? || self.agent_tool()?.as_deref() == Some(identity) {
            return Ok(false);
        }
        self.ensure_switch_can_replace("agent")?;
        self.ensure_replaceable()?;
        Ok(true)
    }

    /// Refuses a switch to another `what` (agent, provider) when the runtime cannot keep this
    /// container next to the one the switch needs. Recreate container is no way out: it builds
    /// one for what the session has now, which the switch would have to replace again.
    pub fn ensure_switch_can_replace(&self, what: &str) -> Result<()> {
        if self.runtime.supports_rename() {
            return Ok(());
        }
        if !self.keep.is_empty() && self.keep.contains(&self.id()?) {
            return Err(self.returned_container_recovery());
        }
        Err(DockerError::CannotReplace(format!(
            "The session stays on its current {what}. The switch needs a new sandbox \
             container, and {} cannot keep the old one until the new one works, so AoE kept \
             the old one. To switch anyway, stop the session, remove the container {} and \
             switch again. That deletes the files the session wrote outside its mounts",
            self.runtime.base.name, self.name
        )))
    }

    /// [`Self::yields_to_agent`] before a switch stops anything, on a runtime that never sets a
    /// container aside. On another one a launch may first have to put an earlier one back.
    pub(crate) fn ensure_agent_can_change(&self, identity: &str) -> Result<()> {
        if !self.runtime.supports_rename() {
            self.yields_to_agent(identity)?;
        }
        Ok(())
    }

    /// Asks before a change to the session's folders, which costs the session its container.
    /// `Ok` says whether that one has to be deleted at once, because it cannot be set aside
    /// until a new one runs.
    pub fn agree_to_new_mounts(&self, agreed: bool) -> Result<bool> {
        let present = self.exists()?;
        let asides = self.asides()?;
        let retired = Aside::Retired.name(&self.name);
        // A retired one is lost already.
        if !agreed && (present || asides.iter().any(|aside| *aside != retired)) {
            return Err(needs_new_container());
        }
        let containers = usize::from(present) + asides.len();
        Ok(agreed
            && containers > 0
            && (containers > 1
                || !self.runtime.supports_rename()
                || self.runtime.shares_folders_with_a_vm()))
    }

    /// Refuses a change to the session's folders when the container cannot be kept.
    fn ensure_mounts_can_change(&self) -> Result<()> {
        if !self.exists()? {
            return Ok(());
        }
        if !self.runtime.supports_rename() {
            return Err(cannot_keep(&self.runtime));
        }
        if !self.asides()?.is_empty() {
            return Err(cannot_keep_several());
        }
        Ok(())
    }

    /// Sets the stopped container aside for a change to the session's folders, after which it
    /// must not run again. `false` when there is none, also because `remove` asked to delete it.
    /// The runtime refuses to delete one that came up meanwhile. Records successful removal
    /// even when a later cleanup fails.
    pub(crate) fn set_aside_for_new_mounts(
        &mut self,
        remove: bool,
        removed: &mut bool,
    ) -> Result<bool> {
        if remove {
            return match self.remove_every_name_recording(false, removed) {
                Teardown::Failed(error) => Err(error),
                Teardown::Removed | Teardown::AlreadyGone => Ok(false),
            };
        }
        self.recover_aside(None)?;
        if !self.exists()? {
            return Ok(false);
        }
        self.ensure_mounts_can_change()?;
        self.set_aside(&Aside::Retired)?;
        Ok(true)
    }

    /// Undoes [`Self::set_aside_for_new_mounts`] when the folders did not change after all.
    pub(crate) fn restore_after_failed_change(&self) -> Result<()> {
        if self.exists()? {
            return Ok(());
        }
        self.take_back(&Aside::Retired)
    }

    /// What to do when moving the session's folder itself failed with `error` because the engine
    /// still shares it. Docker Desktop does so for a stopped container, until the container is
    /// removed.
    pub fn still_holds_folder(&self, error: &str) -> Option<String> {
        let held = ["Permission denied", "resource busy"]
            .iter()
            .any(|cause| error.contains(cause));
        (held
            && self.runtime.shares_folders_with_a_vm()
            && self.exists_under_any_name().unwrap_or(false))
        .then(|| {
            format!(
                "The session's folder could not be moved, probably because its stopped sandbox \
                 container still holds it. AoE kept both. To go on, AoE has to stop and remove \
                 the container. {REMOVAL_LOSS}"
            )
        })
    }

    /// Puts the containers in order at the start of a launch, whatever an earlier one left.
    /// `recorded` is the container id the session's row holds.
    pub(crate) fn recover_aside(&mut self, recorded: Option<&str>) -> Result<()> {
        self.aside = !self.asides()?.is_empty();
        if !self.aside {
            return Ok(());
        }
        if recorded.is_some() && self.is_running()? && recorded == Some(self.id()?.as_str()) {
            self.settle_aside();
        } else {
            self.restore_aside()?;
        }
        self.aside = !self.asides()?.is_empty();
        Ok(())
    }

    /// Takes a replaced container back, unless the one in its place has ever run: that one may
    /// be in use, so both stay.
    fn restore_aside(&self) -> Result<()> {
        if self.exists()? {
            if !self.runtime.never_started(&self.name)? {
                return Ok(());
            }
            self.remove(false).map_err(plainly(NOT_NAMED_BACK))?;
        }
        self.take_back(&Aside::Replaced)
    }

    fn take_back(&self, aside: &Aside) -> Result<()> {
        let from = aside.name(&self.name);
        if self.asides()?.contains(&from) {
            self.runtime
                .rename(&from, &self.name)
                .map_err(plainly(NOT_NAMED_BACK))?;
        }
        Ok(())
    }

    /// Takes back the unlabelled container that a switch away from `identity`, the session's
    /// agent again, set aside.
    pub(crate) fn take_back_built_for(&mut self, identity: String) -> Result<()> {
        self.take_back(&Aside::BuiltFor(identity))?;
        self.aside = !self.asides()?.is_empty();
        Ok(())
    }

    /// Undoes a switch to the agent that `identity` names, which found no container for it and
    /// whose agent never ran: removes the one built for it and takes a replaced one back.
    pub fn undo_switch(&self, identity: &str) -> Result<()> {
        if self.exists()? && self.agent_tool()?.as_deref() == Some(identity) {
            self.remove(true)?;
        }
        self.restore_aside()
    }

    /// Rolls back this launch's new guest only while it still owns the usual name. An agent
    /// label is not sufficient: the returned guest may use the very same agent.
    pub(crate) fn undo_created_over_aside(&self, id: &str) -> Result<()> {
        if self.exists()? {
            if self.id()? != id {
                return Err(DockerError::ContainerKept(
                    "The sandbox container changed meanwhile, so AoE kept both containers".into(),
                ));
            }
            self.remove_created(id).map_err(plainly(NOT_NAMED_BACK))?;
        }
        self.restore_aside()
    }

    /// Undoes a structured switch that was cut off before it was saved: removes the container
    /// it created, which ran only its agent, and takes the replaced one back. The session's row
    /// still names the replaced one (`recorded`), or the switch (`switch`). The caller knows
    /// that no worker runs.
    pub fn undo_unsaved(&self, recorded: Option<&str>, switch: Option<&str>) -> Result<()> {
        if !self.is_unsaved(switch)? && !self.replaced_is(recorded)? {
            return Ok(());
        }
        if self.exists()? {
            self.remove(true).map_err(plainly(NOT_NAMED_BACK))?;
        }
        self.take_back(&Aside::Replaced)
    }

    /// Whether `switch`, the unsaved switch the session's row holds, created the container. Its
    /// id does not say so: Apple Container gives a new one the id of the last.
    pub fn is_unsaved(&self, switch: Option<&str>) -> Result<bool> {
        Ok(switch.is_some()
            && self.exists()?
            && self.runtime.switch(&self.name)?.as_deref() == switch)
    }

    /// Whether `recorded`, the container id the session's row holds, is the replaced one.
    pub fn replaced_is(&self, recorded: Option<&str>) -> Result<bool> {
        let old = Aside::Replaced.name(&self.name);
        Ok(recorded.is_some()
            && self.asides()?.contains(&old)
            && recorded == Some(self.runtime.inspect_container_id(&old)?.as_str()))
    }

    /// Whether the session has a container that its row does not name (`recorded`), as an agent
    /// or provider switch that was cut off leaves one.
    pub fn is_unrecorded(&self, recorded: Option<&str>) -> Result<bool> {
        Ok(self.exists()? && recorded != Some(self.id()?.as_str()))
    }

    /// Leaves the replaced container alone when the row still names it (`recorded`), or the
    /// switch that built the one in its place (`switch`): that switch has yet to record its
    /// container, so this launch may only use it.
    pub(crate) fn leave_unsaved(
        &mut self,
        recorded: Option<&str>,
        switch: Option<&str>,
    ) -> Result<bool> {
        let unsaved = self.is_unsaved(switch)? || self.aside && self.replaced_is(recorded)?;
        if unsaved {
            self.aside = false;
        }
        Ok(unsaved)
    }

    /// Whether this launch has a container that is set aside to settle.
    pub fn has_aside(&self) -> bool {
        self.aside
    }

    /// Refuses a container that did not stay up after its start while another one is aside:
    /// it may never have worked.
    pub(crate) fn ensure_up_over_aside(&self) -> Result<()> {
        if self.aside && !self.is_running()? {
            return Err(two_containers(&self.name, &self.asides()?));
        }
        Ok(())
    }

    /// Frees the container's name for a new one. Refuses a running container.
    pub(crate) fn set_aside(&mut self, aside: &Aside) -> Result<()> {
        self.ensure_replaceable()?;
        self.rename_aside(aside, |text, error| plainly(text)(error))
    }

    /// `tell` maps a failure of the runtime, given the text a user would read.
    fn rename_aside(
        &mut self,
        aside: &Aside,
        tell: impl Fn(&'static str, DockerError) -> DockerError,
    ) -> Result<()> {
        let to = aside.name(&self.name);
        self.runtime
            .rename(&self.name, &to)
            .map_err(|error| tell(NOT_SET_ASIDE, error))?;
        // A rename does not refuse a container that came up since it was seen stopped.
        match self.runtime.is_container_running(&to) {
            Ok(false) => {
                self.aside = true;
                Ok(())
            }
            running => {
                self.runtime
                    .rename(&to, &self.name)
                    .map_err(|error| tell(NOT_NAMED_BACK, error))?;
                running.map_err(|error| tell(NOT_SET_ASIDE, error))?;
                Err(DockerError::ContainerKept(
                    "The sandbox container was started meanwhile, so AoE kept it. Stop it, then \
                     try again"
                        .into(),
                ))
            }
        }
    }

    /// [`Self::set_aside`] once the mounts are outdated: whatever container the session has must
    /// not run on its old mounts again. A failure of the runtime comes back as it is, since a
    /// store migration tells one that cannot answer from a local fault.
    pub(crate) fn retire(&mut self) -> Result<()> {
        if self.exists()? {
            if !self.runtime.supports_rename() {
                if self.keep.contains(&self.id()?) {
                    return Err(self.returned_container_recovery());
                }
                return Err(DockerError::CannotReplace(format!(
                    "The session needs a new sandbox container. {} cannot keep the old one until \
                     the new one works, so AoE left the old one in place. To go on, {RECREATE}. \
                     That deletes the files the session wrote outside its mounts",
                    self.runtime.base.name
                )));
            }
            self.ensure_replaceable()?;
            return self.rename_aside(&Aside::Retired, |_, error| error);
        }
        let retired = Aside::Retired.name(&self.name);
        for name in self.asides()? {
            if name != retired {
                self.runtime.rename(&name, &retired)?;
            }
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
                if self.is_running().map_err(plainly(NOT_CHECKED))? {
                    return Ok((id, created));
                }
                if created {
                    if let Err(error) = self.remove_created(&id) {
                        tracing::warn!(target: "containers.runtime", name = %self.name, %error,
                            "could not remove the new container, which stopped right away");
                    }
                }
                tracing::warn!(target: "containers.runtime", name = %self.name, image = %self.image,
                    "the new container stopped right after it started; run its image by hand to see why");
                DockerError::ContainerKept(STOPPED_AT_ONCE.into())
            }
            Err(error) => plainly(NOT_CREATED)(error),
        };
        if let Err(error) = self.restore_aside() {
            tracing::warn!(target: "containers.runtime", name = %self.name, %error,
                "could not take the replaced container back; the next launch tries again");
        }
        Err(error)
    }

    /// Removes the replaced container, once the session's row records the new one and that one
    /// is seen running. Otherwise it stays for the next launch.
    pub fn settle_aside(&self) {
        if !self.aside {
            return;
        }
        if self.keep.is_empty() || !self.runtime.supports_rename() {
            let running = self.is_running();
            if !matches!(running, Ok(true)) {
                tracing::warn!(target: "containers.runtime", name = %self.name, ?running,
                    "keeping the replaced container: the new one is not seen running");
                return;
            }
        }
        match self.remove_asides(true, &self.keep, &mut false) {
            // A kept one may still hold the volumes.
            Ok(true) => {}
            Ok(false) => self.reclaim_stranded_volumes(),
            Err(error) => tracing::warn!(target: "containers.runtime", name = %self.name, %error,
                "could not remove the replaced container; the next launch tries again"),
        }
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
            return self.remove_asides(true, &[], &mut false).map(|_| ());
        }
        self.restore_aside()
    }

    /// Record removals even on error. On success, report whether any kept guest remains.
    fn remove_asides(&self, force: bool, keep: &[String], removed: &mut bool) -> Result<bool> {
        if !keep.is_empty() && self.runtime.supports_rename() {
            // Settlement must not check one ID for protection and then remove whatever
            // holds its name. Pin the route for both the check and the removal as well.
            let (route, _) = RuntimeExecutionSnapshot::capture(&self.runtime)
                .and_then(RuntimeExecutionSnapshot::for_slot_mutation)
                .map_err(|error| DockerError::InspectFailed(error.to_string()))?;
            let executable = SlotExecutable::read(&route)?;
            let slots = route.container_slots(&self.name)?;
            let Some(running) = slots.usual else {
                return Ok(true); // No replacement ready; do not reclaim volumes either.
            };
            if !route.is_running(&running)? {
                return Ok(true);
            }
            let mut kept = false;
            for (_, id) in slots.asides {
                if keep.contains(&id) {
                    kept = true;
                    continue;
                }
                if !executable.matches(&route) {
                    return Err(DockerError::InspectFailed(
                        "sandbox runtime client changed during settlement".into(),
                    ));
                }
                *removed |= route.remove_slot(&id, force)?;
            }
            return Ok(kept);
        }
        for aside in self.asides()? {
            match self.runtime.remove(&aside, force) {
                Ok(()) => *removed = true,
                Err(DockerError::ContainerNotFound(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }

    /// Removes the container and any it replaced.
    pub(super) fn remove_every_name(&self, force: bool) -> Teardown {
        self.remove_every_name_recording(force, &mut false)
    }

    fn remove_every_name_recording(&self, force: bool, removed: &mut bool) -> Teardown {
        let mut removed_here = match super::classify_removal(self.remove(force)) {
            Teardown::Removed => true,
            Teardown::AlreadyGone => false,
            failure @ Teardown::Failed(_) => return failure,
        };
        let cleanup = self.remove_asides(force, &[], &mut removed_here);
        *removed |= removed_here;
        match cleanup {
            Ok(_) if removed_here => Teardown::Removed,
            Ok(_) => Teardown::AlreadyGone,
            Err(error) => Teardown::Failed(error),
        }
    }
}
