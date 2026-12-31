//! Shared helpers for integration tests, declared from `main.rs`.

#[cfg(debug_assertions)]
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
#[cfg(debug_assertions)]
use std::time::{Duration, Instant};
use tempfile::TempDir;
#[cfg(debug_assertions)]
use tokio::process::Command;

pub mod fake_oauth;

/// Hermetic tmux socket shared by the lib and by raw `tmux` calls, and set on
/// `AOE_TMUX_SOCKET` as a side effect. aoe caches the socket once per process,
/// so the path is per-process (pid-named, never per test home) and `#[serial]`
/// callers keep the env write single-threaded.
pub fn tmux_socket() -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("aoe-integration-tmux-{}.sock", std::process::id()));
    std::env::set_var("AOE_TMUX_SOCKET", &path);
    path
}

/// Path to the Node ACP test shim used by acp_* integration tests.
pub fn shim_path() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("acp-worker")
        .join("test-shim")
        .join("shim.mjs")
}

/// `Ok(())` when the structured view shim can be spawned; otherwise a reason
/// callers print before skipping. Panics instead under `AOE_REQUIRE_TOOLS=1`.
pub fn shim_ready() -> Result<(), String> {
    let ready = shim_check();
    if let Err(reason) = &ready {
        agent_of_empires::test_require::fail_if_required(reason);
    }
    ready
}

fn shim_check() -> Result<(), String> {
    shim_node()?;
    let shim = shim_path();
    if !shim.exists() {
        return Err(format!("shim missing at {}", shim.display()));
    }
    let node_modules = shim.parent().unwrap().join("node_modules");
    if !node_modules.exists() {
        return Err(
            "shim deps not installed; run `cd acp-worker/test-shim && npm ci` first".into(),
        );
    }
    Ok(())
}

/// Resolve the runtime behind version-manager launchers before tests isolate
/// HOME: probe and spawn must use the same executable.
pub fn shim_node() -> Result<&'static Path, String> {
    static NODE: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    NODE.get_or_init(|| {
        let output = std::process::Command::new("node")
            .args(["--print", "process.execPath"])
            .output()
            .map_err(|error| format!("cannot resolve Node runtime: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "cannot resolve Node runtime: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let path = String::from_utf8(output.stdout)
            .map_err(|error| format!("invalid Node runtime path: {error}"))?;
        std::fs::canonicalize(path.trim())
            .map_err(|error| format!("cannot resolve Node executable: {error}"))
    })
    .as_ref()
    .map(PathBuf::as_path)
    .map_err(Clone::clone)
}

/// Keeps a spawned or in-process aoe off the developer's systemd user manager.
pub const SYSTEMD_OFF: &str = "[systemd]\nenabled = false\n";

/// Appends [`SYSTEMD_OFF`] to the `config.toml` in `app_dir`.
pub fn disable_systemd_scopes(app_dir: &Path) {
    use std::io::Write;
    std::fs::create_dir_all(app_dir).expect("create app dir");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(app_dir.join("config.toml"))
        .expect("open config.toml");
    writeln!(file, "\n{SYSTEMD_OFF}").expect("write config.toml");
}

/// A temp dir for a home that holds sockets.
///
/// Rooted in `/tmp` on macOS because `$TMPDIR` overflows the 104-byte `sun_path`
/// limit. Elsewhere the default root is kept, since fixtures execute files under
/// the home and `/tmp` may be noexec.
fn socket_temp_dir() -> TempDir {
    #[cfg(target_os = "macos")]
    let temp = TempDir::new_in("/tmp").unwrap();
    #[cfg(not(target_os = "macos"))]
    let temp = TempDir::new().unwrap();
    temp
}

/// Point `HOME` (and `XDG_CONFIG_HOME`) at a fresh temp dir; drop the guard to
/// restore. `set_var` is not thread-safe, so callers must be `#[serial]`.
pub fn setup_temp_home() -> TestHome {
    let temp = socket_temp_dir();
    let env = set_temp_home(temp.path());
    TestHome {
        env,
        temp: HomeDir(temp),
    }
}

/// A temp home whose PATH holds no `docker`: v002 probes it, and the real
/// daemon must never be touched. Restored on drop.
pub fn hermetic_home() -> TestHome {
    let mut home = setup_temp_home();
    let empty_bin = home.path().join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    home.env.set("PATH", empty_bin);
    home
}

/// Restore environment before the caller drops its temporary directory.
pub fn set_temp_home(path: &Path) -> EnvGuard {
    let mut env = EnvGuard::new(&["HOME", "XDG_CONFIG_HOME", "AOE_TMUX_SOCKET"]);
    let _ = tmux_socket();
    env.set("HOME", path);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    env.set("XDG_CONFIG_HOME", path.join(".config"));
    env
}

pub struct CwdGuard(PathBuf);

impl CwdGuard {
    pub fn set(path: &Path) -> Self {
        let guard = Self(std::env::current_dir().expect("original cwd"));
        std::env::set_current_dir(path).expect("test cwd");
        guard
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        std::env::set_current_dir(&self.0).expect("restore cwd");
    }
}

#[must_use]
pub struct EnvGuard {
    vars: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    #[cfg(debug_assertions)]
    pub fn from_pairs(pairs: &[(&'static str, &'static str)]) -> Self {
        let mut guard = Self::new(&[]);
        for (key, value) in pairs {
            guard.set(key, value);
        }
        guard
    }
    pub fn new(keys: &[&'static str]) -> Self {
        Self {
            vars: keys
                .iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect(),
        }
    }

    pub fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        if !self.vars.iter().any(|(saved, _)| *saved == key) {
            self.vars.push((key, std::env::var_os(key)));
        }
        std::env::set_var(key, value);
    }

    pub fn and_set(mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        self.set(key, value);
        self
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, old) in self.vars.drain(..).rev() {
            match old {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

#[must_use]
pub struct TestHome {
    pub env: EnvGuard,
    temp: HomeDir,
}

struct HomeDir(TempDir);

/// A Daemon left running would outlive the test and write to its deleted home.
impl Drop for HomeDir {
    fn drop(&mut self) {
        self.stop_daemon();
    }
}

impl HomeDir {
    fn daemon_pid_file(&self) -> PathBuf {
        self.0
            .path()
            .join(".config")
            .join(agent_of_empires::session::APP_DIR_NAME_XDG)
            .join("serve.pid")
    }

    fn stop_daemon(&self) {
        if self.daemon_pid_file().exists() {
            let _ = std::process::Command::new(env!("CARGO_BIN_EXE_aoe"))
                .args(["serve", "--stop"])
                .env("HOME", self.0.path())
                .env("XDG_CONFIG_HOME", self.0.path().join(".config"))
                .output();
        }
    }
}

impl TestHome {
    pub fn path(&self) -> &Path {
        self.temp.0.path()
    }

    /// The pid file of a Daemon that a CLI write started here.
    pub fn daemon_pid_file(&self) -> PathBuf {
        self.temp.daemon_pid_file()
    }

    pub fn stop_daemon(&self) {
        self.temp.stop_daemon();
    }
}

/// A live `aoe __acp-runner` whose agent is the Node ACP shim: the real runner
/// rather than a mock, since the daemon speaks the typed control protocol.
///
/// Returns the `--socket` path, from which `AcpClient::attach` derives the
/// control sibling, and a guard holding the runner and its temp dir open.
#[cfg(debug_assertions)]
pub async fn spawn_runner_with_shim(
    session_id: &str,
    env: &[(&str, String)],
) -> (PathBuf, RunnerGuard) {
    let shim = [
        shim_node().expect("shim prerequisite").to_str().unwrap(),
        shim_path().to_str().unwrap(),
    ]
    .map(String::from);
    spawn_runner(session_id, env, &shim).await
}

/// As [`spawn_runner_with_shim`], with `agent_argv` as everything after `--`.
#[cfg(debug_assertions)]
pub async fn spawn_runner(
    session_id: &str,
    env: &[(&str, String)],
    agent_argv: &[String],
) -> (PathBuf, RunnerGuard) {
    let (socket, guard, _) = spawn_runner_with(session_id, &[], env, agent_argv).await;
    (socket, guard)
}

/// As [`spawn_runner`], with `runner_args` added before `--` (for example `--proxy`), the
/// socket in the app directory under the returned guard's home, as the Supervisor looks
/// it up, and the native session id the runner established.
#[cfg(debug_assertions)]
pub async fn spawn_runner_with(
    session_id: &str,
    runner_args: &[&str],
    env: &[(&str, String)],
    agent_argv: &[String],
) -> (PathBuf, RunnerGuard, String) {
    let temp = socket_temp_dir();
    let home = temp.path().join("home");

    // The daemon verifies the id the runner announces, so `session_id` must
    // match what the caller later attaches with.
    let workers = if cfg!(any(target_os = "linux", target_os = "macos")) {
        home.join("agent-of-empires-dev")
    } else {
        home.join(".agent-of-empires-dev")
    }
    .join("acp-workers");
    std::fs::create_dir_all(&workers).unwrap();
    let socket_path = workers.join(format!("{session_id}.sock"));
    let control = workers.join(format!("{session_id}.control.sock"));

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aoe"));
    cmd.args([
        "__acp-runner",
        "--socket",
        socket_path.to_str().unwrap(),
        "--session-id",
        session_id,
        "--agent-name",
        "shim",
        "--cwd",
        home.to_str().unwrap(),
    ])
    .args(runner_args)
    .arg("--")
    .args(agent_argv)
    .env("HOME", &home)
    .env("XDG_CONFIG_HOME", &home)
    .kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }
    // Preseeded sessions need one initial load before testing a later attach.
    if env.iter().any(|(key, _)| *key == "SHIM_PRESEED_SESSION_ID") {
        cmd.env("SHIM_LOAD_SESSION", "1");
    }
    let mut child = cmd.spawn().expect("spawn acp runner");

    // Resume attaches to an established runner, not merely a preseeded agent.
    // Prime the runner cache exactly as the original daemon would have done.
    let preseed = env
        .iter()
        .find(|(key, _)| *key == "SHIM_PRESEED_SESSION_ID");
    let (method, request) = match preseed {
        Some((_, id)) => (
            "session/load",
            serde_json::json!({"sessionId": id, "cwd": home, "mcpServers": []}),
        ),
        None => (
            "session/new",
            serde_json::json!({"cwd": home, "mcpServers": []}),
        ),
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let exited = || {
        child
            .try_wait()
            .ok()
            .flatten()
            .map(|status| status.to_string())
    };
    let native = match bootstrap_runner(&control, deadline, exited, method, request).await {
        Ok(native) => native,
        Err(error) => panic!("runner {session_id} didn't start: {error}"),
    };

    (
        socket_path,
        RunnerGuard {
            _child: child,
            _temp: temp,
            home,
        },
        native,
    )
}

/// Connects to a runner's control socket and takes the connection through
/// SessionReady, all before `deadline`. `exited` returns the runner's exit
/// status once it has exited; it is checked before every connect attempt.
#[cfg(debug_assertions)]
async fn bootstrap_runner(
    control: &Path,
    deadline: tokio::time::Instant,
    mut exited: impl FnMut() -> Option<String>,
    method: &str,
    request: serde_json::Value,
) -> Result<String, String> {
    use agent_of_empires::acp::control_protocol::{self, ControlBody};
    use std::io::ErrorKind;

    let mut last_error = None;
    let mut stream = loop {
        if let Some(status) = exited() {
            return Err(format!(
                "the runner exited ({status}) before accepting a control connection; last connect error: {last_error:?}"
            ));
        }
        match tokio::net::UnixStream::connect(control).await {
            Ok(stream) => break stream,
            // Not bound yet, or bound but not listening yet.
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
            {
                last_error = Some(error)
            }
            Err(error) => return Err(format!("connecting to {}: {error}", control.display())),
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out connecting to {}; last connect error: {last_error:?}",
                control.display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    let stream = &mut stream;
    expect_frame(stream, deadline, &mut exited, "Hello", false, |frame| {
        matches!(frame, ControlBody::Hello { .. })
    })
    .await?;
    send_frame(
        stream,
        deadline,
        "Attach",
        ControlBody::Attach {
            control_protocol_version: control_protocol::CONTROL_PROTOCOL_VERSION,
        },
    )
    .await?;
    send_frame(
        stream,
        deadline,
        "Initialize",
        ControlBody::Initialize {
            request: serde_json::json!({"protocolVersion": 1}),
        },
    )
    .await?;
    expect_frame(
        stream,
        deadline,
        &mut exited,
        "Initialized",
        true,
        |frame| matches!(frame, ControlBody::Initialized { .. }),
    )
    .await?;
    send_frame(
        stream,
        deadline,
        "EstablishSession",
        ControlBody::EstablishSession {
            method: method.into(),
            request,
        },
    )
    .await?;
    expect_frame(
        stream,
        deadline,
        &mut exited,
        "SessionReady",
        true,
        |frame| matches!(frame, ControlBody::SessionReady { .. }),
    )
    .await
    .map(|frame| match frame {
        ControlBody::SessionReady { acp_session_id, .. } => acp_session_id,
        _ => unreachable!("expect_frame returns the wanted frame"),
    })
}

#[cfg(debug_assertions)]
async fn send_frame(
    stream: &mut tokio::net::UnixStream,
    deadline: tokio::time::Instant,
    stage: &str,
    body: agent_of_empires::acp::control_protocol::ControlBody,
) -> Result<(), String> {
    let write = agent_of_empires::acp::control_protocol::write_frame(stream, &body);
    match tokio::time::timeout_at(deadline, write).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!("sending {stage}: {error:#}")),
        Err(_) => Err(format!("timed out sending {stage}")),
    }
}

/// Reads frames until `wanted` matches, skipping notifications if `skip_notify`.
#[cfg(debug_assertions)]
async fn expect_frame(
    stream: &mut tokio::net::UnixStream,
    deadline: tokio::time::Instant,
    exited: &mut impl FnMut() -> Option<String>,
    stage: &str,
    skip_notify: bool,
    wanted: impl Fn(&agent_of_empires::acp::control_protocol::ControlBody) -> bool,
) -> Result<agent_of_empires::acp::control_protocol::ControlBody, String> {
    use agent_of_empires::acp::control_protocol::{self, ControlBody};
    loop {
        let read = control_protocol::read_frame(stream);
        let frame = match tokio::time::timeout_at(deadline, read).await {
            Err(_) => return Err(format!("timed out waiting for {stage}")),
            Ok(Err(error)) => format!("{error:#}"),
            Ok(Ok(Some(frame))) if wanted(&frame) => return Ok(frame),
            Ok(Ok(Some(ControlBody::Notify { .. }))) if skip_notify => continue,
            Ok(Ok(frame)) => format!("{frame:?}"),
        };
        let runner = exited().unwrap_or_else(|| "still running".into());
        return Err(format!("expected {stage}, got {frame} (runner: {runner})"));
    }
}

#[cfg(debug_assertions)]
/// Dropping this kills the runner, which takes the shim with it.
pub struct RunnerGuard {
    _child: tokio::process::Child,
    _temp: tempfile::TempDir,
    pub home: PathBuf,
}

#[cfg(debug_assertions)]
/// Bind ephemeral, drop, return the port. The TOCTOU window before the caller
/// binds is acceptable under `#[serial]`.
pub fn pick_free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    l.local_addr().expect("local_addr").port()
}

#[cfg(debug_assertions)]
/// Poll-connect `127.0.0.1:port` until it succeeds or `deadline` elapses.
pub fn wait_for_port(port: u16, deadline: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < deadline {
        if TcpStream::connect_timeout(
            &format!("127.0.0.1:{}", port).parse().unwrap(),
            Duration::from_millis(200),
        )
        .is_ok()
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}
