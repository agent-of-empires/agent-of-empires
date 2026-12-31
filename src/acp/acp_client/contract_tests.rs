use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::acp::adapters::{self, AdapterRef, BUNDLED_ADAPTERS};
use crate::acp::agent_compat::ExpectedAgent;
use crate::acp::node::{self, ResolvedNode};
use crate::acp::state::AcpSessionId;
use crate::session::test_support::EnvGuard;

use super::test_helpers::env_test_spawn_config;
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
        let session_id = AcpSessionId(format!("contract-{}", config.agent_key));
        let client = AcpClient::spawn(config, session_id)
            .await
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
