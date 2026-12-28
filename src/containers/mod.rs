pub(crate) mod aside;
pub mod container_interface;
pub mod error;
mod execution;
mod fresh_inputs;
pub mod image_pull;
pub mod image_update;
pub(crate) mod launch_stop;
pub mod pull_progress;
mod runtime;
pub(crate) mod runtime_base;
pub mod sandbox_image;
pub mod stats;

use std::collections::{HashMap, HashSet};

use crate::session::{Config, ContainerRuntimeName};
use crate::util::truncate_id;
pub use container_interface::InspectedContainer;
use container_interface::ProviderSources;
pub use container_interface::{
    ContainerConfig, EnvEntry, NamedVolumeMount, RunPolicy, VolumeMount,
};
use error::Result;
#[cfg(test)]
pub(crate) use execution::persisted_sample;
pub(crate) use execution::PinMove;
pub use execution::{ContainerExecutionSnapshot, RuntimeExecutionSnapshot};
pub use runtime::RuntimeKind;
pub use runtime::{ContainerRuntime, ContainerState};

impl ContainerRuntimeName {
    /// The runtime's CLI binary name.
    pub fn binary(self) -> &'static str {
        match self {
            Self::AppleContainer => "container",
            Self::Docker => "docker",
            Self::Podman => "podman",
        }
    }
}

/// Name prefix every aoe sandbox container carries. Also the filter a batch
/// listing passes to the runtime, so the two cannot drift.
pub const SANDBOX_NAME_PREFIX: &str = "aoe-sandbox-";

impl From<ContainerRuntimeName> for ContainerRuntime {
    fn from(name: ContainerRuntimeName) -> Self {
        match name {
            ContainerRuntimeName::AppleContainer => Self::apple_container(),
            ContainerRuntimeName::Docker => Self::docker(),
            ContainerRuntimeName::Podman => Self::podman(),
        }
    }
}

pub fn get_container_runtime() -> ContainerRuntime {
    Config::load()
        .map(|config| config.sandbox.container_runtime.into())
        .unwrap_or_default()
}

/// Check running state of all aoe sandbox containers of `runtime` in a single subprocess call.
/// Returns a map of container name -> is_running.
pub fn batch_container_health(runtime: &ContainerRuntime) -> HashMap<String, bool> {
    let start = std::time::Instant::now();
    let map = runtime.batch_running_states(SANDBOX_NAME_PREFIX);
    tracing::debug!(
        target: "containers.runtime",
        count = map.len(),
        duration_ms = start.elapsed().as_millis() as u64,
        "batch container health fetched",
    );
    map
}

/// The listed state of every aoe sandbox container, in a single subprocess
/// call. See [`ContainerRuntime::batch_container_states`] for what an absent
/// name means.
pub fn batch_container_states() -> HashMap<String, ContainerState> {
    let start = std::time::Instant::now();
    let map = get_container_runtime().batch_container_states(SANDBOX_NAME_PREFIX);
    tracing::debug!(
        target: "containers.runtime",
        count = map.len(),
        duration_ms = start.elapsed().as_millis() as u64,
        "batch container states fetched",
    );
    map
}

/// The endpoint a pin names, to group sessions by. `None` is the configured one.
pub type EndpointKey = Option<(ContainerRuntimeName, String)>;

/// The runtimes the sessions with these pins are on, each once.
pub fn runtimes_in_use<'a>(
    pins: impl Iterator<Item = Option<&'a crate::session::SandboxPin>>,
) -> HashMap<EndpointKey, ContainerRuntime> {
    let mut runtimes = HashMap::new();
    for pin in pins {
        runtimes
            .entry(endpoint_key(pin))
            .or_insert_with(|| ContainerRuntime::recorded_or_configured(pin));
    }
    runtimes
}

pub fn endpoint_key(pin: Option<&crate::session::SandboxPin>) -> EndpointKey {
    pin.map(|pin| (pin.runtime.kind, pin.runtime.endpoint.clone()))
}

/// Resource usage of every aoe sandbox container of `runtime`, in a single subprocess call.
/// Returns a map of container name -> stats; a container the runtime has no
/// usable sample for is absent rather than zeroed.
pub fn batch_container_stats(runtime: &ContainerRuntime) -> stats::StatsMap {
    let start = std::time::Instant::now();
    let map = runtime.batch_stats(SANDBOX_NAME_PREFIX);
    tracing::debug!(
        target: "containers.runtime",
        count = map.len(),
        duration_ms = start.elapsed().as_millis() as u64,
        "batch container stats fetched",
    );
    map
}

/// Outcome of an idempotent container teardown.
#[derive(Debug)]
pub enum Teardown {
    /// The container was force-removed.
    Removed,
    /// No container existed to remove; the teardown was a no-op.
    AlreadyGone,
    /// Removal failed for a reason other than the container being absent.
    Failed(error::DockerError),
}

/// Classify a force-remove result into an idempotent teardown outcome.
///
/// A `ContainerNotFound` error means there was nothing to remove and maps to
/// `AlreadyGone`; every other error is a genuine `Failed`. Keeping this
/// classification separate from I/O lets it be reasoned about and tested
/// without a live runtime.
fn classify_removal(result: Result<()>) -> Teardown {
    match result {
        Ok(()) => Teardown::Removed,
        Err(error::DockerError::ContainerNotFound(_)) => Teardown::AlreadyGone,
        Err(e) => Teardown::Failed(e),
    }
}

/// Outcome of a running-state probe that preserves the difference between
/// a definitive "not running" and a transient inspection failure.
///
/// Callers gating a mutation on the container being stopped must match on
/// all three variants and treat [`Probe::Unknown`] conservatively (typically
/// as "possibly running"). Collapsing the underlying `is_running() -> Result<bool>`
/// to a plain `bool` via `unwrap_or(false)` re-introduces the swallowing-
/// existence-probe class of bug fixed in #2596.
/// [`DockerContainer::probe_running`] is the constructor for this type.
#[derive(Debug)]
pub enum Probe {
    /// The container is running.
    Running,
    /// The container is definitively not running (stopped or absent).
    NotRunning,
    /// The inspection itself failed; the running state is unknown.
    Unknown(error::DockerError),
}

/// Classify a running-state result into an idempotent probe outcome.
///
/// A transient inspection error must not be swallowed into a `NotRunning`
/// false negative. Keeping this classification separate from I/O lets it
/// be reasoned about and tested without a live runtime.
fn classify_running_probe(result: Result<bool>) -> Probe {
    match result {
        Ok(true) => Probe::Running,
        Ok(false) => Probe::NotRunning,
        Err(e) => Probe::Unknown(e),
    }
}

#[derive(Clone, Debug)]
pub struct DockerContainer {
    pub name: String,
    pub image: String,
    runtime: ContainerRuntime,
    /// Whether a replaced container is still kept, see [`aside`].
    aside: bool,
    /// The session id and the volumes to reclaim once no replaced container holds them.
    pub(crate) stranded_volumes: Option<(String, Vec<String>)>,
}

impl DockerContainer {
    pub fn new(session_id: &str, image: &str, runtime: ContainerRuntime) -> Self {
        Self {
            name: Self::generate_name(session_id),
            image: image.to_string(),
            runtime,
            aside: false,
            stranded_volumes: None,
        }
    }

    pub fn generate_name(session_id: &str) -> String {
        format!("{SANDBOX_NAME_PREFIX}{}", truncate_id(session_id, 8))
    }

    pub fn from_session_id(session_id: &str) -> Self {
        Self::new(session_id, "", get_container_runtime())
    }

    /// The session's container, on the endpoint it was built on.
    pub fn for_session(session: &crate::session::Instance) -> Self {
        Self::named(
            &Self::generate_name(&session.id),
            session.sandbox_pin.as_ref(),
        )
    }

    pub(crate) fn named(name: &str, pin: Option<&crate::session::SandboxPin>) -> Self {
        Self {
            name: name.to_string(),
            image: String::new(),
            runtime: ContainerRuntime::recorded_or_configured(pin),
            aside: false,
            stranded_volumes: None,
        }
    }

    pub fn runtime(&self) -> &ContainerRuntime {
        &self.runtime
    }

    /// `argv` run in the container.
    pub fn exec_client(&self, argv: &[&str]) -> std::process::Command {
        let mut command = self.runtime.base.command();
        command.args(["exec", &self.name]).args(argv);
        command
    }

    /// [`Self::exec_client`] for the user to run by hand. Blocking.
    pub fn exec_text(&self, argv: &[&str]) -> String {
        let base = &self.runtime.base;
        let elsewhere = base.endpoint.as_ref().filter(|pin| pin.is_elsewhere());
        let client =
            elsewhere.map_or_else(|| vec![base.binary.to_owned()], |pin| pin.client_text());
        let exec = ["exec", &self.name].into_iter().chain(argv.iter().copied());
        shell_words::join(client.into_iter().chain(exec.map(str::to_string)))
    }

    /// Best effort: an unpinned container is left running by a structured stop, never failed.
    pub(crate) fn pin(
        &self,
        id: &str,
        current: Option<&crate::session::SandboxPin>,
        create_config: Option<&ContainerConfig>,
    ) -> Option<crate::session::SandboxPin> {
        // A created ID came from a command run with the config's inherited overrides (see
        // `RuntimeBase::run_create`); a reused one was inspected on the ambient transport.
        let inherited = create_config
            .map(|config| container_interface::docker_env_args(&config.environment).inherit)
            .unwrap_or_default();
        let fresh = RuntimeExecutionSnapshot::capture_with(&self.runtime, &inherited);
        if let Err(error) = &fresh {
            tracing::warn!(target: "containers.runtime", name = %self.name, %error,
                "could not pin the sandbox runtime");
        }
        reconcile_pin(current, fresh.ok(), id)
    }

    pub fn exists(&self) -> Result<bool> {
        self.runtime.does_container_exist(&self.name)
    }

    pub fn is_running(&self) -> Result<bool> {
        self.runtime.is_container_running(&self.name)
    }

    /// The container's configured working directory, read from the live
    /// container. `None` if it can't be determined; see
    /// [`ContainerRuntime::container_working_dir`].
    pub fn working_dir(&self) -> Option<String> {
        self.runtime.container_working_dir(&self.name)
    }

    pub fn id(&self) -> Result<String> {
        self.runtime.inspect_container_id(&self.name)
    }

    pub fn sandbox_store_generation_matches(&self) -> Result<Option<bool>> {
        self.runtime.sandbox_store_generation_matches(&self.name)
    }

    pub fn inspect(&self) -> Result<Option<InspectedContainer>> {
        self.runtime.inspect_container(&self.name)
    }

    pub fn shared_credential_mounts_match(&self, config: &ContainerConfig) -> Result<Option<bool>> {
        self.runtime
            .shared_credential_mounts_match(&self.name, config)
    }

    pub fn carries_shared_credential_label(&self) -> Result<Option<bool>> {
        self.runtime.carries_shared_credential_label(&self.name)
    }

    /// Read from `id`, the immutable ID, so it describes the container that ID names.
    pub fn workspace_root_identity(
        &self,
        id: &str,
    ) -> Result<Option<crate::session::DirectoryIdentity>> {
        self.runtime.workspace_root_identity(id)
    }

    pub fn agent_tool_matches(&self, identity: &str) -> Result<Option<bool>> {
        self.runtime.agent_tool_matches(&self.name, identity)
    }

    /// The agent identity the container was built for, `None` when no label says it.
    pub(crate) fn agent_tool(&self) -> Result<Option<String>> {
        self.runtime.agent_tool(&self.name)
    }

    pub fn provider_inputs_match(&self, config: &ContainerConfig) -> Result<bool> {
        self.runtime
            .provider_inputs_match(&self.name, &self.image, config)
    }

    /// See `ContainerConfig::provider_sources`.
    pub(crate) fn sources_at_create(&self, config: &ContainerConfig) -> Option<ProviderSources> {
        self.runtime.sources_at_create(config)
    }

    pub fn mount_fingerprint_matches(&self, config: &ContainerConfig) -> Result<Option<bool>> {
        self.runtime
            .mount_fingerprint_matches(&self.name, &config.mount_fingerprint())
    }

    pub fn build_create_args(&self, config: &ContainerConfig) -> Vec<String> {
        self.runtime
            .build_create_args(&self.name, &self.image, config)
    }

    #[tracing::instrument(target = "containers.runtime", skip_all, fields(name = %self.name, image = %self.image))]
    pub fn create(&self, config: &ContainerConfig) -> Result<(String, bool)> {
        tracing::info!(target: "containers.runtime", "creating container");
        let result = self
            .runtime
            .create_container(&self.name, &self.image, config);
        match &result {
            Ok((id, created)) => {
                tracing::info!(target: "containers.runtime", id = %id, created, "container ready")
            }
            Err(e) => tracing::error!(target: "containers.runtime", error = %e, "create failed"),
        }
        result
    }

    #[tracing::instrument(target = "containers.runtime", skip_all, fields(name = %self.name))]
    pub fn start(&self) -> Result<()> {
        tracing::info!(target: "containers.runtime", "starting container");
        let result = self.runtime.start_container(&self.name);
        if let Err(e) = &result {
            tracing::error!(target: "containers.runtime", error = %e, "start failed");
        }
        result
    }

    #[tracing::instrument(target = "containers.runtime", skip_all, fields(name = %self.name))]
    pub fn stop(&self) -> Result<()> {
        tracing::info!(target: "containers.runtime", "stopping container");
        let result = self.runtime.stop_container(&self.name);
        if let Err(e) = &result {
            tracing::warn!(target: "containers.runtime", error = %e, "stop failed");
        }
        result
    }

    #[tracing::instrument(target = "containers.runtime", skip_all, fields(name = %self.name, force))]
    pub fn remove(&self, force: bool) -> Result<()> {
        tracing::info!(target: "containers.runtime", "removing container");
        let result = self.runtime.remove(&self.name, force);
        if let Err(e) = &result {
            tracing::warn!(target: "containers.runtime", error = %e, "remove failed");
        }
        result
    }

    pub fn remove_created(&self, container_id: &str) -> Result<()> {
        self.runtime.remove(container_id, true)
    }

    /// Remove all named ignore volumes for this session (prefix = `aoe-vi-{session_id}-`).
    ///
    /// Must be called after container removal during session deletion. Named volumes are not
    /// removed by `docker rm -v`; they require explicit cleanup. Safe to call even when the
    /// container is already gone: volumes can outlive their container.
    pub fn remove_named_ignore_volumes(&self, session_id: &str) {
        let prefix = format!("aoe-vi-{}-", session_id);
        if let Err(e) = self.runtime.base.remove_named_ignore_volumes(&prefix) {
            tracing::warn!(
                target: "containers.runtime",
                name = %self.name,
                %session_id,
                error = %e,
                "failed to remove named ignore volumes"
            );
        }
    }

    /// Remove the named ignore volumes a worktree move stranded (#3742).
    ///
    /// `names` is an allowlist, and the caller owns what belongs in it;
    /// `stranded_named_ignore_volumes` computes it. Must be called before the create,
    /// while no container holds the volumes.
    ///
    /// Logs at `info`: this is an irreversible delete of a build cache, and a wrong one
    /// would otherwise reach the user as an unexplained cold rebuild with nothing to
    /// attribute it to. Runtimes without named volumes never reach that log, since
    /// `named_ignore_volumes` stays populated there while the mounts render as
    /// anonymous, so there is nothing to delete.
    pub fn remove_stranded_named_ignore_volumes(&self, session_id: &str, names: &[String]) {
        if names.is_empty() || !self.runtime.base.supports_named_volumes {
            return;
        }
        tracing::info!(
            target: "containers.runtime",
            %session_id,
            ?names,
            "reclaiming named ignore volumes stranded by a worktree move"
        );
        let names: HashSet<&str> = names.iter().map(String::as_str).collect();
        let prefix = format!("aoe-vi-{}-", session_id);
        if let Err(e) = self
            .runtime
            .base
            .remove_named_ignore_volumes_in(&prefix, &names)
        {
            tracing::warn!(
                target: "containers.runtime",
                name = %self.name,
                %session_id,
                error = %e,
                "failed to remove stranded named ignore volumes"
            );
        }
    }

    /// Remove the container before reclaiming its named ignore volumes.
    /// Already-absent containers permit reclamation; failed removals retain volumes.
    /// Call unconditionally: a failed presence probe must not skip teardown.
    pub fn teardown(&self, session_id: &str) -> Teardown {
        let outcome = self.remove_every_name(true);
        if !matches!(outcome, Teardown::Failed(_)) {
            self.remove_named_ignore_volumes(session_id);
        }
        outcome
    }

    /// Force-remove this container, preserving its named ignore volumes.
    ///
    /// Idempotent counterpart to [`Self::teardown`]: same removal and
    /// classification, but the session-scoped named ignore volumes
    /// (`aoe-vi-{session_id}-*`, e.g. `target/`, `node_modules/`) are left
    /// intact so the recreated container re-attaches the ones whose container
    /// path is unchanged. Only for Recreate container: whatever else replaces a
    /// container keeps it until the new one runs.
    ///
    /// The same invariant as [`Self::teardown`] applies: callers must invoke
    /// this unconditionally and act on the returned outcome; it must never
    /// be gated behind a separate existence probe, whose transient failure
    /// would skip removal and orphan a live container (#2596).
    pub fn discard(&self) -> Teardown {
        self.remove_every_name(true)
    }

    /// Remove this container only if it is not running, preserving its named
    /// ignore volumes.
    ///
    /// The non-force counterpart to [`Self::discard`]: the runtime refuses a container that came
    /// up meanwhile, which surfaces as [`Teardown::Failed`].
    pub fn discard_if_stopped(&self) -> Teardown {
        self.remove_every_name(false)
    }

    /// Probe this container's running state, preserving the difference
    /// between a definitive "not running" and a transient inspection failure.
    ///
    /// Prefer this over `is_running().unwrap_or(false)` at any call site
    /// where the returned boolean gates a mutation on the container being
    /// stopped: `unwrap_or(false)` swallows a transient `docker inspect`
    /// failure into a false negative and lets the gate open against a
    /// possibly-live container: the swallowing-existence-probe class of
    /// bug fixed on the removal path in #2596.
    pub fn probe_running(&self) -> Probe {
        classify_running_probe(self.is_running())
    }

    pub fn exec_command(&self, options: Option<&str>, cmd: &str, interactive: bool) -> String {
        self.runtime
            .exec_command(&self.name, options, cmd, interactive)
    }

    /// Argv that runs `cmd` inside this container, for a caller that spawns and
    /// bounds the process itself. See [`ContainerRuntime::build_exec_argv`].
    pub fn build_exec_argv(&self, workdir: &str, cmd: &[String]) -> Vec<String> {
        self.runtime.build_exec_argv(&self.name, workdir, cmd)
    }

    #[tracing::instrument(target = "containers.exec", skip_all, fields(name = %self.name, cmd = ?cmd))]
    pub fn exec(&self, cmd: &[&str]) -> Result<std::process::Output> {
        let result = self.runtime.exec(&self.name, cmd);
        match &result {
            Ok(out) => tracing::debug!(
                target: "containers.exec",
                status = ?out.status,
                stdout_bytes = out.stdout.len(),
                stderr_bytes = out.stderr.len(),
                "exec completed",
            ),
            Err(e) => tracing::warn!(target: "containers.exec", error = %e, "exec failed"),
        }
        result
    }
}

/// A pin for `id` keeps its original endpoint: a fresh snapshot replaces its runtime only
/// when it names the same kind and endpoint, and is otherwise ignored.
fn reconcile_pin(
    current: Option<&crate::session::SandboxPin>,
    fresh: Option<RuntimeExecutionSnapshot>,
    id: &str,
) -> Option<crate::session::SandboxPin> {
    let build = |runtime| crate::session::SandboxPin {
        runtime,
        container_id: id.to_owned(),
    };
    match (current.filter(|pin| pin.container_id == id), fresh) {
        (Some(pin), Some(fresh))
            if fresh.kind == pin.runtime.kind && fresh.endpoint == pin.runtime.endpoint =>
        {
            Some(build(fresh))
        }
        (Some(pin), _) => Some(pin.clone()),
        (None, fresh) => fresh.map(build),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn a_printed_command_carries_the_tls_settings_of_its_engine() {
        let temp = tempfile::tempdir().unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[(
            "DOCKER_HOST",
            "tcp://configured:2375",
        )]);
        let (mut pin, _) = crate::session::test_support::fake_sandbox_pin(temp.path(), "c", 0, "");
        pin.runtime.endpoint = "tcp://old:2376".into();
        pin.runtime.routing = vec![
            ("DOCKER_TLS_VERIFY".into(), Some("1".into())),
            ("DOCKER_CERT_PATH".into(), Some("/my certs".into())),
            ("PATH".into(), Some("/bin".into())),
        ];
        assert_eq!(
            DockerContainer::named("box", Some(&pin)).exec_text(&["ls"]),
            "env 'DOCKER_TLS_VERIFY=1' 'DOCKER_CERT_PATH=/my certs' docker '--host=tcp://old:2376' exec box ls"
        );
    }

    /// Create ran with an inherited `DOCKER_HOST`, so the pin must name that endpoint and the
    /// later stop must reach it, not the daemon's ambient one.
    #[test]
    #[serial_test::serial]
    fn pin_uses_the_routing_create_ran_with() {
        use crate::session::test_support::EnvGuard;
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let calls = temp.path().join("calls");
        let docker = bin.join("docker");
        std::fs::write(
            &docker,
            format!(
                "#!/bin/sh\nprintf '%s %s\\n' \"$DOCKER_HOST\" \"$*\" >> '{}'\n",
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let _env = EnvGuard::set(&[
            ("PATH", path.as_str()),
            ("DOCKER_HOST", "tcp://ambient:2375"),
        ]);
        let _clear = EnvGuard::unset(&["DOCKER_CONTEXT"]);
        let config = ContainerConfig {
            environment: vec![crate::containers::container_interface::EnvEntry::Inherit {
                key: "DOCKER_HOST".into(),
                value: "tcp://created:2375".into(),
            }],
            ..Default::default()
        };
        let container = DockerContainer::new("pin-routing", "img", ContainerRuntime::docker());
        let reused = container.pin("c1", None, None).unwrap();
        assert_eq!(reused.runtime.endpoint, "tcp://ambient:2375");
        let pin = container.pin("c1", None, Some(&config)).unwrap();
        assert_eq!(pin.runtime.endpoint, "tcp://created:2375");
        pin.runtime.stop_container(&pin.container_id).unwrap();
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap().trim(),
            "tcp://created:2375 inspect --format {{json .Config.Entrypoint}}|{{json .HostConfig.Init}}|{{json .Config.StopTimeout}}|{{json .State.Pid}} c1\ntcp://created:2375 stop c1"
        );
    }

    #[test]
    fn reconcile_pin_refreshes_only_the_same_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let (pin, _) = crate::session::test_support::fake_sandbox_pin(dir.path(), "c1", 0, "");
        let moved = |endpoint: &str| {
            let mut runtime = pin.runtime.clone();
            runtime.program = "/moved/docker".into();
            runtime.endpoint = endpoint.into();
            runtime
        };
        // (current, fresh, id, expected program, expected endpoint)
        let kept = pin.runtime.clone();
        let cases = [
            (
                Some(&pin),
                Some(moved(&pin.runtime.endpoint)),
                "c1",
                "/moved/docker",
                &kept.endpoint,
            ),
            (
                Some(&pin),
                Some(moved("tcp://other")),
                "c1",
                kept.program.to_str().unwrap(),
                &kept.endpoint,
            ),
            (
                Some(&pin),
                None,
                "c1",
                kept.program.to_str().unwrap(),
                &kept.endpoint,
            ),
            (
                Some(&pin),
                Some(moved("tcp://other")),
                "c2",
                "/moved/docker",
                &"tcp://other".to_owned(),
            ),
        ];
        for (current, fresh, id, program, endpoint) in cases {
            let result = reconcile_pin(current, fresh, id).unwrap();
            assert_eq!(result.container_id, id);
            assert_eq!(result.runtime.program.to_str().unwrap(), program);
            assert_eq!(&result.runtime.endpoint, endpoint);
        }
        assert!(reconcile_pin(None, None, "c1").is_none());
    }

    #[test]
    fn classify_removal_separates_gone_from_failed() {
        assert!(matches!(classify_removal(Ok(())), Teardown::Removed));
        assert!(matches!(
            classify_removal(Err(error::DockerError::ContainerNotFound(
                "aoe-sandbox-x".into()
            ))),
            Teardown::AlreadyGone
        ));
        assert!(matches!(
            classify_removal(Err(error::DockerError::RemoveFailed("daemon busy".into()))),
            Teardown::Failed(_)
        ));
    }

    #[test]
    fn classify_running_probe_keeps_errors_out_of_the_running_answer() {
        assert!(matches!(classify_running_probe(Ok(true)), Probe::Running));
        assert!(matches!(
            classify_running_probe(Ok(false)),
            Probe::NotRunning
        ));
        assert!(matches!(
            classify_running_probe(Err(error::DockerError::InspectFailed(
                "inspect exit 1".into()
            ))),
            Probe::Unknown(_)
        ));
    }
}
