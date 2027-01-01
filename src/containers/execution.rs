//! Runtime endpoints, inspected mounts, and transport for a checked launch.

use serde_json::Value;

use super::runtime::RuntimeKind;
use super::ContainerRuntime;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RuntimeExecutionSnapshot {
    pub kind: crate::session::ContainerRuntimeName,
    pub program: std::path::PathBuf,
    pub(crate) cwd: std::path::PathBuf,
    pub endpoint: String,
    pub(crate) local_mounts: bool,
    pub(crate) routing: Vec<(String, Option<String>)>,
    /// Frozen transport flags for the inspected Docker endpoint.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) global_arguments: Vec<String>,
}

#[cfg(test)]
pub(crate) fn persisted_sample() -> Value {
    serde_json::json!({
        "kind": "docker",
        "program": "/usr/bin/docker",
        "cwd": "/work",
        "endpoint": "unix:///var/run/docker.sock",
        "local_mounts": true,
        "routing": [["DOCKER_HOST", "unix:///var/run/docker.sock"]],
        "global_arguments": ["--debug"],
    })
}

/// For asking a recorded endpoint about a container, which may be gone for good. Well under the
/// 15 s a client waits for a rename or a restore, so it gets the question and not a timeout.
const RECORDED_PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Seconds of stop grace on a recorded endpoint, so a slow container stops inside the budget.
const RECORDED_STOP_GRACE: &str = "5";

/// For everything a stop does on a recorded endpoint, so its report beats the client's 15 s.
pub(crate) const RECORDED_STOP_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// Where a local Podman keeps its containers. An edit of `containers.conf` or `storage.conf`
/// changes it under an unchanged environment, so a pin records it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PodmanStore {
    pub(crate) graph_root: String,
    pub(crate) run_root: String,
    pub(crate) driver: String,
    /// Driver options, replayed with the other three: those drop the ones in `storage.conf`.
    #[serde(default)]
    pub(crate) options: Vec<String>,
}

impl PodmanStore {
    pub(crate) fn has_identity(&self) -> bool {
        [&self.graph_root, &self.run_root, &self.driver]
            .into_iter()
            .all(|field| !field.trim().is_empty())
    }

    /// Options say how a store is mounted, not which one it is.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        (&self.graph_root, &self.run_root, &self.driver)
            == (&other.graph_root, &other.run_root, &other.driver)
    }

    fn arguments(&self) -> Vec<String> {
        let mut arguments = [
            "--root",
            &self.graph_root,
            "--runroot",
            &self.run_root,
            "--storage-driver",
            &self.driver,
        ]
        .map(str::to_owned)
        .to_vec();
        for option in &self.options {
            arguments.extend(["--storage-opt".to_owned(), option.clone()]);
        }
        arguments
    }
}

/// `podman info`'s `GraphOptions` as `--storage-opt` values.
fn storage_options(options: &Value) -> Vec<String> {
    let mut options: Vec<_> = options
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, value)| {
            // A mount program is reported with its version, under `Executable`.
            let value = value
                .as_str()
                .or_else(|| value.get("Executable")?.as_str())?;
            Some(format!("{key}={value}"))
        })
        .collect();
    options.sort();
    options
}

impl crate::session::SandboxPin {
    /// Whether the configured runtime does not reach the pinned container.
    pub fn is_elsewhere(&self) -> bool {
        self.resolve().0
    }

    /// Whether the configured runtime does not reach the pinned container, and the runtime to
    /// reach it with. Each store is asked for once.
    pub fn resolve(&self) -> (bool, RuntimeExecutionSnapshot) {
        let Some(store) = &self.store else {
            return (self.runtime.is_elsewhere(), self.runtime.clone());
        };
        let ambient = RuntimeExecutionSnapshot::capture(&super::get_container_runtime())
            .ok()
            .filter(|ambient| {
                ambient.kind == self.runtime.kind && ambient.endpoint == self.runtime.endpoint
            });
        let same = |key: &&str| {
            ambient
                .as_ref()
                .is_some_and(|ambient| self.runtime.value(key) == ambient.value(key))
        };
        let same_store_env = PODMAN_STORE_KEYS.iter().all(same);
        let configured = ambient.as_ref().and_then(|ambient| ambient.podman_store());
        let elsewhere = ambient.is_none()
            || configured
                .as_ref()
                // An unchanged environment does not prove that the configured store is still
                // the saved one: storage.conf may have changed since launch.
                .is_none_or(|now| !store.is_same(now));
        let recorded = if same_store_env && same(&"XDG_RUNTIME_DIR") {
            configured
        } else {
            self.runtime.podman_store()
        };
        let mut runtime = self.runtime.clone();
        // Replay the saved store unless this route positively identified it. An ordinary
        // inspect on an unidentified store cannot establish that the saved container is gone.
        if recorded.is_none_or(|now| !store.is_same(&now)) {
            runtime.global_arguments.extend(store.arguments());
        }
        (elsewhere, runtime)
    }

    /// Structured Stop already knows the target. Comparing with the configured runtime is
    /// unnecessary, and its probes could spend the budget before the saved runtime gets a turn.
    pub(crate) fn stop_recorded(&self, deadline: std::time::Instant) -> anyhow::Result<()> {
        if self.runtime.kind != crate::session::ContainerRuntimeName::Podman
            || self.runtime.endpoint != "local://podman"
        {
            return self
                .runtime
                .stop_container_elsewhere(&self.container_id, deadline)
                .map(drop);
        }
        let mut recorded = self.runtime.clone();
        recorded.global_arguments.push("--remote=false".into());
        if let Some(store) = &self.store {
            recorded.global_arguments.extend(store.arguments());
            return recorded
                .stop_container_elsewhere(&self.container_id, deadline)
                .map(drop);
        }
        // A legacy pin did not record the store. Only a positive match for its immutable
        // ID can authorize a stop; absence in the store selected now says nothing.
        let args = ["container", "inspect", "-f", "{{.ID}}", &self.container_id].map(str::to_owned);
        let until = deadline.min(std::time::Instant::now() + RECORDED_PROBE_LIMIT);
        let observed = recorded
            .runtime()
            .base
            .probe_output_until(&mut recorded.command(&args), until)?;
        anyhow::ensure!(
            observed.status.success()
                && std::str::from_utf8(&observed.stdout)?.trim() == self.container_id,
            "could not verify the legacy Podman container on its recorded route"
        );
        anyhow::ensure!(
            recorded.stop_container_elsewhere(&self.container_id, deadline)?,
            "the legacy Podman container could no longer be verified at stop"
        );
        Ok(())
    }
}

/// The routing keys that pick which store a local Podman uses.
const PODMAN_STORE_KEYS: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "CONTAINERS_STORAGE_CONF",
];

const RUNTIME_ROUTING_KEYS: &[&str] = &[
    "HOME",
    "PATH",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "DOCKER_HOST",
    "DOCKER_CONTEXT",
    "DOCKER_CONFIG",
    "DOCKER_TLS",
    "DOCKER_TLS_VERIFY",
    "DOCKER_CERT_PATH",
    "CONTAINER_HOST",
    "CONTAINER_CONNECTION",
    "CONTAINER_SSHKEY",
    "CONTAINERS_CONF",
    "CONTAINERS_CONF_OVERRIDE",
    "CONTAINERS_CONF_MODULES",
    "CONTAINERS_STORAGE_CONF",
    "SSH_AUTH_SOCK",
];

impl RuntimeExecutionSnapshot {
    fn runtime(&self) -> ContainerRuntime {
        match self.kind {
            crate::session::ContainerRuntimeName::Docker => ContainerRuntime::docker(),
            crate::session::ContainerRuntimeName::Podman => ContainerRuntime::podman(),
            crate::session::ContainerRuntimeName::AppleContainer => {
                ContainerRuntime::apple_container()
            }
        }
    }

    /// [`Self::runtime`] with the short limit, for questions about a container's state.
    fn asking(&self) -> ContainerRuntime {
        let mut runtime = self.runtime();
        runtime.base.probe_limit = RECORDED_PROBE_LIMIT;
        runtime
    }

    fn value(&self, key: &str) -> Option<&str> {
        self.routing
            .iter()
            .find(|(name, _)| name == key)
            .and_then(|(_, value)| value.as_deref())
            .filter(|value| !value.is_empty())
    }

    fn set(&mut self, key: &str, value: Option<String>) {
        let entry = self
            .routing
            .iter_mut()
            .find(|(name, _)| name == key)
            .expect("runtime routing key is declared");
        entry.1 = value;
    }

    pub(crate) fn same_endpoint(&self, other: &Self) -> bool {
        self.kind == other.kind && self.endpoint == other.endpoint
    }

    /// Whether the configured runtime does not reach this endpoint.
    pub fn is_elsewhere(&self) -> bool {
        let Ok(ambient) = Self::capture(&super::get_container_runtime()) else {
            return true;
        };
        if !ambient.same_endpoint(self) {
            return true;
        }
        // `local://podman` names no store: the environment picks it.
        if self.endpoint != "local://podman"
            || PODMAN_STORE_KEYS
                .iter()
                .all(|key| self.value(key) == ambient.value(key))
        {
            return false;
        }
        // With today's program and folder: the recorded ones may be gone.
        let mut saved = ambient.clone();
        for key in PODMAN_STORE_KEYS {
            saved.set(key, self.value(key).map(str::to_owned));
        }
        saved.podman_store().is_none_or(|store| {
            ambient
                .podman_store()
                .is_none_or(|now| now.graph_root != store.graph_root)
        })
    }

    /// The store this route reaches, when it is a local Podman that answers.
    pub(crate) fn podman_store(&self) -> Option<PodmanStore> {
        if self.endpoint != "local://podman" {
            return None;
        }
        let format = "{{.Store.GraphRoot}}\n{{.Store.RunRoot}}\n{{.Store.GraphDriverName}}\n\
                      {{json .Store.GraphOptions}}";
        let args = ["info", "--format", format].map(str::to_owned);
        let runtime = self.asking();
        let output = runtime.base.probe_output(&mut self.command(&args)).ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        let mut lines = text.lines().map(str::to_owned);
        let store = PodmanStore {
            graph_root: lines.next()?,
            run_root: lines.next()?,
            driver: lines.next()?,
            options: storage_options(&serde_json::from_str(&lines.next()?).ok()?),
        };
        output.status.success().then_some(store)
    }

    /// Freeze the local Podman store as well as transport. Its config can change without
    /// changing the endpoint string or the runtime environment.
    pub(crate) fn for_slot_mutation(mut self) -> anyhow::Result<(Self, Option<PodmanStore>)> {
        use anyhow::Context as _;
        if self.endpoint != "local://podman" {
            return Ok((self, None));
        }
        self.global_arguments.push("--remote=false".into());
        let store = self
            .podman_store()
            .filter(PodmanStore::has_identity)
            .context("could not verify the local Podman store")?;
        self.global_arguments.extend(store.arguments());
        Ok((self, Some(store)))
    }

    /// Inventory on one resolved execution route. A listing that disagrees with inspect is
    /// not consent to remove the listed name or prune its saved identity.
    pub(crate) fn container_slots(
        &self,
        name: &str,
    ) -> super::error::Result<super::aside::ContainerSlots> {
        use super::error::DockerError;
        let runtime = self.asking();
        let mut asides = super::aside::list(&runtime, &mut self.command(&[]), name)?
            .into_iter()
            .map(|aside| {
                let id =
                    runtime.inspect_container_id_with_command(&aside, &mut self.command(&[]))?;
                Ok((aside, id))
            })
            .collect::<super::error::Result<Vec<_>>>()?;
        asides.sort_unstable();
        asides.dedup();
        let usual = self.slot_id(name)?;
        if asides.iter().enumerate().any(|(i, (_, id))| {
            usual.as_ref() == Some(id) || asides[..i].iter().any(|(_, seen)| seen == id)
        }) {
            return Err(DockerError::InspectFailed(
                "sandbox slot changed during inspection".into(),
            ));
        }
        Ok(super::aside::ContainerSlots { usual, asides })
    }

    pub(crate) fn slot_id(&self, name: &str) -> super::error::Result<Option<String>> {
        use super::error::DockerError;
        let runtime = self.asking();
        let id = runtime.inspect_container_id_with_command(name, &mut self.command(&[]));
        let exists = || runtime.does_container_exist_with_command(name, &mut self.command(&[]));
        match id {
            Ok(id) if runtime.kind != RuntimeKind::AppleContainer => Ok(Some(id)),
            Ok(id) if id == name && exists()? => Ok(Some(id)),
            Err(DockerError::ContainerNotFound(_)) if !exists()? => Ok(None),
            Ok(_) | Err(DockerError::ContainerNotFound(_)) => Err(DockerError::InspectFailed(
                "sandbox identity and existence probes disagreed".into(),
            )),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn inspect_slot(
        &self,
        id: &str,
    ) -> super::error::Result<Option<super::InspectedContainer>> {
        self.asking()
            .inspect_container_using(id, || self.command(&[]))
    }

    pub(crate) fn slot_workdir(&self, id: &str) -> Option<String> {
        self.asking()
            .container_working_dir_using(id, &mut self.command(&[]))
    }

    /// Removes the selected ID, never a later occupant of its Docker/Podman name. Apple
    /// speaks only in names; callers must have rechecked its route and name first.
    pub(crate) fn remove_slot(&self, id: &str, force: bool) -> super::error::Result<bool> {
        use super::error::DockerError;
        match self
            .runtime()
            .base
            .remove_with_command(id, force, &mut self.command(&[]))
        {
            Ok(()) => Ok(true),
            Err(DockerError::ContainerNotFound(_)) if matches!(self.slot_id(id), Ok(None)) => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn is_running(&self, name: &str) -> super::error::Result<bool> {
        self.asking()
            .is_container_running_with_command(name, &mut self.command(&[]))
            .map_err(|error| self.unreachable(error))
    }

    /// The runtime's name, with its address when it has one a user can act on.
    pub(crate) fn place(&self) -> String {
        let runtime = self.runtime().display_name();
        if self.endpoint.starts_with("local://") {
            runtime.to_string()
        } else {
            format!("{runtime} at {}", self.endpoint)
        }
    }

    /// Replaces a failure to ask this endpoint with what the user can do about it.
    fn unreachable(&self, error: super::error::DockerError) -> super::error::DockerError {
        use super::error::DockerError;
        let no_answer = match &error {
            DockerError::NotInstalled | DockerError::DaemonNotRunning | DockerError::IoError(_) => {
                true
            }
            // How Docker words an `ssh://` or `tcp://` host it cannot connect to. A refused
            // SSH login comes in the same line.
            DockerError::InspectFailed(said) => {
                said.contains("error during connect")
                    && !said.to_lowercase().contains("permission denied")
            }
            _ => false,
        };
        match error {
            error if no_answer => {
                tracing::warn!(target: "containers.runtime", endpoint = %self.endpoint, %error,
                    "could not reach the pinned sandbox runtime");
                DockerError::PinnedUnreachable(format!(
                    "AoE could not reach {}, where this session's sandbox container was built, so \
                     it cannot stop that container. Nothing has changed yet. If you go on, the \
                     session gets a new container when it next starts. The old one stays there, \
                     with the files the session wrote outside its mounted folders. If it is still \
                     running, programs in it can keep changing this session's folder. To avoid \
                     that, start {} there, then try again.",
                    self.place(),
                    self.runtime().display_name(),
                ))
            }
            DockerError::PermissionDenied | DockerError::InspectFailed(_) => {
                tracing::warn!(target: "containers.runtime", endpoint = %self.endpoint, %error,
                    "could not query the pinned sandbox runtime");
                DockerError::PinnedRefused(format!(
                    "AoE could not reach {}, where this session's sandbox container was built. \
                     Nothing has changed. Check that {} is running there and that you can use it, \
                     then try again.",
                    self.place(),
                    self.runtime().display_name(),
                ))
            }
            error => error,
        }
    }

    /// Whether this endpoint has a container under any of `name`'s names.
    pub(crate) fn exists_under_any_name(&self, name: &str) -> super::error::Result<bool> {
        let mut runtime = self.asking();
        let deadline = std::time::Instant::now() + RECORDED_PROBE_LIMIT;
        let exists = || -> super::error::Result<bool> {
            if runtime.does_container_exist_with_command(name, &mut self.command(&[]))? {
                return Ok(true);
            }
            runtime.base.probe_limit =
                deadline.saturating_duration_since(std::time::Instant::now());
            Ok(!super::aside::list(&runtime, &mut self.command(&[]), name)?.is_empty())
        };
        let mut exists = exists;
        exists().map_err(|error| self.unreachable(error))
    }

    pub(crate) fn command(&self, args: &[String]) -> std::process::Command {
        let mut command = std::process::Command::new(&self.program);
        command
            .current_dir(&self.cwd)
            .args(&self.global_arguments)
            .args(args);
        for (key, value) in &self.routing {
            if let Some(value) = value {
                command.env(key, value);
            } else {
                command.env_remove(key);
            }
        }
        command
    }

    /// Stops container `id` on this endpoint; an absent container is already stopped.
    #[cfg(test)]
    pub(crate) fn stop_container(&self, id: &str) -> anyhow::Result<()> {
        self.runtime()
            .stop_using(id, None, |args| self.command(args))
            .map(drop)
    }

    /// Stops a container on a recorded endpoint within `deadline`. An endpoint that does not
    /// answer the first question in time is not asked to stop. `false` if the container is gone.
    pub(crate) fn stop_container_elsewhere(
        &self,
        id: &str,
        deadline: std::time::Instant,
    ) -> anyhow::Result<bool> {
        self.runtime()
            .stop_using(id, Some(deadline), |args| self.command(args))
    }

    /// Deletes exactly the stopped container `id`, whatever holds the session's names. `false`
    /// when it is not there.
    pub fn remove_stopped_container(&self, id: &str) -> anyhow::Result<bool> {
        use super::error::DockerError;
        let asking = self.asking();
        let exists = || asking.does_container_exist_with_command(id, &mut self.command(&[]));
        if !exists()? {
            return Ok(false);
        }
        // Without force, so the runtime refuses one that is running.
        match self
            .runtime()
            .base
            .remove_with_command(id, false, &mut self.command(&[]))
        {
            Ok(()) | Err(DockerError::ContainerNotFound(_)) => Ok(true),
            // The engine can remove it and the command still fail.
            Err(error) if matches!(exists(), Ok(false)) => {
                tracing::warn!(target: "containers.runtime", %error, container = %id,
                    "removed the pinned sandbox container despite an error");
                Ok(true)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Checks that the recorded container is stopped, and with `release` deletes it: its folder
    /// has moved, so it must not run again. Without `remove`, which only the user's own consent
    /// sets, it is refused instead. `true` when there was one to delete.
    /// On failure, `aside_removed` records confirmed loss before the refusal, not loss of the pin.
    pub fn release_stopped_slot(
        &self,
        name: &str,
        id: &str,
        release: bool,
        remove: bool,
        aside_removed: &mut bool,
    ) -> anyhow::Result<bool> {
        self.check_and_release(name, id, release, remove, aside_removed)
            .map_err(
                |error| match error.downcast::<super::error::DockerError>() {
                    Ok(error) => self.unreachable(error).into(),
                    Err(error) => error,
                },
            )
    }

    fn check_and_release(
        &self,
        name: &str,
        id: &str,
        release: bool,
        remove: bool,
        aside_removed: &mut bool,
    ) -> anyhow::Result<bool> {
        use super::error::DockerError;
        let runtime = self.asking();
        let exists =
            |name: &str| runtime.does_container_exist_with_command(name, &mut self.command(&[]));
        let apple = runtime.kind == RuntimeKind::AppleContainer;
        let mut present = false;
        if !apple || exists(name)? {
            match runtime.inspect_container_id_with_command(name, &mut self.command(&[])) {
                Ok(observed) => {
                    anyhow::ensure!(observed == id, "sandbox container was replaced");
                    present = true;
                }
                Err(DockerError::ContainerNotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if apple && !exists(id)? {
            return Ok(false);
        }
        let running = || runtime.is_container_running_with_command(id, &mut self.command(&[]));
        anyhow::ensure!(!running()?, "sandbox container is running");
        let mut asides = super::aside::list(&runtime, &mut self.command(&[]), name)?;
        if !remove {
            // A retired one is lost already.
            let retired = super::aside::Aside::Retired.name(name);
            asides.retain(|aside| *aside != retired);
            if present || !asides.is_empty() {
                return Err(super::aside::needs_new_container().into());
            }
        }
        if !release {
            return Ok(false);
        }
        // The pinned one can be set aside: it goes after the other ones too.
        if !present && asides.len() > 1 {
            for index in 0..asides.len() {
                let name = &asides[index];
                if runtime.inspect_container_id_with_command(name, &mut self.command(&[]))? == id {
                    let pinned = asides.remove(index);
                    asides.push(pinned);
                    break;
                }
            }
        }
        // By id: another container can have taken the name since the check.
        let current = present.then_some(id);
        // A removal is not a question: it gets the full limit.
        let runtime = self.runtime();
        // The pinned one last: on an error, any earlier confirmed removal was an aside.
        let mut removed = false;
        for name in asides.iter().map(String::as_str).chain(current) {
            match runtime
                .base
                .remove_with_command(name, false, &mut self.command(&[]))
            {
                Ok(()) => removed = true,
                Err(DockerError::ContainerNotFound(_)) => {}
                // The engine can remove it and the command still fail, as when the answer
                // is lost.
                Err(error) if matches!(exists(name), Ok(false)) => {
                    removed = true;
                    tracing::warn!(target: "containers.runtime", %error, container = %name,
                        "removed a recorded sandbox container despite an error");
                }
                Err(error) => {
                    *aside_removed |= removed;
                    return Err(error.into());
                }
            }
        }
        Ok(present || !asides.is_empty())
    }

    pub(crate) fn container_exists(&self, id: &str) -> anyhow::Result<bool> {
        Ok(self
            .runtime()
            .does_container_exist_with_command(id, &mut self.command(&[]))?)
    }

    fn probe(&self, args: &[&str]) -> anyhow::Result<Vec<u8>> {
        const PROBE_LIMIT: usize = 2 * 1024 * 1024;
        let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let mut command = self.command(&args);
        let output = self.runtime().base.probe_output(&mut command)?;
        anyhow::ensure!(
            output.status.success(),
            "runtime context probe failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        anyhow::ensure!(
            output.stdout.len() <= PROBE_LIMIT,
            "{}, so AoE did not use its output",
            crate::process::printed_too_much(command.get_program(), PROBE_LIMIT)
        );
        Ok(output.stdout)
    }

    fn probe_json(&self, args: &[&str]) -> anyhow::Result<Value> {
        Ok(serde_json::from_slice(&self.probe(args)?)?)
    }

    fn validate_endpoint(endpoint: &str) -> anyhow::Result<()> {
        let authority = endpoint
            .split_once("://")
            .map(|(_, rest)| rest.split('/').next().unwrap_or_default());
        anyhow::ensure!(!authority.and_then(|authority| authority.split_once('@'))
            .is_some_and(|(user, _)| user.contains(':')),
            "managed runtime endpoints cannot embed credentials; use a configured transport identity");
        anyhow::ensure!(
            !endpoint.contains(['\n', '\r', '\0']),
            "invalid runtime endpoint"
        );
        Ok(())
    }

    pub fn capture(runtime: &ContainerRuntime) -> anyhow::Result<Self> {
        Self::capture_with(runtime, &[])
    }

    /// `overrides` replace the ambient value of a routing key, as a child env does.
    pub(crate) fn capture_with(
        runtime: &ContainerRuntime,
        overrides: &[(String, String)],
    ) -> anyhow::Result<Self> {
        use crate::session::ContainerRuntimeName as Name;
        let routing = RUNTIME_ROUTING_KEYS
            .iter()
            .map(|key| {
                if let Some((_, value)) = overrides.iter().find(|(name, _)| name == key) {
                    return Ok(((*key).to_owned(), Some(value.clone())));
                }
                let value = std::env::var_os(key)
                    .map(|value| {
                        value.into_string().map_err(|_| {
                            anyhow::anyhow!("runtime routing variable {key} is not UTF-8")
                        })
                    })
                    .transpose()?;
                Ok(((*key).to_owned(), value))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let path = routing
            .iter()
            .find(|(key, _)| key == "PATH")
            .and_then(|(_, value)| value.as_deref());
        let cwd = std::env::current_dir()?;
        let program = which::which_in(runtime.base.binary, path, &cwd)?;
        anyhow::ensure!(
            program.to_str().is_some(),
            "runtime executable path is not UTF-8"
        );
        let mut snapshot = Self {
            kind: match runtime.kind {
                RuntimeKind::Docker => Name::Docker,
                RuntimeKind::Podman => Name::Podman,
                RuntimeKind::AppleContainer => Name::AppleContainer,
            },
            program,
            cwd,
            endpoint: String::new(),
            local_mounts: false,
            routing,
            global_arguments: Vec::new(),
        };
        match snapshot.kind {
            Name::Docker => {
                if snapshot.value("DOCKER_CONTEXT").is_none()
                    && snapshot.value("DOCKER_HOST").is_some()
                {
                    snapshot.endpoint = snapshot.value("DOCKER_HOST").unwrap().to_owned();
                } else {
                    let context =
                        snapshot.probe_json(&["context", "inspect", "--format", "{{json .}}"])?;
                    snapshot.endpoint = context
                        .pointer("/Endpoints/docker/Host")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow::anyhow!("Docker context has no resolved endpoint"))?
                        .to_owned();
                    if context.get("Name").and_then(Value::as_str) != Some("default") {
                        snapshot.set("DOCKER_TLS", None);
                        snapshot.set("DOCKER_TLS_VERIFY", None);
                        snapshot.set("DOCKER_CERT_PATH", None);
                        let material = context.pointer("/TLSMaterial/docker");
                        let files = material.and_then(Value::as_array);
                        let skip = context
                            .pointer("/Endpoints/docker/SkipTLSVerify")
                            .and_then(Value::as_bool)
                            == Some(true);
                        if material.is_some() || skip {
                            snapshot.global_arguments.push("--tls".to_owned());
                            snapshot
                                .global_arguments
                                .push(format!("--tlsverify={}", !skip));
                            for (flag, file) in [
                                ("--tlscacert", "ca.pem"),
                                ("--tlscert", "cert.pem"),
                                ("--tlskey", "key.pem"),
                            ] {
                                let declared = files.is_some_and(|files| {
                                    files.iter().any(|entry| entry.as_str() == Some(file))
                                });
                                let path = if declared {
                                    let directory = context
                                        .pointer("/Storage/TLSPath")
                                        .and_then(Value::as_str)
                                        .ok_or_else(|| {
                                            anyhow::anyhow!(
                                                "Docker context has no TLS storage path"
                                            )
                                        })?;
                                    let path =
                                        std::path::Path::new(directory).join("docker").join(file);
                                    anyhow::ensure!(
                                        path.is_file(),
                                        "Docker context TLS file is missing: {}",
                                        path.display()
                                    );
                                    path.to_str()
                                        .ok_or_else(|| {
                                            anyhow::anyhow!("Docker TLS path is not UTF-8")
                                        })?
                                        .to_owned()
                                } else {
                                    // Empty paths disable Docker's ambient certificate defaults.
                                    String::new()
                                };
                                snapshot.global_arguments.push(format!("{flag}={path}"));
                            }
                        }
                    }
                }
                Self::validate_endpoint(&snapshot.endpoint)?;
                snapshot.set("DOCKER_HOST", Some(snapshot.endpoint.clone()));
                snapshot.set("DOCKER_CONTEXT", None);
                snapshot.local_mounts =
                    snapshot
                        .endpoint
                        .strip_prefix("unix://")
                        .is_some_and(|socket| {
                            let socket = std::path::Path::new(socket);
                            ["/var/run/docker.sock", "/run/docker.sock"]
                                .iter()
                                .any(|known| socket == std::path::Path::new(known))
                                || snapshot.value("XDG_RUNTIME_DIR").is_some_and(|dir| {
                                    socket == std::path::Path::new(dir).join("docker.sock")
                                })
                                || snapshot.value("HOME").is_some_and(|home| {
                                    [".docker/run/docker.sock", ".docker/desktop/docker.sock"]
                                        .iter()
                                        .any(|suffix| {
                                            socket == std::path::Path::new(home).join(suffix)
                                        })
                                })
                        });
            }
            Name::Podman => {
                let remote = snapshot
                    .probe_json(&["info", "--format", "{{json .Host.ServiceIsRemote}}"])?
                    .as_bool()
                    .ok_or_else(|| {
                        anyhow::anyhow!("Podman did not establish transport locality")
                    })?;
                if !remote {
                    snapshot.endpoint = "local://podman".into();
                    snapshot.local_mounts = true;
                } else {
                    if let Some(endpoint) = snapshot.value("CONTAINER_HOST") {
                        snapshot.endpoint = endpoint.to_owned();
                    } else {
                        let connections = snapshot.probe_json(&[
                            "system",
                            "connection",
                            "list",
                            "--format",
                            "json",
                        ])?;
                        let selected = connections
                            .as_array()
                            .and_then(|connections| {
                                connections.iter().find(|connection| {
                                    match snapshot.value("CONTAINER_CONNECTION") {
                                        Some(name) => {
                                            connection.get("Name").and_then(Value::as_str)
                                                == Some(name)
                                        }
                                        None => {
                                            connection.get("Default").and_then(Value::as_bool)
                                                == Some(true)
                                        }
                                    }
                                })
                            })
                            .ok_or_else(|| {
                                anyhow::anyhow!("Podman connection endpoint is not established")
                            })?;
                        snapshot.endpoint = selected
                            .get("URI")
                            .and_then(Value::as_str)
                            .ok_or_else(|| anyhow::anyhow!("Podman connection has no URI"))?
                            .to_owned();
                        if snapshot.value("CONTAINER_SSHKEY").is_none() {
                            snapshot.set(
                                "CONTAINER_SSHKEY",
                                selected
                                    .get("Identity")
                                    .and_then(Value::as_str)
                                    .filter(|value| !value.is_empty())
                                    .map(str::to_owned),
                            );
                        }
                    }
                    Self::validate_endpoint(&snapshot.endpoint)?;
                    snapshot.set("CONTAINER_HOST", Some(snapshot.endpoint.clone()));
                    snapshot.set("CONTAINER_CONNECTION", None);
                }
            }
            Name::AppleContainer => {
                snapshot.endpoint = "local://apple-container".into();
                snapshot.local_mounts = true;
            }
        }
        Ok(snapshot)
    }

    pub(crate) fn exec(&self, name: &str, cwd: &str, args: &[String]) -> std::process::Command {
        let argv = self.runtime().build_exec_argv(name, cwd, args);
        self.command(&argv[1..])
    }

    /// Runs `args` in container `name` with stdin closed, killing it after `timeout`.
    pub(crate) fn exec_output(
        &self,
        name: &str,
        args: &[String],
        timeout: std::time::Duration,
    ) -> anyhow::Result<std::process::Output> {
        use anyhow::Context as _;

        let mut command = self.exec(name, "", args);
        command.stdin(std::process::Stdio::null());
        crate::process::run_with_timeout(&mut command, timeout)?
            .with_context(|| format!("container exec timed out after {}s", timeout.as_secs()))
    }

    pub(crate) fn exec_with_env_file(
        &self,
        name: &str,
        cwd: &str,
        args: &[String],
        env_file: &std::path::Path,
    ) -> std::process::Command {
        let mut argv = self.runtime().build_exec_argv(name, cwd, args);
        let container_index = argv
            .iter()
            .position(|argument| argument == name)
            .expect("exec argv includes its container");
        argv.splice(
            container_index..container_index,
            [
                "--env-file".to_owned(),
                env_file.to_string_lossy().into_owned(),
            ],
        );
        self.command(&argv[1..])
    }

    pub(crate) fn exec_shell_command(
        &self,
        name: &str,
        options: Option<&str>,
        command: &str,
        interactive: bool,
    ) -> String {
        let runtime = self.runtime();
        let command = runtime.exec_command(name, options, command, interactive);
        format!(
            "{}{}{}",
            crate::session::environment::shell_escape(
                self.program.to_str().expect("validated runtime path")
            ),
            self.global_arguments
                .iter()
                .map(|arg| format!(
                    " {}",
                    crate::session::environment::shell_escape_script_word(arg)
                ))
                .collect::<String>(),
            command
                .strip_prefix(runtime.base.binary)
                .expect("runtime command starts with its binary")
        )
    }

    pub(crate) fn canonical_path(
        &self,
        name: &str,
        path: &std::path::Path,
    ) -> anyhow::Result<std::path::PathBuf> {
        anyhow::ensure!(path.is_absolute(), "container path must be absolute");
        let path = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("container path is not UTF-8"))?;
        let script = r#"PATH=/usr/bin:/bin; export PATH
if [ -e "$1" ] || [ -L "$1" ]; then exec readlink -f -- "$1"; fi
p=$1; suffix=
while [ ! -d "$p" ]; do
  [ ! -L "$p" ] || exit 1
  suffix=/${p##*/}$suffix
  p=${p%/*}; [ -n "$p" ] || p=/
done
cd -P -- "$p" || exit 1
printf '%s%s\n' "$PWD" "$suffix""#;
        let args = ["/bin/sh", "-c", script, "aoe-path", path].map(str::to_owned);
        let output = self
            .runtime()
            .base
            .probe_output(&mut self.exec(name, "/", &args))?;
        anyhow::ensure!(
            output.status.success(),
            "container path could not be resolved"
        );
        let output = String::from_utf8(output.stdout)?;
        let path = std::path::PathBuf::from(output.strip_suffix('\n').unwrap_or(&output));
        anyhow::ensure!(
            path.is_absolute(),
            "container path resolver returned a relative path"
        );
        Ok(path)
    }

    /// Whether `path` exists inside the container, symlinks included. A path under an
    /// unsearchable directory is an error, not absent.
    pub(crate) fn path_exists(&self, name: &str, path: &std::path::Path) -> anyhow::Result<bool> {
        anyhow::ensure!(path.is_absolute(), "container path must be absolute");
        let path = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("container path is not UTF-8"))?;
        let script = r#"PATH=/usr/bin:/bin; export PATH
p=$1
while [ ! -e "$p" ] && [ ! -L "$p" ]; do p=${p%/*}; [ -n "$p" ] || p=/; done
[ "$p" = "$1" ] && exit 0
if [ -d "$p" ] && [ ! -x "$p" ]; then exit 4; fi
exit 3"#;
        let args = ["/bin/sh", "-c", script, "aoe-path", path].map(str::to_owned);
        let output = self
            .runtime()
            .base
            .probe_output(&mut self.exec(name, "/", &args))?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(3) => Ok(false),
            _ => anyhow::bail!("container path could not be probed"),
        }
    }
}

impl ContainerRuntime {
    /// `false` when there is no such container.
    fn stop_using(
        &self,
        id: &str,
        deadline: Option<std::time::Instant>,
        command: impl Fn(&[String]) -> std::process::Command,
    ) -> anyhow::Result<bool> {
        // Absolute, so that preparing a command cannot start it after `deadline`.
        let until = |limit: std::time::Duration| {
            let own = std::time::Instant::now() + limit;
            deadline.map_or(own, |deadline| own.min(deadline))
        };
        let mut answered = None;
        let mut args = super::runtime_base::stop_args_for(id, |args, timeout| {
            let timeout = match answered {
                None if deadline.is_some() => RECORDED_PROBE_LIMIT,
                _ => timeout,
            };
            let output = self
                .base
                .probe_output_until(&mut command(args), until(timeout));
            answered.get_or_insert(output.is_ok());
            output.ok()
        });
        anyhow::ensure!(
            deadline.is_none() || answered != Some(false),
            "stop not sent: the runtime did not answer"
        );
        if deadline.is_some() && !args.iter().any(|arg| arg == "-t") {
            args.splice(1..1, ["-t", RECORDED_STOP_GRACE].map(str::to_owned));
        }
        let output = self
            .base
            .probe_output_until(&mut command(&args), until(self.base.probe_limit))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::ensure!(
            output.status.success() || self.base.is_not_found(&stderr),
            "stop failed: {}",
            stderr.trim()
        );
        Ok(output.status.success())
    }

    /// Structured Stop's best-effort configured slot. Check the ID and switch label from the
    /// same observation, and use that ID so a later name rebind cannot redirect Docker/Podman.
    pub(crate) fn stop_configured_slot(
        &self,
        name: &str,
        deadline: std::time::Instant,
        selects: impl FnOnce(&str, Option<&str>) -> bool,
    ) -> anyhow::Result<()> {
        use super::container_interface::SWITCH_LABEL;

        let mut inspect = self.base.command();
        let apple = self.kind == RuntimeKind::AppleContainer;
        if apple {
            inspect.args(["inspect", name]);
        } else {
            let format =
                format!(r#"{{{{.Id}}}}|{{{{json (index .Config.Labels "{SWITCH_LABEL}")}}}}"#);
            inspect.args(["container", "inspect", "-f", &format, name]);
        }
        let probe_deadline = deadline.min(std::time::Instant::now() + RECORDED_PROBE_LIMIT);
        let output = self.base.probe_output_until(&mut inspect, probe_deadline)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            self.base.classify_probe_failure(&stderr)?;
            return Ok(());
        }

        let stop_if_selected = |id: &str, label: Option<&str>| {
            anyhow::ensure!(!id.is_empty(), "configured sandbox container has no ID");
            if !selects(id, label) {
                return Ok(());
            }
            self.stop_using(id, Some(deadline), |args| {
                let mut command = self.base.command();
                command.args(args);
                command
            })
            .map(drop)
        };
        if apple {
            let inspected: Value = serde_json::from_slice(&output.stdout)?;
            let id = inspected
                .pointer("/0/id")
                .or_else(|| inspected.pointer("/0/configuration/id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let label = inspected
                .pointer("/0/configuration/labels")
                .and_then(|labels| labels.get(SWITCH_LABEL))
                .and_then(Value::as_str);
            stop_if_selected(id.trim(), label)
        } else {
            let inspected = std::str::from_utf8(&output.stdout)?;
            let (id, label) = inspected
                .trim()
                .split_once('|')
                .ok_or_else(|| anyhow::anyhow!("could not inspect the configured sandbox slot"))?;
            let label: Option<String> = serde_json::from_str(label)?;
            stop_if_selected(id, label.as_deref().filter(|label| !label.is_empty()))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContainerExecutionSnapshot {
    pub(crate) runtime: RuntimeExecutionSnapshot,
    pub(crate) name: String,
    pub(crate) id: String,
    pub(crate) mounts: Vec<super::VolumeMount>,
    pub(crate) shadow_mounts: Vec<String>,
}

impl ContainerExecutionSnapshot {
    pub(crate) fn capture(runtime: RuntimeExecutionSnapshot, name: &str) -> anyhow::Result<Self> {
        use crate::session::ContainerRuntimeName as Name;
        let inspected = match runtime.kind {
            Name::Docker | Name::Podman => runtime.probe_json(&[
                "container",
                "inspect",
                "--format",
                if runtime.kind == Name::Podman {
                    "{\"id\":{{json .ID}},\"mounts\":{{json .Mounts}}}"
                } else {
                    "{\"id\":{{json .Id}},\"mounts\":{{json .Mounts}}}"
                },
                name,
            ])?,
            Name::AppleContainer => runtime.probe_json(&["inspect", name])?,
        };
        let (id, mounts) = match runtime.kind {
            Name::Docker | Name::Podman => (inspected.get("id"), inspected.get("mounts")),
            Name::AppleContainer => (
                inspected
                    .pointer("/0/id")
                    .or_else(|| inspected.pointer("/0/configuration/id")),
                inspected.pointer("/0/configuration/mounts"),
            ),
        };
        let id = id
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("container inspect has no identity"))?
            .to_owned();
        let mounts = mounts
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("container inspect has no mount snapshot"))?;
        let mut binds = Vec::new();
        let mut shadows = Vec::new();
        for mount in mounts {
            let apple = runtime.kind == Name::AppleContainer;
            let destination = mount
                .get(if apple { "destination" } else { "Destination" })
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("inspected mount has no destination"))?;
            anyhow::ensure!(
                std::path::Path::new(destination).is_absolute(),
                "inspected mount destination is not absolute"
            );
            let bind = if apple {
                mount.pointer("/type/virtiofs").is_some()
            } else {
                mount.get("Type").and_then(Value::as_str) == Some("bind")
            };
            if bind {
                let source = mount
                    .get(if apple { "source" } else { "Source" })
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("inspected bind has no source"))?;
                anyhow::ensure!(
                    std::path::Path::new(source).is_absolute(),
                    "inspected bind source is not absolute"
                );
                let read_only = if apple {
                    mount
                        .get("options")
                        .and_then(Value::as_array)
                        .ok_or_else(|| anyhow::anyhow!("inspected share has no mount options"))?
                        .iter()
                        .any(|option| option.as_str() == Some("ro"))
                } else {
                    !mount
                        .get("RW")
                        .and_then(Value::as_bool)
                        .ok_or_else(|| anyhow::anyhow!("inspected bind has no access mode"))?
                };
                binds.push(super::VolumeMount {
                    host_path: if apple {
                        source
                    } else {
                        super::runtime::docker_bind_host_path(source)
                    }
                    .into(),
                    container_path: destination.into(),
                    read_only,
                });
            } else {
                shadows.push(destination.into());
            }
        }
        Ok(Self {
            runtime,
            name: name.into(),
            id,
            mounts: binds,
            shadow_mounts: shadows,
        })
    }

    fn mapped_path(&self, path: &std::path::Path, writable: bool) -> Option<std::path::PathBuf> {
        super::container_interface::host_path_for_mounts(
            &self.mounts,
            self.shadow_mounts.iter().map(String::as_str),
            path,
            writable,
        )
    }

    pub(crate) fn host_path(
        &self,
        path: &std::path::Path,
        writable: bool,
    ) -> Option<std::path::PathBuf> {
        if !self.runtime.local_mounts {
            return None;
        }
        self.mapped_path(path, writable)
    }

    pub(crate) fn physical_path(&self, path: &std::path::Path) -> (String, std::path::PathBuf) {
        if let Some(mapped) = self.mapped_path(path, true) {
            if self.runtime.local_mounts {
                let canonical = std::fs::canonicalize(&mapped)
                    .unwrap_or_else(|_| crate::git::template::lexical_normalize(&mapped));
                return ("host".into(), canonical);
            }
            return (
                format!("runtime:{:?}:{}", self.runtime.kind, self.runtime.endpoint),
                crate::git::template::lexical_normalize(&mapped),
            );
        }
        (
            format!(
                "container:{:?}:{}:{}",
                self.runtime.kind, self.runtime.endpoint, self.id
            ),
            path.to_path_buf(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::ContainerRuntimeName;
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    #[test]
    fn structured_podman_stop_uses_only_the_saved_store_and_budget() {
        use crate::session::test_support::{fake_sandbox_pin, write_script};
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let (mut pin, calls) = fake_sandbox_pin(dir.path(), "recorded-id", 0, "");
        pin.runtime.kind = ContainerRuntimeName::Podman;
        pin.runtime.endpoint = "local://podman".into();
        let running = dir.path().join("running");
        std::fs::write(&running, "true").unwrap();
        let store_args = "--remote=false --root /saved --runroot /run/saved --storage-driver overlay --storage-opt overlay.mount_program=/bin/fuse";
        write_script(
            &pin.runtime.program,
            &format!(
                r#"printf '%s\n' "$*" >> '{}'
case "$*" in
  '{store_args} stop -t 5 recorded-id') printf false > '{}';;
  '{store_args} inspect --format '*) ;;
  *) exit 1;;
esac"#,
                calls.display(),
                running.display(),
            ),
        );

        pin.store = Some(PodmanStore {
            graph_root: "/saved".into(),
            run_root: "/run/saved".into(),
            driver: "overlay".into(),
            options: vec!["overlay.mount_program=/bin/fuse".into()],
        });

        assert!(pin.stop_recorded(Instant::now()).is_err());
        assert!(
            !calls.exists(),
            "an expired budget must not start a command"
        );
        assert_eq!(std::fs::read_to_string(&running).unwrap(), "true");

        pin.stop_recorded(Instant::now() + RECORDED_STOP_BUDGET)
            .unwrap();
        assert_eq!(std::fs::read_to_string(running).unwrap(), "false");
        let log = std::fs::read_to_string(calls).unwrap();
        assert!(
            log.lines().all(|line| line.starts_with(store_args)),
            "{log}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_pinned_sidecar_is_removed_after_the_other_ones() {
        use crate::session::test_support::{
            container_file_names, container_files_runtime, fake_sandbox_pin,
        };
        let root = tempfile::tempdir().unwrap();
        let refusal = "case $target in tool-*) exit 1;; esac";
        let (_path, containers) = container_files_runtime(root.path(), refusal);
        for name in ["old-c1", "tool-a-c1"] {
            std::fs::write(containers.join(name), "false").unwrap();
        }
        let (mut pin, _) = fake_sandbox_pin(root.path(), "old-c1", 0, "");
        pin.runtime.program = root.path().join("runtime-bin/docker");
        let mut aside_removed = false;
        let released =
            pin.runtime
                .release_stopped_slot("c1", "old-c1", true, true, &mut aside_removed);
        assert!(released.is_err());
        assert!(!aside_removed);
        assert_eq!(container_file_names(&containers), ["old-c1", "tool-a-c1"]);
    }

    #[test]
    fn release_stopped_slot_accepts_deleted_apple_container() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let (mut pin, calls) = crate::session::test_support::fake_sandbox_pin(
            root.path(),
            "pinned-id",
            1,
            "container not found",
        );
        pin.runtime.kind = ContainerRuntimeName::AppleContainer;
        assert!(!pin.runtime.release_stopped_slot(
            "slot-name",
            "pinned-id",
            true,
            false,
            &mut false
        )?);
        assert_eq!(
            std::fs::read_to_string(calls)?,
            "logs slot-name\nlogs pinned-id\n"
        );
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn a_stopped_slot_is_removed_only_on_consent() {
        use crate::session::test_support::{container_file_names, container_files_runtime};
        use ContainerRuntimeName::{AppleContainer, Docker};
        // (runtime, the containers before, whether the user agreed, after; the same on a refusal).
        let rows: [(_, &[&str], _, &[&str]); 7] = [
            (Docker, &["slot"], false, &["slot"]),
            (Docker, &["old-slot"], false, &["old-slot"]),
            (Docker, &["old-slot", "slot"], false, &["old-slot", "slot"]),
            (AppleContainer, &["slot"], false, &["slot"]),
            (Docker, &["old-slot", "slot"], true, &[]),
            (Docker, &["moved-slot"], true, &[]),
            (AppleContainer, &["slot"], true, &[]),
        ];
        for (kind, before, remove, after) in rows {
            let root = tempfile::tempdir().unwrap();
            let (_path, containers) = container_files_runtime(root.path(), ":");
            for name in before {
                std::fs::write(containers.join(name), "false").unwrap();
            }
            let (mut pin, _) =
                crate::session::test_support::fake_sandbox_pin(root.path(), "slot", 0, "");
            pin.runtime.kind = kind;
            pin.runtime.program = root.path().join("runtime-bin/docker");
            let released = pin
                .runtime
                .release_stopped_slot("slot", "slot", true, remove, &mut false);
            assert_eq!(
                released.is_err(),
                before == after,
                "{before:?}: {released:?}"
            );
            assert_eq!(container_file_names(&containers), after, "{before:?}");
        }
    }

    fn snapshot(local_mounts: bool) -> ContainerExecutionSnapshot {
        ContainerExecutionSnapshot {
            runtime: RuntimeExecutionSnapshot {
                kind: ContainerRuntimeName::Docker,
                program: std::path::PathBuf::from("docker"),
                cwd: std::path::PathBuf::from("/tmp"),
                endpoint: String::new(),
                local_mounts,
                routing: Vec::new(),
                global_arguments: Vec::new(),
            },
            name: "aoe-test".into(),
            id: "container-id".into(),
            mounts: vec![super::super::VolumeMount {
                host_path: "/host/project".into(),
                container_path: "/workspace/project".into(),
                read_only: false,
            }],
            shadow_mounts: Vec::new(),
        }
    }

    #[test]
    fn physical_path_names_remote_and_local_projections() {
        let (domain, _) =
            snapshot(true).physical_path(std::path::Path::new("/workspace/project/src/main.rs"));
        assert_eq!(domain, "host");
        let (domain, path) =
            snapshot(false).physical_path(std::path::Path::new("/workspace/project/src/main.rs"));
        assert!(domain.starts_with("runtime:"));
        assert_eq!(path, std::path::PathBuf::from("/host/project/src/main.rs"));
        let (domain, path) =
            snapshot(true).physical_path(std::path::Path::new("/unmapped/file.txt"));
        assert!(domain.starts_with("container:"));
        assert_eq!(path, std::path::PathBuf::from("/unmapped/file.txt"));
    }

    /// A fake `docker` binary plus a hermetic environment let `capture`
    /// exercise the real probe path: a non-default context must freeze its
    /// TLS setup into `global_arguments` instead of losing it to the
    /// environment strip, and the flags must land on every command.
    #[test]
    #[serial_test::serial]
    fn capture_freezes_tls_flags_for_a_non_default_context() {
        use crate::session::test_support::EnvGuard;
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let docker = bin.join("docker");
        std::fs::write(
            &docker,
            "#!/bin/sh\nif [ \"$1\" = context ]; then printf '%s' \"$FIXTURE_CONTEXT\"; else printf '%s\\0' \"$@\"; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let metadata = temp.path().join("metadata\r\n'quoted");
        let tls_dir = metadata.join("docker");
        std::fs::create_dir_all(&tls_dir).unwrap();
        for file in ["ca.pem", "cert.pem", "key.pem"] {
            std::fs::write(tls_dir.join(file), b"fixture").unwrap();
        }
        let context = serde_json::json!({
            "Name": "tlsctx",
            "Endpoints": {"docker": {"Host": "tcp://127.0.0.1:2375", "SkipTLSVerify": false}},
            "TLSMaterial": {"docker": ["ca.pem", "cert.pem", "key.pem"]},
            "Storage": {"TLSPath": metadata},
        })
        .to_string();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = EnvGuard::set(&[
            ("PATH", path.as_str()),
            ("DOCKER_CONTEXT", "tlsctx"),
            ("HOME", temp.path().to_str().unwrap()),
            ("FIXTURE_CONTEXT", context.as_str()),
        ]);
        let _clear = EnvGuard::unset(&[
            "DOCKER_HOST",
            "DOCKER_CONFIG",
            "DOCKER_TLS",
            "DOCKER_TLS_VERIFY",
            "DOCKER_CERT_PATH",
        ]);

        let snapshot = RuntimeExecutionSnapshot::capture(&ContainerRuntime::docker()).unwrap();
        assert_eq!(
            snapshot.global_arguments,
            vec![
                "--tls".to_owned(),
                "--tlsverify=true".to_owned(),
                format!("--tlscacert={}", expect_path(&tls_dir, "ca.pem")),
                format!("--tlscert={}", expect_path(&tls_dir, "cert.pem")),
                format!("--tlskey={}", expect_path(&tls_dir, "key.pem")),
            ],
            "the context's TLS setup must be frozen, not read from ambient env"
        );
        let command = snapshot.command(&["ps".to_owned()]);
        assert_eq!(command.get_args().next().unwrap(), "--tls");
        let direct = snapshot
            .exec("fixture", "/", &["true".into()])
            .output()
            .unwrap();
        assert!(direct.status.success());
        let shell = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(snapshot.exec_shell_command("fixture", None, "true", true))
            .output()
            .unwrap();
        assert!(shell.status.success());
        let tls_arguments = |output: &[u8]| {
            output
                .split(|byte| *byte == 0)
                .filter(|arg| arg.starts_with(b"--tls"))
                .map(<[u8]>::to_vec)
                .collect::<Vec<_>>()
        };
        assert_eq!(tls_arguments(&shell.stdout), tls_arguments(&direct.stdout));
    }

    fn expect_path(tls_dir: &std::path::Path, file: &str) -> String {
        tls_dir.join(file).to_str().unwrap().to_owned()
    }

    #[test]
    #[serial_test::serial]
    fn capture_keeps_tls_for_skip_tls_verify_without_material() {
        use crate::session::test_support::EnvGuard;
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let docker = bin.join("docker");
        std::fs::write(
            &docker,
            "#!/bin/sh\nif [ \"$1\" = context ]; then printf '%s' \"$FIXTURE_CONTEXT\"; else echo '{}'; fi\n",
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let context = serde_json::json!({
            "Name": "plain",
            "Endpoints": {"docker": {"Host": "tcp://127.0.0.1:2375", "SkipTLSVerify": true}},
            "Storage": {"TLSPath": temp.path().join("metadata")},
        })
        .to_string();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = EnvGuard::set(&[
            ("PATH", path.as_str()),
            ("DOCKER_CONTEXT", "plain"),
            ("HOME", temp.path().to_str().unwrap()),
            ("FIXTURE_CONTEXT", context.as_str()),
        ]);
        let _clear = EnvGuard::unset(&[
            "DOCKER_HOST",
            "DOCKER_CONFIG",
            "DOCKER_TLS",
            "DOCKER_TLS_VERIFY",
            "DOCKER_CERT_PATH",
        ]);

        let snapshot = RuntimeExecutionSnapshot::capture(&ContainerRuntime::docker()).unwrap();

        assert_eq!(
            snapshot.global_arguments,
            vec![
                "--tls".to_owned(),
                "--tlsverify=false".to_owned(),
                "--tlscacert=".to_owned(),
                "--tlscert=".to_owned(),
                "--tlskey=".to_owned(),
            ],
            "SkipTLSVerify must keep the endpoint on TLS instead of downgrading to HTTP"
        );
    }
}
