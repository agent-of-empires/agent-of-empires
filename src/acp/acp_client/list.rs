//! List-only ACP connection: `initialize`, then `session/list` pages, never `session/new` or
//! `session/load`. Creating or loading a session would narrow pi-acp's unfiltered list to that
//! session's cwd.

use std::time::Duration;

use agent_client_protocol::v1::schema::{InitializeResponse, ListSessionsRequest};
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::{Agent, ByteStreams, Client};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::handshake::build_initialize_request;
use super::spawn::{spawn_subprocess, SpawnConfig};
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
    config: SpawnConfig,
    owned: &Owned,
    step_timeout: Duration,
) -> Result<ImportableList, ListSessionsError> {
    let (mut child, _, _prime_runtime, lease) = spawn_subprocess(&config)?;
    let stdio = (child.stdin.take(), child.stdout.take());
    let child = std::sync::Arc::new(tokio::sync::Mutex::new(child));
    let _agent = super::spawn::InProcAgent::hold(lease, &child);
    let (Some(stdin), Some(stdout)) = stdio else {
        return Err(ListSessionsError::Failed("agent has no stdio".into()));
    };
    let newest_first = NEWEST_FIRST_AGENTS.contains(&config.agent_key.as_str());
    let (read_half, write_half) = tokio::io::split(super::batch::wrap(stdout, stdin));
    let transport = ByteStreams::new(write_half.compat_write(), read_half.compat());
    let result = Client
        .v1()
        .name("aoe-acp")
        .connect_with(transport, async move |connection: ConnectionTo<Agent>| {
            Ok(list_pages(&connection, owned, newest_first, step_timeout).await)
        })
        .await
        .unwrap_or_else(|e| Err(ListSessionsError::Failed(e.to_string())));
    super::spawn::kill_agent(&mut *child.lock().await).await;
    result
}

async fn list_pages(
    connection: &ConnectionTo<Agent>,
    owned: &Owned,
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
