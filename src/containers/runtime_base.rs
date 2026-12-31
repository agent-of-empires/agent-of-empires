use super::container_interface::{
    docker_env_args, ContainerConfig, RunFlag, TargetEnvFile, CGROUP_PARENT_LABEL,
};
use super::error::{sanitize_stderr, DockerError, Result};
use super::image_pull::{PullContext, PullFailureReason};
use super::pull_progress::{LayerUpdate, LineBuffer};
use std::collections::HashSet;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Format printing what decides PID 1 on stop: the image ENTRYPOINT, `--init`,
/// `--stop-timeout` and the host PID of PID 1, as `|`-separated JSON.
const STOP_SETTINGS_FORMAT: &str = "{{json .Config.Entrypoint}}|{{json .HostConfig.Init}}|{{json .Config.StopTimeout}}|{{json .State.Pid}}";

/// What a pull's stderr named as the cause, read as it arrives: the end that is kept may no longer
/// hold it.
struct PullCauses {
    /// The end of what was read, so a message split between two reads is still found.
    window: Vec<u8>,
    socket: SocketMarkers,
    reason: PullFailureReason,
}

impl Default for PullCauses {
    fn default() -> Self {
        Self {
            window: Vec::new(),
            socket: SocketMarkers::default(),
            reason: PullFailureReason::Other,
        }
    }
}

impl PullCauses {
    /// Longer than any one error message.
    const OVERLAP: usize = 4096;

    fn push(&mut self, runtime: &RuntimeBase, bytes: &[u8]) {
        self.window.extend_from_slice(bytes);
        let text = String::from_utf8_lossy(&self.window);
        self.reason = self.reason.min(PullFailureReason::classify(&text));
        self.socket.add(runtime.socket_markers(&text));
        let excess = self.window.len().saturating_sub(Self::OVERLAP);
        self.window.drain(..excess);
    }
}

/// What a stderr says about the daemon socket. Kept apart, so a text read in pieces gets the same
/// answer as the whole.
#[derive(Default)]
struct SocketMarkers {
    daemon_down: bool,
    denied: bool,
    socket_named: bool,
}

impl SocketMarkers {
    fn add(&mut self, other: Self) {
        self.daemon_down |= other.daemon_down;
        self.denied |= other.denied;
        self.socket_named |= other.socket_named;
    }

    /// Only a daemon-down marker or a permission error that names the socket qualifies: the
    /// broad permission markers alone could match a registry refusal, which must stay a failed
    /// pull. Podman's socket-permission stderr also carries its daemon-down marker, so
    /// permission wins there.
    fn error(&self) -> Option<DockerError> {
        if !self.daemon_down && !(self.denied && self.socket_named) {
            return None;
        }
        Some(if self.denied {
            DockerError::PermissionDenied
        } else {
            DockerError::DaemonNotRunning
        })
    }
}

/// The host PID of PID 1 when `settings` show no ENTRYPOINT, init or explicit
/// timeout, so it can only be the appended `sleep`, or whatever the daemon
/// defaulted init to. `None` for any other setup or an unreadable answer.
fn bare_pid1(settings: Option<&str>) -> Option<&str> {
    let mut fields = settings?.split('|');
    match (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) {
        (Some("null" | "[]" | "\"\""), Some("null" | "false"), Some("null"), Some(pid), None)
            if pid != "0" && pid.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            Some(pid)
        }
        _ => None,
    }
}

/// Whether `top -eo pid,comm` output lists host process `pid` as `sleep`.
fn pid_is_sleep(top_stdout: &str, pid: &str) -> bool {
    top_stdout.lines().skip(1).any(|row| {
        let mut columns = row.split_whitespace();
        (columns.next(), columns.next(), columns.next()) == (Some(pid), Some("sleep"), None)
    })
}

/// Time the optional stop probes may use in total, so a stalled runtime delays
/// the stop itself by at most this much.
const STOP_PROBE_BUDGET: Duration = Duration::from_secs(3);

/// Full `stop` arguments for container `name`. `run` runs the given runtime
/// arguments within the given time and returns the output, or `None` when it
/// cannot run or times out. `sleep` as
/// PID 1 ignores SIGTERM, so waiting out the grace only delays SIGKILL: `-t 0`
/// needs the settings gate and `top` showing PID 1 is `sleep`. Anything else,
/// including a failed probe, keeps the runtime's grace.
pub(crate) fn stop_args_for(
    name: &str,
    mut run: impl FnMut(&[String], Duration) -> Option<std::process::Output>,
) -> Vec<String> {
    let deadline = Instant::now() + STOP_PROBE_BUDGET;
    let mut stdout = |args: &[&str]| {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        run(
            &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
            remaining,
        )
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let settings = stdout(&["inspect", "--format", STOP_SETTINGS_FORMAT, name]);
    let immediate = bare_pid1(settings.as_deref()).is_some_and(|pid| {
        stdout(&["top", name, "-eo", "pid,comm"]).is_some_and(|top| pid_is_sleep(&top, pid))
    });
    let stop: &[&str] = if immediate {
        &["stop", "-t", "0"]
    } else {
        &["stop"]
    };
    stop.iter()
        .map(|arg| (*arg).to_owned())
        .chain([name.to_owned()])
        .collect()
}

/// `docker pull` has no timeout of its own; this only fires on a wedged pull.
pub(super) const PULL_TIMEOUT: Duration = Duration::from_secs(600);

/// Sized above the default 10s stop grace so a slow but legitimate stop completes.
const RUNTIME_CMD_TIMEOUT: Duration = Duration::from_secs(60);

const RUNTIME_EXEC_TIMEOUT: Duration = Duration::from_secs(600);

/// The last `--cgroups` mode in `args`, in either argument form.
fn explicit_cgroups_mode(args: &[String]) -> Option<&str> {
    let mut mode = None;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        match arg.split_once('=') {
            Some(("--cgroups", value)) => mode = Some(value),
            None if arg == "--cgroups" => mode = args.next().or(mode),
            _ => {}
        }
    }
    mode
}

/// `--cgroups` modes that cannot be combined with `--cgroup-parent`.
fn mode_blocks_cgroup_parent(mode: &str) -> bool {
    matches!(mode, "disabled" | "split")
}

/// Whether `args` set their own `--cgroup-parent`, or a `--cgroups` mode that
/// cannot be combined with one.
fn chooses_cgroup_placement(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg == "--cgroup-parent" || arg.starts_with("--cgroup-parent="))
        || explicit_cgroups_mode(args).is_some_and(mode_blocks_cgroup_parent)
}

/// Whether `args` decide about PID 1 themselves: their own `--init`, or a PID
/// namespace or systemd mode, both of which Podman can refuse next to `--init`.
fn chooses_pid1(args: &[String]) -> bool {
    args.iter().any(|arg| {
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        matches!(flag, "--init" | "--pid" | "--systemd")
    })
}

/// The `--cgroups` default in `run --help`, which Podman takes from
/// `containers.conf`.
fn default_cgroups_mode(help: &str) -> Option<&str> {
    let line = help
        .lines()
        .find(|line| line.trim_start().starts_with("--cgroups "))?;
    let (_, rest) = line.rsplit_once("(default \"")?;
    rest.split_once('"').map(|(mode, _)| mode)
}

/// `output` is the runtime's cgroup driver followed by a field that carries
/// `rootless_marker` for a rootless daemon.
fn joins_user_slice(output: &str, rootless_marker: &str) -> bool {
    let mut words = output.split_whitespace();
    words.next() == Some("systemd")
        && words.any(|word| word.trim_matches(['[', ']']) == rootless_marker)
}

#[derive(Clone, Copy)]
pub(crate) struct RuntimeBase {
    pub binary: &'static str,
    pub name: &'static str,
    pub daemon_check_args: &'static [&'static str],
    pub pull_prefix: &'static [&'static str],
    /// Reads a pull's layer lines. `None` until the runtime's non-TTY output is captured, so
    /// its pulls show a spinner.
    pub pull_progress: Option<fn(&str) -> Option<LayerUpdate>>,
    pub remove_subcommand: &'static str,
    pub supports_read_only_volumes: bool,
    pub supports_remove_volumes: bool,
    pub supports_named_volumes: bool,
    pub supports_selinux_relabel: bool,
    /// Apple Container's `run` has no Docker-style `--network` modes.
    pub supports_network_mode: bool,
    pub supports_labels: bool,
    /// `info --format` template plus the marker in its output that means a rootless daemon; `None` where `run` has no `--cgroup-parent`.
    pub cgroup_probe: Option<(&'static str, &'static str)>,
    pub supported_run_flags: &'static [RunFlag],
    /// Whether `--init` accepts `=true` and `=false`.
    pub init_takes_value: bool,
    /// Case-insensitive stderr substrings for "container does not exist".
    pub not_found_markers: &'static [&'static str],
    /// Case-sensitive stderr substrings for "daemon is not reachable".
    pub daemon_down_markers: &'static [&'static str],
    /// Case-insensitive stderr substrings for socket permission errors.
    pub permission_denied_markers: &'static [&'static str],
    /// Case-sensitive stderr substrings for a refused `--init`. Only refusals that leave no
    /// container behind belong here: the retry uses the same name.
    pub init_refusal_markers: &'static [&'static str],
}

const ALL_RUN_FLAGS: &[RunFlag] = &[
    RunFlag::Privileged,
    RunFlag::CapAdd,
    RunFlag::CapDrop,
    RunFlag::SecurityOpt,
];

impl RuntimeBase {
    pub const DOCKER: Self = Self {
        binary: "docker",
        name: "Docker",
        daemon_check_args: &["info"],
        pull_prefix: &["pull"],
        pull_progress: Some(super::pull_progress::docker_layer),
        remove_subcommand: "rm",
        supports_read_only_volumes: true,
        supports_remove_volumes: true,
        supports_named_volumes: true,
        supports_selinux_relabel: true,
        supports_network_mode: true,
        supports_labels: true,
        cgroup_probe: Some(("{{.CgroupDriver}} {{.SecurityOptions}}", "name=rootless")),
        supported_run_flags: ALL_RUN_FLAGS,
        init_takes_value: true,
        not_found_markers: &["no such container"],
        // Older CLIs say "daemon", current ones "API".
        daemon_down_markers: &[
            "Cannot connect to the Docker daemon",
            "failed to connect to the docker API",
        ],
        // Scoped to the daemon connection (older CLIs say "daemon socket", current ones "API")
        // so unrelated permission errors are not misclassified.
        permission_denied_markers: &[
            "permission denied while trying to connect to the docker daemon socket",
            "permission denied while trying to connect to the docker api",
        ],
        init_refusal_markers: &[],
    };

    pub const APPLE_CONTAINER: Self = Self {
        binary: "container",
        name: "Apple Container",
        daemon_check_args: &["system", "status"],
        pull_prefix: &["image", "pull"],
        // `auto` already picks plain without a TTY; this keeps it from depending on that.
        pull_progress: None,
        remove_subcommand: "delete",
        supports_read_only_volumes: false,
        supports_remove_volumes: false,
        supports_named_volumes: false,
        supports_selinux_relabel: false,
        supports_network_mode: false,
        supports_labels: true,
        cgroup_probe: None,
        supported_run_flags: &[RunFlag::CapAdd, RunFlag::CapDrop],
        init_takes_value: false,
        // Avoid bare "not found": daemon errors like "socket not found" would read as absent.
        not_found_markers: &["notfound: \"container with id", "container not found"],
        daemon_down_markers: &["connect to container daemon"],
        permission_denied_markers: &["permission denied"],
        // Before 0.10.0.
        init_refusal_markers: &["Unknown option '--init'"],
    };

    pub const PODMAN: Self = Self {
        binary: "podman",
        name: "Podman",
        daemon_check_args: &["info"],
        pull_prefix: &["pull"],
        pull_progress: None,
        remove_subcommand: "rm",
        supports_read_only_volumes: true,
        supports_remove_volumes: true,
        supports_named_volumes: true,
        supports_selinux_relabel: true,
        supports_network_mode: true,
        supports_labels: true,
        cgroup_probe: Some((
            "{{.Host.CgroupManager}} {{.Host.Security.Rootless}}",
            "true",
        )),
        supported_run_flags: ALL_RUN_FLAGS,
        init_takes_value: true,
        not_found_markers: &["no such container"],
        daemon_down_markers: &["connect to Podman socket", "Cannot connect to Podman."],
        // Placeholder: Podman surfaces the OS socket error, which contains this.
        permission_denied_markers: &["permission denied"],
        // No lookup result, a configured `init_path` that does not exist, or a PID namespace
        // shared through `containers.conf` or the pod.
        init_refusal_markers: &[
            "lookup init binary",
            "container-init binary not found on the host",
            "cannot add init binary as PID 1",
        ],
    };

    pub fn is_daemon_down(&self, stderr: &str) -> bool {
        self.daemon_down_markers.iter().any(|m| stderr.contains(m))
    }

    pub fn is_permission_denied(&self, stderr: &str) -> bool {
        let lower = stderr.to_lowercase();
        self.permission_denied_markers
            .iter()
            .any(|m| lower.contains(m))
    }

    fn refuses_init(&self, stderr: &str) -> bool {
        self.init_refusal_markers.iter().any(|m| stderr.contains(m))
    }

    fn socket_markers(&self, stderr: &str) -> SocketMarkers {
        let lower = stderr.to_lowercase();
        SocketMarkers {
            daemon_down: self.is_daemon_down(stderr),
            denied: self.is_permission_denied(stderr),
            socket_named: ["socket", ".sock", "connect to the docker api"]
                .iter()
                .any(|name| lower.contains(name)),
        }
    }

    pub fn is_not_found(&self, stderr: &str) -> bool {
        let lower = stderr.to_lowercase();
        self.not_found_markers.iter().any(|m| lower.contains(m))
    }

    /// Splits a failed state probe into definitive absence (`Ok(false)`) or a runtime failure
    /// that must surface, so fail-closed gates do not swallow a daemon-down signal.
    pub fn classify_probe_failure(&self, stderr: &str) -> Result<bool> {
        // Permission-denied first: Podman's socket-permission stderr also matches its daemon-down marker.
        if self.is_permission_denied(stderr) {
            return Err(DockerError::PermissionDenied);
        }
        if self.is_daemon_down(stderr) {
            return Err(DockerError::DaemonNotRunning);
        }
        if self.is_not_found(stderr) {
            return Ok(false);
        }
        Err(DockerError::InspectFailed(sanitize_stderr(stderr)))
    }

    fn is_podman(&self) -> bool {
        std::path::Path::new(self.binary).file_name() == Some("podman".as_ref())
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(self.binary);
        if self.is_podman() {
            command.env_remove("INVOCATION_ID");
        }
        command
    }

    /// `command()`, run in its own scope under `slice` when given. Podman
    /// forks its network helper (pasta) from the calling process, which would
    /// otherwise leave it in the caller's cgroup instead of the container's
    /// slice.
    fn command_in_slice(&self, slice: Option<&str>, container: &str) -> Command {
        let words = slice
            .filter(|_| self.is_podman())
            .and_then(|slice| crate::process::systemd::container_scope_prefix(slice, container));
        let Some(words) = words else {
            return self.command();
        };
        let mut command = Command::new(&words[0]);
        command.args(&words[1..]).arg(self.binary);
        command
    }

    /// The slice aoe created a Podman container under, read from the label
    /// written at creation. `HostConfig.CgroupParent` is no substitute: Podman
    /// reports `user.slice` for containers created without a parent.
    fn recorded_cgroup_parent(&self, name: &str) -> Option<String> {
        if !self.is_podman()
            || self.cgroup_probe.is_none()
            || !crate::process::systemd::scopes_available()
        {
            return None;
        }
        let mut cmd = self.command();
        let format = format!("{{{{index .Config.Labels \"{CGROUP_PARENT_LABEL}\"}}}}");
        cmd.args(["inspect", "--format", &format, name]);
        let output = self.probe_output(&mut cmd).ok()?;
        let slice = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (output.status.success() && crate::process::systemd::valid_slice(&slice)).then_some(slice)
    }

    /// Maps a missing binary to `NotInstalled` and a timeout to an `IoError`.
    pub fn probe_output(&self, cmd: &mut Command) -> Result<std::process::Output> {
        self.probe_output_with_timeout(cmd, RUNTIME_CMD_TIMEOUT)
    }

    pub(crate) fn probe_output_with_timeout(
        &self,
        cmd: &mut Command,
        timeout: Duration,
    ) -> Result<std::process::Output> {
        cmd.stdin(Stdio::null());
        self.probe_result(crate::process::run_with_timeout(cmd, timeout), timeout)
    }

    /// [`Self::probe_output`] that kills the command's process group once `cancel` fires.
    pub(crate) fn probe_output_until_cancelled(
        &self,
        cmd: &mut Command,
        cancel: &CancellationToken,
    ) -> Result<std::process::Output> {
        self.probe_output_with_timeout_until_cancelled(cmd, RUNTIME_CMD_TIMEOUT, cancel)
    }

    pub(super) fn probe_output_with_timeout_until_cancelled(
        &self,
        cmd: &mut Command,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<std::process::Output> {
        let timeout = timeout.min(RUNTIME_CMD_TIMEOUT);
        cmd.stdin(Stdio::null());
        let result = crate::process::run_until_cancelled_process_group(cmd, timeout, cancel);
        if matches!(result, Ok(None)) && cancel.is_cancelled() {
            return Err(DockerError::Cancelled(format!("{} probe", self.binary)));
        }
        self.probe_result(result, timeout)
    }

    fn probe_result(
        &self,
        result: std::io::Result<Option<std::process::Output>>,
        timeout: Duration,
    ) -> Result<std::process::Output> {
        match result {
            Ok(Some(output)) => Ok(output),
            Ok(None) => Err(DockerError::IoError(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "{} command timed out after {}s and was killed",
                    self.binary,
                    timeout.as_secs()
                ),
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(DockerError::NotInstalled),
            Err(e) => Err(DockerError::IoError(e)),
        }
    }

    fn probe_succeeds(&self, args: &[&str]) -> bool {
        let mut cmd = self.command();
        cmd.args(args);
        self.probe_output(&mut cmd)
            .is_ok_and(|output| output.status.success())
    }

    pub fn is_available(&self) -> bool {
        self.probe_succeeds(&["--version"])
    }

    pub fn is_daemon_running(&self) -> bool {
        self.probe_succeeds(self.daemon_check_args)
    }

    /// Whether the binary is there: `Some(false)` only when it is missing, `None` when
    /// `--version` fails or times out.
    pub fn installed(&self) -> Option<bool> {
        let mut cmd = self.command();
        cmd.arg("--version");
        match self.probe_output(&mut cmd) {
            Ok(output) => output.status.success().then_some(true),
            Err(DockerError::NotInstalled) => Some(false),
            Err(_) => None,
        }
    }

    pub fn image_exists_locally(&self, image: &str) -> bool {
        self.probe_succeeds(&["image", "inspect", image])
    }

    pub(super) fn pull_with_timeout(
        &self,
        image: &str,
        pull: &PullContext,
        timeout: Duration,
    ) -> Result<()> {
        let cancel = pull.kill;
        let mut cmd = self.command();
        cmd.args(self.pull_prefix);
        cmd.arg(image);
        cmd.stdin(Stdio::null());
        let start = Instant::now();
        tracing::info!(target: "containers.image", runtime = %self.name, %image, "pulling image");
        let (mut stdout_lines, mut stderr_lines) = (LineBuffer::default(), LineBuffer::default());
        let mut causes = PullCauses::default();
        let mut on_output = |stream: crate::process::OutputStream, bytes: &[u8]| {
            let lines = match stream {
                crate::process::OutputStream::Stdout => &mut stdout_lines,
                crate::process::OutputStream::Stderr => {
                    causes.push(self, bytes);
                    &mut stderr_lines
                }
            };
            // A runtime with no parser is not observed, so its output isn't split into lines.
            if let Some(parse) = self.pull_progress {
                lines.push(bytes, |line| {
                    if let Some(update) = parse(line) {
                        pull.report(update);
                    }
                });
            }
        };
        let ran = crate::process::run_until_cancelled_process_group_keeping_tail(
            &mut cmd,
            timeout,
            cancel,
            Some(&mut on_output),
        );
        let output = match ran? {
            Some(output) => output,
            None if cancel.is_cancelled() => {
                tracing::info!(target: "containers.image", runtime = %self.name, %image, "image pull cancelled");
                return Err(DockerError::Cancelled(format!("pull of {image}")));
            }
            None => {
                let dur_ms = start.elapsed().as_millis() as u64;
                tracing::warn!(
                    target: "containers.image",
                    runtime = %self.name,
                    %image,
                    duration_ms = dur_ms,
                    timeout_s = timeout.as_secs(),
                    "image pull timed out; killed",
                );
                return Err(DockerError::ImagePullFailed {
                    runtime: self.name,
                    image: image.to_string(),
                    detail: format!("timed out after {}s", timeout.as_secs()),
                    reason: PullFailureReason::Timeout,
                });
            }
        };
        let dur_ms = start.elapsed().as_millis() as u64;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::warn!(
                target: "containers.image",
                runtime = %self.name,
                %image,
                duration_ms = dur_ms,
                stderr_summary = %stderr.trim().chars().take(200).collect::<String>(),
                "image pull failed"
            );
            if let Some(error) = causes.socket.error() {
                return Err(error);
            }
            return Err(DockerError::ImagePullFailed {
                runtime: self.name,
                image: image.to_string(),
                detail: sanitize_stderr(&stderr),
                reason: causes.reason,
            });
        }

        tracing::info!(
            target: "containers.image",
            runtime = %self.name,
            %image,
            duration_ms = dur_ms,
            "image pull completed"
        );
        Ok(())
    }

    pub fn build_create_args(
        &self,
        name: &str,
        image: &str,
        config: &ContainerConfig,
    ) -> Vec<String> {
        let cgroup_parent = self.automatic_cgroup_parent(config);
        self.create_args(name, image, config, cgroup_parent)
    }

    fn create_args(
        &self,
        name: &str,
        image: &str,
        config: &ContainerConfig,
        cgroup_parent: Option<&str>,
    ) -> Vec<String> {
        let mut args = vec![
            "run".to_string(),
            "-d".to_string(),
            "--name".to_string(),
            name.to_string(),
            "-w".to_string(),
            config.working_dir.clone(),
        ];
        // `sleep` as PID 1 never reaps the orphans reparented to it.
        if !chooses_pid1(&config.run_policy.extra_run_args) {
            args.push("--init".to_string());
        }

        let mut push = |flag: &str, value: String| {
            args.push(flag.to_string());
            args.push(value);
        };
        if self.supports_labels {
            use crate::containers::container_interface::{
                AGENT_TOOL_LABEL, SHARED_CREDENTIAL_MOUNTS_LABEL, WORKSPACE_ROOT_LABEL,
            };
            push(
                "--label",
                "com.agent-of-empires.sandbox-store-generation=2".to_string(),
            );
            push(
                "--label",
                format!(
                    "com.agent-of-empires.mount-fingerprint={}",
                    config.mount_fingerprint()
                ),
            );
            if !config.shared_credential_mounts.is_empty() {
                push(
                    "--label",
                    format!(
                        "{SHARED_CREDENTIAL_MOUNTS_LABEL}={}",
                        config.shared_credential_label()
                    ),
                );
            }
            if !config.agent_tool.is_empty() {
                push(
                    "--label",
                    format!("{AGENT_TOOL_LABEL}={}", config.agent_tool),
                );
            }
            if let Some(root) = config.workspace_root_identity {
                push(
                    "--label",
                    format!("{WORKSPACE_ROOT_LABEL}={}:{}", root.dev, root.ino),
                );
            }
        }

        for vol in &config.volumes {
            if !self.supports_read_only_volumes && vol.read_only {
                tracing::warn!(target: "containers.runtime",
                    "{} does not support read-only volumes, mounting {} read-write",
                    self.name,
                    vol.container_path
                );
            }
            let mut opts: Vec<&str> = Vec::new();
            if vol.read_only && self.supports_read_only_volumes {
                opts.push("ro");
            }
            if config.selinux_relabel && self.supports_selinux_relabel {
                // `:z` (shared), not `:Z`: the credential dir is mounted into several sandbox containers.
                opts.push("z");
            }
            let mut mount = format!("{}:{}", vol.host_path, vol.container_path);
            if !opts.is_empty() {
                mount = format!("{mount}:{}", opts.join(","));
            }
            push("-v", mount);
        }

        for path in &config.anonymous_volumes {
            push("-v", path.clone());
        }

        if !self.supports_named_volumes && !config.named_ignore_volumes.is_empty() {
            tracing::warn!(
                target: "containers.runtime",
                runtime = %self.name,
                "named volume_ignores_strategy is not supported; falling back to anonymous volumes"
            );
        }
        for nv in &config.named_ignore_volumes {
            if self.supports_named_volumes {
                push("-v", format!("{}:{}", nv.volume_name, nv.container_path));
            } else {
                push("-v", nv.container_path.clone());
            }
        }

        args.extend(docker_env_args(&config.environment).argv);

        let network = match config.network.as_deref() {
            Some(n) if !self.supports_network_mode => {
                tracing::warn!(
                    target: "containers.runtime",
                    "{} does not support --network modes; ignoring sandbox.network = {:?}",
                    self.name,
                    n
                );
                None
            }
            other => other,
        };
        let network_none = network.is_some_and(|n| n.eq_ignore_ascii_case("none"));
        if let Some(network) = network {
            args.push("--network".to_string());
            args.push(network.to_string());
        }

        // `-p` fails with `--network none`, so the mappings are dropped with a warning.
        if network_none && !config.port_mappings.is_empty() {
            tracing::warn!(
                target: "containers.runtime",
                "Ignoring {} port mapping(s) because sandbox.network = \"none\"",
                config.port_mappings.len()
            );
        } else {
            for port in &config.port_mappings {
                args.push("-p".to_string());
                args.push(port.clone());
            }
        }

        if let Some(cpu) = &config.cpu_limit {
            args.push("--cpus".to_string());
            args.push(cpu.clone());
        }

        if let Some(mem) = &config.memory_limit {
            args.push("-m".to_string());
            args.push(mem.clone());
        }

        if let Some(slice) = cgroup_parent {
            args.push("--cgroup-parent".to_string());
            args.push(slice.to_string());
        }
        // Always set, so an image's own label cannot pose as aoe's placement on restart.
        if self.cgroup_probe.is_some() {
            args.push("--label".to_string());
            args.push(format!(
                "{CGROUP_PARENT_LABEL}={}",
                cgroup_parent.unwrap_or_default()
            ));
        }

        let policy = &config.run_policy;
        let pairs = |flag: &str, values: &[String]| -> Vec<String> {
            values
                .iter()
                .flat_map(|v| [flag.to_string(), v.clone()])
                .collect()
        };
        for (flag, config_key, argv) in [
            (
                RunFlag::Privileged,
                "privileged",
                Vec::from_iter(policy.privileged.then(|| "--privileged".to_string())),
            ),
            (
                RunFlag::CapAdd,
                "cap_add",
                pairs("--cap-add", &policy.cap_add),
            ),
            (
                RunFlag::CapDrop,
                "cap_drop",
                pairs("--cap-drop", &policy.cap_drop),
            ),
            (
                RunFlag::SecurityOpt,
                "security_opt",
                pairs("--security-opt", &policy.security_opt),
            ),
        ] {
            if argv.is_empty() {
                continue;
            }
            if self.supported_run_flags.contains(&flag) {
                args.extend(argv);
            } else {
                tracing::warn!(
                    target: "containers.runtime",
                    "ignoring sandbox.{config_key}: {} does not support it",
                    self.name
                );
            }
        }

        args.extend(
            policy
                .extra_run_args
                .iter()
                .filter_map(|arg| match arg.as_str() {
                    "--init=false" if !self.init_takes_value => None,
                    "--init=true" if !self.init_takes_value => Some("--init".to_string()),
                    _ => Some(arg.clone()),
                }),
        );

        args.push(image.to_string());
        args.push("sleep".to_string());
        args.push("infinity".to_string());

        args
    }

    /// The configured slice, unless the runtime has no `--cgroup-parent` or the
    /// user's `extra_run_args` already chose the cgroup placement.
    fn automatic_cgroup_parent<'a>(&self, config: &'a ContainerConfig) -> Option<&'a str> {
        config
            .cgroup_parent
            .as_deref()
            .filter(|_| self.cgroup_probe.is_some())
            .filter(|_| !chooses_cgroup_placement(&config.run_policy.extra_run_args))
    }

    /// The parent `run_create` passes: the automatic one, if the daemon can
    /// place a container in it.
    fn cgroup_placement<'a>(
        &self,
        config: &'a ContainerConfig,
        daemon_joins_user_slice: impl FnOnce() -> bool,
    ) -> Option<&'a str> {
        self.automatic_cgroup_parent(config)
            .filter(|_| daemon_joins_user_slice())
    }

    pub fn run_create(&self, name: &str, image: &str, config: &ContainerConfig) -> Result<String> {
        // Inherited values reach docker via the child env, keeping them out of argv.
        let environment = docker_env_args(&config.environment);
        let inherit = environment.inherit;
        let explicit_mode = explicit_cgroups_mode(&config.run_policy.extra_run_args).is_some();
        let cgroup_parent = self.cgroup_placement(config, || {
            self.can_join_user_slice(&inherit)
                && (explicit_mode || self.default_cgroups_mode_allows_parent(&inherit))
        });
        let run = |args: &[String]| {
            tracing::debug!(target: "containers.runtime", "{} create args: {}", self.name, args.join(" "));
            let mut cmd = self.command_in_slice(cgroup_parent, name);
            cmd.args(args);
            cmd.envs(inherit.iter().map(|(key, value)| (key, value)));
            if let Some(file) = TargetEnvFile::create(&environment.target_env)? {
                file.attach(&mut cmd)?;
            }
            self.probe_output(&mut cmd)
        };
        let mut args = self.create_args(name, image, config, cgroup_parent);
        let mut output = run(&args)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success()
            && !chooses_pid1(&config.run_policy.extra_run_args)
            && self.refuses_init(&stderr)
        {
            tracing::warn!(
                target: "containers.runtime",
                runtime = %self.name,
                %name,
                reason = %sanitize_stderr(&stderr),
                "`--init` refused; creating the container without an init, so orphaned processes can stay as zombies"
            );
            // Leaving the flag out would let a configured default turn the init back on.
            args.retain_mut(|arg| {
                if arg != "--init" {
                    return true;
                }
                *arg = "--init=false".to_string();
                self.init_takes_value
            });
            output = run(&args)?;
        }

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            tracing::debug!(target: "containers.runtime", "stderr: {}", stderr);
            if self.is_permission_denied(&stderr) {
                return Err(DockerError::PermissionDenied);
            }
            if self.is_daemon_down(&stderr) {
                return Err(DockerError::DaemonNotRunning);
            }
            if stderr.contains("No such image") || stderr.contains("Unable to find image") {
                return Err(DockerError::ImageNotFound(image.to_string()));
            }
            return Err(DockerError::CreateFailed(sanitize_stderr(&stderr)));
        }

        let container_id = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(container_id)
    }

    /// Whether the runtime's default `--cgroups` mode, which an explicit
    /// `--cgroups` argument overrides, can be combined with `--cgroup-parent`.
    /// Only Podman reads the default from configuration; an unreadable answer
    /// leaves the flag off.
    fn default_cgroups_mode_allows_parent(&self, env: &[(String, String)]) -> bool {
        if !self.is_podman() {
            return true;
        }
        let mut cmd = self.command();
        cmd.args(["run", "--help"]);
        cmd.envs(env.iter().map(|(key, value)| (key, value)));
        let output = match self.probe_output(&mut cmd) {
            Ok(output) if output.status.success() => output,
            _ => {
                tracing::info!(
                    target: "containers.runtime",
                    runtime = %self.name,
                    "`run --help` failed; container stays outside the session slice"
                );
                return false;
            }
        };
        let help = String::from_utf8_lossy(&output.stdout);
        let Some(mode) = default_cgroups_mode(&help) else {
            tracing::warn!(
                target: "containers.runtime",
                runtime = %self.name,
                "no `--cgroups` default in `run --help`; container stays outside the session slice"
            );
            return false;
        };
        let allows = !mode_blocks_cgroup_parent(mode);
        if !allows {
            tracing::info!(
                target: "containers.runtime",
                runtime = %self.name,
                mode,
                "default cgroups mode cannot be combined with a parent; container stays outside the session slice"
            );
        }
        allows
    }

    /// Whether `--cgroup-parent` joins the user manager's slice: the systemd
    /// driver and a rootless daemon. Asked on every creation with the create
    /// call's `env`; a failed probe leaves the flag off.
    fn can_join_user_slice(&self, env: &[(String, String)]) -> bool {
        let Some((query, rootless_marker)) = self.cgroup_probe else {
            return false;
        };
        let mut cmd = self.command();
        cmd.args(["info", "--format", query]);
        cmd.envs(env.iter().map(|(key, value)| (key, value)));
        let Ok(output) = self.probe_output(&mut cmd) else {
            return false;
        };
        if !output.status.success() {
            return false;
        }
        let joins = joins_user_slice(&String::from_utf8_lossy(&output.stdout), rootless_marker);
        if !joins {
            tracing::info!(
                target: "containers.runtime",
                runtime = %self.name,
                "daemon is rootful or not on the systemd cgroup driver; container stays outside the session slice"
            );
        }
        joins
    }

    pub fn start_container(&self, name: &str) -> Result<()> {
        tracing::info!(target: "containers.runtime", runtime = %self.name, %name, "starting container");
        let slice = self.recorded_cgroup_parent(name);
        let mut cmd = self.command_in_slice(slice.as_deref(), name);
        cmd.args(["start", name]);
        let output = self.probe_output(&mut cmd)?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(DockerError::StartFailed(sanitize_stderr(&stderr)));
        }

        Ok(())
    }

    pub fn stop_container(&self, name: &str) -> Result<()> {
        tracing::info!(target: "containers.runtime", runtime = %self.name, %name, "stopping container");
        let args = stop_args_for(name, |args, timeout| {
            let mut probe = self.command();
            probe.args(args);
            self.probe_output_with_timeout(&mut probe, timeout).ok()
        });
        let mut cmd = self.command();
        cmd.args(args);
        let output = self.probe_output(&mut cmd)?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if self.is_not_found(&stderr) {
                return Err(DockerError::ContainerNotFound(name.to_string()));
            }
            return Err(DockerError::StopFailed(sanitize_stderr(&stderr)));
        }

        Ok(())
    }

    pub fn remove(&self, name: &str, force: bool) -> Result<()> {
        self.remove_with_command(name, force, &mut self.command())
    }

    pub(super) fn remove_with_command(
        &self,
        name: &str,
        force: bool,
        cmd: &mut std::process::Command,
    ) -> Result<()> {
        let mut args = vec![self.remove_subcommand.to_string()];
        if force {
            args.push("-f".to_string());
        }
        if self.supports_remove_volumes {
            // Removes anonymous volumes only; named volumes survive.
            args.push("-v".to_string());
        }
        args.push(name.to_string());

        tracing::debug!(target: "containers.runtime", runtime = %self.name, %name, %force, "removing container");
        cmd.args(&args);
        let output = self.probe_output(cmd)?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if self.is_not_found(&stderr) {
                return Err(DockerError::ContainerNotFound(name.to_string()));
            }
            return Err(DockerError::RemoveFailed(sanitize_stderr(&stderr)));
        }

        Ok(())
    }

    /// Volumes outlive the container, so call this even when it is already gone.
    pub fn remove_named_ignore_volumes(&self, prefix: &str) -> Result<()> {
        self.remove_named_ignore_volumes_where(prefix, |_| true)
    }

    pub fn remove_named_ignore_volumes_in(
        &self,
        prefix: &str,
        names: &HashSet<&str>,
    ) -> Result<()> {
        self.remove_named_ignore_volumes_where(prefix, |name| names.contains(name))
    }

    fn remove_named_ignore_volumes_where(
        &self,
        prefix: &str,
        select: impl Fn(&str) -> bool,
    ) -> Result<()> {
        if !self.supports_named_volumes {
            return Ok(());
        }

        let mut list_cmd = self.command();
        list_cmd.args([
            "volume",
            "ls",
            "--filter",
            &format!("name={}", prefix),
            "-q",
        ]);
        let list_output = self.probe_output(&mut list_cmd)?;

        if !list_output.status.success() {
            let stderr = String::from_utf8_lossy(&list_output.stderr);
            tracing::warn!(target: "containers.runtime", runtime = %self.name, %prefix, "failed to list named ignore volumes: {}", stderr);
            return Ok(());
        }

        let stdout = String::from_utf8_lossy(&list_output.stdout);
        let names = selected_named_ignore_volumes(&stdout, prefix, select);

        if names.is_empty() {
            return Ok(());
        }

        tracing::debug!(target: "containers.runtime", runtime = %self.name, ?names, "removing named ignore volumes");
        let mut rm_args = vec!["volume", "rm"];
        rm_args.extend(names.iter().copied());
        let mut rm_cmd = self.command();
        rm_cmd.args(&rm_args);
        let rm_output = self.probe_output(&mut rm_cmd)?;

        if !rm_output.status.success() {
            let stderr = String::from_utf8_lossy(&rm_output.stderr);
            tracing::warn!(target: "containers.runtime", runtime = %self.name, "failed to remove named ignore volumes: {}", stderr);
        }

        Ok(())
    }

    pub fn exec_command(
        &self,
        name: &str,
        options: Option<&str>,
        cmd: &str,
        interactive: bool,
    ) -> String {
        format!(
            "{} exec{}{}{} {name} {cmd}",
            self.binary,
            if interactive { " -it" } else { "" },
            if options.is_some() { " " } else { "" },
            options.unwrap_or_default()
        )
    }

    /// No `-it` (stdout is piped, stdin closed) and argv, not a shell string, so the prompt is never shell-parsed.
    pub fn build_exec_argv(&self, name: &str, workdir: &str, cmd: &[String]) -> Vec<String> {
        let mut argv = vec![self.binary.to_string(), "exec".to_string()];
        if !workdir.is_empty() {
            argv.push("-w".to_string());
            argv.push(workdir.to_string());
        }
        argv.push(name.to_string());
        argv.extend(cmd.iter().cloned());
        argv
    }

    pub fn exec(&self, name: &str, cmd: &[&str]) -> Result<std::process::Output> {
        let mut args = vec!["exec", name];
        args.extend(cmd);

        let mut command = self.command();
        command.args(&args);
        self.probe_output_with_timeout(&mut command, RUNTIME_EXEC_TIMEOUT)
    }
}

/// Re-filter on the prefix: docker's `--filter name=` is a substring match.
fn selected_named_ignore_volumes<'a>(
    listing: &'a str,
    prefix: &str,
    select: impl Fn(&str) -> bool,
) -> Vec<&'a str> {
    listing
        .lines()
        .map(str::trim)
        .filter(|n| !n.is_empty() && n.starts_with(prefix) && select(n))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::containers::container_interface::{
        EnvEntry, NamedVolumeMount, RunPolicy, VolumeMount,
    };

    const DOCKER: RuntimeBase = RuntimeBase::DOCKER;

    #[test]
    fn installed_is_unknown_unless_the_binary_is_missing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        for (script, want) in [
            (None, Some(false)),
            (Some("exit 1"), None),
            (Some("echo 'Docker version 27'"), Some(true)),
        ] {
            let binary = dir.path().join(format!("docker-{want:?}"));
            if let Some(body) = script {
                std::fs::write(&binary, format!("#!/bin/sh\n{body}\n")).unwrap();
                std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let runtime = RuntimeBase {
                binary: Box::leak(binary.to_string_lossy().into_owned().into_boxed_str()),
                ..RuntimeBase::DOCKER
            };
            assert_eq!(runtime.installed(), want, "{script:?}");
        }
    }
    const PODMAN: RuntimeBase = RuntimeBase::PODMAN;
    const APPLE: RuntimeBase = RuntimeBase::APPLE_CONTAINER;

    // Real stderr captured from `<runtime> rm/delete <missing>`.
    const DOCKER_MISSING: &str =
        "Error response from daemon: No such container: aoe-sandbox-abc123";
    const APPLE_MISSING: &str = "Error: internalError: \"failed to delete container\" (cause: \"notFound: \"container with ID aoe-sandbox-abc123 not found\"\")";
    const APPLE_INSPECT_MISSING: &str = "Error: container not found: aoe-sandbox-abc123";
    const PODMAN_MISSING: &str =
        "Error: no container with name or ID \"aoe-sandbox-abc123\" found: no such container";

    fn probe_kind(result: Result<bool>) -> String {
        match result {
            Ok(present) => format!("ok:{present}"),
            Err(DockerError::DaemonNotRunning) => "daemon_down".into(),
            Err(DockerError::PermissionDenied) => "permission_denied".into(),
            Err(DockerError::InspectFailed(stderr)) => format!("inspect_failed:{stderr}"),
            Err(other) => format!("other:{other}"),
        }
    }

    #[test]
    fn bare_pid1_needs_no_entrypoint_init_or_timeout() {
        for (settings, expected) in [
            (Some("null|null|null|123"), Some("123")),
            (Some("[]|false|null|123"), Some("123")),
            (Some("\"\"|null|null|123"), Some("123")),
            (Some("[\"/entry.sh\"]|null|null|123"), None),
            (Some("null|true|null|123"), None),
            (Some("null|null|30|123"), None),
            (Some("null|null|null|0"), None),
            (Some("null|null|null|abc"), None),
            (Some("null|null|null"), None),
            (Some(""), None),
            (None, None),
        ] {
            assert_eq!(bare_pid1(settings), expected, "{settings:?}");
        }
    }

    #[test]
    fn stop_args_for_needs_both_the_settings_and_a_sleep_pid1() {
        let answer = |stdout: &str, ok: bool| {
            let mut output = std::process::Command::new(if ok { "true" } else { "false" })
                .output()
                .unwrap();
            output.stdout = stdout.as_bytes().to_vec();
            Some(output)
        };
        let stop = |inspect: Option<&str>, top: Option<&str>| {
            stop_args_for("c1", |args, _| match args[0].as_str() {
                "inspect" => answer(inspect.unwrap_or(""), inspect.is_some()),
                _ => answer(top.unwrap_or(""), top.is_some()),
            })
        };
        let now = ["stop", "-t", "0", "c1"];
        let grace = ["stop", "c1"];
        let bare = Some("null|null|null|91483");
        assert_eq!(stop(bare, Some("PID COMMAND\n91483 sleep")), now);
        assert_eq!(
            stop(bare, Some("PID COMMAND\n91483 docker-init\n91484 sleep")),
            grace
        );
        assert_eq!(
            stop(bare, Some("PID COMMAND\n91484 sleep\n91483 docker-init")),
            grace
        );
        assert_eq!(stop(bare, None), grace);
        assert_eq!(
            stop(
                Some("null|true|null|91483"),
                Some("PID COMMAND\n91483 sleep")
            ),
            grace
        );
        assert_eq!(stop(None, Some("PID COMMAND\n91483 sleep")), grace);
    }

    #[test]
    fn classify_probe_failure_per_runtime() {
        let cases = [
            (&DOCKER, DOCKER_MISSING, "ok:false"),
            (&APPLE, APPLE_MISSING, "ok:false"),
            // Regression: this inspect shape once failed every new Apple sandbox's first start.
            (&APPLE, APPLE_INSPECT_MISSING, "ok:false"),
            (&PODMAN, PODMAN_MISSING, "ok:false"),
            (
                &DOCKER,
                "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. \
                 Is the docker daemon running?",
                "daemon_down",
            ),
            (
                &PODMAN,
                "Error: unable to connect to Podman socket: Connection refused",
                "daemon_down",
            ),
            (
                &PODMAN,
                "Cannot connect to Podman. Please verify your connection to the Linux system",
                "daemon_down",
            ),
            (
                &APPLE,
                "Error: internalError: \"failed to connect to container daemon\" (cause: \"transient\")",
                "daemon_down",
            ),
            (
                &DOCKER,
                "Got permission denied while trying to connect to the Docker daemon socket \
                 at unix:///var/run/docker.sock",
                "permission_denied",
            ),
            (
                &PODMAN,
                "Error: unable to connect to Podman socket: dial unix \
                 /run/user/1000/podman/podman.sock: connect: permission denied",
                "permission_denied",
            ),
            (
                &APPLE,
                "Error: permission denied accessing container socket",
                "permission_denied",
            ),
            (
                &DOCKER,
                "Error response from daemon: internal server error 500",
                "inspect_failed:Error response from daemon: internal server error 500",
            ),
            (&DOCKER, "", "inspect_failed:<no stderr>"),
        ];
        for (base, stderr, expected) in cases {
            assert_eq!(
                probe_kind(base.classify_probe_failure(stderr)),
                expected,
                "{}: {stderr}",
                base.name
            );
        }
        assert!(
            !DOCKER.is_not_found("Error response from daemon: container is running: stop it first")
        );
        assert!(!APPLE.is_not_found(
            "Error: internalError: \"failed to delete container\" (cause: \"resource busy\")"
        ));
    }

    #[test]
    fn a_failed_pull_tells_a_socket_permission_error_from_a_stopped_daemon() {
        let kind = |error: Option<DockerError>| match error {
            None => "pull_failed".to_string(),
            Some(DockerError::DaemonNotRunning) => "daemon_down".to_string(),
            Some(DockerError::PermissionDenied) => "permission_denied".to_string(),
            Some(other) => format!("other:{other}"),
        };
        for (base, stderr, expected) in [
            (
                &PODMAN,
                "Error: unable to connect to Podman socket: Connection refused",
                "daemon_down",
            ),
            (
                &PODMAN,
                "Error: unable to connect to Podman socket: dial unix \
                 /run/user/1000/podman/podman.sock: connect: permission denied",
                "permission_denied",
            ),
            (
                &DOCKER,
                "Cannot connect to the Docker daemon at unix:///var/run/docker.sock.",
                "daemon_down",
            ),
            (
                &DOCKER,
                "failed to connect to the docker API at unix:///var/run/docker.sock; check if \
                 the path is correct and if the daemon is running: dial unix \
                 /var/run/docker.sock: connect: no such file or directory",
                "daemon_down",
            ),
            // Docker's own wording has no daemon-down marker.
            (
                &DOCKER,
                "permission denied while trying to connect to the Docker daemon socket at \
                 unix:///var/run/docker.sock: Post \"http://%2Fvar%2Frun%2Fdocker.sock/v1.47/images/create\"",
                "permission_denied",
            ),
            // The current CLI names the API endpoint, with `.sock` but not "socket".
            (
                &DOCKER,
                "permission denied while trying to connect to the docker API at \
                 unix:///var/run/docker.sock",
                "permission_denied",
            ),
            (
                &APPLE,
                "Error: permission denied accessing container socket",
                "permission_denied",
            ),
            (
                &DOCKER,
                "Error response from daemon: pull access denied for example/img, repository does \
                 not exist or may require 'docker login': denied: requested access to the \
                 resource is denied",
                "pull_failed",
            ),
            (
                &DOCKER,
                "Error response from daemon: Get \"https://registry.example/v2/\": permission \
                 denied by registry policy",
                "pull_failed",
            ),
            // A registry refusal is a failed pull, never a socket problem.
            (
                &PODMAN,
                "Error: initializing source docker://example/img:1: permission denied by registry",
                "pull_failed",
            ),
        ] {
            assert_eq!(
                kind(base.socket_markers(stderr).error()),
                expected,
                "{}: {stderr}",
                base.name
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn a_running_pull_reports_the_layers_its_runtime_prints() {
        use super::super::pull_progress::{Progress, PullPhase};
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Arc, Mutex};
        const DEADLINE: Duration = Duration::from_secs(10);
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let dir = tempfile::tempdir().unwrap();
        let (binary, gate) = (dir.path().join("docker"), dir.path().join("gate"));
        nix::unistd::mkfifo(&gate, nix::sys::stat::Mode::S_IRWXU).unwrap();
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\n\
                 echo '6458fc480f83: Pulling fs layer'\n\
                 read _ < '{gate}'\n\
                 echo '6458fc480f83: Pull complete'\n",
                gate = gate.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = RuntimeBase {
            binary: Box::leak(binary.to_string_lossy().into_owned().into_boxed_str()),
            ..RuntimeBase::DOCKER
        };
        let progress = Arc::new(Mutex::new(Progress::default()));
        let pulling = {
            let progress = progress.clone();
            std::thread::spawn(move || {
                let pull = PullContext {
                    kill: &CancellationToken::new(),
                    progress: &progress,
                    installed: &Mutex::default(),
                };
                runtime.pull_with_timeout("img", &pull, DEADLINE)
            })
        };
        let snapshot = || progress.lock().unwrap().snapshot();
        let deadline = Instant::now() + DEADLINE;
        while snapshot().layers_known != Some(1) {
            assert!(
                Instant::now() < deadline,
                "the first line never reached the progress"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(snapshot().phase, Some(PullPhase::Downloading));

        crate::process::test_support::open_fifo_writer(&gate, deadline)
            .write_all(b"go\n")
            .unwrap();
        pulling.join().unwrap().unwrap();
        let end = snapshot();
        assert_eq!(
            (end.phase, end.layers_done),
            (Some(PullPhase::Unpacking), Some(1))
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn a_pull_failure_keeps_its_cause_when_more_output_follows() {
        use std::os::unix::fs::PermissionsExt;
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("docker");
        let runtime = RuntimeBase {
            binary: Box::leak(binary.to_string_lossy().into_owned().into_boxed_str()),
            ..RuntimeBase::DOCKER
        };
        for (message, disk) in [
            // Daemon-down first and a denial later: the denial still wins.
            (
                "Cannot connect to the Docker daemon'; head -c 16384 /dev/zero; echo 'permission denied while trying to connect to the docker API",
                false,
            ),
            ("write /var/lib/docker/tmp: no space left on device", true),
            (
                "permission denied while trying to connect to the docker API at unix:///d.sock",
                false,
            ),
        ] {
            // 2 MiB after the message, twice what is kept.
            std::fs::write(
                &binary,
                format!(
                    "#!/bin/sh\nexec >&2\necho '{message}'\nhead -c 2097152 /dev/zero\nexit 1\n"
                ),
            )
            .unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
            let pull = PullContext {
                kill: &CancellationToken::new(),
                progress: &std::sync::Mutex::default(),
                installed: &std::sync::Mutex::default(),
            };
            let error = runtime
                .pull_with_timeout("img", &pull, Duration::from_secs(30))
                .unwrap_err();
            let found = match error {
                DockerError::ImagePullFailed { reason, .. } => {
                    disk && reason == PullFailureReason::DiskSpace
                }
                DockerError::PermissionDenied => !disk,
                _ => false,
            };
            assert!(found, "{message}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[serial_test::parallel]
    fn a_pull_timeout_kills_a_runtime_that_ignores_sigterm_and_its_children() {
        use std::os::unix::fs::PermissionsExt;
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let dir = tempfile::tempdir().unwrap();
        let (shell, child) = (dir.path().join("shell"), dir.path().join("child"));
        let binary = dir.path().join("docker");
        std::fs::write(
            &binary,
            format!(
                "#!/bin/sh\ntrap '' TERM\necho $$ > '{}'\nsleep 300 &\necho $! > '{}'\nwait\n",
                shell.display(),
                child.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = RuntimeBase {
            binary: Box::leak(binary.to_string_lossy().into_owned().into_boxed_str()),
            ..RuntimeBase::DOCKER
        };

        let progress = std::sync::Mutex::default();
        let pull = PullContext {
            kill: &CancellationToken::new(),
            progress: &progress,
            installed: &std::sync::Mutex::default(),
        };
        let result = runtime.pull_with_timeout("img", &pull, Duration::from_secs(1));
        assert!(matches!(
            result,
            Err(DockerError::ImagePullFailed {
                reason: PullFailureReason::Timeout,
                ..
            })
        ));
        // Dead or a zombie: this sandbox's PID 1 never reaps orphans.
        let gone = |pid_file: &std::path::Path| {
            let pid = std::fs::read_to_string(pid_file).unwrap();
            std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())).map_or(true, |stat| {
                stat.rsplit(')')
                    .next()
                    .unwrap()
                    .trim_start()
                    .starts_with('Z')
            })
        };
        assert!(gone(&shell), "the runtime process");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gone(&child) {
            assert!(
                Instant::now() < deadline,
                "the runtime's child outlived the kill"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn create_args(base: &RuntimeBase, config: ContainerConfig) -> Vec<String> {
        base.build_create_args(
            "c",
            "alpine:latest",
            &ContainerConfig {
                working_dir: "/workspace".to_string(),
                ..config
            },
        )
    }

    fn mount(host: &str, container: &str, read_only: bool) -> VolumeMount {
        VolumeMount {
            host_path: host.to_string(),
            container_path: container.to_string(),
            read_only,
        }
    }

    fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    }

    fn values_of<'a>(args: &'a [String], flag: &str) -> Vec<&'a str> {
        args.windows(2)
            .filter(|pair| pair[0] == flag)
            .map(|pair| pair[1].as_str())
            .collect()
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn create_args_render_mount_options_per_runtime() {
        let volumes = vec![
            mount("/host/rw", "/container/rw", false),
            mount("/host/ro", "/container/ro", true),
        ];
        let named = || {
            vec![NamedVolumeMount {
                volume_name: "aoe-vi-sess1-workspace-node_modules-abc123".to_string(),
                container_path: "/workspace/node_modules".to_string(),
            }]
        };
        let config = || ContainerConfig {
            volumes: volumes.clone(),
            anonymous_volumes: vec!["/tmp/cache".to_string()],
            named_ignore_volumes: named(),
            ..Default::default()
        };
        assert_eq!(
            values_of(&create_args(&DOCKER, config()), "-v"),
            [
                "/host/rw:/container/rw",
                "/host/ro:/container/ro:ro",
                "/tmp/cache",
                "aoe-vi-sess1-workspace-node_modules-abc123:/workspace/node_modules",
            ]
        );
        let relabeled = ContainerConfig {
            selinux_relabel: true,
            ..config()
        };
        assert_eq!(
            values_of(&create_args(&PODMAN, relabeled), "-v")[..2],
            ["/host/rw:/container/rw:z", "/host/ro:/container/ro:ro,z"]
        );
        let relabeled = ContainerConfig {
            selinux_relabel: true,
            ..config()
        };
        assert_eq!(
            values_of(&create_args(&APPLE, relabeled), "-v"),
            [
                "/host/rw:/container/rw",
                "/host/ro:/container/ro",
                "/tmp/cache",
                "/workspace/node_modules",
            ]
        );
    }

    #[test]
    fn create_args_network_and_ports() {
        let with = |network: Option<&str>| ContainerConfig {
            network: network.map(str::to_string),
            port_mappings: strings(&["3000:3000", "5432:5432"]),
            ..Default::default()
        };
        let args = create_args(&DOCKER, with(None));
        assert_eq!(arg_after(&args, "--network"), None);
        assert_eq!(values_of(&args, "-p"), ["3000:3000", "5432:5432"]);

        let args = create_args(&DOCKER, with(Some("egress-proxy")));
        assert_eq!(arg_after(&args, "--network"), Some("egress-proxy"));
        assert_eq!(values_of(&args, "-p"), ["3000:3000", "5432:5432"]);

        let args = create_args(&DOCKER, with(Some("none")));
        assert_eq!(arg_after(&args, "--network"), Some("none"));
        assert!(values_of(&args, "-p").is_empty());

        let args = create_args(&APPLE, with(Some("none")));
        assert_eq!(arg_after(&args, "--network"), None);
        assert_eq!(values_of(&args, "-p"), ["3000:3000", "5432:5432"]);
    }

    #[test]
    fn create_args_run_policy_respects_runtime_support() {
        let policy = || RunPolicy {
            privileged: true,
            cap_add: strings(&["SYS_ADMIN"]),
            cap_drop: strings(&["NET_RAW"]),
            security_opt: strings(&["seccomp=unconfined"]),
            extra_run_args: strings(&["--isolation", "chroot"]),
        };
        let args = create_args(
            &DOCKER,
            ContainerConfig {
                run_policy: policy(),
                ..Default::default()
            },
        );
        assert!(args.contains(&"--privileged".to_string()));
        assert_eq!(arg_after(&args, "--cap-add"), Some("SYS_ADMIN"));
        assert_eq!(arg_after(&args, "--cap-drop"), Some("NET_RAW"));
        assert_eq!(
            arg_after(&args, "--security-opt"),
            Some("seccomp=unconfined")
        );
        assert!(args.ends_with(&strings(&[
            "--isolation",
            "chroot",
            "alpine:latest",
            "sleep",
            "infinity"
        ])));

        let args = create_args(
            &APPLE,
            ContainerConfig {
                run_policy: policy(),
                ..Default::default()
            },
        );
        assert!(!args.contains(&"--privileged".to_string()));
        assert!(!args.contains(&"--security-opt".to_string()));
        assert_eq!(arg_after(&args, "--cap-add"), Some("SYS_ADMIN"));
        assert!(args.contains(&"--isolation".to_string()));

        let args = create_args(&DOCKER, ContainerConfig::default());
        for flag in ["--privileged", "--cap-add", "--cap-drop", "--security-opt"] {
            assert!(!args.contains(&flag.to_string()), "unexpected {flag}");
        }
    }

    #[test]
    fn create_args_run_an_init_unless_the_user_decides_about_pid1() {
        let inits = |base: &RuntimeBase, extra: &[&str]| {
            let args = create_args(
                base,
                ContainerConfig {
                    run_policy: RunPolicy {
                        extra_run_args: strings(extra),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
            let image = args.iter().position(|a| a == "alpine:latest").unwrap();
            args[..image]
                .iter()
                .filter(|a| a.starts_with("--init"))
                .cloned()
                .collect::<Vec<_>>()
        };
        for base in [&DOCKER, &PODMAN, &APPLE] {
            assert_eq!(inits(base, &[]), ["--init"], "{}", base.name);
        }
        let cases: [(&RuntimeBase, &[&str], &[&str]); 9] = [
            (&PODMAN, &["--pids-limit", "100"], &["--init"]),
            (&PODMAN, &["--init"], &["--init"]),
            (&PODMAN, &["--init=false"], &["--init=false"]),
            (&PODMAN, &["--pid=host"], &[]),
            (&PODMAN, &["--pid", "host"], &[]),
            (&PODMAN, &["--systemd=always"], &[]),
            (&DOCKER, &["--init=false"], &["--init=false"]),
            (&APPLE, &["--init=false"], &[]),
            (&APPLE, &["--init=true"], &["--init"]),
        ];
        for (base, extra, expected) in cases {
            assert_eq!(inits(base, extra), expected, "{} {extra:?}", base.name);
        }
    }

    #[test]
    fn create_args_base_limits_and_env() {
        let args = create_args(
            &DOCKER,
            ContainerConfig {
                environment: vec![
                    EnvEntry::Inherit {
                        key: "GH_TOKEN".to_string(),
                        value: "ghp_secret123".to_string(),
                    },
                    EnvEntry::Literal {
                        key: "TERM".to_string(),
                        value: "xterm".to_string(),
                    },
                ],
                cpu_limit: Some("2".to_string()),
                memory_limit: Some("4g".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(
            args[..6],
            strings(&["run", "-d", "--name", "c", "-w", "/workspace"])
        );
        assert_eq!(values_of(&args, "-e"), ["GH_TOKEN"]);
        assert_eq!(arg_after(&args, "--env-file"), Some("/dev/fd/9"));
        assert!(!args.iter().any(|a| a.contains("ghp_secret123")));
        assert_eq!(arg_after(&args, "--cpus"), Some("2"));
        assert_eq!(arg_after(&args, "-m"), Some("4g"));
    }

    #[test]
    fn placement_needs_the_daemon_and_labels_what_it_picked() {
        let config = ContainerConfig {
            cgroup_parent: Some("background-aoe-main.slice".to_string()),
            ..Default::default()
        };
        assert_eq!(
            PODMAN.cgroup_placement(&config, || true),
            Some("background-aoe-main.slice")
        );
        assert_eq!(PODMAN.cgroup_placement(&config, || false), None);
        assert_eq!(APPLE.cgroup_placement(&config, || true), None);

        let args = PODMAN.create_args(
            "c",
            "alpine:latest",
            &config,
            Some("background-aoe-main.slice"),
        );
        assert!(args.contains(&format!("{CGROUP_PARENT_LABEL}=background-aoe-main.slice")));
        // No automatic parent: the label is still set, empty, to mask an image's own.
        let args = PODMAN.create_args("c", "alpine:latest", &config, None);
        assert!(args.contains(&format!("{CGROUP_PARENT_LABEL}=")));
        assert!(!args.contains(&"--cgroup-parent".to_string()));
        let args = APPLE.create_args("c", "alpine:latest", &config, None);
        assert!(!args.iter().any(|arg| arg.contains(CGROUP_PARENT_LABEL)));
    }

    #[test]
    fn explicit_cgroup_placement_suppresses_the_automatic_parent() {
        for (extra, explicit) in [
            (&["--cgroups=split"][..], true),
            (&["--cgroups", "split"], true),
            (&["--cgroups=disabled"], true),
            (&["--cgroups", "disabled"], true),
            (&["--cgroup-parent=custom.slice"], true),
            (&["--cgroup-parent", "custom.slice"], true),
            (&["--cgroups=enabled"], false),
            (&["--cgroups", "no-conmon"], false),
            (&["--isolation", "chroot"], false),
            (&[], false),
        ] {
            let config = ContainerConfig {
                cgroup_parent: Some("background-aoe-main.slice".to_string()),
                run_policy: RunPolicy {
                    extra_run_args: strings(extra),
                    ..Default::default()
                },
                ..Default::default()
            };
            let args = create_args(&PODMAN, config);
            assert_eq!(
                args.contains(&"background-aoe-main.slice".to_string()),
                !explicit,
                "{extra:?}"
            );
        }
    }

    #[test]
    fn podman_commands_do_not_inherit_systemd_invocation_id() {
        let removes_invocation_id = |base: &RuntimeBase| {
            base.command()
                .get_envs()
                .any(|(key, value)| key == "INVOCATION_ID" && value.is_none())
        };

        assert!(removes_invocation_id(&PODMAN));
        assert!(!removes_invocation_id(&DOCKER));
        assert!(!removes_invocation_id(&APPLE));
    }

    #[test]
    fn selected_named_ignore_volumes_never_reaches_outside_the_prefix() {
        // Real `named_volume_for` output: `DefaultHasher` drift would orphan existing named volumes.
        const MAIN: &str = "aoe-vi-sess1-workspace-otari-target-8ec07926d6b0";
        const PRE_MOVE: &str = "aoe-vi-sess1-workspace-otari-worktrees-905-target-31ddd0322290";
        const POST_MOVE: &str =
            "aoe-vi-sess1-workspace-otari-worktrees-rev-912-target-873cf2685e47";

        let moved = format!("{MAIN}\n{PRE_MOVE}\n{POST_MOVE}\n");
        let other_session =
            format!("{PRE_MOVE}\naoe-vi-sess10-workspace-a-target-c8c9b4754ab1\n\n");

        let cases = [
            (
                "an allowlist of one stranded name",
                moved.as_str(),
                Some(HashSet::from([PRE_MOVE])),
                vec![PRE_MOVE],
            ),
            (
                "the deletion sweep",
                moved.as_str(),
                None::<HashSet<&str>>,
                vec![MAIN, PRE_MOVE, POST_MOVE],
            ),
            (
                "a longer session id in the listing",
                other_session.as_str(),
                None,
                vec![PRE_MOVE],
            ),
        ];

        for (case, listing, allowed, expected) in cases {
            let selected = selected_named_ignore_volumes(listing, "aoe-vi-sess1-", |name| {
                allowed.as_ref().is_none_or(|names| names.contains(name))
            });
            assert_eq!(selected, expected, "{case}");
        }
    }

    #[test]
    fn workspace_root_label_carries_the_recorded_identity() {
        let config = ContainerConfig {
            workspace_root_identity: Some(crate::session::DirectoryIdentity { dev: 7, ino: 42 }),
            ..Default::default()
        };
        let args = create_args(&DOCKER, config);
        assert!(values_of(&args, "--label").contains(&"com.agent-of-empires.workspace-root=7:42"));
    }

    #[test]
    fn store_generation_label_is_emitted_by_supported_runtimes() {
        let shared = || ContainerConfig {
            shared_credential_mounts: vec!["/root/.claude/.credentials.json".to_string()],
            agent_tool: "claude".to_string(),
            ..Default::default()
        };
        for base in [&DOCKER, &PODMAN, &APPLE] {
            let args = create_args(base, ContainerConfig::default());
            let mut labels = values_of(&args, "--label");
            let cgroup_label = format!("{CGROUP_PARENT_LABEL}=");
            assert_eq!(
                labels.contains(&cgroup_label.as_str()),
                base.cgroup_probe.is_some()
            );
            labels.retain(|label| *label != cgroup_label);
            assert_eq!(labels[0], "com.agent-of-empires.sandbox-store-generation=2");
            assert!(labels[1].starts_with("com.agent-of-empires.mount-fingerprint="));
            assert_eq!(labels.len(), 2);
            let shared_args = create_args(base, shared());
            let mut labels = values_of(&shared_args, "--label");
            labels.retain(|label| *label != cgroup_label);
            assert_eq!(
                labels[2..],
                [
                    "com.agent-of-empires.shared-credential-mounts=/root/.claude/.credentials.json",
                    "com.agent-of-empires.agent-tool=claude",
                ]
            );
        }
    }

    /// A shell stand-in for `podman`/`docker` and `systemd-run`; both append
    /// their argv to one log, and `systemd-run` then execs what follows `--`.
    #[cfg(unix)]
    struct Spec {
        docker: bool,
        info: Option<&'static str>,
        label: Option<&'static str>,
        mode: &'static str,
        scopes: bool,
        /// Stderr refusing a `run` with `--init`.
        init_refusal: Option<&'static str>,
    }

    #[cfg(unix)]
    struct Fake {
        dir: tempfile::TempDir,
        runtime: RuntimeBase,
        _scope: Option<crate::process::systemd::container_scope_fixture::Installed>,
    }

    #[cfg(unix)]
    const SLICE: &str = "background-aoe-main.slice";

    #[cfg(unix)]
    fn spec() -> Spec {
        Spec {
            docker: false,
            info: Some("systemd true"),
            label: Some(SLICE),
            mode: "enabled",
            scopes: true,
            init_refusal: None,
        }
    }

    #[cfg(unix)]
    impl Spec {
        fn build(self) -> Fake {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let log = dir.path().join("log");
            let write = |name: &str, body: String| {
                let path = dir.path().join(name);
                let script = format!(
                    "#!/bin/sh\necho \"$(basename \"$0\") $* AOE_X=$AOE_X\" >> '{}'\n{body}\n",
                    log.display()
                );
                std::fs::write(&path, script).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                path
            };
            let reply = |value: Option<&str>| match value {
                Some(value) => format!("echo '{value}'"),
                None => "exit 1".to_string(),
            };
            let refuse_init = self.init_refusal.map_or(String::new(), |stderr| {
                let stderr = stderr.replace('\'', r"'\''");
                format!("case \" $* \" in *' --init '*) echo '{stderr}' >&2; exit 125 ;; esac; ")
            });
            let name = if self.docker { "docker" } else { "podman" };
            let binary = write(
                name,
                format!(
                    "case \"$1\" in\n\
                     info) {} ;;\n\
                     inspect) {} ;;\n\
                     rm|stop) if [ -f \"${{0%/*}}/failure\" ]; then cat \"${{0%/*}}/failure\" >&2; exit 1; fi ;;\n\
                     run) if [ \"$2\" = --help ]; then echo '  --cgroups string  (default \"{}\")'; else {refuse_init}echo fake-id; fi ;;\n\
                     esac",
                    reply(self.info),
                    reply(self.label),
                    self.mode,
                ),
            );
            let systemd_run = write(
                "systemd-run",
                "while [ \"$1\" != -- ]; do shift; done; shift; exec \"$@\"".to_string(),
            );
            let base = if self.docker {
                RuntimeBase::DOCKER
            } else {
                RuntimeBase::PODMAN
            };
            Fake {
                runtime: RuntimeBase {
                    binary: Box::leak(binary.to_string_lossy().into_owned().into_boxed_str()),
                    ..base
                },
                _scope: self.scopes.then(|| {
                    crate::process::systemd::container_scope_fixture::install(&systemd_run)
                }),
                dir,
            }
        }
    }

    #[cfg(unix)]
    impl Fake {
        fn log(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn ran(&self, prefix: &str) -> bool {
            self.log().iter().any(|line| line.starts_with(prefix))
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn removal_and_stop_preserve_exact_argv_and_missing_errors() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        for missing in [false, true] {
            let fake = Spec {
                docker: true,
                label: None,
                scopes: false,
                ..spec()
            }
            .build();
            if missing {
                std::fs::write(fake.dir.path().join("failure"), DOCKER_MISSING).unwrap();
            }
            let removed = fake.runtime.remove("c1", true);
            let stopped = fake.runtime.stop_container("c1");
            if missing {
                assert!(matches!(removed, Err(DockerError::ContainerNotFound(_))));
                assert!(matches!(stopped, Err(DockerError::ContainerNotFound(_))));
            } else {
                removed.unwrap();
                stopped.unwrap();
            }
            assert!(fake.ran("docker rm -f -v c1 AOE_X="));
            assert_eq!(fake.log().last().unwrap(), "docker stop c1 AOE_X=");
        }
    }

    /// Literals and target proxies reach the container through the env-file. The
    /// client process keeps the host's own values, or none.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn run_create_keeps_container_values_off_the_client() {
        use crate::containers::EnvEntry;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let shim = dir.path().join("docker");
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\n{{ echo \"client=$HTTP_PROXY|$HOME|$SSL_CERT_FILE|$DOCKER_DEFAULT_PLATFORM|$LD_PRELOAD\"; \
                 cat /dev/fd/9; echo \"argv=$*\"; }} > '{}'\necho fake-id\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = RuntimeBase {
            binary: Box::leak(shim.to_string_lossy().into_owned().into_boxed_str()),
            ..RuntimeBase::DOCKER
        };
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HTTP_PROXY", "http://host-proxy.example:3128"),
            ("HOME", "/host-home"),
            ("SSL_CERT_FILE", "/host/ca.pem"),
            ("DOCKER_DEFAULT_PLATFORM", "linux/host"),
        ]);
        let literals = [
            ("HTTP_PROXY", "http://proxy.container.internal:3128"),
            ("HOME", "/container-home"),
            ("SSL_CERT_FILE", "/container/ca.pem"),
            ("LD_PRELOAD", "/container/hook.so"),
            ("DOCKER_DEFAULT_PLATFORM", "linux/arm64"),
        ];
        let config = ContainerConfig {
            environment: literals
                .iter()
                .map(|(key, value)| EnvEntry::Literal {
                    key: key.to_string(),
                    value: value.to_string(),
                })
                .collect(),
            ..Default::default()
        };

        assert_eq!(
            runtime.run_create("sandbox", "image", &config).unwrap(),
            "fake-id"
        );

        let log = std::fs::read_to_string(log).unwrap();
        let mut lines = log.lines();
        let client = lines.next().unwrap();
        assert!(
            client.starts_with(
                "client=http://host-proxy.example:3128|/host-home|/host/ca.pem|linux/host|"
            ) && !client.contains("/container/hook.so"),
            "{client}"
        );
        for (key, value) in literals {
            assert_eq!(lines.next(), Some(format!("{key}={value}").as_str()));
        }
        let argv = lines.next().unwrap();
        assert!(argv.contains("--env-file /dev/fd/9"), "{argv}");
        for (key, value) in literals {
            assert!(!argv.contains(key) && !argv.contains(value), "{argv}");
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn can_join_user_slice_reads_the_runtime_probe() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let cases = [
            (false, Some("systemd true"), true),
            (false, Some("systemd false"), false),
            (false, Some("cgroupfs true"), false),
            (false, None, false),
            (true, Some("systemd [name=seccomp name=rootless]"), true),
            (true, Some("systemd [name=seccomp]"), false),
            (true, Some("none [name=rootless]"), false),
        ];
        for (docker, info, expected) in cases {
            let fake = Spec {
                docker,
                info,
                ..spec()
            }
            .build();
            let env = vec![("AOE_X".to_string(), "1".to_string())];
            assert_eq!(
                fake.runtime.can_join_user_slice(&env),
                expected,
                "{docker} {info:?}"
            );
            let (query, _) = fake.runtime.cgroup_probe.unwrap();
            assert_eq!(
                fake.log(),
                [format!(
                    "{} info --format {query} AOE_X=1",
                    if docker { "docker" } else { "podman" }
                )]
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn run_create_scopes_podman_into_the_session_slice() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let config = ContainerConfig {
            cgroup_parent: Some(SLICE.to_string()),
            ..Default::default()
        };
        // (spec, `--cgroup-parent` passed); without scopes the parent is passed unwrapped
        let cases = [
            (spec(), true),
            (
                Spec {
                    info: Some("systemd false"),
                    ..spec()
                },
                false,
            ),
            (
                Spec {
                    info: Some("cgroupfs true"),
                    ..spec()
                },
                false,
            ),
            (
                Spec {
                    info: None,
                    ..spec()
                },
                false,
            ),
            (
                Spec {
                    mode: "disabled",
                    ..spec()
                },
                false,
            ),
            (
                Spec {
                    scopes: false,
                    ..spec()
                },
                true,
            ),
            (
                Spec {
                    docker: true,
                    info: Some("systemd [name=rootless]"),
                    ..spec()
                },
                true,
            ),
        ];
        for (spec, placed) in cases {
            let (docker, scopes) = (spec.docker, spec.scopes);
            let fake = spec.build();
            let id = fake
                .runtime
                .run_create("c1", "alpine:latest", &config)
                .unwrap();
            assert_eq!(id, "fake-id");
            let log = fake.log();
            let run = log
                .iter()
                .find(|line| {
                    line.starts_with(if docker {
                        "docker run -d"
                    } else {
                        "podman run -d"
                    })
                })
                .unwrap_or_else(|| panic!("no create call: {log:?}"));
            assert_eq!(
                run.contains(&format!("--cgroup-parent {SLICE}")),
                placed,
                "{log:?}"
            );
            let wrapped = !docker && placed && scopes;
            assert_eq!(fake.ran("systemd-run"), wrapped, "{log:?}");
            if wrapped {
                let scope = log.iter().find(|l| l.starts_with("systemd-run")).unwrap();
                assert!(scope.contains("--user --scope"), "{scope}");
                assert!(scope.contains(&format!("--slice={SLICE}")), "{scope}");
                assert!(scope.contains("--unit=aoe-container-c1-"), "{scope}");
                assert!(scope.contains("-u INVOCATION_ID"), "{scope}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn run_create_turns_its_init_off_only_after_a_known_refusal() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        const LOOKUP: &str =
            "Error: lookup init binary: exec: \"catatonit\": executable file not found in $PATH";
        const CONFIGURED: &str = "Error: container-init binary not found on the host: stat /usr/libexec/podman/catatonit: no such file or directory";
        const SHARED_PID: &str =
            "Error: cannot add init binary as PID 1 (PID namespace isn't private)";
        const UNKNOWN: &str = "Error: Unknown option '--init'";
        // (base, refusal, extra_run_args, init argument of each `run` call)
        let cases: [(&RuntimeBase, &str, &[&str], &[&str]); 8] = [
            (&PODMAN, LOOKUP, &[], &["--init", "--init=false"]),
            (&PODMAN, CONFIGURED, &[], &["--init", "--init=false"]),
            (&PODMAN, SHARED_PID, &[], &["--init", "--init=false"]),
            (&APPLE, UNKNOWN, &[], &["--init", ""]),
            (&APPLE, "Error: Unknown option '--x'", &[], &["--init"]),
            (
                &PODMAN,
                "Error: statfs /gone: no such file",
                &[],
                &["--init"],
            ),
            (&PODMAN, SHARED_PID, &["--init"], &["--init"]),
            (&DOCKER, LOOKUP, &[], &["--init"]),
        ];
        for (base, refusal, extra, expected) in cases {
            let mut fake = Spec {
                docker: base.binary != "podman",
                init_refusal: Some(refusal),
                ..spec()
            }
            .build();
            fake.runtime = RuntimeBase {
                binary: fake.runtime.binary,
                ..*base
            };
            let config = ContainerConfig {
                run_policy: RunPolicy {
                    extra_run_args: strings(extra),
                    ..Default::default()
                },
                ..Default::default()
            };
            let result = fake.runtime.run_create("c1", "alpine:latest", &config);
            let log = fake.log();
            let inits: Vec<&str> = log
                .iter()
                .filter(|line| line.contains(" run -d --name c1 "))
                .map(|line| {
                    line.split(' ')
                        .find(|word| word.starts_with("--init"))
                        .unwrap_or_default()
                })
                .collect();
            assert_eq!(inits, expected, "{} {refusal} {extra:?}", base.name);
            if expected.len() == 2 {
                assert_eq!(result.unwrap(), "fake-id");
            } else {
                let error = result.unwrap_err();
                assert!(matches!(error, DockerError::CreateFailed(_)), "{error}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::parallel]
    fn start_container_rejoins_the_recorded_slice() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let cases = [
            (spec(), true),
            (
                Spec {
                    label: Some(""),
                    ..spec()
                },
                false,
            ),
            (
                Spec {
                    scopes: false,
                    ..spec()
                },
                false,
            ),
            (
                Spec {
                    docker: true,
                    ..spec()
                },
                false,
            ),
        ];
        for (spec, scoped) in cases {
            let docker = spec.docker;
            let fake = spec.build();
            fake.runtime.start_container("c1").unwrap();
            let log = fake.log();
            assert_eq!(fake.ran("systemd-run"), scoped, "{log:?}");
            let name = if docker { "docker" } else { "podman" };
            assert_eq!(log.last().unwrap(), &format!("{name} start c1 AOE_X="));
            if scoped {
                assert!(log.iter().any(
                    |l| l.starts_with("systemd-run") && l.contains(&format!("--slice={SLICE}"))
                ));
            }
        }
    }

    fn runtime_tests_required() -> bool {
        std::env::var("AOE_REQUIRE_CONTAINER_RUNTIME_TESTS").as_deref() == Ok("1")
    }

    fn real_docker_available() -> bool {
        let available = DOCKER.is_available() && DOCKER.is_daemon_running();
        assert!(
            available || !runtime_tests_required(),
            "AOE_REQUIRE_CONTAINER_RUNTIME_TESTS=1 requires a working Docker daemon"
        );
        available
    }

    #[test]
    #[serial_test::parallel]
    fn docker_missing_container_and_inspect_templates() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        if !real_docker_available() {
            return;
        }
        let runtime = crate::containers::ContainerRuntime::docker();
        let prefix = "aoe-runtime-test-";
        let name = format!("{prefix}{}", uuid::Uuid::new_v4());
        assert!(!runtime.does_container_exist(&name).unwrap());
        assert!(!runtime.is_container_running(&name).unwrap());
        let Ok(image) = std::env::var("AOE_SANDBOX_TEST_IMAGE") else {
            assert!(
                !runtime_tests_required(),
                "AOE_SANDBOX_TEST_IMAGE must name a local image"
            );
            return;
        };
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = DOCKER.remove(&self.0, true);
            }
        }
        let _cleanup = Cleanup(name.clone());
        let output = DOCKER
            .command()
            .args([
                "run",
                "--pull=never",
                "-d",
                "--name",
                &name,
                &image,
                "sleep",
                "60",
            ])
            .output()
            .unwrap();
        assert!(output.status.success(), "Docker run: {output:?}");

        // Each call below fails, or comes back empty, when the daemon rejects its template.
        use crate::containers::image_update::LocalDigest;
        assert!(!matches!(
            runtime.local_image_digest(&image),
            LocalDigest::Missing | LocalDigest::Unavailable
        ));
        assert!(runtime.is_container_running(&name).unwrap());
        let id = runtime.inspect_container_id(&name).unwrap();
        assert!(runtime.container_working_dir(&name).is_some());
        assert_eq!(runtime.workspace_root_identity(&name).unwrap(), None);
        assert_eq!(
            runtime.agent_tool_matches(&name, "codex").unwrap(),
            Some(true)
        );
        assert!(runtime.batch_container_states(prefix).contains_key(&name));
        assert!(runtime.batch_stats(prefix).contains_key(&name));
        let snapshot =
            crate::containers::execution::RuntimeExecutionSnapshot::capture(&runtime).unwrap();
        crate::containers::execution::ContainerExecutionSnapshot::capture(snapshot, &name).unwrap();
        assert!(!id.is_empty());
        let output = DOCKER
            .command()
            .args(["inspect", "--format", STOP_SETTINGS_FORMAT, &name])
            .output()
            .unwrap();
        assert!(output.status.success(), "stop settings: {output:?}");
    }

    /// Against a real daemon, when one is running; skipped otherwise.
    #[test]
    #[serial_test::parallel]
    fn cgroup_probe_template_is_accepted_by_a_real_runtime() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let docker_available = real_docker_available();
        for base in [&DOCKER, &PODMAN] {
            let Some((query, _)) = base.cgroup_probe else {
                continue;
            };
            // Docker is probed once, so it cannot drop out after the required check.
            let available = match base.binary {
                "docker" => docker_available,
                _ => base.is_available() && base.is_daemon_running(),
            };
            if !available {
                continue;
            }
            let mut cmd = base.command();
            cmd.args(["info", "--format", query]);
            let output = base.probe_output(&mut cmd).unwrap();
            assert!(output.status.success(), "{}: {output:?}", base.name);
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.split_whitespace().count() >= 2,
                "{}: {stdout}",
                base.name
            );
        }
    }
}
