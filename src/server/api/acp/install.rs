//! Server-run `npm install -g` for a session's ACP adapter (#2109).

use serde::Serialize;

use crate::server::api::{api_error, find_instance};

use super::*;

/// Serializes the Daemon's installs: `install-agent`'s `npm install -g` into one global prefix,
/// and `install_adapter`'s Node download and `npm ci`. Network and npm steps are bounded by
/// `INSTALL_TIMEOUT`, so a stalled registry cannot hold the lock.
static INSTALL_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Per-stream cap on npm output echoed back; lifecycle scripts can be verbose.
const MAX_INSTALL_LOG_BYTES: usize = 64 * 1024;

const INSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

fn truncate_install_log(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    if text.len() <= MAX_INSTALL_LOG_BYTES {
        return text.into_owned();
    }
    let mut cut = MAX_INSTALL_LOG_BYTES;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n... [truncated, output exceeded {MAX_INSTALL_LOG_BYTES} bytes]",
        &text[..cut]
    )
}

/// On `success` the client respawns the session itself via `/acp/spawn`.
#[derive(Serialize)]
pub struct InstallAgentResponse {
    pub session_id: String,
    pub package: String,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// Other sessions parked on the same adapter that were queued to respawn.
    pub recovered_sessions: usize,
}

fn install_timed_out(message: &str) -> Response {
    api_error(StatusCode::GATEWAY_TIMEOUT, "install_timeout", message)
}

/// The refusal for a failed `adapters::install`; a timeout is one the form offers to retry.
fn adapter_install_failure(e: crate::acp::adapters::AdapterError) -> Response {
    match e {
        crate::acp::adapters::AdapterError::NpmTimedOut(limit) => install_timed_out(&format!(
            "`npm ci` did not finish within {}s.",
            limit.as_secs()
        )),
        e => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "install_failed",
            format!("{e}. npm's output is in the aoe log (`aoe logs`)."),
        ),
    }
}

/// Run a bounded install command; `kill_on_drop` reaps it on timeout.
async fn run_install(
    mut command: tokio::process::Command,
    start_error: (&str, String),
    timeout_message: &str,
) -> Result<std::process::Output, Response> {
    match tokio::time::timeout(INSTALL_TIMEOUT, command.kill_on_drop(true).output()).await {
        Ok(Ok(o)) => Ok(o),
        Ok(Err(e)) => Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            start_error.0,
            format!("{}: {e}", start_error.1),
        )),
        Err(_) => Err(install_timed_out(timeout_message)),
    }
}

async fn install_on_host(package: &str) -> Result<std::process::Output, Response> {
    let Ok(npm) = which::which("npm") else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "npm_missing",
            "`npm` is not on the daemon's PATH. Start `aoe serve` from a shell where `which npm` resolves.",
        ));
    };
    let mut command = tokio::process::Command::new(&npm);
    command.arg("install").arg("-g").arg(package);
    run_install(
        command,
        (
            "npm_start_failed",
            "npm install failed to start".to_string(),
        ),
        "`npm install -g` did not finish within 180s.",
    )
    .await
}

/// Whether the session's sandbox container is running.
pub(super) async fn container_running(session_id: &str) -> bool {
    let sid = session_id.to_string();
    tokio::task::spawn_blocking(move || {
        crate::containers::DockerContainer::from_session_id(&sid)
            .is_running()
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

/// The command `install-agent` runs for a sandboxed session, which
/// `install-info` also shows for running by hand.
fn container_install_argv(session_id: &str, package: &str) -> [String; 7] {
    [
        crate::containers::runtime_binary(),
        "exec",
        crate::containers::DockerContainer::generate_name(session_id).as_str(),
        "npm",
        "install",
        "-g",
        package,
    ]
    .map(str::to_string)
}

/// Install inside the session's running sandbox container via `<runtime> exec`.
async fn install_in_container(
    session_id: &str,
    package: &str,
) -> Result<std::process::Output, Response> {
    if !container_running(session_id).await {
        return Err(refusal(InstallBlock::ContainerNotRunning));
    }

    let [runtime_bin, args @ ..] = container_install_argv(session_id, package);
    let mut command = tokio::process::Command::new(&runtime_bin);
    command.args(args);
    run_install(
        command,
        (
            "exec_start_failed",
            format!("`{runtime_bin} exec` failed to start"),
        ),
        "`npm install -g` in the sandbox did not finish within 180s.",
    )
    .await
}

/// The agent a session's Structured view spawns as, and its adapter binary.
async fn session_adapter(
    state: &AppState,
    instance: &crate::session::Instance,
) -> (String, Result<String, SupervisorError>) {
    let agent = pick_agent(state, instance, instance.agent_name.as_deref()).await;
    let binary = state
        .acp_supervisor
        .resolve_agent(&agent)
        .await
        .map(|spec| spec.command);
    (agent, binary)
}

/// How to install a session's adapter, for the startup error banner. Describes
/// the adapter `install-agent` installs, which for a custom `agent_acp_cmd`
/// agent is none.
#[derive(Serialize)]
pub struct AgentInstallInfo {
    pub agent: String,
    pub display_name: String,
    pub install_command: Option<&'static str>,
    pub npm_installable: bool,
    /// Whether `install-agent` accepts requests for this Session.
    pub install_allowed: bool,
    /// Why it doesn't, when it doesn't.
    pub install_blocked: Option<InstallBlock>,
    pub sandboxed: bool,
    /// The in-container install for a sandboxed session's npm adapter.
    pub container_install_command: Option<String>,
}

/// `GET /api/sessions/{id}/acp/install-info`
pub async fn agent_install_info(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    let (agent, binary) = session_adapter(&state, &instance).await;
    let binary = binary.ok();
    let package = binary
        .as_deref()
        .and_then(crate::acp::install_hints::npm_package_for);
    // A stopped container outranks the install setting: the screen offers to
    // start it even when installs are off. Only dashboards that can't respawn come first.
    let install_blocked = match install_block(&state) {
        block @ Some(InstallBlock::ReadOnly | InstallBlock::Cityhall) => block,
        _ if instance.is_sandboxed() && !container_running(&id).await => {
            Some(InstallBlock::ContainerNotRunning)
        }
        block => block,
    };
    Json(AgentInstallInfo {
        display_name: crate::acp::display_name_for(&agent)
            .unwrap_or(&agent)
            .to_string(),
        install_command: binary
            .as_deref()
            .and_then(crate::acp::install_hints::install_hint_for),
        npm_installable: package.is_some(),
        install_allowed: install_blocked.is_none(),
        install_blocked,
        sandboxed: instance.is_sandboxed(),
        container_install_command: package
            .filter(|_| instance.is_sandboxed())
            .map(|package| container_install_argv(&id, package).join(" ")),
        agent,
    })
    .into_response()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallBlock {
    ReadOnly,
    Cityhall,
    SettingOff,
    ContainerNotRunning,
}

/// Session-independent refusals of `install-agent`. `install-info` adds the
/// container check, so the web never offers an install that is refused.
fn install_block(state: &AppState) -> Option<InstallBlock> {
    if state.read_only {
        Some(InstallBlock::ReadOnly)
    } else if state.cityhall_mode {
        Some(InstallBlock::Cityhall)
    } else if !crate::session::Config::load_or_warn()
        .acp
        .allow_agent_install
    {
        Some(InstallBlock::SettingOff)
    } else {
        None
    }
}

fn install_gate(state: &AppState) -> Result<(), Response> {
    // Kept in this body, where the read-only admission audit looks for it.
    if let Some(resp) = read_only_block(state) {
        return Err(resp);
    }
    install_block(state).map_or(Ok(()), |block| Err(refusal(block)))
}

fn refusal(block: InstallBlock) -> Response {
    match block {
        InstallBlock::ReadOnly => crate::server::api::read_only_response(),
        InstallBlock::Cityhall => crate::server::api::cityhall_response(),
        InstallBlock::SettingOff => api_error(
            StatusCode::FORBIDDEN,
            "install_disabled",
            "Installing agents from the web is off. Enable acp.allow_agent_install (Settings, local only).",
        ),
        InstallBlock::ContainerNotRunning => api_error(
            StatusCode::CONFLICT,
            "container_not_running",
            "The session's sandbox container is not running. Open the session (which starts its container) and try again.",
        ),
    }
}

/// `POST /api/sessions/{id}/acp/install-agent`: install the session's adapter
/// where it runs (host, or inside a sandboxed session's container). Opt-in via
/// `acp.allow_agent_install`; the package comes from a static server-side
/// table, never from client input.
pub async fn install_agent(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(resp) = install_gate(&state) {
        return resp;
    }
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };

    let (agent, binary) = session_adapter(&state, &instance).await;
    let binary = match binary {
        Ok(binary) => binary,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "agent_resolve_failed",
                format!("could not resolve agent `{agent}`: {e}"),
            );
        }
    };
    let Some(package) = crate::acp::install_hints::npm_package_for(&binary) else {
        let hint =
            crate::acp::install_hints::install_hint_for(&binary).unwrap_or("(see project docs)");
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "not_npm_installable",
                "message": format!("`{binary}` cannot be installed via npm from the daemon. Install it manually: {hint}"),
                "install_command": hint,
            })),
        )
            .into_response();
    };

    // The session lock also keeps a same-session spawn from running mid-install.
    let _install_guard = INSTALL_LOCK.lock().await;
    let inst_lock = state.instance_lock(&id).await;
    let _guard = inst_lock.lock().await;

    let installed = if instance.is_sandboxed() {
        install_in_container(&id, package).await
    } else {
        install_on_host(package).await
    };
    let output = match installed {
        Ok(output) => output,
        Err(resp) => return resp,
    };

    // A host install updates the shared global prefix, so other host sessions
    // parked on this binary can recover. The client respawns this one.
    let mut recovered_sessions = 0;
    if output.status.success() && !instance.is_sandboxed() {
        for other in state
            .acp_supervisor
            .incompatible_sessions_for_binary(&binary)
            .await
        {
            if other != id {
                state.acp_supervisor.request_respawn(&other);
                recovered_sessions += 1;
            }
        }
    }

    Json(InstallAgentResponse {
        session_id: id,
        package: package.to_string(),
        success: output.status.success(),
        exit_code: output.status.code(),
        stdout: truncate_install_log(&output.stdout),
        stderr: truncate_install_log(&output.stderr),
        recovered_sessions,
    })
    .into_response()
}

#[derive(Serialize)]
pub struct InstallAdapterResponse {
    pub agent: String,
    pub adapter: String,
}

/// `POST /api/acp/agents/{agent}/install`: install an Agent's pinned ACP adapter
/// into the app dir, as `aoe acp doctor --fix --adapter` does: `npm ci` from aoe's
/// own lockfile, downloading Node first when none fits. Nothing global changes,
/// so unlike `install-agent` it needs no `acp.allow_agent_install`. Elevated.
pub async fn install_adapter(
    State(state): State<Arc<AppState>>,
    Path(agent): Path<String>,
) -> impl IntoResponse {
    if let Some(resp) = crate::server::api::read_only_block(&state) {
        return resp;
    }
    if state.cityhall_mode {
        return crate::server::api::cityhall_response();
    }
    if !crate::acp::agent_policy::AgentPolicy::load().allows(&agent) {
        return api_error(
            StatusCode::FORBIDDEN,
            "agent_not_allowed",
            format!("Structured view isn't allowed for `{agent}` on this machine."),
        );
    }
    let command = match state.acp_supervisor.resolve_agent(&agent).await {
        Ok(spec) => spec.command,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "agent_resolve_failed",
                format!("could not resolve agent `{agent}`: {e}"),
            );
        }
    };
    let Some(adapter) = std::path::Path::new(&command)
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(crate::acp::adapters::lookup)
        .map(|a| a.binary)
    else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "not_installable",
            format!("`{agent}`'s adapter isn't one aoe can install."),
        );
    };
    let app_dir = match crate::session::get_app_dir() {
        Ok(dir) => dir,
        Err(e) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "app_dir_unavailable",
                e.to_string(),
            );
        }
    };
    let install_guard = INSTALL_LOCK.lock().await;
    let probe_dir = app_dir.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        let sources = crate::acp::adapters::ships_sources(adapter);
        crate::acp::node::resolve_for("", &probe_dir, sources)
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e).into()));
    let node = match resolved {
        Ok(node) => node,
        // Startup resolves the override first too, so a download here would not reach it.
        Err(crate::acp::node::NodeError::TooOld { path, found, min })
            if std::env::var_os("AOE_ACP_NODE").is_some_and(|v| !v.is_empty()) =>
        {
            return api_error(
                StatusCode::CONFLICT,
                "node_override_too_old",
                format!(
                    "AOE_ACP_NODE points at {} (Node {found}); Structured view needs Node {min} \
                     or newer. Point it at a newer Node or unset it, then restart aoe serve.",
                    path.display()
                ),
            );
        }
        Err(
            crate::acp::node::NodeError::NoNode(_) | crate::acp::node::NodeError::TooOld { .. },
        ) => match crate::acp::node::download(&app_dir, Some(INSTALL_TIMEOUT)).await {
            Ok(node) => node,
            Err(crate::acp::node::NodeError::FetchTimedOut(limit)) => {
                return install_timed_out(&format!(
                    "Downloading Node did not finish within {}s.",
                    limit.as_secs()
                ));
            }
            Err(e) => {
                return api_error(
                    StatusCode::BAD_GATEWAY,
                    "node_download_failed",
                    format!("Couldn't download Node: {e}"),
                );
            }
        },
        Err(e) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "node_unavailable",
                e.to_string(),
            );
        }
    };
    let dir = app_dir.clone();
    let installed = tokio::task::spawn_blocking(move || {
        // Held by the install itself, so a dropped request can't free it while npm runs.
        let _install_guard = install_guard;
        crate::acp::adapters::install(&dir, &node, adapter, Some(INSTALL_TIMEOUT))
    })
    .await;
    match installed {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return adapter_install_failure(e),
        Err(e) => {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "install_failed",
                e.to_string(),
            );
        }
    }
    for id in state
        .acp_supervisor
        .incompatible_sessions_for_binary(&command)
        .await
    {
        state.acp_supervisor.request_respawn(&id);
    }
    Json(InstallAdapterResponse {
        agent,
        adapter: adapter.to_string(),
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Refusals come before any install: read-only, CityHall, an unknown Agent,
    /// and an adapter aoe doesn't pin.
    #[tokio::test]
    #[serial_test::serial]
    async fn install_adapter_refuses_before_running_npm() {
        let _guard = crate::session::test_support::isolate_app_dir();
        use crate::server::test_support::*;
        for (state, agent, status, code) in [
            (
                build_test_app_state_configured(vec![], |s| s.read_only = true),
                "claude",
                StatusCode::FORBIDDEN,
                "read_only",
            ),
            (
                build_test_app_state_cityhall(vec![]),
                "claude",
                StatusCode::FORBIDDEN,
                "cityhall_mode",
            ),
            (
                build_test_app_state(vec![]),
                "no-such-agent",
                StatusCode::BAD_REQUEST,
                "agent_resolve_failed",
            ),
            (
                build_test_app_state(vec![]),
                "opencode",
                StatusCode::BAD_REQUEST,
                "not_installable",
            ),
        ] {
            let resp = install_adapter(State(state), Path(agent.to_string()))
                .await
                .into_response();
            assert_eq!(resp.status(), status, "{agent} {code}");
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"], code, "{agent}");
        }
    }

    /// A too-old `AOE_ACP_NODE` is refused rather than worked around with a download that
    /// adapter startup would never use.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn install_adapter_refuses_a_too_old_node_override() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = crate::session::test_support::isolate_app_dir();
        let bin = tempfile::tempdir().unwrap();
        let script = bin.path().join("node.sh");
        let node = bin.path().join("node");
        std::fs::write(&script, "#!/bin/sh\necho v18.0.0\n").unwrap();
        // `cp` writes the exec'd copy, so no fork here can hold it open (ETXTBSY).
        assert!(std::process::Command::new("cp")
            .arg(&script)
            .arg(&node)
            .status()
            .unwrap()
            .success());
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[("AOE_ACP_NODE", &node)]);
        let state = crate::server::test_support::build_test_app_state(vec![]);
        let resp = install_adapter(State(state), Path("claude".to_string()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "node_override_too_old");
    }

    /// A timed-out `npm ci` is a retryable `install_timeout`; any other failure stays `install_failed`.
    #[tokio::test]
    async fn adapter_install_failures_tell_a_timeout_apart() {
        use crate::acp::adapters::AdapterError;
        for (error, status, code) in [
            (
                AdapterError::NpmTimedOut(INSTALL_TIMEOUT),
                StatusCode::GATEWAY_TIMEOUT,
                "install_timeout",
            ),
            (
                AdapterError::NpmFailed("exit status: 1".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "install_failed",
            ),
        ] {
            let resp = adapter_install_failure(error);
            assert_eq!(resp.status(), status, "{code}");
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"], code);
        }
    }

    /// The banner's install command and Agent name come from the session's
    /// resolved adapter, not the session's tool or a hardcoded Claude package.
    #[tokio::test]
    #[serial_test::serial]
    async fn install_info_describes_the_sessions_adapter() {
        let _guard = crate::session::test_support::isolate_app_dir();
        let session = |id: &str, tool: &str, agent: Option<&str>, sandboxed: bool| {
            let mut inst = crate::session::Instance::new(id, "/tmp/aoe-install-info");
            inst.id = id.to_string();
            inst.tool = tool.to_string();
            inst.agent_name = agent.map(str::to_string);
            inst.sandbox_info = sandboxed.then(|| crate::session::SandboxInfo {
                provider: None,
                enabled: true,
                container_id: None,
                image: "ubuntu:latest".to_string(),
                container_name: format!("aoe-{id}"),
                extra_env: None,
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                container_workdir: None,
                workspace_root_identity: None,
            });
            inst
        };
        let state = crate::server::test_support::build_test_app_state(vec![
            session("claude", "claude", None, false),
            session("opencode", "opencode", None, false),
            session("override", "claude", Some("codex"), false),
            session("custom", "claude", Some("my-wrapper"), false),
            session("sandboxed", "claude", None, true),
        ]);
        let fetch = |state: Arc<AppState>, id: &'static str| async move {
            let resp = agent_install_info(State(state), Path(id.to_string()))
                .await
                .into_response();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            (status, body)
        };
        let get = |id: &'static str| fetch(state.clone(), id);
        crate::session::config::update_config(|c| {
            c.sandbox.container_runtime = crate::session::config::ContainerRuntimeName::Podman
        })
        .unwrap();
        let claude_npm = "npm install -g @agentclientprotocol/claude-agent-acp@latest";
        let in_container =
            "podman exec aoe-sandbox-sandboxe npm install -g @agentclientprotocol/claude-agent-acp@latest";
        // Installs are off; the sandboxed session's container never ran, which wins.
        for (id, agent, name, command, npm, sandboxed, container) in [
            (
                "claude",
                "claude",
                "Claude Code",
                Some(claude_npm),
                true,
                false,
                None,
            ),
            (
                "opencode",
                "opencode",
                "OpenCode",
                crate::acp::install_hints::install_hint_for("opencode"),
                false,
                false,
                None,
            ),
            (
                "override",
                "codex",
                "Codex",
                Some("npm install -g @agentclientprotocol/codex-acp@latest"),
                true,
                false,
                None,
            ),
            (
                "custom",
                "my-wrapper",
                "my-wrapper",
                None,
                false,
                false,
                None,
            ),
            (
                "sandboxed",
                "claude",
                "Claude Code",
                Some(claude_npm),
                true,
                true,
                Some(in_container),
            ),
        ] {
            let (status, body) = get(id).await;
            assert_eq!(status, StatusCode::OK, "{id}: {body}");
            assert_eq!(
                body,
                serde_json::json!({
                    "agent": agent,
                    "display_name": name,
                    "install_command": command,
                    "npm_installable": npm,
                    "install_allowed": false,
                    "install_blocked": if sandboxed { "container_not_running" } else { "setting_off" },
                    "sandboxed": sandboxed,
                    "container_install_command": container,
                }),
                "{id}"
            );
        }

        assert_eq!(get("missing").await.0, StatusCode::NOT_FOUND);

        // `install_allowed` is false exactly where `install-agent` refuses.
        let cityhall = crate::server::test_support::build_test_app_state_cityhall(vec![
            session("claude", "claude", None, false),
            session("sandboxed", "claude", None, true),
        ]);
        let read_only = crate::server::test_support::build_test_app_state_configured(
            vec![
                session("claude", "claude", None, false),
                session("sandboxed", "claude", None, true),
            ],
            |state| state.read_only = true,
        );
        // install-info names a stopped container first; install-agent still refuses for the setting.
        for (label, setting, state, id, blocked) in [
            (
                "setting off",
                false,
                state.clone(),
                "claude",
                Some("setting_off"),
            ),
            (
                "setting off, stopped container",
                false,
                state.clone(),
                "sandboxed",
                Some("container_not_running"),
            ),
            ("setting on", true, state.clone(), "claude", None),
            (
                "CityHall",
                true,
                cityhall.clone(),
                "claude",
                Some("cityhall"),
            ),
            (
                "CityHall, stopped container",
                true,
                cityhall,
                "sandboxed",
                Some("cityhall"),
            ),
            (
                "read-only",
                true,
                read_only.clone(),
                "claude",
                Some("read_only"),
            ),
            (
                "read-only, stopped container",
                true,
                read_only,
                "sandboxed",
                Some("read_only"),
            ),
        ] {
            crate::session::config::update_config(|c| c.acp.allow_agent_install = setting).unwrap();
            let body = fetch(state.clone(), id).await.1;
            let allowed = blocked.is_none();
            assert_eq!(body["install_allowed"], allowed, "{label}");
            assert_eq!(
                body["install_blocked"],
                serde_json::json!(blocked),
                "{label}"
            );
            if !allowed {
                let refused = install_agent(State(state), Path(id.to_string()))
                    .await
                    .into_response();
                assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{label}");
            }
        }

        // The loop leaves the setting on; a stopped container still refuses.
        let body = fetch(state.clone(), "sandboxed").await.1;
        assert_eq!(body["install_allowed"], false, "stopped container");
        assert_eq!(body["install_blocked"], "container_not_running");
        let refused = install_agent(State(state), Path("sandboxed".to_string()))
            .await
            .into_response();
        assert_eq!(refused.status(), StatusCode::CONFLICT, "stopped container");
        let refused = axum::body::to_bytes(refused.into_body(), 4096)
            .await
            .unwrap();
        let refused: serde_json::Value = serde_json::from_slice(&refused).unwrap();
        assert_eq!(refused["error"], "container_not_running");
    }
}
