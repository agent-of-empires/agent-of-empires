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
    // Answers as tmux does with no server, so teardown can prove there is nothing to kill.
    let tmux = format!(
        "{}\necho 'no server running on /fixture' >&2\nexit 1\n",
        script.trim_end_matches("exit 1\n")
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
    let (launcher, launches) = capture_launcher();
    let state = support::build_test_app_state_with_launcher(Vec::new(), launcher);
    support::refresh_canonical_metadata_for_test(&state).await;
    (state, launches)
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
    assert!(
        state
            .acp_event_store
            .replay_from(id, 0)
            .iter()
            .any(|(_, event)| { matches!(event, crate::acp::Event::AgentStartupError { .. }) }),
        "retained failed startup needs visible evidence",
    );
    assert!(
        state
            .acp_event_store
            .replay_from(id, 0)
            .iter()
            .all(|(_, event)| { !matches!(event, crate::acp::Event::UserPromptSent { .. }) }),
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
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o600));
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

struct HookRelease(PathBuf);

impl Drop for HookRelease {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, b"");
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
        } else {
            tick.run(&state).await;
            until(|| async { !launches.lock().unwrap().is_empty() }).await;
        }
        assert!(initial_launch::pending(&id).unwrap().is_none(), "{mode:?}");
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_capacity_refusal_preserves_approval_until_an_admitted_explicit_start() {
    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (state, launches) = state().await;
    let project = tempfile::tempdir().unwrap();
    let (id, accepted_prompt) = deferred(&state, project.path()).await;
    let accepted = initial_launch::pending(&id).unwrap().unwrap();
    install_version("B");
    let refusal = trigger_resume_background(
        &state.session_service,
        &id,
        ResumeAuthority::Explicit,
        LaunchOrigin::Interactive,
    )
    .await;
    assert!(matches!(refusal, Err(SupervisorError::CapacityFull { .. })));
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
    state
        .acp_supervisor
        .test_remove_worker("capacity-owner")
        .await;
    let mut tick = Tick::default();
    tick.run(&state).await;
    assert_retained(&state, &id, &accepted_prompt).await;
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
    assert!(launches.lock().unwrap().is_empty());
    // The Start button's route.
    super::api::spawn_acp(
        State(state.clone()),
        axum::extract::Path(id.clone()),
        Ok(axum::Json(serde_json::from_value(json!({})).unwrap())),
    )
    .await;
    until(|| async { !launches.lock().unwrap().is_empty() }).await;
    until(|| async {
        state.acp_supervisor.worker_state(&id).await == crate::daemon::AcpWorkerState::Absent
    })
    .await;
    assert!(initial_launch::pending(&id).unwrap().is_none());
    // The failing fixture launch also takes its `neutral_boot` retry: both use the new setup.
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
            Some("B")
        );
    }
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
    let (state, launches) = state().await;
    let project = tempfile::tempdir().unwrap();
    let (id, accepted_prompt) = deferred(&state, project.path()).await;
    let accepted = initial_launch::pending(&id).unwrap().unwrap();
    state
        .acp_supervisor
        .test_remove_worker("capacity-owner")
        .await;
    install_version("B");
    let failure = JournalMode::read_only();
    let refused = trigger_resume_background(
        &state.session_service,
        &id,
        ResumeAuthority::Explicit,
        LaunchOrigin::Interactive,
    )
    .await;
    assert!(
        refused.is_err(),
        "clear failure must refuse explicit admission"
    );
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
    assert!(launches.lock().unwrap().is_empty());
    assert_eq!(initial_launch::pending(&id).unwrap().unwrap(), accepted);
    assert_eq!(disk_row(&id).queued_prompts[0].text, "queued while busy");
    assert_eq!(prompt(&disk_row(&id)), accepted_prompt);
    drop(failure);
    Tick::default().run(&state).await;
    support::drain_runtime_work_for_test(&state).await;
    assert!(
        launches.lock().unwrap().is_empty(),
        "restoring writability is not explicit consent"
    );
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

/// The stand-in owns its own process group so even a failed attach can never signal
/// the test runner. Its open stdin, rather than a timed sleep, controls its lifetime.
struct StandInRunner(std::process::Child);

impl StandInRunner {
    fn new() -> Self {
        use std::os::unix::process::CommandExt;
        Self(
            std::process::Command::new("/bin/cat")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .process_group(0)
                .spawn()
                .unwrap(),
        )
    }
}

impl Drop for StandInRunner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct ControlPeer(tokio::task::JoinHandle<()>);

impl Drop for ControlPeer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test]
#[serial]
async fn initial_launch_restart_can_attach_a_proven_live_worker_without_spawning() {
    use crate::acp::control_protocol::{self, ControlBody};
    use crate::process::worker_registry as registry;

    let home = crate::session::test_support::isolate_app_dir();
    let _registry = crate::plugin::ReloadRegistryOnDrop;
    let _tools = install_tools(home.path());
    install_version("A");
    let (old, old_launches) = state().await;
    let project = tempfile::tempdir().unwrap();
    old.acp_supervisor
        .test_insert_worker("capacity-owner")
        .await;
    let mut body = request(&old, project.path(), Mode::ExplicitStructured);
    body.as_object_mut().unwrap().remove("initial_prompt");
    let (status, _, body) = create(&old, body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    support::drain_runtime_work_for_test(&old).await;
    let accepted = initial_launch::pending(&id).unwrap().unwrap();
    old.acp_supervisor
        .test_remove_worker("capacity-owner")
        .await;

    let runner = StandInRunner::new();
    let socket = registry::socket_path_for(&id).unwrap();
    let control = crate::process::worker::control_socket_sibling(&socket);
    let listener = tokio::net::UnixListener::bind(control).unwrap();
    let mut record = registry::WorkerRecord::new(
        id.clone(),
        runner.0.id(),
        socket,
        "fixture-agent".into(),
        "fixture-agent".into(),
        project.path().to_path_buf(),
        None,
        Vec::new(),
        Vec::new(),
        Some("surviving-conversation".into()),
        Some("test".into()),
    );
    record.generation = 17;
    registry::save(&record).unwrap();
    assert!(
        registry::is_record_live(&record),
        "the attach proof requires a live runner"
    );
    let (resumed_tx, resumed_rx) = tokio::sync::oneshot::channel();
    let mut handshake = ControlPeer(tokio::spawn({
        let id = id.clone();
        async move {
            let (mut peer, _) = listener.accept().await.unwrap();
            control_protocol::write_frame(
                &mut peer,
                &ControlBody::Hello {
                    control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
                    session_id: id,
                },
            )
            .await
            .unwrap();
            let mut resumed_tx = Some(resumed_tx);
            while let Some(frame) = control_protocol::read_frame(&mut peer).await.unwrap() {
                let reply = match frame {
                    ControlBody::Attach { .. } => continue,
                    ControlBody::Initialize { .. } => ControlBody::Initialized {
                        result: json!({"protocolVersion": 1, "agentCapabilities": {}}),
                    },
                    ControlBody::ResumeSession => {
                        if let Some(tx) = resumed_tx.take() {
                            let _ = tx.send(());
                        }
                        ControlBody::SessionReady {
                            acp_session_id: "surviving-conversation".into(),
                            result: json!({}),
                            adapter_frames: 0,
                            turn_signals_kept: true,
                        }
                    }
                    frame => panic!("attach must resume the existing conversation: {frame:?}"),
                };
                control_protocol::write_frame(&mut peer, &reply)
                    .await
                    .unwrap();
            }
        }
    }));
    let (launcher, launches) = capture_launcher();
    let restarted = support::build_test_app_state_with_launcher(
        Storage::open_unwatched("test").unwrap().load().unwrap(),
        launcher,
    );
    support::refresh_canonical_metadata_for_test(&restarted).await;
    assert_ne!(restarted.runtime.epoch(), accepted.acceptance.daemon_epoch);
    // Also change the plugin: attachment observes the actual existing worker, not a
    // claim that today's definition can be used to manufacture an old acceptance.
    install_version("B");
    Tick::default().run(&restarted).await;
    tokio::time::timeout(DEADLINE, resumed_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        restarted.acp_supervisor.worker_state(&id).await,
        crate::daemon::AcpWorkerState::Running
    );
    assert!(initial_launch::pending(&id).unwrap().is_none());
    assert!(old_launches.lock().unwrap().is_empty());
    assert!(
        launches.lock().unwrap().is_empty(),
        "attachment must not manufacture a new worker"
    );
    assert_eq!(registry::load(&id).unwrap().unwrap().generation, 17);
    restarted.acp_supervisor.test_remove_worker(&id).await;
    handshake.0.abort();
    let _ = (&mut handshake.0).await;
    registry::retire_selected(&record).unwrap();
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
    Storage::open_unwatched("test")
        .unwrap()
        .update(|rows, _| {
            rows.iter_mut()
                .find(|row| row.id == id)
                .unwrap()
                .lifecycle_generation = unrelated;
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
