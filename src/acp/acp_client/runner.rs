//! Spawning the detached runner process and waiting for its control socket.

use tracing::{info, warn};

use super::errors::AcpError;
use super::resolve_command::{on_agent_path, resolve_agent_command, Unresolved};
use super::session_sandbox::{build_sandbox_docker_argv, SessionSandbox};
use super::spawn::{
    apply_claude_store_route, apply_env_filter, host_environment_denyreason, prepend_path_dirs,
    ProxySpec, SpawnConfig,
};
#[cfg(any(test, debug_assertions))]
use crate::process::runner::test_support::managed_runner::ManagedRunnerCommand;

/// Deadline for the runner socket to appear. 10s suffices in production, but
/// a debug-build cold start under CI load blows past it deterministically, so
/// debug builds honor `AOE_ACP_RUNNER_SOCKET_TIMEOUT_MS`.
pub(super) fn runner_socket_deadline() -> std::time::Duration {
    #[cfg(debug_assertions)]
    if let Ok(raw) = std::env::var("AOE_ACP_RUNNER_SOCKET_TIMEOUT_MS") {
        if let Ok(ms) = raw.parse::<u64>() {
            // Floor so a `...=0` typo cannot fail the dial before its first
            // retry, which surfaces as "does not speak control protocol".
            return std::time::Duration::from_millis(ms.max(100));
        }
    }
    std::time::Duration::from_secs(10)
}

/// Fault injection for the #1890 e2e: the first N fresh-spawn handshakes fail
/// after the runner is up but before the daemon records a worker, leaving a
/// live registered runner the daemon never adopted. Each call consumes one
/// budgeted failure; debug builds only.
#[cfg(debug_assertions)]
pub(super) fn take_injected_fresh_handshake_failure() -> bool {
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::OnceLock;
    static REMAINING: OnceLock<AtomicI64> = OnceLock::new();
    let remaining = REMAINING.get_or_init(|| {
        let n = std::env::var("AOE_ACP_TEST_FAIL_FIRST_HANDSHAKES")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(0);
        AtomicI64::new(n)
    });
    let claimed = remaining.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
        (n > 0).then_some(n - 1)
    });
    claimed.is_ok()
}

/// Prepends the scope `prefix` to `cmd`. The runner env is cleared, so the
/// user-manager variables `systemd-run` needs are added for it and unset again
/// with `env -u` in front of the runner, next to the restore of the variable
/// `systemd-run` injects. Stdio and `pre_exec` are not carried over: set them
/// on the result. A program containing `=` stays unscoped, since `env` would
/// read it as an assignment.
pub(crate) fn wrap_in_scope(
    cmd: tokio::process::Command,
    prefix: &crate::process::systemd::ScopePrefix,
) -> tokio::process::Command {
    const BUS_VARS: [&str; 2] = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];
    let original = cmd.as_std();
    if original.get_program().to_string_lossy().contains('=') {
        tracing::debug!(target: "process.systemd", "runner path contains '='; starts unscoped");
        return cmd;
    }
    let restore = prefix.with_env_restore();
    let Some((program, prefix_args)) = restore.split_first() else {
        return cmd;
    };
    let added: Vec<(&str, std::ffi::OsString)> = BUS_VARS
        .iter()
        .filter(|var| !original.get_envs().any(|(k, _)| k == **var))
        .filter_map(|var| std::env::var_os(var).map(|v| (*var, v)))
        .collect();
    let injected = crate::process::systemd::INJECTED_VAR;
    let own_injected = original
        .get_envs()
        .find_map(|(k, v)| (k == injected).then_some(v).flatten());

    let mut wrapped = tokio::process::Command::new(program);
    wrapped.args(prefix_args);
    for (var, _) in &added {
        wrapped.arg("-u").arg(var);
    }
    if let Some(value) = own_injected {
        let mut assignment = std::ffi::OsString::from(format!("{injected}="));
        assignment.push(value);
        wrapped.arg(assignment);
    }
    wrapped
        .arg(original.get_program())
        .args(original.get_args());
    wrapped.env_clear();
    for (key, value) in original.get_envs() {
        if let Some(value) = value {
            wrapped.env(key, value);
        }
    }
    wrapped.envs(added);
    if let Some(dir) = original.get_current_dir() {
        wrapped.current_dir(dir);
    }
    wrapped
}

/// The runner log opened for appending, with the runner's own 0600 mode, or
/// null when it cannot be opened.
fn append_to_log(path: &std::path::Path) -> std::process::Stdio {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(path) {
        Ok(file) => file.into(),
        Err(e) => {
            tracing::debug!(target: "process.systemd", "runner log {}: {e}", path.display());
            std::process::Stdio::null()
        }
    }
}

/// What the runner hands the adapter as `ACP_AGENT_ENV`. The minted MCP credentials ride
/// it last; a sandbox forwards them through `docker exec -e` instead, so the carrier never
/// holds them there.
fn carrier_environment(config: &SpawnConfig, sandboxed: bool) -> Vec<(String, String)> {
    let credentials = (!sandboxed)
        .then_some(&config.mcp_credentials)
        .into_iter()
        .flatten();
    config
        .host_environment
        .iter()
        .chain(&config.provider_routing)
        .chain(credentials)
        .filter(|(key, _)| match host_environment_denyreason(key) {
            Some(reason) => {
                warn!(
                    target: "acp",
                    key = %key,
                    reason,
                    "rejecting configured host environment key",
                );
                false
            }
            None => true,
        })
        .cloned()
        .collect()
}

/// A Worker started for a bare adapter name that resolved nowhere can only exit
/// before its Hello, which loses the cause (#4576). `unresolved` is `None` when
/// the name resolved or a sandbox resolves it inside its container; paths and
/// `${placeholder}` commands resolve elsewhere.
fn refuse_unresolved_adapter(
    config: &SpawnConfig,
    unresolved: Option<&Unresolved>,
    agent_environment: &[(String, String)],
    inherited_path: Option<&std::ffi::OsStr>,
) -> Result<(), AcpError> {
    let Some(reason) = unresolved.filter(|reason| **reason != Unresolved::NotBare) else {
        return Ok(());
    };
    if *reason == Unresolved::NotFound
        && on_agent_path(
            &config.spec.command,
            &config.cwd,
            agent_environment,
            inherited_path,
        )
    {
        return Ok(());
    }
    Err(AcpError::unresolved_adapter_spawn_error(
        &std::io::Error::from(std::io::ErrorKind::NotFound),
        config,
        reason,
    ))
}

/// `current_exe()` keeps returning the original path after the binary is
/// unlinked, so the spawn would otherwise fail with a bare ENOENT.
/// Splices `__prime-agent` between the runner's own arguments and the agent's.
/// `rewind_container_env` makes the frontend reread fd 9 after the daemon's
/// container client consumed it.
fn prime_runner_args(
    original: &[std::ffi::OsString],
    encoded: &str,
    current_exe: &std::path::Path,
    socket: &std::path::Path,
    rewind_container_env: bool,
) -> Result<Vec<std::ffi::OsString>, AcpError> {
    let separator = original
        .iter()
        .position(|arg| arg == "--")
        .ok_or_else(|| AcpError::Spawn("runner argument separator missing".into()))?;
    let mut args = original[..separator].to_vec();
    args.extend(["--prime-runtime", encoded, "--"].map(Into::into));
    args.extend([current_exe.as_os_str().to_owned(), "__prime-agent".into()]);
    args.extend(["--runtime", encoded].map(Into::into));
    if rewind_container_env {
        args.push("--rewind-container-env".into());
    }
    args.push("--".into());
    args.extend_from_slice(&original[separator + 1..]);
    args.extend(["--daemon-socket".into(), socket.as_os_str().to_owned()]);
    Ok(args)
}

fn ensure_runner_exe(exe: &std::path::Path) -> Result<(), AcpError> {
    // A stat failure is not proof of removal; spawn reports the real error.
    if exe.try_exists().unwrap_or(true) {
        return Ok(());
    }
    Err(AcpError::Spawn(format!(
        "aoe binary `{}` no longer exists; the running `aoe serve` was started from a \
         build that was removed. Rebuild or reinstall aoe and restart `aoe serve`",
        exe.display()
    )))
}

#[cfg(any(test, debug_assertions))]
#[derive(Clone)]
pub enum TestRunner {
    Executable(std::path::PathBuf),
    Managed(ManagedRunnerCommand),
}

#[cfg(any(test, debug_assertions))]
impl TestRunner {
    fn executable(&self) -> &std::path::Path {
        match self {
            Self::Executable(path) => path,
            Self::Managed(command) => command.executable(),
        }
    }
}

#[cfg(any(test, debug_assertions))]
impl From<std::path::PathBuf> for TestRunner {
    fn from(path: std::path::PathBuf) -> Self {
        Self::Executable(path)
    }
}

#[cfg(any(test, debug_assertions))]
impl From<ManagedRunnerCommand> for TestRunner {
    fn from(command: ManagedRunnerCommand) -> Self {
        Self::Managed(command)
    }
}

#[cfg(any(test, debug_assertions))]
tokio::task_local! {
    pub(super) static TEST_RUNNER: TestRunner;
}

/// Everything after the runner's `--`: the proxy, when present, then the
/// adapter command it wraps.
pub(super) fn agent_argv(proxy: Option<&ProxySpec>, command: &str, args: &[String]) -> Vec<String> {
    let mut argv = Vec::new();
    if let Some(proxy) = proxy {
        argv.push(proxy.command.clone());
        argv.extend(proxy.args.iter().cloned());
    }
    argv.push(command.to_string());
    argv.extend(args.iter().cloned());
    argv
}

fn proxy_launch_config_json(
    config: &SpawnConfig,
    session_id: &str,
    store_root: &std::path::Path,
) -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "session_id": session_id,
        "container_id": config.sandbox_info.as_ref().and_then(|s| s.container_id.as_deref()),
        "store_root": store_root,
    })
}

/// Replaces any config left by a previous runner of this session. Holds no
/// secrets: it only locates the session for the proxy.
fn write_proxy_launch_config(
    config: &SpawnConfig,
    session_id: &str,
) -> Result<std::path::PathBuf, AcpError> {
    let spawn_err = |e: anyhow::Error| AcpError::ProxyLaunchConfig(format!("{e:#}"));
    crate::process::worker_registry::remove_proxy_launch_configs(session_id).map_err(spawn_err)?;
    let store_root = crate::session::get_app_dir().map_err(spawn_err)?;
    let contents = proxy_launch_config_json(config, session_id, &store_root);
    crate::process::worker_registry::write_proxy_launch_config(
        session_id,
        contents.to_string().as_bytes(),
    )
    .map_err(spawn_err)
}

/// The runner owns the agent subprocess and outlives the daemon; its Child is
/// transferred to the launch lease so teardown remains owned across cancellation.
pub(super) fn spawn_runner_detached<'a>(
    config: &'a SpawnConfig,
    socket_path: &'a std::path::Path,
    session_id: String,
    session_sandbox: Option<&'a SessionSandbox>,
) -> futures_util::future::BoxFuture<'a, Result<DetachedRunner, AcpError>> {
    Box::pin(poll_runner_spawn(
        config,
        socket_path,
        session_id,
        session_sandbox,
    ))
}

type DetachedRunner = (
    crate::acp::runner_lifecycle::RunnerIdentity,
    Option<crate::session::ExecutionBinding>,
    tokio::sync::watch::Receiver<Option<String>>,
    Option<super::OriginalRunnerBirth>,
);

async fn poll_runner_spawn(
    config: &SpawnConfig,
    socket_path: &std::path::Path,
    session_id: String,
    session_sandbox: Option<&SessionSandbox>,
) -> Result<DetachedRunner, AcpError> {
    let inherited = if config.sandbox_info.is_none() {
        let profile = config.source_profile.clone().unwrap_or_default();
        tokio::task::spawn_blocking(move || {
            crate::session::environment::inherited_host_env(&profile)
        })
        .await
        .map_err(|error| AcpError::Spawn(format!("read inherited host environment: {error}")))?
    } else {
        Vec::new()
    };
    let current_exe =
        std::env::current_exe().map_err(|e| AcpError::Spawn(format!("current_exe: {e}")))?;
    #[cfg(any(test, debug_assertions))]
    let test_runner = TEST_RUNNER.try_with(Clone::clone).ok();
    #[cfg(any(test, debug_assertions))]
    let current_exe = test_runner
        .as_ref()
        .map(|runner| runner.executable().to_owned())
        .unwrap_or(current_exe);
    ensure_runner_exe(&current_exe)?;
    let log_path = crate::process::worker_registry::log_path_for(&session_id)
        .map_err(|e| AcpError::Spawn(format!("log path: {e:#}")))?;
    if let Some(parent) = log_path.parent() {
        _ = std::fs::create_dir_all(parent);
    }

    // A sandboxed session wraps the agent in `docker exec`, so host PATH
    // resolution is skipped: the container's own PATH resolves the binary.
    let sandbox_argv = match (&config.sandbox_info, session_sandbox) {
        (Some(sandbox), Some(handle)) => {
            let argv = build_sandbox_docker_argv(
                config,
                sandbox,
                handle.container_workdir.to_string_lossy().as_ref(),
            )?;
            info!(
                target: "acp.protocol.spawn",
                session = %session_id,
                container = %sandbox.container_name,
                container_id = sandbox.container_id.as_deref().unwrap_or("?"),
                image = %sandbox.image,
                workdir = %handle.container_workdir.display(),
                docker = %argv.docker_binary,
                "docker wrap applied"
            );
            Some(argv)
        }
        (Some(_), None) => {
            return Err(AcpError::Spawn(
                "sandbox_info set but SessionSandbox handle missing; \
                 SessionSandbox::from_info must run before spawn_runner_detached"
                    .into(),
            ));
        }
        (None, _) => {
            info!(
                target: "acp.protocol.spawn",
                session = %session_id,
                "docker wrap skipped (no sandbox_info)"
            );
            None
        }
    };

    // Resolve against PATH plus the node-manager dirs so the runner finds the
    // binary even when the daemon's frozen PATH does not carry it (#1048).
    let resolution = if sandbox_argv.is_some() {
        None
    } else {
        // A get_app_dir failure only costs the bundled-adapter lookup; PATH
        // and the node-manager scan still run.
        let app_dir = crate::session::get_app_dir().ok();
        Some(resolve_agent_command(&config.spec, app_dir.as_deref()))
    };
    // Trusted `Config.environment`, then the provider pick that outranks it, for
    // the adapter only: they ride a carrier key the runner strips and applies to
    // its child, because HOME, PATH or XDG_CONFIG_HOME set on the runner itself
    // would move its worker registry (#1383) or change which binary it loads.
    let mut host_environment = carrier_environment(config, sandbox_argv.is_some());
    refuse_unresolved_adapter(
        config,
        resolution.as_ref().and_then(|r| r.as_ref().err()),
        &host_environment,
        std::env::var_os("PATH").as_deref(),
    )?;
    let resolved = resolution.and_then(Result::ok);
    let (spawn_command, extra_path_dirs): (String, Vec<std::path::PathBuf>) =
        match (&sandbox_argv, &resolved) {
            (Some(s), _) => (s.docker_binary.clone(), Vec::new()),
            (None, Some(r)) => (
                r.path.to_string_lossy().into_owned(),
                r.prepend_paths.clone(),
            ),
            (None, None) => (config.spec.command.clone(), Vec::new()),
        };
    super::spawn::prepend_to_configured_path(&mut host_environment, &extra_path_dirs);

    if let Some(proxy) = &config.proxy {
        let (id, command) = (proxy.plugin_id.clone(), proxy.command.clone());
        tokio::task::spawn_blocking(move || {
            crate::plugin::run_files::check_approved_proxy(&id, &command)
        })
        .await
        .map_err(|e| AcpError::Spawn(format!("plugin check: {e}")))?
        .map_err(|e| AcpError::Spawn(format!("{e:#}")))?;
    }
    let launch_config = if config.proxy.is_some() {
        Some(write_proxy_launch_config(config, &session_id)?)
    } else {
        // A fallback to the raw adapter must not leave the failed proxy runner's config behind.
        if let Err(e) = crate::process::worker_registry::remove_proxy_launch_configs(&session_id) {
            tracing::warn!(session_id, "stale proxy launch config not removed: {e:#}");
        }
        None
    };

    let prefix = {
        let id = session_id.clone();
        let profile = config.source_profile.clone().unwrap_or_default();
        tokio::task::spawn_blocking(move || {
            crate::process::systemd::scope_prefix_for(&id, &id, &profile)
        })
        .await
        .ok()
        .flatten()
    }
    .filter(|_| !current_exe.to_string_lossy().contains('='));
    let scope = prefix.as_ref().map_or(
        crate::process::worker_registry::ScopeOwnership::Unscoped,
        |prefix| prefix.ownership(),
    );
    let mut cmd = tokio::process::Command::new(&current_exe);
    cmd.arg("__acp-runner")
        .arg("--socket")
        .arg(socket_path)
        .arg("--session-id")
        .arg(&session_id)
        .arg("--agent-name")
        .arg(&config.spec.command)
        .arg("--agent-key")
        .arg(&config.agent_key)
        .arg("--cwd")
        .arg(&config.cwd);
    if !config.additional_dirs.is_empty() {
        cmd.arg("--additional-dirs").arg(
            config
                .additional_dirs
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    let provider_keys: Vec<&str> = config
        .provider_env
        .iter()
        .map(|(k, _)| k.as_str())
        .collect();
    if !provider_keys.is_empty() {
        cmd.arg("--provider-env-keys").arg(provider_keys.join(","));
    }
    if let Some(profile) = config.source_profile.as_deref().filter(|s| !s.is_empty()) {
        cmd.arg("--source-profile").arg(profile);
    }
    if let Some(stored) = &config.stored_acp_session_id {
        cmd.arg("--stored-acp-session-id").arg(stored);
    }
    cmd.arg("--generation").arg(config.generation.to_string());
    if let Some(agent) = config.transcript_cli_agent.as_deref() {
        cmd.arg("--transcript-cli-agent").arg(agent);
    }
    if let Some(admission) = config
        .launch_lease
        .as_ref()
        .and_then(|lease| lease.admission())
    {
        cmd.arg("--lifecycle-generation")
            .arg(admission.generation.to_string());
        let attempt = admission.establishment.as_ref().ok_or_else(|| {
            AcpError::Spawn("runner birth has no original establishment attempt".into())
        })?;
        let producer = attempt.producer.ok_or_else(|| {
            AcpError::Spawn("runner birth has no original establishment producer".into())
        })?;
        cmd.arg("--establishment-attempt")
            .arg(attempt.id.to_string())
            .arg("--establishment-producer")
            .arg(producer.to_string());
    }
    if let crate::process::worker_registry::ScopeOwnership::Owned { unit } = &scope {
        cmd.arg("--systemd-scope").arg(unit);
    }
    if let Some(proxy) = &config.proxy {
        let encoded = serde_json::to_string(proxy)
            .map_err(|e| AcpError::Spawn(format!("encode proxy spec: {e}")))?;
        cmd.arg("--proxy").arg(encoded);
    }
    if let Some(name) = &config.degraded {
        cmd.arg("--degraded").arg(name);
    }
    if let Some(compat) = &config.adapter_compat {
        let encoded = serde_json::to_string(compat)
            .map_err(|e| AcpError::Spawn(format!("encode adapter compat: {e}")))?;
        cmd.arg("--adapter-compat").arg(encoded);
    }
    if let Some(execution) = &config.execution {
        let encoded = serde_json::to_string(execution)
            .map_err(|e| AcpError::Spawn(format!("encode execution: {e}")))?;
        cmd.arg("--execution").arg(encoded);
    }
    if let Some(path) = &launch_config {
        cmd.arg("--proxy-launch-config").arg(path);
    }
    let explicit_version_dir = || {
        if sandbox_argv.is_some() {
            return None;
        }
        crate::acp::adapters::explicit_version_dir(
            &crate::session::get_app_dir().ok()?,
            std::iter::once(config.spec.command.as_str())
                .chain(config.spec.args.iter().map(String::as_str)),
        )
    };
    if let Some(dir) = resolved
        .as_ref()
        .and_then(|r| r.version_dir.clone())
        .or_else(explicit_version_dir)
    {
        cmd.arg("--adapter-version-dir").arg(dir);
    }
    cmd.arg("--");
    let (command, args) = match &sandbox_argv {
        Some(s) => (s.docker_binary.as_str(), s.docker_args.as_slice()),
        // The resolved absolute path (or the bare command) bypasses any PATH
        // lookup inside the runner.
        None => (spawn_command.as_str(), config.spec.args.as_slice()),
    };
    cmd.args(agent_argv(config.proxy.as_ref(), command, args));

    // The runner inherits this env when it spawns the agent, so one filter
    // pass covers both. AOE_TOKEN is stripped here and reaches neither.
    cmd.env_clear();
    apply_env_filter(cmd.as_std_mut(), config, &[], inherited);
    apply_claude_store_route(cmd.as_std_mut(), config);
    #[cfg(debug_assertions)]
    if let Ok(interval) = std::env::var("AOE_ACP_WATCHDOG_POLL_MS") {
        cmd.env("AOE_ACP_WATCHDOG_POLL_MS", interval);
    }
    if !host_environment.is_empty() {
        let encoded = serde_json::to_string(&host_environment)
            .map_err(|e| AcpError::Spawn(format!("encode host environment: {e}")))?;
        cmd.env(crate::process::runner::ACP_AGENT_ENV, encoded);
    }
    if let Some(path) = &launch_config {
        cmd.env(
            crate::process::worker_registry::PROXY_LAUNCH_CONFIG_ENV,
            path,
        );
    }
    if let Some(s) = &sandbox_argv {
        // docker reads each `-e KEY` value from its own process env, so set
        // them on the runner, which is docker's parent.
        for (key, value) in &s.inherit_env {
            cmd.env(key, value);
        }
    } else if let Some(dir) = &config.artifact_dir {
        // On the host, so point at the host dir; the sandbox path exports the
        // fixed container mount in build_sandbox_docker_argv (#2587).
        cmd.env(crate::session::artifacts::ARTIFACT_DIR_ENV, dir);
    }
    if !config.uses_native_prime() {
        if let Some(lease) = &config.launch_lease {
            lease.record_prime(crate::acp::runner_lifecycle::PrimeOwnership::NotPrime);
        }
    }
    if config.uses_native_prime() {
        let mut snapshot = std::process::Command::new(&spawn_command);
        snapshot.envs(
            cmd.as_std()
                .get_envs()
                .filter_map(|(key, value)| value.map(|value| (key, value))),
        );
        let runtime = super::spawn::prime_runtime_for_spawn(
            config,
            &spawn_command,
            &snapshot,
            &host_environment,
            sandbox_argv.as_ref(),
        )?
        .ok_or_else(|| AcpError::Spawn("Prime runtime missing".into()))?;
        if let Some(lease) = &config.launch_lease {
            lease.record_prime(crate::acp::runner_lifecycle::PrimeOwnership::Owned {
                runtime: Box::new(runtime.clone()),
            });
        }
        let encoded =
            serde_json::to_string(&runtime).map_err(|e| AcpError::Spawn(e.to_string()))?;
        let original: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(std::ffi::OsStr::to_owned)
            .collect();
        let rewind = sandbox_argv
            .as_ref()
            .is_some_and(|s| s.target_env.is_some());

        let mut owned = tokio::process::Command::new(&current_exe);
        owned.args(prime_runner_args(
            &original,
            &encoded,
            &current_exe,
            &runtime.socket(),
            rewind,
        )?);
        owned.env_clear().envs(
            cmd.as_std()
                .get_envs()
                .filter_map(|(key, value)| value.map(|value| (key, value))),
        );
        cmd = owned;
    }
    if !extra_path_dirs.is_empty() {
        // Prepend the resolved bin dirs so the adapter and its
        // `#!/usr/bin/env node` shim resolve against the same install.
        let current = std::env::var_os("PATH").unwrap_or_default();
        cmd.env("PATH", prepend_path_dirs(&current, &extra_path_dirs));
    }

    // Reads the runner env, so it runs before the scope wrapper adds its own.
    let native_store = super::spawn::native_store_snapshot(config, cmd.as_std(), &host_environment);
    // Darwin audit tokens identify an execution, not an exec-stable birth.
    // Start the real libtest runner directly so the lease cannot attest a
    // shell trampoline instead of the executable that registers the worker.
    #[cfg(any(test, debug_assertions))]
    if let Some(TestRunner::Managed(test_runner)) = test_runner {
        let mut direct = test_runner
            .command(cmd.as_std().get_args())
            .map_err(|error| AcpError::Spawn(format!("prepare managed runner: {error}")))?;
        let fixture_environment: Vec<_> = direct
            .get_envs()
            .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
            .collect();
        direct
            .env_clear()
            .envs(
                cmd.as_std()
                    .get_envs()
                    .filter_map(|(key, value)| value.map(|value| (key, value))),
            )
            .envs(fixture_environment);
        cmd = direct.into();
    }
    let mut cmd = match &prefix {
        Some(prefix) => wrap_in_scope(cmd, prefix),
        None => cmd,
    };

    // Its own session leader, so a SIGTERM to the daemon's group does not
    // cascade; the runner installs its own handlers.
    #[cfg(unix)]
    {
        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid().map_err(std::io::Error::other)?;
                Ok(())
            });
        }
        // Before the env file below, which the runner does inherit.
        crate::process::close_descriptors_on_exec(cmd.as_std_mut());
    }

    // Outlives the runner's exec, so the `docker` it spawns inherits it too.
    if let Some(file) = sandbox_argv.as_ref().and_then(|s| s.target_env.as_ref()) {
        file.attach(cmd.as_std_mut())
            .map_err(|e| AcpError::Spawn(e.to_string()))?;
    }

    // The runner writes its own log file. Inheriting our stdio would put
    // per-session noise in debug.log and leave the runner reading EOF on its
    // own stdin once the daemon dies.
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(append_to_log(&log_path));
    let (exited_tx, exited_rx) = tokio::sync::watch::channel(None);

    info!(
        target: "acp.protocol.spawn",
        session = %session_id,
        socket = %socket_path.display(),
        runner = %current_exe.display(),
        agent = %config.spec.command,
        resolved = %spawn_command,
        "spawning detached structured view runner"
    );

    #[cfg(test)]
    tests::before_birth(&session_id);
    let lease = config.launch_lease.clone();
    let admission = lease.as_ref().and_then(|lease| lease.admission());
    let generation = config.generation;
    let original_admission = admission.clone();
    let producer = lease.as_ref().map(|lease| lease.producer_id());
    let explicit = lease
        .as_ref()
        .and_then(crate::acp::supervisor::launch::take_explicit_runner_birth);
    if explicit.is_some()
        && lease
            .as_ref()
            .is_some_and(|lease| lease.epoch() != generation)
    {
        return Err(AcpError::Establishment(
            crate::acp::establishment::EstablishmentRefusal::Superseded,
        ));
    }
    let spawn = move |approval, commit: &mut dyn FnMut() -> Result<(), AcpError>| {
        let mut birth = lease.as_ref().map(|lease| lease.lock_birth());
        if lease
            .as_ref()
            .is_some_and(|lease| lease.cancellation().is_cancelled())
        {
            return Err(AcpError::Spawn(
                "launch cancelled before physical spawn".into(),
            ));
        }
        commit()?;
        if let Some(scopes) = birth.as_mut() {
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|error| match ensure_runner_exe(&current_exe) {
                Err(missing) if error.kind() == std::io::ErrorKind::NotFound => missing,
                _ => AcpError::Spawn(format!("spawn runner: {error}")),
            })?;
        let pid = child
            .id()
            .ok_or_else(|| AcpError::Spawn("runner exited before it could be identified".into()))?;
        let identity = crate::acp::runner_lifecycle::RunnerIdentity {
            pid,
            generation,
            birth_fingerprint: crate::process::process_birth_identity(pid)
                .ok()
                .flatten()
                .map(|identity| crate::process::process_birth_fingerprint(&identity)),
        };
        // Transfer reaping before the blocking result can be dropped.
        if let Some(lease) = &lease {
            lease.record_spawned_child(child, identity, exited_tx);
        } else {
            tokio::spawn(async move {
                let status = child.wait().await.map_or_else(
                    |error| format!("wait failed: {error}"),
                    |status| status.to_string(),
                );
                _ = exited_tx.send(Some(status));
            });
        }
        let original_birth = match (original_admission, producer) {
            (Some(admission), Some(producer)) => Some(super::OriginalRunnerBirth {
                approval,
                admission,
                producer,
                owner: identity,
            }),
            _ => None,
        };
        Ok((identity, original_birth))
    };
    use crate::acp::supervisor::SupervisorError;
    let (identity, original_birth) = if let Some(explicit) = explicit {
        let admission = admission.ok_or(AcpError::RunnerBirthAdmission(Box::new(
            SupervisorError::NativeStoreUnavailable,
        )))?;
        crate::acp::supervisor::launch::with_explicit_runner_birth(
            explicit,
            admission,
            session_id,
            move |commit| spawn(None, commit),
        )
        .await
        .map_err(|error| match error {
            SupervisorError::Acp(error) => error,
            SupervisorError::RegistryBusy => AcpError::RegistryBusy,
            error => AcpError::RunnerBirthAdmission(Box::new(error)),
        })?
    } else {
        crate::acp::supervisor::with_original_runner_birth(admission, session_id, move |approval| {
            spawn(approval, &mut || Ok(()))
        })
        .await
        .map_err(|error| match error {
            SupervisorError::Acp(error) => error,
            error => AcpError::Spawn(error.to_string()),
        })?
    };
    Ok((identity, native_store, exited_rx, original_birth))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::systemd::ScopePrefix;
    type BirthCallback = Box<dyn FnOnce()>;
    thread_local! {
        static BEFORE_BIRTH: std::cell::RefCell<Option<(String, BirthCallback)>> = const { std::cell::RefCell::new(None) };
    }

    struct BirthObserver;

    impl Drop for BirthObserver {
        fn drop(&mut self) {
            BEFORE_BIRTH.with(|slot| slot.borrow_mut().take());
        }
    }

    pub(super) fn before_birth(session_id: &str) {
        let callback = BEFORE_BIRTH.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.as_ref().is_some_and(|(id, _)| id == session_id) {
                slot.take().map(|(_, callback)| callback)
            } else {
                None
            }
        });
        if let Some(callback) = callback {
            callback();
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn an_initial_launch_reload_immediately_before_runner_birth_starts_nothing() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| config.systemd.enabled = false).unwrap();
        let mut row =
            crate::session::Instance::new("initial-runner-birth", home.path().to_str().unwrap());
        row.runtime = crate::session::View::Structured;
        row.source_profile = "default".into();
        row.status = crate::session::Status::Starting;
        let storage =
            std::sync::Arc::new(crate::session::Storage::new_unwatched("default").unwrap());
        let mut lifecycle = crate::acp::runner_lifecycle::LifecycleTable::new(1);
        let lease = lifecycle
            .admit(
                &row.id,
                crate::acp::runner_lifecycle::ResumeKind::SpawnFirst,
            )
            .unwrap();
        let fresh = crate::acp::establishment::EstablishmentRecovery {
            expected: crate::acp::establishment::EstablishmentExpected::capture(&row, &storage)
                .unwrap(),
            action: crate::acp::establishment::EstablishmentRecoveryAction::Fresh,
        };
        let attempt = row.arm_acp_establishment(&storage, Some(&fresh)).unwrap();
        let attempt = row
            .bind_acp_producer(&storage, &attempt, lease.producer_id())
            .unwrap();
        storage
            .update(|rows, _| {
                rows.push(row.clone());
                Ok(())
            })
            .unwrap();
        let accepted = crate::session::initial_launch::Acceptance::capture("birth-daemon");
        crate::session::initial_launch::record(&row.id, row.lifecycle_generation, &accepted)
            .unwrap();
        let pending = crate::session::initial_launch::pending(&row.id).unwrap();
        lease.set_admission(Some(crate::acp::supervisor::LaunchAdmission {
            store: storage,
            generation: row.lifecycle_generation,
            namespace: None,
            establishment: Some(std::sync::Arc::new(attempt)),
            native_scope: None,
        }));
        let mut config =
            super::super::test_helpers::env_test_spawn_config(home.path().to_path_buf());
        config.spec.command = "/bin/sh".into();
        config.launch_lease = Some(lease.clone());
        let reached = std::rc::Rc::new(std::cell::Cell::new(false));
        let observed = reached.clone();
        BEFORE_BIRTH.with(|slot| {
            *slot.borrow_mut() = Some((
                row.id.clone(),
                Box::new(move || {
                    observed.set(true);
                    crate::plugin::reload_registry();
                }),
            ));
        });
        let _observer = BirthObserver;
        let socket = home.path().join("initial-runner.sock");
        let error = match spawn_runner_detached(&config, &socket, row.id.clone(), None).await {
            Err(error) => error,
            Ok(_) => panic!("reload must refuse birth"),
        };
        assert!(
            reached.get(),
            "the fully prepared runner reached physical admission"
        );
        assert!(
            matches!(&error, AcpError::InitialLaunchRefused(cause) if cause.is::<crate::session::initial_launch::Refused>()),
            "{error:?}"
        );
        assert!(lease.spawned_runner().is_none());
        assert!(
            lease.scopes().is_empty(),
            "no native birth ownership was recorded"
        );
        assert!(!socket.exists());
        assert_eq!(
            crate::session::initial_launch::pending(&row.id).unwrap(),
            pending
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn explicit_runner_birth_consumes_only_at_physical_dispatch() {
        use crate::acp::establishment::{
            EstablishmentExpected, EstablishmentRecovery, EstablishmentRecoveryAction,
        };
        use crate::acp::supervisor::{
            launch::ExplicitRunnerBirth, LaunchAdmission, ResumeKind, Supervisor, SupervisorError,
        };
        use crate::process::worker_registry::ResumeAuthority;
        use crate::session::initial_launch::{self, Acceptance, ExactApproval};
        use std::sync::Arc;

        struct NoopSink;
        impl crate::acp::supervisor::BroadcastSink for NoopSink {
            fn publish(&self, _: &str, _: u64, _: &crate::acp::event_sender::AcpEventData) {}
        }

        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|config| config.systemd.enabled = false).unwrap();
        let storage = Arc::new(crate::session::Storage::new_unwatched("default").unwrap());
        let supervisor = Supervisor::new(Arc::new(NoopSink));
        for cancel in [true, false] {
            let mut row = crate::session::Instance::new(
                "explicit-runner-birth",
                home.path().to_str().unwrap(),
            );
            row.runtime = crate::session::View::Structured;
            row.source_profile = "default".into();
            row.status = crate::session::Status::Starting;
            let mut reservation = supervisor
                .reserve_spawn(&row.id, ResumeKind::SpawnFirst, ResumeAuthority::Explicit)
                .await
                .unwrap();
            supervisor
                .consume_resume_stop(&mut reservation)
                .await
                .unwrap();
            let lease = reservation.lease().clone();
            let fresh = EstablishmentRecovery {
                expected: EstablishmentExpected::capture(&row, &storage).unwrap(),
                action: EstablishmentRecoveryAction::Fresh,
            };
            let attempt = row.arm_acp_establishment(&storage, Some(&fresh)).unwrap();
            let attempt = row
                .bind_acp_producer(&storage, &attempt, lease.producer_id())
                .unwrap();
            storage
                .update(|rows, _| {
                    rows.push(row.clone());
                    Ok(())
                })
                .unwrap();
            let accepted = Acceptance::capture("original-daemon");
            initial_launch::record(&row.id, row.lifecycle_generation, &accepted).unwrap();
            let approval = ExactApproval::capture_for(&row.id, row.lifecycle_generation).unwrap();
            let pending = initial_launch::pending(&row.id).unwrap();
            // Explicit admission can prepare the new setup without discarding the old
            // observation. Ordinary first-start admission would reject this revision.
            crate::plugin::reload_registry();
            let birth = ExplicitRunnerBirth::new(&reservation, approval).unwrap();
            lease.set_admission(Some(LaunchAdmission {
                store: storage.clone(),
                generation: row.lifecycle_generation,
                namespace: None,
                establishment: Some(Arc::new(attempt)),
                native_scope: None,
            }));
            let mut config =
                super::super::test_helpers::env_test_spawn_config(home.path().to_path_buf());
            config.spec.command = "/bin/sh".into();
            config.generation = lease.epoch();
            config.launch_lease = Some(lease.clone());
            let cancellation = lease.cancellation().clone();
            let at_cut = pending.clone();
            let id = row.id.clone();
            BEFORE_BIRTH.with(|slot| {
                *slot.borrow_mut() = Some((
                    id.clone(),
                    Box::new(move || {
                        assert_eq!(initial_launch::pending(&id).unwrap(), at_cut);
                        if cancel {
                            cancellation.cancel();
                        }
                    }),
                ));
            });
            let _observer = BirthObserver;
            let socket = home.path().join("explicit-runner.sock");
            let launched = birth
                .scope(TEST_RUNNER.scope(
                    TestRunner::Executable("/bin/echo".into()),
                    spawn_runner_detached(&config, &socket, row.id.clone(), None),
                ))
                .await;
            if cancel {
                assert!(matches!(
                    launched, Err(AcpError::RunnerBirthAdmission(error))
                        if matches!(*error, SupervisorError::SpawnCancelled(_))
                ));
                assert!(lease.spawned_runner().is_none());
                assert_eq!(initial_launch::pending(&row.id).unwrap(), pending);
            } else {
                let (owner, _, mut exit, proof) = launched.unwrap();
                assert_eq!(lease.spawned_runner(), Some(owner));
                assert!(proof.is_some_and(|proof| proof.owner == owner && proof.approval.is_none()));
                assert_eq!(initial_launch::pending(&row.id).unwrap(), None);
                assert!(lease.attest_runner().await);
                let exited = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    exit.wait_for(Option::is_some),
                )
                .await
                .expect("test runner was reaped")
                .unwrap();
                assert!(exited.is_some());
            }
        }
    }

    /// Minted MCP credentials reach a host agent through the owner-only carrier, after the
    /// configured environment, and never through the carrier of a sandboxed one.
    #[test]
    fn carrier_holds_mcp_credentials_for_host_agents_only() {
        let cwd = tempfile::tempdir().unwrap();
        let mut config =
            super::super::test_helpers::env_test_spawn_config(cwd.path().to_path_buf());
        config.host_environment = vec![("HOOK_VALUE".into(), "kept".into())];
        config.mcp_credentials = vec![(
            "AOE_PLUGIN_MCP_CRED_01".to_string(),
            "fake-credential".to_string(),
        )]
        .into();
        assert_eq!(
            carrier_environment(&config, false),
            [
                ("HOOK_VALUE".to_string(), "kept".to_string()),
                (
                    "AOE_PLUGIN_MCP_CRED_01".to_string(),
                    "fake-credential".to_string()
                ),
            ]
        );
        assert_eq!(
            carrier_environment(&config, true),
            [("HOOK_VALUE".to_string(), "kept".to_string())]
        );
    }

    use crate::session::test_support::EnvGuard;
    use std::ffi::OsString;

    const XDG: &str = "XDG_RUNTIME_DIR";
    const BUS: &str = "DBUS_SESSION_BUS_ADDRESS";

    #[test]
    fn proxy_launch_config_locates_the_session() {
        let root = std::path::Path::new("/store");
        let mut config = crate::acp::acp_client::test_helpers::env_test_spawn_config("/w".into());
        assert_eq!(
            proxy_launch_config_json(&config, "sess-1", root),
            serde_json::json!({
                "version": 1,
                "session_id": "sess-1",
                "container_id": null,
                "store_root": "/store",
            })
        );

        config.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: Some("abc123".into()),
            image: "alpine:latest".into(),
            container_name: "c".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        assert_eq!(
            proxy_launch_config_json(&config, "sess-1", root)["container_id"],
            "abc123"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_proxy_whose_plugin_is_not_approved_as_it_is_on_disk_is_not_launched() {
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let home = crate::session::test_support::isolate_app_dir();
        let mut config =
            super::super::test_helpers::env_test_spawn_config(home.path().to_path_buf());
        config.spec.command = env_bin();
        config.proxy = Some(ProxySpec {
            plugin_id: "acme.gone".into(),
            command: "/bin/false".into(),
            args: Vec::new(),
            failure_policy: super::super::ProxyFailurePolicy::Refuse,
            display_name: "Gone".into(),
            compat: Default::default(),
            adapter: None,
            bundled: None,
        });
        let socket = home.path().join("runner.sock");
        let error = spawn_runner_detached(&config, &socket, "proxy-check".into(), None)
            .await
            .err()
            .unwrap();
        assert!(
            error.to_string().contains("not approved as it is on disk"),
            "{error}"
        );
    }

    fn env_bin() -> String {
        which::which("env")
            .expect("env on PATH")
            .to_string_lossy()
            .into_owned()
    }

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    /// Runs the wrapped command with `env` standing in for `systemd-run` and
    /// injecting `INVOCATION_ID` like it: the innermost `env` must see exactly
    /// the original, cleared environment.
    #[tokio::test]
    async fn wrapped_agent_sees_exactly_its_original_env() {
        let env = env_bin();
        let fake_systemd_run = ScopePrefix {
            argv: vec![env.clone(), "INVOCATION_ID=injected".to_string()],
            env_bin: env.clone(),
        };
        for own in [None, Some("own")] {
            let mut original = tokio::process::Command::new(&env);
            original.env_clear().env("A", "1");
            if let Some(own) = own {
                original.env("INVOCATION_ID", own);
            }
            let mut wrapped = {
                let _guard = EnvGuard::set(&[(XDG, "/run/user/example"), (BUS, "unix:path=/x")]);
                wrap_in_scope(original, &fake_systemd_run)
            };
            let out = wrapped.output().await.expect("run wrapped env");
            assert!(out.status.success(), "{out:?}");
            let mut seen: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(String::from)
                .collect();
            seen.sort();
            let mut want = vec!["A=1".to_string()];
            want.extend(own.map(|v| format!("INVOCATION_ID={v}")));
            assert_eq!(seen, want, "own INVOCATION_ID {own:?}");
        }
    }

    /// The daemon's and frontend's container clients both read the env-file
    /// on fd 9. `<&9` shares one offset across them, as Darwin `/dev/fd` does.
    #[test]
    fn prime_frontend_rereads_the_env_file_after_the_daemon() {
        use crate::session::environment::shell_escape;
        use std::os::unix::fs::PermissionsExt as _;
        const CHILD: &str = "AOE_PRIME_REWIND_TEST_CHILD";
        const TEST: &str =
            "acp::acp_client::runner::tests::prime_frontend_rereads_the_env_file_after_the_daemon";
        if std::env::var_os(CHILD).is_none() {
            let file = crate::containers::container_interface::TargetEnvFile::create(&[(
                "SECRET".into(),
                "value".into(),
            )])
            .unwrap()
            .unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1");
            file.attach(&mut child).unwrap();
            let output =
                crate::process::run_with_timeout(&mut child, std::time::Duration::from_secs(30))
                    .unwrap()
                    .expect("Prime child must finish");
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(root.path());
        let seen = |reader: &str| root.path().join(reader).to_string_lossy().into_owned();
        let read_fd = |reader: &str| {
            let path = shell_escape(&seen(reader));
            format!("cat <&9 > {path}.part && mv {path}.part {path}")
        };
        let program = root.path().join("native");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\ncase $1 in\nlist) [ -f {} ];;\nshutdown) printf '%s' '{{\"failed\":[]}}';;\nesac\n",
                shell_escape(&seen("daemon"))
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let runtime =
            crate::process::prime::PrimeRuntime::new(program, root.path().into(), None).unwrap();
        let encoded = serde_json::to_string(&runtime).unwrap();
        let original = os(&["__acp-runner", "--", "sh", "-c", &read_fd("frontend")]);
        let args = prime_runner_args(
            &original,
            &encoded,
            std::path::Path::new("aoe"),
            &runtime.socket(),
            true,
        )
        .unwrap();
        let start = args.iter().position(|arg| arg == "__prime-agent").unwrap();
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            args: crate::process::prime::PrimeRunnerArgs,
        }
        let mut prime = <Cli as clap::Parser>::try_parse_from(&args[start..])
            .unwrap()
            .args;
        prime.daemon_command = Some(format!("{}; exec sleep 30", read_fd("daemon")));
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(crate::process::prime::run(prime))
            .unwrap();
        for reader in ["daemon", "frontend"] {
            assert_eq!(
                std::fs::read_to_string(seen(reader)).unwrap(),
                "SECRET=value\n",
                "{reader}"
            );
        }
    }

    /// #4576: the refusal leaves no Worker record, socket or log behind.
    #[tokio::test]
    #[serial_test::serial]
    async fn spawn_refuses_an_unresolved_adapter_before_starting_a_worker() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let cwd = tempfile::tempdir().unwrap();
        let session = format!("aoe-test-missing-adapter-{}", std::process::id());
        let socket = crate::process::worker_registry::socket_path_for(&session).unwrap();
        let mut config =
            super::super::test_helpers::env_test_spawn_config(cwd.path().to_path_buf());
        config.spec.command = format!("aoe-test-no-such-adapter-{}", std::process::id());
        config.socket_path = Some(socket.clone());

        let err = match spawn_runner_detached(&config, &socket, session.clone(), None).await {
            Err(error) => error,
            Ok(_) => panic!("spawn must fail"),
        };
        assert!(
            matches!(&err, AcpError::Spawn(msg) if msg.contains("not found on the daemon's PATH")),
            "{err:?}"
        );
        for path in [
            socket.clone(),
            crate::process::worker::control_socket_sibling(&socket),
            crate::process::worker_registry::log_path_for(&session).unwrap(),
            crate::process::worker_registry::record_path(&session).unwrap(),
        ] {
            assert!(!path.exists(), "left behind: {}", path.display());
        }
    }
}
