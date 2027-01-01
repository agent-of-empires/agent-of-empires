//! Standalone ACP stdio queries without managed session authority.
//!
//! Listing sends `initialize`, then `session/list` pages, never `session/new` or
//! `session/load`: those would narrow pi-acp's unfiltered list to that session's cwd.
//! Catalog discovery alone creates one disposable session in a private directory.

use std::time::Duration;

use agent_client_protocol::v1::schema::{
    ClientCapabilities, InitializeResponse, ListSessionsRequest, NewSessionRequest,
    NewSessionResponse, SessionConfigOption, SessionNotification, SessionUpdate,
};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Agent, ByteStreams, Client};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::config_options::map_acp_config_option;
use super::handshake::build_initialize_request;
use super::spawn::{spawn_subprocess, SpawnConfig};
use crate::acp::agent_compat::{validate_declared, DeclaredCompat};
use crate::acp::state::{ConfigOptionDescriptor, StartupErrorDetail};
use crate::session::import::{
    sort_newest_first, ImportableList, ImportableSession, Owned, MAX_SESSIONS,
};

/// Bound on `initialize` and on each `session/list` page.
const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound on `session/list` pages for an agent whose order is unknown.
const MAX_PAGES: usize = 50;
/// ACP does not order `session/list`. These adapters sort their whole store newest first before
/// paging (pi-acp 0.0.34 `listPiSessions`), so the lister may stop at the cap.
const NEWEST_FIRST_AGENTS: &[&str] = &["pi"];

#[derive(Debug, thiserror::Error)]
pub enum ListSessionsError {
    #[error("not a built-in ACP agent")]
    UnknownAgent,
    #[error("the agent's connector is not installed")]
    NotInstalled,
    #[error("agent is not allowed by the operator policy")]
    NotAllowed,
    #[error("agent does not advertise session/list and session/load")]
    Unsupported,
    #[error(
        "Your settings or the project's start this agent with a different command than its plugin \
         does, so AoE can't import its sessions. Remove that setting to import them."
    )]
    OtherAdapter,
    #[error("This agent's plugin changed while its sessions were listed. Try again.")]
    PluginChanged,
    #[error("agent timed out during {0}")]
    Timeout(&'static str),
    #[error("{0}")]
    Failed(String),
    #[error("{0}")]
    InitialLaunchRefused(#[source] anyhow::Error),
}

impl From<super::AcpError> for ListSessionsError {
    fn from(error: super::AcpError) -> Self {
        match error {
            super::AcpError::InitialLaunchRefused(error) => Self::InitialLaunchRefused(error),
            error => Self::Failed(error.to_string()),
        }
    }
}

fn check_acceptance(config: &SpawnConfig) -> Result<(), ListSessionsError> {
    if let Some(acceptance) = config.initial_acceptance.as_ref() {
        acceptance
            .check(None)
            .map_err(ListSessionsError::InitialLaunchRefused)?;
    }
    Ok(())
}

/// Prime's tree cleanup runs before dropping the shared subprocess owner.
struct StandaloneChild {
    _prime_runtime: Option<crate::process::prime::PrimeCleanupGuard>,
    agent: super::spawn::InProcAgent,
}

impl StandaloneChild {
    fn new(
        child: tokio::process::Child,
        prime_runtime: Option<crate::process::prime::PrimeCleanupGuard>,
        lease: Option<std::fs::File>,
    ) -> Self {
        let child = std::sync::Arc::new(tokio::sync::Mutex::new(child));
        let agent = super::spawn::InProcAgent::hold(lease, &child);
        Self {
            _prime_runtime: prime_runtime.map(|mut guard| {
                guard.1 = Some(child);
                guard
            }),
            agent,
        }
    }

    async fn finish(self) {
        self.agent.stop().await;
    }
}

/// Discover only the first nonempty catalog. No worker, replay, Current identity, filesystem,
/// terminal, permission, or elicitation handlers are installed on this disposable connection.
pub async fn probe_option_catalog(
    config: SpawnConfig,
    handshake_timeout: Duration,
    snapshot_timeout: Duration,
) -> anyhow::Result<Option<Vec<ConfigOptionDescriptor>>> {
    let (mut child, _, prime_runtime, lease) = spawn_subprocess(&config)?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let child = StandaloneChild::new(child, prime_runtime, lease);
    let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
        child.finish().await;
        anyhow::bail!("agent has no stdio");
    };
    let transport = ByteStreams::new(stdin.compat_write(), stdout.compat());
    let (snapshot_tx, mut snapshot_rx) = mpsc::channel(1);
    let notifications = snapshot_tx.clone();
    let result = Client
        .v1()
        .name("aoe-acp-catalog")
        .on_receive_notification(
            move |notification: SessionNotification, _cx| {
                let snapshots = notifications.clone();
                async move {
                    if let SessionUpdate::ConfigOptionUpdate(update) = notification.update {
                        capture_catalog_snapshot(Some(update.config_options), &snapshots);
                    }
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(transport, async move |connection: ConnectionTo<Agent>| {
            tokio::time::timeout(handshake_timeout, async {
                // Reuse client identity, but advertise no authority to serve agent requests.
                connection
                    .send_request(
                        build_initialize_request(crate::acp::agent_profiles::resolve(
                            &config.agent_key,
                        ))
                        .client_capabilities(ClientCapabilities::new()),
                    )
                    .block_task()
                    .await?;
                let (response_tx, response_rx) = oneshot::channel();
                connection
                    .send_request(NewSessionRequest::new(config.cwd))
                    .on_receiving_result(
                        move |result: Result<NewSessionResponse, agent_client_protocol::Error>| {
                            async move {
                                // Ordered response consumption preserves precedence against Native
                                // notifications before and after the session/new response.
                                let result = result.map(|response| {
                                    capture_catalog_snapshot(response.config_options, &snapshot_tx);
                                });
                                _ = response_tx.send(result);
                                Ok(())
                            }
                        },
                    )?;
                response_rx.await.map_err(|_| {
                    agent_client_protocol::Error::internal_error()
                        .data("catalog session/new response dropped")
                })?
            })
            .await
            .map_err(|_| {
                agent_client_protocol::Error::internal_error().data("catalog handshake timed out")
            })??;
            Ok(tokio::time::timeout(snapshot_timeout, snapshot_rx.recv())
                .await
                .ok()
                .flatten())
        })
        .await;
    child.finish().await;
    Ok(result?)
}

fn capture_catalog_snapshot(
    raw: Option<Vec<SessionConfigOption>>,
    snapshots: &mpsc::Sender<Vec<ConfigOptionDescriptor>>,
) {
    let Some(raw) = raw else {
        return;
    };
    let options: Vec<_> = raw.into_iter().filter_map(map_acp_config_option).collect();
    if !options.is_empty() {
        // Capacity one keeps the first nonempty snapshot without buffering unbounded updates.
        _ = snapshots.try_send(options);
    }
}

/// Native sessions in the agent's own store that `owned` does not exclude, up to
/// [`MAX_SESSIONS`]. Filtering per page keeps owned sessions from using up the cap.
pub async fn list_native_sessions(
    config: SpawnConfig,
    owned: &Owned,
) -> Result<ImportableList, ListSessionsError> {
    list_with_timeout(config, owned, STEP_TIMEOUT).await
}

async fn list_with_timeout(
    config: SpawnConfig,
    owned: &Owned,
    step_timeout: Duration,
) -> Result<ImportableList, ListSessionsError> {
    let config = prepare_list(config).await?;
    list_prepared(config, owned, step_timeout).await
}

async fn prepare_list(mut config: SpawnConfig) -> Result<SpawnConfig, ListSessionsError> {
    check_acceptance(&config)?;
    let prepared = async {
        // As at launch: the pinned adapter drives the user's agent CLI, not its bundled one.
        super::inject_agent_cli_env(&mut config)?;
        // Do not hold the registry lock over adapter setup.
        if let Some(adapter) = super::adapter_needing_setup(&config).await {
            super::install_pinned_adapter(&adapter).await?;
        }
        Ok::<(), super::AcpError>(())
    }
    .await;
    // A changed setup wins even when installation failed while it was changing.
    check_acceptance(&config)?;
    prepared?;
    Ok(config)
}

async fn list_prepared(
    mut config: SpawnConfig,
    owned: &Owned,
    step_timeout: Duration,
) -> Result<ImportableList, ListSessionsError> {
    super::check_admitted_plugin_adapter(&mut config).map_err(|e| match e {
        super::AcpError::InitialLaunchRefused(error) => {
            ListSessionsError::InitialLaunchRefused(error)
        }
        e => {
            tracing::warn!(target: "acp.protocol.spawn", agent = %config.agent_key, error = %e, "native sessions not listed");
            ListSessionsError::PluginChanged
        }
    })?;
    // The spawn's execution binding describes this query, not any listed conversation.
    let (mut child, _, prime_runtime, lease) = spawn_subprocess(&config)?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let child = StandaloneChild::new(child, prime_runtime, lease);
    let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
        child.finish().await;
        return Err(ListSessionsError::Failed("agent has no stdio".into()));
    };
    let newest_first = NEWEST_FIRST_AGENTS.contains(&config.agent_key.as_str());
    let compat = config.adapter_compat.as_ref();
    let (read_half, write_half) = tokio::io::split(super::batch::wrap(stdout, stdin));
    let transport = ByteStreams::new(write_half.compat_write(), read_half.compat());
    let result = Client
        .v1()
        .name("aoe-acp")
        .connect_with(transport, async move |connection: ConnectionTo<Agent>| {
            Ok(list_pages(&connection, owned, compat, newest_first, step_timeout).await)
        })
        .await
        .unwrap_or_else(|e| Err(ListSessionsError::Failed(e.to_string())));
    child.finish().await;
    result
}

/// Why the adapter's plugin does not support it, for the user.
fn incompatible(error: StartupErrorDetail) -> ListSessionsError {
    tracing::warn!(target: "acp.protocol", error = %error.user_message(), "native sessions not listed");
    ListSessionsError::Failed(match error {
        StartupErrorDetail::IncompatibleAgentVersion {
            installed,
            required,
            ..
        } => format!(
            "This agent is version {installed}, but its plugin needs {required} or newer. \
             Update the agent, then try again."
        ),
        _ => "This agent's plugin does not support the installed version of the agent. \
              Update the agent and the plugin, then try again."
            .into(),
    })
}

async fn list_pages(
    connection: &ConnectionTo<Agent>,
    owned: &Owned,
    compat: Option<&DeclaredCompat>,
    newest_first: bool,
    step_timeout: Duration,
) -> Result<ImportableList, ListSessionsError> {
    let failed = |e: agent_client_protocol::Error| ListSessionsError::Failed(e.to_string());
    let init: InitializeResponse = tokio::time::timeout(
        step_timeout,
        connection
            .send_request(build_initialize_request(
                &crate::acp::agent_profiles::DEFAULT,
            ))
            .block_task(),
    )
    .await
    .map_err(|_| ListSessionsError::Timeout("initialize"))?
    .map_err(failed)?;
    // As at launch, which would refuse to load what this adapter lists.
    if let Some(compat) = compat {
        validate_declared(compat, &init).map_err(incompatible)?;
    }
    let caps = &init.agent_capabilities;
    if !caps.load_session || caps.session_capabilities.list.is_none() {
        return Err(ListSessionsError::Unsupported);
    }

    let mut sessions = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let page = tokio::time::timeout(
            step_timeout,
            connection
                .send_request(ListSessionsRequest::new().cursor(cursor.take()))
                .block_task(),
        )
        .await
        .map_err(|_| ListSessionsError::Timeout("session/list"))?
        .map_err(failed)?;
        let page_empty = page.sessions.is_empty();
        for info in page.sessions {
            let s = ImportableSession::new(
                info.session_id.0.to_string(),
                info.cwd.to_string_lossy().into_owned(),
                info.title,
                info.updated_at,
            );
            if !owned.excludes(&s.session_id, &s.cwd) {
                sessions.push(s);
            }
        }
        let more = page.next_cursor.is_some() && !page_empty;
        let capped = (newest_first && sessions.len() >= MAX_SESSIONS) || pages >= MAX_PAGES;
        if capped || !more {
            let truncated = sessions.len() > MAX_SESSIONS || more;
            sort_newest_first(&mut sessions);
            sessions.truncate(MAX_SESSIONS);
            return Ok(ImportableList {
                sessions,
                truncated,
            });
        }
        cursor = page.next_cursor;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::acp::acp_client::test_helpers::reset_fake_spawn_config;

    #[test]
    fn catalog_keeps_first_nonempty_snapshot() {
        use agent_client_protocol::v1::schema::SessionConfigSelectOption;

        let (snapshots, mut received) = mpsc::channel(1);
        capture_catalog_snapshot(None, &snapshots);
        capture_catalog_snapshot(Some(Vec::new()), &snapshots);
        assert!(received.try_recv().is_err());

        for id in ["first", "later"] {
            capture_catalog_snapshot(
                Some(vec![SessionConfigOption::select(
                    id,
                    "Model",
                    "current",
                    vec![SessionConfigSelectOption::new("current", "Current")],
                )]),
                &snapshots,
            );
        }
        let options = received.try_recv().unwrap();
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].id, "first");
        assert!(received.try_recv().is_err());
    }

    /// A stub agent that appends each request line to `requests.log` and answers `initialize`
    /// with `init_caps`. Page `N` (cursor `N`, first page `0`) returns `page_size` entries, with
    /// `nextCursor` until `pages` pages were served. `stall` names a method left unanswered.
    fn stub(dir: &std::path::Path, init_caps: &str, page_size: u32, pages: u32, stall: &str) {
        stub_stamped(
            dir,
            init_caps,
            page_size,
            pages,
            stall,
            "2026-01-01T00:00:00Z",
        );
    }

    /// `stamp` is the shell expression for entry `$i`'s `updatedAt`.
    fn stub_stamped(
        dir: &std::path::Path,
        init_caps: &str,
        page_size: u32,
        pages: u32,
        stall: &str,
        stamp: &str,
    ) {
        let log = dir.join("requests.log");
        let script = format!(
            r#"#!/bin/sh
entries() {{
  i=$1; end=$(($1+$2)); out=''
  while [ $i -lt $end ]; do
    out="$out{{\"sessionId\":\"s$i\",\"cwd\":\"/p/$i\",\"title\":\"t$i\",\"updatedAt\":\"{stamp}\"}},"
    i=$((i+1))
  done
  printf '%s' "${{out%,}}"
}}
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{log}'
  id=$(printf '%s' "$line" | sed -En 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
  case $line in
    *'"method":"{stall}"'*) ;;
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":1,"agentCapabilities":{init_caps}}}}}\n' "$id" ;;
    *'"method":"session/list"'*)
      page=$(printf '%s' "$line" | sed -En 's/.*"cursor":"([0-9]+)".*/\1/p'); page=${{page:-0}}
      next=''; [ $((page+1)) -lt {pages} ] && next=",\"nextCursor\":\"$((page+1))\""
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessions":[%s]%s}}}}\n' "$id" "$(entries $((page*{page_size})) {page_size})" "$next" ;;
  esac
done
"#,
            log = log.display(),
        );
        std::fs::write(dir.join("agent.sh"), script).unwrap();
    }

    const LISTING: &str = r#"{"loadSession":true,"sessionCapabilities":{"list":{}}}"#;

    #[tokio::test]
    #[serial_test::serial]
    async fn a_registry_change_after_list_setup_refuses_before_adapter_birth() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_home(dir.path());
        let registry = crate::plugin::install_test_registry(Vec::new());
        let marker = dir.path().join("adapter-started");
        let script = dir.path().join("agent.sh");
        std::fs::write(&script, "printf started > adapter-started\n").unwrap();
        let mut config = reset_fake_spawn_config(&script, dir.path());
        config.initial_acceptance = Some(crate::session::initial_launch::Acceptance::capture(
            "daemon",
        ));
        let config = prepare_list(config).await.unwrap();
        // Explicit boundary after asynchronous setup and its recheck, before physical spawn.
        drop(registry);
        let error = list_prepared(config, &Owned::default(), STEP_TIMEOUT)
            .await
            .unwrap_err();
        let ListSessionsError::InitialLaunchRefused(error) = error else {
            panic!("expected a typed first-start refusal, got {error}");
        };
        assert!(matches!(
            error.downcast_ref::<crate::session::initial_launch::Refused>(),
            Some(crate::session::initial_launch::Refused::ChangedSetup)
        ));
        assert!(!marker.exists(), "the unapproved adapter must never run");
    }

    async fn run(dir: &std::path::Path) -> Result<ImportableList, ListSessionsError> {
        run_owned(dir, &Owned::default()).await
    }

    async fn run_owned(
        dir: &std::path::Path,
        owned: &Owned,
    ) -> Result<ImportableList, ListSessionsError> {
        run_as(dir, owned, "codex").await
    }

    async fn run_as(
        dir: &std::path::Path,
        owned: &Owned,
        agent: &str,
    ) -> Result<ImportableList, ListSessionsError> {
        let mut config = reset_fake_spawn_config(&dir.join("agent.sh"), dir);
        config.agent_key = agent.into();
        list_with_timeout(config, owned, Duration::from_millis(1500)).await
    }

    fn methods(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("requests.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| {
                serde_json::from_str::<serde_json::Value>(l).unwrap()["method"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    /// A running in-process adapter holds its version's lease, and a cancelled Import
    /// releases it only after the adapter has exited, so cleanup never removes a live one.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_cancelled_import_releases_the_version_lease_after_its_adapter_exits() {
        use crate::acp::adapters::test_fixtures::{installed_dir, touch_bin, write_digest};
        let dir = tempfile::tempdir().unwrap();
        let _env = crate::session::test_support::isolate_home(dir.path());
        let _unset = crate::session::test_support::EnvGuard::unset(&["AOE_ACP_ADAPTERS_DIR"]);
        crate::session::config::update_config(|c| c.acp.auto_install_adapters = false).unwrap();
        let app = crate::session::get_app_dir().unwrap();
        touch_bin(&app, "pi-acp");
        write_digest(&app, "pi-acp");
        let (version, lease) = installed_dir(&app, "pi-acp");
        // The installed binary itself, so the spawn resolves it by name and leases its version.
        let (script, pid_file) = (
            version.join("node_modules/.bin/pi-acp"),
            dir.path().join("pid"),
        );
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho $$ > {}\nexec sleep 30\n",
                pid_file.display()
            ),
        )
        .unwrap();
        let executable = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&script, executable).unwrap();
        let exclusive = || std::fs::File::open(&lease).unwrap().try_lock().is_ok();
        let mut config = reset_fake_spawn_config(&script, dir.path());
        config.spec.command = "pi-acp".into();
        let owned = Owned::default();
        let mut listing = Box::pin(list_with_timeout(config, &owned, Duration::from_secs(30)));
        let pid = tokio::select! {
            _ = &mut listing => panic!("the listing finished against a silent adapter"),
            pid = async {
                loop {
                    match std::fs::read_to_string(&pid_file) {
                        Ok(pid) if pid.ends_with('\n') => return pid.trim().to_string(),
                        _ => tokio::time::sleep(Duration::from_millis(10)).await,
                    }
                }
            } => pid,
        };
        assert!(!exclusive(), "cleanup could lock a running version");
        drop(listing);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !exclusive() {
            assert!(
                std::time::Instant::now() < deadline,
                "the lease was never released"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let alive = std::process::Command::new("kill")
            .args(["-0", &pid])
            .status()
            .unwrap()
            .success();
        assert!(!alive, "the lease went while the adapter still ran");
    }

    #[tokio::test]
    async fn pages_through_list_without_creating_a_session() {
        // (page_size, pages, expected count, truncated, list calls)
        for (page_size, pages, count, truncated, calls) in [
            (2, 1, 2, false, 1),
            (120, 2, 200, true, 2),
            (100, 2, 200, false, 2),
            (100, 3, 200, true, 3),
            (1, MAX_PAGES as u32 + 1, MAX_PAGES, true, MAX_PAGES),
        ] {
            let dir = tempfile::tempdir().unwrap();
            stub(dir.path(), LISTING, page_size, pages, "none");
            let ImportableList {
                sessions,
                truncated: got_truncated,
            } = run(dir.path()).await.unwrap();
            let case = format!("page_size={page_size} pages={pages}");
            assert_eq!(sessions.len(), count, "{case}");
            assert_eq!(got_truncated, truncated, "{case}");
            let mut expected = vec!["initialize".to_string()];
            expected.extend(std::iter::repeat_n("session/list".to_string(), calls));
            assert_eq!(methods(dir.path()), expected, "{case}");
            assert_eq!(
                sessions[1],
                ImportableSession {
                    session_id: "s1".into(),
                    cwd: "/p/1".into(),
                    title: Some("t1".into()),
                    updated_at: Some("2026-01-01T00:00:00Z".into()),
                    cwd_exists: false,
                    conversation_binding: None,
                },
                "{case}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        stub(dir.path(), LISTING, 120, 2, "none");
        run(dir.path()).await.unwrap();
        let log = std::fs::read_to_string(dir.path().join("requests.log")).unwrap();
        let requests: Vec<serde_json::Value> = log
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .collect();
        assert_eq!(requests[0]["method"], "initialize");
        assert_eq!(requests[0]["params"]["protocolVersion"], 1);
        let lists: Vec<_> = requests
            .iter()
            .filter(|r| r["method"] == "session/list")
            .collect();
        assert!(lists.iter().all(|r| r["params"].get("cwd").is_none()));
        assert_eq!(lists[1]["params"]["cursor"], "1");
    }

    #[tokio::test]
    async fn owned_sessions_do_not_use_up_the_cap() {
        let owned_instances: Vec<_> = ["s0", "s1"]
            .into_iter()
            .map(|id| {
                let mut inst = crate::session::Instance::new("t", "/tmp");
                inst.acp_session_id = Some(id.into());
                inst
            })
            .collect();
        let owned = Owned::new(&owned_instances, Vec::new());
        let dir = tempfile::tempdir().unwrap();
        stub(dir.path(), LISTING, 101, 2, "none");
        let list = run_owned(dir.path(), &owned).await.unwrap();
        assert_eq!(list.sessions.len(), MAX_SESSIONS);
        assert_eq!(list.sessions[0].session_id, "s2");
        assert!(!list.truncated);
    }

    #[tokio::test]
    async fn refuses_agents_without_list_and_load() {
        for caps in [
            r#"{"loadSession":true}"#,
            r#"{"loadSession":false,"sessionCapabilities":{"list":{}}}"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            stub(dir.path(), caps, 1, 1, "none");
            assert!(
                matches!(run(dir.path()).await, Err(ListSessionsError::Unsupported)),
                "{caps}"
            );
            assert_eq!(methods(dir.path()), ["initialize"], "{caps}");
        }
    }

    #[tokio::test]
    async fn an_adapter_outside_its_plugins_compat_is_not_listed() {
        for (name, version, refusal) in [
            ("zeta", "2.0.0", None),
            ("zeta", "1.0.0", Some("needs 2.0.0 or newer")),
            ("other", "2.0.0", Some("does not support")),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let init =
                format!(r#"{LISTING},"agentInfo":{{"name":"{name}","version":"{version}"}}"#);
            stub(dir.path(), &init, 1, 1, "none");
            let mut config = reset_fake_spawn_config(&dir.path().join("agent.sh"), dir.path());
            config.adapter_compat = Some(DeclaredCompat {
                expected_agent_name: Some("zeta".into()),
                min_version: Some(semver::Version::new(2, 0, 0)),
                steering_min_version: None,
            });
            let listed =
                list_with_timeout(config, &Owned::default(), Duration::from_millis(1500)).await;
            match refusal {
                None => assert_eq!(listed.unwrap().sessions.len(), 1),
                Some(why) => {
                    let error = listed.unwrap_err().to_string();
                    assert!(error.contains(why), "{error}");
                    assert_eq!(methods(dir.path()), ["initialize"]);
                }
            }
        }
    }

    #[tokio::test]
    async fn a_stalled_step_is_an_error_not_a_partial_list() {
        for (stall, step) in [
            ("initialize", "initialize"),
            ("session/list", "session/list"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            stub(dir.path(), LISTING, 1, 1, stall);
            match run(dir.path()).await {
                Err(ListSessionsError::Timeout(got)) => assert_eq!(got, step),
                other => panic!("stall on {stall}: {other:?}"),
            }
        }
    }
}
