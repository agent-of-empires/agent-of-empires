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
        let remove = |target: &str| match runtime.base.remove_with_command(
            target,
            false,
            &mut self.command(&[]),
        ) {
            Ok(()) => Ok(true),
            Err(DockerError::ContainerNotFound(_)) => Ok(false),
            Err(error) => Err(error),
        };
        let removed = remove(id)?;
        // A replaced one still mounts the slot too.
        for aside in super::aside::list(&runtime, &mut self.command(&[]), name)? {
            remove(&aside)?;
        }
        Ok(removed)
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

/// A frozen command route and the physical engine/store checked through it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SandboxSwitchRuntime {
    pub snapshot: RuntimeExecutionSnapshot,
    proof: SandboxSwitchEngine,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum SandboxSwitchEngine {
    Docker {
        id: String,
    },
    Podman {
        endpoint: String,
        graph_root: String,
        run_root: String,
        driver: String,
    },
    Apple,
}

/// An observed guest, not merely the name through which it was found.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SandboxSwitchGuest {
    pub name: String,
    pub id: String,
    pub switch_label: Option<String>,
    engine: SandboxSwitchEngine,
    apple_route: Option<RuntimeExecutionSnapshot>,
    incarnation: Option<String>,
}

impl SandboxSwitchGuest {
    /// A rename does not transfer custody to a different guest.
    pub fn same_guest(&self, other: &Self) -> bool {
        self.id == other.id
            && self.engine == other.engine
            && self.switch_label == other.switch_label
            && self.apple_route == other.apple_route
            && self.incarnation == other.incarnation
            && (!matches!(self.engine, SandboxSwitchEngine::Apple)
                || self.incarnation.is_some() && self.apple_route.is_some())
    }
}

impl SandboxSwitchRuntime {
    pub fn capture(runtime: &ContainerRuntime) -> anyhow::Result<Self> {
        Self::from_snapshot(RuntimeExecutionSnapshot::capture(runtime)?)
    }

    /// Check the saved route, without resolving the user's current runtime settings.
    pub fn from_snapshot(snapshot: RuntimeExecutionSnapshot) -> anyhow::Result<Self> {
        let proof = Self::observe_engine(&snapshot)?;
        Ok(Self { snapshot, proof })
    }

    fn observe_engine(snapshot: &RuntimeExecutionSnapshot) -> anyhow::Result<SandboxSwitchEngine> {
        use crate::session::ContainerRuntimeName as Name;
        anyhow::ensure!(
            snapshot.program.is_absolute() && snapshot.cwd.is_absolute(),
            "the recorded sandbox runtime does not have an absolute command route"
        );
        Ok(match snapshot.kind {
            Name::Docker => {
                let info = snapshot.probe_json(&["info", "--format", "{{json .ID}}"])?;
                let id = nonempty_string(Some(&info), "Docker engine identity")?;
                SandboxSwitchEngine::Docker { id: id.into() }
            }
            Name::Podman => {
                let info = snapshot.probe_json(&[
                    "info",
                    "--format",
                    r#"{"store":{{json .Store}},"remote":{{json .Host.ServiceIsRemote}}}"#,
                ])?;
                anyhow::ensure!(
                    info.get("remote").and_then(Value::as_bool)
                        == Some(snapshot.endpoint != "local://podman"),
                    "Podman did not confirm the recorded transport locality"
                );
                let graph_root =
                    nonempty_string(info.pointer("/store/graphRoot"), "Podman graph root")?;
                let run_root = nonempty_string(info.pointer("/store/runRoot"), "Podman run root")?;
                anyhow::ensure!(
                    std::path::Path::new(graph_root).is_absolute()
                        && std::path::Path::new(run_root).is_absolute(),
                    "Podman did not identify absolute store roots"
                );
                SandboxSwitchEngine::Podman {
                    endpoint: snapshot.endpoint.clone(),
                    graph_root: graph_root.into(),
                    run_root: run_root.into(),
                    driver: nonempty_string(
                        info.pointer("/store/graphDriverName"),
                        "Podman storage driver",
                    )?
                    .into(),
                }
            }
            Name::AppleContainer => {
                snapshot.probe(&["system", "status"])?;
                SandboxSwitchEngine::Apple
            }
        })
    }

    pub fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            Self::observe_engine(&self.snapshot)? == self.proof,
            "the recorded sandbox engine or store has changed; all guests were kept"
        );
        Ok(())
    }

    pub fn same_runtime(&self, other: &Self) -> bool {
        self.snapshot.kind == other.snapshot.kind
            && self.proof == other.proof
            && (!matches!(self.proof, SandboxSwitchEngine::Apple)
                || self.snapshot == other.snapshot)
    }

    /// Apple exposes only a reusable name to delete, not a conditional incarnation handle.
    pub fn supports_exact_mutation(&self) -> bool {
        !matches!(self.proof, SandboxSwitchEngine::Apple)
    }

    pub fn inspect(&self, target: &str) -> anyhow::Result<Option<SandboxSwitchGuest>> {
        self.check()?;
        let guest = self.inspect_checked(target)?;
        self.check()?;
        Ok(guest)
    }

    fn inspect_checked(&self, target: &str) -> anyhow::Result<Option<SandboxSwitchGuest>> {
        anyhow::ensure!(
            !target.is_empty() && !target.starts_with('-'),
            "invalid sandbox target"
        );
        let format = if matches!(self.proof, SandboxSwitchEngine::Podman { .. }) {
            r#"{"id":{{json .ID}},"name":{{json .Name}},"labels":{{json .Config.Labels}}}"#
        } else {
            r#"{"id":{{json .Id}},"name":{{json .Name}},"labels":{{json .Config.Labels}}}"#
        };
        let mut command = self.snapshot.command(&[]);
        if matches!(self.proof, SandboxSwitchEngine::Apple) {
            command.args(["inspect", target]);
        } else {
            command.args(["container", "inspect", "--format", format, target]);
        }
        let runtime = self.snapshot.runtime();
        let output = runtime.base.probe_output(&mut command)?;
        if !output.status.success() {
            // Only a runtime-recognized missing guest is absence. A timeout,
            // denial, or connectivity failure cannot clear recorded custody.
            let stderr = std::str::from_utf8(&output.stderr)?;
            anyhow::ensure!(
                output.status.code().is_some(),
                "sandbox inspect was interrupted"
            );
            runtime.base.classify_probe_failure(stderr)?;
            return Ok(None);
        }
        let inspected: Value = serde_json::from_slice(&output.stdout)?;
        self.guest_from_inspect(target, &inspected)
    }

    fn guest_from_inspect(
        &self,
        target: &str,
        inspected: &Value,
    ) -> anyhow::Result<Option<SandboxSwitchGuest>> {
        let apple = matches!(self.proof, SandboxSwitchEngine::Apple);
        let inspected = if apple {
            let guests = inspected
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("Apple inspect did not return an inventory"))?;
            if guests.is_empty() {
                return Ok(None);
            }
            anyhow::ensure!(
                guests.len() == 1,
                "sandbox inspect returned more than one guest"
            );
            &guests[0]
        } else {
            inspected
        };
        let id = nonempty_string(
            if apple {
                inspected
                    .get("id")
                    .or_else(|| inspected.pointer("/configuration/id"))
            } else {
                inspected.get("id")
            },
            "sandbox identity",
        )?;
        if !apple {
            anyhow::ensure!(
                full_container_id(id),
                "sandbox inspect did not return a full container ID"
            );
        }
        let name = if apple {
            id
        } else {
            nonempty_string(inspected.get("name"), "sandbox name")?.trim_start_matches('/')
        };
        let observed_target = if !apple && full_container_id(target) {
            id
        } else {
            name
        };
        anyhow::ensure!(
            !name.is_empty() && target == observed_target,
            "sandbox inspect returned a different guest"
        );
        let labels = if apple {
            inspected.pointer("/configuration/labels")
        } else {
            inspected.get("labels")
        };
        let switch_label = match labels {
            Some(Value::Object(labels)) => labels
                .get(super::container_interface::SWITCH_LABEL)
                .map(|value| {
                    nonempty_string(Some(value), "sandbox switch label").map(str::to_owned)
                })
                .transpose()?,
            Some(Value::Null) if !apple => None,
            _ => anyhow::bail!("sandbox inspect did not establish its labels"),
        };
        let incarnation = if apple {
            let created = nonempty_string(
                inspected.pointer("/configuration/creationDate"),
                "Apple guest creation date",
            )?;
            let timestamp = created.parse::<jiff::Timestamp>()?;
            anyhow::ensure!(
                timestamp.as_second() > 0,
                "Apple guest has no creation evidence"
            );
            // Some CLI releases round creationDate to seconds. A per-create switch UUID
            // is then required; a reusable name and rounded time are not an incarnation.
            anyhow::ensure!(
                timestamp.subsec_nanosecond() != 0
                    || switch_label
                        .as_deref()
                        .is_some_and(|label| uuid::Uuid::parse_str(label).is_ok()),
                "Apple guest has no precise incarnation evidence; it was kept"
            );
            Some(created.into())
        } else {
            None
        };
        Ok(Some(SandboxSwitchGuest {
            name: name.into(),
            id: id.into(),
            switch_label,
            engine: self.proof.clone(),
            apple_route: apple.then(|| self.snapshot.clone()),
            incarnation,
        }))
    }

    /// Preparation must not adopt or sweep an earlier switch's parked guests.
    pub fn ensure_no_asides(&self, usual_name: &str) -> anyhow::Result<()> {
        self.check()?;
        let has_asides = if matches!(self.proof, SandboxSwitchEngine::Apple) {
            let inventory = self
                .snapshot
                .probe_json(&["list", "--all", "--format", "json"])?;
            let guests = inventory
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("Apple list did not return an inventory"))?;
            let mut found = false;
            for guest in guests {
                let name = nonempty_string(
                    guest
                        .get("id")
                        .or_else(|| guest.pointer("/configuration/id")),
                    "Apple guest name",
                )?;
                found |= name.strip_suffix(usual_name).is_some_and(|prefix| {
                    matches!(prefix, "old-" | "moved-") || prefix.starts_with("tool-")
                });
            }
            found
        } else {
            !super::aside::list(
                &self.snapshot.runtime(),
                &mut self.snapshot.command(&[]),
                usual_name,
            )?
            .is_empty()
        };
        anyhow::ensure!(
            !has_asides,
            "an earlier sandbox guest is still parked; all guests were kept"
        );
        self.check()
    }

    fn owned_guest(
        &self,
        guest: &SandboxSwitchGuest,
    ) -> anyhow::Result<Option<SandboxSwitchGuest>> {
        anyhow::ensure!(
            guest.engine == self.proof
                && match self.proof {
                    SandboxSwitchEngine::Apple => {
                        guest.apple_route.as_ref() == Some(&self.snapshot)
                            && guest.incarnation.is_some()
                    }
                    _ => {
                        guest.apple_route.is_none()
                            && guest.incarnation.is_none()
                            && full_container_id(&guest.id)
                    }
                },
            "sandbox guest belongs to another runtime"
        );
        let current = self.inspect(&guest.id)?;
        if let Some(current) = &current {
            anyhow::ensure!(
                guest.same_guest(current),
                "sandbox guest incarnation has changed; it was kept"
            );
        }
        Ok(current)
    }

    /// Stops only the recorded guest, through the saved command route.
    pub fn stop_exact(&self, guest: &SandboxSwitchGuest) -> anyhow::Result<()> {
        if self.owned_guest(guest)?.is_none() {
            return Ok(());
        }
        self.snapshot.stop_container(&guest.id)?;
        if self.owned_guest(guest)?.is_none() {
            return Ok(());
        }
        anyhow::ensure!(
            !self.guest_running(guest)?,
            "the recorded sandbox guest is still running"
        );
        Ok(())
    }

    /// Starts a proved reuse without selecting the current runtime configuration again.
    pub fn start_exact(&self, guest: &SandboxSwitchGuest) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.owned_guest(guest)?.is_some(),
            "the recorded sandbox guest is absent"
        );
        self.snapshot.probe(&["start", &guest.id])?;
        anyhow::ensure!(
            self.owned_guest(guest)?.is_some(),
            "the started sandbox guest is absent"
        );
        anyhow::ensure!(
            self.guest_running(guest)?,
            "the recorded sandbox guest did not stay running"
        );
        Ok(())
    }

    pub fn require_running(&self, guest: &SandboxSwitchGuest) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.owned_guest(guest)?.is_some() && self.guest_running(guest)?,
            "the staged sandbox guest is not running on its saved runtime"
        );
        Ok(())
    }

    fn guest_running(&self, guest: &SandboxSwitchGuest) -> anyhow::Result<bool> {
        let running = if matches!(self.proof, SandboxSwitchEngine::Apple) {
            let inspected = self.snapshot.probe_json(&["inspect", &guest.id])?;
            anyhow::ensure!(
                self.guest_from_inspect(&guest.id, &inspected)?
                    .is_some_and(|current| guest.same_guest(&current)),
                "Apple guest incarnation has changed; it was kept"
            );
            let status = inspected.pointer("/0/status");
            match status.and_then(|status| {
                status
                    .as_str()
                    .or_else(|| status.get("state").and_then(Value::as_str))
            }) {
                Some("running") => true,
                Some("stopped") => false,
                _ => anyhow::bail!("Apple guest running state could not be established"),
            }
        } else {
            self.snapshot
                .probe_json(&[
                    "container",
                    "inspect",
                    "-f",
                    "{{json .State.Running}}",
                    &guest.id,
                ])?
                .as_bool()
                .ok_or_else(|| anyhow::anyhow!("sandbox running state could not be established"))?
        };
        self.check()?;
        Ok(running)
    }

    /// Confirms no running use of the exact old guest before retirement.
    pub fn stopped_or_absent(&self, guest: &SandboxSwitchGuest) -> anyhow::Result<bool> {
        if self.owned_guest(guest)?.is_none() {
            return Ok(true);
        }
        Ok(!self.guest_running(guest)?)
    }

    /// Let the engine reject a running predecessor instead of forcing retirement.
    pub fn remove_stopped_exact(&self, guest: &SandboxSwitchGuest) -> anyhow::Result<()> {
        if self.owned_guest(guest)?.is_none() {
            return Ok(());
        }
        anyhow::ensure!(
            self.supports_exact_mutation(),
            "this runtime cannot remove an exact guest incarnation; it was kept"
        );
        self.snapshot.probe(&["rm", "--", &guest.id])?;
        anyhow::ensure!(
            self.inspect(&guest.id)?.is_none(),
            "the recorded sandbox guest remains after removal"
        );
        Ok(())
    }

    /// Removes only this immutable guest ID, never its replacement or any volumes.
    /// The caller must exclude live users and hold the session's lifecycle exclusion.
    pub fn remove_exact(&self, guest: &SandboxSwitchGuest) -> anyhow::Result<()> {
        if self.owned_guest(guest)?.is_none() {
            return Ok(());
        }
        anyhow::ensure!(
            self.supports_exact_mutation(),
            "this runtime cannot remove an exact guest incarnation; it was kept"
        );
        self.snapshot.probe(&["rm", "-f", "--", &guest.id])?;
        anyhow::ensure!(
            self.inspect(&guest.id)?.is_none(),
            "the recorded sandbox guest remains after removal"
        );
        Ok(())
    }

    /// Parks exactly the stopped predecessor under the existing replacement-aside name.
    pub fn park_exact(&self, guest: &SandboxSwitchGuest, usual_name: &str) -> anyhow::Result<()> {
        let aside = format!("old-{usual_name}");
        self.rename_exact(guest, usual_name, &aside)
    }

    /// Restores only this predecessor, refusing any different guest occupying its usual name.
    pub fn rename_back(&self, guest: &SandboxSwitchGuest, usual_name: &str) -> anyhow::Result<()> {
        let aside = format!("old-{usual_name}");
        self.rename_exact(guest, &aside, usual_name)
    }

    fn rename_exact(
        &self,
        guest: &SandboxSwitchGuest,
        source: &str,
        destination: &str,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !destination.is_empty() && !destination.starts_with('-'),
            "invalid sandbox destination name"
        );
        let current = self
            .owned_guest(guest)?
            .ok_or_else(|| anyhow::anyhow!("the recorded sandbox guest is absent"))?;
        if current.name == destination {
            return Ok(());
        }
        anyhow::ensure!(
            current.name == source,
            "the sandbox guest moved unexpectedly; it was kept"
        );
        anyhow::ensure!(
            self.supports_exact_mutation(),
            "this runtime cannot rename an exact guest; it was kept"
        );
        anyhow::ensure!(
            self.inspect(destination)?.is_none(),
            "another sandbox guest occupies the destination; both were kept"
        );
        anyhow::ensure!(
            !self.guest_running(guest)?,
            "the sandbox guest could not be proved stopped; it was kept"
        );
        self.snapshot.probe(&["rename", &guest.id, destination])?;
        let renamed = self
            .inspect(destination)?
            .ok_or_else(|| anyhow::anyhow!("renamed sandbox guest is absent"))?;
        anyhow::ensure!(
            guest.same_guest(&renamed),
            "sandbox rename did not preserve the recorded guest"
        );
        Ok(())
    }
}

fn full_container_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn nonempty_string<'a>(value: Option<&'a Value>, what: &str) -> anyhow::Result<&'a str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("runtime did not establish {what}"))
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
    fn switch_guest_identity_survives_rename_but_not_substitution() {
        let runtime = SandboxSwitchRuntime {
            snapshot: snapshot(true).runtime,
            proof: SandboxSwitchEngine::Docker {
                id: "engine".into(),
            },
        };
        let id = "a".repeat(64);
        let mut inspected = serde_json::json!({"id": id, "name": "/usual", "labels": {}});
        let original = runtime
            .guest_from_inspect("usual", &inspected)
            .unwrap()
            .unwrap();
        inspected["name"] = "old-usual".into();
        let parked = runtime
            .guest_from_inspect(&id, &inspected)
            .unwrap()
            .unwrap();
        assert!(original.same_guest(&parked));
        inspected["id"] = "b".repeat(64).into();
        let replacement = runtime
            .guest_from_inspect("old-usual", &inspected)
            .unwrap()
            .unwrap();
        assert!(!original.same_guest(&replacement));
        inspected["name"] = id.clone().into();
        assert!(runtime.guest_from_inspect(&id, &inspected).is_err());
    }

    #[test]
    fn apple_switch_guest_requires_an_incarnation_on_its_saved_route() {
        let mut runtime = SandboxSwitchRuntime {
            snapshot: snapshot(true).runtime,
            proof: SandboxSwitchEngine::Apple,
        };
        runtime.snapshot.kind = ContainerRuntimeName::AppleContainer;
        let mut inspected = serde_json::json!([{"configuration": {
            "id": "usual", "labels": {}, "creationDate": "2026-12-31T12:00:00Z"
        }}]);
        assert!(runtime.guest_from_inspect("usual", &inspected).is_err());
        inspected[0]["configuration"]["creationDate"] = "2026-12-31T12:00:00.123456789Z".into();
        let guest = runtime
            .guest_from_inspect("usual", &inspected)
            .unwrap()
            .unwrap();
        runtime.snapshot.program = "/another/container".into();
        let other_route = runtime
            .guest_from_inspect("usual", &inspected)
            .unwrap()
            .unwrap();
        assert!(!guest.same_guest(&other_route));
        inspected[0]["configuration"]["creationDate"] = "2026-12-31T12:00:01.123456789Z".into();
        let recycled = runtime
            .guest_from_inspect("usual", &inspected)
            .unwrap()
            .unwrap();
        assert!(!other_route.same_guest(&recycled));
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
