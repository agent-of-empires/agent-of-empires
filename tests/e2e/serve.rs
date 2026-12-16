//! Real daemon lifecycle and serve-dialog flows.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serial_test::parallel;

use crate::harness::{
    app_dir_in, bind_saved_port, pick_free_port, pid_alive, require_node, require_tmux,
    wait_for_port, wait_until, TuiTestHarness,
};

/// Resolve the daemon's PID file inside the harness's isolated home.
/// Mirrors `crate::session::get_app_dir`'s platform split.
fn daemon_pid_path(h: &TuiTestHarness) -> PathBuf {
    crate::harness::app_dir_in(h.home_path()).join("serve.pid")
}

/// Resolve the daemon's persisted launch-state file inside the harness's
/// isolated home.
fn daemon_launch_path(h: &TuiTestHarness) -> PathBuf {
    crate::harness::app_dir_in(h.home_path()).join("serve.launch")
}

fn daemon_pid(h: &TuiTestHarness) -> Option<u32> {
    std::fs::read_to_string(daemon_pid_path(h))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Primary URL published by the running daemon, token included.
fn primary_serve_url(h: &TuiTestHarness) -> Option<String> {
    let raw = std::fs::read_to_string(app_dir_in(h.home_path()).join("serve.url")).ok()?;
    raw.lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
}

fn serve_url_parts(url: &str) -> Result<(u16, String), String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let port = parsed
        .port()
        .ok_or_else(|| format!("serve.url has no explicit port: {url}"))?;
    let token = parsed
        .query_pairs()
        .find(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())
        .ok_or_else(|| format!("serve.url has no token: {url}"))?;
    Ok((port, token))
}

fn loopback_serve_endpoint(h: &TuiTestHarness) -> Result<(u16, String), String> {
    let raw = std::fs::read_to_string(app_dir_in(h.home_path()).join("serve.url"))
        .map_err(|error| error.to_string())?;
    let url = raw
        .lines()
        .map(|line| line.split_once('\t').map_or(line, |(_, url)| url).trim())
        .find(|url| url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:"))
        .ok_or("successor loopback URL not published")?;
    serve_url_parts(url)
}

/// Ask the running daemon whether it still requires the passphrase gate.
fn login_status_required(port: u16, token: &str) -> Result<bool, String> {
    let url = format!("http://127.0.0.1:{port}/api/login/status?token={token}");
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|error| error.to_string())?
            .get(&url)
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let status = response.status();
        let body: serde_json::Value = response.json().await.map_err(|error| error.to_string())?;
        if !status.is_success() {
            return Err(format!("GET {url} returned {status}: {body}"));
        }
        body["required"]
            .as_bool()
            .ok_or_else(|| format!("login status has no `required` flag: {body}"))
    })
}

/// Requires token mode with a passphrase; neither gate may bypass the other.
pub(super) fn assert_original_passphrase_login(h: &TuiTestHarness, passphrase: &str) {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let (port, token) = loopback_serve_endpoint(h).expect("successor endpoint");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let url = format!("http://127.0.0.1:{port}/api/login");
        let body = serde_json::json!({
            "passphrase": passphrase,
            "device_binding_secret": URL_SAFE_NO_PAD.encode([0x5Au8; 32]),
        });
        for (bearer, expected) in [
            (None, reqwest::StatusCode::UNAUTHORIZED),
            (Some(token.as_str()), reqwest::StatusCode::OK),
        ] {
            let mut request = client.post(&url).json(&body);
            if let Some(token) = bearer {
                request = request.bearer_auth(token);
            }
            let response = request.send().await.expect("successor login response");
            assert_eq!(response.status(), expected);
        }
    });
}

fn wait_for_published_dashboard(h: &TuiTestHarness) -> (u16, String) {
    wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let url = primary_serve_url(h).ok_or("serve.url missing")?;
        let (port, token) = serve_url_parts(&url)?;
        if !wait_for_port(port, Duration::from_secs(1)) {
            return Err(format!("daemon port {port} is not bound"));
        }
        Ok((port, token))
    })
}

fn wait_for_local_dashboard(h: &TuiTestHarness) -> (u16, String) {
    let parts = wait_for_published_dashboard(h);
    // The dialog ignores R while it is still Starting; wait for the Active footer.
    h.wait_for("R: restart");
    parts
}

fn restart_local_from_tui(h: &TuiTestHarness) -> u32 {
    let before = daemon_pid(h).expect("serve.pid missing before restart");
    h.send_keys_unfenced("R");
    h.wait_for("Press Enter to restart.");
    h.send_keys_unfenced("Enter");
    wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let pid = daemon_pid(h).ok_or("serve.pid missing after restart")?;
        if pid == before {
            return Err(format!("successor still reports predecessor PID {before}"));
        }
        if !pid_alive(pid as i32) {
            return Err(format!("successor PID {pid} is not alive"));
        }
        Ok(pid)
    })
}

/// Wait for the published daemon to answer and return its passphrase requirement.
fn wait_for_login_status(h: &TuiTestHarness) -> bool {
    wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let url = primary_serve_url(h).ok_or("serve.url missing")?;
        let (port, token) = serve_url_parts(&url)?;
        login_status_required(port, &token)
    })
}

/// Re-execute Local flows with no interface connected to the host network.
pub(super) fn isolated_local_network() -> bool {
    #[cfg(target_os = "linux")]
    {
        const MARKER: &str = "AOE_LOCAL_NETWORK_TEST";
        const ACK: &str = "AOE_LOCAL_NETWORK_ACK";
        let thread = std::thread::current();
        let test = thread.name().expect("named test thread");
        if std::env::var(MARKER).as_deref() == Ok(test) {
            std::fs::write(std::env::var_os(ACK).expect("child acknowledgment"), test)
                .expect("acknowledge confined test");
            return true;
        }
        let binary = std::path::Path::new(env!("CARGO_BIN_EXE_aoe"))
            .canonicalize()
            .unwrap();
        let binary_dir = binary.parent().unwrap();
        let directory = tempfile::tempdir_in(binary_dir).unwrap();
        let acknowledgment = directory.path().join("entered");
        let manifest = env!("CARGO_MANIFEST_DIR");
        let executable = std::env::current_exe().unwrap();
        let executable_dir = executable.parent().unwrap();
        let output = std::process::Command::new("bwrap")
            .args([
                "--unshare-user",
                "--unshare-net",
                "--uid",
                "0",
                "--gid",
                "0",
                "--cap-add",
                "CAP_NET_ADMIN",
                "--ro-bind",
                "/usr",
                "/usr",
                "--ro-bind",
                "/etc",
                "/etc",
                "--symlink",
                "usr/bin",
                "/bin",
                "--symlink",
                "usr/lib",
                "/lib",
                "--symlink",
                "usr/lib64",
                "/lib64",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--tmpfs",
                "/tmp",
                "--bind",
                manifest,
                manifest,
            ])
            .arg("--bind")
            .arg(binary_dir)
            .arg(binary_dir)
            .arg("--ro-bind")
            .arg(executable_dir)
            .arg(executable_dir)
            .args(["--", "sh", "-ec"])
            .arg(
                "ip link set lo up; \
                 ip link add aoe-fixture type dummy; \
                 ip address add 192.0.2.1/32 dev aoe-fixture; \
                 ip link set aoe-fixture up; \
                 printf ready > \"$AOE_LOCAL_NETWORK_ACK\"; exec \"$@\"",
            )
            .arg("aoe-local-network")
            .arg(&executable)
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env(MARKER, test)
            .env(ACK, &acknowledgment)
            .env_remove("AOE_SERVE_PASSPHRASE")
            .env_remove("AOE_CITYHALL_MODE")
            .env_remove("TMUX")
            .output();
        let output = match output {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return local_network_unavailable("bubblewrap is unavailable");
            }
            Err(error) => panic!("launch confined Local flow: {error}"),
        };
        if !acknowledgment.exists() && !output.status.success() {
            return local_network_unavailable(&format!(
                "network namespace setup unavailable: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        assert_eq!(std::fs::read_to_string(acknowledgment).unwrap(), test);
        assert!(
            output.status.success(),
            "confined Local flow failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        local_network_unavailable("Linux network namespaces are required")
    }
}

fn local_network_unavailable(reason: &str) -> bool {
    assert!(
        std::env::var_os("AOE_REQUIRE_LOCAL_NETWORK_TESTS").is_none(),
        "Required Local restart coverage unavailable: {reason}"
    );
    eprintln!("Skipping Local flow: {reason}");
    false
}

#[test]
#[parallel]
fn cli_read_daemon_stops_when_its_harness_drops() {
    use fs2::FileExt;

    for unwind in [false, true] {
        let mut lifetime = None;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let h = TuiTestHarness::new_in_tmp("cli_read_cleanup");
            h.run_cli_ok(&["list", "--json"]);
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(app_dir_in(h.home_path()).join("daemon/lifetime.lock"))
                .unwrap();
            assert_eq!(
                lock.try_lock_exclusive().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            lifetime = Some(lock);
            if unwind {
                panic!("exercise harness cleanup during unwinding");
            }
        }));
        assert_eq!(result.is_err(), unwind);
        lifetime
            .expect("read must have started a daemon")
            .try_lock_exclusive()
            .expect("daemon retained lifetime ownership after harness teardown");
    }
}

#[test]
#[parallel]
fn tui_disconnect_hides_sessions_and_explicit_reconnect_restores_them() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("offline_reconnect");
    h.stop_daemon_on_drop();
    let old_title = "offline-visible-session";
    let new_title = "renamed-while-offline";
    let mut row =
        agent_of_empires::session::Instance::new(old_title, h.project_path().to_str().unwrap());
    let sessions_path = app_dir_in(h.home_path()).join("profiles/default/sessions.json");
    std::fs::write(
        &sessions_path,
        serde_json::to_vec(std::slice::from_ref(&row)).unwrap(),
    )
    .unwrap();
    h.spawn_tui();
    h.wait_for(old_title);

    let stopped = h.run_cli_ok(&["serve", "--stop"]);
    assert!(
        stopped.contains("Stopped aoe serve daemon (PID "),
        "{stopped}"
    );
    h.wait_for("[ r Reconnect ]");
    h.assert_screen_not_contains(old_title);

    row.title = new_title.into();
    std::fs::write(&sessions_path, serde_json::to_vec(&[row]).unwrap()).unwrap();

    h.send_keys("n");
    let screen = h.capture_screen();
    assert!(screen.contains("Not responding"), "{screen}");
    assert!(!screen.contains(new_title), "{screen}");

    h.send_keys("r");
    h.wait_for_timeout(new_title, Duration::from_secs(30));
    let screen = h.capture_screen();
    assert!(!screen.contains(old_title), "{screen}");
    assert!(!screen.contains("Not responding"), "{screen}");
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn daemon_group_move_preserves_live_terminal_and_restarts_in_target_profile() {
    use agent_of_empires::{
        daemon::{
            CreateProfileBody, GroupLocation, MoveGroupBody, ProfileMutation, RuntimeSnapshot,
            SessionMutation, StartSessionBody,
        },
        session::{Group, Instance, Status},
    };
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("native_group_move");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let bin = h.install_path_command("group-agent");
    let agent = bin.join("group-agent");
    std::fs::write(&agent, "#!/bin/sh\nwhile true; do sleep 1; done\n").unwrap();
    let app = crate::harness::app_dir_in(h.home_path());
    let config_path = app.join("config.toml");
    let mut config = std::fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[session.custom_agents]\ngroup-agent = {}\n",
        serde_json::to_string(&agent.to_str().unwrap()).unwrap()
    ));
    std::fs::write(config_path, config).unwrap();
    let mut row = Instance::new("group live", h.project_path().to_str().unwrap());
    row.tool = "group-agent".into();
    row.command = agent.to_string_lossy().into_owned();
    row.status = Status::Stopped;
    row.group_path = "team/sub".into();
    let id = row.id.clone();
    std::fs::write(
        app.join("profiles/default/sessions.json"),
        serde_json::to_vec(&[row]).unwrap(),
    )
    .unwrap();
    let mut team = Group::new("team", "team");
    team.collapsed = true;
    std::fs::write(
        app.join("profiles/default/groups.json"),
        serde_json::to_vec(&[team]).unwrap(),
    )
    .unwrap();
    let migrated = h.run_cli(&["migrate"]);
    assert!(
        migrated.status.success(),
        "{}",
        String::from_utf8_lossy(&migrated.stderr)
    );
    std::fs::write(app.join(".schema_version"), b"30").unwrap();
    std::fs::remove_file(app.join("pending-purge-owners.json")).unwrap();
    let started = h.run_cli(&["serve", "--core-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let sdk = agent_of_empires::daemon::local_unix_client(app.join("daemon/api.sock")).unwrap();
    let epoch = sdk.runtime_info().await.unwrap().epoch;
    sdk.mutate_profile(
        &ProfileMutation::Create(CreateProfileBody {
            name: "destination".into(),
        }),
        &epoch,
    )
    .await
    .unwrap();
    sdk.mutate_session(
        &id,
        &SessionMutation::Start(StartSessionBody::default()),
        &epoch,
    )
    .await
    .unwrap();
    let panes = || {
        let output = std::process::Command::new("tmux")
            .arg("-S")
            .arg(h.home_path().join("tmux.sock"))
            .args([
                "list-panes",
                "-a",
                "-F",
                "#{pane_id} #{pane_pid} #{pane_current_path}",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let original_panes = panes();
    let http = reqwest::Client::builder()
        .unix_socket(app.join("daemon/api.sock"))
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    sdk.create_group(
        &agent_of_empires::daemon::CreateGroupBody {
            group: GroupLocation {
                profile: "default".into(),
                path: "empty".into(),
            },
            sessions: None,
        },
        &epoch,
    )
    .await
    .unwrap();
    for _ in 0..2 {
        sdk.collapse_group(
            &agent_of_empires::daemon::CollapseGroupBody {
                group: GroupLocation {
                    profile: "default".into(),
                    path: "empty".into(),
                },
                collapsed: true,
            },
            &epoch,
        )
        .await
        .unwrap();
    }
    for (source_profile, source_path, target_profile, target_path) in [
        ("default", "team", "destination", "moved"),
        ("destination", "moved", "destination", "renamed"),
        ("default", "empty", "destination", "empty moved"),
    ] {
        let receipt = sdk
            .move_group(
                &MoveGroupBody {
                    source: GroupLocation {
                        profile: source_profile.into(),
                        path: source_path.into(),
                    },
                    target: GroupLocation {
                        profile: target_profile.into(),
                        path: target_path.into(),
                    },
                },
                &epoch,
            )
            .await
            .unwrap();
        let snapshot: RuntimeSnapshot = http
            .get("http://localhost/api/runtime/snapshot")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snapshot.cursor.epoch, receipt.epoch);
        assert!(snapshot.cursor.revision >= receipt.revision);
        let moved = snapshot
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(moved.profile, "destination");
        assert_eq!(
            moved.group_path,
            if source_path == "team" {
                "moved/sub"
            } else {
                "renamed/sub"
            }
        );
        assert!(snapshot
            .contents
            .profiles
            .iter()
            .find(|profile| profile.name == target_profile)
            .unwrap()
            .groups
            .iter()
            .any(|group| group.path == target_path && group.collapsed));
        assert_eq!(panes(), original_panes);
    }
    let rows: Vec<Instance> = serde_json::from_slice(
        &std::fs::read(app.join("profiles/destination/sessions.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        rows.iter().find(|row| row.id == id).unwrap().group_path,
        "renamed/sub"
    );
    sdk.mutate_session(&id, &SessionMutation::Stop, &epoch)
        .await
        .unwrap();
    sdk.mutate_session(
        &id,
        &SessionMutation::Start(StartSessionBody::default()),
        &epoch,
    )
    .await
    .unwrap();
    let restarted = panes();
    assert!(String::from_utf8_lossy(&restarted).contains(h.project_path().to_str().unwrap()));
    for (path, mode, retains_session) in [
        (
            "renamed",
            agent_of_empires::daemon::DeleteGroupMode::KeepSessions,
            true,
        ),
        (
            "empty moved",
            agent_of_empires::daemon::DeleteGroupMode::EmptyOnly,
            false,
        ),
    ] {
        let receipt = sdk
            .delete_group(
                &agent_of_empires::daemon::DeleteGroupBody {
                    group: GroupLocation {
                        profile: "destination".into(),
                        path: path.into(),
                    },
                    mode,
                    cleanup: Default::default(),
                },
                &epoch,
            )
            .await
            .unwrap();
        let ids: Vec<_> = receipt
            .outcome
            .sessions
            .iter()
            .map(|row| row.id.as_str())
            .collect();
        assert_eq!(
            ids,
            if retains_session {
                vec![id.as_str()]
            } else {
                Vec::new()
            }
        );
        let snapshot: RuntimeSnapshot = http
            .get("http://localhost/api/runtime/snapshot")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snapshot.cursor.epoch, receipt.cursor.epoch);
        assert!(snapshot.cursor.revision >= receipt.cursor.revision);
        let row = snapshot
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(row.profile, "destination");
        assert!(row.group_path.is_empty());
        let prefix = format!("{path}/");
        assert!(!snapshot
            .contents
            .profiles
            .iter()
            .find(|profile| profile.name == "destination")
            .unwrap()
            .groups
            .iter()
            .any(|group| group.path == path || group.path.starts_with(&prefix)));
        assert_eq!(panes(), restarted);
    }
    sdk.mutate_session(&id, &SessionMutation::Stop, &epoch)
        .await
        .unwrap();
    let purged = sdk
        .purge_session(
            &id,
            &agent_of_empires::daemon::DeleteSessionBody::default(),
            &epoch,
        )
        .await
        .unwrap();
    assert!(
        matches!(purged.outcome, agent_of_empires::daemon::PurgeOutcome::Deleted { cleanup_errors, .. } if cleanup_errors.is_empty())
    );
    let snapshot: RuntimeSnapshot = http
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snapshot.cursor.epoch, purged.cursor.epoch);
    assert!(snapshot.cursor.revision >= purged.cursor.revision);
    assert!(!snapshot.contents.sessions.iter().any(|row| row.id == id));
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn native_creation_hooks_preserve_borrowed_scratch_resources() {
    use agent_of_empires::daemon::{
        ApiErrorCode, CreateSessionBody, CreationTrustRequest, DaemonClientError, PromptOrigin,
        RUNTIME_EPOCH_HEADER,
    };
    require_tmux!();
    if std::process::Command::new("curl")
        .arg("--version")
        .output()
        .is_err()
    {
        agent_of_empires::test_require::skip_or_fail("curl unavailable");
        return;
    }
    let real_git = which::which("git").expect("git is available");
    // Host git never runs repo hooks, so a `git` shim stands in for the
    // checkout: it runs `probe` around `git worktree add`.
    let add_shim = |probe: &std::path::Path, after: bool| {
        let run = format!("[ \"$is_add\" = 7 ] && sh {probe:?}");
        let body = if after {
            format!("{real_git:?} \"$@\"; rc=$?; {run}; exit $rc")
        } else {
            format!("{run}; exec {real_git:?} \"$@\"")
        };
        format!(
            "#!/bin/sh\n( while [ \"$1\" = -c ]; do shift 2; done; [ \"$1\" = worktree ] && [ \"$2\" = add ] && exit 7 ); is_add=$?\n{body}\n"
        )
    };
    for stage in [
        "on_create",
        "post_checkout",
        "checkout_failure",
        "invalid_target",
        "trust_before_git",
        "cancel_on_launch",
    ] {
        let mut h = TuiTestHarness::new_in_tmp("native_creation_resources");
        h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
        h.stop_daemon_on_drop();
        let bin = h.install_path_command("creation-agent");
        let agent = bin.join("creation-agent");
        std::fs::write(&agent, "#!/bin/sh\nexec sleep 120\n").unwrap();
        let app = crate::harness::app_dir_in(h.home_path());
        let config_path = app.join("config.toml");
        let mut config = std::fs::read_to_string(&config_path).unwrap();
        config.push_str(&format!(
            "\n[session.custom_agents]\ncreation-agent = {}\n",
            serde_json::to_string(agent.to_str().unwrap()).unwrap()
        ));
        std::fs::write(&config_path, &config).unwrap();
        let failed_checkout = h.home_path().join("failed-checkout-path");
        if stage == "checkout_failure" {
            let git = h.install_path_command("git").join("git");
            std::fs::write(&git, format!(
            "#!/bin/sh\n( while [ \"$1\" = -c ]; do shift 2; done; if [ \"$1\" = worktree ] && [ \"$2\" = add ]; then mkdir -p \"$3\"; printf preserved > \"$3/foreign-file\"; printf '%s' \"$3\" > {failed_checkout:?}; echo checkout-refused >&2; exit 1; fi ) || exit 1\nexec {real_git:?} \"$@\"\n"
        )).unwrap();
        }
        if matches!(stage, "post_checkout" | "trust_before_git") {
            let probe = h.home_path().join(if stage == "post_checkout" {
                "purge-owner.sh"
            } else {
                "trust-probe.sh"
            });
            let git = h.install_path_command("git").join("git");
            std::fs::write(&git, add_shim(&probe, stage == "post_checkout")).unwrap();
        }
        let daemon = h.run_cli(&["serve", "--core-only"]);
        assert!(
            daemon.status.success(),
            "{}",
            String::from_utf8_lossy(&daemon.stderr)
        );
        let socket = app.join("daemon/api.sock");
        let sdk = agent_of_empires::daemon::local_unix_client(&socket).unwrap();
        let epoch = sdk.runtime_info().await.unwrap().epoch;
        let owner_body: CreateSessionBody = serde_json::from_value(serde_json::json!({
            "title":"scratch owner", "path":"", "tool":"creation-agent", "scratch":true,
            "profile":"default",
        }))
        .unwrap();
        let owner = sdk
            .create_session(&owner_body, &epoch, PromptOrigin::Unknown)
            .await
            .unwrap()
            .outcome;
        let marker = PathBuf::from(&owner.project_path).join("borrowed-resource");
        std::fs::write(&marker, "must survive the owner purge").unwrap();
        if stage != "on_create" {
            let repo = git2::Repository::init(&owner.project_path).unwrap();
            let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
            let tree_id = repo.index().unwrap().write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            repo.commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
                .unwrap();
        }
        if stage == "invalid_target" {
            let blocked = h.home_path().join("not-a-directory");
            std::fs::write(&blocked, "preserve the obstruction").unwrap();
            config.push_str(&format!(
                "\n[worktree]\npath_template = {}\n",
                serde_json::to_string(blocked.join("checkout").to_str().unwrap()).unwrap()
            ));
            std::fs::write(&config_path, &config).unwrap();
        }
        let entered = h.home_path().join("launch-entered");
        let release = h.home_path().join("launch-release");
        if stage == "cancel_on_launch" {
            let command = format!("touch {entered:?}; i=0; while [ ! -f {release:?} ] && [ \"$i\" -lt 200 ]; do i=$((i+1)); sleep 0.05; done; test -f {release:?}");
            config.push_str(&format!(
                "\n[hooks]\non_launch = [{}]\n",
                serde_json::to_string(&command).unwrap()
            ));
            std::fs::write(&config_path, &config).unwrap();
        }
        let hook = h.home_path().join("purge-owner.sh");
        std::fs::write(&hook, format!(r#"#!/bin/sh
set -eu
curl --max-time 5 -fsS --unix-socket "{socket}" -H '{header}: {epoch}' -H 'Content-Type: application/json' -X DELETE --data '{{}}' http://localhost/api/sessions/{id} > /dev/null
"#, socket = socket.display(), header = RUNTIME_EPOCH_HEADER, id = owner.id)).unwrap();
        if stage == "on_create" {
            config.push_str(&format!(
                "\n[hooks]\non_create = [{}]\n",
                serde_json::to_string(&format!("sh {hook:?}")).unwrap()
            ));
            std::fs::write(&config_path, config).unwrap();
        }
        let trust_seen = h.home_path().join("trust-seen");
        if stage == "trust_before_git" {
            let source = PathBuf::from(&owner.project_path);
            let repo_config = source.join(".agent-of-empires/config.toml");
            std::fs::create_dir_all(repo_config.parent().unwrap()).unwrap();
            std::fs::write(repo_config, "[hooks]\non_create = [\"true\"]\n").unwrap();
            let hooks = agent_of_empires::session::HooksConfig {
                on_create: vec!["true".into()],
                ..Default::default()
            };
            let hash = agent_of_empires::session::config::repo_config::compute_hooks_hash(&hooks);
            let trust = app.join("trusted_repos.toml");
            std::fs::write(h.home_path().join("trust-probe.sh"), format!(r#"#!/bin/sh
if grep -Fq 'hooks_hash = "{hash}"' {trust:?}; then printf approved > {trust_seen:?}; else printf missing > {trust_seen:?}; fi
"#)).unwrap();
        }
        let mut borrower_body: CreateSessionBody = serde_json::from_value(serde_json::json!({
            "title":"scratch borrower", "path":owner.project_path, "tool":"creation-agent",
            "profile":"default",
            "worktree_enabled": stage != "on_create",
            "worktree_branch": (stage != "on_create").then_some("borrower"),
            "create_new_branch": stage != "on_create",
            "trust_hooks": (stage == "trust_before_git").then_some(true),
        }))
        .unwrap();
        if stage == "trust_before_git" {
            let source = PathBuf::from(&owner.project_path);
            let mcp_path = source.join(".mcp.json");
            let mcp = r#"{"mcpServers":{"local":{"command":"fixture-mcp","env":{"API_TOKEN":"secret-before-review"}},"remote":{"type":"http","url":"https://example.invalid/mcp","headers":{"Authorization":"secret-header"}}}}"#;
            std::fs::write(&mcp_path, mcp).unwrap();
            let request = CreationTrustRequest {
                path: owner.project_path.clone(),
                profile: Some("default".into()),
                scratch: false,
                generated_worktree_branch: None,
                create_new_branch: false,
            };
            let review = sdk.review_creation_trust(&request, &epoch).await.unwrap();
            let wire = serde_json::to_string(&review).unwrap();
            assert!(
                wire.contains("API_TOKEN")
                    && wire.contains("Authorization")
                    && wire.contains("fixture-mcp")
            );
            assert!(!wire.contains("secret-before-review") && !wire.contains("secret-header"));
            assert!(!app.join("trusted_repos.toml").exists());
            borrower_body.trust_review = Some(review.fingerprint);
            std::fs::write(
                &mcp_path,
                mcp.replace("secret-before-review", "secret-after-review"),
            )
            .unwrap();
            assert!(
                matches!(sdk.create_session(&borrower_body, &epoch, PromptOrigin::Unknown).await,
                Err(DaemonClientError::Status { code: Some(ApiErrorCode::CreationTrustChanged), body, .. })
                    if !["secret-before-review", "secret-after-review", "secret-header"]
                        .iter().any(|secret| body.contains(secret)))
            );
            assert!(!app.join("trusted_repos.toml").exists());
            let repo = git2::Repository::open(&source).unwrap();
            assert!(repo
                .find_branch("borrower", git2::BranchType::Local)
                .is_err());
            let rows = sdk.list_sessions(None).await.unwrap().sessions;
            assert_eq!(
                rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
                [owner.id.as_str()]
            );
            borrower_body.trust_review = Some(
                sdk.review_creation_trust(&request, &epoch)
                    .await
                    .unwrap()
                    .fingerprint,
            );
        }
        let creation = if stage == "cancel_on_launch" {
            let cancel = async {
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while !entered.exists() {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap();
                let rows = sdk.list_sessions(None).await.unwrap().sessions;
                let pending = rows.iter().find(|row| row.id != owner.id).unwrap();
                sdk.cancel_creation(&pending.id, &epoch).await.unwrap();
                std::fs::write(&release, "continue").unwrap();
            };
            let (result, ()) = tokio::join!(
                sdk.create_session(&borrower_body, &epoch, PromptOrigin::Unknown),
                cancel
            );
            assert!(
                matches!(&result, Err(DaemonClientError::Status { status, code: Some(ApiErrorCode::CreationCancelled), .. }) if *status == reqwest::StatusCode::CONFLICT),
                "{result:?}"
            );
            result
        } else {
            sdk.create_session(&borrower_body, &epoch, PromptOrigin::Unknown)
                .await
        };
        if matches!(
            stage,
            "checkout_failure" | "invalid_target" | "cancel_on_launch"
        ) {
            assert!(creation.is_err());
            if stage == "checkout_failure" {
                let checkout = std::fs::read_to_string(&failed_checkout).unwrap();
                assert_eq!(
                    std::fs::read(PathBuf::from(checkout).join("foreign-file")).unwrap(),
                    b"preserved"
                );
            }
            let repo = git2::Repository::open(&owner.project_path).unwrap();
            assert!(repo
                .find_branch("borrower", git2::BranchType::Local)
                .is_err());
            let rows = sdk.list_sessions(None).await.unwrap().sessions;
            assert_eq!(
                rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
                vec![owner.id.as_str()]
            );
            assert_eq!(
                std::fs::read_to_string(marker).unwrap(),
                "must survive the owner purge"
            );
            continue;
        }
        let borrower = creation.unwrap().outcome;
        assert_eq!(
            std::fs::read_to_string(marker).unwrap(),
            "must survive the owner purge"
        );
        let rows = sdk.list_sessions(None).await.unwrap().sessions;
        if stage == "trust_before_git" {
            assert_eq!(std::fs::read(&trust_seen).unwrap(), b"approved");
            assert!(rows.iter().any(|row| row.id == owner.id));
        } else {
            assert!(!rows.iter().any(|row| row.id == owner.id));
        }
        assert!(rows.iter().any(|row| row.id == borrower.id));
    }
}

/// The rollback is durable before the create request is answered, and so must
/// the snapshot `GET /api/sessions` serves: the failure arm publishes
/// synchronously, so the very first read after the response is already clean.
/// A publish only requested by the rollback (the ~2s background interval) made
/// this window observable, which is why there is no sleep here: a wait would
/// hide exactly the regression this test names.
#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn cancelled_creation_is_gone_from_the_first_read_after_the_failure() {
    use agent_of_empires::daemon::{
        ApiErrorCode, CreateSessionBody, DaemonClientError, PromptOrigin, RuntimeSnapshot,
    };
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("cancelled_creation_publish");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let agent = h
        .install_path_command("creation-agent")
        .join("creation-agent");
    std::fs::write(&agent, "#!/bin/sh\nexec sleep 120\n").unwrap();
    let app = crate::harness::app_dir_in(h.home_path());
    let config_path = app.join("config.toml");
    let mut config = std::fs::read_to_string(&config_path).unwrap();
    let entered = h.home_path().join("launch-entered");
    let release = h.home_path().join("launch-release");
    config.push_str(&format!(
        "\n[session.custom_agents]\ncreation-agent = {}\n",
        serde_json::to_string(agent.to_str().unwrap()).unwrap()
    ));
    std::fs::write(&config_path, &config).unwrap();

    let daemon = h.run_cli(&["serve", "--core-only"]);
    assert!(
        daemon.status.success(),
        "{}",
        String::from_utf8_lossy(&daemon.stderr)
    );
    let socket = app.join("daemon/api.sock");
    let sdk = agent_of_empires::daemon::local_unix_client(&socket).unwrap();
    let epoch = sdk.runtime_info().await.unwrap().epoch;
    let http = reqwest::Client::builder()
        .unix_socket(socket.clone())
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();

    let owner_body: CreateSessionBody = serde_json::from_value(serde_json::json!({
        "title":"rollback owner", "path":"", "tool":"creation-agent", "scratch":true,
        "profile":"default",
    }))
    .unwrap();
    let owner = sdk
        .create_session(&owner_body, &epoch, PromptOrigin::Unknown)
        .await
        .unwrap()
        .outcome;
    let repo = git2::Repository::init(&owner.project_path).unwrap();
    let signature = git2::Signature::now("Fixture", "fixture@example.invalid").unwrap();
    let tree_id = repo.index().unwrap().write_tree().unwrap();
    let tree = repo.find_tree(tree_id).unwrap();
    repo.commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
        .unwrap();

    // The gate hook is configured only now: the owner creation above must
    // launch normally, and the borrower's launch is the one cancelled.
    let mut config = std::fs::read_to_string(&config_path).unwrap();
    let gate = format!(
        "touch {entered:?}; i=0; while [ ! -f {release:?} ] && [ \"$i\" -lt 400 ]; do i=$((i+1)); sleep 0.05; done; test -f {release:?}"
    );
    config.push_str(&format!(
        "\n[hooks]\non_launch = [{}]\n",
        serde_json::to_string(&gate).unwrap()
    ));
    std::fs::write(&config_path, &config).unwrap();

    let body: CreateSessionBody = serde_json::from_value(serde_json::json!({
        "title":"rollback borrower", "path":owner.project_path, "tool":"creation-agent",
        "profile":"default", "worktree_enabled":true, "worktree_branch":"rollback-borrower",
        "create_new_branch":true,
    }))
    .unwrap();
    let cancel = async {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !entered.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the create reached its launch hooks");
        let rows = sdk.list_sessions(None).await.unwrap().sessions;
        let pending = rows.iter().find(|row| row.id != owner.id).unwrap();
        sdk.cancel_creation(&pending.id, &epoch).await.unwrap();
        std::fs::write(&release, "continue").unwrap();
    };
    let (result, ()) = tokio::join!(
        sdk.create_session(&body, &epoch, PromptOrigin::Unknown),
        cancel
    );
    assert!(
        matches!(
            &result,
            Err(DaemonClientError::Status {
                code: Some(ApiErrorCode::CreationCancelled),
                ..
            })
        ),
        "expected a cancelled creation, got {result:?}"
    );

    // No sleep between the failure response and either read: the rollback is
    // already durable, so the snapshot that served it must be too.
    let rows = sdk.list_sessions(None).await.unwrap().sessions;
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        vec![owner.id.as_str()],
        "the rolled-back creation was still served by GET /api/sessions"
    );
    let snapshot: RuntimeSnapshot = http
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        snapshot
            .contents
            .sessions
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        vec![owner.id.as_str()],
        "the runtime snapshot still advertises the rolled-back row"
    );
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn native_creation_progress_reports_phases_to_the_local_stream() {
    use agent_of_empires::daemon::{
        ApiErrorCode, CreateSessionBody, CreationPhase, CreationProgress, RuntimeConnection,
        RuntimeEvent, RUNTIME_EPOCH_HEADER,
    };
    const PHASE_TIMEOUT: Duration = Duration::from_secs(20);
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("native_creation_progress");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let bin = h.install_path_command("progress-agent");
    let agent = bin.join("progress-agent");
    std::fs::write(&agent, "#!/bin/sh\nexec sleep 120\n").unwrap();
    let app = crate::harness::app_dir_in(h.home_path());
    let config_path = app.join("config.toml");
    struct ReleaseHook(tempfile::TempDir);
    impl Drop for ReleaseHook {
        fn drop(&mut self) {
            let gate = self.0.path();
            if std::fs::write(gate.join("release"), []).is_err() || !gate.join("started").exists() {
                return;
            }
            let finished = gate.join("finished");
            let deadline = Instant::now() + Duration::from_secs(5);
            while !finished.exists() {
                if Instant::now() >= deadline {
                    eprintln!("creation hook did not acknowledge release before cleanup");
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    let release = ReleaseHook(tempfile::tempdir_in(h.home_path()).unwrap());
    let command = format!(
        ": > {gate:?}/started; echo building dependency graph; i=0; while [ -d {gate:?} ] && [ ! -f {gate:?}/release ] && [ \"$i\" -lt {max_polls} ]; do i=$((i+1)); sleep 0.05; done; if [ -d {gate:?} ]; then : > {gate:?}/finished; test -f {gate:?}/release; fi",
        gate = release.0.path(),
        max_polls = (PHASE_TIMEOUT * 6).as_millis() / 50
    );
    let mut config = std::fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[session.custom_agents]\nprogress-agent = {}\n",
        serde_json::to_string(agent.to_str().unwrap()).unwrap()
    ));
    config.push_str(&format!(
        "\n[hooks]\non_create = [{}]\n",
        serde_json::to_string(&command).unwrap()
    ));
    std::fs::write(&config_path, &config).unwrap();
    let daemon = h.run_cli(&["serve", "--core-only"]);
    assert!(
        daemon.status.success(),
        "{}",
        String::from_utf8_lossy(&daemon.stderr)
    );
    let socket = app.join("daemon/api.sock");
    let sdk = agent_of_empires::daemon::local_unix_client(&socket).unwrap();
    let epoch = sdk.runtime_info().await.unwrap().epoch;
    let http = reqwest::Client::builder()
        .unix_socket(socket.clone())
        .no_proxy()
        .timeout(PHASE_TIMEOUT * 5)
        .build()
        .unwrap();
    let endpoint = agent_of_empires::daemon::local_unix_endpoint(socket, None);
    let mut connection = RuntimeConnection::connect(&endpoint, None).await.unwrap();
    assert!(
        connection.creation_progress().is_empty(),
        "an idle daemon must not report progress"
    );
    let body: CreateSessionBody = serde_json::from_value(serde_json::json!({
        "title": "progress", "path": "", "tool": "progress-agent", "scratch": true,
        "profile": "default",
    }))
    .unwrap();

    async fn read_progress(
        connection: &mut RuntimeConnection,
        ready: impl Fn(&CreationProgress) -> bool,
    ) -> CreationProgress {
        tokio::time::timeout(PHASE_TIMEOUT, async {
            loop {
                match connection
                    .next_event()
                    .await
                    .expect("runtime stream stayed connected")
                {
                    RuntimeEvent::Progress(progress) => {
                        if let Some(entry) = progress.iter().find(|entry| ready(entry)) {
                            return entry.clone();
                        }
                    }
                    RuntimeEvent::Snapshot(_)
                    | RuntimeEvent::Sandbox(_)
                    | RuntimeEvent::OwnerDiagnostics(_) => {}
                }
            }
        })
        .await
        .expect("creation progress arrived")
    }

    let create_epoch = epoch.clone();
    let create = tokio::spawn(async move {
        http.post("http://localhost/api/sessions")
            .header(RUNTIME_EPOCH_HEADER, create_epoch)
            .json(&body)
            .send()
            .await
    });
    // Wait for the hook's command and output, not just its phase.
    let observed = read_progress(&mut connection, |entry| {
        entry.phase == CreationPhase::CreateHooks
            && !entry.cancelled
            && entry.command.is_some()
            && !entry.output.is_empty()
    })
    .await;
    assert_eq!(
        observed.command.as_deref(),
        Some(command.as_str()),
        "progress must name the running hook"
    );
    assert!(
        observed
            .output
            .iter()
            .any(|line| line.contains("building dependency graph")),
        "progress must carry the hook's first line, got: {:?}",
        observed.output
    );
    tokio::time::timeout(PHASE_TIMEOUT, async {
        while !connection
            .snapshot()
            .contents
            .sessions
            .iter()
            .any(|row| row.id == observed.session_id)
        {
            connection
                .next_snapshot()
                .await
                .expect("runtime stream stayed connected");
        }
    })
    .await
    .expect("the reservation reached the canonical snapshot");
    let pending = sdk
        .list_sessions(None)
        .await
        .unwrap()
        .sessions
        .into_iter()
        .find(|row| row.id == observed.session_id)
        .expect("the reservation is published while provisioning");
    assert_eq!(pending.title, "progress");
    assert!(
        sdk.cancel_creation(&pending.id, &epoch).await.is_ok(),
        "a pending creation accepts cancellation"
    );
    let observed = read_progress(&mut connection, |entry| entry.cancelled).await;
    assert_eq!(
        observed.session_id, pending.id,
        "the pending cancellation must name the creation it fences"
    );
    std::fs::write(release.0.path().join("release"), "continue").unwrap();
    let cancelled = create
        .await
        .unwrap()
        .expect("creation returned an HTTP response");
    assert_eq!(
        ApiErrorCode::from_headers(cancelled.status(), cancelled.headers(), false),
        Some(ApiErrorCode::CreationCancelled),
        "expected a cancellation response, got {}",
        cancelled.status()
    );
    tokio::time::timeout(PHASE_TIMEOUT, async {
        loop {
            match connection
                .next_event()
                .await
                .expect("runtime stream stayed connected")
            {
                RuntimeEvent::Progress(progress) if progress.is_empty() => break,
                _ => {}
            }
        }
    })
    .await
    .expect("progress cleared");
    assert!(connection.creation_progress().is_empty());
    let rows = sdk.list_sessions(None).await.unwrap().sessions;
    assert!(
        !rows.iter().any(|row| row.id == pending.id),
        "the cancelled creation left its reservation behind"
    );
}

#[cfg(unix)]
#[test]
#[parallel]
fn native_agent_ensure_uses_reused_daemon_launch_environment() {
    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("daemon_pane_env");
    h.stop_daemon_on_drop();
    h.set_env("AOE_NO_AUTOSTART", "1");
    h.set_env("AOE_TEST_PANE_SOURCE", "later-tui-marker");
    h.append_config(r#"environment = ["AOE_TEST_PANE_VALUE=global-marker"]"#);

    let profile = app_dir_in(h.home_path()).join("profiles/launch-env");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.toml"),
        r#"environment = ["AOE_TEST_PANE_VALUE=$AOE_TEST_PANE_SOURCE"]"#,
    )
    .unwrap();

    let record = h.home_path().join("pane-environment");
    let bin = h.install_path_command("fake-agent");
    std::fs::write(
        bin.join("fake-agent"),
        format!(
            r#"#!/bin/sh
set -eu
record={}
printf '%s\n' "${{AOE_TEST_PANE_VALUE-unset}}" > "$record.tmp"
mv "$record.tmp" "$record"
exec cat
"#,
            shell_words::quote(record.to_str().unwrap()),
        ),
    )
    .unwrap();

    // Seed tmux with the later TUI's marker. Only the Daemon gets a different value.
    h.tmux_new_detached("client-environment", "exec cat");
    let daemon = h
        .cli_command(&["serve", "--core-only"])
        .env("AOE_TEST_PANE_SOURCE", "daemon-marker")
        .output()
        .expect("start core daemon");
    assert!(
        daemon.status.success(),
        "{}",
        String::from_utf8_lossy(&daemon.stderr)
    );
    let owner = daemon_pid(&h).expect("core daemon PID");

    let project = h.project_path();
    h.run_cli_ok(&[
        "-p",
        "launch-env",
        "add",
        project.to_str().unwrap(),
        "-t",
        "Environment probe",
    ]);
    h.spawn(&["-p", "launch-env"]);
    h.wait_for_runtime_ready();
    h.wait_for("Environment probe");
    assert!(!record.exists(), "agent ran before the ensure gesture");

    h.send_keys("Tab");
    let observed = wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        std::fs::read_to_string(&record).map_err(|error| format!("waiting for agent: {error}"))
    });
    assert_eq!(observed, "daemon-marker\n");
    assert_eq!(daemon_pid(&h), Some(owner), "TUI replaced the daemon");
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn native_agent_hooks_can_reenter_without_releasing_launch_ownership() {
    use agent_of_empires::{
        daemon::{
            RuntimeSnapshot, StartSessionBody, RUNTIME_EPOCH_HEADER, RUNTIME_REVISION_HEADER,
        },
        session::{Instance, Status},
    };
    require_tmux!();
    if std::process::Command::new("curl")
        .arg("--version")
        .output()
        .is_err()
    {
        agent_of_empires::test_require::skip_or_fail("curl unavailable");
        return;
    }
    for operation in ["ensure", "start"] {
        let mut h = TuiTestHarness::new_in_tmp("native_agent_hooks");
        h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
        h.stop_daemon_on_drop();
        let bin = h.install_path_command("hook-agent");
        let agent = bin.join("hook-agent");
        let launched = h.home_path().join("agent-launched");
        std::fs::write(
            &agent,
            format!("#!/bin/sh\nprintf started >> {launched:?}\nexec sleep 120\n"),
        )
        .unwrap();
        let hook = h.home_path().join("reenter.sh");
        let completed = h.home_path().join("hook-completed");
        let app = crate::harness::app_dir_in(h.home_path());
        let config_path = app.join("config.toml");
        let mut config = std::fs::read_to_string(&config_path).unwrap();
        config.push_str(&format!(
            "\n[session.custom_agents]\nhook-agent = {}\n[hooks]\non_launch = [{}]\n",
            serde_json::to_string(&agent.to_str().unwrap()).unwrap(),
            serde_json::to_string(&format!("sh {hook:?}")).unwrap(),
        ));
        std::fs::write(config_path, config).unwrap();
        let mut row = Instance::new("hook launch", h.project_path().to_str().unwrap());
        row.tool = "hook-agent".into();
        row.command = agent.to_string_lossy().into_owned();
        row.status = Status::Stopped;
        let id = row.id.clone();
        std::fs::write(
            app.join("profiles/default/sessions.json"),
            serde_json::to_vec(&[row]).unwrap(),
        )
        .unwrap();
        let daemon = h.run_cli(&["serve", "--core-only"]);
        assert!(
            daemon.status.success(),
            "{}",
            String::from_utf8_lossy(&daemon.stderr)
        );
        let socket = app.join("daemon/api.sock");
        let sdk = agent_of_empires::daemon::local_unix_client(&socket).unwrap();
        let epoch = sdk.runtime_info().await.unwrap().epoch;
        let http = reqwest::Client::builder()
            .unix_socket(socket.as_path())
            .no_proxy()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap();
        let terminal: serde_json::Value = http
            .post(format!("http://localhost/api/sessions/{id}/terminal"))
            .header(RUNTIME_EPOCH_HEADER, &epoch)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let terminal_name = terminal["tmux_session"].as_str().unwrap();
        std::fs::write(&hook, format!(r#"#!/bin/sh
set -eu
if [ -f "{completed}" ]; then exit 0; fi
curl --max-time 3 -fsS --unix-socket "{socket}" -H '{header}: {epoch}' -H 'Content-Type: application/json' --data '{{"name":"hook-created"}}' http://localhost/api/profiles > /dev/null
test "$(curl --max-time 3 -sS -o /dev/null -w '%{{http_code}}' --unix-socket "{socket}" -H '{header}: {epoch}' -X POST http://localhost/api/sessions/{id}/stop)" = 409
tmux -S "$AOE_TMUX_SOCKET" kill-session -t "={terminal_name}"
printf done > "{completed}"
"#, completed = completed.display(), socket = socket.display(), header = RUNTIME_EPOCH_HEADER)).unwrap();
        let response = http
            .post(format!("http://localhost/api/sessions/{id}/{operation}"))
            .header(RUNTIME_EPOCH_HEADER, &epoch)
            .json(&serde_json::json!({"size": {"cols": 137, "rows": 41}}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let receipt_epoch = response
            .headers()
            .get(RUNTIME_EPOCH_HEADER)
            .expect("missing publication epoch")
            .to_str()
            .unwrap()
            .to_owned();
        let receipt_revision: u64 = response
            .headers()
            .get(RUNTIME_REVISION_HEADER)
            .expect("missing publication revision")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let started_response: serde_json::Value = response.json().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&completed).expect("hook could not reenter the daemon"),
            "done"
        );
        if operation == "start" {
            assert_eq!(
                started_response["auxiliary"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|item| item["target"]["kind"] == "host" && item["target"]["index"] == 0)
                    .and_then(|item| item["state"].as_str()),
                Some("absent"),
                "start republished a pre-hook observation"
            );
        }
        let snapshot: RuntimeSnapshot = http
            .get("http://localhost/api/runtime/snapshot")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(snapshot.cursor.epoch, receipt_epoch);
        assert!(snapshot.cursor.revision >= receipt_revision);
        let started = snapshot
            .contents
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert!(started.lifecycle_reservation.is_none());
        assert_eq!(
            started.agent_pane.state,
            agent_of_empires::session::PanePresence::Alive
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !launched.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "owner did not launch after its hook"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let ready = sdk
            .ensure_agent(&id, &StartSessionBody::default(), &epoch)
            .await
            .unwrap();
        assert_eq!(
            started.agent_pane.tmux_session.as_deref(),
            Some(ready.outcome.tmux_session.as_str())
        );
        let grid = std::process::Command::new("tmux")
            .arg("-S")
            .arg(h.home_path().join("tmux.sock"))
            .args([
                "display-message",
                "-p",
                "-t",
                &format!("={}:^.0", ready.outcome.tmux_session),
                "#{pane_width}x#{pane_height}",
            ])
            .output()
            .unwrap();
        assert!(
            grid.status.success(),
            "{}",
            String::from_utf8_lossy(&grid.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&grid.stdout).trim(), "137x41");
        assert_eq!(ready.cursor.epoch, epoch);
        assert_eq!(
            std::fs::read_to_string(&launched).unwrap(),
            "started",
            "warm ensure relaunched the agent"
        );
        if operation == "ensure" {
            let first = agent_of_empires::tmux::Session::generate_name(&id, "first");
            let second = agent_of_empires::tmux::Session::generate_name(&id, "second");
            let tmux = |args: &[&str]| {
                let output = std::process::Command::new("tmux")
                    .arg("-S")
                    .arg(h.home_path().join("tmux.sock"))
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            };
            tmux(&[
                "rename-session",
                "-t",
                &format!("={}:", ready.outcome.tmux_session),
                &first,
            ]);
            tmux(&["new-session", "-d", "-s", &second, "sleep 120"]);
            let inventory = || {
                let output = std::process::Command::new("tmux")
                    .arg("-S")
                    .arg(h.home_path().join("tmux.sock"))
                    .args([
                        "list-panes",
                        "-a",
                        "-F",
                        "#{session_id}|#{session_name}|#{pane_id}|#{pane_pid}|#{pid}",
                    ])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let mut rows = String::from_utf8(output.stdout)
                    .unwrap()
                    .lines()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                rows.sort();
                rows
            };
            let before = inventory();
            assert_eq!(
                before.len(),
                2,
                "fixture must contain both physical candidates"
            );
            let ambiguous = sdk
                .ensure_agent(&id, &StartSessionBody::default(), &epoch)
                .await;
            assert_eq!(
                inventory(),
                before,
                "ambiguous admission changed physical sessions; SDK result: {ambiguous:?}"
            );
            assert!(
                ambiguous.is_err(),
                "ambiguous existing agents admitted another launch: {ambiguous:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&launched).unwrap(),
                "started",
                "ambiguous observation relaunched the agent"
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let observed: RuntimeSnapshot = http
                    .get("http://localhost/api/runtime/snapshot")
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let agent = &observed
                    .contents
                    .sessions
                    .iter()
                    .find(|row| row.id == id)
                    .unwrap()
                    .agent_pane;
                if agent.state == agent_of_empires::session::PanePresence::Unknown {
                    assert!(
                        agent.tmux_session.is_none(),
                        "unknown identity retained a transport target"
                    );
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "ambiguous Agent remained attachable: {agent:?}"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            tmux(&["kill-session", "-t", &format!("={second}:")]);
            tmux(&[
                "rename-session",
                "-t",
                &format!("={first}:"),
                &ready.outcome.tmux_session,
            ]);
            assert!(h.run_cli(&["serve", "--stop"]).status.success());
            let readonly = h.run_cli(&["serve", "--core-only", "--read-only"]);
            assert!(
                readonly.status.success(),
                "{}",
                String::from_utf8_lossy(&readonly.stderr)
            );
            let readonly_epoch = sdk.runtime_info().await.unwrap().epoch;
            let viewing = sdk
                .ensure_agent(&id, &StartSessionBody::default(), &readonly_epoch)
                .await
                .unwrap();
            let killed = std::process::Command::new("tmux")
                .arg("-S")
                .arg(h.home_path().join("tmux.sock"))
                .args([
                    "kill-session",
                    "-t",
                    &format!("={}:", viewing.outcome.tmux_session),
                ])
                .output()
                .unwrap();
            assert!(
                killed.status.success(),
                "{}",
                String::from_utf8_lossy(&killed.stderr)
            );
            assert!(matches!(
                sdk.ensure_agent(&id, &StartSessionBody::default(), &readonly_epoch)
                    .await,
                Err(agent_of_empires::daemon::DaemonClientError::Status {
                    code: Some(agent_of_empires::daemon::ApiErrorCode::ReadOnly),
                    ..
                })
            ));
            assert_eq!(
                std::fs::read_to_string(&launched).unwrap(),
                "started",
                "read-only ensure revived the agent"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn daemon_trash_restore_purge_preserves_collisions_and_allows_retry() {
    use agent_of_empires::{
        daemon::RuntimeSnapshot,
        session::{Instance, Status, WorktreeInfo},
    };

    let mut h = TuiTestHarness::new_in_tmp("native_restore_collision");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let repo = h.project_path();
    let worktree = h.home_path().join("worktree");
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "-c",
                "user.name=E2E",
                "-c",
                "user.email=e2e@example.invalid",
            ])
            .args(args)
            .env("HOME", h.home_path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "--initial-branch=main"]);
    std::fs::write(repo.join("payload.txt"), "restore payload\n").unwrap();
    git(&["add", "payload.txt"]);
    git(&["commit", "-m", "fixture"]);
    git(&[
        "worktree",
        "add",
        "-b",
        "feature/restore",
        worktree.to_str().unwrap(),
    ]);
    let mut row = Instance::new("restore collision", worktree.to_str().unwrap());
    row.status = Status::Stopped;
    row.worktree_info = Some(WorktreeInfo {
        branch: "feature/restore".into(),
        main_repo_path: repo.to_string_lossy().into_owned(),
        managed_by_aoe: true,
        created_at: agent_of_empires::time::Timestamp::now(),
        base_branch: None,
    });
    let id = row.id.clone();
    let app = crate::harness::app_dir_in(h.home_path());
    std::fs::write(
        app.join("profiles/default/sessions.json"),
        serde_json::to_vec(&[row]).unwrap(),
    )
    .unwrap();
    let started = h.run_cli(&["serve", "--core-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let client = reqwest::Client::builder()
        .unix_socket(app.join("daemon/api.sock"))
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let base = format!("http://localhost/api/sessions/{id}");
    let sdk = agent_of_empires::daemon::local_unix_client(app.join("daemon/api.sock")).unwrap();
    let initial: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let epoch = initial.cursor.epoch;
    let moved = sdk
        .trash_session(
            &id,
            &agent_of_empires::daemon::TrashSessionBody::default(),
            &epoch,
        )
        .await
        .unwrap();
    assert!(matches!(
        moved.outcome.relocation,
        agent_of_empires::daemon::TrashRelocationOutcome::Relocated { warning: None }
    ));
    let moved: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let moved_row = moved
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    let first_trash_lifecycle_id = moved_row
        .trash_lifecycle_id
        .as_ref()
        .expect("trash snapshot must expose its durable identity");
    let holding = PathBuf::from(&moved_row.project_path);
    assert!(!worktree.exists());
    assert_eq!(
        std::fs::read_to_string(holding.join("payload.txt")).unwrap(),
        "restore payload\n"
    );
    std::fs::create_dir(&worktree).unwrap();
    let sentinel = worktree.join("unrelated.txt");
    std::fs::write(&sentinel, "keep me").unwrap();
    let rejected = client.post(format!("{base}/restore")).send().await.unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::CONFLICT);
    assert!(!rejected
        .headers()
        .contains_key(agent_of_empires::daemon::RUNTIME_REVISION_HEADER));
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep me");
    let snapshot: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = snapshot
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(row.trashed_at.is_some());
    assert_eq!(std::path::Path::new(&row.project_path), holding);
    std::fs::remove_file(sentinel).unwrap();
    std::fs::remove_dir(&worktree).unwrap();
    let restored = client.post(format!("{base}/restore")).send().await.unwrap();
    assert_eq!(
        restored.status(),
        reqwest::StatusCode::OK,
        "{}",
        restored.text().await.unwrap()
    );
    let snapshot: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = snapshot
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(row.trashed_at.is_none());
    assert!(row.trash_lifecycle_id.is_none());
    assert_eq!(row.status, Status::Stopped.wire_str());
    assert_eq!(std::path::Path::new(&row.project_path), worktree);
    assert!(!holding.exists());
    assert_eq!(
        std::fs::read_to_string(worktree.join("payload.txt")).unwrap(),
        "restore payload\n"
    );
    std::fs::create_dir(&holding).unwrap();
    let sentinel = holding.join("unrelated.txt");
    std::fs::write(&sentinel, "keep holding").unwrap();
    let response = client.post(format!("{base}/trash")).send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let outcome: serde_json::Value = response.json().await.unwrap();
    assert_eq!(outcome["outcome"]["relocation"]["status"], "failed");
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep holding");
    assert_eq!(
        std::fs::read_to_string(worktree.join("payload.txt")).unwrap(),
        "restore payload\n"
    );
    let snapshot: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = snapshot
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert!(row.trashed_at.is_some());
    assert!(row.trash_lifecycle_id.is_some());
    assert_ne!(
        row.trash_lifecycle_id.as_ref(),
        Some(first_trash_lifecycle_id)
    );
    assert_eq!(std::path::Path::new(&row.project_path), worktree);
    use agent_of_empires::daemon::{
        ApiErrorCode, DaemonClientError, DeleteSessionBody, PurgeOutcome, RuntimeFrame,
    };
    use futures_util::StreamExt;
    let stream = tokio::net::UnixStream::connect(app.join("daemon/api.sock"))
        .await
        .unwrap();
    let (mut updates, _) = tokio_tungstenite::client_async("ws://localhost/api/runtime/ws", stream)
        .await
        .unwrap();
    let dirty = worktree.join("dirty.txt");
    std::fs::write(&dirty, "preserve until forced").unwrap();
    let refused = sdk
        .purge_session(
            &id,
            &DeleteSessionBody {
                delete_worktree: true,
                expected_trash: true,
                expected_trashed_at: Some(
                    agent_of_empires::time::Timestamp::parse_rfc3339(
                        row.trashed_at.as_ref().unwrap(),
                    )
                    .unwrap(),
                ),
                expected_generation: Some(row.lifecycle_generation),
                expected_trash_lifecycle_id: row.trash_lifecycle_id.clone(),
                ..Default::default()
            },
            &epoch,
        )
        .await
        .expect_err("dirty worktree purge must fail");
    let DaemonClientError::Committed {
        cursor: failed_cursor,
        code,
    } = refused
    else {
        panic!("dirty purge must preserve its committed failure receipt: {refused}");
    };
    assert_eq!(code, ApiErrorCode::PurgeFailed);
    assert_eq!(failed_cursor.epoch, epoch);
    assert!(failed_cursor.revision > snapshot.cursor.revision);
    assert_eq!(
        std::fs::read_to_string(&dirty).unwrap(),
        "preserve until forced"
    );
    let retained: RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(retained.cursor.epoch, failed_cursor.epoch);
    assert!(retained.cursor.revision >= failed_cursor.revision);
    let retained = retained
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap();
    assert_eq!(retained.status, Status::Error.wire_str());
    assert!(retained.lifecycle_reservation.is_none());
    assert_eq!(retained.failed_purge_forced, Some(false));
    assert_eq!(retained.trash_lifecycle_id, row.trash_lifecycle_id);
    let receipt = sdk
        .purge_session(
            &id,
            &DeleteSessionBody {
                delete_worktree: true,
                delete_branch: true,
                force_failed: true,
                expected_trash: true,
                expected_trashed_at: Some(
                    agent_of_empires::time::Timestamp::parse_rfc3339(
                        retained.trashed_at.as_ref().unwrap(),
                    )
                    .unwrap(),
                ),
                expected_generation: Some(retained.lifecycle_generation),
                expected_trash_lifecycle_id: retained.trash_lifecycle_id.clone(),
                ..Default::default()
            },
            &epoch,
        )
        .await
        .unwrap();
    assert!(
        matches!(receipt.outcome, PurgeOutcome::Deleted { ref cleanup_errors, .. } if cleanup_errors.is_empty())
    );
    let reflected = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = updates.next().await.unwrap().unwrap();
            let tokio_tungstenite::tungstenite::Message::Text(text) = message else {
                continue;
            };
            if let RuntimeFrame::Snapshot(snapshot) =
                serde_json::from_str::<RuntimeFrame>(&text).unwrap()
            {
                if snapshot.cursor.revision >= receipt.cursor.revision {
                    break snapshot;
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(reflected.cursor.epoch, receipt.cursor.epoch);
    assert!(!reflected.contents.sessions.iter().any(|row| row.id == id));
    assert!(!worktree.exists());
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep holding");
    assert_eq!(
        std::fs::read_to_string(repo.join("payload.txt")).unwrap(),
        "restore payload\n"
    );
    let branch = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["show-ref", "--verify", "refs/heads/feature/restore"])
        .output()
        .unwrap();
    assert!(!branch.status.success());
    updates.close(None).await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
#[parallel]
async fn daemon_terminal_commands_apply_dimensions_archive_and_abandon_policy() {
    use agent_of_empires::session::{Instance, Status};

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("native_start_dimensions");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let bin = h.install_path_command("terminal-agent");
    let agent = bin.join("terminal-agent");
    std::fs::write(&agent, "#!/bin/sh\nwhile true; do sleep 1; done\n").unwrap();

    struct ReleaseHook(std::path::PathBuf);
    impl Drop for ReleaseHook {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, []);
        }
    }
    let entered = h.home_path().join("purge-entered");
    let release = ReleaseHook(h.home_path().join("purge-release"));
    let finished = h.home_path().join("purge-finished");
    let hook = h.home_path().join("purge-hook.sh");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.01; done\n: > '{}'\n",
            entered.display(),
            release.0.display(),
            finished.display()
        ),
    )
    .unwrap();
    let repo = h.project_path();
    let worktree = h.home_path().join("native-worktree");
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args([
                "-c",
                "user.name=E2E",
                "-c",
                "user.email=e2e@example.invalid",
            ])
            .args(args)
            .env("HOME", h.home_path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "--initial-branch=main"]);
    std::fs::write(repo.join("payload.txt"), "retained after abandon\n").unwrap();
    git(&["add", "payload.txt"]);
    git(&["commit", "-m", "fixture"]);
    git(&[
        "worktree",
        "add",
        "-b",
        "feature/native-terminal",
        worktree.to_str().unwrap(),
    ]);

    let app = crate::harness::app_dir_in(h.home_path());
    let config_path = app.join("config.toml");
    let mut config = std::fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[session.custom_agents]\nterminal-agent = {}\n",
        serde_json::to_string(&agent.to_str().unwrap()).unwrap()
    ));
    config.push_str(&format!(
        "\n[hooks]\non_destroy = [{}]\n",
        serde_json::to_string(&format!("sh '{}'", hook.display())).unwrap()
    ));
    std::fs::write(config_path, config).unwrap();
    let mut row = Instance::new("native dimensions", worktree.to_str().unwrap());
    row.tool = "terminal-agent".into();
    row.command = agent.to_string_lossy().into_owned();
    row.status = Status::Stopped;
    row.worktree_info = Some(agent_of_empires::session::WorktreeInfo {
        branch: "feature/native-terminal".into(),
        main_repo_path: repo.to_string_lossy().into_owned(),
        managed_by_aoe: true,
        created_at: agent_of_empires::time::Timestamp::now(),
        base_branch: None,
    });
    let id = row.id.clone();
    std::fs::write(
        app.join("profiles/default/sessions.json"),
        serde_json::to_vec(&[row]).unwrap(),
    )
    .unwrap();
    let started = h.run_cli(&["serve", "--core-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let client = reqwest::Client::builder()
        .unix_socket(app.join("daemon/api.sock"))
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let url = format!("http://localhost/api/sessions/{id}/start");
    let rejected = client
        .post(&url)
        .json(&serde_json::json!({"size": {"cols": 0, "rows": 49}}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let response = client
        .post(&url)
        .json(&serde_json::json!({"size": {"cols": 170, "rows": 49}}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        reqwest::StatusCode::OK,
        "{}",
        response.text().await.unwrap()
    );
    let panes = std::process::Command::new("tmux")
        .arg("-S")
        .arg(h.home_path().join("tmux.sock"))
        .args([
            "list-panes",
            "-a",
            "-F",
            "#{pane_id} #{pane_pid} #{pane_width}x#{pane_height}",
        ])
        .output()
        .unwrap();
    assert!(
        panes.status.success(),
        "{}",
        String::from_utf8_lossy(&panes.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&panes.stdout)
            .split_whitespace()
            .last(),
        Some("170x49")
    );
    let archive_url = format!("http://localhost/api/sessions/{id}/archive");
    for (body, retained) in [
        (
            serde_json::json!({"archived": true, "kill_pane": false}),
            true,
        ),
        (serde_json::json!({"archived": true}), false),
    ] {
        let response = client.patch(&archive_url).json(&body).send().await.unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::OK,
            "{}",
            response.text().await.unwrap()
        );
        for unarchive in [false, true] {
            if unarchive {
                let response = client
                    .patch(&archive_url)
                    .json(&serde_json::json!({"archived": false}))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    reqwest::StatusCode::OK,
                    "{}",
                    response.text().await.unwrap()
                );
            }
            let current = std::process::Command::new("tmux")
                .arg("-S")
                .arg(h.home_path().join("tmux.sock"))
                .args([
                    "list-panes",
                    "-a",
                    "-F",
                    "#{pane_id} #{pane_pid} #{pane_width}x#{pane_height}",
                ])
                .output()
                .unwrap();
            assert_eq!(current.status.success(), retained, "unarchive={unarchive}");
            if retained {
                assert_eq!(current.stdout, panes.stdout);
            }
        }
    }

    let sdk = agent_of_empires::daemon::local_unix_client(app.join("daemon/api.sock")).unwrap();
    let initial: agent_of_empires::daemon::RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let epoch = initial.cursor.epoch;
    sdk.mutate_session(
        &id,
        &agent_of_empires::daemon::SessionMutation::Start(Default::default()),
        &epoch,
    )
    .await
    .unwrap();
    let live = std::process::Command::new("tmux")
        .arg("-S")
        .arg(h.home_path().join("tmux.sock"))
        .args(["list-panes", "-a", "-F", "#{pane_id}"])
        .output()
        .unwrap();
    assert!(
        live.status.success(),
        "{}",
        String::from_utf8_lossy(&live.stderr)
    );
    let pane_id = String::from_utf8(live.stdout).unwrap().trim().to_string();
    let mut connection = tokio::net::UnixStream::connect(app.join("daemon/api.sock"))
        .await
        .unwrap();
    let body = serde_json::to_string(&agent_of_empires::daemon::DeleteSessionBody {
        delete_worktree: true,
        delete_branch: true,
        delete_sandbox: true,
        force_delete: true,
        keep_scratch: false,
        use_cleanup_defaults: false,
        expected_trash: false,
        ..Default::default()
    })
    .unwrap();
    let request = format!("DELETE /api/sessions/{id} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n{}: {epoch}\r\nContent-Length: {}\r\n\r\n{body}",
        agent_of_empires::daemon::RUNTIME_EPOCH_HEADER, body.len());
    tokio::io::AsyncWriteExt::write_all(&mut connection, request.as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !entered.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("purge must enter the held on_destroy hook");
    drop(connection);
    let pending: agent_of_empires::daemon::RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let reservation = pending
        .contents
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap()
        .lifecycle_reservation
        .as_ref()
        .unwrap();
    assert_eq!(
        reservation.op,
        agent_of_empires::session::LifecycleOperation::Purge
    );
    let receipt = tokio::time::timeout(
        Duration::from_secs(5),
        sdk.mutate_session(
            &id,
            &agent_of_empires::daemon::SessionMutation::AbandonPurge(
                agent_of_empires::daemon::AbandonPurgeBody {
                    expected_generation: std::num::NonZeroU64::new(reservation.generation).unwrap(),
                },
            ),
            &epoch,
        ),
    )
    .await
    .expect("abandon must not wait for the disconnected purge")
    .unwrap();
    let reflected: agent_of_empires::daemon::RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(receipt.epoch, reflected.cursor.epoch);
    assert!(reflected.cursor.revision >= receipt.revision);
    assert!(!reflected.contents.sessions.iter().any(|row| row.id == id));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let current = std::process::Command::new("tmux")
                .arg("-S")
                .arg(h.home_path().join("tmux.sock"))
                .args(["display-message", "-p", "-t", &pane_id, "#{pane_id}"])
                .output()
                .unwrap();
            if !current.status.success() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("daemon-owned abandon cleanup must remove the real pane");
    assert!(
        !finished.exists(),
        "abandon must not claim that the original hook completed"
    );
    std::fs::write(&release.0, []).unwrap();
    let stopped = h.run_cli(&["serve", "--stop"]);
    assert!(
        stopped.status.success(),
        "{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(
        finished.exists(),
        "shutdown must drain the disconnected purge"
    );
    git(&["show-ref", "--verify", "refs/heads/feature/native-terminal"]);
    assert_eq!(
        std::fs::read_to_string(worktree.join("payload.txt")).unwrap(),
        "retained after abandon\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join("payload.txt")).unwrap(),
        "retained after abandon\n"
    );
    let restarted = h.run_cli(&["serve", "--core-only"]);
    assert!(
        restarted.status.success(),
        "{}",
        String::from_utf8_lossy(&restarted.stderr)
    );
    let client = reqwest::Client::builder()
        .unix_socket(app.join("daemon/api.sock"))
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let after: agent_of_empires::daemon::RuntimeSnapshot = client
        .get("http://localhost/api/runtime/snapshot")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(after.cursor.epoch, epoch);
    assert!(
        !after.contents.sessions.iter().any(|row| row.id == id),
        "the disconnected purge must not resurrect a row after abandon"
    );
}

/// `R` opens Connections, and Enter on its Web dashboard row opens the
/// serve ModePicker, which must render both cards (Local + Internet) and
/// surface the transport-picker-deferred hint on the Tunnel card ("Pick
/// transport on next screen.").
#[test]
#[parallel]
fn tui_serve_dialog_opens_to_mode_picker() {
    require_tmux!();

    let mut h = TuiTestHarness::new("serve_mode_picker");
    h.spawn_tui();

    h.wait_for(" aoe ");
    h.send_keys("R");
    h.wait_for("Connections");
    h.send_keys("Enter");

    h.wait_for("How should this be reachable?");
    h.assert_screen_contains("Local network");
    h.assert_screen_contains("Internet (HTTPS)");
    // The Tunnel card defers the transport choice to the next screen.
    // If this line disappears, the ModePicker copy is out of sync with
    // the Confirm-screen picker it hands off to.
    h.assert_screen_contains("Pick transport on next screen.");
}

/// Esc dismisses the serve dialog and returns to the home screen
/// without spawning anything. Regression guard against state-transition
/// bugs where ModePicker might latch onto a stale mode.
#[test]
#[parallel]
fn tui_serve_dialog_escape_returns_home() {
    require_tmux!();

    let mut h = TuiTestHarness::new("serve_mode_picker_esc");
    h.spawn_tui();

    h.wait_for(" aoe ");
    h.send_keys("R");
    h.wait_for("Connections");
    h.send_keys("Enter");
    h.wait_for("How should this be reachable?");

    h.send_keys("Escape");
    // Home-screen footer is the tell that we've returned.
    h.wait_for("No sessions yet");
}

/// Core-only runtime leaves Web idle; promotion requires explicit TUI reconnect.
#[test]
#[parallel]
fn tui_footer_web_entry_tracks_core_to_web_promotion() {
    require_tmux!();
    let what = if cfg!(feature = "web") { "Web" } else { "API" };
    let mut h = TuiTestHarness::new("serve_footer_entry");
    h.stop_daemon_on_drop();
    h.spawn_tui();
    h.wait_for(" aoe ");
    h.wait_for(&format!("R {what}"));
    assert!(!h.capture_screen().contains(&format!("R \u{25CF} {what}")));

    h.start_daemon();
    h.wait_for("Not responding");
    h.send_keys("r");
    h.wait_for_absent("Not responding", Duration::from_secs(10));
    h.wait_for(&format!("R \u{25CF} {what}"));
}

/// A served dashboard puts a `web ↗` link on the sidebar header; a click opens the URL
/// `aoe serve` wrote, token and all, though the screen never shows the token. A build
/// without the dashboard bundle serves only the API and shows no link.
#[test]
#[parallel]
fn tui_header_web_link_opens_the_served_dashboard() {
    require_tmux!();
    let mut h = TuiTestHarness::new("serve_header_web_link");
    h.stop_daemon_on_drop();
    let opened = h.home_path().join("opened-urls.txt");
    h.set_env("AOE_OPEN_URL_TO", opened.as_os_str());
    h.start_daemon_with(&["--behind-proxy", "--allowed-host", "127.0.0.1", "--no-open"]);
    let url = std::fs::read_to_string(app_dir_in(h.home_path()).join("serve.url"))
        .expect("serve.url")
        .lines()
        .next()
        .expect("primary URL")
        .to_owned();
    let token = url.split_once("token=").map(|(_, t)| t.to_owned());
    h.spawn_tui_sized(200, 30);
    if !cfg!(feature = "web") {
        // The probe result that lights the R entry is the one that would carry the URL.
        h.wait_for("R \u{25CF} API");
        let screen = h.capture_screen();
        assert!(!screen.contains("web \u{2197}"), "{screen}");
        return;
    }
    h.wait_for("web \u{2197}");
    let screen = h.capture_screen();
    if let Some(token) = &token {
        assert!(
            !screen.contains(token.as_str()),
            "token on screen:\n{screen}"
        );
    }
    let (row, line) = screen
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains("web \u{2197}"))
        .map(|(i, l)| (i as u16 + 1, l.to_string()))
        .expect("link row");
    let col = line[..line.find("web \u{2197}").unwrap()].chars().count() as u16 + 2;
    h.send_mouse_click(0, col, row);
    wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
        let got = std::fs::read_to_string(&opened).unwrap_or_default();
        (got.trim() == url).then_some(()).ok_or(got)
    });
    h.wait_for("opened the web dashboard");
}

/// `aoe serve` must spawn a child that actually binds the port and
/// stays alive. Regression guard for the self-detection bug where the parent
/// pre-wrote the child's PID into `serve.pid`, then the child re-entered
/// `run()`, found its own PID via `daemon_pid()`, and bailed with
/// "A serve daemon is already running"; about itself.
#[test]
#[parallel]
fn cli_serve_daemon_starts_and_stops_cleanly() {
    let h = TuiTestHarness::new("serve_daemon_lifecycle");
    // Plain `aoe serve` backgrounds; the deprecated `--daemon` does the same and says so.
    let mut plain_port = 0;
    for deprecated in [false, true] {
        let port = pick_free_port();
        if !deprecated {
            plain_port = port;
        }
        let port_s = port.to_string();

        let mut argv = vec![
            "serve",
            "--port",
            &port_s,
            "--no-auth",
            "--behind-proxy",
            "--allowed-host",
            "127.0.0.1",
        ];
        if deprecated {
            argv.push("--daemon");
        }
        let start = h.run_cli(&argv);
        let stdout = String::from_utf8_lossy(&start.stdout);
        let stderr = String::from_utf8_lossy(&start.stderr);
        assert!(
            start.status.success(),
            "aoe serve failed.\nstdout: {stdout}\nstderr: {stderr}",
        );
        assert!(
            stdout.contains("aoe is running in the background"),
            "{stdout}"
        );
        assert!(stdout.contains(&format!(":{port}/")), "{stdout}");
        assert_eq!(
            stderr.contains("--daemon is now the default"),
            deprecated,
            "{stderr}"
        );
        // Only plain `aoe serve` opens its loopback URL, once; the deprecated
        // `--daemon` iteration runs second and must add nothing.
        let opens =
            std::fs::read_to_string(h.home_path().join("browser-opens.txt")).unwrap_or_default();
        let opened: Vec<&str> = opens.lines().collect();
        if cfg!(feature = "web") {
            assert_eq!(opened.len(), 1, "{opens}");
            assert!(opened[0].contains(&format!(":{plain_port}/")), "{opens}");
        } else {
            assert!(opened.is_empty(), "{opens}");
        }

        let pid_path = daemon_pid_path(&h);
        assert!(
            wait_for_port(port, Duration::from_secs(10)),
            "daemon never bound port {} (child likely self-detected and exited).\n\
         pid file exists: {}\n\
         debug.log:\n{}",
            port,
            pid_path.exists(),
            std::fs::read_to_string(pid_path.with_file_name("debug.log")).unwrap_or_default(),
        );

        let pid: i32 = std::fs::read_to_string(&pid_path)
            .expect("serve.pid should exist after daemon starts")
            .trim()
            .parse()
            .expect("serve.pid should contain a valid integer");
        assert!(
            pid_alive(pid),
            "child PID {} not alive after port bind",
            pid
        );

        let stop = h.run_cli(&["serve", "--stop"]);
        assert!(
            stop.status.success(),
            "aoe serve --stop failed.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&stop.stdout),
            String::from_utf8_lossy(&stop.stderr),
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        while pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !pid_alive(pid),
            "daemon PID {} still alive after --stop",
            pid
        );
        assert!(
            !pid_path.exists(),
            "serve.pid should be cleaned up after --stop, found at {}",
            pid_path.display()
        );
    }
}
#[cfg(target_os = "linux")]
#[test]
#[parallel]
fn migration_contention_does_not_block_runtime_publication() {
    use fs2::FileExt;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("runtime_migration_contention");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let project = h.project_path();
    let added = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "--title",
        "blocked-metadata",
    ]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    h.run_cli_ok(&["serve", "--stop"]);
    let app = crate::harness::app_dir_in(h.home_path());
    let rows_path = app.join("profiles/default/sessions.json");
    let mut rows: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&rows_path).unwrap()).unwrap();
    let row = rows
        .iter_mut()
        .find(|row| row["title"] == "blocked-metadata")
        .unwrap();
    let id = row["id"].as_str().unwrap().to_owned();
    row["status"] = serde_json::json!("stopped");
    std::fs::write(&rows_path, serde_json::to_vec(&rows).unwrap()).unwrap();
    let started = h.run_cli(&["serve", "--core-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let pid: u32 = std::fs::read_to_string(app.join("serve.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let lock_path = app.join(".v027-sandbox-transition.lock");
    let transition = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    transition.lock_exclusive().unwrap();
    let socket = app.join("daemon/api.sock");
    let mut mutation = UnixStream::connect(&socket).unwrap();
    mutation
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let body = r#"{"pinned":true}"#;
    write!(mutation, "PATCH /api/sessions/{id}/pin HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let waiting = std::fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .flatten()
            .any(|entry| {
                std::fs::read_link(entry.path()).ok().as_deref() == Some(lock_path.as_path())
            });
        if waiting {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "mutation never reached the held transition lock"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut capture = UnixStream::connect(&socket).unwrap();
    capture
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    capture
        .write_all(b"GET /api/runtime HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    capture
        .read_to_string(&mut response)
        .expect("waiting for migration must not hold publication");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    fs2::FileExt::unlock(&transition).unwrap();
    response.clear();
    mutation.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response
        .to_ascii_lowercase()
        .contains("aoe-runtime-revision:"));
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(rows_path).unwrap()).unwrap();
    assert!(rows.iter().find(|row| row["id"] == id).unwrap()["pinned_at"].is_string());
}

#[cfg(unix)]
#[test]
#[parallel]
fn daemon_stop_reports_docker_failure_without_blocking_publication() {
    use std::io::{Read, Write};
    use std::os::unix::{fs::PermissionsExt, net::UnixStream};

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("runtime_stop_failure");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let entered = h.home_path().join("stop-entered");
    let release = h.home_path().join("stop-release");
    let missing = h.home_path().join("container-missing");
    struct ReleaseOnDrop(PathBuf);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, b"");
        }
    }
    let _release = ReleaseOnDrop(release.clone());
    let bin = h.home_path().join("docker-fixture");
    std::fs::create_dir(&bin).unwrap();
    let docker = bin.join("docker");
    std::fs::write(
        &docker,
        format!(
            r#"#!/bin/sh
case " $* " in
  *" inspect "*) echo 'simulated inspect failure' >&2; exit 17 ;;
  *" stop "*)
    if [ -e '{}' ]; then
      echo 'Error response from daemon: No such container: fixture' >&2
      exit 1
    fi
    touch '{}'
    tries=0
    while [ ! -e '{}' ]; do
      tries=$((tries + 1))
      [ "$tries" -lt 1000 ] || exit 124
      sleep 0.01
    done
    echo 'simulated stop failure' >&2
    exit 19 ;;
esac
exit 0
"#,
            missing.display(),
            entered.display(),
            release.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
    h.add_path_dir(&bin);
    let project = h.project_path();
    let added = h.run_cli(&["add", project.to_str().unwrap(), "--title", "stop-failure"]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    h.run_cli_ok(&["serve", "--stop"]);
    let app = crate::harness::app_dir_in(h.home_path());
    let rows_path = app.join("profiles/default/sessions.json");
    let mut rows: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&rows_path).unwrap()).unwrap();
    let row = rows
        .iter_mut()
        .find(|row| row["title"] == "stop-failure")
        .unwrap();
    let id = row["id"].as_str().unwrap().to_owned();
    row["status"] = serde_json::json!("idle");
    row["sandbox_info"] = serde_json::json!({"enabled": true, "image": "fixture", "container_name": format!("aoe-{id}")});
    std::fs::write(&rows_path, serde_json::to_vec(&rows).unwrap()).unwrap();
    let started = h.run_cli(&["serve", "--core-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let socket = app.join("daemon/api.sock");
    let mut stopping = UnixStream::connect(&socket).unwrap();
    stopping
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(stopping, "POST /api/sessions/{id}/stop HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !entered.exists() {
        assert!(Instant::now() < deadline, "stop never reached Docker");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut capture = UnixStream::connect(&socket).unwrap();
    capture
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    capture
        .write_all(b"GET /api/runtime HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    capture
        .read_to_string(&mut response)
        .expect("resource teardown must not hold publication");
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    std::fs::write(&release, b"").unwrap();
    response.clear();
    stopping.read_to_string(&mut response).unwrap();
    assert!(
        response.starts_with("HTTP/1.1 500"),
        "failed teardown was acknowledged: {response}"
    );
    assert!(!response
        .to_ascii_lowercase()
        .contains("aoe-runtime-revision:"));
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(&rows_path).unwrap()).unwrap();
    let row = rows.iter().find(|row| row["id"] == id).unwrap();
    assert_eq!(row["status"], "error");
    assert!(row
        .get("lifecycle_reservation")
        .is_none_or(serde_json::Value::is_null));
    std::fs::write(&missing, b"").unwrap();
    let mut retry = UnixStream::connect(&socket).unwrap();
    retry
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(retry, "POST /api/sessions/{id}/stop HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    response.clear();
    retry.read_to_string(&mut response).unwrap();
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "absent container prevented recovery: {response}"
    );
    let body: serde_json::Value =
        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["status"], "Stopped");
    assert!(response
        .to_ascii_lowercase()
        .contains("aoe-runtime-revision:"));
}

#[cfg(unix)]
#[test]
#[parallel]
fn read_only_terminal_view_does_not_create_shell() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    require_tmux!();
    let mut h = TuiTestHarness::new_in_tmp("readonly_terminal_lifecycle");
    h.set_env("AGENT_OF_EMPIRES_PROFILE", "default");
    h.stop_daemon_on_drop();
    let project = h.project_path();
    let added = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "--title",
        "readonly-shell",
    ]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    h.run_cli_ok(&["serve", "--stop"]);
    let app = crate::harness::app_dir_in(h.home_path());
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&std::fs::read(app.join("profiles/default/sessions.json")).unwrap())
            .unwrap();
    let id = rows
        .iter()
        .find(|row| row["title"] == "readonly-shell")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    let started = h.run_cli(&["serve", "--core-only", "--read-only"]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let mut wire = UnixStream::connect(app.join("daemon/api.sock")).unwrap();
    wire.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(wire, "GET /sessions/{id}/terminal/live-ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").unwrap();
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        assert!(headers.len() < 8192);
        let mut byte = [0];
        wire.read_exact(&mut byte).unwrap();
        headers.push(byte[0]);
    }
    assert!(headers.starts_with(b"HTTP/1.1 101 "));
    let mut frame = [0; 2];
    wire.read_exact(&mut frame).unwrap();
    assert_eq!(
        frame[0], 0x88,
        "missing shell must close, not stream a new pane"
    );
    assert!(frame[1] <= 125);
    let mut close = vec![0; usize::from(frame[1])];
    wire.read_exact(&mut close).unwrap();
    assert_eq!(close.get(..2), Some(1013u16.to_be_bytes().as_slice()));
    let panes = std::process::Command::new("tmux")
        .arg("-S")
        .arg(h.home_path().join("tmux.sock"))
        .args(["list-sessions", "-F", "#{session_name}"])
        .output()
        .unwrap();
    assert!(
        panes.stdout.is_empty(),
        "read-only viewing created a shell: {}",
        String::from_utf8_lossy(&panes.stdout)
    );
}

/// Restart retains exposure policy after renaming the bootstrap profile.
#[test]
#[parallel]
fn cli_serve_restart_replays_launch_state() {
    let h = TuiTestHarness::new("serve_restart_replays");
    let port = pick_free_port();
    let port_s = port.to_string();

    let core = h.run_cli(&["serve", "--core-only"]);
    assert!(
        core.status.success(),
        "{}",
        String::from_utf8_lossy(&core.stderr)
    );
    let core_pid: i32 = std::fs::read_to_string(daemon_pid_path(&h))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let invalid = h.run_cli(&[
        "serve",
        "--host",
        "0.0.0.0",
        "--no-auth",
        // Invalid on purpose: --behind-proxy without --allowed-host fails
        // validate_behind_proxy_allowlist, before the running core is stopped.
        "--behind-proxy",
    ]);
    assert!(!invalid.status.success());
    assert!(
        pid_alive(core_pid),
        "invalid exposure stopped the running core"
    );

    let provisional = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--no-auth",
        "--behind-proxy",
        "--allowed-host",
        "127.0.0.1",
    ]);
    assert!(
        provisional.status.success(),
        "{}",
        String::from_utf8_lossy(&provisional.stderr)
    );
    let stop = h.run_cli(&["serve", "--stop"]);
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    let rollback = h.run_cli(&["serve", "--rollback"]);
    assert!(
        rollback.status.success(),
        "{}",
        String::from_utf8_lossy(&rollback.stderr)
    );
    assert!(
        std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
        "rollback retained TCP exposure"
    );
    let core_pid: i32 = std::fs::read_to_string(daemon_pid_path(&h))
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--no-auth",
        "--behind-proxy",
        "--allowed-host",
        "127.0.0.1",
    ]);
    assert!(
        start.status.success(),
        "initial --daemon failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {port}"
    );

    let pid_path = daemon_pid_path(&h);
    let launch_path = daemon_launch_path(&h);
    let pid1: i32 = std::fs::read_to_string(&pid_path)
        .expect("serve.pid after start")
        .trim()
        .parse()
        .expect("serve.pid holds an integer");
    assert_ne!(core_pid, pid1);
    assert!(!pid_alive(core_pid), "core predecessor survived promotion");
    let launch: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&launch_path).unwrap()).unwrap();
    let rename = h.run_cli(&[
        "profile",
        "rename",
        launch["profile"].as_str().unwrap(),
        "renamed-bootstrap",
    ]);
    assert!(
        rename.status.success(),
        "{}",
        String::from_utf8_lossy(&rename.stderr)
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let url = format!("http://127.0.0.1:{port}/api/runtime/snapshot");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot: serde_json::Value = client
                .get(&url)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if snapshot["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .any(|profile| profile["name"] == "renamed-bootstrap")
            {
                assert_eq!(snapshot["default_profile"], "renamed-bootstrap");
                assert_eq!(snapshot["health"]["state"], "healthy");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "renamed catalogue was not published: {snapshot}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });

    let restart = h.run_cli(&["serve", "--restart"]);
    assert!(
        restart.status.success(),
        "aoe serve --restart failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&restart.stdout),
        String::from_utf8_lossy(&restart.stderr),
    );

    // The replacement child rebinds the same persisted port.
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "restarted daemon never rebound port {port}"
    );

    let pid2: i32 = std::fs::read_to_string(&pid_path)
        .expect("serve.pid after restart")
        .trim()
        .parse()
        .expect("serve.pid holds an integer");
    assert_ne!(pid1, pid2, "restart should spawn a new daemon PID");
    assert!(
        pid_alive(pid2),
        "restarted daemon PID {pid2} should be alive"
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    while pid_alive(pid1) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !pid_alive(pid1),
        "old daemon PID {pid1} still alive after restart"
    );

    let stop = h.run_cli(&["serve", "--stop"]);
    assert!(
        stop.status.success(),
        "--stop after restart failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&stop.stdout),
        String::from_utf8_lossy(&stop.stderr),
    );
}

/// Refusing a disabled TCP replay must preserve the current owner and credentials.
/// A retained launch remains recoverable after the policy permits TCP again.
#[cfg(feature = "web")]
#[test]
#[parallel]
fn cli_serve_disabled_web_replay_preserves_owner_and_credentials() {
    require_tmux!();
    if !isolated_local_network() {
        return;
    }
    let mut h = TuiTestHarness::new_in_tmp("disabled_web_replay");
    h.remove_env("AOE_SERVE_PASSPHRASE");
    h.remove_env("AOE_CITYHALL_MODE");
    h.stop_daemon_on_drop();
    let passphrase = "retained-web-policy-passphrase";

    h.run_cli_ok(&["serve", "--core-only"]);
    let port = h.start_daemon_with(&["--passphrase", passphrase]);
    h.run_cli_ok(&["plugin", "disable", "aoe.web"]);
    let predecessor = daemon_pid(&h).unwrap();
    h.run_cli_err(&["serve", "--restart"]);
    assert_eq!(daemon_pid(&h), Some(predecessor));
    assert_original_passphrase_login(&h, passphrase);

    h.run_cli_ok(&["serve", "--rollback"]);
    h.run_cli_err(&["mcp", "config"]);
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
    h.run_cli_ok(&["serve", "--restart"]);
    h.run_cli_ok(&["--no-autostart", "profile", "list"]);
    h.run_cli_ok(&["plugin", "enable", "aoe.web"]);
    h.run_cli_ok(&["serve", "--stop"]);

    h.start_daemon_with(&["--passphrase", passphrase]);
    let app = app_dir_in(h.home_path());
    let version_path = app.join(".schema_version");
    let version = std::fs::read(&version_path).unwrap();
    std::fs::write(&version_path, "39").unwrap();
    let workers = app.join("acp-workers");
    block_workers_dir(&workers);
    h.run_cli_err(&["serve", "--restart"]);
    std::fs::remove_file(&workers).unwrap();
    std::fs::create_dir(&workers).unwrap();
    std::fs::write(&version_path, version).unwrap();
    h.run_cli_ok(&["serve", "--core-only"]);
    h.run_cli_ok(&["plugin", "disable", "aoe.web"]);
    let predecessor = daemon_pid(&h).unwrap();

    h.run_cli_err(&["serve", "--rollback"]);
    assert_eq!(daemon_pid(&h), Some(predecessor));
    h.run_cli_ok(&["--no-autostart", "profile", "list"]);
    h.run_cli_err(&["mcp", "config"]);

    h.run_cli_ok(&["plugin", "enable", "aoe.web"]);
    h.run_cli_ok(&["serve", "--rollback"]);
    assert_original_passphrase_login(&h, passphrase);
}

#[cfg(feature = "web")]
#[test]
#[parallel]
fn cli_serve_web_toggle_rejects_active_lifecycle_transaction() {
    require_tmux!();
    if !isolated_local_network() {
        return;
    }
    let mut h = TuiTestHarness::new_in_tmp("web_toggle_lifecycle");
    h.stop_daemon_on_drop();
    h.start_daemon_with(&[]);
    let app = app_dir_in(h.home_path());
    let before = std::fs::read(app.join("config.toml")).unwrap();
    let transaction = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(app.join("daemon/transaction.lock"))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&transaction).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .unix_socket(app.join("daemon/api.sock"))
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let response = client
            .post("http://localhost/api/plugins/aoe.web/enabled")
            .json(&serde_json::json!({ "enabled": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
        assert_eq!(
            agent_of_empires::daemon::ApiErrorCode::from_headers(
                response.status(),
                response.headers(),
                false,
            ),
            Some(agent_of_empires::daemon::ApiErrorCode::LifecycleLocked),
        );
    });
    let error = h.run_cli_err(&["--no-autostart", "plugin", "disable", "aoe.web"]);
    assert!(error.contains("HTTP 409"), "{error}");
    assert!(error.contains("busy"), "{error}");
    assert!(!error.contains("aoe serve --stop"), "{error}");
    assert_eq!(std::fs::read(app.join("config.toml")).unwrap(), before);
    drop(transaction);
    h.run_cli_ok(&["plugin", "disable", "aoe.web"]);
    h.run_cli_ok(&["--no-autostart", "profile", "list"]);
}

#[test]
#[parallel]
fn cli_serve_replay_rejects_missing_or_unbound_passphrases() {
    let h = TuiTestHarness::new("serve_restart_secondary_passphrase");
    let port = pick_free_port().to_string();
    let start = h.run_cli(&[
        "serve",
        "--port",
        &port,
        "--auth",
        "token",
        "--passphrase",
        "retained-secondary-gate",
    ]);
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    let pid_path = daemon_pid_path(&h);
    let pid: i32 = std::fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let launch_path = daemon_launch_path(&h);
    let original = std::fs::read(&launch_path).unwrap();
    let mut unbound: serde_json::Value = serde_json::from_slice(&original).unwrap();
    unbound.as_object_mut().unwrap().remove("instance_id");
    std::fs::write(&launch_path, serde_json::to_vec(&unbound).unwrap()).unwrap();
    unbound["port"] = pick_free_port().into();
    std::fs::write(
        launch_path.with_file_name("serve.rollback.launch"),
        serde_json::to_vec(&unbound).unwrap(),
    )
    .unwrap();
    let rollback = h.run_cli(&["serve", "--rollback"]);
    assert!(
        !rollback.status.success(),
        "rollback borrowed credentials using only a historical PID"
    );
    assert!(
        pid_alive(pid),
        "unbound rollback stopped the protected daemon"
    );
    std::fs::write(&launch_path, original).unwrap();
    std::fs::remove_file(pid_path.with_file_name("serve.passphrase")).unwrap();
    let restart = h.run_cli(&["serve", "--restart"]);
    assert!(
        !restart.status.success(),
        "restart silently removed the secondary login gate"
    );
    assert!(
        pid_alive(pid),
        "missing credentials stopped the protected daemon"
    );
    let stop = h.run_cli(&["serve", "--stop"]);
    assert!(
        stop.status.success(),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
}

/// Issue #4896: a Local dashboard launched from the TUI inherits
/// `AOE_SERVE_PASSPHRASE`, so the passphrase gate is on. Restarting it from
/// the same TUI must keep that gate, not silently rebuild the successor
/// without the credential.
#[test]
#[parallel]
fn tui_local_restart_preserves_the_env_passphrase_gate() {
    require_tmux!();
    if !isolated_local_network() {
        return;
    }

    let mut h = TuiTestHarness::new("serve_local_restart_passphrase");
    h.stop_daemon_on_drop();
    h.set_env("AOE_SERVE_PASSPHRASE", "e2e-local-restart-gate");
    h.spawn_tui();
    h.wait_for_ready();

    h.send_keys("R");
    h.wait_for("Connections");
    h.send_keys("Enter");
    h.wait_for("How should this be reachable?");
    h.send_keys("Left");
    h.send_keys("Enter");
    let (port, token) = wait_for_local_dashboard(&h);
    assert!(
        login_status_required(port, &token).unwrap(),
        "the TUI-launched Local dashboard did not enable the passphrase gate"
    );

    let successor = restart_local_from_tui(&h);
    assert!(
        wait_for_login_status(&h),
        "Local restart dropped the passphrase gate (successor PID {successor}); \
         /api/login/status reported required=false"
    );
    assert_original_passphrase_login(&h, "e2e-local-restart-gate");
}

/// Issue #4896: the preserved credential must come from the recorded launch,
/// not from the environment of whichever TUI presses Restart. This restarts
/// from a fresh TUI process whose environment lacks `AOE_SERVE_PASSPHRASE`.
#[test]
#[parallel]
fn tui_local_restart_preserves_the_gate_without_the_env_variable() {
    require_tmux!();
    if !isolated_local_network() {
        return;
    }
    assert!(
        std::env::var_os("AOE_SERVE_PASSPHRASE").is_none(),
        "test requires an unset ambient AOE_SERVE_PASSPHRASE to prove the variable is not the source"
    );

    let mut h = TuiTestHarness::new("serve_local_restart_passphrase_new_tui");
    h.stop_daemon_on_drop();
    h.set_env("AOE_SERVE_PASSPHRASE", "e2e-local-restart-gate");
    h.spawn_tui();
    h.wait_for_ready();

    h.send_keys("R");
    h.wait_for("Connections");
    h.send_keys("Enter");
    h.wait_for("How should this be reachable?");
    h.send_keys("Left");
    h.send_keys("Enter");
    let (port, token) = wait_for_local_dashboard(&h);
    assert!(
        login_status_required(port, &token).unwrap(),
        "the TUI-launched Local dashboard did not enable the passphrase gate"
    );

    // A fresh tmux server is required: tmux pins the global environment from
    // its first client, so reusing the server would leak the old variable.
    h.kill_tui();
    let killed = h.tmux().arg("kill-server").status();
    assert!(
        killed.is_ok_and(|status| status.success()),
        "failed to dispose of the first tmux server"
    );
    h.remove_env("AOE_SERVE_PASSPHRASE");
    h.spawn_tui();
    h.wait_for_ready();
    h.send_keys("R");
    h.wait_for("Connections");
    h.send_keys("Enter");
    h.wait_for("R: restart");

    let successor = restart_local_from_tui(&h);
    assert!(
        wait_for_login_status(&h),
        "Local restart from a TUI without AOE_SERVE_PASSPHRASE dropped the gate \
         (successor PID {successor}); /api/login/status reported required=false"
    );
    assert_original_passphrase_login(&h, "e2e-local-restart-gate");

    h.wait_for("R: restart");
    std::fs::remove_file(app_dir_in(h.home_path()).join("serve.passphrase")).unwrap();
    h.send_keys_unfenced("R");
    h.wait_for("Press Enter to restart.");
    h.send_keys_unfenced("Enter");
    h.wait_for("Dashboard start failed");
    assert_eq!(daemon_pid(&h), Some(successor));
    assert!(
        wait_for_login_status(&h),
        "missing credentials must leave the healthy predecessor gated"
    );
}

/// CLI restart replays the recorded passphrase without requiring
/// `AOE_SERVE_PASSPHRASE` in the caller's environment.
#[test]
#[parallel]
fn cli_serve_restart_replays_the_recorded_passphrase_gate() {
    let mut h = TuiTestHarness::new("serve_cli_restart_passphrase");
    h.remove_env("AOE_SERVE_PASSPHRASE");
    h.stop_daemon_on_drop();

    let port = pick_free_port();
    let port_s = port.to_string();
    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--auth",
        "token",
        "--passphrase",
        "e2e-cli-restart-gate",
    ]);
    assert!(
        start.status.success(),
        "{}",
        String::from_utf8_lossy(&start.stderr)
    );
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {port}"
    );
    let (port, token) = wait_for_published_dashboard(&h);
    assert!(
        login_status_required(port, &token).unwrap(),
        "the CLI-launched daemon did not enable the passphrase gate"
    );

    let before = daemon_pid(&h).expect("serve.pid missing before restart");
    let restart = h.run_cli(&["serve", "--restart"]);
    assert!(
        restart.status.success(),
        "aoe serve --restart failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&restart.stdout),
        String::from_utf8_lossy(&restart.stderr),
    );
    wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let pid = daemon_pid(&h).ok_or("serve.pid missing after restart")?;
        if pid == before {
            return Err(format!("successor still reports predecessor PID {before}"));
        }
        Ok(())
    });
    assert!(
        wait_for_login_status(&h),
        "CLI restart dropped the recorded passphrase gate"
    );
    assert_original_passphrase_login(&h, "e2e-cli-restart-gate");
}

/// Regression guard for the sink consolidation (issue #1124): the daemon
/// must write its tracing stream to the configured `debug.log`, and the
/// retired `serve.log` must not reappear. Without this guard, a future
/// change that misclassifies the daemon child as `ServeForeground` (or
/// reintroduces the `serve.log` redirect) would slip through CI.
#[test]
#[parallel]
fn cli_serve_daemon_writes_marker_to_debug_log_not_serve_log() {
    let h = TuiTestHarness::new("serve_daemon_logging_sinks");
    let port = pick_free_port();
    let port_s = port.to_string();

    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--no-auth",
        "--behind-proxy",
        "--allowed-host",
        "127.0.0.1",
    ]);
    assert!(start.status.success(), "aoe serve failed");

    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {}",
        port
    );

    let app_dir = crate::harness::app_dir_in(h.home_path());
    let debug_log = app_dir.join("debug.log");
    let serve_log = app_dir.join("serve.log");

    let debug_contents = std::fs::read_to_string(&debug_log)
        .unwrap_or_else(|e| panic!("debug.log unreadable at {}: {}", debug_log.display(), e));
    assert!(
        debug_contents.contains("[AOE_START_MARKER]"),
        "debug.log should carry the filter-immune startup marker; got: {:?}",
        debug_contents
    );
    assert!(
        !serve_log.exists(),
        "serve.log must not be re-created post-consolidation, found at {}",
        serve_log.display()
    );

    let _ = h.run_cli(&["serve", "--stop"]);
}

/// Proxy ingress requires passphrase login and a bound browser session.
#[test]
#[parallel]
fn cli_serve_auth_passphrase_login_round_trip() {
    let h = TuiTestHarness::new("serve_auth_passphrase");
    let port = pick_free_port();
    let port_s = port.to_string();

    // XFF is trusted only on configured proxy ingress.
    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
        "--behind-proxy",
        "--allowed-host",
        "aoe.test",
    ]);
    assert!(
        start.status.success(),
        "aoe serve --auth=passphrase failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );

    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {}",
        port
    );

    // 32 random-ish bytes; the contents don't matter, just the length and encoding.
    let binding_raw: [u8; 32] = [0x5Au8; 32];
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    let binding_b64 = URL_SAFE_NO_PAD.encode(binding_raw);

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result: Result<(), String> = rt.block_on(async {
        let base = format!("http://127.0.0.1:{port}");
        // reqwest's `cookies` feature is not enabled in the workspace, so
        // pull the session out of `Set-Cookie` by hand. Cheaper than
        // touching Cargo.toml just for one test.
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("build client: {e}"))?;

        // Unauthenticated forwarded callers must receive login_required.
        let about_unauth = client
            .get(format!("{base}/api/about"))
            .header("x-forwarded-for", "10.0.0.5")
            .send()
            .await
            .map_err(|e| format!("GET /api/about (unauth): {e}"))?;
        let status = about_unauth.status();
        let body: serde_json::Value = about_unauth
            .json()
            .await
            .map_err(|e| format!("decode unauth body: {e}"))?;
        if status != reqwest::StatusCode::UNAUTHORIZED
            || body.get("error").and_then(|v| v.as_str()) != Some("login_required")
        {
            return Err(format!(
                "expected 401 login_required, got status={status} body={body}"
            ));
        }

        // `/api/sessions` is the surface #3843 reported as readable
        // without a credential: session ids, titles, and filesystem
        // paths. Assert it directly rather than trusting that the wall
        // covers it because `/api/about` is covered.
        let sessions_unauth = client
            .get(format!("{base}/api/sessions"))
            .header("x-forwarded-for", "10.0.0.5")
            .send()
            .await
            .map_err(|e| format!("GET /api/sessions (unauth): {e}"))?;
        if sessions_unauth.status() != reqwest::StatusCode::UNAUTHORIZED {
            let s = sessions_unauth.status();
            let b = sessions_unauth.text().await.unwrap_or_default();
            return Err(format!(
                "remote /api/sessions must 401 under --auth=passphrase, got status={s} body={b}"
            ));
        }

        // 2. POST /api/login with matching passphrase + device binding.
        let login = client
            .post(format!("{base}/api/login"))
            .json(&serde_json::json!({
                "passphrase": "e2e-pass",
                "device_binding_secret": binding_b64,
            }))
            .send()
            .await
            .map_err(|e| format!("POST /api/login: {e}"))?;
        if !login.status().is_success() {
            let s = login.status();
            let b = login.text().await.unwrap_or_default();
            return Err(format!("login failed: status={s} body={b}"));
        }

        // Pull `aoe_session=...` out of the first Set-Cookie value that
        // names it. Multiple Set-Cookie headers may come back (login
        // cookie, push-related cookies, etc.); pick the one we need.
        let session_cookie = login
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .find_map(|v| {
                let s = v.to_str().ok()?;
                let first = s.split(';').next()?.trim();
                if first.starts_with("aoe_session=") {
                    Some(first.to_string())
                } else {
                    None
                }
            })
            .ok_or_else(|| "login response missing aoe_session Set-Cookie".to_string())?;

        // 3. Authenticated GET must succeed and report auth_mode=passphrase.
        let about = client
            .get(format!("{base}/api/about"))
            .header("cookie", &session_cookie)
            .header("x-aoe-device-binding", &binding_b64)
            .send()
            .await
            .map_err(|e| format!("GET /api/about (auth): {e}"))?;
        if !about.status().is_success() {
            let s = about.status();
            let b = about.text().await.unwrap_or_default();
            return Err(format!(
                "authenticated /api/about failed: status={s} body={b}"
            ));
        }
        let body: serde_json::Value = about
            .json()
            .await
            .map_err(|e| format!("decode about body: {e}"))?;
        match body.get("auth_mode").and_then(|v| v.as_str()) {
            Some("passphrase") => Ok(()),
            other => Err(format!(
                "expected auth_mode=passphrase, got {other:?} in {body}"
            )),
        }
    });

    // Always tear the daemon down before asserting, so a failed assert
    // doesn't leak a process that owns the test port.
    let _ = h.run_cli(&["serve", "--stop"]);

    if let Err(e) = result {
        panic!("{e}");
    }
}

/// TCP requires login; native clients use kernel-authenticated Unix sockets.
#[test]
#[parallel]
fn cli_serve_passphrase_keeps_unix_owner_access_without_tcp_bypass() {
    let h = TuiTestHarness::new("serve_passphrase_native_owner");
    let port = pick_free_port();
    let port_s = port.to_string();

    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
    ]);
    assert!(
        start.status.success(),
        "aoe serve --auth=passphrase failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );

    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {}",
        port
    );

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result: Result<(), String> = rt.block_on(async {
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("build client: {e}"))?;

        for path in ["/api/about", "/api/sessions"] {
            let response = client
                .get(format!("{base}{path}"))
                .send()
                .await
                .map_err(|error| format!("GET {path}: {error}"))?;
            if response.status() != reqwest::StatusCode::UNAUTHORIZED {
                return Err(format!(
                    "Unauthenticated TCP {path} returned {}",
                    response.status()
                ));
            }
        }
        let socket = crate::harness::app_dir_in(h.home_path()).join("daemon/api.sock");
        let native = agent_of_empires::daemon::local_unix_client(socket)
            .map_err(|error| error.to_string())?;
        let info = native
            .runtime_info()
            .await
            .map_err(|error| error.to_string())?;
        if !info.local_owner {
            return Err("Unix peer did not receive owner authority".into());
        }
        native
            .list_sessions(None)
            .await
            .map_err(|error| error.to_string())?;

        Ok(())
    });

    let _ = h.run_cli(&["serve", "--stop"]);

    if let Err(e) = result {
        panic!("{e}");
    }
}

/// Regression test for #3843. `--auth=passphrase --behind-proxy` is the
/// documented "TLS terminated upstream, passphrase is the only human
/// gate" deployment. The proxy runs on the same host, so its requests
/// arrive from a loopback socket; the #1525 loopback carve-out then
/// waved them all through, and an upstream that does not set
/// `X-Forwarded-For` (a bare nginx `proxy_pass`) turned the whole API
/// into an unauthenticated public surface.
///
/// Flow: start a `--behind-proxy` passphrase daemon, then send exactly
/// what such a proxy sends: loopback socket, the public `Host`, no
/// forwarding header, no credential. `/api/sessions` must 401. Before
/// the fix it returned 200 with the session list.
///
/// Then sign in over that same unforwarded shape and confirm a
/// step-up-gated route still demands elevation: the request used to
/// carry `LoopbackTrusted`, which would have handed a proxied visitor
/// who knew the passphrase the skill and plugin mutation routes with
/// no re-prompt.
#[test]
#[parallel]
fn cli_serve_auth_passphrase_behind_proxy_gates_unforwarded_requests() {
    let h = TuiTestHarness::new("serve_auth_passphrase_behind_proxy");
    let port = pick_free_port();
    let port_s = port.to_string();

    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
        "--behind-proxy",
        "--allowed-host",
        "aoe.example.test",
    ]);
    assert!(
        start.status.success(),
        "aoe serve --auth=passphrase --behind-proxy failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );

    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {}",
        port
    );

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result: Result<(), String> = rt.block_on(async {
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("build client: {e}"))?;

        for path in ["/api/sessions", "/api/projects"] {
            let res = client
                .get(format!("{base}{path}"))
                .header("host", "aoe.example.test")
                .send()
                .await
                .map_err(|e| format!("GET {path}: {e}"))?;
            if res.status() != reqwest::StatusCode::UNAUTHORIZED {
                let s = res.status();
                let b = res.text().await.unwrap_or_default();
                return Err(format!(
                    "{path} must 401 for an unforwarded proxied request under \
                     --auth=passphrase --behind-proxy, got status={s} body={b}"
                ));
            }
        }

        // The login surfaces stay reachable, otherwise a real user
        // behind the proxy could never get past the wall.
        let login_page = client
            .get(format!("{base}/api/login/status"))
            .header("host", "aoe.example.test")
            .send()
            .await
            .map_err(|e| format!("GET /api/login/status: {e}"))?;
        if !login_page.status().is_success() {
            let s = login_page.status();
            return Err(format!("/api/login/status must stay reachable, got {s}"));
        }

        // Signing in must not restore through elevation what the wall
        // denied. The same unforwarded request used to be stamped
        // `LoopbackTrusted`, which `handler_elevated` reads as an
        // elevated session, so a proxied visitor who knew the
        // passphrase reached the step-up-gated routes (plugin and
        // skill mutation: arbitrary code on the host) with no
        // re-prompt. `SkillMutationGuard` runs before the handler, so
        // the directory below is never touched.
        let binding_raw: [u8; 32] = [0x5Au8; 32];
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;
        let binding_b64 = URL_SAFE_NO_PAD.encode(binding_raw);

        let login = client
            .post(format!("{base}/api/login"))
            .header("host", "aoe.example.test")
            .json(&serde_json::json!({
                "passphrase": "e2e-pass",
                "device_binding_secret": binding_b64,
            }))
            .send()
            .await
            .map_err(|e| format!("POST /api/login: {e}"))?;
        if !login.status().is_success() {
            let s = login.status();
            let b = login.text().await.unwrap_or_default();
            return Err(format!("login failed: status={s} body={b}"));
        }
        let session_cookie = login
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .find_map(|v| {
                let s = v.to_str().ok()?;
                let first = s.split(';').next()?.trim();
                if first.starts_with("aoe_session=") {
                    Some(first.to_string())
                } else {
                    None
                }
            })
            .ok_or_else(|| "login response missing aoe_session Set-Cookie".to_string())?;

        let mutation = client
            .delete(format!("{base}/api/skills/e2e-nonexistent"))
            .header("host", "aoe.example.test")
            .header("cookie", &session_cookie)
            .header("x-aoe-device-binding", &binding_b64)
            .send()
            .await
            .map_err(|e| format!("DELETE /api/skills: {e}"))?;
        if mutation.status() != reqwest::StatusCode::FORBIDDEN {
            let s = mutation.status();
            let b = mutation.text().await.unwrap_or_default();
            return Err(format!(
                "a signed-in proxied caller must still step up for a skill \
                 mutation, got status={s} body={b}"
            ));
        }
        let body: serde_json::Value = mutation
            .json()
            .await
            .map_err(|e| format!("decode mutation body: {e}"))?;
        if body.get("error").and_then(|v| v.as_str()) != Some("elevation_required") {
            return Err(format!("expected elevation_required, got {body}"));
        }

        Ok(())
    });

    let _ = h.run_cli(&["serve", "--stop"]);

    if let Err(e) = result {
        panic!("{e}");
    }
}

/// Regression test for #2896: a fatal startup validation failure must reach the
/// `tracing` sink `aoe logs` reads, not only the process's raw stderr. A
/// foreground `aoe serve --behind-proxy` with no `--allowed-host` bails the
/// DNS-rebinding gate before binding; the reason must land in the configured
/// `[logging].file_path` (default `debug.log`) so a supervisor-driven
/// crash-loop is diagnosable from the log, and the process must still exit
/// non-zero.
#[test]
#[parallel]
fn cli_serve_startup_bail_reaches_debug_log() {
    let h = TuiTestHarness::new("serve_startup_bail_logged");

    let out = h.run_cli(&["serve", "--behind-proxy"]);
    assert!(
        !out.status.success(),
        "serve --behind-proxy without --allowed-host must exit non-zero.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );

    let debug_log = crate::harness::app_dir_in(h.home_path()).join("debug.log");
    let contents = std::fs::read_to_string(&debug_log)
        .unwrap_or_else(|e| panic!("debug.log unreadable at {}: {}", debug_log.display(), e));
    assert!(
        contents.contains("--behind-proxy requires --allowed-host"),
        "fatal startup reason must be routed through the tracing sink; debug.log was:\n{contents}"
    );
}

fn parse_session_id(add_stdout: &str) -> String {
    add_stdout
        .lines()
        .find_map(|l| {
            let id = l.trim().strip_prefix("ID:")?.trim();
            (!id.is_empty()).then(|| id.to_string())
        })
        .unwrap_or_else(|| panic!("could not find session ID in `aoe add` output:\n{add_stdout}"))
}

#[test]
fn parse_session_id_extracts_the_trimmed_value() {
    assert_eq!(
        parse_session_id("  Title:    demo\n  ID:      abc-123\n"),
        "abc-123"
    );
}

#[test]
#[should_panic(expected = "could not find session ID")]
fn parse_session_id_panics_when_id_line_is_missing() {
    parse_session_id("  Title:    demo\n");
}

#[test]
#[should_panic(expected = "could not find session ID")]
fn parse_session_id_panics_when_id_value_is_empty() {
    // A blank `ID:` line (broken `aoe add` output) must fail fast rather
    // than hand `prompt_until_accepted` an empty id to retry for 30s.
    parse_session_id("  Title:    demo\n  ID:      \n");
}

/// `aoe acp prompt` 404s until the worker is live and handshaked, so a
/// successful call is the readiness oracle.
fn prompt_until_accepted(h: &TuiTestHarness, session_id: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let out = h.run_cli(&["acp", "prompt", session_id, "hello"]);
        if out.status.success() {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "worker never accepted a prompt within {timeout:?}.\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// `aoe acp <verb>` (built on `HttpClient`, see `src/acp/client/http.rs`)
/// authenticates against a `--behind-proxy --auth=passphrase` daemon by
/// logging in via `POST /api/login` with the daemon's own `serve.passphrase`
/// file (the same file `aoe serve --restart` reads) and caching the
/// resulting `aoe_session` cookie, mirroring how it reuses `serve.token` for
/// `--auth=token`. This matters specifically under `--behind-proxy`: the
/// loopback auth bypass (`cli_serve_auth_passphrase_loopback_bypass`) is
/// withdrawn there
/// (`cli_serve_auth_passphrase_behind_proxy_gates_unforwarded_requests`), so
/// a same-host, same-user caller has no other way in.
#[test]
#[parallel]
fn cli_acp_prompt_authenticates_against_behind_proxy_passphrase_daemon() {
    require_tmux!();
    require_node!();

    let mut h = TuiTestHarness::new_in_tmp("acp_prompt_passphrase_behind_proxy");
    let script_path = h.home_path().join("passphrase-prompt-script.json");
    std::fs::write(&script_path, "{}").expect("write fake-acp script");
    h.install_acp_shim(&script_path);
    h.stop_daemon_on_drop();

    // A structured view session needs a git repo as its workspace.
    let project = h.project_path();
    for args in [
        vec!["init", "-q"],
        vec!["commit", "--allow-empty", "-q", "-m", "init"],
    ] {
        let out = std::process::Command::new("git")
            .args(&args)
            .current_dir(&project)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?} failed");
    }

    let port = pick_free_port();
    let port_s = port.to_string();
    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
        "--behind-proxy",
        "--allowed-host",
        "aoe.example.test",
    ]);
    assert!(
        start.status.success(),
        "aoe serve --auth=passphrase --behind-proxy failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {port}"
    );

    let add = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "passphrase-prompt",
        "-c",
        "fake-agent",
        "--structured-view",
    ]);
    assert!(
        add.status.success(),
        "aoe add --structured-view failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&add.stdout),
        String::from_utf8_lossy(&add.stderr),
    );
    let session_id = parse_session_id(&String::from_utf8_lossy(&add.stdout));

    prompt_until_accepted(&h, &session_id, Duration::from_secs(30));
}

/// #4083 follow-up to #3999: a plugin mutation (`aoe plugin enable/disable`,
/// built on `HttpClient::set_plugin_enabled`) requires an *elevated* session
/// on top of a merely logged-in one (`src/server/api/plugins.rs::mutation_gate`),
/// which `--behind-proxy` withdraws the loopback bypass for just like login
/// itself (`cli_serve_auth_passphrase_behind_proxy_gates_unforwarded_requests`).
/// The CLI must step up the passphrase again on its own rather than surfacing
/// the daemon's `elevation_required` 403 verbatim.
#[test]
#[parallel]
#[cfg(feature = "web")]
fn cli_plugin_enable_disable_steps_up_an_unelevated_passphrase_session() {
    let mut h = TuiTestHarness::new("plugin_toggle_passphrase_behind_proxy");
    h.stop_daemon_on_drop();
    let port = h.start_daemon_with(&[
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
        "--behind-proxy",
        "--allowed-host",
        "aoe.example.test",
    ]);
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {port}"
    );

    h.set_env("AOE_DAEMON_URL", format!("http://127.0.0.1:{port}"));
    h.set_env("AOE_DAEMON_PASSPHRASE", "e2e-pass");
    let disable = h.run_cli(&["plugin", "disable", "aoe.web"]);
    let disable_stdout = String::from_utf8_lossy(&disable.stdout);
    assert!(
        disable.status.success(),
        "aoe plugin disable must step up elevation transparently, not surface a 403.\nstdout: {}\nstderr: {}",
        disable_stdout,
        String::from_utf8_lossy(&disable.stderr),
    );
    assert!(
        !String::from_utf8_lossy(&disable.stderr).contains("elevation_required"),
        "the elevation_required 403 must never reach the user: {}",
        String::from_utf8_lossy(&disable.stderr)
    );
    assert!(
        disable_stdout.contains("Disabled aoe.web."),
        "aoe plugin disable must reach the daemon after stepping up: {disable_stdout}"
    );

    let enable = h.run_cli(&["plugin", "enable", "aoe.web"]);
    let enable_stdout = String::from_utf8_lossy(&enable.stdout);
    assert!(
        enable.status.success(),
        "aoe plugin enable must step up elevation transparently.\nstdout: {}\nstderr: {}",
        enable_stdout,
        String::from_utf8_lossy(&enable.stderr),
    );
    assert!(
        enable_stdout.contains("Enabled aoe.web."),
        "aoe plugin enable must reach the daemon after stepping up: {enable_stdout}"
    );
}

/// Profile and project writes read the runtime epoch before mutating; both
/// requests must carry the passphrase session, not just the endpoint's bearer
/// token or socket.
#[test]
#[parallel]
#[cfg(feature = "web")]
fn cli_profile_and_project_writes_authenticate_with_a_passphrase_daemon() {
    let mut h = TuiTestHarness::new("config_writes_passphrase");
    h.stop_daemon_on_drop();
    let port = h.start_daemon_with(&["--auth", "passphrase", "--passphrase", "e2e-pass"]);
    h.set_env("AOE_DAEMON_URL", format!("http://127.0.0.1:{port}"));
    h.set_env("AOE_DAEMON_PASSPHRASE", "e2e-pass");

    h.run_cli_ok(&["profile", "create", "authed"]);
    h.run_cli_ok(&["profile", "default", "authed"]);
    let repo = h.home_path().join("authed-repo");
    crate::harness::init_git_repo(&repo);
    let repo = repo.to_str().unwrap();
    h.run_cli_ok(&["project", "add", repo]);
    h.run_cli_ok(&["project", "remove", repo]);
}

/// Skill writes and `cityhall apply` hit `ElevatedMutationGuard`; behind a proxy the
/// CLI is not a local owner, so each must step up on the `elevation_required` header
/// instead of failing on a bare 403.
#[test]
#[parallel]
#[cfg(feature = "web")]
fn cli_skill_write_and_cityhall_apply_step_up_a_passphrase_daemon() {
    let mut h = TuiTestHarness::new("skill_apply_passphrase_behind_proxy");
    h.stop_daemon_on_drop();
    let port = h.start_daemon_with(&[
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
        "--behind-proxy",
        "--allowed-host",
        "aoe.example.test",
    ]);
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {port}"
    );
    h.set_env("AOE_DAEMON_URL", format!("http://127.0.0.1:{port}"));
    h.set_env("AOE_DAEMON_PASSPHRASE", "e2e-pass");

    h.run_cli_ok(&["skill", "add", "stepped-up"]);
    let applied = h.run_cli_with_stdin(&["cityhall", "apply", "-"], "schema_version = 1\n");
    assert!(
        applied.status.success(),
        "cityhall apply must step up, not surface a 403.\nstderr: {}",
        String::from_utf8_lossy(&applied.stderr),
    );
}

/// The WS half of the passphrase-login fallback: `aoe acp tail` (and the
/// TUI's live structured-view stream, same `src/acp/client/ws.rs`) must
/// offer the literal `aoe-auth` subprotocol alongside
/// `aoe-device.<secret>`. The daemon (`src/server/acp_ws.rs`) only echoes a
/// `Sec-WebSocket-Protocol` response header when the client offered that
/// literal, and tungstenite hard-fails the handshake
/// (`SubProtocolError::NoSubProtocol`) when the response omits it while the
/// request carried one (RFC 6455).
#[test]
#[parallel]
fn cli_acp_tail_connects_to_behind_proxy_passphrase_daemon() {
    require_tmux!();
    require_node!();

    let mut h = TuiTestHarness::new_in_tmp("acp_tail_passphrase_behind_proxy");
    let script_path = h.home_path().join("passphrase-tail-script.json");
    std::fs::write(&script_path, "{}").expect("write fake-acp script");
    h.install_acp_shim(&script_path);
    h.stop_daemon_on_drop();

    let project = h.project_path();
    for args in [
        vec!["init", "-q"],
        vec!["commit", "--allow-empty", "-q", "-m", "init"],
    ] {
        let out = std::process::Command::new("git")
            .args(&args)
            .current_dir(&project)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?} failed");
    }

    let port = pick_free_port();
    let port_s = port.to_string();
    let start = h.run_cli(&[
        "serve",
        "--port",
        &port_s,
        "--auth",
        "passphrase",
        "--passphrase",
        "e2e-pass",
        "--behind-proxy",
        "--allowed-host",
        "aoe.example.test",
    ]);
    assert!(
        start.status.success(),
        "aoe serve --auth=passphrase --behind-proxy failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );
    assert!(
        wait_for_port(port, Duration::from_secs(10)),
        "daemon never bound port {port}"
    );

    let add = h.run_cli(&[
        "add",
        project.to_str().unwrap(),
        "-t",
        "passphrase-tail",
        "-c",
        "fake-agent",
        "--structured-view",
    ]);
    assert!(
        add.status.success(),
        "aoe add --structured-view failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&add.stdout),
        String::from_utf8_lossy(&add.stderr),
    );
    let session_id = parse_session_id(&String::from_utf8_lossy(&add.stdout));

    prompt_until_accepted(&h, &session_id, Duration::from_secs(30));

    // `tail` replays history from seq 0 by default, so a completed handshake
    // is observable as a printed frame line; a failed one closes stdout
    // (EOF) without ever printing one.
    let mut child = h.spawn_cli(&["acp", "tail", &session_id]);
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let _ = tx.send(std::io::BufReader::new(stdout).lines().next());
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Some(Ok(line))) => {
            assert!(
                !line.trim().is_empty(),
                "`aoe acp tail` printed an empty line instead of a frame"
            );
            let _ = child.kill();
            let _ = child.wait();
        }
        other => {
            use std::io::Read;
            let _ = child.kill();
            let status = child.wait().expect("wait for tail process");
            let mut stderr = String::new();
            if let Some(mut s) = child.stderr.take() {
                let _ = s.read_to_string(&mut stderr);
            }
            panic!(
                "`aoe acp tail` never streamed a frame ({other:?}); exited {status}; stderr:\n{stderr}"
            );
        }
    }
}

/// The daemon's `--profile` must reach the served layer. `aoe --profile work`
/// serve ran its own machinery (status rules, push, plugin host) on `work`
/// while `/api/about` and every unaddressed read answered for the machine-wide
/// `default_profile`: two profiles at once, chosen by nobody's intent.
///
/// Asserted in one pass:
///   1. `default_profile = "default"` in machine config, both profiles on
///      disk, so `default` is what the machine default resolves to.
///   2. `GET /api/about` reports `work`.
///   3. `GET /api/settings` with no query resolves over `work`'s overrides:
///      `work` pins `session.default_tool = "codex"` and the machine pins
///      `"fake-agent"`, so the served-profile read must report `codex` while
///      `?layer=machine` reports `fake-agent`. The pair proves the read is
///      addressed to `work` specifically, not merely that `about` names it.
#[test]
#[parallel]
fn cli_serve_daemon_profile_reaches_the_served_layer() {
    let mut h = TuiTestHarness::new_in_tmp("serve_served_profile");
    h.stop_daemon_on_drop();
    let app = crate::harness::app_dir_in(h.home_path());
    let version = env!("CARGO_PKG_VERSION");

    // Pin the machine default to `default` so the daemon's `--profile work`
    // is unambiguously the operator's choice and not the machine's.
    let machine_config = format!(
        "default_profile = \"default\"\n\n[updates]\nupdate_check_mode = \"off\"\n\n[session]\ndefault_tool = \"fake-agent\"\n\n[app_state]\nhas_seen_welcome = true\nhas_responded_to_telemetry = true\nhas_acknowledged_agent_hooks = true\nlast_seen_version = \"{version}\"\n"
    );
    std::fs::write(app.join("config.toml"), machine_config).expect("write machine config.toml");
    std::fs::create_dir_all(app.join("profiles").join("default")).expect("default profile dir");
    let work = app.join("profiles").join("work");
    std::fs::create_dir_all(&work).expect("work profile dir");
    std::fs::write(
        work.join("config.toml"),
        "[session]\ndefault_tool = \"codex\"\n",
    )
    .expect("write work profile config");

    let port = pick_free_port();
    let port_s = port.to_string();
    let start = h.run_cli(&[
        "--profile",
        "work",
        "serve",
        "--port",
        &port_s,
        "--no-auth",
        "--behind-proxy",
        "--allowed-host",
        "127.0.0.1",
    ]);
    assert!(
        start.status.success(),
        "`aoe --profile work serve` failed.\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr),
    );
    assert!(
        wait_for_port(port, Duration::from_secs(20)),
        "daemon never bound port {port}"
    );

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let result: Result<(), String> = rt.block_on(async {
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .build()
            .map_err(|e| format!("build client: {e}"))?;

        let about: serde_json::Value = client
            .get(format!("{base}/api/about"))
            .send()
            .await
            .map_err(|e| format!("GET /api/about: {e}"))?
            .json()
            .await
            .map_err(|e| format!("decode /api/about: {e}"))?;
        if about.get("profile").and_then(|v| v.as_str()) != Some("work") {
            return Err(format!(
                "/api/about must advertise the launch --profile `work`, got {about}"
            ));
        }

        // The user-visible half: a settings read the operator did not address
        // must come back resolved over `work`, not over `default`.
        let served: serde_json::Value = client
            .get(format!("{base}/api/settings"))
            .send()
            .await
            .map_err(|e| format!("GET /api/settings: {e}"))?
            .json()
            .await
            .map_err(|e| format!("decode /api/settings: {e}"))?;
        if served["session"]["default_tool"] != "codex" {
            return Err(format!(
                "GET /api/settings must resolve over the served profile `work` (default_tool=codex), got {}",
                served["session"]["default_tool"]
            ));
        }

        // And the machine layer still reports the machine's own value, so the
        // assertion above is a real profile switch, not a coincidence.
        let machine: serde_json::Value = client
            .get(format!("{base}/api/settings?layer=machine"))
            .send()
            .await
            .map_err(|e| format!("GET /api/settings?layer=machine: {e}"))?
            .json()
            .await
            .map_err(|e| format!("decode machine settings: {e}"))?;
        if machine["session"]["default_tool"] != "fake-agent" {
            return Err(format!(
                "the machine layer must keep its own default_tool=fake-agent, got {}",
                machine["session"]["default_tool"]
            ));
        }

        Ok(())
    });

    let _ = h.run_cli(&["serve", "--stop"]);

    if let Err(e) = result {
        panic!("{e}");
    }
}

/// Replace the live Daemon's worker directory with a file. The Daemon may
/// recreate the directory between the delete and the write, so retry until
/// the file holds; a file cannot be recreated as a directory.
fn block_workers_dir(workers: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let _ = std::fs::remove_dir_all(workers);
        if std::fs::write(workers, "not a directory").is_ok() && workers.is_file() {
            return;
        }
        assert!(Instant::now() < deadline, "could not block {workers:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A running Daemon stays administrable when pending migrations would fail.
#[test]
#[parallel]
fn cli_serve_controls_skip_migrations_and_lock() {
    let mut h = TuiTestHarness::new("serve_controls_skip_migrations");
    h.remove_env("AOE_DAEMON_URL");
    h.stop_daemon_on_drop();
    h.start_daemon();
    let app = app_dir_in(h.home_path());
    let version = app.join(".schema_version");
    std::fs::write(&version, "39").unwrap();
    let workers = app.join("acp-workers");
    block_workers_dir(&workers);

    for flag in ["--status", "--stop"] {
        h.run_cli(&["serve", flag]);
        assert_eq!(std::fs::read_to_string(&version).unwrap(), "39", "{flag}");
        assert_eq!(
            std::fs::read_to_string(&workers).unwrap(),
            "not a directory",
            "{flag}"
        );
    }
}

/// Restart fails when the replacement cannot migrate, leaving no active Daemon.
#[test]
#[parallel]
fn cli_serve_restart_reports_replacement_startup_failure() {
    let mut h = TuiTestHarness::new("serve_restart_child_fails");
    h.remove_env("AOE_DAEMON_URL");
    h.stop_daemon_on_drop();
    h.start_daemon();

    let app = app_dir_in(h.home_path());
    std::fs::write(app.join(".schema_version"), "39").unwrap();
    let workers = app.join("acp-workers");
    block_workers_dir(&workers);

    h.run_cli_err(&["serve", "--restart"]);
    h.run_cli_err(&["serve", "--status"]);
    assert_eq!(
        std::fs::read_to_string(app.join(".schema_version")).unwrap(),
        "39"
    );
    assert_eq!(
        std::fs::read_to_string(&workers).unwrap(),
        "not a directory"
    );
}

#[test]
#[parallel]
fn remote_serve_with_a_wedged_tailscale_says_to_skip_tailscale_not_to_install_cloudflared() {
    use std::os::unix::fs::PermissionsExt;
    let mut h = TuiTestHarness::new_in_tmp("wedged_tailscale");
    // A `tailscale` that never answers, and a `cloudflared` that fails as a missing one would,
    // both ahead of any real ones on PATH.
    let bin = h.home_path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    for (name, body) in [("tailscale", "exec sleep 600"), ("cloudflared", "exit 1")] {
        let fake = bin.join(name);
        std::fs::write(&fake, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    h.add_path_dir(&bin);

    let mut child = h.spawn_cli(&[
        "serve",
        "--foreground",
        "--remote",
        "--passphrase",
        "wedged-tailscale-check",
    ]);
    // The probe gives up after 3 s; a start that got past the check would keep running.
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("`aoe serve --remote` didn't stop at the pre-check");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!status.success(), "{stderr}");
    assert!(
        stderr.contains("didn't answer") && stderr.contains("--no-tailscale"),
        "{stderr}"
    );
    assert!(!stderr.contains("cloudflared"), "{stderr}");
}

#[test]
#[parallel]
fn tui_new_passphrase_is_saved_only_for_the_running_successor() {
    use std::os::unix::fs::PermissionsExt;

    require_tmux!();
    for (replacement_succeeds, reconnect_fails) in [(true, false), (false, false), (true, true)] {
        let mut h = TuiTestHarness::new_in_tmp("serve_new_passphrase_outcome");
        h.remove_env("AOE_DAEMON_URL");
        h.set_env("AOE_LOG_LEVEL", "debug");
        h.stop_daemon_on_drop();
        let bin = h.home_path().join("fake-bin");
        std::fs::create_dir_all(&bin).unwrap();
        crate::harness::write_executable(
            &bin.join("tailscale"),
            r#"#!/bin/sh
case "$*" in
  "--version")
    if test -f "$AOE_TEST_RECONNECT_FLAG" && test "$AOE_SERVE_PASSPHRASE" != "$AOE_TEST_ORIGINAL_PASSPHRASE"; then
      mv "$AOE_TEST_CLIENT_PROFILE" "$AOE_TEST_HIDDEN_PROFILE" || exit 1
      rm "$AOE_TEST_RECONNECT_FLAG"
    fi
    ;;
  "status --json")
    printf '%s\n' '{"Self":{"DNSName":"fixture.tailnet.ts.net.","CapMap":{"https://tailscale.com/cap/funnel-ports?ports=443":null}}}'
    ;;
  "funnel status --json")
    if test -f "$AOE_TEST_FUNNEL_STATE"; then
      cat "$AOE_TEST_FUNNEL_STATE"
    else
      printf '{}\n'
    fi
    ;;
  "funnel --bg --yes "*)
    printf '%s\n' '{"Web":{"fixture.tailnet.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:'"$5"'"}}}},"AllowFunnel":{"fixture.tailnet.ts.net:443":true}}' > "$AOE_TEST_FUNNEL_STATE"
    ;;
  "funnel "*off)
    printf '{}\n' > "$AOE_TEST_FUNNEL_STATE"
    ;;
esac
exit 0
"#,
        );
        crate::harness::write_executable(&bin.join("cloudflared"), "#!/bin/sh\nexit 1\n");
        h.add_path_dir(&bin);
        h.set_env("AOE_TEST_FUNNEL_STATE", h.home_path().join("funnel.json"));
        let original = "original e2e remote credential";
        let app = app_dir_in(h.home_path());
        let reconnect_flag = h.home_path().join("fail-reconnect");
        if reconnect_fails {
            h.run_cli_ok(&["profile", "create", "client-only"]);
            h.set_env("AOE_SERVE_PASSPHRASE", original);
            h.set_env("AOE_TEST_ORIGINAL_PASSPHRASE", original);
            h.set_env("AOE_TEST_RECONNECT_FLAG", &reconnect_flag);
            h.set_env("AOE_TEST_CLIENT_PROFILE", app.join("profiles/client-only"));
            h.set_env(
                "AOE_TEST_HIDDEN_PROFILE",
                h.home_path().join("hidden-profile"),
            );
        }
        let started = h.run_cli(&[
            "--profile",
            "default",
            "serve",
            "--auth",
            "token",
            "--remote",
            "--port",
            &pick_free_port().to_string(),
            "--passphrase",
            original,
        ]);
        assert!(
            started.status.success(),
            "{}",
            String::from_utf8_lossy(&started.stderr)
        );
        let saved = app.join("serve.saved_passphrase");
        std::fs::write(&saved, original).unwrap();
        std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o600)).unwrap();
        // Unset, the TUI restart binds a random port nothing checked was free (#6362).
        let successor_port_hold = bind_saved_port(Ipv4Addr::LOCALHOST);
        let successor_port = successor_port_hold.local_addr().unwrap().port();
        std::fs::write(app.join("serve.last_port"), successor_port.to_string()).unwrap();
        let predecessor = daemon_pid(&h).unwrap();
        if reconnect_fails {
            h.spawn(&["--profile", "client-only"]);
        } else {
            h.spawn_tui_sized(120, 40);
        }
        h.wait_for_ready();
        h.send_keys("R");
        h.wait_for("Connections");
        h.send_keys("Enter");
        h.wait_for("R: restart");
        if !replacement_succeeds {
            std::fs::write(app.join(".schema_version"), "39").unwrap();
            block_workers_dir(&app.join("acp-workers"));
        }
        if reconnect_fails {
            // Replay uses default; remove only the Client's profile before successor loading.
            std::fs::write(&reconnect_flag, "").unwrap();
        }
        h.send_keys_unfenced("G");
        h.wait_for("Press Enter for a new passphrase.");
        drop(successor_port_hold);
        h.send_keys_unfenced("Enter");
        if replacement_succeeds {
            let log_path = app.join("debug.log");
            let print_startup_log = || match std::fs::read_to_string(&log_path) {
                Ok(log) => {
                    for line in log.lines().filter(|line| {
                        line.contains("binding daemon TCP listener") || line.contains("fatal: ")
                    }) {
                        eprintln!("{line}");
                    }
                }
                Err(error) => eprintln!("daemon debug log unavailable: {}", error.kind()),
            };
            let diagnostic_at = Instant::now() + Duration::from_secs(29);
            let mut printed_startup_log = false;
            let mut observations = std::collections::VecDeque::with_capacity(16);
            let mut seen_successor = None;
            let (successor, running) = wait_until(
                Duration::from_secs(30),
                Duration::from_millis(50),
                || {
                    let mut current_pid = None;
                    let mut stage = "pid_read";
                    let result = (|| {
                        let raw =
                            std::fs::read_to_string(daemon_pid_path(&h)).map_err(|error| {
                                format!(
                                    "PID read: {:?}, OS {:?}",
                                    error.kind(),
                                    error.raw_os_error()
                                )
                            })?;
                        stage = "pid_parse";
                        let successor = raw
                            .trim()
                            .parse::<u32>()
                            .map_err(|_| "PID is not an integer".to_owned())?;
                        current_pid = Some(successor);
                        if successor != predecessor {
                            seen_successor = Some(successor);
                        }
                        stage = "credential_read";
                        let running = std::fs::read_to_string(app.join("serve.passphrase"))
                            .map_err(|error| format!("credential read: {:?}", error.kind()))?;
                        stage = "replacement_predicates";
                        if successor != predecessor
                            && pid_alive(successor as i32)
                            && !running.trim().is_empty()
                            && running != original
                        {
                            stage = "endpoint_lookup";
                            let (port, token) = loopback_serve_endpoint(&h)
                                .map_err(|_| "successor endpoint unavailable".to_owned())?;
                            if port != successor_port {
                                return Err(format!(
                                    "serve.url on port {port}, want {successor_port}"
                                ));
                            }
                            stage = "login_status";
                            if !login_status_required(port, &token)
                                .map_err(|_| "successor login status unavailable".to_owned())?
                            {
                                return Err("successor passphrase gate is not ready".to_owned());
                            }
                            Ok((successor, running))
                        } else {
                            Err("replacement has not published its credential".to_owned())
                        }
                    })();
                    result.map_err(|error| {
                        if !printed_startup_log && Instant::now() >= diagnostic_at {
                            print_startup_log();
                            printed_startup_log = true;
                        }
                        let observation = (
                            stage,
                            current_pid,
                            seen_successor,
                            pid_alive(predecessor as i32),
                        );
                        if observations.back() != Some(&observation) {
                            if observations.len() == 16 {
                                observations.pop_front();
                            }
                            observations.push_back(observation);
                        }
                        format!(
                            "replacement_succeeds={replacement_succeeds}, reconnect_fails={reconnect_fails}: {error}; observations={observations:?}"
                        )
                    })
                },
            );
            print_startup_log();
            if reconnect_fails {
                h.wait_for("Serve failed");
                assert!(!app.join("profiles/client-only").exists());
                assert!(h.home_path().join("hidden-profile").is_dir());
                assert_eq!(
                    daemon_pid(&h),
                    Some(successor),
                    "ready successor disappeared after reconnect failure",
                );
                assert!(pid_alive(successor as i32));
            } else {
                h.wait_for(&running);
                h.wait_for("R: restart");
            }
            assert_eq!(std::fs::read_to_string(&saved).unwrap(), running);
            assert_original_passphrase_login(&h, &running);
        } else {
            h.wait_for("Serve failed");
            h.run_cli_err(&["serve", "--status"]);
            assert!(!pid_alive(predecessor as i32));
            assert!(daemon_pid(&h).is_none_or(|pid| !pid_alive(pid as i32)));
            assert_eq!(std::fs::read_to_string(&saved).unwrap(), original);
        }
    }
}

#[test]
#[parallel]
fn tui_restart_preserves_an_unavailable_runtime_credential_without_using_the_saved_default() {
    use std::os::unix::fs::PermissionsExt;

    require_tmux!();
    if !isolated_local_network() {
        return;
    }
    let mut h = TuiTestHarness::new_in_tmp("serve_preserved_credential");
    h.remove_env("AOE_DAEMON_URL");
    h.remove_env("AOE_SERVE_PASSPHRASE");
    h.stop_daemon_on_drop();
    let bin = h.home_path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    crate::harness::write_executable(
        &bin.join("tailscale"),
        r#"#!/bin/sh
case "$*" in
  "status --json")
    printf '%s\n' '{"Self":{"DNSName":"fixture.tailnet.ts.net.","CapMap":{"https://tailscale.com/cap/funnel-ports?ports=443":null}}}'
    ;;
  "funnel status --json")
    if test -f "$AOE_TEST_FUNNEL_STATE"; then
      cat "$AOE_TEST_FUNNEL_STATE"
    else
      printf '{}\n'
    fi
    ;;
  "funnel --bg --yes "*)
    printf '%s\n' '{"Web":{"fixture.tailnet.ts.net:443":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:'"$5"'"}}}},"AllowFunnel":{"fixture.tailnet.ts.net:443":true}}' > "$AOE_TEST_FUNNEL_STATE"
    ;;
  "funnel "*off)
    printf '{}\n' > "$AOE_TEST_FUNNEL_STATE"
    ;;
esac
exit 0
"#,
    );
    crate::harness::write_executable(&bin.join("cloudflared"), "#!/bin/sh\nexit 1\n");
    h.add_path_dir(&bin);
    h.set_env("AOE_TEST_FUNNEL_STATE", h.home_path().join("funnel.json"));
    let original = "original runtime credential";
    let future = "unrelated saved future default";
    h.run_cli_ok(&[
        "serve",
        "--remote",
        "--auth",
        "token",
        "--host",
        "127.0.0.1",
        "--port",
        &pick_free_port().to_string(),
        "--passphrase",
        original,
    ]);
    let predecessor = daemon_pid(&h).unwrap();
    let app = app_dir_in(h.home_path());
    let saved = app.join("serve.saved_passphrase");
    std::fs::write(&saved, future).unwrap();
    std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o600)).unwrap();
    let running = app.join("serve.passphrase");
    let hidden = h.home_path().join("hidden-running-passphrase");
    std::fs::rename(&running, &hidden).unwrap();
    h.spawn_tui_sized(120, 40);
    h.wait_for_ready();
    h.send_keys("R");
    h.wait_for("Connections");
    h.send_keys("Enter");
    h.wait_for("R: restart");
    let transaction = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(app.join("daemon/transaction.lock"))
        .unwrap();
    wait_until(Duration::from_secs(10), Duration::from_millis(25), || {
        fs2::FileExt::try_lock_exclusive(&transaction).map_err(|error| error.to_string())
    });
    h.send_keys_unfenced("R");
    h.wait_for("Press Enter to restart.");
    h.send_keys_unfenced("Enter");
    h.wait_for("Elapsed:");
    assert!(!running.exists());
    std::fs::rename(&hidden, &running).unwrap();
    drop(transaction);
    wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
        let successor = daemon_pid(&h).ok_or("successor not published")?;
        if successor != predecessor && pid_alive(successor as i32) {
            Ok(())
        } else {
            Err("successor not ready".to_owned())
        }
    });
    h.wait_for("R: restart");
    assert_original_passphrase_login(&h, original);
    assert_eq!(std::fs::read_to_string(running).unwrap().trim(), original);
    assert_eq!(std::fs::read_to_string(saved).unwrap(), future);
}

/// A home whose serve state names a Daemon from another home, so the test can hold this home's
/// `lock` across that Daemon's exit.
struct HeldLock {
    target: TuiTestHarness,
    _source: TuiTestHarness,
    daemon: u32,
    lock: std::fs::File,
}

fn hold_lock_across_daemon_exit(lock: &str) -> HeldLock {
    use fs2::FileExt as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let target = TuiTestHarness::new_in_tmp("held_lock");
    let source = TuiTestHarness::new_in_tmp("held_lock_source");
    source.run_cli_ok(&["serve", "--core-only"]);
    let daemon = daemon_pid(&source).expect("the source Daemon publishes its PID");
    for path in [daemon_pid_path, daemon_launch_path] {
        std::fs::copy(path(&source), path(&target)).expect("record the source Daemon");
    }

    let app = app_dir_in(target.home_path());
    std::fs::create_dir_all(app.join("daemon")).expect("create the target daemon directory");
    std::fs::set_permissions(app.join("daemon"), std::fs::Permissions::from_mode(0o700))
        .expect("restrict the target daemon directory");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(app.join(lock))
        .expect("open the target lock");
    lock.try_lock_exclusive().expect("hold the target lock");
    HeldLock {
        target,
        _source: source,
        daemon,
        lock,
    }
}

/// A held lease refuses both commands. A held `serve.lock` refuses only the restart, whose new
/// Daemon needs it; a stop has nothing left to protect and clears the state.
#[test]
#[parallel]
fn stop_and_restart_judge_a_lock_held_past_the_deadline() {
    let lease = "another process holds the serve lifetime lease";
    for (lock, action, refusal) in [
        ("daemon/lifetime.lock", "--stop", Some(lease)),
        ("daemon/lifetime.lock", "--restart", Some(lease)),
        (
            "serve.lock",
            "--restart",
            Some("another process holds serve.lock"),
        ),
        ("serve.lock", "--stop", None),
    ] {
        let held = hold_lock_across_daemon_exit(lock);
        let state = || {
            [daemon_pid_path, daemon_launch_path].map(|path| std::fs::read(path(&held.target)).ok())
        };
        let before = state();
        assert!(before.iter().all(Option::is_some), "{lock} {action}");
        let Some(refusal) = refusal else {
            held.target.run_cli_ok(&["serve", action]);
            assert!(!pid_alive(held.daemon as i32), "{lock} {action}");
            assert_eq!(state(), [None, None], "{lock} {action}");
            continue;
        };
        let stderr = held.target.run_cli_err(&["serve", action]);
        assert!(stderr.contains(refusal), "{lock} {action}: {stderr}");
        assert_eq!(state(), before, "{lock} {action} must keep the state");
        assert!(
            !pid_alive(held.daemon as i32),
            "{lock} {action}: the authorized Daemon must still have been stopped"
        );
        if action == "--restart" {
            assert!(
                stderr.contains("AoE is stopped") && stderr.contains("`aoe serve --rollback`"),
                "{lock}: {stderr}"
            );
            drop(held.lock);
            held.target.run_cli_ok(&["serve", "--rollback"]);
            let successor = daemon_pid(&held.target).expect("rolled back Daemon PID");
            assert!(
                successor != held.daemon && pid_alive(successor as i32),
                "{lock}"
            );
        }
    }
}

/// macOS reports a Daemon as gone before it has closed the files that carry its locks.
#[test]
#[parallel]
fn restart_waits_for_locks_released_shortly_after_the_exit() {
    for lock in ["daemon/lifetime.lock", "serve.lock"] {
        let held = hold_lock_across_daemon_exit(lock);
        let debug_log = app_dir_in(held.target.home_path()).join("debug.log");
        let refused = format!("{lock} is still held after the Daemon exited; waiting");
        let mut restart = held.target.spawn_cli(&["serve", "--restart"]);
        let waited = wait_until(Duration::from_secs(20), Duration::from_millis(10), || {
            let ended = restart.try_wait().expect("restart status").is_some();
            let log = std::fs::read_to_string(&debug_log).unwrap_or_default();
            if log.contains(&refused) {
                Ok(true)
            } else if ended {
                Ok(false)
            } else {
                Err(format!("the restart has not tried {lock} yet: {log}"))
            }
        });
        drop(held.lock);
        let output = restart.wait_with_output().expect("restart output");
        assert!(
            waited && output.status.success(),
            "{lock}: waited: {waited}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let successor = daemon_pid(&held.target).expect("successor PID");
        assert_ne!(successor, held.daemon, "{lock}");
        assert!(pid_alive(successor as i32), "{lock}");
    }
}

/// Nothing may be signalled for a stop or restart that could not finish afterwards, and the
/// launch that a rollback restores must stay the one retained before it.
#[test]
#[parallel]
fn an_invalid_lock_file_leaves_the_daemon_running() {
    use std::os::unix::fs::PermissionsExt as _;

    let h = TuiTestHarness::new_in_tmp("stop_invalid_lock");
    h.run_cli_ok(&["serve", "--core-only"]);
    let app = app_dir_in(h.home_path());
    let daemon = daemon_pid(&h).expect("the Daemon publishes its PID");
    let mut retained: serde_json::Value = serde_json::from_slice(
        &std::fs::read(daemon_launch_path(&h)).expect("read the launch record"),
    )
    .expect("parse the launch record");
    retained["pid"] = 1.into();
    let credential = serde_json::json!({
        "pid": 1,
        "instance_id": retained["instance_id"],
        "passphrase": null,
    });
    let pair = [
        (app.join("serve.rollback.launch"), retained.to_string()),
        (
            app.join("serve.rollback.passphrase"),
            credential.to_string(),
        ),
    ];
    for (path, content) in &pair {
        std::fs::write(path, content).expect("retain an earlier launch");
    }
    for (lock, action) in [
        ("serve.lock", "--restart"),
        ("daemon/lifetime.lock", "--restart"),
        ("daemon/lifetime.lock", "--stop"),
    ] {
        let path = app.join(lock);
        let valid = std::fs::metadata(&path).expect("lock file").permissions();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))
            .expect("invalidate the lock file");
        let stderr = h.run_cli_err(&["serve", action]);
        std::fs::set_permissions(&path, valid).expect("restore the lock file");
        assert!(
            stderr.contains(&format!("the Daemon (PID {daemon}) was left running")),
            "{lock} {action}: {stderr}"
        );
        assert!(
            pid_alive(daemon as i32),
            "{lock} {action} stopped the Daemon"
        );
        assert_eq!(daemon_pid(&h), Some(daemon), "{lock} {action}");
        for (path, content) in &pair {
            assert_eq!(
                &std::fs::read_to_string(path).expect("read the retained pair"),
                content,
                "{lock} {action} replaced {}",
                path.display()
            );
        }
    }
    h.run_cli_ok(&["serve", "--stop"]);
}
