//! CLI reads and destructive commands against isolated homes and owned endpoints.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use agent_of_empires::session::{Instance, View, APP_DIR_NAME_XDG};
use serial_test::parallel;

struct Fixture {
    home: tempfile::TempDir,
    app: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let home = tempfile::TempDir::new_in("/tmp").unwrap();
        let app = home.path().join(".config").join(APP_DIR_NAME_XDG);
        let profile = app.join("profiles/main");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            app.join("config.toml"),
            "default_profile = \"main\"\n[updates]\nupdate_check_mode = \"off\"\n[systemd]\nenabled = false\n[acp]\nauto_install_adapters = false\n",
        )
        .unwrap();
        let mut row = Instance::new("Disk must not answer", "/isolated/project");
        row.id = "daemon-only-row".into();
        row.runtime = View::Structured;
        std::fs::write(
            profile.join("sessions.json"),
            serde_json::to_vec(&vec![row]).unwrap(),
        )
        .unwrap();
        Self { home, app }
    }

    fn command(&self, args: &[&str]) -> Command {
        self.command_at(Path::new(env!("CARGO_BIN_EXE_aoe")), args)
    }

    fn command_at(&self, binary: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(binary);
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join(".config"))
            .env("XDG_DATA_HOME", self.home.path().join(".local/share"))
            .env("XDG_CACHE_HOME", self.home.path().join(".cache"))
            .env("XDG_RUNTIME_DIR", self.home.path().join("run"))
            .env("AOE_TMUX_SOCKET", self.home.path().join("tmux.sock"))
            .env(
                "DOCKER_HOST",
                format!(
                    "unix://{}",
                    self.home.path().join("no-docker.sock").display()
                ),
            )
            .env("DOCKER_CONFIG", self.home.path().join(".docker"))
            .env("NO_COLOR", "1")
            .current_dir(self.home.path())
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn run_with_stdin(&self, args: &[&str], input: &[u8]) -> Output {
        output_with_stdin(self.command(args), input)
    }

    fn tmux(&self, args: &[&str]) -> Output {
        Command::new("tmux")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home.path())
            .args(["-S"])
            .arg(self.home.path().join("tmux.sock"))
            .args(["-f", "/dev/null"])
            .args(args)
            .output()
            .unwrap()
    }

    #[cfg(unix)]
    fn worker(&self, id: &str) -> (tokio::process::Child, PathBuf) {
        use agent_of_empires::process::worker_registry::WorkerRecord;
        let worker = tokio::process::Command::new("sleep")
            .arg("600")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let dir = self.app.join("acp-workers");
        std::fs::create_dir_all(&dir).unwrap();
        let record = WorkerRecord::new(
            id.into(),
            worker.id().unwrap(),
            dir.join(format!("{id}.sock")),
            "fixture".into(),
            "fixture".into(),
            self.home.path().to_owned(),
            None,
            Vec::new(),
            Vec::new(),
            None,
            Some("main".into()),
        )
        .with_generation(1);
        assert!(record.runner_identity.is_some());
        let path = dir.join(format!("{id}.json"));
        std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
        (worker, path)
    }

    fn assert_not_started(&self) {
        for path in [
            "serve.pid",
            "serve.launch",
            "daemon/api.sock",
            "runtime.sock",
        ] {
            assert!(!self.app.join(path).exists(), "unexpected {path}");
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.app.join("serve.pid").exists() {
            let _ = self.run(&["serve", "--stop"]);
        }
        let _ = Command::new("tmux")
            .args(["-S"])
            .arg(self.home.path().join("tmux.sock"))
            .arg("kill-server")
            .output();
        // npm outlives the Daemon and would fill the deleted home again.
        if !std::thread::panicking() {
            assert!(!self.app.join("acp-worker/adapter-versions").exists());
        }
    }
}

fn output_with_stdin(mut command: Command, input: &[u8]) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
#[parallel]
fn profile_delete_decline_and_eof_preserve_data_without_starting_daemon() {
    let fixture = Fixture::new();
    let profile = fixture.app.join("profiles/main");
    std::fs::create_dir_all(fixture.app.join("profiles/other")).unwrap();
    std::fs::write(profile.join("config.toml"), "# Profile settings\n").unwrap();
    std::fs::write(profile.join("groups.json"), "[]\n").unwrap();
    let paths = [
        fixture.app.join("config.toml"),
        profile.join("sessions.json"),
        profile.join("config.toml"),
        profile.join("groups.json"),
    ];
    // Startup migrations may reformat these files, so compare what they hold.
    let held = || {
        let text = |path: &Path| std::fs::read_to_string(path).unwrap();
        let config: toml::Value = toml::from_str(&text(&paths[0])).unwrap();
        let rows: Vec<Instance> = serde_json::from_str(&text(&paths[1])).unwrap();
        (
            config["default_profile"].as_str().unwrap().to_owned(),
            rows.into_iter().map(|row| row.id).collect::<Vec<_>>(),
            text(&paths[2]),
            text(&paths[3]),
        )
    };
    let before = held();

    for input in [b"n\n".as_slice(), b""] {
        let output = fixture.run_with_stdin(&["profile", "delete", "main"], input);
        assert!(output.status.success(), "{output:?}");
        assert!(profile.is_dir());
        assert_eq!(held(), before);
        fixture.assert_not_started();
    }

    let start = fixture.run(&["-p", "other", "serve", "--core-only"]);
    assert!(start.status.success(), "{start:?}");
    let output = fixture.run_with_stdin(&["profile", "delete", "main"], b"y\n");
    assert!(output.status.success(), "{output:?}");
    assert!(!profile.exists());
    let config: toml::Value = toml::from_str(&std::fs::read_to_string(&paths[0]).unwrap()).unwrap();
    assert_eq!(config["default_profile"].as_str(), Some("other"));
}

#[test]
#[parallel]
#[cfg_attr(
    not(debug_assertions),
    ignore = "needs the debug hook directory override"
)]
fn uninstall_preserves_installation_until_confirmed_and_confines_hook_cleanup() {
    // Uninstall probes these absolute paths, so a broken prompt would remove a real install.
    if [
        "/usr/local/bin/aoe",
        "/usr/local/bin/agent-of-empires",
        "/usr/local/Cellar/aoe",
        "/opt/homebrew/Cellar/aoe",
        "/home/linuxbrew/.linuxbrew/Cellar/aoe",
    ]
    .iter()
    .any(|path| Path::new(path).exists())
    {
        agent_of_empires::test_require::skip_or_fail("this host has an aoe install outside HOME");
        return;
    }
    let fixture = Fixture::new();
    let installed = fixture.home.path().join(".local/bin/aoe");
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_aoe"), &installed).unwrap();
    // Uninstall deliberately targets the release data path, including in debug builds.
    let data = fixture.home.path().join(".config/agent-of-empires");
    std::fs::create_dir_all(data.join("profiles/main")).unwrap();
    let paths = [
        data.join("profiles/main/sessions.json"),
        data.join("config.toml"),
        fixture.home.path().join(".tmux.conf"),
    ];
    let contents = [
        "[{\"id\":\"keep-me\"}]\n",
        "default_profile = \"main\"\n",
        "set -g mouse on\n# agent-of-empires configuration\nset -g status off\n# End agent-of-empires configuration\n",
    ];
    for (path, content) in paths.iter().zip(contents) {
        std::fs::write(path, content).unwrap();
    }
    let hooks = fixture.app.join("test-hooks");
    std::fs::create_dir(&hooks).unwrap();
    for (args, input) in [
        (vec!["uninstall"], b"n\n".as_slice()),
        (vec!["uninstall"], b"".as_slice()),
        (vec!["uninstall", "--dry-run", "-y"], b"".as_slice()),
    ] {
        let mut command = fixture.command_at(&installed, &args);
        // Do not let PATH's brew discover another host installation.
        command.env("PATH", installed.parent().unwrap());
        command.env("AOE_HOOK_BASE", &hooks);
        let output = output_with_stdin(command, input);
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains(&data.display().to_string()));
        for (path, content) in paths.iter().zip(contents) {
            assert_eq!(std::fs::read(path).unwrap(), content.as_bytes());
        }
        assert!(installed.is_file());
        assert!(hooks.is_dir());
        assert!(!fixture
            .home
            .path()
            .join(".tmux.conf.bak.aoe-uninstall")
            .exists());
        fixture.assert_not_started();
    }

    let unrelated = fixture.home.path().join("unrelated");
    std::fs::create_dir(&unrelated).unwrap();
    let witness = unrelated.join("keep");
    std::fs::write(&witness, b"unrelated").unwrap();
    for (base, keeps_hooks) in [(&unrelated, true), (&hooks, false)] {
        if !installed.exists() {
            std::fs::copy(env!("CARGO_BIN_EXE_aoe"), &installed).unwrap();
        }
        let output = fixture
            .command_at(
                &installed,
                &["uninstall", "-y", "--keep-data", "--keep-tmux-config"],
            )
            .env("PATH", installed.parent().unwrap())
            .env("AOE_HOOK_BASE", base)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(!installed.exists());
        assert_eq!(hooks.is_dir(), keeps_hooks);
        assert_eq!(std::fs::read(&witness).unwrap(), b"unrelated");
    }
}

#[cfg(unix)]
struct FixtureDaemon(agent_of_empires::process::CapturedProcess);

#[cfg(unix)]
impl FixtureDaemon {
    fn start(fixture: &Fixture) -> Self {
        use agent_of_empires::process::{process_birth_identity, CapturedProcess};

        let start = fixture.run(&["serve", "--core-only"]);
        assert!(start.status.success(), "{start:?}");
        let raw = std::fs::read_to_string(fixture.app.join("serve.pid")).unwrap();
        let pid = agent_of_empires::daemon::status::parse_positive_pid(&raw).unwrap() as u32;
        let birth = process_birth_identity(pid)
            .unwrap()
            .expect("Daemon exited at startup");
        Self(
            CapturedProcess::capture(pid, &birth)
                .unwrap()
                .expect("Daemon identity changed at startup"),
        )
    }
}

#[cfg(unix)]
impl Drop for FixtureDaemon {
    fn drop(&mut self) {
        // The captured incarnation cannot target a recycled PID, even without serve.pid.
        let _ = self.0.signal(nix::libc::SIGKILL);
    }
}

#[tokio::test]
#[parallel]
#[cfg(unix)]
async fn killall_stops_owned_runtimes_without_confirmation_and_keeps_stored_sessions() {
    if !Command::new("tmux")
        .args(["-L", "aoe-version-probe", "-V"])
        .output()
        .is_ok_and(|output| output.status.success())
    {
        agent_of_empires::test_require::skip_or_fail("tmux not available");
        return;
    }
    // A running Daemon reaps workers no session owns, so the worker cases run without one.
    for (daemon, keep_daemon) in [(false, false), (false, true), (true, false), (true, true)] {
        let fixture = Fixture::new();
        let daemon = daemon.then(|| FixtureDaemon::start(&fixture));
        let pid = std::fs::read(fixture.app.join("serve.pid")).ok();
        let sessions = fixture.app.join("profiles/main/sessions.json");
        let owned = format!("{}killall_fixture", agent_of_empires::tmux::SESSION_PREFIX);
        for name in [owned.as_str(), "bystander"] {
            let output = fixture.tmux(&["new-session", "-d", "-s", name, "sleep 600"]);
            assert!(output.status.success(), "{output:?}");
        }
        let mut worker = daemon.is_none().then(|| fixture.worker("owned-worker"));
        let mut command = tokio::process::Command::from(fixture.command(&["killall"]));
        if keep_daemon {
            command.arg("--keep-daemon");
        }
        let mut killall = command.stdin(Stdio::null()).spawn().unwrap();
        // One deadline for both. The worker is reaped while `killall` waits for it, as its
        // real parent would.
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let worker_exit = async {
                if let Some((worker, _)) = &mut worker {
                    worker.wait().await.unwrap();
                }
            };
            tokio::join!(killall.wait(), worker_exit).0.unwrap()
        })
        .await;
        let Ok(status) = stopped else {
            // Either process may already be gone.
            let _ = killall.kill().await;
            if let Some((mut worker, _)) = worker {
                let _ = worker.kill().await;
            }
            panic!("killall or its owned worker was still running after 30s");
        };
        assert!(status.success(), "{status}");
        if let Some((_, record)) = worker {
            assert!(!record.exists());
        }
        let has = |name: &str| fixture.tmux(&["has-session", "-t", name]).status.success();
        assert!(!has(&owned));
        assert!(has("bystander"));
        let stored: Vec<Instance> =
            serde_json::from_slice(&std::fs::read(&sessions).unwrap()).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, "daemon-only-row");
        let after = std::fs::read(fixture.app.join("serve.pid")).ok();
        assert_eq!(after, if keep_daemon { pid } else { None });
        if let Some(daemon) = daemon {
            assert_eq!(
                daemon.0.exited().unwrap(),
                !keep_daemon,
                "original Daemon liveness"
            );
            if keep_daemon {
                let stop = fixture.run(&["serve", "--stop"]);
                assert!(stop.status.success(), "{stop:?}");
            }
        }
    }
}

fn plugin_catalog_entry(
    plugin: &str,
    id: &str,
    group: Option<&str>,
    context: &str,
) -> serde_json::Value {
    serde_json::json!({
        "fqid":format!("plugin.{plugin}.{id}"), "plugin_id":plugin, "id":id,
        "title":format!("{plugin} title"), "description":"",
        "cli":{"version":1,"context":context,"verb":id,
            "group":group.map(|verb| serde_json::json!({"verb":verb,"about":"Group help"}))}
    })
}

async fn plugin_http_fixture(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (
        url,
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
    )
}

#[tokio::test]
#[parallel]
async fn plugin_cli_uses_one_remote_catalog_for_help_parsing_and_dispatch() {
    use axum::{
        extract::Path,
        http::HeaderMap,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    let fixture = Fixture::new();
    let catalog_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/api/plugins/commands", get({
            let count = catalog_calls.clone();
            move || async move {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Json(json!({"commands":[
                    plugin_catalog_entry("acme.z", "refresh", Some("tools"), "daemon"),
                    plugin_catalog_entry("acme.a", "refresh", Some("tools"), "session"),
                    plugin_catalog_entry("acme.z", "tools", None, "daemon"),
                    plugin_catalog_entry("acme.a", "flat.status", None, "daemon"),
                    plugin_catalog_entry("acme.a", "rm", None, "daemon"),
                    plugin_catalog_entry("acme.a", "help", None, "daemon"),
                    plugin_catalog_entry("acme.a", "__vt-pipe", None, "daemon")
                ]}))
            }
        }))
        .route("/api/plugins/commands/{fqid}/invoke", post({
            let calls = calls.clone();
            move |Path(fqid): Path<String>, headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers["authorization"], "Bearer test-token");
                calls.lock().unwrap().push((fqid, body));
                Json(json!({"stdout":"out\n","stderr":"note","exit_code":124}))
            }
        }));
    let (url, server) = plugin_http_fixture(app.route(
        "/api/login",
        post(|| async { axum::http::StatusCode::NOT_FOUND }),
    ))
    .await;
    let run = |args: &[&str]| {
        let mut cmd = fixture.command(args);
        cmd.env("AOE_DAEMON_TOKEN", "test-token");
        tokio::process::Command::from(cmd)
    };

    for (args, exit) in [
        (vec!["--daemon-url", &url, "--help"], 0),
        (vec!["completion", "bash", "--daemon-url", &url], 0),
        (vec!["rm", "--daemon-url", &url, "--not-a-core-option"], 2),
    ] {
        let output = run(&args).output().await.unwrap();
        assert_eq!(output.status.code(), Some(exit), "{output:?}");
    }
    assert_eq!(catalog_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    for (args, identity) in [
        (
            vec!["tools", "refresh", "--daemon-url", &url, "--help"],
            "acme.a refresh",
        ),
        (
            vec![
                "plugin",
                "commands",
                "tools",
                "refresh",
                "--daemon-url",
                &url,
            ],
            "acme.a refresh",
        ),
        (
            vec!["plugin", "commands", "flat.status", "--daemon-url", &url],
            "acme.a flat.status",
        ),
    ] {
        let output = run(&args).output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains(identity));
    }
    let flat_help = run(&[
        "--daemon-url",
        &url,
        "plugin",
        "commands",
        "flat.status",
        "--",
        "--",
    ])
    .output()
    .await
    .unwrap();
    assert_eq!(flat_help.status.code(), Some(125), "{flat_help:?}");
    assert_refused(&flat_help, "does not take a group member");
    let group_help = run(&[
        "--daemon-url",
        &url,
        "plugin",
        "commands",
        "tools",
        "--",
        "--",
    ])
    .output()
    .await
    .unwrap();
    assert_eq!(group_help.status.code(), Some(125), "{group_help:?}");
    assert_refused(&group_help, "no plugin group member with that name");
    let typo = run(&["lsit", "--daemon-url", &url]).output().await.unwrap();
    assert_eq!(typo.status.code(), Some(2), "{typo:?}");
    for args in [
        vec![
            "tools",
            "refresh",
            "--session",
            "remote-id",
            "--daemon-url",
            &url,
            "--",
            "a b",
            "",
            "é",
            "--session",
            "--daemon-url",
        ],
        vec!["flat.status", "--daemon-url", &url],
        vec!["plugin", "run", "acme.a", "tools", "--daemon-url", &url],
    ] {
        let output = run(&args).output().await.unwrap();
        let wanted = if args[0] == "plugin" { 125 } else { 124 };
        assert_eq!(output.status.code(), Some(wanted), "{output:?}");
        if wanted == 124 {
            assert_eq!(output.stdout, b"out\n");
            assert_eq!(output.stderr, b"note");
        }
    }
    let bad = run(&["tools", "refresh", "--daemon-url", &url, "--session"])
        .output()
        .await
        .unwrap();
    assert_eq!(bad.status.code(), Some(125), "{bad:?}");
    assert!(String::from_utf8_lossy(&bad.stderr).contains("--session"));
    let list = run(&["plugin", "commands", "--daemon-url", &url])
        .env("AOE_DAEMON_PASSPHRASE", "configured-but-not-required")
        .output()
        .await
        .unwrap();
    assert!(list.status.success(), "{list:?}");
    let listing = String::from_utf8_lossy(&list.stdout);
    assert!(
        listing.contains("aoe plugin run acme.a __vt-pipe"),
        "{listing}"
    );
    assert!(!listing.contains("aoe __vt-pipe"), "{listing}");
    assert_eq!(catalog_calls.load(std::sync::atomic::Ordering::SeqCst), 11);
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        [
            (
                "plugin.acme.a.refresh".into(),
                json!({"cli":{
                    "version":1,"plugin_id":"acme.a","command_id":"refresh","session_id":"remote-id",
                    "argv":["a b","","é","--session","--daemon-url"]
                }})
            ),
            (
                "plugin.acme.a.flat.status".into(),
                json!({"cli":{
                    "version":1,"plugin_id":"acme.a","command_id":"flat.status","argv":[]
                }})
            ),
        ]
    );
    fixture.assert_not_started();
    server.abort();
}

#[tokio::test]
#[parallel]
async fn plugin_cli_never_posts_to_a_missing_legacy_or_denied_catalog() {
    use axum::{
        http::StatusCode,
        response::IntoResponse,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let fixture = Fixture::new();
    for (response, expected) in [
        (StatusCode::NOT_FOUND.into_response(), "does not provide a plugin command catalog"),
        (Json(json!({"commands":[]})).into_response(), "no active plugin command"),
        (Json(json!({"commands":[{
            "fqid":"plugin.acme.legacy.status","plugin_id":"acme.legacy","id":"status","title":"Status","description":""
        }]})).into_response(), "does not advertise CLI invocation"),
        (StatusCode::UNAUTHORIZED.into_response(), "refused authentication"),
    ] {
        let response = Arc::new(std::sync::Mutex::new(Some(response)));
        let posts = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/api/plugins/commands", get(move || async move { response.lock().unwrap().take().expect("one GET") }))
            .route("/api/plugins/commands/{fqid}/invoke", post({
                let posts = posts.clone();
                move || async move {
                    posts.fetch_add(1, Ordering::SeqCst);
                    StatusCode::ACCEPTED
                }
            }));
        let (url, server) = plugin_http_fixture(app).await;
        let command = fixture.command(&["plugin", "run", "acme.legacy", "status", "--daemon-url", &url]);
        let output = tokio::process::Command::from(command).output().await.unwrap();
        assert_eq!(output.status.code(), Some(125), "{output:?}");
        assert_refused(&output, expected);
        assert_eq!(posts.load(Ordering::SeqCst), 0);
        server.abort();
    }
    fixture.assert_not_started();
}

#[tokio::test]
#[parallel]
async fn rejected_catalog_cookie_is_evicted_without_replaying_discovery() {
    use axum::{
        http::{header, HeaderMap, StatusCode},
        response::IntoResponse,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let fixture = Fixture::new();
    let logins = Arc::new(AtomicUsize::new(0));
    let gets = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/api/login",
            post({
                let logins = logins.clone();
                move || async move {
                    let serial = logins.fetch_add(1, Ordering::SeqCst);
                    (
                        [(header::SET_COOKIE, format!("aoe_session=cookie-{serial}"))],
                        Json(json!({})),
                    )
                }
            }),
        )
        .route(
            "/api/plugins/commands",
            get({
                let gets = gets.clone();
                move |headers: HeaderMap| async move {
                    let request = gets.fetch_add(1, Ordering::SeqCst);
                    let cookie = headers.get(header::COOKIE).unwrap();
                    if request == 0 && cookie == "aoe_session=cookie-0"
                        || request == 2 && cookie == "aoe_session=cookie-1"
                    {
                        Json(json!({"commands":[]})).into_response()
                    } else {
                        StatusCode::UNAUTHORIZED.into_response()
                    }
                }
            }),
        );
    let (url, server) = plugin_http_fixture(app).await;
    for (code, expected_logins) in [(0, 1), (125, 1), (0, 2)] {
        let cmd = fixture.command(&["plugin", "commands", "--daemon-url", &url]);
        let result = tokio::process::Command::from(cmd)
            .env("AOE_DAEMON_PASSPHRASE", "configured")
            .output()
            .await
            .unwrap();
        assert_eq!(result.status.code(), Some(code), "{result:?}");
        assert_eq!(logins.load(Ordering::SeqCst), expected_logins);
    }
    assert_eq!(gets.load(Ordering::SeqCst), 3);
    fixture.assert_not_started();
    server.abort();
}

#[tokio::test]
#[parallel]
async fn plugin_cli_interruption_and_connection_loss_do_not_replay() {
    use axum::{
        body::Body,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::json;
    use std::process::Stdio;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let fixture = Fixture::new();
    for (interrupt, closed_stderr) in [(false, false), (true, false), (true, true)] {
        let entered = Arc::new(tokio::sync::Notify::new());
        let posts = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/api/plugins/commands", get(|| async { Json(json!({"commands":[plugin_catalog_entry("acme.test", "plugin-status", None, "daemon")]})) }))
            .route("/api/plugins/commands/{fqid}/invoke", post({
                let (entered, posts) = (entered.clone(), posts.clone());
                move |Json(_): Json<serde_json::Value>| async move {
                    posts.fetch_add(1, Ordering::SeqCst);
                    entered.notify_one();
                    if interrupt {
                        std::future::pending::<()>().await;
                    }
                    Body::from_stream(futures_util::stream::once(async {
                        Err::<&'static str, _>(std::io::Error::other("connection dropped"))
                    }))
                }
            }));
        let (url, server) = plugin_http_fixture(app).await;
        let command = fixture.command(&["plugin-status", "--daemon-url", &url]);
        let stderr = if closed_stderr {
            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            Stdio::from(writer)
        } else {
            Stdio::piped()
        };
        let child = tokio::process::Command::from(command)
            .stderr(stderr)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(30), entered.notified())
            .await
            .unwrap();
        if interrupt {
            let pid = nix::unistd::Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap());
            nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT).unwrap();
        }
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            output.status.code(),
            Some(if interrupt { 130 } else { 125 }),
            "{output:?}"
        );
        if !closed_stderr {
            assert!(String::from_utf8_lossy(&output.stderr).contains("outcome is unknown"));
        }
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        server.abort();
    }
}

#[test]
#[parallel]
fn only_a_valid_explicit_local_plugin_run_can_start_the_daemon() {
    let fixture = Fixture::new();
    let typo = fixture.run(&["lsit"]);
    assert_eq!(typo.status.code(), Some(2), "{typo:?}");
    fixture.assert_not_started();
    for args in [
        vec!["no-plugin-with-this-verb", "--help"],
        vec!["plugin", "commands"],
        vec!["plugin", "run", "acme.missing"],
        vec!["--daemon-url=", "plugin", "run", "acme.missing", "status"],
        vec![
            "--no-autostart=oops",
            "plugin",
            "run",
            "acme.missing",
            "status",
        ],
        vec!["--no-autostart", "plugin", "run", "acme.missing", "status"],
    ] {
        let answer = fixture.run(&args);
        assert_eq!(answer.status.code(), Some(125), "{answer:?}");
        fixture.assert_not_started();
    }
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let status = fixture
        .command(&["plugin", "run", "acme.missing", "status", "--no-autostart"])
        .stderr(writer)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(125));
    fixture.assert_not_started();

    let output = fixture.run(&["plugin", "run", "acme.missing", "status"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert!(stderr.contains("Started aoe daemon (pid "), "{stderr}");
    assert!(
        stderr.contains("no active plugin command with that identity"),
        "{stderr}"
    );
}

#[tokio::test]
#[parallel]
async fn plugin_catalog_deadline_covers_receipt_of_the_response_body() {
    use axum::{body::Body, http::header, routing::get, Router};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    let fixture = Fixture::new();
    let gets = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new().route(
        "/api/plugins/commands",
        get({
            let gets = gets.clone();
            move || async move {
                gets.lock().unwrap().push(Instant::now());
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    Body::from_stream(
                        futures_util::stream::once(async {
                            Ok::<_, std::io::Error>("{\"commands\":[")
                        })
                        .chain(futures_util::stream::pending()),
                    ),
                )
            }
        }),
    );
    use futures_util::StreamExt;
    let (url, server) = plugin_http_fixture(app).await;
    let command = fixture.command(&["mis-typed-command", "--json", "--daemon-url", &url]);
    // On macOS the first start of a new build takes seconds.
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        tokio::process::Command::from(command)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    let waited: Vec<_> = gets.lock().unwrap().iter().map(Instant::elapsed).collect();
    assert_eq!(waited.len(), 1);
    // The client's own 15 seconds would end with the same message.
    assert!(waited[0] < Duration::from_secs(10), "{waited:?}");
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unrecognized subcommand 'mis-typed-command'"),
        "{stderr}"
    );
    assert!(
        stderr.contains("five-second discovery deadline"),
        "{stderr}"
    );
    fixture.assert_not_started();
    server.abort();
}

#[test]
#[parallel]
fn explicit_plugin_run_gets_a_worker_result_over_the_local_unix_socket() {
    let fixture = Fixture::new();
    let source = fixture.home.path().join("plugin-source");
    let ready = fixture.home.path().join("worker.ready");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("aoe-plugin.toml"),
        r#"
id = "acme.local-cli"
name = "Local CLI"
version = "1.0.0"
api_version = 75
capabilities = ["runtime.worker", "session.read"]

[[commands]]
id = "status"
cli = "daemon"

[runtime]
kind = "command"
system = true
command = ["python3", "worker.py"]
"#,
    )
    .unwrap();
    let marker = serde_json::to_string(ready.to_str().unwrap()).unwrap();
    std::fs::write(
        source.join("worker.py"),
        format!(
            r#"
import json, sys
print(json.dumps(dict(jsonrpc="2.0", id=1, method="sessions.list", params={{}})), flush=True)
for line in sys.stdin:
    call = json.loads(line)
    if call.get("id") == 1:
        open({marker}, "w").close()
    if call.get("method") == "plugin.command.run":
        assert call["params"] == dict(command_id="status", argv=["a b", "", "é", "--flag"])
        result = dict(stdout="local output", stderr="local note", exit_code=17)
        print(json.dumps(dict(jsonrpc="2.0", id=call["id"], result=result)), flush=True)
"#
        ),
    )
    .unwrap();
    let installed = fixture.run(&["plugin", "install", source.to_str().unwrap(), "--yes"]);
    assert!(installed.status.success(), "{installed:?}");
    let enabled = fixture.run(&["plugin", "enable", "acme.local-cli"]);
    assert!(enabled.status.success(), "{enabled:?}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "plugin worker did not become ready"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let output = fixture.run(&[
        "plugin",
        "run",
        "acme.local-cli",
        "status",
        "--",
        "a b",
        "",
        "é",
        "--flag",
    ]);
    assert_eq!(output.status.code(), Some(17), "{output:?}");
    assert_eq!(output.stdout, b"local output");
    assert_eq!(output.stderr, b"local note");
}

fn assert_refused(output: &Output, code: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "unexpected success: {output:?}");
    assert!(output.stdout.is_empty(), "unexpected answer: {output:?}");
    assert!(stderr.contains(code), "{stderr}");
    assert!(!stderr.contains("local store"), "{stderr}");
    assert!(!stderr.contains("Started aoe daemon"), "{stderr}");
}

#[tokio::test]
#[parallel]
async fn acp_restart_requires_the_selected_daemons_ack_without_replay() {
    use axum::{
        body::Bytes,
        extract::Path,
        http::{header::CONTENT_TYPE, HeaderMap, StatusCode},
        response::IntoResponse,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    let fixture = Fixture::new();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let legacy_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = Router::new()
        .route("/api/sessions", get(|| async { "[]" }))
        .route(
            "/api/sessions/legacy/acp/restart",
            post({
                let legacy_calls = legacy_calls.clone();
                move |Json(_): Json<Value>| async move {
                    legacy_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Json(json!({"session_id": "legacy", "status": "running"}))
                }
            }),
        )
        .route(
            "/api/sessions/{id}/acp/{action}",
            post({
                let requests = requests.clone();
                move |Path((id, action)): Path<(String, String)>,
                      headers: HeaderMap,
                      body: Bytes| {
                    assert_eq!(
                        headers[CONTENT_TYPE],
                        agent_of_empires::acp::protocol::ACP_RESTART_CONTENT_TYPE
                    );
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    requests.lock().unwrap().push((id.clone(), action, body));
                    async move {
                        match id.as_str() {
                            "accepted" => Json(
                                json!({"session_id": id, "agent": "claude", "status": "running"}),
                            )
                            .into_response(),
                            "refused" => {
                                (StatusCode::CONFLICT, "restart_in_progress").into_response()
                            }
                            "missing" => {
                                (StatusCode::NOT_FOUND, "session not found").into_response()
                            }
                            "unsupported" => StatusCode::NOT_FOUND.into_response(),
                            "wrong-id" => {
                                Json(json!({"session_id": "different", "status": "running"}))
                                    .into_response()
                            }
                            _ => {
                                Json(json!({"session_id": id, "status": "parked"})).into_response()
                            }
                        }
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let ids = [
        "accepted",
        "refused",
        "uncertain",
        "wrong-id",
        "missing",
        "unsupported",
    ];
    for id in ids {
        let command = fixture.command(&[
            "--daemon-url",
            &url,
            "--profile",
            "client-only",
            "acp",
            "restart",
            id,
        ]);
        let output = tokio::process::Command::from(command)
            .output()
            .await
            .unwrap();
        match id {
            "accepted" => {
                assert!(output.status.success(), "{output:?}");
                assert!(String::from_utf8_lossy(&output.stdout).contains("is running"));
                assert!(String::from_utf8_lossy(&output.stderr).contains("Restarting agent worker"));
            }
            "refused" | "missing" | "unsupported" => {
                let reason = match id {
                    "refused" => "restart_in_progress",
                    "missing" => "session not found",
                    _ => "does not support this command",
                };
                assert_refused(&output, reason);
                assert!(!String::from_utf8_lossy(&output.stderr).contains("could not confirm"));
            }
            _ => assert_refused(&output, "could not confirm ACP restart"),
        }
    }
    assert_eq!(
        *requests.lock().unwrap(),
        ids.map(|id| (id.into(), "restart".into(), json!({}))),
    );
    let command = fixture.command(&["--daemon-url", &url, "acp", "restart", "legacy"]);
    let legacy = tokio::process::Command::from(command)
        .output()
        .await
        .unwrap();
    assert_refused(&legacy, "upgrade and restart it on its host");
    assert_eq!(legacy_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    server.abort();
    let _ = server.await;
    let empty = fixture.run(&["--daemon-url", "", "acp", "restart", "daemon-only-row"]);
    assert_refused(
        &empty,
        "invalid_endpoint: daemon endpoint must not be empty",
    );
    for url in ["", " \t "] {
        let blank = fixture
            .command(&["acp", "restart", "daemon-only-row"])
            .env("AOE_DAEMON_URL", url)
            .output()
            .unwrap();
        assert_refused(&blank, "AOE_DAEMON_URL must not be empty");
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let invalid = fixture
            .command(&["acp", "restart", "daemon-only-row"])
            .env("AOE_DAEMON_URL", std::ffi::OsString::from_vec(vec![0xff]))
            .output()
            .unwrap();
        assert_refused(&invalid, "AOE_DAEMON_URL must be valid UTF-8");
    }
    fixture.assert_not_started();
}

#[tokio::test]
#[parallel]
async fn acp_stop_and_kill_worker_never_replay_or_use_local_store() {
    use axum::{
        extract::Path,
        http::StatusCode,
        response::IntoResponse,
        routing::{delete, get, post},
        Json, Router,
    };
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    let fixture = Fixture::new();
    let sessions = fixture.app.join("profiles/main/sessions.json");
    let session_bytes = std::fs::read(&sessions).unwrap();
    #[cfg(unix)]
    let (mut worker, record_path, record_bytes) = {
        let (worker, path) = fixture.worker("absent");
        let bytes = std::fs::read(&path).unwrap();
        (worker, path, bytes)
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/api/sessions", get(|| async { "[]" }))
        .route(
            "/api/sessions/{id}/acp",
            delete({
                let seen = seen.clone();
                move |Path(id): Path<String>| {
                    seen.lock().unwrap().push((id, None, None));
                    async { StatusCode::NO_CONTENT }
                }
            }),
        )
        .route(
            "/api/sessions/{id}/acp/stop-worker",
            post({
                let seen = seen.clone();
                move |Path(id): Path<String>, Json(body): Json<Value>| {
                    let worker_only = body["worker_only"].as_bool();
                    seen.lock().unwrap().push((
                        id.clone(),
                        body["timeout_secs"].as_u64(),
                        worker_only,
                    ));
                    async move {
                        match id.as_str() {
                            "exact" => {
                                Json(json!({"outcome": "stopped", "session_id": id, "pid": 42}))
                                    .into_response()
                            }
                            "absent" => {
                                Json(json!({"outcome": "absent", "session_id": id})).into_response()
                            }
                            "unbound" => (
                                StatusCode::CONFLICT,
                                "Worker identity could not be verified",
                            )
                                .into_response(),
                            "pending" => (
                                StatusCode::CONFLICT,
                                [("aoe-error-code", "acp_worker_retirement_pending")],
                            )
                                .into_response(),
                            "uncertain" => Json(
                                json!({"outcome": "stopped", "session_id": "neighbor", "pid": 42}),
                            )
                            .into_response(),
                            "legacy" if worker_only == Some(true) => {
                                StatusCode::UNPROCESSABLE_ENTITY.into_response()
                            }
                            _ => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cases = [
        ("stop", "exact", None),
        ("stop", "absent", Some(0)),
        ("stop", "unbound", Some(1)),
        ("stop", "pending", Some(2)),
        ("stop", "uncertain", Some(u64::MAX)),
        ("stop", "legacy", None),
        ("kill", "exact", None),
        ("kill", "absent", None),
        ("kill", "pending", None),
        ("kill", "uncertain", None),
        ("kill", "legacy", None),
    ];
    for (verb, id, timeout) in cases {
        let mut command = fixture.command(&["--daemon-url", &url, "acp", verb, id]);
        if let Some(timeout) = timeout {
            command.args(["--timeout-secs", &timeout.to_string()]);
        }
        let output = tokio::process::Command::from(command)
            .output()
            .await
            .unwrap();
        match (verb, id) {
            (_, "exact") | ("stop", "absent") => {
                let text = match (verb, id) {
                    ("kill", _) => "Killed agent worker for exact (PID 42).\n",
                    (_, "exact") => "Stopped agent worker for exact (PID 42).\n",
                    _ => "No matching agent workers.\n",
                };
                assert!(output.status.success(), "{output:?}");
                assert_eq!(output.stdout, text.as_bytes());
            }
            ("kill", "absent") => assert_refused(
                &output,
                "No agent worker registry entry for session absent on the selected Daemon",
            ),
            (_, "unbound") => {
                assert_refused(&output, "Worker identity could not be verified");
                assert!(!String::from_utf8_lossy(&output.stderr).contains("stop committed"));
            }
            (_, "pending") => {
                assert_refused(
                    &output,
                    &format!("ACP {verb} committed for pending; Worker retirement is pending"),
                );
                assert!(String::from_utf8_lossy(&output.stderr).contains("before retrying"));
            }
            (_, "uncertain") => assert_refused(&output, &format!("ACP {verb} outcome unknown")),
            _ => assert_refused(&output, "upgrade and restart it on its host"),
        }
    }
    assert_eq!(
        *seen.lock().unwrap(),
        cases.map(|(verb, id, secs)| {
            let kill = verb == "kill";
            (
                id.into(),
                Some(secs.unwrap_or(if kill { 0 } else { 5 })),
                kill.then_some(true),
            )
        })
    );
    let unused = tokio::net::TcpSocket::new_v4().unwrap();
    unused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}", unused.local_addr().unwrap());
    assert_refused(
        &fixture.run(&["--daemon-url", &url, "acp", "kill", "absent"]),
        "AOE_DAEMON_URL is set but the daemon at that URL is unreachable",
    );
    assert_refused(
        &fixture.run(&["--no-autostart", "acp", "kill", "absent"]),
        "aoe serve",
    );
    assert_eq!(std::fs::read(sessions).unwrap(), session_bytes);
    #[cfg(unix)]
    {
        assert!(worker.try_wait().unwrap().is_none());
        assert_eq!(std::fs::read(&record_path).unwrap(), record_bytes);
        assert!(!record_path.with_extension("stop").exists());
        worker.kill().await.unwrap();
    }
    fixture.assert_not_started();
    server.abort();
    let _ = server.await;
}

#[test]
#[parallel]
fn pin_writes_require_a_writable_daemon_and_stay_in_profile() {
    let fixture = Fixture::new();
    let main = fixture.app.join("profiles/main/sessions.json");
    let other = fixture.app.join("profiles/other/sessions.json");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    let mut rows: Vec<Instance> = serde_json::from_slice(&std::fs::read(&main).unwrap()).unwrap();
    rows[0].archive();
    std::fs::write(&other, serde_json::to_vec(&rows).unwrap()).unwrap();
    rows[0].unarchive();
    rows[0].trash();
    let mut marked = Instance::new("Already\npinned\u{1b}", "/isolated/marked");
    marked.id = "marked-row".into();
    marked.runtime = View::Structured;
    marked.pin();
    rows.push(marked);
    std::fs::write(&main, serde_json::to_vec(&rows).unwrap()).unwrap();
    let before = std::fs::read(&main).unwrap();

    let run = |verb, id| fixture.run(&["--no-autostart", "session", verb, id]);
    let pinned = |path: &std::path::Path| {
        let rows: Vec<Instance> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        rows[0].is_pinned()
    };
    assert_refused(&run("pin", "daemon-only-row"), "aoe serve");
    assert_refused(&run("unpin", "marked-row"), "aoe serve");
    assert_eq!(std::fs::read(&main).unwrap(), before);
    assert!(!pinned(&main));
    fixture.assert_not_started();

    let start = fixture.run(&["serve", "--core-only", "--read-only"]);
    assert!(start.status.success(), "{start:?}");
    assert_refused(&run("pin", "daemon-only-row"), "read-only");
    assert_refused(&run("unpin", "marked-row"), "read-only");
    let stored: Vec<Instance> = serde_json::from_slice(&std::fs::read(&main).unwrap()).unwrap();
    assert!(stored
        .iter()
        .find(|row| row.id == "marked-row")
        .unwrap()
        .is_pinned());
    assert!(!pinned(&main));
    let stop = fixture.run(&["serve", "--stop"]);
    assert!(stop.status.success(), "{stop:?}");

    let start = fixture.run(&["serve", "--core-only"]);
    assert!(start.status.success(), "{start:?}");
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let output = fixture
            .command(&["session", "pin", "daemon-only-row"])
            .env("AOE_DAEMON_URL", std::ffi::OsString::from_vec(vec![0xff]))
            .output()
            .unwrap();
        assert_refused(&output, "AOE_DAEMON_URL must be valid UTF-8");
        assert!(!pinned(&main));
    }
    assert_refused(&run("pin", "missing"), "Session not found: missing");
    let ambiguous = run("pin", "");
    assert_refused(&ambiguous, "matches 2 sessions");
    assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("Alreadypinned)"));
    assert!(!ambiguous.stderr.contains(&0x1b));
    let output = run("pin", "marked-row");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"Pinned: Alreadypinned\n");
    let output = run("pin", "Disk must not answer");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"Pinned: Disk must not answer\n");
    assert!(pinned(&main));
    assert!(!pinned(&other));
    let output = run("unpin", "daemon-only");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"Unpinned: Disk must not answer\n");
    assert!(!pinned(&main));
    let stored: Vec<Instance> = serde_json::from_slice(&std::fs::read(&main).unwrap()).unwrap();
    assert!(stored
        .iter()
        .find(|row| row.id == "daemon-only-row")
        .unwrap()
        .is_trashed());
    let output = fixture.run(&[
        "--no-autostart",
        "-p",
        "other",
        "session",
        "pin",
        "Disk must not answer",
    ]);
    assert!(output.status.success(), "{output:?}");
    let rows: Vec<Instance> = serde_json::from_slice(&std::fs::read(&other).unwrap()).unwrap();
    assert!(rows[0].is_pinned());
    assert!(!rows[0].is_archived());
    assert!(!pinned(&main));
}

#[test]
#[parallel]
fn acp_prune_asks_first_and_deletes_only_with_yes() {
    use agent_of_empires::acp::{event_store::EventStore, state::Event};
    use agent_of_empires::migrations::progress::format_bytes;

    let fixture = Fixture::new();
    let db = fixture.app.join("acp_events.db");
    let event = |len| Event::AgentMessageChunk {
        text: "x".repeat(len),
        message_id: None,
    };
    let mut log = vec![event(10_000); 200];
    log.extend(vec![event(1_500); 999]);
    log.push(Event::ThinkingStarted);
    // No Session row, so the Daemon adds nothing to this log.
    EventStore::open(&db, 0, Default::default())
        .unwrap()
        .test_record_all("old", &log);
    let sql = rusqlite::Connection::open(&db).unwrap();
    sql.execute_batch(
        "UPDATE acp_events SET created_at = 1500000000000; PRAGMA wal_checkpoint(TRUNCATE)",
    )
    .unwrap();
    let kept = || -> (i64, i64) {
        let query = "SELECT MIN(seq), COUNT(*) FROM acp_events WHERE session_id = 'old'";
        sql.query_row(query, [], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
    };
    let size = || {
        let wal = db.with_file_name("acp_events.db-wal");
        let bytes = |path: &std::path::Path| path.metadata().map_or(0, |meta| meta.len());
        format_bytes(bytes(&db) + bytes(&wal))
    };
    let future = fixture.run(&["acp", "prune", "--before", "9999-01-01", "--yes"]);
    assert!(!future.status.success(), "{future:?}");
    fixture.assert_not_started();

    let start = fixture.run(&["serve", "--core-only"]);
    assert!(start.status.success(), "{start:?}");
    let prune = ["--no-autostart", "acp", "prune", "--before", "2020-01-01"];

    let asked = fixture.run(&prune);
    let out = String::from_utf8_lossy(&asked.stdout);
    assert!(!asked.status.success(), "{asked:?}");
    for part in ["200 events", "1 session", &size()] {
        assert!(out.contains(part), "no {part:?} in {asked:?}");
    }
    assert!(String::from_utf8_lossy(&asked.stderr).contains("--yes"));
    assert_eq!(kept(), (1, 1_200));

    let before = size();
    let done = fixture.run(&[prune.as_slice(), &["--yes"]].concat());
    assert!(done.status.success(), "{done:?}");
    assert_eq!(kept(), (201, 1_000));
    let out = String::from_utf8_lossy(&done.stdout);
    let after = size();
    assert_ne!(before, after);
    assert!(out.contains(&before) && out.contains(&after), "{out}");
}

#[test]
#[parallel]
fn hide_commands_change_the_named_session_or_group() {
    let fixture = Fixture::new();
    let profile = fixture.app.join("profiles/main");
    let read = |file: &str| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(profile.join(file)).unwrap()).unwrap()
    };
    let mut rows = read("sessions.json");
    rows[0]["group_path"] = "work".into();
    std::fs::write(profile.join("sessions.json"), rows.to_string()).unwrap();
    let groups = r#"[{"name": "work", "path": "work", "collapsed": false}]"#;
    std::fs::write(profile.join("groups.json"), groups).unwrap();
    let start = fixture.run(&["serve", "--core-only"]);
    assert!(start.status.success(), "{start:?}");
    let run = |noun, verb, name| fixture.run(&["--no-autostart", noun, verb, name]);

    for (noun, verb, name, session_hidden, group_hidden) in [
        ("session", "hide", "daemon-only-row", true, false),
        ("group", "hide", "work", true, true),
        ("session", "unhide", "daemon-only-row", false, true),
        ("group", "unhide", "work", false, false),
    ] {
        let output = run(noun, verb, name);
        assert!(output.status.success(), "{noun} {verb}: {output:?}");
        let stored =
            ["sessions.json", "groups.json"].map(|file| read(file)[0]["hidden_at"].is_string());
        assert_eq!(stored, [session_hidden, group_hidden], "{noun} {verb}");
    }
    assert_refused(
        &run("session", "hide", "missing"),
        "Session not found: missing",
    );
    assert_refused(&run("group", "hide", "missing"), "HTTP 404");
}

#[tokio::test]
#[parallel]
async fn pin_requires_cursor_support_and_never_replays_a_patch() {
    use agent_of_empires::daemon::{
        RUNTIME_EPOCH_HEADER, RUNTIME_PROTOCOL_VERSION, RUNTIME_REVISION_HEADER,
    };
    use axum::response::IntoResponse;

    let fixture = Fixture::new();
    for (epoch, revision, patch_revision, title, diagnostic) in [
        (
            false,
            false,
            Some("7"),
            Some("Unconfirmed"),
            "Upgrade the Daemon",
        ),
        (
            true,
            false,
            Some("7"),
            Some("Unconfirmed"),
            "mutation acknowledgment does not match",
        ),
        (
            false,
            true,
            Some("7"),
            Some("Unconfirmed"),
            "mutation acknowledgment does not match",
        ),
        (
            true,
            true,
            Some("7"),
            Some("Unconfirmed"),
            "Pin outcome may be unknown",
        ),
        (true, true, Some("8"), None, "Pin outcome may be unknown"),
        (true, true, None, None, "Pin outcome may be unknown"),
    ] {
        let (requests, seen) = std::sync::mpsc::channel();
        let router = axum::Router::new().fallback(move |request: axum::extract::Request| {
            let requests = requests.clone();
            async move {
                let method = request.method().as_str().to_owned();
                let path = request.uri().path().to_owned();
                requests.send((method.clone(), path)).unwrap();
                if method == "GET" {
                    let mut response = axum::Json(serde_json::json!({
                        "protocol_version": RUNTIME_PROTOCOL_VERSION,
                        "epoch": "test-epoch",
                        "namespace": "test",
                        "local_owner": false,
                        "profiles": ["main"],
                        "read_only": false,
                        "cityhall_mode": false,
                        "health": {"state": "healthy"},
                        "interaction_capabilities": {"mutations": true, "native_interaction": false}
                    }))
                    .into_response();
                    if epoch {
                        response
                            .headers_mut()
                            .insert(RUNTIME_EPOCH_HEADER, "test-epoch".parse().unwrap());
                    }
                    if revision {
                        response
                            .headers_mut()
                            .insert(RUNTIME_REVISION_HEADER, "7".parse().unwrap());
                    }
                    response
                } else if let Some(patch_revision) = patch_revision {
                    (
                        [
                            (RUNTIME_EPOCH_HEADER, "test-epoch"),
                            (RUNTIME_REVISION_HEADER, patch_revision),
                        ],
                        axum::Json(serde_json::json!({"title": title})),
                    )
                        .into_response()
                } else {
                    axum::http::StatusCode::GATEWAY_TIMEOUT.into_response()
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let mut command =
            fixture.command(&["--daemon-url", &url, "session", "pin", "daemon-only-row"]);
        let output = tokio::task::spawn_blocking(move || command.output().unwrap())
            .await
            .unwrap();
        assert_refused(&output, diagnostic);
        let mut expected: Vec<(String, String)> = vec![("GET".into(), "/api/runtime".into())];
        if epoch && revision {
            expected.push(("PATCH".into(), "/api/sessions/by-selector/pin".into()));
        }
        assert_eq!(seen.try_iter().collect::<Vec<_>>(), expected);
        fixture.assert_not_started();
        server.abort();
    }
}

#[tokio::test]
#[parallel]
async fn unreachable_selected_targets_never_answer_from_disk() {
    let fixture = Fixture::new();
    // Retain the bound, non-listening socket so no other process can take the port.
    let unused = tokio::net::TcpSocket::new_v4().unwrap();
    unused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}", unused.local_addr().unwrap());
    for explicit in [false, true] {
        for disabled in [false, true] {
            let mut command = fixture.command(&["list", "--json"]);
            if explicit {
                command.args(["--daemon-url", &url]);
            } else {
                command.env("AOE_DAEMON_URL", &url);
            }
            if disabled {
                command.env("AOE_NO_AUTOSTART", "1");
            }
            let output = command.output().unwrap();
            assert_refused(&output, "daemon read:");
            let stderr = String::from_utf8_lossy(&output.stderr);
            for option in ["--daemon-url", "AOE_DAEMON_URL"] {
                assert!(
                    stderr.contains(option),
                    "missing reconnect guidance: {stderr}"
                );
            }
            fixture.assert_not_started();
        }
    }
}

#[test]
#[parallel]
fn concurrent_reads_bootstrap_once_and_reuse_the_core_daemon() {
    let fixture = Fixture::new();
    let children: Vec<_> = (0..4)
        .map(|_| {
            fixture
                .command(&["list", "--json"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut announcements = Vec::new();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(rows[0]["id"], "daemon-only-row");
        let stderr = String::from_utf8(output.stderr).unwrap();
        announcements.extend(
            stderr
                .lines()
                .filter(|line| line.starts_with("Started aoe daemon (pid "))
                .map(str::to_owned),
        );
    }
    let pid = std::fs::read_to_string(fixture.app.join("serve.pid")).unwrap();
    assert_eq!(
        announcements,
        [format!("Started aoe daemon (pid {})", pid.trim())]
    );
    let launch: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.app.join("serve.launch")).unwrap()).unwrap();
    assert_eq!(launch["core_only"], true);
    assert!(!fixture.app.join("serve.url").exists());
    for flag in [false, true] {
        let mut command = fixture.command(&["list", "--json"]);
        if flag {
            command.arg("--no-autostart");
        } else {
            command.env("AOE_NO_AUTOSTART", "1");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(rows[0]["id"], "daemon-only-row");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("Started aoe daemon"));
        assert_eq!(
            std::fs::read_to_string(fixture.app.join("serve.pid")).unwrap(),
            pid
        );
    }
    let all = fixture.run(&["list", "--all", "--json", "-p", "unknown"]);
    assert!(all.status.success(), "{all:?}");
    let rows: serde_json::Value = serde_json::from_slice(&all.stdout).unwrap();
    assert_eq!(rows[0]["id"], "daemon-only-row");
    assert_eq!(rows[0]["profile"], "main");
    let missing = fixture.run(&["list", "--json", "-p", "unknown"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Profile 'unknown' does not exist"));
    assert!(!fixture.app.join("profiles/unknown").exists());
}

#[test]
#[parallel]
fn failed_local_acquisition_never_uses_the_store() {
    let fixture = Fixture::new();
    let migrated = fixture.run(&["migrate"]);
    assert!(migrated.status.success(), "{migrated:?}");
    std::fs::write(fixture.app.join("serve.pid"), b"unverifiable owner").unwrap();
    let output = fixture.run(&["list", "--json"]);
    assert_refused(&output, "daemon read: unavailable");
    assert!(String::from_utf8_lossy(&output.stderr).contains("Cannot verify"));
    assert_eq!(
        std::fs::read(fixture.app.join("serve.pid")).unwrap(),
        b"unverifiable owner"
    );
    assert!(!fixture.app.join("serve.launch").exists());
    assert!(!fixture.app.join("daemon/api.sock").exists());
}

#[tokio::test]
#[parallel]
async fn a_cityhall_daemon_answers_reads_from_its_local_owner() {
    use agent_of_empires::daemon::RUNTIME_PROTOCOL_VERSION;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::net::UnixDatagram;

    struct Foreground(std::process::Child);
    impl Drop for Foreground {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let fixture = Fixture::new();
    let notify_path = fixture.home.path().join("ready.sock");
    let notify = UnixDatagram::bind(&notify_path).unwrap();
    let log_path = fixture.home.path().join("serve.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut foreground = Foreground(
        fixture
            .command(&["serve", "--core-only", "--cityhall"])
            .env("NOTIFY_SOCKET", &notify_path)
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        let mut message = [0; 1024];
        loop {
            let size = notify.recv(&mut message).await.unwrap();
            if message[..size]
                .split(|byte| *byte == b'\n')
                .any(|field| field == b"READY=1")
            {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|error| {
        panic!(
            "Daemon did not become ready: {error}; {}",
            std::fs::read_to_string(log_path).unwrap()
        )
    });
    let client =
        agent_of_empires::daemon::local_unix_client(fixture.app.join("daemon/api.sock")).unwrap();
    let ready = client.runtime_info().await.unwrap();
    assert_eq!(ready.protocol_version, RUNTIME_PROTOCOL_VERSION);
    assert_eq!(
        ready.namespace,
        fixture.app.canonicalize().unwrap().to_str().unwrap()
    );
    assert!(ready.local_owner && ready.cityhall_mode);
    assert!(!ready.epoch.is_empty());
    let endpoint =
        agent_of_empires::daemon::local_unix_endpoint(fixture.app.join("daemon/api.sock"), None);
    let client = agent_of_empires::acp::client::HttpClient::new(endpoint).unwrap();
    assert!(!client.acp_launches().await.unwrap().core_pins.is_empty());
    let pid = std::fs::read_to_string(fixture.app.join("serve.pid")).unwrap();
    assert_eq!(pid.trim().parse::<u32>().unwrap(), foreground.0.id());
    let output = fixture.run(&["list", "--json", "--no-autostart"]);
    assert!(output.status.success(), "{output:?}");
    let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows[0]["id"], "daemon-only-row");
    assert_eq!(
        std::fs::read_to_string(fixture.app.join("serve.pid")).unwrap(),
        pid
    );
    assert!(foreground.0.try_wait().unwrap().is_none());
}

#[tokio::test]
#[parallel]
async fn peer_refusals_never_switch_to_a_live_local_daemon() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{
        handshake::server::{Request, Response},
        Message,
    };

    let fixture = Fixture::new();
    let local = fixture.run(&["list", "--json"]);
    assert!(local.status.success(), "{local:?}");
    let local_rows: serde_json::Value = serde_json::from_slice(&local.stdout).unwrap();
    assert_eq!(local_rows[0]["id"], "daemon-only-row");
    let pid = std::fs::read(fixture.app.join("serve.pid")).unwrap();
    let cases: &[(u16, &[&str], &str)] = &[
        (401, &[], "unauthorized"),
        (403, &[], "unauthorized"),
        (403, &["cityhall_mode"], "cityhall_mode"),
        (403, &["cityhall_mode", "cityhall_mode"], "unauthorized"),
        (401, &["cityhall_mode"], "unauthorized"),
        (403, &["unknown_future_code"], "unauthorized"),
        (404, &["cityhall_mode"], "server_error"),
        (101, &[], "protocol_mismatch"),
    ];
    for &(status, headers, code) in cases {
        for explicit in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let socket = tokio_tungstenite::accept_hdr_async(
                    stream,
                    move |_: &Request, response: Response| {
                        if status == 101 {
                            Ok(response)
                        } else {
                            let mut refusal =
                                tokio_tungstenite::tungstenite::http::Response::builder()
                                    .status(status);
                            for header in headers {
                                refusal = refusal.header("AoE-Error-Code", *header);
                            }
                            Err(refusal.body(None).unwrap())
                        }
                    },
                )
                .await;
                if status == 101 {
                    let mut socket = socket.unwrap();
                    socket
                        .send(Message::Text(
                            r#"{"kind":"hello","data":{"protocol_version":65535}}"#.into(),
                        ))
                        .await
                        .unwrap();
                    let _ = socket.next().await;
                } else {
                    assert!(socket.is_err());
                }
            });
            let mut command = fixture.command(&["list", "--json"]);
            if explicit {
                command.args(["--daemon-url", &url]);
                command.env("AOE_DAEMON_URL", "not the selected endpoint");
            } else {
                command.env("AOE_DAEMON_URL", &url);
            }
            let output = tokio::task::spawn_blocking(move || command.output().unwrap())
                .await
                .unwrap();
            assert_refused(&output, &format!("daemon read: {code}"));
            assert_eq!(output.status.code(), Some(4));
            assert_eq!(std::fs::read(fixture.app.join("serve.pid")).unwrap(), pid);
            tokio::time::timeout(std::time::Duration::from_secs(5), peer)
                .await
                .unwrap()
                .unwrap();
        }
    }
}

#[test]
#[parallel]
fn invalid_selected_targets_never_acquire_a_local_daemon() {
    use std::os::unix::ffi::OsStringExt;

    let fixture = Fixture::new();
    let cases = [
        (
            None,
            std::ffi::OsString::from("not a URL"),
            None,
            "invalid_endpoint",
        ),
        (
            None,
            std::ffi::OsString::from_vec(vec![0xff]),
            None,
            "invalid_endpoint",
        ),
        (
            None,
            std::ffi::OsString::from("http://127.0.0.1:1"),
            Some("bad token"),
            "invalid_token",
        ),
        (
            Some(""),
            std::ffi::OsString::from("http://127.0.0.1:1"),
            None,
            "invalid_endpoint",
        ),
    ];
    for (flag, url, token, code) in cases {
        let mut command = fixture.command(&["list", "--json"]);
        command.env("AOE_DAEMON_URL", url);
        if let Some(flag) = flag {
            command.args(["--daemon-url", flag]);
        }
        if let Some(token) = token {
            command.env("AOE_DAEMON_TOKEN", token);
        }
        let output = command.output().unwrap();
        assert_refused(&output, code);
        assert_eq!(output.status.code(), Some(2));
        fixture.assert_not_started();
    }
}

#[tokio::test]
#[parallel]
#[cfg_attr(
    not(target_os = "macos"),
    ignore = "macOS local reads exercise shared acquisition during reuse"
)]
async fn read_reuse_does_not_require_an_unadopted_startup_profile() {
    use agent_of_empires::daemon::RuntimeHealth;
    use fs2::FileExt;

    let fixture = Fixture::new();
    std::fs::write(
        fixture.app.join("config.toml"),
        "[updates]\nupdate_check_mode = \"off\"\n[systemd]\nenabled = false\n[acp]\nauto_install_adapters = false\n",
    )
    .unwrap();
    let started = fixture.run(&["list", "--json"]);
    assert!(started.status.success(), "{started:?}");
    let client =
        agent_of_empires::daemon::local_unix_client(fixture.app.join("daemon/api.sock")).unwrap();
    let before = client.runtime_info().await.unwrap();
    assert_eq!(before.health, RuntimeHealth::Healthy);
    assert_eq!(before.profiles, ["main"]);
    let pid = std::fs::read(fixture.app.join("serve.pid")).unwrap();
    let launch = std::fs::read(fixture.app.join("serve.launch")).unwrap();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.app.join("profiles/main/.storage.lock"))
        .unwrap();
    lock.lock_exclusive().unwrap();
    std::fs::create_dir(fixture.app.join("profiles/aaa")).unwrap();
    let held = client.runtime_info().await.unwrap();
    assert_eq!(held.health, RuntimeHealth::Healthy);
    assert_eq!(held.profiles, ["main"]);
    for args in [
        &["-p", "main", "list", "--json"][..],
        &["profile", "list"],
        &["project", "list", "--scope", "global", "--json"],
    ] {
        let output = fixture.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("Started aoe daemon"));
        if args.contains(&"profile") {
            let profiles = String::from_utf8_lossy(&output.stdout);
            assert!(profiles.contains("main"), "{profiles}");
            assert!(profiles.contains("aaa"), "{profiles}");
        } else {
            let rows: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            if args.contains(&"project") {
                assert_eq!(rows, serde_json::json!([]));
            } else {
                assert_eq!(rows[0]["id"], "daemon-only-row");
            }
        }
    }
    assert_eq!(std::fs::read(fixture.app.join("serve.pid")).unwrap(), pid);
    assert_eq!(
        std::fs::read(fixture.app.join("serve.launch")).unwrap(),
        launch
    );
    let held = client.runtime_info().await.unwrap();
    assert_eq!(held.health, RuntimeHealth::Healthy);
    assert_eq!(held.profiles, ["main"]);
}
