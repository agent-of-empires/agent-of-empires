//! `SpawnConfig` and agent subprocess spawning, including the environment
//! filter that decides which host variables the agent sees.

use crate::acp::agent_compat::{DeclaredCompat, ProxyCompat};
use crate::acp::agent_registry::AgentSpec;
use crate::session::SandboxInfo;
use agent_client_protocol::v1::schema::McpServer;
use std::path::PathBuf;
use std::process::Stdio;
use tracing::{debug, info, warn};

use super::errors::AcpError;
use super::resolve_command::{resolve_agent_command, Unresolved};

/// What to do when a launched proxy fails before a valid hello.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyFailurePolicy {
    Refuse,
    NeutralBoot,
}

/// A plugin-supplied process that sits between the runner and the adapter.
/// The runner launches `command args... <adapter argv>`; `SpawnConfig::spec`
/// stays the adapter.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProxySpec {
    pub plugin_id: String,
    pub command: String,
    pub args: Vec<String>,
    pub failure_policy: ProxyFailurePolicy,
    pub display_name: String,
    pub compat: ProxyCompat,
    /// Holds the adapter behind the proxy to its plugin's declared compat in place of the
    /// `ExpectedAgent` policy; `None` keeps that policy.
    #[serde(default)]
    pub adapter: Option<DeclaredCompat>,
}

#[derive(Debug, Clone)]
pub struct SpawnConfig {
    /// Registry key of the resolved ACP backend; selects the `AgentProfile`.
    pub agent_key: String,
    /// The session's logical tool, fixed for its lifetime even when
    /// `agent_key` differs (override, `switch-agent`). Feeds `AOE_TOOL` for
    /// `host_hooks.before_session`.
    pub tool: String,
    pub spec: AgentSpec,
    pub cwd: PathBuf,
    /// Where repo config is re-read on respawn; see `SpawnRequest::config_path`.
    pub config_path: PathBuf,
    pub additional_dirs: Vec<PathBuf>,
    /// Request-sourced provider env, filtered by `provider_env_denyreason`.
    pub provider_env: Vec<(String, String)>,
    /// Trusted operator `environment` entries, empty for sandboxed agents.
    /// Wins over `provider_env` on a shared key.
    pub host_environment: Vec<(String, String)>,
    /// Applied through the `thought_level` option on every establish path so
    /// a pinned effort survives respawns.
    pub default_effort: Option<String>,
    /// The effort was set per session, not inherited from the model's profile
    /// default, so a model change must not re-resolve it.
    pub default_effort_explicit: bool,
    /// `Instance.acp_model_config`, re-asserted through `model_config` options
    /// after the model and effort on every establish.
    pub default_model_config: std::collections::BTreeMap<String, String>,
    /// Applied strictly through a `category:"mode"` option on fresh sessions.
    pub default_mode: Option<String>,
    /// `Instance.agent_model`, re-asserted through a `category:"model"` option
    /// after every establish and reset, for adapters that ignore
    /// `AOE_AGENT_MODEL`. Skipped when already current.
    pub default_model: Option<String>,
    /// Runner socket; `None` spawns the agent over in-proc stdio.
    pub socket_path: Option<PathBuf>,
    /// Loaded via `session/load` when the agent supports it.
    pub stored_acp_session_id: Option<String>,
    /// Parent id for a structured `session/fork` (`Instance.fork_pending`).
    pub fork_from: Option<String>,
    pub sandbox_info: Option<SandboxInfo>,
    /// Selects the workspace mount layout when re-resolving MCP servers on respawn.
    pub workspace_info: Option<crate::session::WorkspaceInfo>,
    /// Resolves profile-level `sandbox.environment` and settings.
    pub source_profile: Option<String>,
    /// From `<app_dir>/mcp.json`; gated against agent capabilities later.
    pub mcp_servers: Vec<McpServer>,
    /// Seed an empty event store from the load replay instead of suppressing
    /// it (first spawn of an imported session, #2276).
    pub seed_history_replay: bool,
    /// A conversation existed before this launch, so replacing it must be announced.
    pub prior_conversation: bool,
    /// Exported as `AOE_ARTIFACT_DIR` to host agents (#2587).
    pub artifact_dir: Option<PathBuf>,
    /// `(wrapper, base)` when an `agent_detect_as` wrapper runs its base
    /// adapter instead (#3422).
    pub wrapper_substitution: Option<(String, String)>,
    /// Lifecycle epoch stamped on the runner's registry record.
    pub generation: u64,
    /// Producer cancellation and pre-publication runner identity for the admitted epoch.
    pub launch_lease: Option<crate::acp::runner_lifecycle::Lease>,
    pub claude_store_pin: Option<crate::session::capture::ClaudeStorePin>,
    /// Trusted environment before the current hook overlay or Claude routing.
    pub base_host_environment: Vec<(String, String)>,
    /// Claude routing flags for the session's provider pick, from
    /// `session::environment::provider_override_env`. Its own field
    /// rather than an entry in `provider_env` or `host_environment`: it has to
    /// outrank both, and a respawn that re-derives `host_environment` from
    /// `base_host_environment` must not drop it.
    pub provider_routing: Vec<(String, String)>,
    /// `(variable, credential)` pairs the agent's MCP entries reference as `${variable}`.
    /// Recomputed on every launch, and applied only to the agent process environment, which
    /// other local users cannot read, unlike the command line the entries end up on.
    pub mcp_credentials: crate::acp::mcp_rewrite::McpCredentialEnv,
    /// Runner launches only; the in-proc stdio spawn never uses a proxy.
    pub proxy: Option<ProxySpec>,
    /// The compat the plugin declared for the adapter. It outlives a `NeutralBoot` fallback
    /// that drops `proxy`, so a raw relaunch is still held to the declared floors.
    pub adapter_compat: Option<crate::acp::agent_compat::DeclaredCompat>,
    /// Display name of the proxy a `NeutralBoot` fallback dropped: the adapter
    /// runs raw under the neutral profile.
    pub degraded: Option<String>,
}

impl SpawnConfig {
    pub(crate) fn uses_native_prime(&self) -> bool {
        self.wrapper_substitution
            .as_ref()
            .map(|(_, base)| base.as_str())
            .unwrap_or(&self.agent_key)
            == "prime-agent"
    }
}

/// Request-sourced keys may not redirect infrastructure the operator env
/// controls or hook the dynamic linker. Provider auth keys are allowed.
pub(crate) fn provider_env_denyreason(key: &str) -> Option<&'static str> {
    const INFRA_KEYS: &[&str] = &["PATH", "HOME", "USER", "LANG", "LC_ALL", "TERM"];
    if key.is_empty() {
        Some("empty key")
    } else if key == "AOE_TOKEN" {
        Some("aoe auth token, must not reach the agent")
    } else if key == crate::process::worker_registry::PROXY_LAUNCH_CONFIG_ENV {
        Some("reserved proxy launch carrier")
    } else if INFRA_KEYS.contains(&key) {
        Some("infrastructure key, controlled by operator env")
    } else if key.starts_with("LD_") || key.starts_with("DYLD_") {
        Some("dynamic linker hook, would alter child binary load")
    } else {
        None
    }
}

/// Request-sourced environment cannot redirect a conversation's Claude store.
pub(super) fn request_env_denyreason(key: &str) -> Option<&'static str> {
    provider_env_denyreason(key).or_else(|| {
        (key == "CLAUDE_CONFIG_DIR").then_some("Claude store routing, pinned by the session")
    })
}

/// Trusted operator config may set infrastructure keys (as a terminal pane
/// can); only aoe's token and the daemon to runner carrier are banned. Shared
/// with the runner's spawn so the policies cannot drift.
pub(crate) fn host_environment_denyreason(key: &str) -> Option<&'static str> {
    if !crate::session::environment::is_valid_env_key(key) {
        Some("not a valid environment variable name")
    } else if key == "AOE_TOKEN" {
        Some("aoe auth token, must not reach the agent")
    } else if key == crate::process::runner::ACP_AGENT_ENV {
        Some("reserved structured-worker environment carrier")
    } else if key == crate::process::worker_registry::PROXY_LAUNCH_CONFIG_ENV {
        Some("reserved proxy launch carrier")
    } else {
        None
    }
}

/// Redact unambiguous secret shapes from agent stderr before logging.
pub(super) fn scrub_stderr_secrets(line: &str) -> std::borrow::Cow<'_, str> {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"\b(sk-(?:ant-)?[A-Za-z0-9_\-]{16,}|ghp_[A-Za-z0-9]{16,}|gho_[A-Za-z0-9]{16,}|github_pat_[A-Za-z0-9_]{16,}|AKIA[A-Z0-9]{16}|Bearer\s+[A-Za-z0-9_.\-]{20,})",
        )
        .expect("static secret-scrub regex must compile")
    });
    re.replace_all(line, "<redacted-secret>")
}

/// The inherited host environment (desktop vars etc., #3262), applied first so
/// every later layer wins on a shared key. Sandboxed agents get none.
pub(super) fn inherited_host_env_pairs(config: &SpawnConfig) -> Vec<(String, String)> {
    if config.sandbox_info.is_some() {
        return Vec::new();
    }
    let profile = config.source_profile.as_deref().unwrap_or_default();
    crate::session::environment::inherited_host_env(profile)
}

/// Path-valued allowlist entries: valid on the host, meaningless in a
/// container. A path-valued key added to `env_allowlist_for` belongs here, as does
/// any key a plugin declared `host_only` (`declared`).
pub(super) fn is_host_only_path_env(key: &str, declared: &[String]) -> bool {
    declared.iter().any(|k| k == key)
        || matches!(
            key,
            "CLAUDE_CONFIG_DIR"
                | "CODEX_HOME"
                | "AOE_AGENT_SKILLS_DIR"
                | "GOOGLE_APPLICATION_CREDENTIALS"
                | "AWS_CONFIG_FILE"
                | "AWS_SHARED_CREDENTIALS_FILE"
                | "AWS_WEB_IDENTITY_TOKEN_FILE"
                | "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE"
        )
}

/// The adapter's `env_allowlist` (#3238) resolved against the live env, with
/// denied keys dropped. Shared by all three spawn paths.
pub(super) fn allowlisted_env_pairs(config: &SpawnConfig) -> Vec<(String, String)> {
    allowlisted_env_pairs_for(config.spec.env_allowlist.as_deref())
}

/// [`allowlisted_env_pairs`] for the allowlist of an adapter spec.
pub(super) fn allowlisted_env_pairs_for(allowlist: Option<&[String]>) -> Vec<(String, String)> {
    let Some(allowlist) = allowlist else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    for name in allowlist {
        if let Some(reason) = provider_env_denyreason(name) {
            warn!(target: "acp", key = %name, reason, "ignoring env allowlist entry");
            continue;
        }
        if let Ok(value) = std::env::var(name) {
            pairs.push((name.clone(), value));
        }
    }
    pairs
}

/// AoE's own adapter defaults, or a plugin's declared ones, applied below every explicit
/// env layer so a user-set value always wins.
pub(super) fn adapter_default_env_pairs(spec: &AgentSpec) -> Vec<(String, String)> {
    if let Some(env) = &spec.plugin_env {
        return env
            .defaults
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
    }
    crate::acp::agent_compat::ExpectedAgent::from_command(&spec.command)
        .default_env()
        .iter()
        .map(|&(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// Key names applied per layer, for the spawn log. Values are never logged.
#[derive(Debug, Default)]
pub(super) struct EnvKeys {
    inherited: Vec<String>,
    forwarded: Vec<String>,
    provider: Vec<String>,
    host: Vec<String>,
}

/// The env layers both spawn paths share, in precedence order, lowest first.
/// `extra_path_dirs` are prepended to PATH so the adapter's own `node` lookups
/// match its install. Neither `env_clear` nor the layers unique to one path
/// (the stdio `host_environment`, the runner's own PATH chain) belong here.
pub(super) fn apply_env_filter(
    cmd: &mut std::process::Command,
    config: &SpawnConfig,
    extra_path_dirs: &[PathBuf],
) -> EnvKeys {
    let mut keys = EnvKeys::default();
    for (key, value) in adapter_default_env_pairs(&config.spec) {
        cmd.env(&key, value);
        keys.forwarded.push(key);
    }
    for (key, value) in inherited_host_env_pairs(config) {
        cmd.env(&key, value);
        keys.inherited.push(key);
    }
    for &name in crate::session::environment::HOST_BASE_ENV_KEYS {
        let Ok(mut value) = std::env::var(name) else {
            continue;
        };
        if name == "PATH" && !extra_path_dirs.is_empty() {
            value = prepend_path_dirs(std::ffi::OsStr::new(&value), extra_path_dirs)
                .to_string_lossy()
                .into_owned();
        }
        cmd.env(name, value);
        keys.forwarded.push(name.to_string());
    }
    for (key, value) in allowlisted_env_pairs(config) {
        cmd.env(&key, value);
        keys.forwarded.push(key);
    }
    for (key, value) in &config.provider_env {
        if let Some(reason) = request_env_denyreason(key) {
            warn!(target: "acp", key = %key, reason, "rejecting provider_env override of protected key");
            continue;
        }
        cmd.env(key, value);
        keys.provider.push(key.clone());
    }

    keys
}

/// Applies the pin after ambient, inherited, allowlist, and provider layers.
pub(super) fn apply_claude_store_route(cmd: &mut std::process::Command, config: &SpawnConfig) {
    let Some(pin) = config.claude_store_pin.as_ref() else {
        return;
    };
    let home = config
        .host_environment
        .iter()
        .rev()
        .find(|(key, value)| key == "HOME" && !value.is_empty())
        .map(|(_, value)| value.clone())
        .or_else(|| effective_env_value(cmd, "HOME").filter(|value| !value.is_empty()))
        .or_else(|| std::env::var("HOME").ok().filter(|value| !value.is_empty()))
        .map(PathBuf::from);
    let should_export = crate::session::capture::exports_claude_store(pin, home.as_deref());
    if should_export {
        cmd.env("CLAUDE_CONFIG_DIR", &pin.store);
    } else {
        cmd.env_remove("CLAUDE_CONFIG_DIR");
    }
}

fn effective_env_value(cmd: &std::process::Command, key: &str) -> Option<String> {
    let mut result = None;
    for (name, value) in cmd.get_envs() {
        if name == key {
            result = value.and_then(|value| value.to_str().map(str::to_owned));
        }
    }
    result
}

/// `dirs` first, then `path`, dropping any already present.
/// `dirs` first, moved ahead of any later copy, so they win the lookup.
pub(super) fn prepend_path_dirs(path: &std::ffi::OsStr, dirs: &[PathBuf]) -> std::ffi::OsString {
    let mut chain: Vec<PathBuf> = Vec::new();
    for dir in dirs.iter().cloned().chain(std::env::split_paths(path)) {
        if !chain.contains(&dir) {
            chain.push(dir);
        }
    }
    std::env::join_paths(&chain).unwrap_or_else(|_| path.to_os_string())
}

/// Prepend `dirs` to each configured `PATH`, which replaces the Daemon's in the child.
pub(super) fn prepend_to_configured_path(environment: &mut [(String, String)], dirs: &[PathBuf]) {
    if dirs.is_empty() {
        return;
    }
    for (_, value) in environment.iter_mut().filter(|(key, _)| key == "PATH") {
        *value = prepend_path_dirs(std::ffi::OsStr::new(value.as_str()), dirs)
            .to_string_lossy()
            .into_owned();
    }
}

fn apply_stdio_env(
    cmd: &mut tokio::process::Command,
    config: &SpawnConfig,
    extra_path_dirs: &[PathBuf],
) -> EnvKeys {
    cmd.env_clear();
    let mut keys = apply_env_filter(cmd.as_std_mut(), config, extra_path_dirs);
    // Last, so trusted operator config outranks request-sourced env, and the
    // session's provider pick outranks even that. The runner path carries both
    // on `ACP_AGENT_ENV` instead. The minted MCP credentials come after all of them.
    for (key, value) in config
        .host_environment
        .iter()
        .chain(&config.provider_routing)
        .chain(&config.mcp_credentials)
    {
        if let Some(reason) = host_environment_denyreason(key) {
            warn!(target: "acp", key = %key, reason, "rejecting configured host environment key");
            continue;
        }
        let mut pair = [(key.clone(), value.clone())];
        prepend_to_configured_path(&mut pair, extra_path_dirs);
        cmd.env(key, &pair[0].1);
        keys.host.push(key.clone());
    }
    apply_claude_store_route(cmd.as_std_mut(), config);
    if let Some(socket_path) = &config.socket_path {
        cmd.env("AOE_ACP_SOCKET", socket_path);
    }
    keys
}

pub(super) fn native_store_snapshot(
    config: &SpawnConfig,
    command: &std::process::Command,
    overrides: &[(String, String)],
) -> Option<crate::session::ExecutionBinding> {
    if config.sandbox_info.is_some()
        || !matches!(config.agent_key.as_str(), "claude" | "claude-code")
    {
        return None;
    }
    let value = |name: &str| {
        overrides
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| effective_env_value(command, name))
            .filter(|value| !value.is_empty())
    };
    let cwd = crate::session::capture::canonicalize_allowing_missing_leaf(&config.cwd)?;
    let exported = value("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    let home = value("HOME").map(PathBuf::from);
    let root = exported
        .clone()
        .or_else(|| home.as_ref().map(|home| home.join(".claude")))?;
    let root = if root.is_absolute() {
        root
    } else {
        cwd.join(root)
    };
    let store = crate::session::capture::canonicalize_allowing_missing_leaf(&root)?;
    let exported_default_store = Some(
        exported.is_some()
            && home
                .as_ref()
                .is_some_and(|home| crate::session::capture::is_default_claude_store(&store, home)),
    );
    Some(crate::session::ExecutionBinding {
        agent: "claude".into(),
        stores: vec![store],
        configuration: Vec::new(),
        cwd,
        cwd_filesystem: "host".into(),
        filesystem: "host".into(),
        exported_default_store,
    })
}

pub(super) fn prime_runtime_for_spawn(
    config: &SpawnConfig,
    program: &str,
    command: &std::process::Command,
    overrides: &[(String, String)],
    sandbox_argv: Option<&super::session_sandbox::SandboxArgv>,
) -> Result<Option<crate::process::prime::PrimeRuntime>, AcpError> {
    if !config.uses_native_prime() {
        return Ok(None);
    }
    if let (Some(sandbox), Some(argv)) = (&config.sandbox_info, sandbox_argv) {
        let id = sandbox.container_id.as_ref().ok_or_else(|| {
            AcpError::Spawn("Prime requires a pinned sandbox container ID".into())
        })?;
        let script = format!(
            r#"printf '%s\n' "${{PRIME_AGENT_CODING_AGENT_DIR:-$HOME/.prime/agent}}"; command -v {}"#,
            crate::session::environment::shell_escape(&config.spec.command)
        );
        let transport = crate::containers::RuntimeExecutionSnapshot::capture(
            &crate::containers::get_container_runtime(),
        )
        .map_err(|e| AcpError::Spawn(e.to_string()))?;
        let mut probe = transport.command(&[]);
        probe
            .args(&argv.docker_args[..argv.exec_prefix_len])
            .args(["sh", "-c", &script])
            .envs(argv.inherit_env.iter().map(|(key, value)| (key, value)));
        if let Some(file) = &argv.target_env {
            file.attach(&mut probe)
                .map_err(|e| AcpError::Spawn(e.to_string()))?;
        }
        let bytes = crate::session::capture::run_with_timeout_limit(
            probe,
            std::time::Duration::from_secs(5),
            "Prime sandbox route",
            8192,
        )
        .map_err(|e| AcpError::Spawn(e.to_string()))?;
        let output = String::from_utf8(bytes).map_err(|e| AcpError::Spawn(e.to_string()))?;
        let mut lines = output.lines();
        let root = lines
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AcpError::Spawn("Prime sandbox agent-dir missing".into()))?;
        let native_program = lines
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AcpError::Spawn("Prime sandbox binary missing".into()))?;
        let cwd = sandbox
            .container_workdir
            .clone()
            .ok_or_else(|| AcpError::Spawn("Prime sandbox workdir is not pinned".into()))?;
        return Ok(Some(
            crate::process::prime::PrimeRuntime::new(
                native_program.into(),
                root.into(),
                Some(crate::process::prime::PrimeContainer {
                    transport,
                    id: id.clone(),
                    cwd: cwd.into(),
                }),
            )
            .map_err(|error| AcpError::Spawn(error.to_string()))?,
        ));
    }
    let env = |key: &str| {
        overrides
            .iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
            .or_else(|| effective_env_value(command, key))
    };
    let root = env("PRIME_AGENT_CODING_AGENT_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env("HOME")
                .filter(|s| !s.is_empty())
                .map(|home| PathBuf::from(home).join(".prime/agent"))
        })
        .ok_or_else(|| {
            AcpError::Spawn("Prime agent-dir and HOME missing from launch environment".into())
        })?;
    let root = if root.is_absolute() {
        root
    } else {
        config.cwd.join(root)
    };
    Ok(Some(
        crate::process::prime::PrimeRuntime::new(program.into(), root, None)
            .map_err(|error| AcpError::Spawn(error.to_string()))?,
    ))
}

pub(super) fn spawn_subprocess(
    config: &SpawnConfig,
) -> Result<
    (
        tokio::process::Child,
        Option<crate::session::ExecutionBinding>,
        Option<crate::process::prime::PrimeCleanupGuard>,
        Option<std::fs::File>,
    ),
    AcpError,
> {
    // The daemon's PATH is frozen at launch, so resolve against known
    // node-manager dirs too (#1048).
    let app_dir = crate::session::get_app_dir().ok();
    let resolved = resolve_agent_command(&config.spec.command, app_dir.as_deref());
    let (spawn_command, extra_path_dirs) = match &resolved {
        Ok(r) => (
            r.path.to_string_lossy().into_owned(),
            r.prepend_paths.clone(),
        ),
        Err(Unresolved::NotBare) => (config.spec.command.clone(), Vec::new()),
        // A pinned adapter runs only from aoe's copy, never a same-named one on PATH.
        Err(reason @ (Unresolved::NotInstalled | Unresolved::NodeTooOld)) => {
            return Err(AcpError::unresolved_adapter_spawn_error(
                &std::io::Error::from(std::io::ErrorKind::NotFound),
                config,
                reason,
            ));
        }
        Err(error) => {
            debug!(
                target: "acp.protocol.spawn",
                command = %config.spec.command,
                ?error,
                "could not resolve command via node-manager dirs; using bare command"
            );
            (config.spec.command.clone(), Vec::new())
        }
    };

    // Keeps another aoe sharing the app dir from removing this version while it runs.
    let adapter_lease = match &app_dir {
        Some(dir) => crate::acp::adapters::hold_version_lease(
            dir,
            &std::iter::once(spawn_command.clone())
                .chain(config.spec.args.iter().cloned())
                .collect::<Vec<_>>(),
        )
        .map_err(|e| AcpError::Spawn(format!("lease the adapter version: {e}")))?,
        None => None,
    };

    let mut cmd = tokio::process::Command::new(&spawn_command);
    cmd.args(&config.spec.args)
        .current_dir(&config.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let keys = apply_stdio_env(&mut cmd, config, &extra_path_dirs);

    info!(
        target: "acp.protocol.spawn",
        command = %config.spec.command,
        resolved = %spawn_command,
        args = ?config.spec.args,
        cwd = %config.cwd.display(),
        transport = if config.socket_path.is_some() { "socket" } else { "stdio" },
        socket = ?config.socket_path,
        env_forwarded = ?keys.forwarded,
        env_inherited = ?keys.inherited,
        provider_env = ?keys.provider,
        host_environment = ?keys.host,
        "spawning ACP agent subprocess"
    );

    let native_store = native_store_snapshot(config, cmd.as_std(), &[]);
    let prime_runtime = prime_runtime_for_spawn(config, &spawn_command, cmd.as_std(), &[], None)?;
    if let Some(runtime) = &prime_runtime {
        let environment: Vec<_> = cmd
            .as_std()
            .get_envs()
            .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value.to_owned())))
            .collect();
        let mut owned = tokio::process::Command::new(
            std::env::current_exe().map_err(|e| AcpError::Spawn(e.to_string()))?,
        );
        owned
            .arg("__prime-agent")
            .arg("--runtime")
            .arg(serde_json::to_string(runtime).map_err(|e| AcpError::Spawn(e.to_string()))?)
            .arg("--")
            .arg(&spawn_command)
            .args(&config.spec.args)
            .arg("--daemon-socket")
            .arg(runtime.socket())
            .current_dir(&config.cwd)
            .env_clear()
            .envs(environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd = owned;
    }
    let mut child = cmd.spawn().map_err(|e| {
        warn!(
            target: "acp.protocol.spawn",
            command = %config.spec.command,
            resolved = %spawn_command,
            "spawn failed: {e}"
        );
        // ENOENT is ambiguous: a missing cwd must classify as
        // ProjectPathMissing (#1089) before the unresolved-binary hint (#1048).
        match &resolved {
            Err(reason) if e.kind() == std::io::ErrorKind::NotFound && config.cwd.exists() => {
                AcpError::unresolved_adapter_spawn_error(&e, config, reason)
            }
            _ => AcpError::classify_spawn_error(e, &config.cwd, &spawn_command),
        }
    })?;

    let pid = child.id();
    info!(
        target: "acp.protocol.spawn",
        command = %config.spec.command,
        pid = ?pid,
        "ACP agent subprocess started"
    );
    match child.stderr.take() {
        Some(stderr) => drain_stderr(stderr, config.spec.command.clone(), pid),
        None => warn!(
            target: "acp.protocol.spawn",
            command = %config.spec.command,
            pid = ?pid,
            "child has no stderr handle; agent crashes will be silent"
        ),
    }
    Ok((
        child,
        native_store,
        prime_runtime.map(|runtime| crate::process::prime::PrimeCleanupGuard(Some(runtime), None)),
        adapter_lease,
    ))
}

/// An in-process adapter's version lease, released only once the adapter has exited:
/// dropping it kills the child and lets the lease go after the child is reaped.
pub(super) struct AdapterLease {
    lease: Option<std::fs::File>,
    child: std::sync::Arc<tokio::sync::Mutex<tokio::process::Child>>,
}

impl AdapterLease {
    pub(super) fn hold(
        lease: Option<std::fs::File>,
        child: &std::sync::Arc<tokio::sync::Mutex<tokio::process::Child>>,
    ) -> Option<Self> {
        Some(Self {
            lease: Some(lease?),
            child: child.clone(),
        })
    }
}

impl Drop for AdapterLease {
    fn drop(&mut self) {
        let Some(lease) = self.lease.take() else {
            return;
        };
        let child = self.child.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    let _ = child.lock().await.kill().await;
                    drop(lease);
                });
            }
            Err(_) => {
                if let Ok(mut child) = child.try_lock() {
                    let _ = child.start_kill();
                }
                drop(lease);
            }
        }
    }
}

/// An undrained stderr pipe fills and blocks the agent, which looks like a
/// wedged handshake.
fn drain_stderr(stderr: tokio::process::ChildStderr, command: String, pid: Option<u32>) {
    tokio::spawn(async move {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut reader = BufReader::new(stderr).lines();
        loop {
            match reader.next_line().await {
                Ok(Some(line)) => debug!(
                    target: "acp.protocol.stderr",
                    command = %command,
                    pid = ?pid,
                    "{}",
                    scrub_stderr_secrets(&line),
                ),
                Ok(None) => {
                    debug!(target: "acp.protocol.stderr", command = %command, pid = ?pid, "stderr EOF");
                    break;
                }
                Err(e) => {
                    warn!(target: "acp.protocol.stderr", command = %command, pid = ?pid, "stderr read error: {e}");
                    break;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::acp_client::test_helpers::{env_test_spawn_config, reset_fake_spawn_config};
    use crate::acp::acp_client::AcpClient;
    use crate::acp::state::{AcpSessionId, Event};
    use std::collections::HashMap;

    fn applied_env(config: &SpawnConfig) -> HashMap<String, String> {
        let mut cmd = std::process::Command::new("/bin/true");
        cmd.env_clear();
        apply_env_filter(&mut cmd, config, &[]);
        apply_claude_store_route(&mut cmd, config);
        cmd.get_envs()
            .filter_map(|(k, v)| {
                Some((
                    k.to_string_lossy().into_owned(),
                    v?.to_string_lossy().into_owned(),
                ))
            })
            .collect()
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn spawn_classifies_missing_binary_and_missing_cwd() {
        let mut config = env_test_spawn_config(std::env::temp_dir());
        config.spec.command = "/nonexistent/agent/binary/aoe-test".into();
        let result = AcpClient::spawn(config, AcpSessionId("s-1".into())).await;
        assert!(matches!(result, Err(AcpError::Spawn(_))));

        // A bare adapter missing from a configured PATH names that PATH.
        let empty = tempfile::tempdir().unwrap();
        let mut config = env_test_spawn_config(std::env::temp_dir());
        config.spec.command = format!("aoe-test-no-such-adapter-{}", std::process::id());
        config.base_host_environment = vec![("PATH".into(), empty.path().display().to_string())];
        config.host_environment = config.base_host_environment.clone();
        match AcpClient::spawn(config, AcpSessionId("s-1".into())).await {
            Err(AcpError::Spawn(msg)) => {
                assert!(
                    msg.contains("the PATH `environment` sets for the agent"),
                    "{msg}"
                );
                assert!(!msg.contains("restart `aoe serve`"), "{msg}");
            }
            Err(other) => panic!("expected a missing-adapter error, got {other:?}"),
            Ok(_) => panic!("expected a missing-adapter error, got Ok"),
        }

        // #1089: a renamed project path is typed, not a bare ENOENT.
        let missing =
            std::env::temp_dir().join(format!("aoe-test-missing-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing);
        let mut config = env_test_spawn_config(missing.clone());
        config.spec.command = "/bin/true".into();
        match AcpClient::spawn(config, AcpSessionId("s-1".into())).await {
            Err(AcpError::ProjectPathMissing { path }) => assert_eq!(path, missing),
            Err(other) => panic!("expected ProjectPathMissing, got {other:?}"),
            Ok(_) => panic!("expected ProjectPathMissing, got Ok"),
        }
    }

    #[test]
    fn env_deny_policies() {
        for (key, provider_denied, host_denied) in [
            ("AOE_TOKEN", true, true),
            ("PATH", true, false),
            ("HOME", true, false),
            ("LD_PRELOAD", true, false),
            ("LD_LIBRARY_PATH", true, false),
            ("DYLD_INSERT_LIBRARIES", true, false),
            ("", true, true),
            ("ANTHROPIC_API_KEY", false, false),
            ("CLAUDE_CODE_OAUTH_TOKEN", false, false),
            ("OPENAI_API_KEY", false, false),
            ("MY_CUSTOM_VAR", false, false),
            ("XDG_CONFIG_HOME", false, false),
            ("CODEX_HOME", false, false),
            ("CLAUDE_CONFIG_DIR", true, false),
            ("1BAD", false, true),
            ("HAS-DASH", false, true),
        ] {
            assert_eq!(
                request_env_denyreason(key).is_some(),
                provider_denied,
                "{key}"
            );
            assert_eq!(
                host_environment_denyreason(key).is_some(),
                host_denied,
                "{key}"
            );
        }
        assert!(host_environment_denyreason(crate::process::runner::ACP_AGENT_ENV).is_some());
        let carrier = crate::process::worker_registry::PROXY_LAUNCH_CONFIG_ENV;
        assert!(host_environment_denyreason(carrier).is_some());
        assert!(request_env_denyreason(carrier).is_some());
    }

    /// #3262: structured-view agents get the desktop env; sandboxed ones
    /// get `sandbox.environment` instead.
    #[test]
    #[serial_test::serial]
    fn apply_env_filter_forwards_desktop_env_to_host_agents_only() {
        let tmp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let desktop = [
            ("DISPLAY", ":99"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus"),
        ];
        let _env = crate::session::test_support::EnvGuard::set(&desktop);
        let mut config = env_test_spawn_config(tmp.path().to_path_buf());
        let applied = applied_env(&config);
        for (key, expected) in desktop {
            assert_eq!(
                applied.get(key).map(String::as_str),
                Some(expected),
                "{key}"
            );
        }
        config.sandbox_info = Some(SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "alpine:latest".into(),
            container_name: "aoe-sandbox-envtest".into(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        assert!(inherited_host_env_pairs(&config).is_empty());
    }

    /// The resolved Node and adapter dirs lead a configured PATH too, ahead of a later copy.
    #[test]
    fn stdio_env_keeps_the_resolved_dirs_first_on_a_configured_path() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = env_test_spawn_config(tmp.path().to_path_buf());
        config.host_environment = vec![("PATH".into(), "/node20/bin:/managed/node/bin".into())];
        let mut cmd = tokio::process::Command::new("/bin/true");
        apply_stdio_env(&mut cmd, &config, &[PathBuf::from("/managed/node/bin")]);
        assert_eq!(
            effective_env_value(cmd.as_std(), "PATH").as_deref(),
            Some("/managed/node/bin:/node20/bin")
        );
    }

    /// The minted MCP credentials land in the in-process agent's environment last.
    #[test]
    fn stdio_env_applies_mcp_credentials_last() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = env_test_spawn_config(tmp.path().to_path_buf());
        config.host_environment = vec![("AOE_PLUGIN_MCP_CRED_01".into(), "operator".into())];
        config.mcp_credentials = vec![(
            "AOE_PLUGIN_MCP_CRED_01".to_string(),
            "fake-credential".to_string(),
        )]
        .into();
        let mut cmd = tokio::process::Command::new("/bin/true");
        apply_stdio_env(&mut cmd, &config, &[]);
        assert_eq!(
            effective_env_value(cmd.as_std(), "AOE_PLUGIN_MCP_CRED_01").as_deref(),
            Some("fake-credential")
        );
    }

    /// #5088: `claude-agent-acp` gets a summarized thinking default, other
    /// adapters do not, and every explicit env layer wins over it.
    #[test]
    #[serial_test::serial]
    fn claude_thinking_default_is_the_lowest_env_layer() {
        const KEY: &str = "CLAUDE_CODE_THINKING_DISPLAY";
        let tmp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let config_path = crate::session::config::config_path().unwrap();
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        let reg = crate::acp::agent_registry::AgentRegistry::with_defaults();
        let stdio_value = |config: &SpawnConfig| {
            let mut cmd = tokio::process::Command::new("/bin/true");
            apply_stdio_env(&mut cmd, config, &[]);
            effective_env_value(cmd.as_std(), KEY)
        };

        let base = || {
            let mut config = env_test_spawn_config(tmp.path().to_path_buf());
            config.spec = reg.get("claude").unwrap().clone();
            config
        };
        let explicit = || vec![(KEY.to_string(), "omitted".to_string())];
        let cases: [(&str, SpawnConfig, Option<&str>); 6] = [
            ("default", base(), Some("summarized")),
            (
                "absolute .exe path",
                SpawnConfig {
                    spec: crate::acp::AgentSpec::from_acp_cmd(
                        "claude",
                        "/opt/bin/claude-agent-acp.exe",
                    )
                    .unwrap(),
                    ..base()
                },
                Some("summarized"),
            ),
            (
                "codex",
                SpawnConfig {
                    spec: reg.get("codex").unwrap().clone(),
                    ..base()
                },
                None,
            ),
            (
                "custom",
                SpawnConfig {
                    spec: crate::acp::AgentSpec::from_acp_cmd("custom", "/bin/true").unwrap(),
                    ..base()
                },
                None,
            ),
            (
                "provider_env",
                SpawnConfig {
                    provider_env: explicit(),
                    ..base()
                },
                Some("omitted"),
            ),
            (
                "environment",
                SpawnConfig {
                    host_environment: explicit(),
                    ..base()
                },
                Some("omitted"),
            ),
        ];
        for (name, config, want) in cases {
            assert_eq!(stdio_value(&config).as_deref(), want, "{name}");
        }

        std::fs::write(&config_path, "[session]\ninherit_host_environment = true\n").unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[(KEY, "omitted")]);
        assert_eq!(
            stdio_value(&base()).as_deref(),
            Some("omitted"),
            "inherited"
        );
    }

    /// #3238: each adapter receives only its own allowlisted credentials, and
    /// the allowlist cannot smuggle denied keys.
    #[test]
    #[serial_test::serial]
    fn apply_env_filter_applies_agent_env_allowlist() {
        let tmp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("ANTHROPIC_API_KEY", "sk-anthropic"),
            ("OPENAI_API_KEY", "sk-openai"),
            ("GOOGLE_GENERATIVE_AI_API_KEY", "ai-google"),
            ("GEMINI_API_KEY", "ai-gemini-cli-key"),
            ("PRIME_API_KEY", "pk-prime"),
            ("AOE_TEST_UNLISTED_SENTINEL", "leak"),
            ("AOE_TOKEN", "daemon-secret"),
            ("LD_PRELOAD", "/tmp/evil.so"),
            ("CLAUDE_CONFIG_DIR", "/operator/claude"),
            ("AOE_AGENT_SKILLS_DIR", "/host/skills"),
        ]);
        let reg = crate::acp::agent_registry::AgentRegistry::with_defaults();
        let mut config = env_test_spawn_config(tmp.path().to_path_buf());
        let denied_allowlist = AgentSpec {
            env_allowlist: Some(vec![
                "OPENAI_API_KEY".into(),
                "AOE_TOKEN".into(),
                "LD_PRELOAD".into(),
            ]),
            ..config.spec.clone()
        };
        let custom = crate::acp::AgentSpec::from_acp_cmd("custom", "/bin/true").unwrap();
        let cases: [(AgentSpec, &[(&str, &str)], &[&str]); 6] = [
            (
                reg.get("claude-code").unwrap().clone(),
                &[("CLAUDE_CONFIG_DIR", "/operator/claude")],
                &["OPENAI_API_KEY"],
            ),
            (
                reg.get("aoe-agent").unwrap().clone(),
                &[
                    ("ANTHROPIC_API_KEY", "sk-anthropic"),
                    ("OPENAI_API_KEY", "sk-openai"),
                    ("GOOGLE_GENERATIVE_AI_API_KEY", "ai-google"),
                    ("AOE_AGENT_SKILLS_DIR", "/host/skills"),
                ],
                &["GEMINI_API_KEY"],
            ),
            (
                reg.get("codex").unwrap().clone(),
                &[("OPENAI_API_KEY", "sk-openai")],
                &["ANTHROPIC_API_KEY"],
            ),
            // #3702
            (
                reg.get("prime-agent").unwrap().clone(),
                &[("PRIME_API_KEY", "pk-prime")],
                &["AOE_TEST_UNLISTED_SENTINEL"],
            ),
            (custom, &[], &["ANTHROPIC_API_KEY", "OPENAI_API_KEY"]),
            (
                denied_allowlist,
                &[("OPENAI_API_KEY", "sk-openai")],
                &["AOE_TOKEN", "LD_PRELOAD"],
            ),
        ];
        for (spec, present, absent) in cases {
            config.spec = spec;
            let applied = applied_env(&config);
            for (key, value) in present {
                assert_eq!(applied.get(*key).map(String::as_str), Some(*value), "{key}");
            }
            for key in absent {
                assert!(!applied.contains_key(*key), "{key} leaked: {applied:#?}");
            }
        }
    }
    /// A plugin row takes its allowlist and defaults from its declaration: a host value
    /// beats a default, a host-only key still applies on the host, and the built-in adapter
    /// defaults are not guessed from the command name.
    #[test]
    #[serial_test::serial]
    fn apply_env_filter_applies_a_plugin_env_declaration() {
        let tmp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("ZZ_TOKEN", "host-token"),
            ("ZZ_HOME", "/host/zz"),
            ("ZZ_UNLISTED", "leak"),
        ]);
        let mut config = env_test_spawn_config(tmp.path().to_path_buf());
        config.spec.command = "claude-agent-acp".into();
        config.spec.env_allowlist = Some(vec!["ZZ_TOKEN".into(), "ZZ_HOME".into()]);
        config.spec.plugin_env = Some(aoe_plugin_api::agent_integration::AcpEnv {
            allowlist: vec!["ZZ_TOKEN".into(), "ZZ_HOME".into()],
            host_only: vec!["ZZ_HOME".into()],
            defaults: [
                ("ZZ_TOKEN".to_string(), "default-token".to_string()),
                ("ZZ_REGION".to_string(), "eu".to_string()),
            ]
            .into(),
        });

        let applied = applied_env(&config);
        let get = |key: &str| applied.get(key).map(String::as_str);
        assert_eq!(get("ZZ_TOKEN"), Some("host-token"));
        assert_eq!(get("ZZ_REGION"), Some("eu"));
        assert_eq!(get("ZZ_HOME"), Some("/host/zz"));
        assert_eq!(get("ZZ_UNLISTED"), None);
        assert_eq!(get("CLAUDE_CODE_THINKING_DISPLAY"), None);
    }

    #[test]
    #[serial_test::serial]
    fn unpinned_claude_allowlist_preserves_an_operator_store() {
        let tmp = tempfile::tempdir().unwrap();
        let _app_dir = crate::session::test_support::isolate_app_dir_at(tmp.path());
        let other = tmp.path().join("other");
        let _env = crate::session::test_support::EnvGuard::set(&[(
            "CLAUDE_CONFIG_DIR",
            other.to_str().unwrap(),
        )]);
        let mut config = env_test_spawn_config(tmp.path().to_path_buf());
        config.spec.env_allowlist = Some(vec!["CLAUDE_CONFIG_DIR".into()]);
        config.claude_store_pin = None;

        assert_eq!(
            applied_env(&config).get("CLAUDE_CONFIG_DIR"),
            Some(&other.display().to_string())
        );
    }

    #[test]
    #[serial_test::serial]
    fn final_claude_route_removes_ambient_allowlist_and_provider_layers() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let default = home.join(".claude");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&default).unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", home.to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", other.to_str().unwrap()),
            ("CLAUDE_CODE_OAUTH_TOKEN", "witness"),
        ]);
        let mut config = env_test_spawn_config(tmp.path().to_path_buf());
        config.spec.env_allowlist = Some(vec![
            "CLAUDE_CONFIG_DIR".into(),
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
        ]);
        config.provider_env = vec![
            ("CLAUDE_CONFIG_DIR".into(), other.display().to_string()),
            ("ANTHROPIC_API_KEY".into(), "request-auth".into()),
        ];
        config.claude_store_pin = Some(crate::session::capture::ClaudeStorePin {
            store: default,
            exported_default_store: Some(false),
        });

        let applied = applied_env(&config);
        assert!(!applied.contains_key("CLAUDE_CONFIG_DIR"));
        assert_eq!(
            applied.get("CLAUDE_CODE_OAUTH_TOKEN").map(String::as_str),
            Some("witness")
        );
        assert_eq!(
            applied.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("request-auth")
        );
    }

    #[test]
    fn native_snapshot_records_the_effective_default_route_marker() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let mut config = env_test_spawn_config(home.clone());
        config.claude_store_pin = Some(crate::session::capture::ClaudeStorePin {
            store: home.join(".claude"),
            exported_default_store: Some(false),
        });
        let command = std::process::Command::new("/bin/true");
        let snapshot = native_store_snapshot(
            &config,
            &command,
            &[("HOME".into(), home.display().to_string())],
        )
        .unwrap();
        assert_eq!(snapshot.exported_default_store, Some(false));

        let snapshot = native_store_snapshot(
            &config,
            &command,
            &[
                ("HOME".into(), home.display().to_string()),
                (
                    "CLAUDE_CONFIG_DIR".into(),
                    home.join(".claude").display().to_string(),
                ),
            ],
        )
        .unwrap();
        assert_eq!(snapshot.exported_default_store, Some(true));

        let custom = home.join("custom");
        let snapshot = native_store_snapshot(
            &config,
            &command,
            &[
                ("HOME".into(), home.display().to_string()),
                ("CLAUDE_CONFIG_DIR".into(), custom.display().to_string()),
            ],
        )
        .unwrap();
        assert_eq!(snapshot.exported_default_store, Some(false));
    }
    #[test]
    fn native_snapshot_uses_the_last_route_after_removal() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let default = home.join(".claude");
        let other = home.join("other");
        let mut config = env_test_spawn_config(home.clone());
        config.claude_store_pin = Some(crate::session::capture::ClaudeStorePin {
            store: default.clone(),
            exported_default_store: Some(false),
        });
        let mut command = std::process::Command::new("/bin/true");
        command.env("CLAUDE_CONFIG_DIR", &other);
        command.env_remove("CLAUDE_CONFIG_DIR");
        let snapshot = native_store_snapshot(
            &config,
            &command,
            &[("HOME".into(), home.display().to_string())],
        )
        .unwrap();
        assert_eq!(snapshot.stores, vec![default]);
        assert_eq!(snapshot.exported_default_store, Some(false));
    }

    #[test]
    fn scrub_stderr_secrets_cases() {
        for input in [
            "auth failed: sk-ant-abcdefghijklmnop1234567890",
            "Bearer abcdefghijklmnop1234567890.signature",
            "GitHub PAT: ghp_abcdefghijklmnop1234567890",
            "legacy fine grained: github_pat_abcdefghijklmnop1234",
            "AWS: AKIAIOSFODNN7EXAMPLE",
        ] {
            assert!(
                scrub_stderr_secrets(input).contains("<redacted-secret>"),
                "{input}"
            );
        }
        for line in [
            "agent connected at /tmp/aoe.sock",
            "session/initialize ok, capabilities: load_session=true",
            "user prompt: please refactor src/main.rs to use anyhow",
            "the variable sk-test is fine",
        ] {
            assert_eq!(scrub_stderr_secrets(line), line);
        }
    }

    /// A stdio agent that answers `initialize` with `load_session`, and `reply`
    /// for its matching method.
    #[cfg(unix)]
    async fn scripted_agent(
        dir: &std::path::Path,
        load_session: bool,
        replies: &[(&str, &str)],
        stored: Option<&str>,
    ) -> AcpClient {
        let mut cases = format!(
            "    *'\"method\":\"initialize\"'*)\n      printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"protocolVersion\":1,\"agentCapabilities\":{{\"loadSession\":{load_session}}}}}}}\\n' \"$id\" ;;\n"
        );
        for (method, body) in replies {
            cases.push_str(&format!(
                "    *'\"method\":\"{method}\"'*)\n      printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,{body}}}\\n' \"$id\" ;;\n"
            ));
        }
        let script = format!(
            "#!/bin/sh\nwhile IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -En 's/.*\"id\":(\"[^\"]*\"|[0-9]+).*/\\1/p')\n  case $line in\n{cases}  esac\ndone\n"
        );
        let path = dir.join("agent.sh");
        std::fs::write(&path, script).unwrap();
        let cwd = dir.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut config = reset_fake_spawn_config(&path, &cwd);
        config.stored_acp_session_id = stored.map(Into::into);
        AcpClient::spawn(config, AcpSessionId("scripted".into()))
            .await
            .expect("spawn fake agent")
    }

    /// A plugin adapter that serves ACP only under its declared arguments, as `grok agent
    /// stdio` does, and reports its version in `_meta` with no `agentInfo`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_plugin_adapter_starts_with_its_declared_arguments() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let script = dir.path().join("zzgrok.sh");
        let adapter = bin.join("zzgrok");
        std::fs::write(
            &script,
            "#!/bin/sh\n[ $# -eq 2 ] && [ \"$1\" = agent ] && [ \"$2\" = stdio ] || exit 64\n\
             while IFS= read -r line; do\n  id=$(printf '%s' \"$line\" | sed -En 's/.*\"id\":(\"[^\"]*\"|[0-9]+).*/\\1/p')\n  \
             case $line in\n    \
             *'\"method\":\"initialize\"'*) printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":1,\"agentCapabilities\":{},\"_meta\":{\"agentVersion\":\"1.0.112\"}}}\\n' \"$id\" ;;\n    \
             *'\"method\":\"session/new\"'*) printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"sessionId\":\"sid-1\"}}\\n' \"$id\" ;;\n  \
             esac\ndone\n",
        )
        .unwrap();
        // `cp` writes the exec'd copy, so no fork here can hold it open (ETXTBSY).
        assert!(std::process::Command::new("cp")
            .arg(&script)
            .arg(&adapter)
            .status()
            .unwrap()
            .success());
        std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755)).unwrap();
        let plugin = dir.path().join("plugin");
        std::fs::create_dir_all(plugin.join("bin")).unwrap();
        std::fs::write(plugin.join("bin/proxy"), "").unwrap();
        let cwd = dir.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let _path = crate::session::test_support::path_prepended(&bin);

        for (adapter_args, starts) in [
            (r#"["agent", "stdio"]"#, true),
            (r#"["agent stdio"]"#, false),
            ("[]", false),
        ] {
            let acp: aoe_plugin_api::agent_integration::AcpDeclaration = toml::from_str(&format!(
                "id = \"zzgrok\"\ndisplay_name = \"Grok\"\nfailure_policy = \"refuse\"\n\
                 adapter_args = {adapter_args}\n\
                 [proxy]\ncommand = \"bin/proxy\"\nprotocol_version = 1\nprimitive_schema_version = 3\n"
            ))
            .unwrap();
            let resolved = crate::acp::resolved_agent::ResolvedAcpAgent::from_plugin(
                "acme.grok",
                Some(&plugin),
                "zzgrok",
                &acp,
                None,
            )
            .unwrap();
            let mut config = reset_fake_spawn_config(&adapter, &cwd);
            config.spec = resolved.spec;
            let client = AcpClient::spawn(config, AcpSessionId("declared-args".into())).await;
            assert_eq!(
                client.is_ok(),
                starts,
                "adapter_args = {adapter_args}: {:?}",
                client.as_ref().err()
            );
            if let Ok(client) = client {
                let _ = client.shutdown().await;
            }
        }
    }

    /// Events until the channel closes, as `kind[:detail]` strings; a startup
    /// error fails the test.
    #[cfg(unix)]
    async fn terminal_events(client: &mut AcpClient) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut kinds = Vec::new();
        while let Some(event) = tokio::time::timeout_at(deadline, client.next_event())
            .await
            .expect("timed out waiting for the connection to end")
        {
            match event {
                Event::SessionContextReset { reason } => kinds.push(format!("reset:{reason}")),
                Event::RateLimit { info } => kinds.push(format!("rate_limit:{}", info.kind)),
                Event::Stopped { reason, .. } => kinds.push(format!("stopped:{reason}")),
                Event::AgentStartupError { message, .. } => {
                    panic!("recoverable failure surfaced a startup error: {message}")
                }
                _ => {}
            }
        }
        kinds
    }

    /// #3560: a prompt rejected because the agent dropped the resumed session
    /// resets context before the connection ends on a soft stop.
    #[cfg(unix)]
    #[tokio::test]
    async fn recoverable_startup_failures_do_not_surface_startup_errors() {
        let _env = crate::session::test_support::EnvGuard::read_lock();
        let dir = tempfile::tempdir().unwrap();
        let mut client = scripted_agent(
            dir.path(),
            true,
            &[
                ("session/load", r#""result":{}"#),
                ("session/new", r#""result":{"sessionId":"sid-1"}"#),
                (
                    "session/prompt",
                    r#""error":{"code":-32602,"message":"Unsupported ACP session"}"#,
                ),
            ],
            Some("sid-stored"),
        )
        .await;
        client.send_prompt("continue", &[]).await.unwrap();
        let kinds = terminal_events(&mut client).await;
        assert_eq!(kinds.len(), 2, "{kinds:?}");
        assert!(
            kinds[0].contains("resumed session no longer available"),
            "{kinds:?}"
        );
        assert_eq!(kinds[1], "stopped:stored_session_rejected");
        let _ = client.shutdown().await;

        // #3514: a limit hit at `session/new` parks the session instead of
        // failing startup and burning the restart budget.
        {
            let dir = tempfile::tempdir().unwrap();
            let mut client = scripted_agent(
                dir.path(),
                false,
                &[(
                    "session/new",
                    r#""error":{"code":-32603,"message":"Internal error","data":{"details":"You have hit your limit","errorKind":"rate_limit"}}"#,
                )],
                None,
            )
            .await;
            let kinds = terminal_events(&mut client).await;
            assert_eq!(kinds, ["rate_limit:rate_limit", "stopped:rate_limited"]);
            let _ = client.shutdown().await;
        }
    }
}
