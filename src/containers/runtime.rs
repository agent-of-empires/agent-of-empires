//! The unified `ContainerRuntime`: shared behavior lives on `RuntimeBase`, runtime-specific probes dispatch on `RuntimeKind`.

use std::collections::HashMap;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::container_interface::{
    ContainerConfig, CreatedFor, ImageOf, InspectedContainer, InspectedMount, ProviderSources,
    VolumeMount, RECREATE,
};
use super::error::{DockerError, Result};
use super::fresh_inputs::{self, FreshImage, HostFiles, MountSource, Mounted};
use super::image_pull;
use super::image_update::LocalDigest;
use super::runtime_base::{RuntimeBase, PULL_TIMEOUT};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeKind {
    Docker,
    AppleContainer,
    Podman,
}

#[derive(Clone, Debug)]
pub struct ContainerRuntime {
    pub(crate) base: RuntimeBase,
    pub kind: RuntimeKind,
}

fn is_runtime_timeout(error: &DockerError) -> bool {
    matches!(
        error,
        DockerError::IoError(error) if error.kind() == std::io::ErrorKind::TimedOut
    )
}

/// A present label that is not `dev:ino` is an error, not an absent one.
fn parse_workspace_root_label(value: &str) -> Result<crate::session::DirectoryIdentity> {
    let parsed = value.split_once(':').and_then(|(dev, ino)| {
        Some(crate::session::DirectoryIdentity {
            dev: dev.parse().ok()?,
            ino: ino.parse().ok()?,
        })
    });
    parsed.ok_or_else(|| {
        DockerError::InspectFailed(format!("invalid workspace root label {value:?}"))
    })
}

impl ContainerRuntime {
    pub fn docker() -> Self {
        Self {
            base: RuntimeBase::DOCKER,
            kind: RuntimeKind::Docker,
        }
    }

    pub fn apple_container() -> Self {
        Self {
            base: RuntimeBase::APPLE_CONTAINER,
            kind: RuntimeKind::AppleContainer,
        }
    }

    pub fn podman() -> Self {
        Self {
            base: RuntimeBase::PODMAN,
            kind: RuntimeKind::Podman,
        }
    }
}

impl Default for ContainerRuntime {
    fn default() -> Self {
        Self::docker()
    }
}

impl ContainerRuntime {
    /// "Docker", "Podman" or "Apple Container".
    pub fn display_name(&self) -> &'static str {
        self.base.name
    }

    /// False when `read_only` volumes are mounted read-write instead.
    pub fn supports_read_only_volumes(&self) -> bool {
        self.base.supports_read_only_volumes
    }

    pub fn is_available(&self) -> bool {
        self.base.is_available()
    }

    pub fn is_daemon_running(&self) -> bool {
        self.base.is_daemon_running()
    }

    pub fn installed(&self) -> Option<bool> {
        self.base.installed()
    }

    pub fn image_exists_locally(&self, image: &str) -> bool {
        self.base.image_exists_locally(image)
    }

    pub fn local_image_digest(&self, image: &str) -> LocalDigest {
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => self
                .inspect_repo_digest(image, |cmd| self.base.probe_output(cmd))
                .unwrap_or_else(|| self.missing_or_unavailable()),
            // Apple's `image inspect` exposes no repo digest.
            RuntimeKind::AppleContainer if self.image_exists_locally(image) => {
                LocalDigest::NoDigest
            }
            RuntimeKind::AppleContainer => self.missing_or_unavailable(),
        }
    }

    fn inspect_repo_digest(
        &self,
        image: &str,
        probe: impl FnOnce(&mut Command) -> Result<Output>,
    ) -> Option<LocalDigest> {
        let mut cmd = self.base.command();
        cmd.args([
            "image",
            "inspect",
            "--format",
            "{{range .RepoDigests}}{{println .}}{{end}}",
            image,
        ]);
        let output = probe(&mut cmd).ok()?;
        output.status.success().then(|| {
            super::image_update::pick_repo_digest(image, &String::from_utf8_lossy(&output.stdout))
                .map_or(LocalDigest::NoDigest, LocalDigest::Digest)
        })
    }

    /// A failed inspect means "not pulled" only when the runtime itself answers.
    fn missing_or_unavailable(&self) -> LocalDigest {
        if self.is_available() && self.is_daemon_running() {
            LocalDigest::Missing
        } else {
            LocalDigest::Unavailable
        }
    }

    pub fn pull_image(&self, image: &str) -> Result<()> {
        self.join_pull(image)
            .wait(&tokio_util::sync::CancellationToken::new())
    }

    /// [`Self::pull_image`]; when `cancel` fires this caller stops waiting, and the pull is
    /// killed if no other caller is waiting on it.
    pub fn pull_image_until_cancelled(
        &self,
        image: &str,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        self.join_pull(image).wait(cancel)
    }

    /// Joins this process's running pull of `image`, or starts one.
    pub fn join_pull(&self, image: &str) -> image_pull::Waiter {
        self.join_pull_with_timeout(image, PULL_TIMEOUT, Instant::now)
    }

    fn join_pull_with_timeout(
        &self,
        image: &str,
        timeout: Duration,
        mut now: impl FnMut() -> Instant + Send + 'static,
    ) -> image_pull::Waiter {
        let runtime = ContainerRuntime {
            base: self.base,
            kind: self.kind,
        };
        let pulled = image.to_string();
        image_pull::join_with(self.pull_key(image), move |pull| {
            let deadline = now() + timeout;
            runtime.base.pull_with_timeout(&pulled, pull, timeout)?;
            // The pull succeeded; digest lookup is best effort within its remaining budget.
            let remaining = deadline.saturating_duration_since(now());
            if !remaining.is_zero() && runtime.kind != RuntimeKind::AppleContainer {
                pull.installed(
                    match runtime.inspect_repo_digest(&pulled, |cmd| {
                        runtime
                            .base
                            .probe_output_with_timeout_until_cancelled(cmd, remaining, pull.kill)
                    }) {
                        Some(LocalDigest::Digest(digest)) => Some(digest),
                        _ => None,
                    },
                );
            }
            Ok(())
        })
    }

    #[cfg(any(test, debug_assertions))]
    pub fn pull_state(&self, image: &str) -> image_pull::PullState {
        image_pull::state(&self.pull_key(image))
    }

    /// [`Self::pull_state`], with the id of the pull it describes, from the same lookup.
    pub fn pull_state_and_flight(&self, image: &str) -> (image_pull::PullState, Option<u64>) {
        image_pull::state_and_flight(&self.pull_key(image))
    }

    pub fn running_pull_id(&self, image: &str) -> Option<u64> {
        image_pull::running_flight_id(&self.pull_key(image))
    }

    /// Cancels this process's running pull of `image`, or only flight `expected`, for every
    /// waiter; see `image_pull::cancel`.
    pub fn cancel_pull(
        &self,
        image: &str,
        expected: Option<u64>,
        backstop: std::time::Duration,
    ) -> std::result::Result<(image_pull::PullState, Option<u64>), image_pull::Replaced> {
        image_pull::cancel(&self.pull_key(image), expected, backstop)
    }

    fn pull_key(&self, image: &str) -> image_pull::PullKey {
        image_pull::PullKey {
            runtime: self.display_name(),
            image: image.to_string(),
        }
    }

    /// The command [`Self::pull_image`] runs, for a user to copy when the dashboard can't pull.
    /// The image comes from config, so anything outside an image reference's characters is
    /// quoted rather than pasted into a shell as is.
    pub fn pull_command(&self, image: &str) -> String {
        let plain = !image.is_empty()
            && image
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-/:@".contains(c));
        let image = if plain {
            image.to_string()
        } else {
            crate::session::environment::shell_escape(image)
        };
        let mut parts = vec![self.base.binary.to_string()];
        parts.extend(self.base.pull_prefix.iter().map(|p| p.to_string()));
        parts.push(image);
        parts.join(" ")
    }

    /// Pulls only a missing image; returns the image to run, see
    /// `sandbox_image::ensure_sandbox_image`. `automatic` says the user chose no image.
    pub fn ensure_image(
        &self,
        image: &str,
        automatic: bool,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<String> {
        super::sandbox_image::ensure_sandbox_image(
            &RuntimeImages {
                runtime: self,
                cancel,
            },
            image,
            automatic,
        )
    }

    pub fn does_container_exist(&self, name: &str) -> Result<bool> {
        self.does_container_exist_with_command(name, &mut self.base.command())
    }

    pub(crate) fn does_container_exist_with_command(
        &self,
        name: &str,
        command: &mut std::process::Command,
    ) -> Result<bool> {
        Ok(self.inspect_existing(name, command, None)?.is_some())
    }

    /// Whether the container exists and is not being removed. Kills the probe once `cancel` fires.
    pub fn does_container_remain_until_cancelled(
        &self,
        name: &str,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<bool> {
        let command = &mut self.base.command();
        let Some(output) = self.inspect_existing(name, command, Some(cancel))? else {
            return Ok(false);
        };
        let inspected: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        let status = inspected.pointer("/0/State/Status").and_then(Value::as_str);
        Ok(!matches!(status, Some("removing" | "dead")))
    }

    fn inspect_existing(
        &self,
        name: &str,
        command: &mut std::process::Command,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Option<std::process::Output>> {
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                command.args(["container", "inspect", name]);
            }
            RuntimeKind::AppleContainer => {
                // Apple's inspect can succeed for missing containers; logs cannot.
                command.args(["logs", name]);
            }
        }
        let output = match cancel {
            Some(cancel) => self.base.probe_output_until_cancelled(command, cancel)?,
            None => self.base.probe_output(command)?,
        };
        if !output.status.success() {
            self.base
                .classify_probe_failure(&String::from_utf8_lossy(&output.stderr))?;
            return Ok(None);
        }
        Ok(Some(output))
    }

    pub fn is_container_running(&self, name: &str) -> Result<bool> {
        self.is_container_running_with_command(name, &mut self.base.command())
    }

    pub(super) fn is_container_running_with_command(
        &self,
        name: &str,
        cmd: &mut std::process::Command,
    ) -> Result<bool> {
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                // `container inspect`, not `docker inspect`: the two word a missing container differently.
                cmd.args(["container", "inspect", "-f", "{{.State.Running}}", name]);
                let output = self.base.probe_output(cmd)?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return self.base.classify_probe_failure(&stderr);
                }

                let stdout = String::from_utf8_lossy(&output.stdout);
                Ok(stdout.trim() == "true")
            }
            RuntimeKind::AppleContainer => {
                cmd.args(["inspect", name]);
                let output = self.base.probe_output(cmd)?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return self.base.classify_probe_failure(&stderr);
                }

                let out_json: Value = serde_json::from_slice(&output.stdout)
                    .map_err(|e| DockerError::InspectFailed(e.to_string()))?;

                Self::apple_container_inspect_state(&out_json).map(|state| state == "running")
            }
        }
    }

    /// Accepts both the 0.12.x bare-string and 1.0.0 object `status`; any other shape is Err
    /// so a gate never fails open.
    fn apple_container_inspect_state(out_json: &Value) -> Result<&str> {
        let Some(status) = out_json.pointer("/0/status") else {
            return Err(DockerError::InspectFailed(
                "apple container inspect: exit 0 but no /0/status in output".into(),
            ));
        };
        status
            .as_str()
            .or_else(|| status.pointer("/state").and_then(Value::as_str))
            .ok_or_else(|| {
                DockerError::InspectFailed(
                    "apple container inspect: /0/status is neither a string nor \
                     an object with a string `state`"
                        .into(),
                )
            })
    }

    pub(super) fn inspect_container_id(&self, name: &str) -> Result<String> {
        self.inspect_container_id_with_command(name, &mut self.base.command())
    }

    pub(super) fn inspect_container_id_with_command(
        &self,
        name: &str,
        cmd: &mut std::process::Command,
    ) -> Result<String> {
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                cmd.args(["container", "inspect", "-f", "{{.Id}}", name]);
            }
            RuntimeKind::AppleContainer => {
                cmd.args(["inspect", name]);
            }
        }
        let output = self.base.probe_output(cmd)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            self.base.classify_probe_failure(&stderr)?;
            return Err(DockerError::ContainerNotFound(name.to_string()));
        }

        let id = match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                String::from_utf8_lossy(&output.stdout).trim().to_string()
            }
            RuntimeKind::AppleContainer => {
                let payload: Value = serde_json::from_slice(&output.stdout)
                    .map_err(|error| DockerError::InspectFailed(error.to_string()))?;
                Self::apple_container_inspect_id(&payload)?.to_string()
            }
        };
        if id.is_empty() {
            return Err(DockerError::InspectFailed(
                "container inspect returned an empty id".to_string(),
            ));
        }
        Ok(id)
    }

    fn apple_container_inspect_id(payload: &Value) -> Result<&str> {
        payload
            .pointer("/0/id")
            .or_else(|| payload.pointer("/0/configuration/id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                DockerError::InspectFailed(
                    "apple container inspect: no non-empty /0/id or /0/configuration/id"
                        .to_string(),
                )
            })
    }

    fn apple_container_inspect_label<'a>(payload: &'a Value, key: &str) -> Result<Option<&'a str>> {
        let Some(labels) = payload.pointer("/0/configuration/labels") else {
            return Ok(None);
        };
        let labels = labels.as_object().ok_or_else(|| {
            DockerError::InspectFailed(
                "apple container inspect: /0/configuration/labels is not an object".to_string(),
            )
        })?;
        let Some(value) = labels.get(key) else {
            return Ok(None);
        };
        value.as_str().map(Some).ok_or_else(|| {
            DockerError::InspectFailed(format!(
                "apple container inspect: label {key} is not a string"
            ))
        })
    }

    fn inspect_container_label(&self, name: &str, key: &str) -> Result<Option<String>> {
        let mut cmd = self.base.command();
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                cmd.args([
                    "container",
                    "inspect",
                    "-f",
                    &format!(r#"{{{{index .Config.Labels "{key}"}}}}"#),
                    name,
                ]);
            }
            RuntimeKind::AppleContainer => {
                cmd.args(["inspect", name]);
            }
        }
        let output = self
            .base
            .probe_output(&mut cmd)
            .map_err(|error| DockerError::InspectFailed(error.to_string()))?;
        if !output.status.success() {
            self.base
                .classify_probe_failure(&String::from_utf8_lossy(&output.stderr))?;
            return Err(DockerError::ContainerNotFound(name.to_string()));
        }
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
                Ok((!value.is_empty()).then_some(value))
            }
            RuntimeKind::AppleContainer => {
                let payload: Value = serde_json::from_slice(&output.stdout)
                    .map_err(|error| DockerError::InspectFailed(error.to_string()))?;
                Ok(Self::apple_container_inspect_label(&payload, key)?.map(str::to_owned))
            }
        }
    }

    /// Like `inspect_container_label`, but a present empty label stays `Some("")`,
    /// so only a missing key reads as absent.
    fn inspect_container_label_presence(&self, name: &str, key: &str) -> Result<Option<String>> {
        if !matches!(self.kind, RuntimeKind::Docker | RuntimeKind::Podman) {
            return self.inspect_container_label(name, key);
        }
        let mut cmd = self.base.command();
        cmd.args([
            "container",
            "inspect",
            "-f",
            "{{json .Config.Labels}}",
            name,
        ]);
        let output = self
            .base
            .probe_output(&mut cmd)
            .map_err(|error| DockerError::InspectFailed(error.to_string()))?;
        if !output.status.success() {
            self.base
                .classify_probe_failure(&String::from_utf8_lossy(&output.stderr))?;
            return Err(DockerError::ContainerNotFound(name.to_string()));
        }
        let labels: Option<std::collections::HashMap<String, String>> =
            serde_json::from_slice(&output.stdout)
                .map_err(|error| DockerError::InspectFailed(error.to_string()))?;
        Ok(labels.and_then(|mut labels| labels.remove(key)))
    }

    /// Read actual runtime configuration, not desired create arguments.
    pub(crate) fn inspect_container(&self, name_or_id: &str) -> Result<Option<InspectedContainer>> {
        let args = ["container", "inspect", name_or_id];
        let value = self.inspect_json(
            match self.kind {
                RuntimeKind::Docker | RuntimeKind::Podman => &args,
                RuntimeKind::AppleContainer => &args[1..],
            },
            Some(name_or_id),
        )?;
        let mut inspected = match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => Self::parse_inspected_container(&value)?,
            RuntimeKind::AppleContainer => Self::parse_apple_inspected_container(&value)?,
        };
        if matches!(self.kind, RuntimeKind::Docker | RuntimeKind::Podman) {
            Self::resolve_docker_volume_mounts(&mut inspected, |name| {
                let mut command = self.base.command();
                command.args(["volume", "inspect", name]);
                let output = self.base.probe_output(&mut command)?;
                if !output.status.success() {
                    return Err(DockerError::InspectFailed(
                        String::from_utf8_lossy(&output.stderr).trim().to_owned(),
                    ));
                }
                serde_json::from_slice(&output.stdout)
                    .map_err(|error| DockerError::InspectFailed(error.to_string()))
            })?;
        }
        Ok(Some(inspected))
    }

    /// Only container probes carry a name whose proven absence must survive later probes.
    fn inspect_json(&self, args: &[&str], container: Option<&str>) -> Result<Value> {
        let mut command = self.base.command();
        command.args(args);
        let output = self.base.probe_output(&mut command)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if let Some(name) = container {
                self.base.classify_probe_failure(&stderr)?;
                return Err(DockerError::ContainerNotFound(name.to_string()));
            }
            return Err(DockerError::InspectFailed(stderr.trim().to_owned()));
        }
        serde_json::from_slice(&output.stdout)
            .map_err(|error| DockerError::InspectFailed(error.to_string()))
    }

    fn parse_inspected_container(value: &Value) -> Result<InspectedContainer> {
        let malformed = || {
            DockerError::InspectFailed(
                "container inspect returned malformed identity, state or mounts".into(),
            )
        };
        let entries = value
            .as_array()
            .filter(|entries| entries.len() == 1)
            .ok_or_else(malformed)?;
        let container = &entries[0];
        let id = container
            .get("Id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(malformed)?
            .to_owned();
        let running = container
            .pointer("/State/Running")
            .and_then(Value::as_bool)
            .ok_or_else(malformed)?;
        let mounts = container
            .get("Mounts")
            .and_then(Value::as_array)
            .ok_or_else(malformed)?;
        let mut bind_mounts = Vec::new();
        let mut opaque_mounts = Vec::new();
        for mount in mounts {
            let kind = mount
                .get("Type")
                .and_then(Value::as_str)
                .filter(|kind| !kind.is_empty())
                .ok_or_else(malformed)?;
            let target = mount
                .get("Destination")
                .and_then(Value::as_str)
                .filter(|path| std::path::Path::new(path).is_absolute())
                .ok_or_else(malformed)?;
            let writable = mount
                .get("RW")
                .and_then(Value::as_bool)
                .ok_or_else(malformed)?;
            let source = match mount.get("Source") {
                None | Some(Value::Null) => None,
                Some(Value::String(source)) => Some(source.clone()),
                _ => return Err(malformed()),
            };
            let name = match mount.get("Name") {
                None | Some(Value::Null) => None,
                Some(Value::String(name)) if !name.trim().is_empty() => Some(name.clone()),
                _ => return Err(malformed()),
            };
            if kind == "bind" {
                let source = source
                    .filter(|path| std::path::Path::new(path).is_absolute())
                    .ok_or_else(malformed)?;
                bind_mounts.push(VolumeMount {
                    host_path: docker_bind_host_path(&source).to_owned(),
                    container_path: target.to_owned(),
                    read_only: !writable,
                });
            } else {
                opaque_mounts.push(InspectedMount {
                    kind: kind.to_owned(),
                    name,
                    source,
                    container_path: target.into(),
                    read_only: !writable,
                });
            }
        }
        Ok(InspectedContainer {
            id,
            running,
            bind_mounts,
            ordinary_mounts: Vec::new(),
            opaque_mounts,
            runtime_handler: None,
        })
    }

    fn resolve_docker_volume_mounts(
        inspected: &mut InspectedContainer,
        mut inspect_volume: impl FnMut(&str) -> Result<Value>,
    ) -> Result<()> {
        let malformed = || {
            DockerError::InspectFailed("volume inspect returned malformed driver or options".into())
        };
        let mut unresolved = Vec::new();
        for mount in std::mem::take(&mut inspected.opaque_mounts) {
            if mount.kind != "volume" {
                unresolved.push(mount);
                continue;
            }
            let Some(name) = mount.name.as_deref() else {
                unresolved.push(mount);
                continue;
            };
            let payload = inspect_volume(name)?;
            let entries = payload
                .as_array()
                .filter(|entries| entries.len() == 1)
                .ok_or_else(malformed)?;
            let volume = &entries[0];
            let driver = volume
                .get("Driver")
                .and_then(Value::as_str)
                .filter(|driver| !driver.is_empty())
                .ok_or_else(malformed)?;
            let options = match volume.get("Options") {
                None | Some(Value::Null) => None,
                Some(Value::Object(options)) => Some(options),
                _ => return Err(malformed()),
            };
            if driver == "local" && options.is_none_or(serde_json::Map::is_empty) {
                inspected.ordinary_mounts.push(mount);
                continue;
            }
            let host_device = options.and_then(|options| {
                (driver == "local"
                    && options.len() == 3
                    && options.get("type").and_then(Value::as_str) == Some("none")
                    && options.get("o").and_then(Value::as_str) == Some("bind"))
                .then(|| options.get("device").and_then(Value::as_str))
                .flatten()
                .filter(|device| std::path::Path::new(device).is_absolute())
            });
            if let Some(device) = host_device {
                inspected.bind_mounts.push(VolumeMount {
                    host_path: device.to_owned(),
                    container_path: mount.container_path.to_string_lossy().into_owned(),
                    read_only: mount.read_only,
                });
            } else {
                unresolved.push(mount);
            }
        }
        inspected.opaque_mounts = unresolved;
        Ok(())
    }

    fn parse_apple_inspected_container(value: &Value) -> Result<InspectedContainer> {
        // apple/container 1.0.0 ContainerConfiguration, Filesystem and
        // ProcessConfiguration Codable fields. FSType encodes as one enum key.
        let malformed = || {
            DockerError::InspectFailed("Apple container inspect returned malformed mounts".into())
        };
        let entries = value
            .as_array()
            .filter(|entries| entries.len() == 1)
            .ok_or_else(malformed)?;
        let configuration = entries[0]
            .get("configuration")
            .and_then(Value::as_object)
            .ok_or_else(malformed)?;
        let id = Self::apple_container_inspect_id(value)?.to_owned();
        let running = Self::apple_container_inspect_state(value)? == "running";
        let mounts = configuration
            .get("mounts")
            .and_then(Value::as_array)
            .ok_or_else(malformed)?;
        let mut bind_mounts = Vec::new();
        let mut opaque_mounts = Vec::new();
        for mount in mounts {
            let kind = mount
                .get("type")
                .and_then(Value::as_object)
                .filter(|kind| kind.len() == 1)
                .ok_or_else(malformed)?;
            let target = mount
                .get("destination")
                .and_then(Value::as_str)
                .filter(|path| std::path::Path::new(path).is_absolute())
                .ok_or_else(malformed)?;
            let options = mount
                .get("options")
                .and_then(Value::as_array)
                .ok_or_else(malformed)?;
            if options.iter().any(|option| !option.is_string()) {
                return Err(malformed());
            }
            if let Some(variant) = kind.get("virtiofs") {
                if !variant.as_object().is_some_and(|object| object.is_empty()) {
                    return Err(malformed());
                }
                let source = mount
                    .get("source")
                    .and_then(Value::as_str)
                    .filter(|path| std::path::Path::new(path).is_absolute())
                    .ok_or_else(malformed)?;
                bind_mounts.push(VolumeMount {
                    host_path: source.to_owned(),
                    container_path: target.to_owned(),
                    read_only: options.iter().any(|option| option.as_str() == Some("ro")),
                });
            } else {
                opaque_mounts.push(InspectedMount {
                    kind: kind.keys().next().expect("one mount kind").clone(),
                    name: kind
                        .get("volume")
                        .and_then(|volume| volume.get("name"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    source: mount
                        .get("source")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    container_path: target.into(),
                    read_only: options.iter().any(|option| option.as_str() == Some("ro")),
                });
            }
        }
        let runtime_handler = match configuration.get("runtimeHandler") {
            None | Some(Value::Null) => "container-runtime-linux",
            Some(Value::String(handler)) if !handler.is_empty() => handler,
            _ => return Err(malformed()),
        };
        Ok(InspectedContainer {
            id,
            running,
            bind_mounts,
            ordinary_mounts: Vec::new(),
            opaque_mounts,
            runtime_handler: Some(runtime_handler.to_owned()),
        })
    }

    /// The `KEY=value` environment `container inspect` reports, the image's included.
    fn apple_container_env(container: &Value) -> Result<Vec<String>> {
        Self::apple_env(container.pointer("/0/configuration/initProcess/environment"))
    }

    /// The environment `container image inspect` reports for the variant `container` runs.
    /// An image that sets none leaves `Env` out.
    fn apple_image_env(container: &Value, image: &Value) -> Result<Vec<String>> {
        let platform = container.pointer("/0/configuration/platform");
        let same = |variant: &&Value| {
            ["os", "architecture"].iter().all(|field| {
                let wanted = platform.and_then(|platform| platform.get(field));
                wanted.is_some() && variant.pointer(&format!("/platform/{field}")) == wanted
            })
        };
        let variants = image.pointer("/0/variants").and_then(Value::as_array);
        let Some(variant) = variants.and_then(|variants| variants.iter().find(same)) else {
            return Self::apple_env(None);
        };
        match variant.pointer("/config/config/Env") {
            None | Some(Value::Null) => Ok(Vec::new()),
            env => Self::apple_env(env),
        }
    }

    /// Never puts a value in the error.
    fn apple_env(env: Option<&Value>) -> Result<Vec<String>> {
        let entries = env.and_then(Value::as_array).and_then(|env| {
            let entries = env.iter().map(|entry| entry.as_str().map(str::to_owned));
            entries.collect()
        });
        entries.ok_or_else(|| {
            DockerError::InspectFailed("Apple inspect returned a malformed environment".into())
        })
    }

    pub fn container_working_dir(&self, name: &str) -> Option<String> {
        if !matches!(self.kind, RuntimeKind::Docker | RuntimeKind::Podman) {
            return None;
        }
        let mut cmd = self.base.command();
        cmd.args(["container", "inspect", "-f", "{{.Config.WorkingDir}}", name]);
        let output = self.base.probe_output(&mut cmd).ok()?;
        if !output.status.success() {
            return None;
        }
        let wd = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!wd.is_empty()).then_some(wd)
    }

    /// `Ok(None)` means the runtime carries no labels, so the caller cannot tell.
    fn label_matches(
        &self,
        name: &str,
        key: &str,
        predicate: impl FnOnce(Option<&str>) -> bool,
    ) -> Result<Option<bool>> {
        if !self.base.supports_labels {
            return Ok(None);
        }
        let value = self.inspect_container_label(name, key)?;
        Ok(Some(predicate(value.as_deref())))
    }

    pub fn sandbox_store_generation_matches(&self, name: &str) -> Result<Option<bool>> {
        self.label_matches(
            name,
            "com.agent-of-empires.sandbox-store-generation",
            |value| value == Some("2"),
        )
    }

    /// `None` when the container has no label: built before it existed or on a
    /// runtime without labels. A label that does not parse is an error.
    pub fn workspace_root_identity(
        &self,
        name: &str,
    ) -> Result<Option<crate::session::DirectoryIdentity>> {
        if !self.base.supports_labels {
            return Ok(None);
        }
        let value = self.inspect_container_label_presence(
            name,
            crate::containers::container_interface::WORKSPACE_ROOT_LABEL,
        )?;
        value.as_deref().map(parse_workspace_root_label).transpose()
    }

    pub fn agent_tool_matches(&self, name: &str, identity: &str) -> Result<Option<bool>> {
        self.label_matches(
            name,
            crate::containers::container_interface::AGENT_TOOL_LABEL,
            |value| value.is_none_or(|value| value == identity),
        )
    }

    pub(super) fn agent_tool(&self, name: &str) -> Result<Option<String>> {
        if !self.base.supports_labels {
            return Ok(None);
        }
        let key = crate::containers::container_interface::AGENT_TOOL_LABEL;
        self.inspect_container_label(name, key)
    }

    /// The switch that created the container, `None` when none did.
    pub(super) fn switch(&self, name: &str) -> Result<Option<String>> {
        if !self.base.supports_labels {
            return Ok(None);
        }
        self.inspect_container_label(name, crate::containers::container_interface::SWITCH_LABEL)
    }

    /// `ContainerConfig::provider_inputs_match` for the container `name`, whose replacement
    /// would be created from `image`. A container without the label predates it: it is
    /// compared on what the bundled agent it was created for declares, if anything.
    pub fn provider_inputs_match(
        &self,
        name: &str,
        image: &str,
        config: &ContainerConfig,
    ) -> Result<bool> {
        let label = self.inspect_container_label(
            name,
            crate::containers::container_interface::PROVIDER_INPUTS_LABEL,
        )?;
        let created_for = match label {
            Some(label) => serde_json::from_str(&label).map_err(|_| {
                DockerError::InspectFailed(format!(
                    "the provider-inputs label of {name} is malformed; {RECREATE}"
                ))
            })?,
            None => {
                let tool = self.inspect_container_label(
                    name,
                    crate::containers::container_interface::AGENT_TOOL_LABEL,
                )?;
                // Older still without that label too, and then taken for the session's tool.
                CreatedFor::Names(
                    crate::session::config::container_config::bundled_provider_inputs(
                        tool.as_deref().unwrap_or(&config.agent_tool),
                    ),
                )
            }
        };
        config.provider_inputs_match(
            self.kind,
            created_for,
            || self.container_env(name),
            |of| match of {
                ImageOf::Replacement => self.fresh_image(name, image),
                ImageOf::Container => self.created_from(name),
            },
            |other| match other {
                None => self.mounted(name, true),
                // `--volumes-from` leaves the other container's `--tmpfs` out.
                Some(other) => self.mounted(other, false),
            },
            |asked| self.podman_forwards_proxies(asked),
            || self.host_files(),
            |volume| self.is_anonymous_volume(volume),
        )
    }

    fn host_files(&self) -> HostFiles {
        let Ok(engine) = super::execution::RuntimeExecutionSnapshot::capture(self) else {
            return HostFiles::Unseen;
        };
        match self.kind {
            RuntimeKind::Docker => {
                let home = dirs::home_dir().unwrap_or_default();
                docker_host_files(&engine.endpoint, &home, engine.local_mounts)
            }
            _ if engine.local_mounts => HostFiles::Same,
            _ => {
                let args = ["system", "connection", "list", "--format", "json"];
                let connections = self.inspect_json(&args, None).unwrap_or_default();
                let machine = connections.as_array().is_some_and(|connections| {
                    connections.iter().any(|connection| {
                        connection["URI"] == engine.endpoint.as_str()
                            && connection["IsMachine"] == true
                    })
                });
                if machine {
                    HostFiles::Shared
                } else {
                    HostFiles::Unseen
                }
            }
        }
    }

    /// Whether the runtime made the volume `name` for a container that asked for an unnamed
    /// one. Only Podman says so.
    fn is_anonymous_volume(&self, name: &str) -> bool {
        let volume = self.inspect_json(&["volume", "inspect", name], None);
        volume.is_ok_and(|volume| volume[0]["Anonymous"] == true)
    }

    /// `ContainerConfig::sources_at_create` for this runtime.
    pub(crate) fn sources_at_create(&self, config: &ContainerConfig) -> Option<ProviderSources> {
        config.sources_at_create(
            self.kind,
            |other| self.mounted(other, false),
            |asked| self.podman_forwards_proxies(asked),
        )
    }

    /// Whether a Podman `run` copies the proxies of AoE's environment, by default unless
    /// `asked`; `None` when a remote service would copy its own, or Podman does not say.
    fn podman_forwards_proxies(&self, asked: bool) -> Option<bool> {
        let read = |args: &[&str]| {
            let output = self
                .base
                .probe_output(self.base.command().args(args))
                .ok()?;
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            output.status.success().then_some(text)
        };
        let remote = read(&["info", "--format", "{{.Host.ServiceIsRemote}}"])?;
        if remote.trim() != "false" {
            return None;
        }
        if asked {
            return Some(true);
        }
        // `containers.conf` can change the default, which the help prints when it is true.
        let help = read(&["run", "--help"])?;
        let mut flags = help.lines().map(str::trim);
        let flag = flags.find(|line| line.starts_with("--http-proxy "))?;
        Some(flag.ends_with("(default true)"))
    }

    /// What the container `name` has mounted, volumes by name whatever their driver binds,
    /// since that is how a plan names them. With `own`, as its own arguments made them: its
    /// `--tmpfs` too, which Docker and Podman leave out of `Mounts`, and an unnamed volume by
    /// the options that fill it.
    fn mounted(&self, name: &str, own: bool) -> Result<Vec<Mounted>> {
        let docker = self.kind != RuntimeKind::AppleContainer;
        let args = ["container", "inspect", name];
        let value = self.inspect_json(if docker { &args } else { &args[1..] }, Some(name))?;
        Self::reported_mounts(&value, docker, own)
    }

    fn reported_mounts(value: &Value, docker: bool, own: bool) -> Result<Vec<Mounted>> {
        let inspected = if docker {
            Self::parse_inspected_container(value)?
        } else {
            Self::parse_apple_inspected_container(value)?
        };
        let binds = inspected.bind_mounts.into_iter().map(|bind| {
            let source = MountSource::Host(bind.host_path);
            Mounted::new(&bind.container_path, source, bind.read_only)
        });
        let others = inspected.opaque_mounts.into_iter().map(|mount| {
            let source = match (mount.kind.as_str(), mount.name) {
                ("tmpfs", _) => MountSource::Empty,
                ("volume", None) => MountSource::Empty,
                ("volume", Some(name)) => MountSource::Named(name),
                (kind, _) => {
                    let source = mount.source.unwrap_or_default();
                    MountSource::Named(format!("{kind}:{source}"))
                }
            };
            let path = mount.container_path.to_string_lossy();
            Mounted::new(&path, source, mount.read_only)
        });
        let tmpfs = value
            .pointer("/0/HostConfig/Tmpfs")
            .and_then(Value::as_object)
            .filter(|_| own);
        let tmpfs = tmpfs.into_iter().flat_map(serde_json::Map::keys);
        let tmpfs = tmpfs.map(|path| Mounted::new(path, MountSource::Empty, false));
        let mut mounts: Vec<_> = binds.chain(others).chain(tmpfs).collect();
        // Podman tells which part of a source is mounted beside each mount, Docker in the
        // `--mount` it was asked for.
        for (list, target) in [
            ("/0/Mounts", "Destination"),
            ("/0/HostConfig/Mounts", "Target"),
        ] {
            let entries = value.pointer(list).and_then(Value::as_array);
            for entry in entries.into_iter().flatten() {
                let Some(path) = entry.get(target).and_then(Value::as_str) else {
                    continue;
                };
                let path = Mounted::new(path, MountSource::Empty, false).path;
                let Some(mount) = mounts.iter_mut().find(|mount| mount.path == path) else {
                    continue;
                };
                let subpath = entry.get("SubPath");
                let subpath = subpath.or_else(|| entry.pointer("/VolumeOptions/Subpath"));
                if let Some(subpath) = subpath.and_then(Value::as_str) {
                    mount.within = fresh_inputs::subpath(subpath);
                }
                let options = entry.get("Options").and_then(Value::as_array);
                let shallow = options.is_some_and(|options| options.iter().any(|o| o == "bind"))
                    || entry.pointer("/BindOptions/NonRecursive") == Some(&Value::Bool(true));
                if let (true, MountSource::Host(host)) = (shallow, &mount.source) {
                    mount.source = MountSource::Shallow(host.clone());
                }
                let source = entry.get("Source").and_then(Value::as_str);
                let driver = entry.pointer("/VolumeOptions/DriverConfig");
                if let (true, "", Some(driver)) = (own, source.unwrap_or_default(), driver) {
                    let name = driver.get("Name").and_then(Value::as_str);
                    let options = driver.get("Options").cloned().unwrap_or_default();
                    let options = serde_json::from_value::<Option<_>>(options).map_err(|_| {
                        DockerError::InspectFailed(
                            "container inspect returned malformed volume options".into(),
                        )
                    })?;
                    let driven = fresh_inputs::driven_volume(
                        name.unwrap_or_default(),
                        &options.unwrap_or_default(),
                    );
                    if let Some(driven) = driven {
                        mount.source = driven;
                    }
                }
            }
        }
        Ok(mounts)
    }

    fn container_env(&self, name: &str) -> Result<Vec<String>> {
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => self.inspect_env(name),
            RuntimeKind::AppleContainer => {
                Self::apple_container_env(&self.inspect_json(&["inspect", name], Some(name))?)
            }
        }
    }

    /// What `image` brings, which a replacement of the container `name` would be
    /// created from. Fails when it is not present: what a pull would bring is unknown.
    fn fresh_image(&self, name: &str, image: &str) -> Result<FreshImage> {
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                let format = "[{{json .Config.Env}},{{json .Config.Volumes}}]";
                let output = self.inspect_format("image", format, image)?;
                type Volumes = serde_json::Map<String, Value>;
                let (env, volumes) =
                    serde_json::from_slice::<(Option<Vec<String>>, Option<Volumes>)>(&output)
                        .map_err(|_| {
                            DockerError::InspectFailed(
                                "image inspect returned a malformed configuration".into(),
                            )
                        })?;
                Ok(FreshImage {
                    env: env.unwrap_or_default(),
                    volumes: volumes.unwrap_or_default().keys().cloned().collect(),
                })
            }
            RuntimeKind::AppleContainer => {
                let container = self.inspect_json(&["inspect", name], Some(name))?;
                let image = self.inspect_json(&["image", "inspect", image], None)?;
                // Apple Container does not mount the volumes an image declares.
                Ok(FreshImage {
                    env: Self::apple_image_env(&container, &image)?,
                    volumes: Vec::new(),
                })
            }
        }
    }

    /// What the image the Docker or Podman container `name` was created from brought.
    fn created_from(&self, name: &str) -> Result<FreshImage> {
        let id = self.inspect_format("container", "{{.Image}}", name)?;
        self.fresh_image(name, String::from_utf8_lossy(&id).trim())
    }

    /// The `KEY=value` environment of a container. Errors never carry a value.
    fn inspect_env(&self, name: &str) -> Result<Vec<String>> {
        let output = self.inspect_format("container", "{{json .Config.Env}}", name)?;
        serde_json::from_slice::<Option<Vec<String>>>(&output)
            .map(Option::unwrap_or_default)
            .map_err(|_| {
                DockerError::InspectFailed(
                    "container inspect returned a malformed environment".into(),
                )
            })
    }

    fn inspect_format(&self, object: &str, format: &str, name: &str) -> Result<Vec<u8>> {
        let mut cmd = self.base.command();
        cmd.args([object, "inspect", "-f", format, name]);
        let output = self
            .base
            .probe_output(&mut cmd)
            .map_err(|error| DockerError::InspectFailed(error.to_string()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if object == "container" {
                self.base.classify_probe_failure(&stderr)?;
                return Err(DockerError::ContainerNotFound(name.to_string()));
            }
            return Err(DockerError::InspectFailed(stderr.trim().to_string()));
        }
        Ok(output.stdout)
    }

    pub fn shared_credential_mounts_match(
        &self,
        name: &str,
        config: &ContainerConfig,
    ) -> Result<Option<bool>> {
        if config.shared_credential_mounts.is_empty() {
            return Ok(Some(true));
        }
        let expected = config.shared_credential_label();
        self.label_matches(
            name,
            crate::containers::container_interface::SHARED_CREDENTIAL_MOUNTS_LABEL,
            |value| value == Some(expected.as_str()),
        )
    }

    pub fn carries_shared_credential_label(&self, name: &str) -> Result<Option<bool>> {
        self.label_matches(
            name,
            crate::containers::container_interface::SHARED_CREDENTIAL_MOUNTS_LABEL,
            |value| value.is_some(),
        )
    }

    pub fn mount_fingerprint_matches(&self, name: &str, expected: &str) -> Result<Option<bool>> {
        self.label_matches(name, "com.agent-of-empires.mount-fingerprint", |value| {
            value == Some(expected)
        })
    }

    pub fn build_create_args(
        &self,
        name: &str,
        image: &str,
        config: &ContainerConfig,
    ) -> Vec<String> {
        self.base.build_create_args(name, image, config)
    }

    pub fn create_container(
        &self,
        name: &str,
        image: &str,
        config: &ContainerConfig,
    ) -> Result<(String, bool)> {
        if self.does_container_exist(name)? {
            return Err(DockerError::ContainerAlreadyExists(name.to_string()));
        }
        match self.base.run_create(name, image, config) {
            Err(error) if is_runtime_timeout(&error) => match self.inspect_container_id(name) {
                Ok(id) => Ok((id, false)),
                Err(_) => Err(error),
            },
            result => result.map(|id| (id, true)),
        }
    }

    pub fn start_container(&self, name: &str) -> Result<()> {
        match self.base.start_container(name) {
            Err(error) if is_runtime_timeout(&error) => match self.is_container_running(name) {
                Ok(true) => Ok(()),
                _ => Err(error),
            },
            result => result,
        }
    }

    pub fn stop_container(&self, name: &str) -> Result<()> {
        match self.base.stop_container(name) {
            Err(error) if is_runtime_timeout(&error) => match self.is_container_running(name) {
                Ok(false) => Ok(()),
                _ => Err(error),
            },
            result => result,
        }
    }

    pub(super) fn supports_rename(&self) -> bool {
        self.base.rename_subcommand.is_some()
    }

    pub(super) fn rename(&self, from: &str, to: &str) -> Result<()> {
        match self.base.rename(from, to) {
            Err(error) if is_runtime_timeout(&error) => match self.does_container_exist(to) {
                Ok(true) => Ok(()),
                _ => Err(error),
            },
            result => result,
        }
    }

    /// Whether the container was created but no process of it ever ran, as after a failed
    /// start. Docker and Podman print Go's zero time for that.
    pub(super) fn never_started(&self, name: &str) -> Result<bool> {
        let started = self.inspect_format("container", "{{.State.StartedAt}}", name)?;
        Ok(started.starts_with(b"0001-01-01"))
    }

    pub fn remove(&self, name: &str, force: bool) -> Result<()> {
        match self.base.remove(name, force) {
            Err(error) if is_runtime_timeout(&error) => match self.does_container_exist(name) {
                Ok(false) => Ok(()),
                _ => Err(error),
            },
            result => result,
        }
    }

    pub fn exec_command(
        &self,
        name: &str,
        options: Option<&str>,
        cmd: &str,
        interactive: bool,
    ) -> String {
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                self.base.exec_command(name, options, cmd, interactive)
            }
            RuntimeKind::AppleContainer => {
                // Apple Container starts with a minimal PATH.
                let command = format!(
                    "/bin/sh -c {}",
                    crate::session::environment::shell_escape_script_word(cmd)
                );
                self.base.exec_command(name, options, &command, interactive)
            }
        }
    }

    pub fn build_exec_argv(&self, name: &str, workdir: &str, cmd: &[String]) -> Vec<String> {
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                self.base.build_exec_argv(name, workdir, cmd)
            }
            RuntimeKind::AppleContainer => {
                // `exec "$@"` supplies PATH without shell-parsing the untrusted arguments.
                let mut argv = self.base.build_exec_argv(name, workdir, &[]);
                argv.extend([
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "exec \"$@\"".to_string(),
                    "sh".to_string(),
                ]);
                argv.extend(cmd.iter().cloned());
                argv
            }
        }
    }

    pub fn exec(&self, name: &str, cmd: &[&str]) -> Result<std::process::Output> {
        self.base.exec(name, cmd)
    }

    pub fn batch_running_states(&self, prefix: &str) -> HashMap<String, bool> {
        self.batch_container_states(prefix)
            .into_iter()
            .map(|(name, state)| (name, state == ContainerState::Running))
            .collect()
    }

    /// Empty when the runtime cannot list, so an absent name means unknown, not stopped.
    pub fn batch_container_states(&self, prefix: &str) -> HashMap<String, ContainerState> {
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                let mut cmd = self.base.command();
                cmd.args([
                    "ps",
                    "-a",
                    "--filter",
                    &format!("name={}", prefix),
                    "--format",
                    "{{.Names}}\t{{.State}}",
                ]);
                let output = match self.base.probe_output(&mut cmd) {
                    Ok(output) if output.status.success() => output,
                    _ => return HashMap::new(),
                };
                parse_batch_states(&String::from_utf8_lossy(&output.stdout), prefix)
            }
            RuntimeKind::AppleContainer => {
                let _ = prefix;
                HashMap::new()
            }
        }
    }

    /// Slow: the runtime samples every container twice; use `stats::cached_stats`.
    pub fn batch_stats(&self, prefix: &str) -> super::stats::StatsMap {
        match self.kind {
            RuntimeKind::Docker | RuntimeKind::Podman => {
                // `stats` has no `--filter`, and naming a gone container fails the whole call.
                let mut cmd = self.base.command();
                cmd.args([
                    "stats",
                    "--no-stream",
                    "--format",
                    "{{.Name}}\t{{.CPUPerc}}\t{{.MemUsage}}\t{{.PIDs}}",
                ]);
                let output = match self.base.probe_output(&mut cmd) {
                    Ok(output) if output.status.success() => output,
                    _ => return super::stats::StatsMap::new(),
                };

                super::stats::parse_stats_output(&String::from_utf8_lossy(&output.stdout), prefix)
            }
            RuntimeKind::AppleContainer => {
                let _ = prefix;
                super::stats::StatsMap::new()
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerState {
    Running,
    Paused,
    Restarting,
    Created,
    Exited,
    Dead,
    Other,
}

impl ContainerState {
    pub fn from_listing(state: &str) -> Self {
        match state {
            "running" => Self::Running,
            "paused" => Self::Paused,
            "restarting" => Self::Restarting,
            "created" => Self::Created,
            "exited" => Self::Exited,
            "dead" => Self::Dead,
            _ => Self::Other,
        }
    }

    /// Moby keeps `State.Running` true while paused or restarting.
    pub fn is_live(self) -> Option<bool> {
        match self {
            Self::Running | Self::Paused | Self::Restarting => Some(true),
            Self::Created | Self::Exited | Self::Dead => Some(false),
            Self::Other => None,
        }
    }
}

/// What a Docker engine at `endpoint` reads of this machine's files. `local` is for a socket at
/// one of Docker's own places. Docker Desktop, OrbStack, Rancher Desktop and Colima run it in a
/// VM on this machine, each behind a socket of its own under `home`; Colima's shares only the
/// home directory unless configured otherwise.
fn docker_host_files(endpoint: &str, home: &std::path::Path, local: bool) -> HostFiles {
    let socket = endpoint.strip_prefix("unix://").unwrap_or_default();
    let below = std::path::Path::new(socket).strip_prefix(home);
    let below = below.ok().and_then(|below| below.to_str());
    match below.unwrap_or_default().split('/').collect::<Vec<_>>()[..] {
        [".colima", "docker.sock"]
        | [".colima", _, "docker.sock"]
        | [".config", "colima", _, "docker.sock"] => HostFiles::SharedHome,
        [".docker", "run" | "desktop", "docker.sock"]
        | [".orbstack", "run", "docker.sock"]
        | [".rd", "docker.sock"] => HostFiles::Shared,
        _ if local && cfg!(target_os = "macos") => HostFiles::Shared,
        _ if local => HostFiles::Same,
        _ => HostFiles::Unseen,
    }
}

/// The host path of a bind source as `docker inspect` reports it. Docker Desktop
/// for macOS reports host paths under its VM's `/host_mnt`, sometimes with a
/// trailing slash.
pub(super) fn docker_bind_host_path(source: &str) -> &str {
    let source = source
        .strip_prefix("/host_mnt")
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(source);
    match source.trim_end_matches('/') {
        "" => "/",
        trimmed => trimmed,
    }
}

/// `--filter name=` matches substrings, so names are post-filtered to the exact prefix.
fn parse_batch_states(stdout: &str, prefix: &str) -> HashMap<String, ContainerState> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(2, '\t');
            let name = parts.next()?.trim();
            let state = parts.next()?.trim();
            if name.is_empty() || !name.starts_with(prefix) {
                return None;
            }
            Some((name.to_string(), ContainerState::from_listing(state)))
        })
        .collect()
}

/// The runtime as an [`super::sandbox_image::ImageSource`]: a pull joins the one running for
/// the same runtime and image.
struct RuntimeImages<'a> {
    runtime: &'a ContainerRuntime,
    cancel: &'a tokio_util::sync::CancellationToken,
}

impl super::sandbox_image::ImageSource for RuntimeImages<'_> {
    fn exists_locally(&self, image: &str) -> bool {
        let base = self.runtime.base;
        let exists = base.image_exists_locally(image);
        if exists {
            tracing::info!(target: "containers.runtime", "Using local {} image '{}'", base.name, image);
        }
        exists
    }

    fn pull(&self, image: &str) -> Result<()> {
        tracing::info!(target: "containers.runtime", "Pulling {} image '{}'", self.runtime.base.name, image);
        self.runtime.pull_image_until_cancelled(image, self.cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn digest_runtime(script: &str) -> (tempfile::TempDir, ContainerRuntime) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("docker");
        std::fs::write(&binary, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = ContainerRuntime {
            base: RuntimeBase {
                binary: Box::leak(binary.to_string_lossy().into_owned().into_boxed_str()),
                ..RuntimeBase::DOCKER
            },
            kind: RuntimeKind::Docker,
        };
        (dir, runtime)
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn only_container_inspect_readers_preserve_proven_absence() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let name = "aoe-sandbox-absent";
        for (stderr, missing) in [
            ("No such container: aoe-sandbox-absent", true),
            ("permission denied", false),
            ("Cannot connect to the Docker daemon", false),
            ("internal server error", false),
        ] {
            let (_dir, runtime) = digest_runtime(&format!("echo '{stderr}' >&2\nexit 1"));
            for error in [
                runtime.inspect_container_label(name, "key").unwrap_err(),
                runtime
                    .inspect_container_label_presence(name, "key")
                    .unwrap_err(),
                runtime.inspect_container(name).unwrap_err(),
                runtime.inspect_env(name).unwrap_err(),
            ] {
                assert_eq!(
                    matches!(error, DockerError::ContainerNotFound(_)),
                    missing,
                    "{stderr}: {error}"
                );
                if let DockerError::ContainerNotFound(found) = error {
                    assert_eq!(found, name);
                }
            }
            assert!(matches!(
                runtime.fresh_image(name, "image"),
                Err(DockerError::InspectFailed(_))
            ));
            for object in ["image", "volume"] {
                assert!(matches!(
                    runtime.inspect_json(&[object, "inspect", "object"], None),
                    Err(DockerError::InspectFailed(_))
                ));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn cancelling_a_hung_digest_lookup_finishes_the_successful_pull() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let (dir, runtime) = digest_runtime(
            "case \"$1\" in\npull) exit 0;;\nimage) read _ < \"${0%/*}/inspect-gate\"; echo example/cancel-digest@sha256:abc;;\n*) exit 1;;\nesac",
        );
        let gate = dir.path().join("inspect-gate");
        nix::unistd::mkfifo(&gate, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let image = "example/cancel-digest:latest";
        let waiter = runtime.join_pull(image);
        // The open writer proves the inspect is blocked on the reader. It can only finish
        // naturally with a real digest once this test releases the gate.
        let writer = crate::process::test_support::open_fifo_writer(
            &gate,
            Instant::now() + Duration::from_secs(10),
        );
        assert_eq!(runtime.running_pull_id(image), Some(waiter.flight_id()));
        let (state, _) = runtime
            .cancel_pull(image, Some(waiter.flight_id()), Duration::from_secs(2))
            .unwrap();
        drop(writer);
        waiter
            .wait(&tokio_util::sync::CancellationToken::new())
            .unwrap();
        assert_eq!(state, image_pull::PullState::Done { digest: None });
    }

    #[cfg(unix)]
    fn pull_clock(elapsed: Duration) -> impl FnMut() -> Instant + Send {
        let start = Instant::now();
        let mut times = [start, start + elapsed].into_iter();
        move || times.next().unwrap()
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn digest_lookup_uses_the_remaining_pull_budget() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let (dir, runtime) = digest_runtime(
            "case \"$1\" in\npull) exit 0;;\nimage) trap 'exit 1' TERM; i=0; while [ ! -e \"${0%/*}/release\" ] && [ $i -lt 600 ]; do /bin/sleep 0.02; i=$((i+1)); done; echo example/deadline-digest@sha256:abc;;\n*) exit 1;;\nesac",
        );
        let image = "example/deadline-digest:latest";
        let waiter = runtime.join_pull_with_timeout(
            image,
            Duration::from_secs(10),
            pull_clock(Duration::from_secs(9)),
        );
        let (done, finished) = std::sync::mpsc::sync_channel(1);
        let waiting = std::thread::spawn(move || {
            let result = waiter.wait(&tokio_util::sync::CancellationToken::new());
            let _ = done.send(());
            result
        });
        // Leave the inspector blocked well past its one remaining second, then allow it to
        // return a digest before a fresh ten-second deadline. Always release and join.
        let within_budget = finished.recv_timeout(Duration::from_secs(5)).is_ok();
        std::fs::write(dir.path().join("release"), "").unwrap();
        waiting.join().unwrap().unwrap();
        assert!(within_budget, "the digest lookup took a fresh timeout");
        assert_eq!(
            runtime.pull_state(image),
            image_pull::PullState::Done { digest: None }
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn digest_lookup_is_skipped_when_the_pull_used_the_deadline() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let (dir, runtime) = digest_runtime(
            "case \"$1\" in\npull) exit 0;;\nimage) : > \"${0%/*}/inspect-started\"; echo example/expired-digest@sha256:abc;;\n*) exit 1;;\nesac",
        );
        let image = "example/expired-digest:latest";
        let timeout = Duration::from_secs(10);
        runtime
            .join_pull_with_timeout(image, timeout, pull_clock(timeout))
            .wait(&tokio_util::sync::CancellationToken::new())
            .unwrap();
        assert!(!dir.path().join("inspect-started").exists());
        assert_eq!(
            runtime.pull_state(image),
            image_pull::PullState::Done { digest: None }
        );
    }

    #[test]
    fn batch_listing_states_keep_inspect_liveness() {
        let listing = "aoe-sandbox-a\trunning\n\
                       aoe-sandbox-b\tpaused\n\
                       aoe-sandbox-c\trestarting\n\
                       aoe-sandbox-d\texited\n\
                       aoe-sandbox-e\tcreated\n\
                       aoe-sandbox-f\tdead\n\
                       aoe-sandbox-g\tremoving\n\
                       aoe-sandbox-h\tsomething-new\n\
                       other-aoe-sandbox-i\trunning\n\
                       aoe-sandbox-j\n";
        let states = parse_batch_states(listing, "aoe-sandbox-");
        let cases = [
            ("aoe-sandbox-a", ContainerState::Running, Some(true)),
            ("aoe-sandbox-b", ContainerState::Paused, Some(true)),
            ("aoe-sandbox-c", ContainerState::Restarting, Some(true)),
            ("aoe-sandbox-d", ContainerState::Exited, Some(false)),
            ("aoe-sandbox-e", ContainerState::Created, Some(false)),
            ("aoe-sandbox-f", ContainerState::Dead, Some(false)),
            ("aoe-sandbox-g", ContainerState::Other, None),
            ("aoe-sandbox-h", ContainerState::Other, None),
        ];
        assert_eq!(states.len(), cases.len(), "{states:?}");
        for (name, state, live) in cases {
            assert_eq!(states[name], state, "{name}");
            assert_eq!(state.is_live(), live, "{name}");
        }
        let running: HashMap<String, bool> = states
            .iter()
            .map(|(name, state)| (name.clone(), *state == ContainerState::Running))
            .collect();
        assert!(running["aoe-sandbox-a"]);
        assert!(!running["aoe-sandbox-b"]);
    }

    #[test]
    fn workspace_root_label_parses_strictly() {
        use crate::session::DirectoryIdentity;
        assert_eq!(
            parse_workspace_root_label("7:42").unwrap(),
            DirectoryIdentity { dev: 7, ino: 42 }
        );
        for invalid in ["", " ", "junk", "7:", ":1", "7:x", "7:42:1"] {
            assert!(parse_workspace_root_label(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn docker_bind_sources_resolve_to_host_paths() {
        let project = std::path::Path::new("/Users/me/repo");
        for (source, is_project) in [
            ("/Users/me/repo", true),
            ("/host_mnt/Users/me/repo", true),
            ("/host_mnt/Users/me/repo/", true),
            ("/host_mnt/Users/me/other", false),
            ("/host_mntUsers/me/repo", false),
        ] {
            let payload = serde_json::json!([{
                "Id": "container-id",
                "State": {"Running": true},
                "Mounts": [{
                    "Type": "bind",
                    "Source": source,
                    "Destination": "/workspace",
                    "RW": true,
                }],
            }]);
            let inspected = ContainerRuntime::parse_inspected_container(&payload).unwrap();
            let host = std::path::Path::new(&inspected.bind_mounts[0].host_path);
            assert_eq!(host == project, is_project, "{source}");
        }
    }

    #[test]
    fn docker_volume_inspection_classifies_host_exposure_fail_closed() {
        let mount = |name: &str, destination: &str| {
            serde_json::json!({
                "Type": "volume",
                "Name": name,
                "Source": format!("/var/lib/docker/volumes/{name}/_data"),
                "Destination": destination,
                "RW": true,
            })
        };
        let payload = serde_json::json!([{
            "Id": "container-id",
            "State": {"Running": true},
            "Mounts": [
                mount("ordinary-empty", "/cache-empty"),
                mount("ordinary-null", "/cache-null"),
                mount("host-bind", "/host-data"),
                mount("plugin", "/plugin-data"),
                mount("unknown-options", "/unknown-data"),
            ],
        }]);
        let mut inspected = ContainerRuntime::parse_inspected_container(&payload).unwrap();
        ContainerRuntime::resolve_docker_volume_mounts(&mut inspected, |name| {
            Ok(match name {
                "ordinary-empty" => serde_json::json!([{"Driver": "local", "Options": {}}]),
                "ordinary-null" => serde_json::json!([{"Driver": "local", "Options": null}]),
                "host-bind" => serde_json::json!([{
                    "Driver": "local",
                    "Options": {"type": "none", "o": "bind", "device": "/srv/data"},
                }]),
                "plugin" => serde_json::json!([{"Driver": "cloud-plugin", "Options": null}]),
                "unknown-options" => serde_json::json!([{
                    "Driver": "local",
                    "Options": {"type": "none", "o": "bind", "device": "relative"},
                }]),
                _ => unreachable!(),
            })
        })
        .unwrap();

        assert_eq!(
            inspected
                .ordinary_mounts
                .iter()
                .filter_map(|mount| mount.name.as_deref())
                .collect::<Vec<_>>(),
            ["ordinary-empty", "ordinary-null"]
        );
        assert!(inspected.bind_mounts.iter().any(|mount| {
            mount.host_path == "/srv/data" && mount.container_path == "/host-data"
        }));
        assert_eq!(
            inspected
                .opaque_mounts
                .iter()
                .filter_map(|mount| mount.name.as_deref())
                .collect::<Vec<_>>(),
            ["plugin", "unknown-options"]
        );
    }

    #[test]
    fn a_docker_vm_on_this_machine_shares_its_files() {
        let shared = [
            ".docker/run/docker.sock",
            ".docker/desktop/docker.sock",
            ".orbstack/run/docker.sock",
            ".rd/docker.sock",
        ];
        let home_only = [
            ".colima/docker.sock",
            ".colima/work/docker.sock",
            ".config/colima/default/docker.sock",
        ];
        let shared = shared.map(|socket| (format!("unix:///home/me/{socket}"), HostFiles::Shared));
        let unseen = [
            "tcp://127.0.0.1:2375",
            "ssh://me@host",
            "unix:///home/me/forwarded.sock",
            "unix:///home/other/.rd/docker.sock",
        ];
        let unseen = unseen.map(|endpoint| (endpoint.to_string(), HostFiles::Unseen));
        let home_only =
            home_only.map(|socket| (format!("unix:///home/me/{socket}"), HostFiles::SharedHome));
        for (endpoint, files) in shared.into_iter().chain(home_only).chain(unseen) {
            let home = std::path::Path::new("/home/me");
            assert_eq!(
                docker_host_files(&endpoint, home, false),
                files,
                "{endpoint}"
            );
        }
    }

    /// Each runtime reports the part of a source it mounted in its own place, and a plan from
    /// the same `--mount` is the same delivery, one from another `--mount` is not.
    #[test]
    fn an_unchanged_mount_matches_what_the_runtime_reports() {
        use crate::containers::fresh_inputs::{delivered, FreshInputs};
        use serde_json::json;
        use RuntimeKind::{Docker, Podman};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("key"), "").unwrap();
        let source = dir.path().to_string_lossy().into_owned();
        let volume =
            json!({"Type": "volume", "Name": "gcloud", "Destination": "/root", "RW": true});
        let bind = json!({"Type": "bind", "Source": source, "Destination": "/root", "RW": true});
        let with = |mount: &Value, key: &str, value: Value| {
            let mut mount = mount.clone();
            mount[key] = value;
            mount
        };
        let unnamed = with(&volume, "Name", json!("f".repeat(64)));
        let asked = |options: Value| json!([with(&options, "Target", json!("/root/"))]);
        let options = json!({"DriverConfig": {"Options": {"o": "addr=1,ro", "type": "nfs"}}});
        // (runtime, the mount in `Mounts`, `HostConfig.Mounts`, the `--mount` it comes from
        // without its target, another one). e6bc56225b refused all but the plain ones.
        let rows = [
            (
                Docker,
                volume.clone(),
                Value::Null,
                "src=gcloud",
                "src=other",
            ),
            (
                Docker,
                volume.clone(),
                asked(json!({"Source": "gcloud", "VolumeOptions": {"Subpath": "sub/dir"}})),
                "src=gcloud,volume-subpath=sub/dir",
                "src=gcloud,volume-subpath=sub",
            ),
            (
                Podman,
                with(&volume, "SubPath", json!("/sub")),
                Value::Null,
                "src=gcloud,subpath=/sub",
                "src=gcloud",
            ),
            (
                Podman,
                with(&bind, "Options", json!(["rbind"])),
                Value::Null,
                "type=bind,src=@",
                "type=bind,src=@,bind-nonrecursive",
            ),
            (
                Podman,
                with(&bind, "Options", json!(["bind"])),
                Value::Null,
                "type=bind,src=@,bind-nonrecursive",
                "type=bind,src=@",
            ),
            (
                Docker,
                bind.clone(),
                asked(json!({"Source": "@", "BindOptions": {"NonRecursive": true}})),
                "type=bind,src=@,bind-recursive=disabled",
                "type=bind,src=@",
            ),
            (
                Docker,
                unnamed,
                asked(json!({"VolumeOptions": options})),
                "volume-opt=type=nfs,\"volume-opt=o=addr=1,ro\"",
                "volume-opt=type=nfs,\"volume-opt=o=addr=2,ro\"",
            ),
        ];
        for (kind, mount, asked, arg, other) in rows {
            let inspected = json!([{
                "Id": "id",
                "State": {"Running": true},
                "Mounts": [mount],
                "HostConfig": {"Mounts": asked},
            }]);
            let held = ContainerRuntime::reported_mounts(&inspected, true, true).unwrap();
            let held = delivered(&held, "/root/key").unwrap();
            assert!(held.is_some(), "{inspected}");
            let planned = |arg: &str| {
                let kind_of = if arg.starts_with("type=") {
                    ""
                } else {
                    "type=volume,"
                };
                let mount = format!("{kind_of}{},dst=/root", arg.replace('@', &source));
                let mut config = ContainerConfig::default();
                config.run_policy.extra_run_args = vec!["--mount".into(), mount];
                let fresh = FreshInputs::new(&config, kind).unwrap();
                let mounts = fresh.mounts(&config, |_| Ok(Vec::new())).unwrap();
                delivered(&mounts, "/root/key").unwrap()
            };
            assert_eq!(planned(arg), held, "{arg} {inspected}");
            assert_ne!(planned(other), held, "{other} {inspected}");
        }
    }

    #[test]
    fn test_apple_container_inspect_shapes() {
        use serde_json::json;
        let cases = [
            (json!([{"status": "running"}]), Some("running")),
            (json!([{"status": "stopped"}]), Some("stopped")),
            (
                json!([{"status": {"state": "running", "networks": [], "startedDate": "2026-08-04T10:36:08Z"}}]),
                Some("running"),
            ),
            (json!([{"status": {"state": "stopped"}}]), Some("stopped")),
            (json!([{"status": {"state": 3}}]), None),
            (json!([{"status": {"phase": "running"}}]), None),
            (json!([{"status": 3}]), None),
            (json!([{"status": null}]), None),
            (json!([{}]), None),
            (json!([]), None),
        ];
        for (payload, expected) in cases {
            let result = ContainerRuntime::apple_container_inspect_state(&payload);
            match expected {
                Some(state) => {
                    let parsed = result.unwrap_or_else(|e| panic!("{payload}: {e}"));
                    assert_eq!(parsed, state);
                }
                None => assert!(result.is_err(), "expected Err for {payload}"),
            }
        }

        let id_cases = [
            (json!([{"id": "new-id"}]), Some("new-id")),
            (
                json!([{"configuration": {"id": "legacy-id"}}]),
                Some("legacy-id"),
            ),
            (json!([{"id": ""}]), None),
            (json!([{"id": "  trimmed-id  "}]), Some("trimmed-id")),
            (json!([{"id": "   "}]), None),
            (json!([{"id": 3}]), None),
            (json!([{}]), None),
            (json!([]), None),
        ];
        for (payload, expected) in id_cases {
            let result = ContainerRuntime::apple_container_inspect_id(&payload);
            match expected {
                Some(id) => assert_eq!(
                    result.unwrap_or_else(|error| panic!("{payload}: {error}")),
                    id
                ),
                None => assert!(result.is_err(), "expected Err for {payload}"),
            }
        }

        let key = "com.agent-of-empires.mount-fingerprint";
        let payload = json!([{"configuration": {"labels": {(key): "expected"}}}]);
        assert_eq!(
            ContainerRuntime::apple_container_inspect_label(&payload, key).unwrap(),
            Some("expected")
        );
        for payload in [json!([{}]), json!([{"configuration": {"labels": {}}}])] {
            assert_eq!(
                ContainerRuntime::apple_container_inspect_label(&payload, key).unwrap(),
                None
            );
        }
        let container = json!([{"configuration": {
            "platform": {"os": "linux", "architecture": "arm64"},
            "initProcess": {"environment": ["KEY=a=b", "PATH=/bin"]},
        }}]);
        assert_eq!(
            ContainerRuntime::apple_container_env(&container).unwrap(),
            ["KEY=a=b", "PATH=/bin"]
        );
        let variant = |arch: &str, config: Value| {
            json!({
                "platform": {"os": "linux", "architecture": arch, "variant": "v8"},
                "config": {"config": config},
            })
        };
        let amd = variant("amd64", json!({"Env": ["KEY=amd"]}));
        for (arm, expected) in [
            (json!({"Env": ["KEY=arm"]}), vec!["KEY=arm"]),
            (json!({}), vec![]),
        ] {
            let image = json!([{"variants": [amd, variant("arm64", arm)]}]);
            assert_eq!(
                ContainerRuntime::apple_image_env(&container, &image).unwrap(),
                expected
            );
        }
        assert!(
            ContainerRuntime::apple_image_env(&container, &json!([{"variants": [amd]}])).is_err()
        );
        for init in [
            json!({}),
            json!({"environment": null}),
            json!({"environment": ["s3cret", 3]}),
        ] {
            let error = ContainerRuntime::apple_container_env(
                &json!([{"configuration": {"initProcess": init}}]),
            )
            .unwrap_err();
            assert!(!error.to_string().contains("s3cret"));
        }

        for payload in [
            json!([{"configuration": {"labels": []}}]),
            json!([{"configuration": {"labels": {(key): 3}}}]),
        ] {
            assert!(
                ContainerRuntime::apple_container_inspect_label(&payload, key).is_err(),
                "expected Err for {payload}"
            );
        }
    }

    fn oneshot_argv() -> Vec<String> {
        [
            "claude",
            "-p",
            "--model",
            "haiku",
            "name this: `rm -rf /` $(id) \"quoted\" 'single'\nsecond line",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    #[test]
    fn build_exec_argv_apple_container_wraps_for_path_without_splicing() {
        let argv = ContainerRuntime::apple_container().build_exec_argv(
            "aoe-sandbox-test1234",
            "/workspace",
            &oneshot_argv(),
        );
        assert_eq!(
            &argv[..9],
            &[
                "container",
                "exec",
                "-w",
                "/workspace",
                "aoe-sandbox-test1234",
                "/bin/sh",
                "-c",
                "exec \"$@\"",
                "sh",
            ]
        );
        assert_eq!(&argv[9..], &oneshot_argv()[..]);

        let printf = ["/usr/bin/printf", "/bin/printf"]
            .into_iter()
            .find(|candidate| std::path::Path::new(candidate).exists())
            .expect("an absolute printf to prove PATH independence with");
        let executable = ContainerRuntime::apple_container().build_exec_argv(
            "aoe-sandbox-test1234",
            "",
            &[printf.to_string(), "PATH_INDEPENDENT".to_string()],
        );
        let output = std::process::Command::new(&executable[3])
            .args(&executable[4..])
            .env_clear()
            .env("PATH", "/definitely-missing")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{printf} must run with no usable PATH, got {output:?}"
        );
        assert_eq!(output.stdout, b"PATH_INDEPENDENT");
    }
}
