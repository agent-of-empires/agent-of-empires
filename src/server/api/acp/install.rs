//! Server-run `npm install -g` for a session's ACP adapter (#2109).

use serde::Serialize;

use crate::acp::adapters::AdapterRef;
use crate::server::api::sessions::cityhall_block_non_structured;
use crate::server::api::{api_error, find_instance};

use super::*;

/// Serializes `install-agent`'s `npm install -g` into one global prefix. Bounded by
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
        return Err(refusal(InstallBlock::ContainerNotRunning, None));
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

/// The agent a session's Structured view spawns as, and its adapter binary and owner.
async fn session_adapter(
    state: &AppState,
    instance: &crate::session::Instance,
) -> (
    String,
    Result<(String, Option<AdapterRef>), SupervisorError>,
) {
    let agent = pick_agent(state, instance, instance.agent_name.as_deref()).await;
    let adapter = state
        .acp_supervisor
        .resolve_agent(&agent)
        .await
        .map(|spec| {
            let owner = spec.adapter_ref();
            (spec.command, owner)
        });
    (agent, adapter)
}

/// The name users know `agent` by, under the configuration `instance` spawns with.
async fn agent_display_name(instance: &crate::session::Instance, agent: String) -> String {
    let fallback = agent.clone();
    blocking_on_instance_session(instance, move |session| {
        crate::acp::AgentRegistry::with_defaults()
            .display_name(&agent, &session)
            .to_string()
    })
    .await
    .unwrap_or(fallback)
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
    /// How aoe supplies this Session's pinned adapter (`managed`, `auto_install_off` or
    /// `prebuilt`), whatever this dashboard may do; `None` for any other adapter.
    pub managed_by: Option<InstallBlock>,
    /// How to install aoe's copy of a pinned adapter while automatic installs are off.
    pub doctor_command: Option<String>,
}

/// `GET /api/sessions/{id}/acp/install-info`
pub async fn agent_install_info(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Some(resp) = cityhall_block_non_structured(&state, &id).await {
        return resp;
    }
    let Some(instance) = find_instance(&state, &id).await else {
        return session_not_found();
    };
    let (agent, resolved) = session_adapter(&state, &instance).await;
    // A host Session runs only aoe's own copy of a pinned adapter, never a global one.
    let (binary, owner) = match resolved {
        Ok((binary, owner)) => (Some(binary), owner),
        Err(_) => (None, None),
    };
    let pinned = owner.filter(|_| !instance.is_sandboxed());
    let managed = pinned.is_some();
    let managed_by = pinned.as_ref().map(managed_block);
    let binary = binary.filter(|_| !managed);
    let package = binary
        .as_deref()
        .and_then(crate::acp::install_hints::npm_package_for);
    // A stopped container outranks the install setting: the screen offers to
    // start it even when installs are off. Only dashboards that can't respawn come first.
    let install_blocked = match install_block(&state) {
        block @ Some(InstallBlock::ReadOnly | InstallBlock::Cityhall) => block,
        _ if managed => managed_by,
        _ if instance.is_sandboxed() && !container_running(&id).await => {
            Some(InstallBlock::ContainerNotRunning)
        }
        block => block,
    };
    Json(AgentInstallInfo {
        display_name: agent_display_name(&instance, agent.clone()).await,
        install_command: binary
            .as_deref()
            .and_then(crate::acp::install_hints::install_hint_for),
        npm_installable: package.is_some(),
        install_allowed: install_blocked.is_none(),
        install_blocked,
        sandboxed: instance.is_sandboxed(),
        container_install_command: package
            .filter(|_| instance.is_sandboxed())
            .map(|package| container_install_argv(&id, &package).join(" ")),
        doctor_command: pinned
            .filter(|_| managed_by == Some(InstallBlock::AutoInstallOff))
            .map(|adapter| adapter.install_command()),
        managed_by,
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
    /// aoe installs its own copy when the Session starts.
    Managed,
    /// aoe runs its own copy, which `acp.auto_install_adapters` off leaves to doctor.
    AutoInstallOff,
    /// aoe runs the copy in `AOE_ACP_ADAPTERS_DIR` and never installs one.
    Prebuilt,
}

/// How a host Session gets its pinned adapter, which is never npm's. A prebuilt dir
/// replaces core's install only.
fn managed_block(adapter: &AdapterRef) -> InstallBlock {
    if matches!(adapter, AdapterRef::Core(_)) && crate::acp::adapters::prebuilt_dir().is_some() {
        InstallBlock::Prebuilt
    } else if crate::session::Config::load_or_warn()
        .acp
        .auto_install_adapters
    {
        InstallBlock::Managed
    } else {
        InstallBlock::AutoInstallOff
    }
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
    install_block(state).map_or(Ok(()), |block| Err(refusal(block, None)))
}

/// `adapter` names the pinned adapter a managed refusal's recovery targets.
fn refusal(block: InstallBlock, adapter: Option<&AdapterRef>) -> Response {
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
        InstallBlock::Managed => api_error(
            StatusCode::BAD_REQUEST,
            "not_npm_installable",
            "aoe installs its own copy of this connector when the Session starts. Retry instead.",
        ),
        InstallBlock::AutoInstallOff => api_error(
            StatusCode::BAD_REQUEST,
            "not_npm_installable",
            format!(
                "aoe runs its own copy of this connector, and acp.auto_install_adapters is off. Run {}, then retry.",
                adapter.map_or_else(
                    || "aoe acp doctor --fix --adapter <adapter>".to_string(),
                    AdapterRef::install_command
                )
            ),
        ),
        InstallBlock::Prebuilt => api_error(
            StatusCode::BAD_REQUEST,
            "not_npm_installable",
            "aoe runs this connector from AOE_ACP_ADAPTERS_DIR. Replace it there, or unset the variable, then retry.",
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

    let (agent, resolved) = session_adapter(&state, &instance).await;
    let (binary, owner) = match resolved {
        Ok(resolved) => resolved,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "agent_resolve_failed",
                format!("could not resolve agent `{agent}`: {e}"),
            );
        }
    };
    if let Some(owner) = owner.filter(|_| !instance.is_sandboxed()) {
        return refusal(managed_block(&owner), Some(&owner));
    }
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
        install_in_container(&id, &package).await
    } else {
        install_on_host(&package).await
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let in_container = format!(
            "podman exec aoe-sandbox-sandboxe npm install -g {}",
            crate::acp::adapters::pinned_npm_spec("claude-agent-acp").unwrap()
        );
        // Installs are off; the sandboxed session's container never ran, which wins, and aoe
        // installs its own copy of a pinned adapter for a host Session.
        for (id, agent, name, command, npm, sandboxed, container) in [
            ("claude", "claude", "Claude Code", None, false, false, None),
            (
                "opencode",
                "opencode",
                "OpenCode",
                crate::acp::install_hints::install_hint_for("opencode"),
                false,
                false,
                None,
            ),
            ("override", "codex", "Codex", None, false, false, None),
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
                Some(in_container.as_str()),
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
                    "install_blocked": match (sandboxed, agent) {
                        (true, _) => "container_not_running",
                        (false, "claude" | "codex") => "managed",
                        (false, _) => "setting_off",
                    },
                    "sandboxed": sandboxed,
                    "container_install_command": container,
                    "managed_by": (!sandboxed && matches!(agent, "claude" | "codex")).then_some("managed"),
                    "doctor_command": null,
                }),
                "{id}"
            );
        }

        // Where aoe can't install its copy itself, the screen names the manual step.
        crate::session::config::update_config(|c| c.acp.auto_install_adapters = false).unwrap();
        let (_, body) = get("override").await;
        assert_eq!(body["install_blocked"], "auto_install_off");
        assert_eq!(
            body["doctor_command"],
            "aoe acp doctor --fix --adapter @aoe:codex-acp"
        );
        let prebuilt = tempfile::tempdir().unwrap();
        let _prebuilt = crate::session::test_support::EnvGuard::set(&[(
            "AOE_ACP_ADAPTERS_DIR",
            prebuilt.path(),
        )]);
        assert_eq!(get("claude").await.1["install_blocked"], "prebuilt");
        drop(_prebuilt);

        assert_eq!(get("missing").await.0, StatusCode::NOT_FOUND);

        // `install_allowed` is false exactly where `install-agent` refuses.
        let structured_session = |id, tool, agent, sandboxed| {
            let mut inst = session(id, tool, agent, sandboxed);
            inst.runtime = crate::session::View::Structured;
            inst
        };
        let cityhall = crate::server::test_support::build_test_app_state_cityhall(vec![
            structured_session("opencode", "opencode", None, false),
            structured_session("sandboxed", "claude", None, true),
        ]);
        let read_only = crate::server::test_support::build_test_app_state_configured(
            vec![
                session("opencode", "opencode", None, false),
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
                "opencode",
                Some("setting_off"),
            ),
            (
                "setting off, stopped container",
                false,
                state.clone(),
                "sandboxed",
                Some("container_not_running"),
            ),
            ("setting on", true, state.clone(), "opencode", None),
            (
                "CityHall",
                true,
                cityhall.clone(),
                "opencode",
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
                "opencode",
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

        // An observer dashboard still learns that aoe owns a pinned adapter (installs are
        // still off from above).
        let observer = crate::server::test_support::build_test_app_state_configured(
            vec![session("claude", "claude", None, false)],
            |state| state.read_only = true,
        );
        let body = fetch(observer, "claude").await.1;
        assert_eq!(body["install_blocked"], "read_only");
        assert_eq!(body["managed_by"], "auto_install_off");

        // The loop leaves the setting on. A host Session never gets a global copy of a
        // pinned adapter, and a stopped container still refuses.
        let host = install_agent(State(state.clone()), Path("claude".to_string()))
            .await
            .into_response();
        assert_eq!(
            host.status(),
            StatusCode::BAD_REQUEST,
            "host pinned adapter"
        );
        let host = axum::body::to_bytes(host.into_body(), 4096).await.unwrap();
        let host: serde_json::Value = serde_json::from_slice(&host).unwrap();
        assert_eq!(host["error"], "not_npm_installable");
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
