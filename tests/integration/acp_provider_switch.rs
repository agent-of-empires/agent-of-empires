//! A provider switch against a real Daemon: what its outcome records when the new
//! provider opens, refuses or never answers for the conversation.

use std::time::Duration;

#[path = "common/runtime.rs"]
mod runtime;
use runtime::shim_node;
#[path = "common/shim.rs"]
mod shim;
use shim::{shim_path, shim_ready};

mod managed_switch {
    use super::*;
    use agent_of_empires::acp::provider_switch::{
        ProviderSwitchOutcome, ProviderSwitchOutcomeState::*, ProviderSwitchReason,
    };

    use agent_of_empires::process::worker_registry;
    use agent_of_empires::session::{Instance, SandboxInfo, Status, View};
    use reqwest::StatusCode;
    use serde_json::{json, Value};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use tokio::process::{Child, Command};

    /// How the new provider's adapter answers `session/load`.
    #[derive(Clone, Copy, PartialEq)]
    enum Load {
        Opens,
        Refuses,
        Dies,
    }

    struct Fixture {
        home: crate::common::TestHome,
        project: PathBuf,
        paths: std::ffi::OsString,
        binary_dir: PathBuf,
        base: String,
        session: String,
        http: reqwest::Client,
        child: Option<Child>,
    }

    fn write_executable(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn shell_path(path: &Path) -> String {
        agent_of_empires::session::environment::shell_escape(&path.to_string_lossy())
    }

    impl Fixture {
        async fn start(sandboxed: bool, load: Load) -> Self {
            let home = crate::common::setup_temp_home();
            let project = home.path().join("project");
            let binary_dir = home.path().join("bin");
            std::fs::create_dir(&project).unwrap();
            std::fs::create_dir(&binary_dir).unwrap();
            let hooks = agent_of_empires::session::get_app_dir().unwrap();
            crate::common::disable_systemd_scopes(&hooks);
            agent_of_empires::session::config::update_app_state(|state| {
                state.has_acknowledged_agent_hooks = true;
            })
            .unwrap();
            let adapter = format!(
                "#!/bin/sh\ncase \"${{1-}}\" in --version|-v|version) echo 99.0.0; exit 0;; esac\nexport SHIM_LOAD_SESSION=1\nif [ -z \"${{CLAUDE_CODE_USE_VERTEX-}}\" ]; then\n export SHIM_LOAD_RECORD_FILE={} SHIM_LOAD_RELEASE_FILE={} SHIM_FAIL_SESSION_START={} SHIM_EXIT_ON_LOAD_SESSION={} SHIM_PROMPT_COMPLETION_RELEASE_FILE={}\nfi\nexec {} {}\n",
                shell_path(&home.path().join("load")), shell_path(&home.path().join("release")),
                u8::from(load == Load::Refuses), u8::from(load == Load::Dies),
                shell_path(&home.path().join("complete")),
                shell_path(shim_node().unwrap()), shell_path(&shim_path()),
            );
            write_executable(&binary_dir.join("claude-agent-acp"), &adapter);
            write_executable(
                &binary_dir.join("claude"),
                "#!/bin/sh\necho 'claude 99.0.0'\n",
            );
            let mut row = Instance::new("claude", project.to_str().unwrap());
            row.source_profile = "default".into();
            row.runtime = View::Structured;
            row.status = Status::Stopped;
            row.agent_name = Some("claude".into());
            row.agent_provider = Some("vertex".into());
            row.acp_session_id = Some("acp-old".into());
            row.acp_load_session_capable = Some(true);
            if sandboxed {
                Self::seed_sandbox(&home, &project, &binary_dir, &mut row);
            }
            let session = row.id.clone();
            agent_of_empires::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row],
            );
            let paths = std::env::join_paths(std::iter::once(binary_dir.clone()).chain(
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
            ))
            .unwrap();
            let mut fixture = Self {
                home,
                project,
                paths,
                binary_dir,
                session,
                child: None,
                base: String::new(),
                http: reqwest::Client::builder()
                    .timeout(Duration::from_secs(30))
                    .build()
                    .unwrap(),
            };
            fixture.serve().await;
            fixture
        }

        fn seed_sandbox(
            home: &crate::common::TestHome,
            project: &Path,
            bin: &Path,
            row: &mut Instance,
        ) {
            use agent_of_empires::session::{
                config::container_config::CURRENT_SANDBOX_STORE_GENERATION, ContainerRuntimeName,
            };
            let root = home.path();
            let docker = std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/fake-sandbox-runtime.sh"),
            )
            .unwrap();
            write_executable(
                &bin.join("docker"),
                &docker.replace("@ROOT@", &shell_path(root)),
            );
            let adapter = format!(
                "#!/bin/sh\n[ \"${{1##*/}}\" != built-original ] || export CLAUDE_CODE_USE_VERTEX=1\nshift\nexec {} \"$@\"\n",
                shell_path(&bin.join("claude-agent-acp")),
            );
            write_executable(&root.join("provider-adapter"), &adapter);
            let name = agent_of_empires::containers::DockerContainer::generate_name(&row.id);
            let original = root.join("resources/built-original");
            std::fs::create_dir_all(&original).unwrap();
            let generation = CURRENT_SANDBOX_STORE_GENERATION.to_string();
            let cwd = format!(
                "/workspace/{}",
                project.file_name().unwrap().to_string_lossy()
            );
            for (file, value) in [
                ("name", name.as_str()),
                ("generation", generation.as_str()),
                ("workdir", cwd.as_str()),
                ("agent", "claude"),
                ("fingerprint", ""),
                ("running", "true"),
                ("env", "ANTHROPIC_API_KEY=fixture-only\n"),
                ("shared", "/root/.claude/.credentials.json"),
            ] {
                std::fs::write(original.join(file), value).unwrap();
            }
            std::fs::write(root.join("next-id"), "built-target").unwrap();
            row.sandbox_store_generation = CURRENT_SANDBOX_STORE_GENERATION;
            row.sandbox_info = Some(SandboxInfo {
                enabled: true,
                container_id: Some("built-original".into()),
                image: "alpine:latest".into(),
                container_name: name,
                container_workdir: Some(cwd),
                provider: Some("vertex".into()),
                extra_env: Some(vec![
                    "ANTHROPIC_API_KEY=fixture-only".into(),
                    "ANTHROPIC_VERTEX_PROJECT_ID=fixture".into(),
                    "CLOUD_ML_REGION=fixture".into(),
                ]),
                custom_instruction: None,
                before_start_env: Vec::new(),
                before_start_hook_env: Vec::new(),
                workspace_root_identity: None,
            });
            agent_of_empires::session::config::update_config(|config| {
                config.sandbox.container_runtime = ContainerRuntimeName::Docker;
                config.acp.auto_install_adapters = false;
            })
            .unwrap();
        }

        async fn serve(&mut self) {
            let port = crate::common::pick_free_port();
            self.base = format!("http://127.0.0.1:{port}");
            let mut child = Command::new(env!("CARGO_BIN_EXE_aoe"))
                .args([
                    "serve",
                    "--no-open",
                    "--foreground",
                    "--no-auth",
                    "--behind-proxy",
                    "--allowed-host",
                    "127.0.0.1",
                    "--host",
                    "127.0.0.1",
                    "--port",
                    &port.to_string(),
                ])
                .current_dir(&self.project)
                .env("PATH", &self.paths)
                .env("AOE_ACP_ADAPTERS_DIR", &self.binary_dir)
                // The runner marks a completion it queued for a later Daemon.
                .env(
                    "AOE_E2E_PROMPT_COMPLETED_FILE",
                    self.home.path().join("completed"),
                )
                .env_remove("AOE_SERVE_PASSPHRASE")
                .env_remove("AOE_CITYHALL_MODE")
                .kill_on_drop(true)
                .spawn()
                .expect("spawn provider-switch fixture daemon");
            let ready = async {
                loop {
                    if self
                        .http
                        .get(format!("{}/api/sessions", self.base))
                        .send()
                        .await
                        .is_ok_and(|response| response.status().is_success())
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::select! {
                status = child.wait() => panic!("provider-switch fixture daemon exited: {status:?}"),
                ready = tokio::time::timeout(Duration::from_secs(15), ready) => ready.expect("provider-switch fixture daemon did not become ready"),
            }
            self.child = Some(child);
        }

        fn acp(&self) -> String {
            format!("{}/api/sessions/{}/acp", self.base, self.session)
        }

        fn switch(&self, id: &str) -> tokio::task::JoinHandle<reqwest::Result<reqwest::Response>> {
            let request = self
                .http
                .post(format!("{}/switch-provider", self.acp()))
                .json(&json!({"provider":"api", "switch_id":id}));
            tokio::spawn(request.send())
        }

        async fn outcome(&self, id: &str) -> ProviderSwitchOutcome {
            self.http
                .get(format!("{}/provider-switches/{id}", self.acp()))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap()
        }

        async fn load_waiting(
            &self,
            id: &str,
            switch: &mut tokio::task::JoinHandle<reqwest::Result<reqwest::Response>>,
        ) {
            let seen = self.home.path().join("load");
            let waiting = async {
                loop {
                    // The wire request can race the binding of the replacement's
                    // runner, which is the record's second revision.
                    if std::fs::read_to_string(&seen).is_ok_and(|line| line.starts_with("acp-old "))
                        && self.outcome(id).await.revision > 1
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::select! {
                result = switch => match result.unwrap() {
                    Ok(response) => panic!("switch ended before the load gate: {} {}", response.status(), response.text().await.unwrap()),
                    Err(error) => panic!("switch connection ended before the load gate: {error}"),
                },
                result = tokio::time::timeout(Duration::from_secs(15), waiting) => result.expect("replacement never installed while awaiting session/load"),
            }
        }

        fn release(&self) {
            std::fs::write(self.home.path().join("release"), "").unwrap();
        }

        fn stored(&self) -> Instance {
            agent_of_empires::server::test_support::load_instances_from_disk_for_test("default")
                .into_iter()
                .find(|row| row.id == self.session)
                .unwrap()
        }

        async fn stop(&self) {
            self.http
                .delete(self.acp())
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
        }

        async fn kill_daemon(&mut self) {
            self.child.take().unwrap().kill().await.unwrap();
        }

        fn container_exists(&self, id: &str) -> bool {
            self.home.path().join("resources").join(id).exists()
        }

        /// The row is on the new pick and refuses to run until it is recovered.
        fn assert_blocked_on_new_provider(&self) {
            let row = self.stored();
            assert_eq!(row.agent_provider.as_deref(), Some("api"));
            assert!(row.require_resolved_acp_selection().is_err());
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.release();
            _ = worker_registry::terminate(&self.session);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_provider_switch_stop_while_awaiting_assignment_is_interrupted() {
        if let Err(reason) = shim_ready() {
            eprintln!("skipping: {reason}");
            return;
        }
        let fixture = Fixture::start(false, Load::Opens).await;
        let id = uuid::Uuid::new_v4().to_string();
        let mut switch = fixture.switch(&id);
        fixture.load_waiting(&id, &mut switch).await;
        assert_eq!(fixture.outcome(&id).await.state, Switching);
        fixture.stop().await;
        assert!(!switch.await.unwrap().unwrap().status().is_success());
        let result = fixture.outcome(&id).await;
        assert_eq!(result.state, Interrupted);
        assert_eq!(result.reason, Some(ProviderSwitchReason::SessionStopped));
        assert!(!result.committed);
        // The load was issued, so its outcome is unknown.
        fixture.assert_blocked_on_new_provider();
        assert!(worker_registry::load(&fixture.session).unwrap().is_none());
    }

    /// The response the runner cached while no Daemon listened still names the
    /// real prompt it answers, so it confirms the switch.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_completion_cached_across_a_daemon_restart_validates_the_switch() {
        if let Err(reason) = shim_ready() {
            eprintln!("skipping: {reason}");
            return;
        }
        let mut fixture = Fixture::start(false, Load::Opens).await;
        fixture.release();
        let id = uuid::Uuid::new_v4().to_string();
        let response = fixture.switch(&id).await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let started = fixture.outcome(&id).await;
        assert_eq!(started.state, Pending);
        fixture
            .http
            .post(format!("{}/prompt", fixture.acp()))
            .json(&json!({"text":"a real message"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let recorded = async {
            while fixture.outcome(&id).await.revision == started.revision {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(15), recorded)
            .await
            .expect("the prompt was not recorded as a candidate");
        fixture.kill_daemon().await;
        std::fs::write(fixture.home.path().join("complete"), "").unwrap();
        let queued = async {
            while !fixture.home.path().join("completed").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(15), queued)
            .await
            .expect("the runner did not cache the completion");
        fixture.serve().await;
        let validated = async {
            while fixture.outcome(&id).await.state != Validated {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(15), validated)
            .await
            .expect("the cached completion did not validate the switch");
        fixture.stop().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_provider_switch_with_an_unknown_load_outcome_stays_blocked() {
        if let Err(reason) = shim_ready() {
            eprintln!("skipping: {reason}");
            return;
        }
        let fixture = Fixture::start(false, Load::Dies).await;
        fixture.release();
        let id = uuid::Uuid::new_v4().to_string();
        let response = fixture.switch(&id).await.unwrap().unwrap();
        assert!(!response.status().is_success());
        let result = fixture.outcome(&id).await;
        assert_eq!(result.state, Failed);
        assert_eq!(result.reason, Some(ProviderSwitchReason::SwitchFailed));
        assert!(!result.committed);
        fixture.assert_blocked_on_new_provider();
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_refused_load_restores_the_old_provider_and_stays_out_of_the_transcript() {
        if let Err(reason) = shim_ready() {
            eprintln!("skipping: {reason}");
            return;
        }
        let fixture = Fixture::start(false, Load::Refuses).await;
        let id = uuid::Uuid::new_v4().to_string();
        let mut switch = fixture.switch(&id);
        fixture.load_waiting(&id, &mut switch).await;
        fixture.release();
        let response = switch.await.unwrap().unwrap();
        assert!(!response.status().is_success());
        let body = response.text().await.unwrap();
        assert!(
            body.contains("The session stays on its current provider")
                && body.contains("has no login"),
            "{body}"
        );
        let result = fixture.outcome(&id).await;
        assert_eq!(result.state, Refused);
        assert_eq!(result.reason, Some(ProviderSwitchReason::LoadRefused));
        assert_eq!(result.context_reset, None);
        assert!(!result.committed);
        let history: Value = fixture
            .http
            .get(format!("{}/replay", fixture.acp()))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(history["frames"]
            .as_array()
            .unwrap()
            .iter()
            .all(|frame| frame["event"].get("AgentStartupError").is_none()));
        assert_eq!(fixture.stored().agent_provider.as_deref(), Some("vertex"));
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_managed_provider_switch_keeps_the_old_container_until_it_is_saved() {
        if let Err(reason) = shim_ready() {
            eprintln!("skipping: {reason}");
            return;
        }
        for (load, cutoff, disconnect) in [
            (Load::Opens, false, false),
            (Load::Refuses, false, false),
            (Load::Opens, true, false),
            (Load::Opens, false, true),
        ] {
            let fail = load == Load::Refuses;
            let mut fixture = Fixture::start(true, load).await;
            let id = uuid::Uuid::new_v4().to_string();
            let mut switch = fixture.switch(&id);
            fixture.load_waiting(&id, &mut switch).await;
            // A shell must not enter the container that a failed switch would remove.
            let shell = fixture
                .http
                .post(format!(
                    "{}/api/sessions/{}/container-terminal",
                    fixture.base, fixture.session
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(shell.status(), StatusCode::CONFLICT);
            assert!(
                fixture.container_exists("built-original")
                    && fixture.container_exists("built-target")
            );
            assert_eq!(
                fixture
                    .stored()
                    .sandbox_info
                    .unwrap()
                    .container_id
                    .as_deref(),
                Some("built-original")
            );
            if cutoff {
                fixture.kill_daemon().await;
                assert!(switch.await.unwrap().is_err());
                assert!(fixture.container_exists("built-original"));
                fixture.serve().await;
                let result = fixture.outcome(&id).await;
                assert_eq!(result.state, Interrupted);
                assert_eq!(
                    result.reason,
                    Some(ProviderSwitchReason::DaemonRestartDuringSwitch)
                );
                assert!(!result.committed);
                // The load may have happened: the pick stays, and asking for it
                // again changes nothing.
                fixture.assert_blocked_on_new_provider();
                let retry = uuid::Uuid::new_v4().to_string();
                let response = fixture.switch(&retry).await.unwrap().unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert_eq!(fixture.outcome(&id).await, result);
                assert!(fixture.container_exists("built-original"));
                assert_eq!(
                    fixture
                        .stored()
                        .sandbox_info
                        .unwrap()
                        .container_id
                        .as_deref(),
                    Some("built-original")
                );
            } else if disconnect {
                // The switch outlives its request.
                switch.abort();
                assert!(switch.await.unwrap_err().is_cancelled());
                fixture.release();
                let saved = async {
                    while fixture.outcome(&id).await.state != Pending
                        || fixture.container_exists("built-original")
                    {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(20), saved)
                    .await
                    .expect("the switch was not saved after its client left");
                assert!(fixture.container_exists("built-target"));
                assert_eq!(fixture.stored().agent_provider.as_deref(), Some("api"));
            } else {
                fixture.release();
                let response = switch.await.unwrap().unwrap();
                let status = response.status();
                assert_eq!(
                    status == StatusCode::OK,
                    !fail,
                    "{}",
                    response.text().await.unwrap()
                );
                let (kept, removed, provider, state) = if fail {
                    ("built-original", "built-target", "vertex", Refused)
                } else {
                    ("built-target", "built-original", "api", Pending)
                };
                assert!(fixture.container_exists(kept) && !fixture.container_exists(removed));
                let stored = fixture.stored();
                assert_eq!(
                    stored.sandbox_info.unwrap().container_id.as_deref(),
                    Some(kept)
                );
                assert_eq!(stored.agent_provider.as_deref(), Some(provider));
                assert_eq!(fixture.outcome(&id).await.state, state);
            }
            // A cut-off switch is blocked; the fixture's drop ends its runner.
            if !cutoff {
                fixture.stop().await;
            }
        }
    }
}

/// The HTTP receipt is read before a real prompt is submitted to the managed runner.
/// The CLI follows only that receipt; no fabricated event or replay can settle it.
#[tokio::test]
#[serial_test::serial]
async fn a_provider_switch_reports_a_refused_conversation_without_resetting_it() {
    use agent_of_empires::acp::provider_switch::{
        ProviderSwitchOutcome, ProviderSwitchOutcomeState::*,
    };
    use agent_of_empires::session::{Instance, Status, View};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;

    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }
    let node = shim_node().unwrap();
    let shim = shim_path();
    for (refuse_load, prompt, expected) in [
        (true, "", Refused),
        (false, "REFUSE_RESUMED_SESSION", Refused),
        (false, "a real message", Validated),
    ] {
        let home = crate::common::setup_temp_home();
        let project = home.path().join("project");
        let adapters = home.path().join("bin");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&adapters).unwrap();
        let adapter = adapters.join("claude-agent-acp");
        std::fs::write(&adapter, format!(
            "#!/bin/sh\ncase \"$1\" in --version|-v|version) echo 99.0.0; exit 0;; esac\nexport SHIM_LOAD_SESSION=1\n[ \"${{CLAUDE_CODE_USE_VERTEX-}}\" != 1 ] || export SHIM_REFUSE_LOAD_SESSION={}\nexec '{}' '{}'\n",
            u8::from(refuse_load), node.display(), shim.display(),
        )).unwrap();
        std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o700)).unwrap();
        let claude = adapters.join("claude");
        std::fs::write(&claude, "#!/bin/sh\nprintf 'claude 99.0.0\\n'\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
        let paths = std::env::join_paths(std::iter::once(adapters.clone()).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
        ))
        .unwrap();
        let app_dir = agent_of_empires::session::get_app_dir().unwrap();
        crate::common::disable_systemd_scopes(&app_dir);
        agent_of_empires::session::config::update_app_state(|state| {
            state.has_acknowledged_agent_hooks = true;
        })
        .unwrap();
        let mut row = Instance::new("claude", project.to_str().unwrap());
        row.source_profile = "default".into();
        row.runtime = View::Structured;
        row.status = Status::Stopped;
        row.agent_name = Some("claude".into());
        row.acp_session_id = Some("acp-old".into());
        row.acp_load_session_capable = Some(true);
        let session = row.id.clone();
        agent_of_empires::server::test_support::seed_instances_on_disk_for_test(
            "default",
            vec![row],
        );
        let port = crate::common::pick_free_port();
        let base = format!("http://127.0.0.1:{port}");
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_aoe"))
            .args([
                "serve",
                "--no-open",
                "--foreground",
                "--no-auth",
                "--behind-proxy",
                "--allowed-host",
                "127.0.0.1",
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .env("PATH", paths)
            .env("AOE_ACP_ADAPTERS_DIR", &adapters)
            .env_remove("AOE_SERVE_PASSPHRASE")
            .env_remove("AOE_CITYHALL_MODE")
            .env_remove("CLAUDE_CODE_USE_BEDROCK")
            .env_remove("CLAUDE_CODE_USE_VERTEX")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn provider-switch fixture daemon");
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();
        let ready = async {
            loop {
                if http
                    .get(format!("{base}/api/sessions"))
                    .send()
                    .await
                    .is_ok_and(|response| response.status().is_success())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            status = daemon.wait() => panic!("provider-switch fixture daemon exited: {status:?}"),
            ready = tokio::time::timeout(Duration::from_secs(15), ready) => ready.expect("provider-switch fixture daemon did not become ready"),
        }
        let acp = format!("{base}/api/sessions/{session}/acp");
        let cli = |args: &[&str]| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_aoe"));
            command
                .arg("acp")
                .args(args)
                .env("AOE_DAEMON_URL", &base)
                .env_remove("AOE_DAEMON_TOKEN")
                .env_remove("AOE_DAEMON_PASSPHRASE")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            command
        };
        let stored = || {
            agent_of_empires::server::test_support::load_instances_from_disk_for_test("default")
                .into_iter()
                .find(|row| row.id == session)
                .unwrap()
        };
        if refuse_load {
            let output = tokio::time::timeout(
                Duration::from_secs(30),
                cli(&["switch-provider", &session, "vertex", "--json"]).output(),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(output.status.code(), Some(1));
            let outcome: ProviderSwitchOutcome =
                serde_json::from_slice(&output.stdout).expect("one outcome line");
            assert_eq!(outcome.state, expected);
            assert!(!outcome.committed);
            assert_eq!(outcome.context_reset, None);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("new provider refused"), "{stderr}");
            assert!(
                stderr.contains("stays on its previous provider"),
                "{stderr}"
            );
            assert_eq!(stored().agent_provider, None);
            assert_eq!(stored().acp_session_id.as_deref(), Some("acp-old"));
            http.delete(&acp)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            daemon.kill().await.unwrap();
            continue;
        }
        let switch_id = uuid::Uuid::new_v4().to_string();
        let response = http
            .post(format!("{acp}/switch-provider"))
            .json(&serde_json::json!({"provider":"vertex", "switch_id":switch_id}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body: serde_json::Value = response.json().await.unwrap();
        assert_eq!(status, 200, "provider switch response: {body}");
        assert_eq!(body["context_reset"], false, "nothing resets at startup");
        let initial: ProviderSwitchOutcome =
            serde_json::from_value(body["outcome"].clone()).unwrap();
        assert_eq!(initial.state, Pending);
        assert!(initial.committed);
        let receipt = format!("{acp}/provider-switches/{switch_id}");
        let latest = format!("{acp}/provider-switches/latest");
        let get = |url: String| {
            let http = http.clone();
            async move {
                http.get(url)
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json::<ProviderSwitchOutcome>()
                    .await
                    .unwrap()
            }
        };
        assert_eq!(get(latest.clone()).await, initial);

        let mut follower = cli(&[
            "provider-switch-outcome",
            &session,
            &switch_id,
            "--follow",
            "--json",
        ])
        .spawn()
        .unwrap();
        let mut lines = BufReader::new(follower.stdout.take().unwrap()).lines();
        let next = |mut lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>| async {
            let line = tokio::time::timeout(Duration::from_secs(15), lines.next_line())
                .await
                .expect("CLI outcome deadline")
                .unwrap()
                .expect("CLI closed before outcome");
            (
                serde_json::from_str::<ProviderSwitchOutcome>(&line).unwrap(),
                lines,
            )
        };
        let (seen, output) = next(lines).await;
        lines = output;
        assert_eq!(seen, initial);
        http.post(format!("{acp}/prompt"))
            .json(&serde_json::json!({"text":prompt}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        loop {
            let (seen, output) = next(lines).await;
            lines = output;
            if seen.state.is_terminal() {
                assert_eq!(seen.state, expected);
                assert!(seen.revision > initial.revision);
                assert_eq!(seen, get(receipt.clone()).await);
                break;
            }
        }
        let output = tokio::time::timeout(Duration::from_secs(15), follower.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(i32::from(expected == Refused)));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.contains("new provider refused"),
            expected == Refused,
            "{stderr}"
        );
        let durable = get(receipt).await;
        assert_eq!(durable.state, expected);
        assert!(durable.committed);
        assert_eq!(
            durable.context_reset,
            (expected == Validated).then_some(false)
        );
        assert_eq!(get(latest).await, durable);
        assert_eq!(stored().agent_provider.as_deref(), Some("vertex"));
        let history: serde_json::Value = http
            .get(format!("{acp}/replay"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(history["frames"]
            .as_array()
            .unwrap()
            .iter()
            .all(|frame| frame["event"].get("SessionContextReset").is_none()));
        http.delete(&acp)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        daemon.kill().await.unwrap();
    }
}
