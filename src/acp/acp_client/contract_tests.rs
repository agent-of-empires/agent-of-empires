use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::acp::adapters::{self, AdapterRef, BUNDLED_ADAPTERS};
use crate::acp::agent_compat::ExpectedAgent;
use crate::acp::establishment::{insert_created_instance, AcpEstablishment};
use crate::acp::event_store::EventStore;
use crate::acp::node::{self, ResolvedNode};
use crate::acp::state::AcpSessionId;
use crate::acp::supervisor::{ChannelSink, LaunchAdmission, ResumeKind, Supervisor};
use crate::process::worker_registry::ResumeAuthority;
use crate::session::test_support::EnvGuard;
use crate::session::{Instance, Storage, View};

use super::test_helpers::{env_test_spawn_config, SdkTestOptions};
use super::AcpClient;

struct ContractEnvironment {
    _environment: EnvGuard,
    _root: tempfile::TempDir,
    node: ResolvedNode,
    app_dir: PathBuf,
    cwd: PathBuf,
    cli_environment: Vec<(String, String)>,
}

impl ContractEnvironment {
    fn new(binaries: &[&'static str]) -> Self {
        // Held from before discovery: other tests replace PATH under this lock.
        let environment = EnvGuard::read_lock();
        let root = tempfile::tempdir().unwrap();
        let mut node =
            node::resolve("", root.path()).expect("resolve host Node before isolating HOME");
        node.path = std::path::absolute(&node.path).unwrap();
        let cli_environment: Vec<_> = binaries
            .iter()
            .filter_map(|binary| AdapterRef::Core(binary).agent_cli())
            .map(|cli| {
                let path = super::find_agent_binary(&cli.binary)
                    .unwrap_or_else(|| panic!("install {} before running contracts", cli.binary));
                (
                    cli.env.to_string(),
                    std::path::absolute(path)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                )
            })
            .collect();
        let path = super::spawn::prepend_path_dirs(
            &std::env::var_os("PATH").expect("PATH is required for npm"),
            &std::iter::once(node.path.parent().unwrap().to_path_buf())
                .chain(
                    cli_environment
                        .iter()
                        .map(|(_, path)| Path::new(path).parent().unwrap().to_path_buf()),
                )
                .collect::<Vec<_>>(),
        );
        let mut environment = environment
            .and_unset(&[
                "AOE_ACP_ADAPTERS_DIR",
                "CLAUDE_CONFIG_DIR",
                "CODEX_HOME",
                "CODEX_SQLITE_HOME",
                "PI_CODING_AGENT_DIR",
                "OPENCODE_CONFIG",
                "OPENCODE_CONFIG_DIR",
                "OPENCODE_CONFIG_CONTENT",
                "SSH_AUTH_SOCK",
                "DBUS_SESSION_BUS_ADDRESS",
                "DISPLAY",
                "WAYLAND_DISPLAY",
                "XAUTHORITY",
                "NODE_OPTIONS",
                "NODE_PATH",
                "BASH_ENV",
                "ENV",
                "npm_config_userconfig",
                "npm_config_globalconfig",
                "npm_config_cache",
                "npm_config_script_shell",
                "npm_config_node_options",
                "NPM_CONFIG_NODE_OPTIONS",
            ])
            .and_set("AOE_ACP_NODE", &node.path)
            .and_set("PATH", path)
            .and_set("NPM_CONFIG_USERCONFIG", root.path().join("user.npmrc"))
            .and_set("NPM_CONFIG_GLOBALCONFIG", root.path().join("global.npmrc"))
            .and_set("NPM_CONFIG_CACHE", root.path().join("npm-cache"))
            .and_set("NPM_CONFIG_SCRIPT_SHELL", "/bin/sh");
        for key in [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "XDG_RUNTIME_DIR",
            "XDG_CONFIG_DIRS",
            "XDG_DATA_DIRS",
        ] {
            let directory = root.path().join(key);
            std::fs::create_dir(&directory).unwrap();
            environment = environment.and_set(key, directory);
        }
        let app_dir = crate::session::get_app_dir().unwrap();
        assert!(
            app_dir.starts_with(root.path()),
            "contract must not use the user's app directory"
        );
        std::fs::write(
            app_dir.join("config.toml"),
            "[session]\ninherit_host_environment = false\n",
        )
        .unwrap();
        let cwd = root.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        Self {
            _environment: environment,
            _root: root,
            node,
            app_dir,
            cwd,
            cli_environment,
        }
    }

    async fn initialize(&self, command: &str, args: &[&str]) {
        assert_ne!(ExpectedAgent::from_command(command), ExpectedAgent::Other);
        let mut config = env_test_spawn_config(self.cwd.clone());
        config.agent_key = match Path::new(command).file_name().unwrap().to_str().unwrap() {
            "claude-agent-acp" => "claude",
            "codex-acp" => "codex",
            "pi-acp" => "pi",
            _ => "opencode",
        }
        .into();
        config.tool = config.agent_key.clone();
        config.spec.command = command.into();
        config.spec.args = args.iter().map(|arg| (*arg).into()).collect();
        config.spec.env_allowlist = Some(vec![]);
        config.host_environment = self.cli_environment.clone();
        let mut row = Instance::new("Connector contract", self.cwd.to_str().unwrap());
        row.runtime = View::Structured;
        row.tool.clone_from(&config.tool);
        let storage = Storage::new_unwatched(&row.source_profile).unwrap();
        storage
            .update(|rows, _| {
                insert_created_instance(rows, &mut row, &storage)?;
                Ok(())
            })
            .expect("persist connector session creation");
        let preparing = row
            .acp_establishment
            .as_ref()
            .and_then(AcpEstablishment::attempt)
            .unwrap()
            .clone();
        let attempt = storage
            .update(|rows, _| {
                let stored = rows.iter_mut().find(|stored| stored.id == row.id).unwrap();
                stored.finish_acp_creation(&storage, &preparing)
            })
            .expect("finalize connector session creation");
        let (tx, _) = tokio::sync::broadcast::channel(16);
        let events = Arc::new(EventStore::temporary_for_test(1000).unwrap());
        let supervisor = Supervisor::new(Arc::new(ChannelSink::new(tx, events)));
        let mut reservation = supervisor
            .reserve_spawn(&row.id, ResumeKind::Spawn, ResumeAuthority::Explicit)
            .await
            .expect("reserve connector launch");
        let mut admission = LaunchAdmission {
            store: Arc::new(storage),
            generation: row.lifecycle_generation,
            namespace: None,
            native_scope: None,
            establishment: Some(Arc::new(attempt)),
        };
        supervisor
            .prepare_launch_admission(&mut admission, &mut reservation, None)
            .await
            .expect("prepare durable connector launch");
        config.launch_lease = Some(reservation.lease().clone());
        config.source_profile = Some(row.source_profile);

        // Spawn may return a client with a connection loss. Require the vetted reply.
        let (initialized, observe_initialize) = tokio::sync::oneshot::channel();
        let (release, resume) = tokio::sync::oneshot::channel();
        let launch = AcpClient::with_sdk_test_options(
            SdkTestOptions {
                initialize_response_application: Some((initialized, resume)),
                ..Default::default()
            },
            AcpClient::spawn(config, AcpSessionId(row.id)),
        );
        tokio::pin!(launch);
        let (client, vetted) = tokio::select! {
            client = &mut launch => {
                drop(release);
                (client, false)
            }
            initialized = observe_initialize => {
                let _ = release.send(());
                (launch.await, initialized.is_ok())
            }
        };
        let client = client
            .unwrap_or_else(|error| panic!("{command} initialize/compatibility failed: {error}"));
        let shutdown = client.shutdown().await;
        // Reap even when shutdown aborts a wedged connection task.
        let reaped = tokio::time::timeout(Duration::from_secs(5), async {
            super::spawn::kill_agent(&mut *client._child.as_ref().unwrap().lock().await).await
        })
        .await
        .expect("reap connector within five seconds");
        shutdown.unwrap_or_else(|error| panic!("{command} shutdown failed: {error}"));
        assert!(reaped.is_some(), "{command} child must be reaped");
        assert!(vetted, "{command} did not complete a vetted initialize");
    }
}

#[tokio::test]
#[serial_test::serial]
#[ignore = "requires npm and network; run cargo test agent_contract_pinned_connectors_initialize -- --ignored"]
async fn agent_contract_pinned_connectors_initialize() {
    let binaries: Vec<_> = BUNDLED_ADAPTERS
        .iter()
        .map(|adapter| adapter.binary)
        .collect();
    let environment = ContractEnvironment::new(&binaries);
    for binary in binaries {
        adapters::install(
            &environment.app_dir,
            &environment.node,
            binary,
            Some(Duration::from_secs(180)),
        )
        .unwrap_or_else(|error| panic!("{binary} pinned install failed: {error}"));
        environment.initialize(binary, &[]).await;
    }
}

#[tokio::test]
#[serial_test::serial]
#[ignore = "requires host Node; run cargo test agent_contract_early_exit_is_reaped_without_initialize -- --ignored"]
#[should_panic(expected = "did not complete a vetted initialize")]
async fn agent_contract_early_exit_is_reaped_without_initialize() {
    use std::os::unix::fs::PermissionsExt;

    let environment = ContractEnvironment::new(&[]);
    let command = environment.cwd.join("opencode");
    std::fs::write(&command, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        environment.initialize(command.to_str().unwrap(), &[]),
    )
    .await
    .expect("early exit must reach the post-cleanup failure assertion");
}

fn latest_connector_command(binary: &str) -> PathBuf {
    let bin_dir = PathBuf::from(
        std::env::var_os("AOE_TEST_LATEST_ACP_DIR")
            .expect("AOE_TEST_LATEST_ACP_DIR must name the installed node_modules/.bin directory"),
    );
    assert!(
        bin_dir.is_absolute(),
        "AOE_TEST_LATEST_ACP_DIR must be absolute"
    );
    bin_dir.join(binary)
}

#[tokio::test]
#[serial_test::serial]
#[ignore = "requires npm and network; run cargo test agent_contract_latest_claude_initialize -- --ignored"]
async fn agent_contract_latest_claude_initialize() {
    let command = latest_connector_command("claude-agent-acp");
    let environment = ContractEnvironment::new(&["claude-agent-acp"]);
    environment.initialize(command.to_str().unwrap(), &[]).await;
}

#[tokio::test]
#[serial_test::serial]
#[ignore = "requires npm and network; run cargo test agent_contract_latest_opencode_initialize -- --ignored"]
async fn agent_contract_latest_opencode_initialize() {
    let command = latest_connector_command("opencode");
    let environment = ContractEnvironment::new(&[]);
    environment
        .initialize(command.to_str().unwrap(), &["acp"])
        .await;
}
