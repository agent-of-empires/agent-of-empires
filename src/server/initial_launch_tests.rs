//! Caller proofs for the private first-launch approval, including a restarted Daemon.

#![cfg(unix)]

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde_json::{json, Value};
use serial_test::serial;

use super::acp_reconciler::test_fixtures::Tick;
use super::acp_reconciler::trigger_resume_background;
use super::test_support as support;
use super::AppState;
use crate::acp::acp_client::SpawnConfig;
use crate::acp::supervisor::{Launcher, SupervisorError};
use crate::process::worker_registry::ResumeAuthority;
use crate::server::sandbox_login::LaunchOrigin;
use crate::session::{initial_launch, Instance, Status, Storage};

const PROMPT: &str = "Keep this initial prompt exactly as accepted.\nSecond line.";
const DEADLINE: Duration = Duration::from_secs(10);

type Launches = Arc<Mutex<Vec<SpawnConfig>>>;

#[derive(Clone, Copy, Debug)]
enum Mode {
    Terminal,
    ExplicitStructured,
    InheritedStructured,
}

const MODES: [Mode; 3] = [
    Mode::Terminal,
    Mode::ExplicitStructured,
    Mode::InheritedStructured,
];

fn capture_launcher() -> (Launcher, Launches) {
    let launches: Launches = Arc::default();
    let captured = launches.clone();
    let launcher: Launcher = Arc::new(move |config, _id| {
        captured.lock().unwrap().push(config);
        Box::pin(async {
            Err(crate::acp::acp_client::AcpError::Spawn(
                "intentional fixture launch failure".into(),
            ))
        })
    });
    (launcher, launches)
}

/// The tool and proxy belong to this test, never to an installed provider CLI. Terminal
/// starts are intercepted too: a regressed guard must not reach the user's tmux server.
fn install_tools(home: &Path) -> crate::session::test_support::EnvGuard {
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$0 $*\" >> '{}'\nexit 1\n",
        home.join("process-births").display(),
    );
    let env = crate::session::test_support::install_login_shell_path_command(home, "zeta", &script);
    // Unless a fixture forces teardown to fail, prove there is no server to clean up.
    let tmux = format!(
        "{}\nif [ -f '{}' ]; then\n  echo 'fixture tmux teardown failure' >&2\n  exit 1\nfi\necho 'no server running on /fixture' >&2\nexit 1\n",
        script.trim_end_matches("exit 1\n"),
        home.join("fail-tmux-teardown").display(),
    );
    for (name, body) in [("zeta-B", &script), ("tmux", &tmux)] {
        let target = home.join("bin").join(name);
        std::fs::write(&target, body).unwrap();
        executable(&target);
    }
    env.and_set("AOE_TMUX_SOCKET", home.join("tmux.sock"))
}

#[cfg(unix)]
fn executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn install_version(version: &str) {
    let dir = crate::plugin::plugins_dir().unwrap().join("aoe.zeta");
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let proxy = dir.join("bin/proxy");
    std::fs::write(&proxy, "#!/bin/sh\nexit 1\n").unwrap();
    executable(&proxy);
    let command = if version == "A" { "zeta" } else { "zeta-B" };
    crate::session::test_support::install_agent_plugin(
        "aoe.zeta",
        &format!(
            r#"id = "aoe.zeta"
name = "Zeta"
version = "1.0.0"
api_version = 37
capabilities = ["acp.agent.provide"]
[[agent_integrations]]
tool = "zeta"
command = "{command}"
[agent_integrations.acp]
id = "zeta"
display_name = "Zeta"
failure_policy = "neutral_boot"
[agent_integrations.acp.proxy]
command = "bin/proxy"
protocol_version = 2
primitive_schema_version = 4
[agent_integrations.acp.env]
defaults = {{ INITIAL_LAUNCH_VERSION = "{version}" }}
"#,
        ),
    );
}

async fn state() -> (Arc<AppState>, Launches) {
    let (launcher, launches) = capture_launcher();
    (state_with_launcher(launcher).await, launches)
}

async fn state_with_launcher(launcher: Launcher) -> Arc<AppState> {
    let root = crate::session::get_app_dir().unwrap();
    crate::session::purge_owners::initialize(&root).unwrap();
    crate::tmux::tool_retirement::initialize(&root).unwrap();
    crate::session::config::update_app_state(|app| {
        app.has_acknowledged_agent_hooks = true;
    })
    .unwrap();
    crate::session::update_config(|config| {
        config.acp.structured_view = crate::session::config::StructuredView::Structured;
    })
    .unwrap();
    support::seed_instances_on_disk_for_test("test", Vec::new());
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    state
}

fn request(state: &AppState, project: &Path, mode: Mode) -> Value {
    let mut body = json!({
        "title": format!("first-launch-{mode:?}"),
        "path": project,
        "profile": "test",
        "tool": "zeta",
        "initial_prompt": PROMPT,
        "plugin_revision": super::api::plugins::plugin_revision(state),
    });
    match mode {
        Mode::Terminal => body["view"] = json!("terminal"),
        Mode::ExplicitStructured => body["view"] = json!("structured"),
        Mode::InheritedStructured => {}
    }
    body
}

async fn create(state: &Arc<AppState>, body: Value) -> (StatusCode, Option<String>, Value) {
    let response = super::api::sessions::create_session(
        State(state.clone()),
        Query(super::api::sessions::CreateSessionQuery { wait: None }),
        None,
        None,
        None,
        HeaderMap::new(),
        Ok(axum::Json(serde_json::from_value(body).unwrap())),
    )
    .await
    .into_response();
    let status = response.status();
    let code = response
        .headers()
        .get(crate::daemon::ERROR_CODE_HEADER)
        .map(|code| code.to_str().unwrap().to_owned());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, code, serde_json::from_slice(&bytes).unwrap())
}

#[derive(Clone, Copy, Debug)]
enum StartAction {
    Start,
    Restart,
    AcpStart,
    AcpRestart,
}

async fn start_action(
    state: &Arc<AppState>,
    id: &str,
    action: StartAction,
) -> axum::response::Response {
    let state = State(state.clone());
    let path = axum::extract::Path(id.to_owned());
    match action {
        StartAction::Start => Box::pin(super::api::start_session(
            state,
            path,
            HeaderMap::new(),
            None,
            Ok(None),
        ))
        .await
        .into_response(),
        StartAction::Restart => {
            Box::pin(super::api::restart_session(
                state,
                path,
                HeaderMap::new(),
                Ok(None),
            ))
            .await
        }
        StartAction::AcpStart => Box::pin(super::api::spawn_acp(
            state,
            path,
            Ok(axum::Json(serde_json::from_value(json!({})).unwrap())),
        ))
        .await
        .into_response(),
        StartAction::AcpRestart => Box::pin(super::api::restart_acp(
            state,
            path,
            Ok(axum::Json(serde_json::from_value(json!({})).unwrap())),
        ))
        .await
        .into_response(),
    }
}

async fn send_turn(
    state: &Arc<AppState>,
    id: &str,
    caller: &super::session_service::SessionCaller,
    resume_reservation: Option<crate::acp::supervisor::ResumeReservation>,
) -> Result<Option<u64>, super::session_service::SendTurnError> {
    tokio::time::timeout(
        DEADLINE,
        state.session_service.send_turn(
            caller,
            id,
            super::session_service::SendTurnRequest {
                resume_authority: ResumeAuthority::Explicit,
                resume_reservation,
                text: "A direct prompt is not approval of changed setup",
                attachments: &[],
                woke_idle_dormant: false,
                prompt_ids: Vec::new(),
                synthesized: false,
                origin: crate::daemon::PromptOrigin::Dashboard,
                no_revive: false,
                origin_session: None,
            },
        ),
    )
    .await
    .expect("direct resume settled")
}

async fn mark_stopped(state: &Arc<AppState>, id: &str) {
    Storage::open_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            rows.iter_mut().find(|row| row.id == id).unwrap().status = Status::Stopped;
            Ok(())
        })
        .unwrap();
    state
        .instances
        .write()
        .await
        .iter_mut()
        .find(|row| row.id == id)
        .unwrap()
        .status = Status::Stopped;
}

async fn row(state: &AppState, id: &str) -> Instance {
    state
        .instances
        .read()
        .await
        .iter()
        .find(|row| row.id == id)
        .expect("retained Session")
        .clone()
}

fn disk_row(id: &str) -> Instance {
    Storage::open_unwatched("test")
        .unwrap()
        .load()
        .unwrap()
        .into_iter()
        .find(|row| row.id == id)
        .expect("retained durable Session")
}

fn prompt(row: &Instance) -> Value {
    serde_json::to_value(row.pending_initial_turn.as_ref().expect("retained prompt")).unwrap()
}

async fn assert_retained(state: &Arc<AppState>, id: &str, accepted_prompt: &Value) {
    support::drain_runtime_work_for_test(state).await;
    let current = row(state, id).await;
    assert_eq!(current.status, Status::Stopped, "{current:?}");
    assert_eq!(&prompt(&current), accepted_prompt);
    let stored = disk_row(id);
    assert_eq!(stored.status, Status::Stopped);
    assert_eq!(&prompt(&stored), accepted_prompt);
    assert!(initial_launch::pending(id).unwrap().is_some());
    state.acp_supervisor.flush_events();
    let events = state.acp_event_store.replay_from(id, 0).unwrap();
    assert!(
        events
            .iter()
            .any(|stored| matches!(*stored.event, crate::acp::Event::AgentStartupError { .. })),
        "retained failed startup needs visible evidence",
    );
    assert!(
        events
            .iter()
            .all(|stored| !matches!(*stored.event, crate::acp::Event::UserPromptSent { .. })),
        "a refused first launch must not deliver the prompt"
    );
}

async fn until<F, Fut>(mut predicate: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    tokio::time::timeout(DEADLINE, async {
        while !predicate().await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("observable fixture predicate did not become ready");
}

fn queued_prompt() -> crate::daemon::QueuedPromptEntry {
    crate::daemon::QueuedPromptEntry {
        id: "initial-launch-queued".into(),
        seq: 1,
        text: "queued while busy".into(),
        attachments: Vec::new(),
        created_at: crate::time::Timestamp::now().to_rfc3339(),
        origin_device: None,
        origin_plugin: None,
        origin_session: None,
        origin: crate::daemon::PromptOrigin::Unknown,
    }
}

fn terminal_births(home: &Path) -> Vec<String> {
    std::fs::read_to_string(home.join("process-births"))
        .unwrap_or_default()
        .lines()
        .filter(|line| {
            line.contains("new-session")
                || line.contains("split-window")
                || line.contains("respawn-window")
                || line.contains("send-keys")
                || line.contains("/zeta ")
                || line.contains("/zeta-B ")
        })
        .map(str::to_owned)
        .collect()
}

async fn deferred(state: &Arc<AppState>, project: &Path) -> (String, Value) {
    state
        .acp_supervisor
        .test_insert_worker("capacity-owner")
        .await;
    let (status, _, body) = create(state, request(state, project, Mode::ExplicitStructured)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().expect("created id").to_owned();
    support::drain_runtime_work_for_test(state).await;
    let created = row(state, &id).await;
    assert!(
        created.is_structured(),
        "fixture must exercise ACP, not downgrade"
    );
    assert!(initial_launch::pending(&id).unwrap().is_some());
    (id, prompt(&created))
}

#[cfg(unix)]
struct JournalMode(PathBuf);

#[cfg(unix)]
impl JournalMode {
    fn read_only() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let path = crate::session::get_app_dir()
            .unwrap()
            .join("initial-launch-admissions.json");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        Self(path)
    }
}

#[cfg(unix)]
impl Drop for JournalMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o600));
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_reload_during_provisioning_or_before_commit_rolls_back_every_view() {
    for (provisioning, mode) in [true, false]
        .into_iter()
        .flat_map(|phase| MODES.map(move |mode| (phase, mode)))
    {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let mut commits = if provisioning {
            state.session_service.arm_creation_provision()
        } else {
            state.session_service.arm_creation_commit()
        };
        let mut body = request(&state, Path::new(""), mode);
        body["scratch"] = json!(true);
        let creating = tokio::spawn({
            let state = state.clone();
            async move { create(&state, body).await }
        });
        let (id, release) = tokio::time::timeout(DEADLINE, commits.recv())
            .await
            .unwrap()
            .expect("creation commit checkpoint");
        let scratch = PathBuf::from(row(&state, &id).await.project_path);
        if !provisioning {
            assert!(scratch.is_dir());
        }
        install_version("B");
        release.send(()).unwrap();
        let (status, code, body) = tokio::time::timeout(DEADLINE, creating)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{mode:?}: {body}");
        assert_eq!(code.as_deref(), Some("plugins_changed"), "{body}");
        support::drain_runtime_work_for_test(&state).await;
        assert!(!scratch.exists(), "unaccepted scratch must be rolled back");
        assert!(!state.instances.read().await.iter().any(|row| row.id == id));
        assert!(!Storage::open_unwatched("test")
            .unwrap()
            .load()
            .unwrap()
            .iter()
            .any(|row| row.id == id));
        assert!(initial_launch::pending(&id).unwrap().is_none());
        assert!(launches.lock().unwrap().is_empty());
        assert!(terminal_births(home.path()).is_empty());
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_create_refusal_with_failed_teardown_reports_unknown_outcome() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (state, launches) = state().await;
    let mut commits = state.session_service.arm_creation_commit();
    let mut body = request(&state, Path::new(""), Mode::Terminal);
    body["scratch"] = json!(true);
    let creating = tokio::spawn({
        let state = state.clone();
        async move { create(&state, body).await }
    });
    let (id, release) = tokio::time::timeout(DEADLINE, commits.recv())
        .await
        .unwrap()
        .expect("creation commit checkpoint");
    let scratch = PathBuf::from(disk_row(&id).project_path);
    assert!(scratch.is_dir());
    // Fail real rollback inventory after provisioning, without starting tmux or relying
    // on file permissions. Reload while the creation still has not committed.
    std::fs::write(home.path().join("fail-tmux-teardown"), b"").unwrap();
    install_version("B");
    release.send(()).unwrap();

    let (status, code, body) = tokio::time::timeout(DEADLINE, creating)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code.as_deref(), Some("create_outcome_unknown"), "{body}");
    assert_eq!(body["error"], "create_outcome_unknown");
    assert_eq!(disk_row(&id).status, Status::Error);
    assert_eq!(row(&state, &id).await.status, Status::Error);
    assert!(
        scratch.is_dir(),
        "failed teardown must retain the scratch dir"
    );
    assert!(initial_launch::pending(&id).unwrap().is_some());
    assert!(launches.lock().unwrap().is_empty());
    assert!(terminal_births(home.path()).is_empty());
}

struct HookRelease(PathBuf);

impl Drop for HookRelease {
    fn drop(&mut self) {
        _ = std::fs::write(&self.0, b"");
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_reload_in_before_session_hook_refuses_before_commit() {
    for mode in MODES {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (ready, release) = support::install_blocking_before_session_hook(home.path(), "reload");
        let _release_on_failure = HookRelease(release.clone());
        let creating = tokio::spawn({
            let state = state.clone();
            let body = request(&state, project.path(), mode);
            async move { create(&state, body).await }
        });
        // The marker is emitted by the hook itself, not by a scheduling delay.
        until(|| async { ready.exists() }).await;
        install_version("B");
        std::fs::write(release, b"").unwrap();
        let (status, code, body) = tokio::time::timeout(DEADLINE, creating)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{mode:?}: {body}");
        assert_eq!(code.as_deref(), Some("plugins_changed"), "{body}");
        support::drain_runtime_work_for_test(&state).await;
        assert!(state.instances.read().await.is_empty());
        assert!(Storage::open_unwatched("test")
            .unwrap()
            .load()
            .unwrap()
            .is_empty());
        assert!(launches.lock().unwrap().is_empty());
        assert!(terminal_births(home.path()).is_empty());
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_reload_after_commit_retains_every_view_and_exact_prompt() {
    for mode in MODES {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let mut starts = state.session_service.arm_initial_launch();
        let creating = tokio::spawn({
            let state = state.clone();
            let body = request(&state, project.path(), mode);
            async move { create(&state, body).await }
        });
        let (id, release) = tokio::time::timeout(DEADLINE, starts.recv())
            .await
            .unwrap()
            .expect("committed creation checkpoint");
        let accepted_row = disk_row(&id);
        assert_eq!(
            accepted_row.is_structured(),
            !matches!(mode, Mode::Terminal),
            "{mode:?}"
        );
        let accepted_prompt = prompt(&accepted_row);
        let processes_before = terminal_births(home.path());
        install_version("B");
        release.send(()).unwrap();
        let (status, _, body) = tokio::time::timeout(DEADLINE, creating)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status, StatusCode::CREATED, "{mode:?}: {body}");
        assert_eq!(body["id"], id);
        assert_retained(&state, &id, &accepted_prompt).await;
        let mut tick = Tick::default();
        tick.run(&state).await;
        assert_retained(&state, &id, &accepted_prompt).await;
        assert!(
            launches.lock().unwrap().is_empty(),
            "changed ACP process was attempted"
        );
        assert_eq!(
            terminal_births(home.path()),
            processes_before,
            "changed Terminal process was attempted"
        );
        let accepted = initial_launch::pending(&id).unwrap().unwrap();
        if matches!(mode, Mode::Terminal) {
            // Opening or messaging a Session is not a new approval.
            let sent = super::api::send_message(
                State(state.clone()),
                axum::extract::Path(id.clone()),
                Ok(axum::Json(
                    serde_json::from_value(json!({
                        "message": "Sending is not Start", "revive": true,
                    }))
                    .unwrap(),
                )),
            )
            .await
            .into_response();
            assert!(!sent.status().is_success());
            assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
            assert_eq!(terminal_births(home.path()), processes_before);
            let ensured = super::api::ensure_session(
                State(state.clone()),
                axum::extract::Path(id.clone()),
                Ok(None),
            )
            .await
            .into_response();
            assert_eq!(ensured.status(), StatusCode::CONFLICT);
            assert_retained(&state, &id, &accepted_prompt).await;
            assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
            assert_eq!(terminal_births(home.path()), processes_before);
        }
        // The Start button's route.
        super::api::start_session(
            State(state.clone()),
            axum::extract::Path(id.clone()),
            axum::http::HeaderMap::new(),
            None,
            Ok(None),
        )
        .await;
        support::drain_runtime_work_for_test(&state).await;
        if matches!(mode, Mode::Terminal) {
            assert_ne!(terminal_births(home.path()), processes_before, "{mode:?}");
            assert!(initial_launch::pending(&id).unwrap().is_none(), "{mode:?}");
        } else {
            // The launcher fixture refuses without dispatching a process.
            until(|| async { !launches.lock().unwrap().is_empty() }).await;
            assert_eq!(initial_launch::pending(&id).unwrap(), Some(accepted));
        }
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_capacity_refusal_preserves_approval_until_an_admitted_explicit_start() {
    for (action, stopped) in [
        StartAction::Start,
        StartAction::Restart,
        StartAction::AcpStart,
        StartAction::AcpRestart,
    ]
    .into_iter()
    .flat_map(|action| [false, true].map(|stopped| (action, stopped)))
    {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (id, accepted_prompt) = deferred(&state, project.path()).await;
        let accepted = initial_launch::pending(&id).unwrap().unwrap();
        if stopped {
            mark_stopped(&state, &id).await;
        }
        install_version("B");
        let refusal = trigger_resume_background(
            &state.session_service,
            &id,
            ResumeAuthority::Explicit,
            LaunchOrigin::Interactive,
            None,
        )
        .await;
        assert!(matches!(refusal, Err(SupervisorError::CapacityFull { .. })));
        assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
        let before = disk_row(&id);
        let refusal = start_action(&state, &id, action).await;
        assert_eq!(
            refusal.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{action:?}"
        );
        let after = disk_row(&id);
        assert_eq!(
            after.lifecycle_generation, before.lifecycle_generation,
            "{action:?}"
        );
        assert_eq!(
            after.lifecycle_reservation, before.lifecycle_reservation,
            "{action:?}"
        );
        assert_eq!(
            after.acp_establishment, before.acp_establishment,
            "{action:?}"
        );
        assert_eq!(after.status, before.status, "{action:?}");
        assert_eq!(prompt(&after), accepted_prompt, "{action:?}");
        assert_eq!(
            initial_launch::pending(&id).unwrap().unwrap(),
            accepted,
            "{action:?}"
        );
        assert!(launches.lock().unwrap().is_empty());
        state
            .acp_supervisor
            .test_remove_worker("capacity-owner")
            .await;
        let mut tick = Tick::default();
        tick.run(&state).await;
        if stopped {
            support::drain_runtime_work_for_test(&state).await;
            assert_eq!(row(&state, &id).await.status, Status::Stopped);
            let stored = disk_row(&id);
            assert_eq!(stored.status, Status::Stopped);
            assert_eq!(prompt(&stored), accepted_prompt);
        } else {
            assert_retained(&state, &id, &accepted_prompt).await;
        }
        assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
        assert!(launches.lock().unwrap().is_empty());
        let admitted_epoch = if matches!(action, StartAction::Start | StartAction::Restart) {
            // Native Start/Restart must hold the original capacity lease through validation and
            // launch with it, without a reconciler tick or a second admission.
            let (prepared, release) =
                super::api::sessions::arm_after_agent_preparation_for_test(&id);
            let starting = tokio::spawn({
                let state = state.clone();
                let id = id.clone();
                async move { start_action(&state, &id, action).await.status() }
            });
            tokio::time::timeout(DEADLINE, prepared)
                .await
                .unwrap()
                .unwrap();
            let epoch = state
                .acp_supervisor
                .test_current_lease(&id)
                .map(|lease| lease.epoch());
            release.send(()).unwrap();
            let status = tokio::time::timeout(DEADLINE, starting)
                .await
                .unwrap()
                .unwrap();
            if matches!(action, StartAction::Start) {
                assert!(
                    status.is_success(),
                    "native Start admission failed: {status}"
                );
            }
            Some(epoch.expect("native Start/Restart must still own its admission after validation"))
        } else {
            start_action(&state, &id, action).await;
            None
        };
        until(|| async { !launches.lock().unwrap().is_empty() }).await;
        until(|| async {
            state.acp_supervisor.worker_state(&id).await == crate::daemon::AcpWorkerState::Absent
        })
        .await;
        assert_eq!(
            initial_launch::pending(&id).unwrap(),
            Some(accepted),
            "the fixture refused before physical dispatch: {action:?}"
        );
        let launches = launches.lock().unwrap();
        if let Some(epoch) = admitted_epoch {
            // One admission: Start launches on the lease it validated under.
            let attempts: Vec<_> = launches.iter().map(|launch| launch.generation).collect();
            assert_eq!(attempts, [epoch]);
        }
        for launch in launches.iter() {
            assert_eq!(
                launch
                    .spec
                    .plugin_env
                    .as_ref()
                    .unwrap()
                    .defaults
                    .get("INITIAL_LAUNCH_VERSION")
                    .map(String::as_str),
                Some("B"),
                "{action:?}",
            );
        }
    }
}

/// Each cut is reached on the actual storage writer, including the final native
/// Restart metadata commit rather than its earlier launch reservation.
async fn explicit_start_commit_cut_matrix(cut: crate::session::CommitCutForTest) {
    use crate::session::CommitCutForTest;

    for (action, stopped, reservation_commit) in [
        StartAction::Start,
        StartAction::Restart,
        StartAction::AcpStart,
        StartAction::AcpRestart,
    ]
    .into_iter()
    .flat_map(|action| [false, true].map(move |stopped| (action, stopped)))
    .flat_map(|(action, stopped)| {
        [false, true]
            .into_iter()
            .filter(move |reservation| !*reservation || matches!(action, StartAction::Restart))
            .map(move |reservation| (action, stopped, reservation))
    }) {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (id, accepted_prompt) = deferred(&state, project.path()).await;
        if stopped {
            mark_stopped(&state, &id).await;
        }
        let storage = Storage::open_unwatched("test").unwrap();
        storage
            .update(|rows, _| {
                rows.iter_mut()
                    .find(|row| row.id == id)
                    .unwrap()
                    .queued_prompts
                    .push(queued_prompt());
                Ok(())
            })
            .unwrap();
        support::accept_runtime_read_cache_for_test(&state).await;
        let accepted = initial_launch::pending(&id).unwrap().unwrap();
        let accepted_queue = serde_json::to_value(&disk_row(&id).queued_prompts).unwrap();
        state
            .acp_supervisor
            .test_remove_worker("capacity-owner")
            .await;
        install_version("B");
        let births = terminal_births(home.path());
        let observed = Arc::new(Mutex::new(None));
        let captured = observed.clone();
        let adoption_state = state.clone();
        let fault = storage.at_launch_commit_for_test(
            &id,
            reservation_commit,
            cut,
            move |before, after| {
                *captured.lock().unwrap() = Some((
                    serde_json::to_value(before).unwrap(),
                    serde_json::to_value(after).unwrap(),
                ));
                if cut == CommitCutForTest::AfterSync {
                    // Install on this exact blocking writer's thread, not the
                    // async caller: the row is durable but adoption must fail.
                    super::session_store::before_next_adoption_for_test(move || {
                        adoption_state
                            .canonical_metadata
                            .blocking_write()
                            .profiles
                            .clear();
                    });
                    Ok(())
                } else {
                    anyhow::bail!("injected first-start commit cut: {cut:?}")
                }
            },
        );
        let refused = tokio::time::timeout(DEADLINE, start_action(&state, &id, action))
            .await
            .expect("explicit start commit failure settled");
        assert!(
            !refused.status().is_success(),
            "{action:?} stopped={stopped} reservation={reservation_commit} cut={cut:?}"
        );
        drop(fault);
        support::drain_runtime_work_for_test(&state).await;
        let (preimage, postimage) = observed
            .lock()
            .unwrap()
            .take()
            .expect("the exact launch commit must reach the requested filesystem boundary");
        let stored = disk_row(&id);
        assert_eq!(
            serde_json::to_value(&stored).unwrap(),
            if cut == CommitCutForTest::BeforeReplace {
                preimage
            } else {
                postimage
            },
            "an ambiguous/applied commit must not be presented as an old-row rollback"
        );
        assert_eq!(prompt(&stored), accepted_prompt);
        assert_eq!(
            serde_json::to_value(&stored.queued_prompts).unwrap(),
            accepted_queue
        );
        assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
        assert!(launches.lock().unwrap().is_empty());
        assert_eq!(terminal_births(home.path()), births);

        // Reopening the profile discards any failed publisher's in-memory view.
        // A visible postimage is not permission to adopt the changed setup.
        let (launcher, recovered_launches) = capture_launcher();
        let recovered = support::build_test_app_state_with_launcher(
            Storage::open_unwatched("test").unwrap().load().unwrap(),
            launcher,
        );
        support::refresh_canonical_metadata_for_test(&recovered).await;
        Tick::default().run(&recovered).await;
        recovered
            .session_service
            .drain_queued_prompts_once(&id)
            .await;
        support::drain_runtime_work_for_test(&recovered).await;
        assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
        assert_eq!(prompt(&disk_row(&id)), accepted_prompt);
        assert_eq!(
            serde_json::to_value(&disk_row(&id).queued_prompts).unwrap(),
            accepted_queue,
        );
        assert!(launches.lock().unwrap().is_empty());
        assert!(recovered_launches.lock().unwrap().is_empty());
        assert_eq!(terminal_births(home.path()), births);
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_explicit_routes_before_replace_retain_exact_approval() {
    explicit_start_commit_cut_matrix(crate::session::CommitCutForTest::BeforeReplace).await;
}

#[tokio::test]
#[serial]
async fn initial_launch_explicit_routes_unknown_commit_retain_exact_approval() {
    explicit_start_commit_cut_matrix(crate::session::CommitCutForTest::AfterReplace).await;
}

#[tokio::test]
#[serial]
async fn initial_launch_explicit_routes_applied_before_adoption_retain_exact_approval() {
    explicit_start_commit_cut_matrix(crate::session::CommitCutForTest::AfterSync).await;
}

async fn explicit_start_stop_cut_matrix(stop_committed: bool) {
    for (action, stopped) in [
        StartAction::Start,
        StartAction::Restart,
        StartAction::AcpStart,
        StartAction::AcpRestart,
    ]
    .into_iter()
    .flat_map(|action| [false, true].map(move |stopped| (action, stopped)))
    {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (id, accepted_prompt) = deferred(&state, project.path()).await;
        if stopped {
            mark_stopped(&state, &id).await;
        }
        // Interrupted Start can retain an exact Stop even on an Idle row,
        // where native Restart has no PendingResume to consume it later.
        let workers = crate::process::worker_registry::workers_dir().unwrap();
        std::fs::create_dir_all(&workers).unwrap();
        std::fs::write(
            workers.join(format!("{id}.stop")),
            serde_json::to_vec(&json!({
                "pid": u32::MAX,
                "generation": 1,
                "token": "first-start-exact-stop",
            }))
            .unwrap(),
        )
        .unwrap();
        let storage = Storage::open_unwatched("test").unwrap();
        storage
            .update(|rows, _| {
                rows.iter_mut()
                    .find(|row| row.id == id)
                    .unwrap()
                    .queued_prompts
                    .push(queued_prompt());
                Ok(())
            })
            .unwrap();
        support::accept_runtime_read_cache_for_test(&state).await;
        let before = disk_row(&id);
        let accepted_queue = serde_json::to_value(&before.queued_prompts).unwrap();
        let accepted = initial_launch::pending(&id).unwrap().unwrap();
        let observed_stop = crate::process::worker_registry::stop_intent(&id).unwrap();
        state
            .acp_supervisor
            .test_remove_worker("capacity-owner")
            .await;
        install_version("B");
        let births = terminal_births(home.path());
        let fault = super::api::sessions::fail_initial_approval_for_test(&id, stop_committed);
        let response = tokio::time::timeout(DEADLINE, start_action(&state, &id, action))
            .await
            .expect("explicit start Stop-boundary failure settled");
        assert!(
            fault.was_reached(),
            "{action:?} stopped={stopped} cut={stop_committed}"
        );
        assert!(!response.status().is_success());
        drop(fault);
        support::drain_runtime_work_for_test(&state).await;
        let stored = disk_row(&id);
        assert!(
            stored.lifecycle_generation > before.lifecycle_generation,
            "a committed advancing row must not be rolled back after the boundary fault",
        );
        assert_eq!(prompt(&stored), accepted_prompt);
        assert_eq!(
            serde_json::to_value(&stored.queued_prompts).unwrap(),
            accepted_queue
        );
        assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
        assert_eq!(
            crate::process::worker_registry::stop_intent(&id).unwrap(),
            if stop_committed {
                None
            } else {
                observed_stop.clone()
            },
            "only the observed Stop may settle; a failed journal step cannot restore it",
        );
        assert!(launches.lock().unwrap().is_empty());
        assert_eq!(terminal_births(home.path()), births);

        let (launcher, recovered_launches) = capture_launcher();
        let recovered = support::build_test_app_state_with_launcher(
            Storage::open_unwatched("test").unwrap().load().unwrap(),
            launcher,
        );
        support::refresh_canonical_metadata_for_test(&recovered).await;
        Tick::default().run(&recovered).await;
        recovered
            .session_service
            .drain_queued_prompts_once(&id)
            .await;
        support::drain_runtime_work_for_test(&recovered).await;
        assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
        assert_eq!(prompt(&disk_row(&id)), accepted_prompt);
        assert_eq!(
            serde_json::to_value(&disk_row(&id).queued_prompts).unwrap(),
            accepted_queue
        );
        assert_eq!(
            crate::process::worker_registry::stop_intent(&id).unwrap(),
            if stop_committed { None } else { observed_stop },
        );
        assert!(launches.lock().unwrap().is_empty());
        assert!(recovered_launches.lock().unwrap().is_empty());
        assert_eq!(terminal_births(home.path()), births);
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_explicit_routes_committed_row_before_stop_retain_exact_approval() {
    explicit_start_stop_cut_matrix(false).await;
}

#[tokio::test]
#[serial]
async fn initial_launch_explicit_routes_committed_stop_before_clear_retain_exact_approval() {
    explicit_start_stop_cut_matrix(true).await;
}

#[tokio::test]
#[serial]
async fn initial_launch_resume_and_terminal_ensure_do_not_carry_before_row_replacement() {
    for structured in [true, false] {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (mut state, mut launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let id = if structured {
            let (id, _) = deferred(&state, project.path()).await;
            mark_stopped(&state, &id).await;
            state
                .acp_supervisor
                .test_remove_worker("capacity-owner")
                .await;
            id
        } else {
            let mut row =
                Instance::new("Terminal Ensure row cut", project.path().to_str().unwrap());
            row.source_profile = "test".into();
            row.tool = "zeta".into();
            row.runtime = crate::session::View::Terminal;
            row.status = Status::Stopped;
            let id = row.id.clone();
            support::seed_instances_on_disk_for_test("test", vec![row.clone()]);
            let (launcher, captured) = capture_launcher();
            state = support::build_test_app_state_with_launcher(vec![row], launcher);
            launches = captured;
            support::refresh_canonical_metadata_for_test(&state).await;
            initial_launch::record(
                &id,
                disk_row(&id).lifecycle_generation,
                &initial_launch::Acceptance::capture(state.runtime.epoch()),
            )
            .unwrap();
            id
        };
        let before = disk_row(&id);
        let accepted = initial_launch::pending(&id).unwrap();
        let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let captured = reached.clone();
        let fault = Storage::open_unwatched("test")
            .unwrap()
            .at_launch_commit_for_test(
                &id,
                !structured,
                crate::session::CommitCutForTest::BeforeReplace,
                move |_, _| {
                    captured.store(true, std::sync::atomic::Ordering::SeqCst);
                    anyhow::bail!("injected unchanged-approval row replacement failure")
                },
            );
        let births = terminal_births(home.path());
        if structured {
            assert!(tokio::time::timeout(
                DEADLINE,
                super::api::sessions::resume_structured_stop(&state, before.clone(), None, None),
            )
            .await
            .unwrap()
            .is_err());
        } else {
            let response = tokio::time::timeout(
                DEADLINE,
                Box::pin(super::api::sessions::ensure_session(
                    State(state.clone()),
                    axum::extract::Path(id.clone()),
                    Ok(None),
                )),
            )
            .await
            .unwrap()
            .into_response();
            assert!(!response.status().is_success());
        }
        assert!(
            reached.load(std::sync::atomic::Ordering::SeqCst),
            "structured={structured}"
        );
        drop(fault);
        assert_eq!(
            disk_row(&id).lifecycle_generation,
            before.lifecycle_generation
        );
        assert_eq!(
            initial_launch::pending(&id).unwrap(),
            accepted,
            "failed row replacement must leave approval at the persisted generation"
        );
        assert!(launches.lock().unwrap().is_empty());
        assert_eq!(terminal_births(home.path()), births);
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_restart_after_interrupted_start_retries_only_approval_admission() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (state, launches) = state().await;
    let project = tempfile::tempdir().unwrap();
    let (id, accepted_prompt) = deferred(&state, project.path()).await;
    let interrupted = disk_row(&id);
    let accepted = initial_launch::pending(&id).unwrap().unwrap();
    let workers = crate::process::worker_registry::workers_dir().unwrap();
    std::fs::create_dir_all(&workers).unwrap();
    std::fs::write(
        workers.join(format!("{id}.stop")),
        serde_json::to_vec(&json!({
            "pid": u32::MAX, "generation": 1, "token": "interrupted-start-stop",
        }))
        .unwrap(),
    )
    .unwrap();
    let observed_stop = crate::process::worker_registry::stop_intent(&id).unwrap();
    // Capacity deferral can leave the create presented as Starting. Seed the
    // repaired Idle, non-dormant state explicitly, without advancing its
    // generation or consuming its approval/Stop. A leftover Launch reservation
    // may only be settled by its exact abandoned generation.
    let idle = tokio::task::spawn_blocking({
        let state = state.clone();
        let expected = interrupted.clone();
        move || -> anyhow::Result<Instance> {
            use crate::session::{LifecycleOperation, LifecycleReservationError, SessionStore};
            let native = super::session_store::NativeSessionStore::open(
                state,
                "test",
                Some(expected.id.clone()),
            )?;
            let _title = crate::session::acquire_session_title_lock(&expected.id)?;
            let _lifecycle = native
                .storage()
                .acquire_instance_lifecycle_lock(&expected.id)?;
            (&native as &dyn SessionStore).update(|rows, _| {
                let current = rows
                    .iter_mut()
                    .find(|row| row.id == expected.id)
                    .ok_or(crate::session::SessionGone)?;
                anyhow::ensure!(
                    current.created_at == expected.created_at
                        && current.lifecycle_generation == expected.lifecycle_generation
                        && serde_json::to_value(&current.lifecycle_reservation)?
                            == serde_json::to_value(&expected.lifecycle_reservation)?,
                    LifecycleReservationError::Superseded
                );
                if current.lifecycle_reservation.is_some() {
                    anyhow::ensure!(
                        current.finish_lifecycle_status(
                            LifecycleOperation::Launch,
                            expected.lifecycle_generation,
                            Status::Idle,
                        ),
                        LifecycleReservationError::Superseded
                    );
                } else {
                    current.status = Status::Idle;
                }
                Ok(current.clone())
            })
        }
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(idle.status, Status::Idle);
    assert!(!idle.is_idle_dormant());
    assert!(idle.lifecycle_reservation.is_none());
    assert_eq!(idle.lifecycle_generation, interrupted.lifecycle_generation);
    assert_eq!(idle.acp_establishment, interrupted.acp_establishment);
    assert_eq!(prompt(&idle), accepted_prompt);
    let live = row(&state, &id).await;
    assert_eq!(live.status, Status::Idle);
    assert!(!live.is_idle_dormant(), "Restart must bypass PendingResume");
    assert_eq!(
        initial_launch::pending(&id).unwrap(),
        Some(accepted.clone())
    );
    assert_eq!(
        crate::process::worker_registry::stop_intent(&id).unwrap(),
        observed_stop
    );
    assert!(state.acp_supervisor.test_current_lease(&id).is_none());
    assert!(launches.lock().unwrap().is_empty());
    state
        .acp_supervisor
        .test_remove_worker("capacity-owner")
        .await;
    install_version("B");
    let (entered, release) = super::api::sessions::arm_initial_approval_for_test(&id, false);
    let starting = tokio::spawn({
        let state = state.clone();
        let id = id.clone();
        async move {
            start_action(&state, &id, StartAction::Restart)
                .await
                .status()
        }
    });
    tokio::time::timeout(DEADLINE, entered)
        .await
        .unwrap()
        .unwrap();
    let committed = disk_row(&id);
    assert!(committed.lifecycle_reservation.is_none());
    assert_eq!(prompt(&committed), accepted_prompt);
    assert!(
        crate::process::worker_registry::stop_intent(&id)
            .unwrap()
            .is_none(),
        "the row commit must settle the captured Stop even without PendingResume"
    );
    let lease = state.acp_supervisor.test_current_lease(&id).unwrap();
    let held = crate::process::worker_registry::try_registry_lock(&id)
        .unwrap()
        .unwrap();
    let (busy, retry) = super::api::sessions::arm_initial_approval_for_test(&id, true);
    release.send(()).unwrap();
    tokio::time::timeout(DEADLINE, busy).await.unwrap().unwrap();
    assert_eq!(
        initial_launch::pending(&id).unwrap(),
        Some(accepted.clone())
    );
    assert_eq!(
        serde_json::to_value(disk_row(&id)).unwrap(),
        serde_json::to_value(&committed).unwrap()
    );
    assert!(Storage::open_unwatched("test")
        .unwrap()
        .try_acquire_instance_lifecycle_lock(&id)
        .unwrap()
        .is_some());
    assert!(crate::session::try_acquire_session_title_lock(&id)
        .unwrap()
        .is_some());
    state
        .acp_supervisor
        .validate_reserved_resume(&lease)
        .unwrap();
    assert!(launches.lock().unwrap().is_empty());
    drop(held);
    retry.send(()).unwrap();
    tokio::time::timeout(DEADLINE, starting)
        .await
        .unwrap()
        .unwrap();
    until(|| async { !launches.lock().unwrap().is_empty() }).await;
    support::drain_runtime_work_for_test(&state).await;
    assert_eq!(initial_launch::pending(&id).unwrap(), Some(accepted));
    assert!(crate::process::worker_registry::stop_intent(&id)
        .unwrap()
        .is_none());
    assert_eq!(
        disk_row(&id).lifecycle_generation,
        committed.lifecycle_generation
    );
    let launches = launches.lock().unwrap();
    assert_eq!(
        launches.len(),
        1,
        "contention must not repeat physical dispatch"
    );
    assert_eq!(launches[0].generation, lease.epoch());
    assert_eq!(
        launches[0]
            .spec
            .plugin_env
            .as_ref()
            .unwrap()
            .defaults
            .get("INITIAL_LAUNCH_VERSION")
            .map(String::as_str),
        Some("B")
    );
}

#[tokio::test]
#[serial]
async fn initial_launch_restart_keeps_replacement_stop_after_committed_row() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (state, launches) = state().await;
    let project = tempfile::tempdir().unwrap();
    let (id, accepted_prompt) = deferred(&state, project.path()).await;
    let workers = crate::process::worker_registry::workers_dir().unwrap();
    std::fs::create_dir_all(&workers).unwrap();
    let stop_path = workers.join(format!("{id}.stop"));
    std::fs::write(
        &stop_path,
        serde_json::to_vec(&json!({
            "pid": u32::MAX, "generation": 1, "token": "captured-stop",
        }))
        .unwrap(),
    )
    .unwrap();
    let replacement = serde_json::to_vec(&json!({
        "pid": u32::MAX, "generation": 1, "token": "replacement-stop",
    }))
    .unwrap();
    let expected_stop = replacement.clone();
    let accepted = initial_launch::pending(&id).unwrap();
    let generation = disk_row(&id).lifecycle_generation;
    state
        .acp_supervisor
        .test_remove_worker("capacity-owner")
        .await;
    let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let captured = reached.clone();
    let replacement_path = stop_path.clone();
    let fault = Storage::open_unwatched("test")
        .unwrap()
        .at_launch_commit_for_test(
            &id,
            true,
            crate::session::CommitCutForTest::AfterSync,
            move |_, _| {
                // The writer still holds registry exclusion. Inject the exact cut
                // without a second request recapturing a different observation.
                std::fs::write(replacement_path, replacement)?;
                captured.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            },
        );
    let response = tokio::time::timeout(DEADLINE, start_action(&state, &id, StartAction::Restart))
        .await
        .unwrap();
    assert!(reached.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!response.status().is_success());
    drop(fault);
    support::drain_runtime_work_for_test(&state).await;
    assert!(disk_row(&id).lifecycle_generation > generation);
    assert_eq!(prompt(&disk_row(&id)), accepted_prompt);
    assert_eq!(std::fs::read(stop_path).unwrap(), expected_stop);
    assert_eq!(initial_launch::pending(&id).unwrap(), accepted);
    assert!(launches.lock().unwrap().is_empty());
}

#[tokio::test]
#[serial]
async fn unknown_spawn_agent_preserves_first_start_approval() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (state, launches) = state().await;
    let project = tempfile::tempdir().unwrap();
    let (id, accepted_prompt) = deferred(&state, project.path()).await;
    state
        .acp_supervisor
        .test_remove_worker("capacity-owner")
        .await;
    let approval = initial_launch::pending(&id).unwrap().unwrap();
    let before = disk_row(&id);
    assert!(before.require_resolved_acp_selection().is_ok());
    let response = Box::pin(super::api::spawn_acp(
        State(state.clone()),
        axum::extract::Path(id.clone()),
        Ok(axum::Json(
            serde_json::from_value(json!({
                "agent": "missing-first-start-agent", "additional_dirs": [], "provider_env": [],
            }))
            .unwrap(),
        )),
    ))
    .await
    .into_response();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(initial_launch::pending(&id).unwrap(), Some(approval));
    assert!(String::from_utf8_lossy(&body).contains("unknown structured view agent"));
    for retained in [disk_row(&id), row(&state, &id).await] {
        assert_eq!(retained.status, before.status);
        assert_eq!(retained.lifecycle_generation, before.lifecycle_generation);
        assert_eq!(retained.lifecycle_reservation, before.lifecycle_reservation);
        assert_eq!(prompt(&retained), accepted_prompt);
    }
    assert!(launches.lock().unwrap().is_empty());
}

#[tokio::test]
#[serial]
async fn initial_launch_acp_start_and_restart_keep_approval_when_sandbox_preparation_refuses() {
    for action in [StartAction::AcpStart, StartAction::AcpRestart] {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (id, accepted_prompt) = deferred(&state, project.path()).await;
        let approval = initial_launch::pending(&id).unwrap().unwrap();
        state
            .acp_supervisor
            .test_remove_worker("capacity-owner")
            .await;
        install_version("B");
        use super::acp_events::retry_test_gate;
        retry_test_gate::fail_next_preparation(&id, || {
            anyhow::anyhow!("sandbox preparation refused")
        });
        let response = start_action(&state, &id, action).await;
        assert!(!response.status().is_success(), "{action:?}");
        assert!(
            retry_test_gate::take_preparation_fault(&id).is_none(),
            "{action:?}"
        );
        assert_eq!(
            initial_launch::pending(&id).unwrap(),
            Some(approval),
            "{action:?}"
        );
        assert_eq!(prompt(&disk_row(&id)), accepted_prompt);
        assert!(launches.lock().unwrap().is_empty(), "{action:?}");
    }
}

/// A quiet refusal on the resumed Stop leaves a Retry that can own the next preparation,
/// even when bound first-start admission advances the row's generation again.
#[tokio::test]
#[serial]
async fn bound_first_start_retry_reports_only_the_second_preparation_failure() {
    use super::acp_events::{retry_test_gate, RetryOrigin};
    use crate::acp::Event;

    const FAILURE: &str = "bound first-start preparation failed";

    for action in [StartAction::AcpStart, StartAction::AcpRestart] {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (id, accepted_prompt) = deferred(&state, project.path()).await;
        let approval = initial_launch::pending(&id).unwrap().unwrap();
        state
            .acp_supervisor
            .test_remove_worker("capacity-owner")
            .await;
        mark_stopped(&state, &id).await;
        let stopped = disk_row(&id);
        assert_eq!(stopped.status, Status::Stopped);
        assert!(stopped.launch_is_finalized());
        assert!(stopped.require_resolved_acp_selection().is_ok());
        let accepted_revision = super::api::plugins::plugin_revision(&state);
        install_version("B");
        assert_ne!(
            super::api::plugins::plugin_revision(&state),
            accepted_revision
        );

        retry_test_gate::fail_next_preparation(&id, || {
            crate::session::SandboxLoginRequired {
                tool: "zeta".into(),
                credential: "/tmp/aoe-first-start-retry-credential".into(),
                profile: None,
                command: None,
            }
            .into()
        });
        let (gate, preparing) = retry_test_gate::RevertGate::arm(&format!("{id}#prepare"));
        let mut first = Box::pin(start_action(&state, &id, StartAction::AcpStart));
        tokio::select! {
            response = &mut first => panic!("first Start returned before preparation: {}", response.status()),
            parked = tokio::time::timeout(DEADLINE, preparing) => {
                parked.expect("first Start reaches preparation").expect("first preparation gate open");
            }
        }
        let starting = row(&state, &id).await;
        assert_eq!(starting.status, Status::Starting);
        assert_eq!(
            starting.lifecycle_generation,
            stopped.lifecycle_generation + 1
        );
        let first_owner = state.retry_starting.lock().unwrap()[&id].clone();
        assert_eq!(first_owner.origin, RetryOrigin::ResumedStop);
        assert!(first_owner.matches_resumed_row(&starting));
        assert!(!first_owner.rolled_back);
        assert_eq!(first_owner.epoch, None);
        gate.release();
        let refused = tokio::time::timeout(DEADLINE, first).await.unwrap();
        assert_eq!(refused.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(refused.into_body(), 4096)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], crate::session::SandboxLoginRequired::CODE);
        support::drain_runtime_work_for_test(&state).await;
        state.acp_supervisor.flush_events();

        let restored = row(&state, &id).await;
        let quiet = state.retry_starting.lock().unwrap()[&id].clone();
        assert_eq!(quiet.attempt, first_owner.attempt);
        assert!(quiet.was_resumed_idle(&restored));
        assert!(!restored.is_idle_dormant());
        assert_eq!(restored.lifecycle_generation, starting.lifecycle_generation);
        let stored = disk_row(&id);
        assert_eq!(stored.status, Status::Idle);
        assert!(quiet.was_resumed_idle(&stored));
        assert!(stored.require_resolved_acp_selection().is_ok());
        for retained in [&restored, &stored] {
            assert_eq!(prompt(retained), accepted_prompt);
        }
        assert_eq!(
            initial_launch::pending(&id).unwrap().as_ref(),
            Some(&approval)
        );
        assert!(state.acp_supervisor.current_lease(&id).is_none());
        assert!(launches.lock().unwrap().is_empty());
        assert!(!state
            .acp_event_store
            .replay_from(&id, 0)
            .unwrap()
            .iter()
            .any(|stored| matches!(stored.event.as_ref(), Event::AgentStartupError { .. })));

        retry_test_gate::fail_next_preparation(&id, || anyhow::anyhow!(FAILURE));
        let (gate, preparing) = retry_test_gate::RevertGate::arm(&format!("{id}#prepare"));
        let mut retry = Box::pin(start_action(&state, &id, action));
        tokio::select! {
            response = &mut retry => panic!("{action:?} returned before preparation: {}", response.status()),
            parked = tokio::time::timeout(DEADLINE, preparing) => {
                parked.expect("second Retry reaches preparation").expect("second preparation gate open");
            }
        }
        let starting = row(&state, &id).await;
        assert_eq!(starting.status, Status::Starting, "{action:?}");
        assert_eq!(
            starting.lifecycle_generation,
            restored.lifecycle_generation + 1
        );
        let owner = state.retry_starting.lock().unwrap()[&id].clone();
        assert_ne!(owner.attempt, quiet.attempt, "{action:?}");
        assert_eq!(owner.origin, RetryOrigin::ResumedStop);
        assert_eq!(owner.epoch, None);
        assert!(!owner.rolled_back);
        assert!(owner.matches_resumed_row(&starting));
        let stored = disk_row(&id);
        assert!(owner.matches_resumed_row(&stored));
        let lease = state
            .acp_supervisor
            .current_lease(&id)
            .expect("owned admission");
        assert_eq!(
            lease.admission().unwrap().generation,
            starting.lifecycle_generation
        );
        assert!(lease.spawned_runner().is_none());
        assert_eq!(
            initial_launch::pending(&id).unwrap().as_ref(),
            Some(&approval)
        );
        gate.release();
        let response = tokio::time::timeout(DEADLINE, retry).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{action:?}"
        );
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(
            String::from_utf8_lossy(&body).contains(FAILURE),
            "{action:?}"
        );
        support::drain_runtime_work_for_test(&state).await;
        state.acp_supervisor.flush_events();

        let settled = row(&state, &id).await;
        assert_eq!(settled.status, Status::Error, "{action:?}");
        assert!(!state.retry_starting.lock().unwrap().contains_key(&id));
        for retained in [settled, disk_row(&id)] {
            assert!(owner.matches_resumed_row(&retained));
            assert_eq!(retained.lifecycle_reservation, stored.lifecycle_reservation);
            assert_eq!(prompt(&retained), accepted_prompt);
        }
        assert_eq!(
            initial_launch::pending(&id).unwrap().as_ref(),
            Some(&approval)
        );
        assert!(state.acp_supervisor.current_lease(&id).is_none());
        assert!(launches.lock().unwrap().is_empty(), "{action:?}");
        let events = state.acp_event_store.replay_from(&id, 0).unwrap();
        let messages: Vec<_> = events
            .iter()
            .filter_map(|stored| match stored.event.as_ref() {
                Event::AgentStartupError { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            messages,
            [concat!(
                "Failed to prepare the sandbox for structured view agent \"zeta\": ",
                "bound first-start preparation failed"
            )],
            "{action:?}",
        );
        assert!(!events
            .iter()
            .any(|stored| matches!(stored.event.as_ref(), Event::UserPromptSent { .. })));
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_stopped_acp_start_and_restart_native_lease_refusals_retain_binding() {
    for action in [StartAction::AcpStart, StartAction::AcpRestart] {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (id, accepted_prompt) = deferred(&state, project.path()).await;
        let accepted = initial_launch::pending(&id).unwrap().unwrap();
        state
            .acp_supervisor
            .test_remove_worker("capacity-owner")
            .await;
        let storage = Storage::open_unwatched("test").unwrap();
        storage
            .update(|rows, _| {
                let row = rows.iter_mut().find(|row| row.id == id).unwrap();
                row.status = Status::Stopped;
                row.try_acquire_lifecycle_reservation(
                    crate::session::LifecycleOperation::Launch,
                    Instance::LIFECYCLE_RESERVATION_TTL,
                    crate::time::Timestamp::now(),
                )?;
                row.rebase_acp_generation(&storage)?;
                Ok(())
            })
            .unwrap();
        support::accept_runtime_read_cache_for_test(&state).await;
        install_version("B");
        let refused = start_action(&state, &id, action).await;
        assert!(!refused.status().is_success(), "{action:?}");
        assert_eq!(
            initial_launch::pending(&id).unwrap().unwrap(),
            accepted,
            "{action:?}"
        );
        assert_eq!(prompt(&disk_row(&id)), accepted_prompt);
        assert!(launches.lock().unwrap().is_empty(), "{action:?}");
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_direct_and_plugin_prompts_cannot_approve_changed_setup() {
    use super::session_service::SessionCaller;

    for caller in [
        SessionCaller::User,
        SessionCaller::Plugin {
            plugin_id: "aoe.sender".into(),
        },
        SessionCaller::PluginMessage {
            plugin_id: "aoe.sender".into(),
        },
    ] {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (id, accepted_prompt) = deferred(&state, project.path()).await;
        let accepted = initial_launch::pending(&id).unwrap().unwrap();
        state
            .acp_supervisor
            .test_remove_worker("capacity-owner")
            .await;
        if let SessionCaller::Plugin { plugin_id } = &caller {
            Storage::open_unwatched("test")
                .unwrap()
                .update(|rows, _| {
                    rows.iter_mut()
                        .find(|row| row.id == id)
                        .unwrap()
                        .created_by_plugin = Some(plugin_id.clone());
                    Ok(())
                })
                .unwrap();
            support::accept_runtime_read_cache_for_test(&state).await;
        }
        install_version("B");
        let sent = send_turn(&state, &id, &caller, None).await;
        assert!(sent.is_err(), "{caller:?}");
        assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
        assert!(launches.lock().unwrap().is_empty(), "{caller:?}");
        Tick::default().run(&state).await;
        assert_retained(&state, &id, &accepted_prompt).await;
        assert_eq!(
            initial_launch::pending(&id).unwrap().unwrap(),
            accepted,
            "{caller:?}"
        );
        assert!(launches.lock().unwrap().is_empty(), "{caller:?}");
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_unchanged_prompt_resume_keeps_binding_and_unbound_resume_still_launches() {
    for bound in [true, false] {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (id, _) = deferred(&state, project.path()).await;
        let accepted = initial_launch::pending(&id).unwrap().unwrap();
        state
            .acp_supervisor
            .test_remove_worker("capacity-owner")
            .await;
        if !bound {
            initial_launch::complete(&id, accepted.generation).unwrap();
            install_version("B");
        }
        mark_stopped(&state, &id).await;
        let (resumed, reservation) = super::api::sessions::resume_structured_stop(
            &state,
            row(&state, &id).await,
            None,
            None,
        )
        .await
        .unwrap_or_else(|_| panic!("unchanged/unbound native resume was refused"));
        assert!(resumed.lifecycle_generation > accepted.generation);
        if bound {
            let pending = initial_launch::pending(&id).unwrap().unwrap();
            assert_eq!(pending.acceptance, accepted.acceptance);
            assert_eq!(pending.generation, resumed.lifecycle_generation);
        }
        // The launcher fails deliberately, so acceptance must not be completed at process birth.
        let sent = send_turn(
            &state,
            &id,
            &super::session_service::SessionCaller::User,
            reservation,
        )
        .await;
        assert!(sent.is_err());
        until(|| async { !launches.lock().unwrap().is_empty() }).await;
        support::drain_runtime_work_for_test(&state).await;
        assert_eq!(initial_launch::pending(&id).unwrap().is_some(), bound);
        for launch in launches.lock().unwrap().iter() {
            assert_eq!(
                launch
                    .spec
                    .plugin_env
                    .as_ref()
                    .unwrap()
                    .defaults
                    .get("INITIAL_LAUNCH_VERSION")
                    .map(String::as_str),
                Some(if bound { "A" } else { "B" }),
            );
        }
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_terminal_ensure_preserves_unchanged_binding_and_refuses_changed_setup() {
    for (bound, changed) in [(true, false), (true, true), (false, true)] {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let mut body = request(&state, project.path(), Mode::Terminal);
        body["cli"] = json!({});
        body["idempotency_key"] = json!("terminal-ensure");
        let (status, _, body) = create(&state, body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_owned();
        support::drain_runtime_work_for_test(&state).await;
        let accepted = initial_launch::pending(&id).unwrap().unwrap();
        let created = disk_row(&id);
        assert!(!created.is_structured());
        assert_eq!(created.status, Status::Stopped);
        assert_eq!(created.lifecycle_generation, accepted.generation);
        let accepted_prompt = prompt(&created);
        assert!(terminal_births(home.path()).is_empty());
        if !bound {
            initial_launch::complete(&id, accepted.generation).unwrap();
        }
        if changed {
            install_version("B");
        }
        let ensured = Box::pin(super::api::ensure_session(
            State(state.clone()),
            axum::extract::Path(id.clone()),
            Ok(None),
        ))
        .await
        .into_response();
        assert!(!ensured.status().is_success(), "fixture spawn must fail");
        support::drain_runtime_work_for_test(&state).await;
        let stored = disk_row(&id);
        assert_eq!(prompt(&stored), accepted_prompt);
        if bound && changed {
            assert_eq!(ensured.status(), StatusCode::CONFLICT);
            assert_eq!(
                ensured.headers()[crate::daemon::ERROR_CODE_HEADER],
                "plugins_changed"
            );
            assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
            assert_eq!(stored.lifecycle_generation, accepted.generation);
            assert!(terminal_births(home.path()).is_empty());
        } else {
            assert!(stored.lifecycle_generation > accepted.generation);
            assert!(
                !terminal_births(home.path()).is_empty(),
                "unchanged/unbound Ensure must reach the intercepted process birth"
            );
            if bound {
                let pending = initial_launch::pending(&id).unwrap().unwrap();
                assert_eq!(pending.acceptance, accepted.acceptance);
                assert_eq!(pending.generation, stored.lifecycle_generation);
            } else {
                assert!(initial_launch::pending(&id).unwrap().is_none());
            }
        }
        assert!(launches.lock().unwrap().is_empty());
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_automatic_queue_and_ensure_do_not_adopt_changed_setup() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (state, launches) = state().await;
    let project = tempfile::tempdir().unwrap();
    let (id, accepted_prompt) = deferred(&state, project.path()).await;
    let accepted = initial_launch::pending(&id).unwrap().unwrap();
    state
        .acp_supervisor
        .test_remove_worker("capacity-owner")
        .await;
    install_version("B");
    Storage::open_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            let row = rows.iter_mut().find(|row| row.id == id).unwrap();
            row.status = Status::Idle;
            row.queued_prompts.push(queued_prompt());
            Ok(())
        })
        .unwrap();
    support::accept_runtime_read_cache_for_test(&state).await;
    Tick::default().run(&state).await;
    state.session_service.drain_queued_prompts_once(&id).await;
    assert_retained(&state, &id, &accepted_prompt).await;
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
    assert_eq!(disk_row(&id).queued_prompts[0].text, "queued while busy");
    let ensured = super::api::ensure_session(
        State(state.clone()),
        axum::extract::Path(id.clone()),
        Ok(None),
    )
    .await
    .into_response();
    assert!(!ensured.status().is_success());
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
    assert!(launches.lock().unwrap().is_empty());
}

#[tokio::test]
#[serial]
async fn initial_launch_stop_and_existing_lease_refusals_do_not_approve_start_or_restart() {
    for (action, stopped) in [StartAction::Start, StartAction::AcpStart]
        .into_iter()
        .flat_map(|action| [false, true].map(|stopped| (action, stopped)))
    {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (id, _) = deferred(&state, project.path()).await;
        let accepted = initial_launch::pending(&id).unwrap().unwrap();
        state
            .acp_supervisor
            .test_remove_worker("capacity-owner")
            .await;
        install_version("B");
        let supervisor = &state.acp_supervisor;
        let restart = supervisor.try_begin_restart_with_reason(&id).await.unwrap();
        if stopped {
            supervisor.cancel_restart_request(&id).await;
        }
        let _stop = match stopped {
            true => Some(
                state
                    .acp_supervisor
                    .begin_stop_request(&id, "user_stopped", None, false)
                    .await,
            ),
            false => None,
        };
        let _lease = (!stopped).then(|| supervisor.test_hold_starting(&id));
        let restart_result = supervisor
            .reserve_spawn_with_restart(
                &id,
                crate::acp::supervisor::ResumeKind::SpawnFirst,
                ResumeAuthority::Explicit,
                Some(&restart),
                None,
            )
            .await;
        if stopped {
            assert!(matches!(
                restart_result,
                Err(SupervisorError::SpawnCancelled(_))
            ));
        } else {
            assert!(matches!(
                restart_result,
                Err(SupervisorError::AlreadyRunning(_))
            ));
        }
        drop(restart);
        start_action(&state, &id, action).await;
        assert_eq!(
            initial_launch::pending(&id).unwrap().unwrap(),
            accepted,
            "{action:?} stopped={stopped}"
        );
        assert!(launches.lock().unwrap().is_empty());
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_superseded_create_refusal_does_not_publish_startup_error() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (state, launches) = state().await;
    let project = tempfile::tempdir().unwrap();
    let mut starts = state.session_service.arm_initial_launch();
    let creating = tokio::spawn({
        let state = state.clone();
        let body = request(&state, project.path(), Mode::ExplicitStructured);
        async move { create(&state, body).await }
    });
    let (id, release) = tokio::time::timeout(DEADLINE, starts.recv())
        .await
        .unwrap()
        .expect("committed creation checkpoint");
    // Simulate a newer lifecycle owner while the committed create is paused.
    let storage = Storage::open_unwatched("test").unwrap();
    let generation = storage
        .update(|rows, _| {
            let current = rows.iter_mut().find(|row| row.id == id).unwrap();
            current.lifecycle_reservation = None;
            let generation = current.try_acquire_lifecycle_reservation(
                crate::session::LifecycleOperation::Launch,
                Instance::LIFECYCLE_RESERVATION_TTL,
                crate::time::Timestamp::now(),
            )?;
            current.rebase_acp_generation(&storage)?;
            current.status = Status::Starting;
            Ok(generation)
        })
        .unwrap();
    support::accept_runtime_read_cache_for_test(&state).await;
    let live_status = row(&state, &id).await.status;
    install_version("B");
    release.send(()).unwrap();
    let (status, _, body) = tokio::time::timeout(DEADLINE, creating)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, StatusCode::CREATED, "{body}");
    support::drain_runtime_work_for_test(&state).await;
    state.acp_supervisor.flush_events();
    let events = state.acp_event_store.replay_from(&id, 0).unwrap();
    assert!(events
        .iter()
        .all(|stored| !matches!(*stored.event, crate::acp::Event::AgentStartupError { .. })));
    let stored = disk_row(&id);
    assert_eq!(stored.lifecycle_generation, generation);
    assert_eq!(stored.status, Status::Starting);
    assert_eq!(row(&state, &id).await.status, live_status);
    assert!(launches.lock().unwrap().is_empty());
}

#[tokio::test]
#[serial]
async fn initial_launch_superseded_refusal_does_not_publish_startup_error() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (state, _) = state().await;
    let project = tempfile::tempdir().unwrap();
    let (id, accepted_prompt) = deferred(&state, project.path()).await;
    let current = disk_row(&id);
    let stale = current.lifecycle_generation.checked_sub(1).unwrap();
    let live_status = row(&state, &id).await.status;
    install_version("B");

    super::session_spawn::refuse_initial_launch(
        &state,
        &id,
        "test",
        stale,
        initial_launch::Refused::ChangedSetup.into(),
    )
    .await;
    state.acp_supervisor.flush_events();
    let events = state.acp_event_store.replay_from(&id, 0).unwrap();
    assert!(events
        .iter()
        .all(|stored| !matches!(*stored.event, crate::acp::Event::AgentStartupError { .. })));
    assert_eq!(disk_row(&id).status, current.status);
    assert_eq!(row(&state, &id).await.status, live_status);

    // The same refusal still settles and publishes for the owning generation.
    super::session_spawn::refuse_initial_launch(
        &state,
        &id,
        "test",
        current.lifecycle_generation,
        initial_launch::Refused::ChangedSetup.into(),
    )
    .await;
    assert_retained(&state, &id, &accepted_prompt).await;
}

#[tokio::test]
#[serial]
async fn initial_launch_restart_epoch_fences_recovery_with_the_same_registry_revision() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (old, old_launches) = state().await;
    let project = tempfile::tempdir().unwrap();
    let (id, accepted_prompt) = deferred(&old, project.path()).await;
    let accepted = initial_launch::pending(&id).unwrap().unwrap();
    let revision = crate::plugin::registry_revision();
    let rows = Storage::open_unwatched("test").unwrap().load().unwrap();
    old.acp_supervisor
        .test_remove_worker("capacity-owner")
        .await;
    let (launcher, launches) = capture_launcher();
    let restarted = support::build_test_app_state_with_launcher(rows, launcher);
    support::refresh_canonical_metadata_for_test(&restarted).await;
    assert_ne!(old.runtime.epoch(), restarted.runtime.epoch());
    assert_eq!(
        crate::plugin::registry_revision(),
        revision,
        "numeric revision deliberately collides"
    );
    assert_eq!(
        accepted.acceptance.registry,
        crate::plugin::registry_identity()
    );
    let mut tick = Tick::default();
    tick.run(&restarted).await;
    assert_retained(&restarted, &id, &accepted_prompt).await;
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
    assert!(old_launches.lock().unwrap().is_empty());
    assert!(launches.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn initial_launch_failed_record_write_prevents_publication() {
    for mode in MODES {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let _failure = JournalMode::read_only();
        let (status, _, body) = create(&state, request(&state, project.path(), mode)).await;
        assert!(
            !status.is_success(),
            "failed admission write published, {mode:?}: {body}"
        );
        support::drain_runtime_work_for_test(&state).await;
        assert!(state.instances.read().await.is_empty());
        assert!(Storage::open_unwatched("test")
            .unwrap()
            .load()
            .unwrap()
            .is_empty());
        assert!(launches.lock().unwrap().is_empty());
        assert!(terminal_births(home.path()).is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn initial_launch_failed_clear_keeps_automatic_and_queue_startup_fenced() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let runner = home.path().join("bin/first-start-runner");
    let births = home.path().join("runner-births");
    std::fs::write(
        &runner,
        format!("#!/bin/sh\ntouch '{}'\n", births.display()),
    )
    .unwrap();
    executable(&runner);
    let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let state = state_with_launcher(Arc::new({
        let launches = launches.clone();
        move |config, id| {
            launches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let runner = runner.clone();
            Box::pin(async move {
                crate::acp::acp_client::AcpClient::spawn_with_test_runner(config, id, runner).await
            })
        }
    }))
    .await;
    let project = tempfile::tempdir().unwrap();
    let (id, accepted_prompt) = deferred(&state, project.path()).await;
    let accepted = initial_launch::pending(&id).unwrap().unwrap();
    state
        .acp_supervisor
        .test_remove_worker("capacity-owner")
        .await;
    install_version("B");
    let failure = JournalMode::read_only();
    let refused = start_action(&state, &id, StartAction::AcpStart).await;
    assert!(
        !refused.status().is_success(),
        "clear failure must refuse explicit Start admission"
    );
    let body = axum::body::to_bytes(refused.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body);
    assert!(
        body.contains("first-start approval is unreadable"),
        "{body}"
    );
    let launch_count = || launches.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(launch_count(), 1);
    assert!(!births.exists());
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
    let storage = Storage::open_unwatched("test").unwrap();
    storage
        .update(|rows, _| {
            let row = rows.iter_mut().find(|row| row.id == id).unwrap();
            row.status = Status::Idle;
            row.queued_prompts.push(queued_prompt());
            Ok(())
        })
        .unwrap();
    // The disk reload is the normal publication route, not a second in-memory-only row.
    support::accept_runtime_read_cache_for_test(&state).await;
    let mut tick = Tick::default();
    tick.run(&state).await;
    state.session_service.drain_queued_prompts_once(&id).await;
    support::drain_runtime_work_for_test(&state).await;
    assert_eq!(launch_count(), 1);
    assert!(!births.exists());
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
    assert_eq!(disk_row(&id).queued_prompts[0].text, "queued while busy");
    assert_eq!(prompt(&disk_row(&id)), accepted_prompt);
    drop(failure);
    Tick::default().run(&state).await;
    support::drain_runtime_work_for_test(&state).await;
    assert_eq!(
        launch_count(),
        1,
        "restoring writability is not explicit consent"
    );
    assert!(!births.exists());
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
}

#[tokio::test]
#[serial]
async fn initial_launch_missing_or_malformed_journal_never_becomes_an_unbound_start() {
    for malformed in [false, true] {
        let home = crate::session::test_support::isolate_app_dir();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        let _tools = install_tools(home.path());
        install_version("A");
        let (state, launches) = state().await;
        let project = tempfile::tempdir().unwrap();
        let (id, accepted_prompt) = deferred(&state, project.path()).await;
        state
            .acp_supervisor
            .test_remove_worker("capacity-owner")
            .await;
        let journal = crate::session::get_app_dir()
            .unwrap()
            .join("initial-launch-admissions.json");
        let accepted_bytes = std::fs::read(&journal).unwrap();
        if malformed {
            std::fs::write(&journal, b"{not a journal").unwrap();
        } else {
            std::fs::remove_file(&journal).unwrap();
        }
        Tick::default().run(&state).await;
        state.session_service.drain_pending_initial_turn(&id).await;
        support::drain_runtime_work_for_test(&state).await;
        assert!(launches.lock().unwrap().is_empty(), "malformed={malformed}");
        assert_eq!(prompt(&disk_row(&id)), accepted_prompt);
        assert!(initial_launch::pending(&id).is_err());
        std::fs::write(&journal, &accepted_bytes).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(initial_launch::pending(&id).unwrap().is_some());
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_restart_can_attach_a_proven_live_worker_without_spawning() {
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    crate::server::managed::with_managed(move |scope| {
        Box::pin(async move {
            let live = crate::server::test_support::managed_control_session(
                scope,
                "initial-launch-attach",
                "claude",
                None,
            )
            .await;
            let id = live.id().to_owned();
            // The harness asserts the same runner and receipt after the reconciler attaches.
            scope
                .reconcile_after(live.client, |state, id| async move {
                    let generation = row(&state, &id).await.lifecycle_generation;
                    let stale = initial_launch::Acceptance::capture("replaced-daemon");
                    initial_launch::record(&id, generation, &stale).unwrap();
                    Tick::default().run(&state).await;
                })
                .await;
            assert!(initial_launch::pending(&id).unwrap().is_none());
        })
    })
    .await;
}

#[tokio::test]
#[serial]
async fn initial_launch_unrelated_generation_cannot_forget_a_pending_create() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (state, launches) = state().await;
    let project = tempfile::tempdir().unwrap();
    let (id, accepted_prompt) = deferred(&state, project.path()).await;
    let accepted = initial_launch::pending(&id).unwrap().unwrap();
    let unrelated = accepted.generation + 1;
    initial_launch::forget(&id, unrelated).unwrap();
    initial_launch::complete(&id, unrelated).unwrap();
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
    let storage = Storage::open_unwatched("test").unwrap();
    storage
        .update(|rows, _| {
            let row = rows.iter_mut().find(|row| row.id == id).unwrap();
            row.lifecycle_generation = unrelated;
            row.rebase_acp_generation(&storage)?;
            Ok(())
        })
        .unwrap();
    support::accept_runtime_read_cache_for_test(&state).await;
    state
        .acp_supervisor
        .test_remove_worker("capacity-owner")
        .await;
    Tick::default().run(&state).await;
    support::drain_runtime_work_for_test(&state).await;
    assert!(launches.lock().unwrap().is_empty());
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
    assert_eq!(prompt(&disk_row(&id)), accepted_prompt);
}
