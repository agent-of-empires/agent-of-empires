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
    /// Frozen runtime-wide transport or store arguments.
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
    pub(crate) fn runtime(&self) -> ContainerRuntime {
        match self.kind {
            crate::session::ContainerRuntimeName::Docker => ContainerRuntime::docker(),
            crate::session::ContainerRuntimeName::Podman => ContainerRuntime::podman(),
            crate::session::ContainerRuntimeName::AppleContainer => {
                ContainerRuntime::apple_container()
            }
        }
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

    /// This runtime, run from `/` when its folder is gone: a deleted folder would read as a
    /// program that is not installed.
    pub(crate) fn reachable(&self) -> Self {
        let mut runtime = self.clone();
        if !runtime.cwd.is_dir() {
            runtime.cwd = "/".into();
        }
        runtime
    }

    /// Resolve the route before inspecting any worktree hold. A saved route takes
    /// precedence, even if its CLI or store is no longer reachable.
    pub(crate) fn for_worktree_release(runtime: &ContainerRuntime) -> anyhow::Result<Self> {
        let mut route = match runtime.recorded_route() {
            Some(recorded) => recorded.reachable(),
            None => Self::capture(runtime)?,
        };
        if runtime.kind == RuntimeKind::Podman && route.endpoint == "local://podman" {
            // Do not let a change to the default connection send this probe to a remote store.
            route.global_arguments.push("--remote=false".to_owned());
            let store = route.probe_json(&["info", "--format", "{{json .Store}}"])?;
            route
                .global_arguments
                .extend(local_podman_store_args(&store)?);
        }
        Ok(route)
    }

    /// Resolve a candidate on this route, accepting only a full engine ID or
    /// corroborated absence. Apple has no immutable ID and uses a separate check.
    pub(crate) fn worktree_container_id(&self, target: &str) -> anyhow::Result<Option<String>> {
        use super::error::DockerError;

        let runtime = self.runtime();
        anyhow::ensure!(
            runtime.kind != RuntimeKind::AppleContainer,
            "Apple Container does not provide immutable container IDs"
        );
        anyhow::ensure!(
            !target.is_empty() && !target.starts_with('-'),
            "invalid sandbox container target"
        );
        let id = match runtime.inspect_container_id_with_command(target, &mut self.command(&[])) {
            Ok(id) => {
                self.validate_worktree_target(&id)?;
                Some(id)
            }
            Err(DockerError::ContainerNotFound(_)) => None,
            Err(error) => return Err(error.into()),
        };
        anyhow::ensure!(
            id.is_some() == self.container_exists(target)?,
            "contradictory sandbox container identity and existence for {target:?}"
        );
        Ok(id)
    }

    pub(crate) fn worktree_container_running(&self, id: &str) -> anyhow::Result<bool> {
        self.validate_worktree_target(id)?;
        let runtime = self.runtime();
        let mut command = self.command(&[]);
        if runtime.kind == RuntimeKind::Podman {
            return Ok(runtime.podman_worktree_container_running(id, &mut command)?);
        }
        Ok(runtime.is_container_running_with_command(id, &mut command)?)
    }

    /// Remove an admitted stopped container without force. For Apple the caller
    /// must recheck the container's state and custody by name immediately before this.
    pub(crate) fn discard_worktree_container(&self, id: &str) -> anyhow::Result<()> {
        use super::error::DockerError;

        self.validate_worktree_target(id)?;
        match self
            .runtime()
            .base
            .remove_with_command(id, false, &mut self.command(&[]))
        {
            Ok(()) => Ok(()),
            Err(DockerError::ContainerNotFound(_)) if !self.container_exists(id)? => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn validate_worktree_target(&self, id: &str) -> anyhow::Result<()> {
        if self.kind == crate::session::ContainerRuntimeName::AppleContainer {
            anyhow::ensure!(
                !id.is_empty() && !id.starts_with('-'),
                "invalid Apple Container name"
            );
        } else {
            anyhow::ensure!(
                id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "sandbox container inspect did not establish a full container ID"
            );
        }
        Ok(())
    }

    /// Whether container `id` runs, or may: an endpoint that does not answer proves nothing.
    pub(crate) fn may_run(&self, id: &str) -> bool {
        !matches!(
            self.runtime()
                .is_container_running_with_command(id, &mut self.reachable().command(&[])),
            Ok(false)
        )
    }

    /// Stops container `id` on this endpoint; an absent container is already stopped.
    pub(crate) fn stop_container(&self, id: &str) -> anyhow::Result<()> {
        let runtime = self.runtime();
        let args = super::runtime_base::stop_args_for(id, |args, timeout| {
            runtime
                .base
                .probe_output_with_timeout(&mut self.command(args), timeout)
                .ok()
        });
        let output = runtime.base.probe_output(&mut self.command(&args))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::ensure!(
            output.status.success() || runtime.base.is_not_found(&stderr),
            "stop failed: {}",
            stderr.trim()
        );
        Ok(())
    }

    pub fn release_stopped_slot(
        &self,
        name: &str,
        id: &str,
        discard: bool,
    ) -> anyhow::Result<bool> {
        use super::error::DockerError;
        let runtime = self.runtime();
        let apple = runtime.kind == RuntimeKind::AppleContainer;
        if !apple || self.container_exists(name)? {
            match runtime.inspect_container_id_with_command(name, &mut self.command(&[])) {
                Ok(observed) => anyhow::ensure!(observed == id, "sandbox container was replaced"),
                Err(DockerError::ContainerNotFound(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        if apple && !self.container_exists(id)? {
            return Ok(false);
        }
        anyhow::ensure!(
            !runtime.is_container_running_with_command(id, &mut self.command(&[]))?,
            "sandbox container is running"
        );
        if !discard {
            return Ok(false);
        }
        match runtime
            .base
            .remove_with_command(id, false, &mut self.command(&[]))
        {
            Ok(()) => Ok(true),
            Err(DockerError::ContainerNotFound(_)) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn container_exists(&self, id: &str) -> anyhow::Result<bool> {
        Ok(self
            .runtime()
            .does_container_exist_with_command(id, &mut self.command(&[]))?)
    }

    pub(crate) fn inspect_container(
        &self,
        id: &str,
    ) -> anyhow::Result<Option<super::container_interface::InspectedContainer>> {
        Ok(self
            .runtime()
            .inspect_container_with_command(id, || self.command(&[]))?)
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

/// Explicit `--root` and `--storage-driver` override Podman's default driver
/// options too. Reapply the options reported by `info`, not the defaults.
fn local_podman_store_args(store: &Value) -> anyhow::Result<Vec<String>> {
    let mut args = Vec::new();
    for (field, flag, required) in [
        ("graphRoot", "root", true),
        ("runRoot", "runroot", true),
        ("volumePath", "volumepath", false),
    ] {
        let value = store.get(field);
        if !required && value.is_none() {
            continue;
        }
        let path = value
            .and_then(Value::as_str)
            .filter(|path| std::path::Path::new(path).is_absolute())
            .ok_or_else(|| anyhow::anyhow!("Podman did not report an absolute {field}"))?;
        args.push(format!("--{flag}={path}"));
    }
    let driver = store
        .get("graphDriverName")
        .and_then(Value::as_str)
        .filter(|driver| !driver.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("Podman did not establish its storage driver"))?;
    args.push(format!("--storage-driver={driver}"));
    if let Some(transient) = store.get("transientStore") {
        let transient = transient
            .as_bool()
            .ok_or_else(|| anyhow::anyhow!("Podman reported an invalid transient store setting"))?;
        args.push(format!("--transient-store={transient}"));
    }
    if let Some(options) = store
        .get("graphOptions")
        .filter(|options| !options.is_null())
    {
        let options = options
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("Podman reported invalid graph options"))?;
        for (key, value) in options {
            let invalid = || anyhow::anyhow!("Podman reported an invalid graph option: {key}");
            if let Some(prefix) = key.strip_suffix(".additionalImageStores") {
                // Newer Podman reports a list alongside the legacy, lossy scalar.
                for path in value.as_array().ok_or_else(invalid)? {
                    let path = path.as_str().ok_or_else(invalid)?;
                    args.push(format!("--storage-opt={prefix}.imagestore={path}"));
                }
            } else if key.strip_suffix(".imagestore").is_none_or(|prefix| {
                !options.contains_key(&format!("{prefix}.additionalImageStores"))
            }) {
                let value = if key.ends_with(".mount_program") && value.is_object() {
                    value.get("Executable").and_then(Value::as_str)
                } else {
                    value.as_str()
                };
                args.push(format!(
                    "--storage-opt={key}={}",
                    value.ok_or_else(invalid)?
                ));
            }
        }
    }
    Ok(args)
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
        assert!(!pin
            .runtime
            .release_stopped_slot("slot-name", "pinned-id", true)?);
        assert_eq!(
            std::fs::read_to_string(calls)?,
            "logs slot-name\nlogs pinned-id\n"
        );
        Ok(())
    }

    #[test]
    fn podman_store_args_keep_reported_store_and_driver_options() -> anyhow::Result<()> {
        let store = serde_json::json!({
            "graphRoot": "/tmp/graph root",
            "runRoot": "/tmp/runroot",
            "graphDriverName": "overlay",
            "volumePath": "/tmp/volumes",
            "transientStore": true,
            "graphOptions": {
                "overlay.mount_program": {"Executable": "/usr/bin/fuse-overlayfs", "Version": "1.14"},
                "overlay.mountopt": "nodev,metacopy=on",
                "overlay.imagestore": "/tmp/last",
                "overlay.additionalImageStores": ["/tmp/first", "/tmp/last"],
            },
        });
        let args = local_podman_store_args(&store)?;
        for expected in [
            "--root=/tmp/graph root",
            "--runroot=/tmp/runroot",
            "--storage-driver=overlay",
            "--volumepath=/tmp/volumes",
            "--transient-store=true",
            "--storage-opt=overlay.mount_program=/usr/bin/fuse-overlayfs",
            "--storage-opt=overlay.mountopt=nodev,metacopy=on",
        ] {
            assert!(args.iter().any(|arg| arg == expected), "missing {expected}");
        }
        assert_eq!(
            args.iter()
                .map(String::as_str)
                .filter(|arg| arg.contains(".imagestore="))
                .collect::<Vec<_>>(),
            [
                "--storage-opt=overlay.imagestore=/tmp/first",
                "--storage-opt=overlay.imagestore=/tmp/last",
            ]
        );
        assert!(local_podman_store_args(&serde_json::json!({"graphRoot": "/tmp/other"})).is_err());
        Ok(())
    }

    #[test]
    fn worktree_release_blocks_a_paused_guest_on_the_recorded_podman_store() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut recorded = snapshot(true).runtime;
        recorded.kind = ContainerRuntimeName::Podman;
        recorded.endpoint = "local://podman".into();
        recorded.cwd = root.path().join("vanished");
        recorded.program = root.path().join("fake-podman");
        std::fs::write(
            &recorded.program,
            r#"#!/bin/sh
case "$*" in
    '--remote=false info --format {{json .Store}}')
        printf '%s\n' '{"graphRoot":"/old/graph","runRoot":"/old/run","graphDriverName":"overlay"}' ;;
    '--remote=false --root=/old/graph --runroot=/old/run --storage-driver=overlay container inspect -f {{.State.Status}} '*)
        echo paused ;;
    *) exit 2 ;;
esac
"#,
        )?;
        std::fs::set_permissions(&recorded.program, std::fs::Permissions::from_mode(0o755))?;

        let route =
            RuntimeExecutionSnapshot::for_worktree_release(&ContainerRuntime::recorded(&recorded))?;
        assert!(route.worktree_container_running(&"a".repeat(64))?);
        Ok(())
    }

    #[test]
    fn worktree_release_rejects_non_id_or_contradictory_evidence() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let id = "a".repeat(64);
        let mut route = snapshot(true).runtime;
        route.cwd = root.path().to_path_buf();
        route.program = root.path().join("fake-docker");
        std::fs::write(
            &route.program,
            format!(
                r#"#!/bin/sh
case "$*" in
    'container inspect -f {{{{.Id}}}} valid'|'container inspect -f {{{{.Id}}}} vanished') echo '{id}' ;;
    'container inspect -f {{{{.Id}}}} bogus') echo bogus ;;
    'container inspect valid'|'container inspect arrived')
        echo '[{{"Id":"{id}","State":{{"Running":false}},"Mounts":[]}}]' ;;
    'rm -v {id}'|'container inspect {id}'|'container inspect vanished'|'container inspect absent'|'container inspect -f {{{{.Id}}}} absent'|'container inspect -f {{{{.Id}}}} arrived')
        echo 'No such container' >&2; exit 1 ;;
    *) exit 2 ;;
esac
"#
            ),
        )?;
        std::fs::set_permissions(&route.program, std::fs::Permissions::from_mode(0o755))?;

        assert_eq!(route.worktree_container_id("valid")?, Some(id.clone()));
        assert_eq!(route.worktree_container_id("absent")?, None);
        for target in ["bogus", "vanished", "arrived"] {
            assert!(route.worktree_container_id(target).is_err(), "{target}");
        }
        assert!(route.discard_worktree_container("valid").is_err());
        route.discard_worktree_container(&id)?;
        Ok(())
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
