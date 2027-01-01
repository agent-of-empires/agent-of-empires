//! A session's provider pick has to reach the adapter process on every
//! establish path, and it has to win.
//!
//! The pick travels as the Claude routing flags `CLAUDE_CODE_USE_BEDROCK` and
//! `CLAUDE_CODE_USE_VERTEX`. Two layers already claim those names: the host
//! environment aoe inherits, and trusted `Config.environment`, which
//! `apply_stdio_env` applies last precisely so it outranks request-sourced
//! env. A pick carried on either of those loses, so it rides its own
//! `SpawnConfig::provider_routing` layer applied after both. These tests drive
//! the real `AcpClient` against the test shim and read back the variables the
//! shim process actually received.

use std::collections::HashMap;
use std::time::Duration;

use agent_of_empires::acp::acp_client::{AcpClient, SpawnConfig};
use agent_of_empires::acp::agent_registry::AgentSpec;
use agent_of_empires::acp::state::{AcpSessionId, Event};

use crate::common::{shim_path, shim_ready, EnvGuard};

/// The flags the bundled Claude providers declare, restated here because the
/// crate does not export them. Its own table test covers the mapping; what this
/// file is for is where the pairs land in the env layering.
fn routing_for(provider: Option<&str>) -> Vec<(String, String)> {
    let (bedrock, vertex) = match provider {
        Some("api") => ("", ""),
        Some("bedrock") => ("1", ""),
        Some("vertex") => ("", "1"),
        _ => return Vec::new(),
    };
    vec![
        ("CLAUDE_CODE_USE_BEDROCK".to_string(), bedrock.to_string()),
        ("CLAUDE_CODE_USE_VERTEX".to_string(), vertex.to_string()),
    ]
}

fn spawn_config(
    record_path: &std::path::Path,
    load_session: bool,
    provider: Option<&str>,
    host_environment: Vec<(String, String)>,
) -> SpawnConfig {
    let mut env = vec![(
        "SHIM_ENV_RECORD_FILE".to_string(),
        record_path.to_string_lossy().into_owned(),
    )];
    if load_session {
        env.push(("SHIM_LOAD_SESSION".into(), "1".into()));
    }
    SpawnConfig {
        launch_lease: None,
        wrapper_substitution: None,
        agent_key: "claude".into(),
        tool: "claude".into(),
        spec: AgentSpec {
            command: crate::common::shim_node()
                .expect("shim prerequisite")
                .to_string_lossy()
                .into_owned(),
            args: vec![shim_path().to_string_lossy().to_string()],
            description: "provider-routing shim".into(),
            env_allowlist: None,
            plugin_env: None,
            plugin_adapter: None,
        },
        cwd: std::env::temp_dir(),
        config_path: std::env::temp_dir(),
        additional_dirs: vec![],
        provider_env: env,
        host_environment,
        default_effort_explicit: false,
        default_model_config: Default::default(),
        default_effort: None,
        default_mode: None,
        default_model: None,
        socket_path: None,
        stored_acp_session_id: load_session.then(|| "stored-provider".to_string()),
        fork_from: None,
        seed_history_replay: false,
        require_load: false,
        prior_conversation: false,
        logged_subagents: Default::default(),
        generation: 0,
        artifact_dir: None,
        proxy: None,
        degraded: None,
        execution: None,
        adapter_compat: None,
        admitted: None,
        command_override: None,
        sandbox_info: None,
        workspace_info: None,
        source_profile: None,
        mcp_servers: Vec::new(),
        claude_store_pin: None,
        base_host_environment: vec![],
        provider_routing: routing_for(provider),
        agent_providers: Vec::new(),
        mcp_credentials: Default::default(),
    }
}

/// The handshake is complete once a prompt round-trips, and the shim records
/// its environment at startup, so the record is written by then.
async fn run(config: SpawnConfig, label: &str) {
    let mut client = AcpClient::spawn(config, AcpSessionId(label.into()))
        .await
        .unwrap_or_else(|e| panic!("{label}: spawn shim: {e}"));
    client
        .send_prompt("hello", &[])
        .await
        .expect("send_prompt should reach the shim");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), client.next_event()).await {
            Ok(Some(Event::Stopped { .. })) => {
                let _ = client.shutdown().await;
                return;
            }
            Ok(None) => panic!("{label}: ACP event stream closed before prompt completion"),
            Ok(Some(_)) => continue,
            Err(_) => continue,
        }
    }
    panic!("{label}: prompt did not complete after the handshake");
}

/// `None` for a variable the shim never saw, so "unset" stays distinguishable
/// from "set to empty", which is how a pick turns a provider off.
fn recorded(path: &std::path::Path) -> HashMap<String, Option<String>> {
    let raw = std::fs::read_to_string(path).expect("shim should record its environment");
    let first = raw.lines().next().expect("at least one record line");
    serde_json::from_str(first).expect("record line is JSON")
}

#[cfg(all(unix, debug_assertions))]
mod managed_switch {
    use super::*;
    use agent_of_empires::acp::provider_switch::{
        ProviderSwitchOutcome, ProviderSwitchOutcomeState::*, ProviderSwitchReason,
    };
    use agent_of_empires::containers::{ContainerRuntime, RuntimeExecutionSnapshot};
    use agent_of_empires::process::worker_registry;
    use agent_of_empires::session::{ContainerRuntimeName, Instance, SandboxInfo, Status, View};
    use reqwest::StatusCode;
    use serde_json::{json, Value};
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use tokio::process::{Child, Command};

    const ORIGINAL_ID: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const TARGET_ID: &str = "2222222222222222222222222222222222222222222222222222222222222222";
    const NEXT_ID: &str = "3333333333333333333333333333333333333333333333333333333333333333";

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
        async fn start(runtime: Option<ContainerRuntimeName>, fail: bool) -> Self {
            let mut home = crate::common::setup_temp_home();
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
                "#!/bin/sh\ncase \"${{1-}}\" in --version|-v|version) echo 99.0.0; exit 0;; esac\nexport SHIM_LOAD_SESSION=1\nif [ -z \"${{CLAUDE_CODE_USE_VERTEX-}}\" ]; then\n export SHIM_LOAD_RECORD_FILE={} SHIM_LOAD_RELEASE_FILE={} SHIM_FAIL_SESSION_START={}\nfi\nexec {} {}\n",
                shell_path(&home.path().join("load")), shell_path(&home.path().join("release")), u8::from(fail),
                shell_path(crate::common::shim_node().unwrap()), shell_path(&shim_path()),
            );
            write_executable(&binary_dir.join("claude-agent-acp"), &adapter);
            write_executable(
                &binary_dir.join("claude"),
                "#!/bin/sh\necho 'claude 99.0.0'\n",
            );
            let mut row = Instance::new("claude", project.to_str().unwrap());
            row.source_profile = "default".into();
            row.view = View::Structured;
            row.status = Status::Stopped;
            row.agent_name = Some("claude".into());
            row.agent_provider = Some("vertex".into());
            // The Apple case starts with a saved guest but no selected ACP conversation.
            if runtime != Some(ContainerRuntimeName::AppleContainer) {
                row.acp_session_id = Some("acp-old".into());
                row.acp_load_session_capable = Some(true);
            }
            let paths = std::env::join_paths(std::iter::once(binary_dir.clone()).chain(
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
            ))
            .unwrap();
            if let Some(runtime) = runtime {
                // Isolate Docker discovery even for the Apple daemon's startup migrations.
                let endpoint = format!("unix://{}/.docker/run/docker.sock", home.path().display());
                home.env.set("DOCKER_HOST", &endpoint);
                home.env.set("DOCKER_CONTEXT", "");
                Self::seed_sandbox(&home, &project, &binary_dir, &mut row, runtime);
                let mut env = crate::common::EnvGuard::new(&[]);
                env.set("PATH", &paths);
                let snapshot = match runtime {
                    ContainerRuntimeName::Docker => {
                        let snapshot =
                            RuntimeExecutionSnapshot::capture(&ContainerRuntime::docker()).unwrap();
                        assert_eq!(snapshot.program, binary_dir.join("docker"));
                        assert_eq!(snapshot.endpoint, endpoint);
                        snapshot
                    }
                    ContainerRuntimeName::AppleContainer => {
                        let saved_bin = home.path().join("saved");
                        std::fs::create_dir(&saved_bin).unwrap();
                        let saved_cli = saved_bin.join("container");
                        write_executable(
                            &saved_cli,
                            &format!(
                                "#!/bin/sh\nset -eu\nprintf '%s|%s\\n' \"$(pwd -P)\" \"$*\" >> {}\nexec {} \"$@\"\n",
                                shell_path(&home.path().join("saved-calls")),
                                shell_path(&binary_dir.join("container")),
                            ),
                        );
                        let saved_path = std::env::join_paths(
                            std::iter::once(saved_bin).chain(std::env::split_paths(&paths)),
                        )
                        .unwrap();
                        env.set("PATH", &saved_path);
                        let snapshot =
                            RuntimeExecutionSnapshot::capture(&ContainerRuntime::apple_container())
                                .unwrap();
                        assert_eq!(snapshot.program, saved_cli);
                        assert_eq!(snapshot.endpoint, "local://apple-container");
                        snapshot
                    }
                    ContainerRuntimeName::Podman => unreachable!("no managed Podman fixture"),
                };
                row.sandbox_pin = Some(
                    serde_json::from_value(json!({
                        "runtime": snapshot,
                        "container_id": row.sandbox_info.as_ref().unwrap().container_id,
                    }))
                    .unwrap(),
                );
            }
            let session = row.id.clone();
            agent_of_empires::server::test_support::seed_instances_on_disk_for_test(
                "default",
                vec![row],
            );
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
            runtime: ContainerRuntimeName,
        ) {
            use agent_of_empires::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION;
            let apple = runtime == ContainerRuntimeName::AppleContainer;
            let root = home.path();
            let docker = std::fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/fake-sandbox-runtime.sh"),
            )
            .unwrap();
            let facade = docker.replace("@ROOT@", &shell_path(root));
            write_executable(&bin.join("docker"), &facade);
            if apple {
                write_executable(&bin.join("container"), &facade);
            }
            let adapter = format!(
                "#!/bin/sh\n[ \"${{1##*/}}\" != {ORIGINAL_ID} ] || export CLAUDE_CODE_USE_VERTEX=1\nshift\nexec {} \"$@\"\n",
                shell_path(&bin.join("claude-agent-acp")),
            );
            write_executable(&root.join("provider-adapter"), &adapter);
            let name = agent_of_empires::containers::DockerContainer::generate_name(&row.id);
            let original_id = if apple { &name } else { ORIGINAL_ID };
            let original = root.join("resources").join(original_id);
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
                (
                    "env",
                    if apple {
                        "ANTHROPIC_API_KEY=fixture-only\nCLAUDE_CODE_USE_VERTEX=1\nCLAUDE_CODE_USE_BEDROCK=\n"
                    } else {
                        "ANTHROPIC_API_KEY=fixture-only\n"
                    },
                ),
                ("shared", "/root/.claude/.credentials.json"),
            ] {
                std::fs::write(original.join(file), value).unwrap();
            }
            std::fs::write(root.join("next-id"), if apple { &name } else { TARGET_ID }).unwrap();
            row.sandbox_store_generation = CURRENT_SANDBOX_STORE_GENERATION;
            row.sandbox_info = Some(SandboxInfo {
                enabled: true,
                container_id: Some(original_id.into()),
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
                config.sandbox.container_runtime = runtime;
                config.acp.auto_install_adapters = false;
            })
            .unwrap();
            if apple {
                agent_of_empires::session::test_support::admit_sandbox_store(row);
            }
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
            switch: &mut tokio::task::JoinHandle<reqwest::Result<reqwest::Response>>,
        ) {
            let seen = self.home.path().join("load");
            let waiting = async {
                loop {
                    if std::fs::read_to_string(&seen).is_ok_and(|line| line.starts_with("acp-old "))
                    {
                        // The wire request can race before drain binding. This projection
                        // proves that the exact replacement was installed before Stop.
                        let history: Value = self
                            .http
                            .get(format!("{}/replay", self.acp()))
                            .send()
                            .await
                            .unwrap()
                            .error_for_status()
                            .unwrap()
                            .json()
                            .await
                            .unwrap();
                        if history["frames"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|frame| frame["event"].get("PromptCapabilities").is_some())
                        {
                            break;
                        }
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
            let response = self.http.delete(self.acp()).send().await.unwrap();
            assert!(
                response.status().is_success(),
                "{}: {}",
                response.status(),
                response.text().await.unwrap()
            );
        }

        async fn kill_daemon(&mut self) {
            self.child.take().unwrap().kill().await.unwrap();
        }

        fn container_exists(&self, id: &str) -> bool {
            self.home.path().join("resources").join(id).exists()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.release();
            let _ = worker_registry::terminate(&self.session);
        }
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_provider_switch_stop_while_awaiting_assignment_is_interrupted() {
        if let Err(reason) = shim_ready() {
            eprintln!("skipping: {reason}");
            return;
        }
        let fixture = Fixture::start(None, false).await;
        let id = uuid::Uuid::new_v4().to_string();
        let mut switch = fixture.switch(&id);
        fixture.load_waiting(&mut switch).await;
        assert_eq!(fixture.outcome(&id).await.state, Switching);
        fixture.stop().await;
        assert!(!switch.await.unwrap().unwrap().status().is_success());
        let result = fixture.outcome(&id).await;
        assert_eq!(result.state, Interrupted);
        assert_eq!(result.reason, Some(ProviderSwitchReason::SessionStopped));
        assert!(!result.committed);
        assert_eq!(fixture.stored().agent_provider.as_deref(), Some("vertex"));
        assert!(worker_registry::load(&fixture.session).unwrap().is_none());
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_provider_switch_startup_failure_stays_in_its_answer_and_receipt() {
        if let Err(reason) = shim_ready() {
            eprintln!("skipping: {reason}");
            return;
        }
        let fixture = Fixture::start(None, true).await;
        let id = uuid::Uuid::new_v4().to_string();
        let mut switch = fixture.switch(&id);
        fixture.load_waiting(&mut switch).await;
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
        assert_eq!(result.state, Failed);
        assert_eq!(result.reason, Some(ProviderSwitchReason::SwitchFailed));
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
    async fn apple_stop_then_manual_delete_allows_provider_switch() {
        if let Err(reason) = shim_ready() {
            eprintln!("skipping: {reason}");
            return;
        }
        let _auth = agent_of_empires::session::test_support::unset_claude_auth_routes();
        let fixture = Fixture::start(Some(ContainerRuntimeName::AppleContainer), false).await;
        let original = fixture.stored();
        let name = original
            .sandbox_info
            .as_ref()
            .unwrap()
            .container_name
            .clone();
        let pin = original.sandbox_pin.unwrap();
        let root = fixture.home.path();
        let saved_cli = root.join("saved/container");
        assert_eq!(pin.container_id, name);
        assert_eq!(pin.runtime.program, saved_cli);
        let guest = root.join("resources").join(&name);
        let sentinel = guest.join("outside-mount.txt");
        let backup = fixture.project.join("backup.txt");
        std::fs::write(&sentinel, b"keep these bytes").unwrap();
        let guest_env = || std::fs::read_to_string(guest.join("env")).unwrap();
        let running = || std::fs::read_to_string(guest.join("running")).unwrap();
        let env = guest_env();
        assert!(env.lines().any(|entry| entry == "CLAUDE_CODE_USE_VERTEX=1"));
        assert!(env.lines().any(|entry| entry == "CLAUDE_CODE_USE_BEDROCK="));

        let refused_id = uuid::Uuid::new_v4().to_string();
        let refused = fixture.switch(&refused_id).await.unwrap().unwrap();
        assert!(!refused.status().is_success());
        let body = refused.text().await.unwrap();
        assert!(
            body.contains("stop the session, remove the container"),
            "{body}"
        );
        assert!(body.contains(&name), "{body}");
        assert_eq!(fixture.stored().agent_provider.as_deref(), Some("vertex"));
        assert_eq!(running(), "true");

        let route_log = root.join("saved-calls");
        std::fs::write(&route_log, "").unwrap();
        let response = fixture
            .http
            .post(format!(
                "{}/api/sessions/{}/stop",
                fixture.base, fixture.session
            ))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        assert!(
            status.is_success(),
            "{status}: {}",
            response.text().await.unwrap()
        );
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let cwd = cwd.display();
        assert_eq!(
            std::fs::read_to_string(route_log).unwrap(),
            format!("{cwd}|inspect {name}\n{cwd}|stop -t 5 {name}\n{cwd}|inspect {name}\n")
        );
        let stopped = fixture.stored();
        assert_eq!(stopped.status, Status::Stopped);
        assert!(stopped.lifecycle_generation > original.lifecycle_generation);
        assert_eq!(stopped.sandbox_pin.as_ref(), Some(&pin));
        assert!(stopped.sandbox_cleanup.is_none());
        assert_eq!(running(), "false");
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep these bytes");
        std::fs::copy(&sentinel, &backup).unwrap();

        // This is the user's explicit deletion, not a cleanup Retry or an automatic replacement.
        let deleted = Command::new(&saved_cli)
            .args(["delete", &name])
            .output()
            .await
            .unwrap();
        assert!(deleted.status.success(), "{deleted:?}");
        assert!(!guest.exists());
        let switch_id = uuid::Uuid::new_v4().to_string();
        let response = fixture.switch(&switch_id).await.unwrap().unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            response.text().await.unwrap()
        );
        let outcome = fixture.outcome(&switch_id).await;
        assert!(outcome.committed);
        let successor = fixture.stored();
        assert_eq!(successor.agent_provider.as_deref(), Some("api"));
        assert!(successor
            .acp_session_id
            .as_deref()
            .is_some_and(|id| id.starts_with("shim-")));
        let sandbox = successor.sandbox_info.unwrap();
        assert_eq!(sandbox.provider.as_deref(), Some("api"));
        assert_eq!(sandbox.container_id.as_deref(), Some(name.as_str()));
        assert!(successor.sandbox_cleanup.is_none());
        let successor = successor.sandbox_pin.unwrap();
        assert_ne!(successor, pin);
        assert_eq!(successor.container_id, name);
        assert_eq!(
            successor.runtime.program,
            fixture.binary_dir.join("container")
        );
        assert_eq!(successor.runtime.endpoint, pin.runtime.endpoint);
        assert!(!guest_env()
            .lines()
            .any(|entry| entry == "CLAUDE_CODE_USE_VERTEX=1"));
        assert_eq!(running(), "true");
        assert!(!sentinel.exists());
        assert_eq!(std::fs::read(backup).unwrap(), b"keep these bytes");
        fixture.stop().await;
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn a_managed_provider_switch_keeps_the_old_container_until_it_is_saved() {
        if let Err(reason) = shim_ready() {
            eprintln!("skipping: {reason}");
            return;
        }
        for (fail, cutoff, disconnect) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let mut fixture = Fixture::start(Some(ContainerRuntimeName::Docker), fail).await;
            let original_pin = fixture.stored().sandbox_pin.unwrap();
            assert_eq!(original_pin.container_id, ORIGINAL_ID);
            let id = uuid::Uuid::new_v4().to_string();
            let mut switch = fixture.switch(&id);
            fixture.load_waiting(&mut switch).await;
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
            assert!(fixture.container_exists(ORIGINAL_ID) && fixture.container_exists(TARGET_ID));
            assert_eq!(
                fixture
                    .stored()
                    .sandbox_info
                    .unwrap()
                    .container_id
                    .as_deref(),
                Some(ORIGINAL_ID)
            );
            if cutoff {
                fixture.kill_daemon().await;
                assert!(switch.await.unwrap().is_err());
                assert!(fixture.container_exists(ORIGINAL_ID));
                assert_eq!(fixture.stored().agent_provider.as_deref(), Some("vertex"));
                fixture.serve().await;
                let result = fixture.outcome(&id).await;
                assert_eq!(result.state, Interrupted);
                assert_eq!(
                    result.reason,
                    Some(ProviderSwitchReason::DaemonRestartDuringSwitch)
                );
                assert!(!result.committed);
                // A new explicit operation can finish after recovery without reusing the
                // interrupted attempt or leaving either predecessor container behind.
                fixture.release();
                std::fs::write(fixture.home.path().join("next-id"), NEXT_ID).unwrap();
                let retry = uuid::Uuid::new_v4().to_string();
                let response = fixture.switch(&retry).await.unwrap().unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::OK,
                    "{}",
                    response.text().await.unwrap()
                );
                assert_eq!(fixture.outcome(&id).await, result);
                assert_eq!(fixture.outcome(&retry).await.state, Pending);
                assert!(fixture.container_exists(NEXT_ID));
                assert!(
                    !fixture.container_exists(ORIGINAL_ID) && !fixture.container_exists(TARGET_ID)
                );
            } else if disconnect {
                // The switch outlives its request.
                switch.abort();
                assert!(switch.await.unwrap_err().is_cancelled());
                fixture.release();
                let saved = async {
                    while fixture.outcome(&id).await.state != Pending
                        || fixture.container_exists(ORIGINAL_ID)
                    {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(20), saved)
                    .await
                    .expect("the switch was not saved after its client left");
                assert!(fixture.container_exists(TARGET_ID));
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
                    (ORIGINAL_ID, TARGET_ID, "vertex", Failed)
                } else {
                    (TARGET_ID, ORIGINAL_ID, "api", Pending)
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
            let stored = fixture.stored();
            let retained = stored.sandbox_info.unwrap().container_id.unwrap();
            let pin = stored.sandbox_pin.unwrap();
            assert_eq!(pin.container_id, retained);
            assert_eq!(pin.runtime.endpoint, original_pin.runtime.endpoint);
            fixture.stop().await;
            assert_eq!(
                std::fs::read_to_string(
                    fixture
                        .home
                        .path()
                        .join("resources")
                        .join(retained)
                        .join("running")
                )
                .unwrap(),
                "false"
            );
        }
    }
}

/// The HTTP receipt is read before a real prompt is submitted to the managed runner.
/// The CLI follows only that receipt; no fabricated event or replay can settle it.
#[cfg(all(unix, debug_assertions))]
#[tokio::test]
#[serial_test::serial]
async fn a_provider_switch_answers_whether_the_conversation_was_reset() {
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
    let node = crate::common::shim_node().unwrap();
    let shim = shim_path();
    for (startup_reset, prompt, expected) in [
        (true, None, Reset),
        (false, Some("REFUSE_RESUMED_SESSION"), Reset),
        (false, Some("a real message"), Validated),
    ] {
        let home = crate::common::setup_temp_home();
        let project = home.path().join("project");
        let adapters = home.path().join("bin");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&adapters).unwrap();
        let adapter = adapters.join("claude-agent-acp");
        std::fs::write(&adapter, format!(
            "#!/bin/sh\ncase \"$1\" in --version|-v|version) echo 99.0.0; exit 0;; esac\nexport SHIM_LOAD_SESSION=1 SHIM_REFUSE_LOAD_SESSION={}\nexec '{}' '{}'\n",
            u8::from(startup_reset), node.display(), shim.display(),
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
        row.view = View::Structured;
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
        assert_eq!(
            body["context_reset"], startup_reset,
            "legacy flag is startup only"
        );
        let initial: ProviderSwitchOutcome =
            serde_json::from_value(body["outcome"].clone()).unwrap();
        assert_eq!(initial.state, if startup_reset { Reset } else { Pending });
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

        let mut follower = Command::new(env!("CARGO_BIN_EXE_aoe"))
            .args([
                "acp",
                "provider-switch-outcome",
                &session,
                &switch_id,
                "--follow",
                "--json",
            ])
            .env("AOE_DAEMON_URL", &base)
            .env_remove("AOE_DAEMON_TOKEN")
            .env_remove("AOE_DAEMON_PASSPHRASE")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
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
        if let Some(prompt) = prompt {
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
        }
        let output = tokio::time::timeout(Duration::from_secs(15), follower.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(i32::from(expected == Reset)));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            stderr.contains("warning: the conversation did not carry over"),
            expected == Reset,
            "{stderr}"
        );
        let durable = get(receipt).await;
        assert_eq!(durable.state, expected);
        assert_eq!(durable.context_reset, Some(expected == Reset));
        assert_eq!(get(latest).await, durable);
        http.delete(&acp)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        daemon.kill().await.unwrap();
    }
}

/// Every pick sets both flags on the fresh `session/new` path and on the
/// `session/load` resume a respawn takes, and an unpinned session is left
/// alone so it keeps today's host-driven behavior.
#[tokio::test]
#[serial_test::serial]
async fn provider_pick_reaches_the_adapter_on_load_and_new() {
    if let Err(reason) = shim_ready() {
        eprintln!("skipping: {reason}");
        return;
    }
    // A profile with `inherit_host_environment` forwards the host's own
    // routing flags, so the unpinned case would read whatever the developer's
    // shell exports. Cleared here and restored on drop, which is why this test
    // is serial.
    let _env = EnvGuard::new(&["CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX"]);
    std::env::remove_var("CLAUDE_CODE_USE_BEDROCK");
    std::env::remove_var("CLAUDE_CODE_USE_VERTEX");
    // (pick, expected bedrock flag, expected vertex flag)
    let picks = [
        (Some("api"), Some(""), Some("")),
        (Some("bedrock"), Some("1"), Some("")),
        (Some("vertex"), Some(""), Some("1")),
        (None, None, None),
    ];
    for load in [false, true] {
        for (pick, bedrock, vertex) in picks {
            let label = format!(
                "{}-{}",
                pick.unwrap_or("unpinned"),
                if load { "load" } else { "new" }
            );
            let temp = tempfile::tempdir().expect("tempdir");
            let record_path = temp.path().join("env.json");
            run(spawn_config(&record_path, load, pick, vec![]), &label).await;

            let env = recorded(&record_path);
            assert_eq!(
                env["CLAUDE_CODE_USE_BEDROCK"].as_deref(),
                bedrock,
                "{label}: {env:?}"
            );
            assert_eq!(
                env["CLAUDE_CODE_USE_VERTEX"].as_deref(),
                vertex,
                "{label}: {env:?}"
            );
        }
    }
}
