//! Core e2e test harness built on tmux.
//!
//! `TuiTestHarness` launches `aoe` in a detached tmux session with an isolated
//! `$HOME`, sends keystrokes, captures screen output, and polls for expected
//! text. It also provides `run_cli` for exercising CLI subcommands as plain
//! subprocesses (no tmux).
//!
//! ## Recording
//!
//! Set `RECORD_E2E=1` to record each TUI test as an asciinema `.cast` file and
//! convert it to a GIF via `agg`. Recordings are saved to
//! `target/e2e-media/`. Both `asciinema` and `agg` must be on `$PATH`.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

/// The profile every harness session lives in.
pub const PROFILE: &str = "default";

/// Keeps tests off the developer's user manager; `systemd_scope.rs` opts back
/// in with its own slice.
pub const SYSTEMD_OFF: &str = "[systemd]\nenabled = false\n";

// ---------------------------------------------------------------------------
// App dir name (mirrors `agent_of_empires::session::APP_DIR_NAME_*`).
// Debug builds use the `-dev` suffix; tests run in debug, so this resolves
// to `agent-of-empires-dev` for the binary under test.
// ---------------------------------------------------------------------------

/// Return the app dir under the given test home, matching `get_app_dir_path`.
pub fn app_dir_in(home: &Path) -> PathBuf {
    if cfg!(any(target_os = "linux", target_os = "macos")) {
        home.join(".config")
            .join(agent_of_empires::session::APP_DIR_NAME_XDG)
    } else {
        home.join(agent_of_empires::session::APP_DIR_NAME_OTHER)
    }
}

// ---------------------------------------------------------------------------
// HOME isolation guard
// ---------------------------------------------------------------------------

/// RAII guard: points `HOME`/`XDG_CONFIG_HOME` at the harness's tempdir
/// for the test process and restores the prior values on `Drop`.
/// Without the restore, a later test could inherit this test's
/// (by-then-dropped) tempdir path.
///
/// Callers MUST be `#[serial]` (default key). Most of this binary is
/// `#[parallel]`, and `serial_test` guarantees a default-key `#[serial]` test
/// never overlaps a default-key `#[parallel]` one, which is what keeps the
/// process-global env mutation below from racing a concurrent reader. Marking a
/// `HomeGuard` caller `#[parallel]`, or moving it to a named `#[serial(key)]`
/// group, breaks that guarantee and reintroduces the data race.
///
/// Tests that only need an isolated `$HOME` for *subprocesses* do not need this
/// guard at all: `TuiTestHarness` passes `HOME`, `XDG_CONFIG_HOME`, and
/// `AOE_TMUX_SOCKET` explicitly on every `Command` it spawns. The guard is only
/// for tests that call library code reading those vars in-process.
#[must_use = "HomeGuard restores env vars on Drop; bind it, don't discard it, or isolation ends immediately"]
pub struct HomeGuard {
    prev_home: Option<std::ffi::OsString>,
    prev_xdg: Option<std::ffi::OsString>,
}

impl HomeGuard {
    /// Snapshots the current `HOME`/`XDG_CONFIG_HOME` before overriding them,
    /// so `Drop` can restore the caller's real environment.
    pub fn new(home: &Path) -> Self {
        let prev_home = std::env::var_os("HOME");
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        // SAFETY: callers are default-key #[serial], so no concurrent env reader exists.
        unsafe { std::env::set_var("HOME", home) };
        unsafe { std::env::set_var("XDG_CONFIG_HOME", home.join(".config")) };
        Self {
            prev_home,
            prev_xdg,
        }
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        /// Restores `key` to its prior value, or removes it if it was
        /// previously unset.
        fn restore_or_remove(key: &str, prev: Option<std::ffi::OsString>) {
            // SAFETY: same invariant as HomeGuard::new.
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
        restore_or_remove("HOME", self.prev_home.take());
        restore_or_remove("XDG_CONFIG_HOME", self.prev_xdg.take());
    }
}

// ---------------------------------------------------------------------------
// tmux availability guard
// ---------------------------------------------------------------------------

pub fn tmux_available() -> bool {
    Command::new("tmux")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Skip the calling test if tmux is not installed.
macro_rules! require_tmux {
    () => {
        if !$crate::harness::tmux_available() {
            agent_of_empires::test_require::skip_or_fail("tmux not available");
            return;
        }
    };
}
pub(crate) use require_tmux;

/// Resolve Node before the daemon drops host launcher state. PATH shims such as
/// Volta can recurse when invoked inside the worker's filtered environment.
fn node_executable() -> Option<PathBuf> {
    let output = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = PathBuf::from(String::from_utf8(output.stdout).ok()?.trim());
    path.is_file().then_some(path)
}

pub fn node_available() -> bool {
    node_executable().is_some()
}

/// Skip the calling test if Node.js is not installed. Acp e2e tests
/// drive the shared `web/tests/helpers/fakeAcpAgent.mjs` fake agent, which
/// is a Node script; without Node the worker can't speak ACP.
macro_rules! require_node {
    () => {
        if !$crate::harness::node_available() {
            agent_of_empires::test_require::skip_or_fail("node not available");
            return;
        }
    };
}
pub(crate) use require_node;

/// The fake OpenCode store server is a small Python program, so the tests that
/// need one skip where Python is absent rather than failing.
pub fn python_available() -> bool {
    which::which("python3").is_ok()
}

macro_rules! require_python3 {
    () => {
        if !$crate::harness::python_available() {
            agent_of_empires::test_require::skip_or_fail("python3 not available");
            return;
        }
    };
}
pub(crate) use require_python3;

/// Ephemeral port not yet issued to another test in this process. The
/// bind-then-drop TOCTOU window remains for unrelated processes.
pub fn pick_free_port() -> u16 {
    let issued = issued_ports();

    for _ in 0..64 {
        let port = {
            let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
            l.local_addr().expect("local_addr").port()
        };
        if issued.lock().expect("issued ports mutex").insert(port) {
            return port;
        }
    }
    panic!("could not find an unissued ephemeral port after 64 attempts");
}

/// Binds a port accepted by `serve.last_port` and keeps it reserved in this process.
pub fn bind_saved_port(host: Ipv4Addr) -> TcpListener {
    const MIN_PORT: u16 = 49152;
    let mut issued = issued_ports().lock().expect("issued ports mutex");

    for port in MIN_PORT..=u16::MAX {
        if issued.contains(&port) {
            continue;
        }
        if let Ok(listener) = TcpListener::bind((host, port)) {
            issued.insert(port);
            return listener;
        }
    }
    panic!("could not bind an unissued saved port on {host}");
}

fn issued_ports() -> &'static Mutex<HashSet<u16>> {
    static ISSUED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    ISSUED.get_or_init(Mutex::default)
}

/// True while `pid` runs. An exited process waiting to be reaped counts as gone, since a
/// container's PID 1 may never reap it.
#[cfg(target_os = "linux")]
pub fn pid_alive(pid: i32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    stat.rsplit_once(") ")
        .and_then(|(_, fields)| fields.split_ascii_whitespace().next())
        .is_some_and(|state| !matches!(state, "Z" | "X"))
}

#[cfg(not(target_os = "linux"))]
pub fn pid_alive(pid: i32) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
}

/// Poll until the daemon accepts a TCP connection on `port`. The parent
/// `aoe serve` returns as soon as it has spawned the child, so a
/// successful exit doesn't prove the child bound the port; this is the
/// real signal that the daemon is up.
pub fn wait_for_port(port: u16, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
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

/// Retry `Err` until `Ok`; at the deadline, panic with the last error.
/// Probe panics abort polling immediately.
pub fn wait_until<T>(
    timeout: Duration,
    interval: Duration,
    mut probe: impl FnMut() -> Result<T, String>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        let last = match probe() {
            Ok(value) => return value,
            Err(last) => last,
        };
        if Instant::now() >= deadline {
            panic!("timed out after {timeout:?}: {last}");
        }
        std::thread::sleep(interval);
    }
}

pub fn write_executable(path: &Path, content: &str) {
    std::fs::write(path, content).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("chmod {}: {e}", path.display()));
    }
}

/// Strip inherited OMP and Pi store routing from every spawned process and
/// give the panes a login shell that keeps `path_bin` first on `PATH`, so a
/// fake `omp` there runs against the harness home rather than the caller's store.
pub fn install_path_preserving_test_shell(h: &mut TuiTestHarness, path_bin: &Path) {
    for key in [
        "NODE_ENV",
        "OMP_PROFILE",
        "PI_PROFILE",
        "PI_CODING_AGENT_DIR",
        "PI_CODING_AGENT_SESSION_DIR",
        "PI_CONFIG_DIR",
        "OMP_CODING_AGENT_DIR",
        "OMP_CODING_AGENT_SESSION_DIR",
        "OMP_CONFIG_DIR",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "AOE_INSTANCE_ID",
    ] {
        h.remove_env(key);
    }
    let shell = h.home_path().join("omp-test-shell");
    write_executable(
        &shell,
        &format!(
            "#!/bin/sh\n[ \"${{1-}}\" = -l ] && shift\nexport PATH={}:\"$PATH\"\nexec /bin/sh \"$@\"\n",
            shell_words::quote(path_bin.to_str().expect("UTF-8 OMP test PATH"))
        ),
    );
    h.set_env("SHELL", shell.to_str().expect("UTF-8 OMP test shell"));
}

/// Create a git repo with one empty commit on `main`, isolated from user git config.
pub fn init_git_repo(path: &Path) {
    std::fs::create_dir_all(path).expect("create repo dir");
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["commit", "--allow-empty", "-q", "-m", "init"],
    ] {
        let output = Command::new("git")
            .args(args)
            .current_dir(path)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@test.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@test.com")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

pub fn session_by_title<'a>(sessions: &'a Value, title: &str) -> &'a Value {
    sessions
        .as_array()
        .and_then(|arr| arr.iter().find(|s| s["title"].as_str() == Some(title)))
        .unwrap_or_else(|| panic!("no session titled '{title}' in sessions.json"))
}

pub fn agent_session_id_of(sessions: &Value, instance_id: &str) -> Option<String> {
    sessions
        .as_array()?
        .iter()
        .find(|r| r["id"].as_str() == Some(instance_id))?
        .get("agent_session_id")?
        .as_str()
        .map(str::to_owned)
}

/// Parse the `ID: <id>` line `aoe add` prints on success.
pub fn parse_session_id(add_stdout: &str) -> String {
    add_stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("ID:"))
        .map(|rest| rest.trim().to_string())
        .unwrap_or_else(|| panic!("could not find session ID in `aoe add` output:\n{add_stdout}"))
}

// ---------------------------------------------------------------------------
// Recording helpers
// ---------------------------------------------------------------------------

fn recording_enabled() -> bool {
    std::env::var("RECORD_E2E").is_ok_and(|v| v == "1" || v == "true")
}

fn asciinema_available() -> bool {
    Command::new("asciinema")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn agg_available() -> bool {
    Command::new("agg")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn recordings_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/e2e-media");
    std::fs::create_dir_all(&dir).expect("create recordings dir");
    dir
}

fn convert_cast_to_gif(cast_path: &Path) {
    if !agg_available() {
        eprintln!(
            "agg not found -- skipping GIF conversion for {}",
            cast_path.display()
        );
        return;
    }

    let gif_path = cast_path.with_extension("gif");
    let status = Command::new("agg")
        .args(["--font-size", "14"])
        .arg(cast_path)
        .arg(&gif_path)
        .status();

    match status {
        Ok(s) if s.success() => {
            eprintln!("Recorded GIF: {}", gif_path.display());
        }
        Ok(s) => {
            eprintln!("agg exited with {}, GIF not created", s);
        }
        Err(e) => {
            eprintln!("agg failed: {}", e);
        }
    }
}

// ---------------------------------------------------------------------------
// TuiTestHarness
// ---------------------------------------------------------------------------

pub struct TuiTestHarness {
    session_name: String,
    test_name: String,
    home_dir: TempDir,
    _stub_dir: TempDir,
    binary_path: PathBuf,
    stub_path: PathBuf,
    socket_path: PathBuf,
    spawned: bool,
    input_barrier: bool,
    render_log_offset: std::cell::Cell<u64>,
    recording: bool,
    cast_path: Option<PathBuf>,
    /// Exported on every spawned process (tmux session and `run_cli`).
    extra_env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    extra_env_remove: Vec<String>,
    /// Prepended to PATH ahead of the stub dir.
    extra_path_dirs: Vec<PathBuf>,
    /// Replace the inherited system PATH with `<home>/sys-bin`.
    isolate_host_path: bool,
    /// Stop structured view workers and attempt daemon shutdown during teardown.
    stop_daemon_on_drop: bool,
    /// When true, `install_acp_shim` bakes `FAKE_ACP_FORK_FAIL=1` into the shim
    /// so the fake agent rejects `session/fork`. Baked into the shim (not the
    /// daemon env) because the daemon `env_clear`s and allowlists env before
    /// spawning the worker, so a `set_env` knob would never reach the fake.
    acp_fork_fail: bool,
}

/// Raw ESC is a prefix byte: read together with the F12 fence, crossterm
/// decodes `ESC ESC [24~` as Esc plus literal `[24~` and the fence is lost.
/// The CSI-u encoding is self-delimiting and decodes to the same Esc press.
const ESCAPE_CSI_U: &[&str] = &["1b", "5b", "32", "37", "75"];

#[allow(dead_code)]
impl TuiTestHarness {
    /// Create a new harness with an isolated `$HOME`, a `fake-agent` PATH stub,
    /// and `fake-agent` as the default tool.
    pub fn new(test_name: &str) -> Self {
        let home_dir = TempDir::new().expect("failed to create temp home");
        Self::with_home(test_name, home_dir)
    }

    /// Like [`new`](Self::new) but roots the isolated `$HOME` under `/tmp`.
    /// Acp workers bind a unix socket at
    /// `$HOME/.agent-of-empires-dev/acp-workers/<id>.sock`; a deep
    /// tempdir (macOS `/var/folders/...` is ~95 chars) blows past the
    /// 104-byte `sun_path` limit on Darwin, so the runner's
    /// `UnixListener::bind` fails. `/tmp` keeps the path short.
    #[cfg(unix)]
    pub fn new_in_tmp(test_name: &str) -> Self {
        let home_dir = TempDir::new_in("/tmp").expect("failed to create temp home under /tmp");
        Self::with_home(test_name, home_dir)
    }

    fn with_home(test_name: &str, home_dir: TempDir) -> Self {
        let stub_dir = TempDir::new().expect("failed to create stub dir");

        // Unique session name to avoid collisions.
        let session_name = format!("aoe_e2e_{}_{}", test_name, std::process::id());

        // Path to unique tmux socket for this test.
        let socket_path = home_dir.path().join("tmux.sock");

        // Create a `fake-agent` script so `which` succeeds.
        let stub_path = stub_dir.path().to_path_buf();
        let stub = stub_path.join("fake-agent");
        std::fs::write(&stub, "#!/bin/sh\nexit 0\n").expect("write agent stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))
                .expect("chmod agent stub");
        }

        // Pre-seed config.toml to skip the welcome dialog and update checks.
        // `has_responded_to_telemetry` is set so the one-time telemetry consent
        // popup (gated on that flag alone in `App::new`) never renders over the
        // TUI and swallows input in the general e2e tests; the telemetry consent
        // surfaces are covered directly by their own unit and integration tests.
        // On Linux and macOS the app uses $XDG_CONFIG_HOME/agent-of-empires[-dev]/
        // (set below); other platforms use $HOME/.agent-of-empires[-dev]/. The
        // `-dev` suffix kicks in on debug builds, which is what `cargo test`
        // produces.
        let config_dir = app_dir_in(home_dir.path());
        std::fs::create_dir_all(&config_dir).expect("create config dir");
        let config_content = format!(
            r#"[updates]
update_check_mode = "off"

[session]
default_tool = "fake-agent"

[acp]
structured_view = "off"

{SYSTEMD_OFF}
[app_state]
has_seen_welcome = true
has_responded_to_telemetry = true
has_acknowledged_agent_hooks = true
last_seen_version = "{}"
"#,
            env!("CARGO_PKG_VERSION")
        );
        std::fs::write(config_dir.join("config.toml"), config_content).expect("write config.toml");

        // Create default profile directory.
        std::fs::create_dir_all(config_dir.join("profiles").join("default"))
            .expect("create default profile dir");

        let binary_path = PathBuf::from(env!("CARGO_BIN_EXE_aoe"));

        let recording = recording_enabled() && asciinema_available();
        if recording_enabled() && !asciinema_available() {
            eprintln!("RECORD_E2E is set but asciinema is not installed -- recording disabled");
        }

        let tmux_socket_env = socket_path.display().to_string();

        Self {
            session_name,
            test_name: test_name.to_string(),
            home_dir,
            _stub_dir: stub_dir,
            binary_path,
            stub_path,
            socket_path,
            spawned: false,
            input_barrier: false,
            render_log_offset: std::cell::Cell::new(0),
            recording,
            cast_path: None,
            // aoe addresses tmux via `-S <socket>`, so pin it to the harness socket.
            extra_env: vec![
                ("AOE_TMUX_SOCKET".into(), tmux_socket_env.into()),
                // Discard port: tests that opt in to telemetry must never reach production.
                (
                    "AOE_TELEMETRY_ENDPOINT".into(),
                    "http://127.0.0.1:9/ingest".into(),
                ),
                (
                    "XDG_RUNTIME_DIR".into(),
                    config_dir.join("runtime").into_os_string(),
                ),
                (
                    "DBUS_SESSION_BUS_ADDRESS".into(),
                    "unix:path=/dev/null".into(),
                ),
            ],
            extra_env_remove: Vec::new(),
            extra_path_dirs: Vec::new(),
            isolate_host_path: false,
            stop_daemon_on_drop: false,
            acp_fork_fail: false,
        }
    }

    /// Build the PATH with `extra_path_dirs` first, then the stub directory,
    /// so installed shims shadow the exit-0 stubs.
    fn env_path(&self) -> String {
        let system_path = if self.isolate_host_path {
            self.home_path().join("sys-bin").display().to_string()
        } else {
            std::env::var("PATH").unwrap_or_default()
        };
        let mut parts: Vec<String> = self
            .extra_path_dirs
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        parts.push(self.stub_path.display().to_string());
        parts.push(system_path);
        parts.join(":")
    }

    /// Hide host-installed agent CLIs: the system PATH shrinks to symlinks for
    /// the tools aoe needs, and `$SHELL` probes run without a login profile, so
    /// tool auto-selection only sees the fake agent.
    /// Returns false, leaving the PATH untouched, when a needed tool is missing.
    pub fn isolate_host_path(&mut self) -> bool {
        let system_path = std::env::var_os("PATH").unwrap_or_default();
        let mut tools = Vec::new();
        for tool in ["tmux", "git", "sh", "which"] {
            let Some(real) = std::env::split_paths(&system_path)
                .map(|dir| dir.join(tool))
                .find(|candidate| candidate.is_file())
            else {
                return false;
            };
            tools.push((tool, real));
        }
        let bin = self.home_path().join("sys-bin");
        std::fs::create_dir_all(&bin).expect("create sys-bin");
        for (tool, real) in tools {
            std::os::unix::fs::symlink(real, bin.join(tool)).expect("symlink system tool");
        }
        let shell = self.home_path().join("isolated-shell");
        write_executable(
            &shell,
            "#!/bin/sh\n[ \"${1-}\" = -lc ] && { shift; exec /bin/sh -c \"$@\"; }\nexec /bin/sh \"$@\"\n",
        );
        self.set_env("SHELL", shell.to_str().expect("UTF-8 isolated shell path"));
        self.isolate_host_path = true;
        true
    }

    /// Tear the TUI's own tmux session down so a test can `spawn_tui` again and assert on
    /// what a fresh start reads from disk.
    pub fn kill_tui(&mut self) {
        // Killing the last session makes tmux exit asynchronously, and a
        // `new-session` that connects to the exiting server fails.
        self.tmux_ok(&["set-option", "-s", "exit-empty", "off"], "keep server");
        let name = self.session_name.clone();
        self.tmux_kill_session(&name);
        self.spawned = false;
    }

    /// Export an extra env var on every spawned process (tmux + `run_cli`).
    pub fn set_env(
        &mut self,
        key: impl AsRef<std::ffi::OsStr>,
        value: impl AsRef<std::ffi::OsStr>,
    ) {
        let key = key.as_ref();
        self.extra_env_remove
            .retain(|removed| std::ffi::OsStr::new(removed) != key);
        self.extra_env
            .push((key.to_owned(), value.as_ref().to_owned()));
    }

    pub fn remove_env(&mut self, key: &str) {
        self.extra_env
            .retain(|(existing, _)| existing.as_os_str() != std::ffi::OsStr::new(key));
        if !self.extra_env_remove.iter().any(|removed| removed == key) {
            self.extra_env_remove.push(key.to_string());
        }
    }

    /// Prepend `dir` to the PATH of every spawned process so a
    /// test-specific fixture binary shadows anything on the system.
    pub fn add_path_dir(&mut self, dir: &Path) {
        self.extra_path_dirs.push(dir.to_path_buf());
    }

    /// Make the fake ACP agent reject `session/fork` (for fork-failure tests).
    /// Must be called BEFORE `install_acp_shim` so the knob is baked into the
    /// shim: the daemon strips arbitrary env before spawning the worker, so a
    /// `set_env` knob would never reach the fake.
    pub fn set_acp_fork_fail(&mut self) {
        self.acp_fork_fail = true;
    }

    /// Install the shared Node fake-ACP agent as the `fake-agent`, `claude`,
    /// `claude-agent-acp`, and `aoe-agent` commands on PATH, and as the prebuilt adapters. The structured view
    /// supervisor resolves a tool key to its ACP command via `AgentRegistry`
    /// (`fake-agent` falls back to `claude-agent-acp`), so every name must
    /// point at the fake. `FAKE_ACP_SCRIPT` / `FAKE_ACP_DEBUG_LOG` are baked into the
    /// shim (the daemon -> runner -> node spawn chain does not reliably
    /// propagate process env). Also sets the runner-socket timeout high
    /// so a contended CI box doesn't trip the spawn deadline.
    /// The generated shim embeds Node's real executable because the isolated
    /// home cannot initialize user-scoped version-manager shims.
    pub fn install_acp_shim(&mut self, fake_acp_script: &Path) {
        self.install_acp_shim_inner(fake_acp_script, None);
    }

    /// Install the shared fake ACP agent and record the environment every
    /// adapter invocation starts with, one file per pid under `capture_dir`.
    /// The capture happens inside the adapter shim, after daemon-side env
    /// filtering and the detached-runner handoff, so it proves what reaches a
    /// real structured worker rather than inspecting a half-built `Command`.
    /// Per-pid files (not one shared path) keep any additional shim
    /// invocation from overwriting the worker's capture.
    pub fn install_acp_shim_capturing_env(&mut self, fake_acp_script: &Path, capture_dir: &Path) {
        self.install_acp_shim_inner(fake_acp_script, Some(capture_dir));
    }

    fn install_acp_shim_inner(&mut self, fake_acp_script: &Path, capture_dir: Option<&Path>) {
        let bin = self.home_dir.path().join("acp-bin");
        std::fs::create_dir_all(&bin).expect("create acp-bin dir");
        let fake_agent =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/tests/helpers/fakeAcpAgent.mjs");
        assert!(
            fake_agent.exists(),
            "fake ACP agent not found at {}",
            fake_agent.display()
        );
        let debug_log = app_dir_in(self.home_dir.path()).join("fake-acp.log");
        let node = node_executable().expect("resolve Node.js executable");
        // Bake the fork-fail knob into the shim (not the daemon env) so it
        // survives the daemon's env_clear + allowlist when spawning the worker.
        let fork_fail_line = if self.acp_fork_fail {
            "export FAKE_ACP_FORK_FAIL=\"1\"\n"
        } else {
            ""
        };
        let capture_line = capture_dir
            .map(|dir| {
                let dir = dir.display();
                format!("mkdir -p \"{dir}\"\nenv | sort > \"{dir}/$$\"\n")
            })
            .unwrap_or_default();
        let script = format!(
            "#!/bin/sh\nexport FAKE_ACP_SCRIPT=\"{}\"\nexport FAKE_ACP_DEBUG_LOG=\"{}\"\n{}{}exec \"{}\" \"{}\" \"$@\"\n",
            fake_acp_script.display(),
            debug_log.display(),
            fork_fail_line,
            capture_line,
            node.display(),
            fake_agent.display(),
        );
        for name in ["fake-agent", "claude", "claude-agent-acp", "aoe-agent"] {
            let path = bin.join(name);
            std::fs::write(&path, &script).expect("write acp shim");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod acp shim");
            }
        }
        // aoe runs pinned adapters only from its own install or a prebuilt dir.
        self.set_env("AOE_ACP_ADAPTERS_DIR", bin.as_os_str());
        self.extra_path_dirs.push(bin);
        self.set_env("FAKE_ACP_DEBUG_LOG", debug_log.as_os_str());
        self.set_env("AOE_ACP_RUNNER_SOCKET_TIMEOUT_MS", "60000");
    }

    /// Install a no-op executable named `name` on the CLI PATH so a
    /// presence check (`which` / PATH scan) finds it. Used to stand in for
    /// an agent wrapper binary (e.g. an `agent_command_override` target)
    /// without installing the real tool. Returns the dir prepended to PATH.
    pub fn install_path_command(&mut self, name: &str) -> PathBuf {
        let bin = self.home_dir.path().join("path-bin");
        std::fs::create_dir_all(&bin).expect("create path-bin dir");
        let path = bin.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write path command");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod path command");
        }
        if agent_of_empires::acp::adapters::is_bundled(name) {
            self.set_env("AOE_ACP_ADAPTERS_DIR", bin.as_os_str());
        }
        self.extra_path_dirs.push(bin.clone());
        bin
    }

    /// Install a no-op `claude` and make it the default tool. For tests that
    /// need an agent allowed in worktrees or sandboxes, which the host-only
    /// `fake-agent` refuses.
    pub fn use_claude_agent(&mut self) {
        self.install_path_command("claude");
        self.append_config("[session]\ndefault_tool = \"claude\"");
    }

    /// Install a PATH stub that records the argv it was invoked with to
    /// `<home>/<name>.argv`, then exits 0. Returns that record path. Unlike
    /// `install_path_command`, this lets a test assert the command a launch
    /// actually executed, which is the only observable point now that launches
    /// run through an ephemeral env-file wrapper that keeps the command out of
    /// tmux's `pane_start_command` argv.
    pub fn install_recording_path_command(&mut self, name: &str) -> PathBuf {
        let bin = self.home_dir.path().join("path-bin");
        std::fs::create_dir_all(&bin).expect("create path-bin dir");
        let record = self.home_dir.path().join(format!("{name}.argv"));
        let path = bin.join(name);
        // Embed the absolute record path directly: the stub runs inside the
        // tmux pane, which does not inherit arbitrary harness env (tmux freezes
        // the server env), so an env var would not reach it. Tempdir paths carry
        // no shell metacharacters, so double-quoting is sufficient.
        let record_str = record.to_string_lossy();
        assert!(
            !record_str.contains(['"', '$', '`', '\\']),
            "record path has shell metacharacters: {record_str}"
        );
        std::fs::write(
            &path,
            format!("#!/bin/sh\nprintf '%s ' \"$0\" \"$@\" > \"{record_str}\"\nexit 0\n"),
        )
        .expect("write recording path command");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .expect("chmod path command");
        }
        self.extra_path_dirs.push(bin);
        record
    }

    /// Make `Drop` tear down structured view workers and the serve daemon.
    pub fn stop_daemon_on_drop(&mut self) {
        self.stop_daemon_on_drop = true;
    }

    /// Start `aoe serve --no-auth` in the background on a free port and wait for it to bind.
    pub fn start_daemon(&self) -> u16 {
        self.start_daemon_with(&["--no-auth", "--behind-proxy", "--allowed-host", "127.0.0.1"])
    }

    /// `start_daemon` with different auth or proxy flags.
    pub fn start_daemon_with(&self, args: &[&str]) -> u16 {
        let port = pick_free_port();
        let port_s = port.to_string();
        self.run_cli_ok(&[&["serve", "--port", &port_s], args].concat());
        assert!(
            wait_for_port(port, Duration::from_secs(10)),
            "daemon never bound port {port}"
        );
        port
    }

    /// Run `aoe add <args>`, assert success, and return the new session id.
    pub fn add_session(&self, args: &[&str]) -> String {
        parse_session_id(&self.run_cli_ok(&[&["add"], args].concat()))
    }

    /// Start a daemon and add a `fake-agent --structured-view` session titled
    /// `title` over a fresh git project; returns the daemon port and session id.
    pub fn start_structured_session(&self, title: &str) -> (u16, String) {
        let project = self.project_path();
        init_git_repo(&project);
        let port = self.start_daemon();
        let id = self.add_session(&[
            project.to_str().unwrap(),
            "-t",
            title,
            "-c",
            "fake-agent",
            "--structured-view",
        ]);
        (port, id)
    }

    /// Retry `aoe acp prompt` until accepted; the prompt fails while the
    /// worker is still spawning or handshaking.
    pub fn prompt_until_accepted(&self, session_id: &str, text: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let out = self.run_cli(&["acp", "prompt", session_id, text]);
            if out.status.success() {
                return;
            }
            if Instant::now() >= deadline {
                let ps = self.run_cli(&["ps", "--acp", "--dead", "--json"]);
                panic!(
                    "structured view worker never accepted a prompt within {timeout:?}.\n\
                     last prompt stdout: {}\n last prompt stderr: {}\n ps --acp: {}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr),
                    String::from_utf8_lossy(&ps.stdout),
                );
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Append TOML to the seeded `config.toml`.
    pub fn append_config(&self, toml: &str) {
        let path = app_dir_in(self.home_path()).join("config.toml");
        let seeded = std::fs::read_to_string(&path).expect("read seeded config");
        // Merge when both sides parse so a test can extend a table the harness
        // seeds (`[session]`); unparsable input is appended verbatim for tests
        // that exercise invalid config.
        let merged = match (seeded.parse::<toml::Table>(), toml.parse::<toml::Table>()) {
            (Ok(mut base), Ok(extra)) => {
                merge_toml(&mut base, extra);
                toml::to_string(&base).expect("serialize merged config")
            }
            _ => format!("{seeded}\n{toml}\n"),
        };
        std::fs::write(&path, merged).expect("write config.toml");
    }

    /// Remove the seeded `session.default_tool` so tests can exercise tool
    /// auto-selection.
    pub fn clear_default_tool(&self) {
        let path = app_dir_in(self.home_path()).join("config.toml");
        let mut config: toml::Table = std::fs::read_to_string(&path)
            .expect("read seeded config")
            .parse()
            .expect("parse seeded config");
        if let Some(toml::Value::Table(session)) = config.get_mut("session") {
            session.remove("default_tool");
        }
        std::fs::write(&path, toml::to_string(&config).expect("serialize config"))
            .expect("write config.toml");
    }

    pub fn sessions_path(&self) -> PathBuf {
        app_dir_in(self.home_path())
            .join("profiles")
            .join(PROFILE)
            .join("sessions.json")
    }

    pub fn read_sessions(&self) -> Value {
        let path = self.sessions_path();
        let content = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {}", path.display(), e));
        serde_json::from_str(&content).expect("invalid sessions JSON")
    }

    /// `read_sessions` that yields `Null` for a missing or mid-write file.
    pub fn try_read_sessions(&self) -> Value {
        let content = std::fs::read_to_string(self.sessions_path()).unwrap_or_default();
        serde_json::from_str(&content).unwrap_or(Value::Null)
    }

    /// Build the shell command string to run inside the tmux session.
    /// When recording, wraps the command with `asciinema rec`.
    fn build_tmux_command(&mut self, args: &[&str], cols: &str, rows: &str) -> String {
        let runtime_state = self.home_dir.path().join("runtime-state");
        // A respawned TUI must not read as ready before its first draw.
        let _ = std::fs::remove_file(&runtime_state);
        let mut aoe_cmd = format!(
            "env AOE_E2E_RUNTIME_STATE={} {}",
            shell_words::quote(runtime_state.to_str().expect("runtime state path")),
            self.binary_path.display()
        );
        if self.input_barrier {
            let path = self.home_dir.path().join("input-barrier");
            aoe_cmd = format!(
                "env -u NO_COLOR AOE_E2E_INPUT_BARRIER={} {aoe_cmd}",
                shell_words::quote(path.to_str().expect("input barrier path"))
            );
        }
        aoe_cmd = format!("env {} {aoe_cmd}", self.pane_env_policy());
        for arg in args {
            aoe_cmd.push(' ');
            aoe_cmd.push_str(arg);
        }

        if self.recording {
            let cast_path = recordings_dir().join(format!("{}.cast", self.test_name));
            let cmd = format!(
                "asciinema rec --overwrite --cols {cols} --rows {rows} -c {} {}",
                shell_words::quote(&aoe_cmd),
                shell_words::quote(cast_path.to_str().expect("recording path"))
            );
            self.cast_path = Some(cast_path);
            cmd
        } else {
            aoe_cmd
        }
    }

    /// Spawn `aoe` (no arguments = TUI mode) inside a detached tmux session
    /// with a fixed 100x30 terminal.
    pub fn spawn_tui(&mut self) {
        self.spawn(&[]);
    }

    /// `env` arguments pinning autostart, daemon discovery and the serve port
    /// in the pane. A running tmux server keeps the environment of the client
    /// that started it, so the policy goes on the command line: `set_env`
    /// values win and everything else is unset. `env` needs every `-u` before
    /// the first assignment.
    fn pane_env_policy(&self) -> String {
        let (set, unset): (Vec<_>, Vec<_>) = [
            "AOE_NO_AUTOSTART",
            "AOE_DAEMON_URL",
            "AOE_DAEMON_TOKEN",
            "AOE_SERVE_PORT",
        ]
        .into_iter()
        .map(|name| {
            (
                name,
                self.extra_env.iter().rev().find(|(key, _)| key == name),
            )
        })
        .partition(|(_, value)| value.is_some());
        let unset = unset.into_iter().map(|(name, _)| format!("-u {name}"));
        let set = set.into_iter().map(|(name, value)| {
            let value = value
                .expect("partitioned on Some")
                .1
                .to_str()
                .expect("env value");
            format!("{name}={}", shell_words::quote(value))
        });
        unset.chain(set).collect::<Vec<_>>().join(" ")
    }

    pub fn spawn_peer_tui(&self, name: &str) {
        let binary = self.binary_path.to_str().expect("binary path");
        self.tmux_new_detached(name, &format!("env {} {binary}", self.pane_env_policy()));
    }

    /// Run `aoe <args>` in its own tmux session until it exits, for a launch that must
    /// refuse to open. Returns the exit code and stderr.
    pub fn run_tui_to_exit(&self, args: &[&str]) -> (i32, String) {
        let dir = self.home_dir.path();
        let (stderr, code) = (dir.join("tui-exit.stderr"), dir.join("tui-exit.code"));
        let quote = |path: &Path| shell_words::quote(path.to_str().expect("path")).into_owned();
        let binary = self.binary_path.to_str().expect("binary path");
        let args = shell_words::join(args);
        self.tmux_new_detached(
            "tui-exit",
            &format!(
                "env {} {binary} {args} 2> {}; echo $? > {}",
                self.pane_env_policy(),
                quote(&stderr),
                quote(&code)
            ),
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = std::fs::read_to_string(&code)
                .ok()
                .filter(|text| text.ends_with('\n'))
            {
                let status = status.trim().parse().expect("exit code");
                return (status, std::fs::read_to_string(&stderr).unwrap_or_default());
            }
            assert!(Instant::now() < deadline, "aoe {args} did not exit");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Spawn `aoe` in a detached tmux session at the requested dimensions.
    pub fn spawn_tui_sized(&mut self, cols: u16, rows: u16) {
        self.spawn_sized(&[], cols, rows);
    }

    /// Spawn `aoe <args>` inside a detached tmux session.
    pub fn spawn(&mut self, args: &[&str]) {
        self.spawn_sized(args, 100, 30);
    }

    fn spawn_sized(&mut self, args: &[&str], cols: u16, rows: u16) {
        self.input_barrier = args.first() != Some(&"add");
        let cols = cols.to_string();
        let rows = rows.to_string();
        let cmd_str = self.build_tmux_command(args, &cols, &rows);
        let start_gate = self.home_dir.path().join("tui-start");
        let cmd_str = if self.input_barrier {
            if start_gate.exists() {
                std::fs::remove_file(&start_gate).expect("reset TUI startup gate");
            }
            self.render_log_offset.set(0);
            std::fs::File::create(self.home_dir.path().join("render.log"))
                .expect("create render observation");
            format!(
                "while [ ! -e {} ]; do sleep 0.01; done; {cmd_str}",
                shell_words::quote(start_gate.to_str().expect("start gate path"))
            )
        } else {
            cmd_str
        };

        let output = Command::new("tmux")
            .arg("-S")
            .arg(&self.socket_path)
            .arg("new-session")
            .arg("-d")
            .arg("-s")
            .arg(&self.session_name)
            .arg("-x")
            .arg(&cols)
            .arg("-y")
            .arg(&rows)
            .arg(&cmd_str)
            // This harness owns server teardown, including gaps between TUI processes.
            .args([";", "set-option", "-s", "exit-empty", "off"])
            .env("HOME", self.home_dir.path())
            .env("XDG_CONFIG_HOME", self.home_dir.path().join(".config"))
            .env("PATH", self.env_path())
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR")
            .env_remove("AOE_NO_AUTOSTART")
            .env_remove("AGENT_OF_EMPIRES_PROFILE")
            .env_remove("CLAUDE_CONFIG_DIR")
            .envs(self.extra_env.iter().map(|(key, value)| (key, value)))
            .output()
            .expect("failed to run tmux new-session");

        assert!(
            output.status.success(),
            "tmux new-session failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        self.spawned = true;

        if self.input_barrier {
            let path = self.home_dir.path().join("render.log");
            let pipe = Command::new("tmux")
                .arg("-S")
                .arg(&self.socket_path)
                .args(["pipe-pane", "-O", "-t", &self.session_name])
                .arg(format!(
                    "cat >> {}",
                    shell_words::quote(path.to_str().expect("render log path"))
                ))
                .output()
                .expect("observe terminal output");
            assert!(
                pipe.status.success(),
                "pipe-pane failed: {}",
                String::from_utf8_lossy(&pipe.stderr)
            );
            std::fs::write(start_gate, b"start").expect("release observed TUI startup");
            self.wait_for_input_ack(0, Duration::from_secs(30));
        }
    }

    /// Create a detached tmux session named `name` running `cmd` on the
    /// harness socket, carrying the same environment [`spawn`](Self::spawn)
    /// uses.
    ///
    /// Tests that stand up an agent tmux session *before* `spawn_tui` (so TUI
    /// startup sees it as already running) must go through this rather than
    /// calling `tmux` directly. A tmux server's global environment is fixed by
    /// whichever client first starts it, and `HOME`, `XDG_CONFIG_HOME`, and
    /// `AOE_TMUX_SOCKET` are not in tmux's `update-environment` list, so a
    /// later client cannot override them. A bare `Command::new("tmux")`
    /// pre-create therefore pins the *real* environment onto the server and
    /// `spawn`'s env is silently ignored: the TUI reads the real `$HOME`
    /// (no seeded `config.toml` or `sessions.json`, so a first-run welcome over
    /// an empty list) and talks to the wrong tmux socket.
    pub fn tmux_new_detached(&self, name: &str, cmd: &str) {
        let output = Command::new("tmux")
            .arg("-S")
            .arg(&self.socket_path)
            .args(["new-session", "-d", "-s", name, "-x", "80", "-y", "24"])
            .arg(cmd)
            .env("HOME", self.home_dir.path())
            .env("XDG_CONFIG_HOME", self.home_dir.path().join(".config"))
            .env("PATH", self.env_path())
            .env("TERM", "xterm-256color")
            .env_remove("NO_COLOR")
            .env_remove("AGENT_OF_EMPIRES_PROFILE")
            .env_remove("CLAUDE_CONFIG_DIR")
            .envs(self.extra_env.iter().map(|(key, value)| (key, value)))
            .output()
            .expect("failed to run tmux new-session");

        assert!(
            output.status.success(),
            "tmux new-session failed for {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Send one or more tmux key names (e.g. "Enter", "Escape", "q", "C-c").
    pub fn send_keys(&self, keys: &str) {
        if matches!(keys, "Escape" | "C-[") {
            self.send_hex_keys(ESCAPE_CSI_U);
        } else {
            self.send_session_keys(&self.session_name, keys);
        }
        self.synchronize_input();
    }

    /// Native terminal owners cannot receive an outer-TUI F12 fence.
    /// Observe their lifecycle before resuming ordinary TUI input.
    pub fn send_session_keys(&self, name: &str, keys: &str) {
        let output = Command::new("tmux")
            .arg("-S")
            .arg(&self.socket_path)
            .arg("send-keys")
            .arg("-t")
            .arg(name)
            .arg(keys)
            .output()
            .expect("failed to send keys");
        assert!(
            output.status.success(),
            "send-keys failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Send a synthetic mouse event into the inner pane as an SGR
    /// escape sequence. crossterm's mouse capture (enabled by aoe at
    /// startup) parses the bytes the same way it would parse them
    /// from a real terminal, so click / scroll routing in the TUI
    /// runs the production code path. `button` is the SGR button code:
    /// 0 = left, 1 = middle, 2 = right; +32 = drag (rarely needed for
    /// click tests). `col` / `row` are 1-indexed terminal cells. Sends
    /// both the press (M) and release (m) so listeners that only fire
    /// on `Down(...)` (the click handlers) see a complete cycle.
    pub fn send_mouse_click(&self, button: u8, col: u16, row: u16) {
        assert!(self.spawned, "must call spawn_tui() or spawn() first");
        // XTerm SGR 1006 format: `CSI < Pb ; Px ; Py M` for press,
        // `... m` for release. No semicolon between Py and the final
        // M/m byte; crossterm parses the trailing-semicolon variant
        // leniently but spec-compliant terminals don't.
        let seq = format!("\x1b[<{button};{col};{row}M\x1b[<{button};{col};{row}m");
        let output = Command::new("tmux")
            .arg("-S")
            .arg(&self.socket_path)
            .arg("send-keys")
            .arg("-t")
            .arg(&self.session_name)
            .arg("-l")
            .arg(&seq)
            .output()
            .expect("failed to send mouse click");
        assert!(
            output.status.success(),
            "send_mouse_click failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        self.synchronize_input();
    }

    /// Deliver bracketed paste to the TUI.
    /// terminal does when the user hits Cmd/Ctrl+V. aoe enables bracketed
    /// paste at startup, so crossterm turns this into one `Event::Paste`
    /// rather than N key events, which is the only way to exercise the
    /// paste path (`handle_paste`) rather than the keystroke path.
    ///
    /// Bytes go out as hex so an embedded newline or semicolon in `text`
    /// cannot be reinterpreted by tmux's literal-mode argument parser.
    pub fn send_paste(&self, text: &str) {
        assert!(self.spawned, "must call spawn_tui() or spawn() first");
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~");
        let hex: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
        self.send_hex_keys(&hex);
        self.synchronize_input();
    }

    /// Send literal text (prevents "Enter" in text from being interpreted as
    /// the Enter key).
    pub fn type_text(&self, text: &str) {
        assert!(self.spawned, "must call spawn_tui() or spawn() first");
        let output = Command::new("tmux")
            .arg("-S")
            .arg(&self.socket_path)
            .arg("send-keys")
            .arg("-t")
            .arg(&self.session_name)
            .arg("-l")
            .arg(text)
            .output()
            .expect("failed to type text");
        assert!(
            output.status.success(),
            "type_text failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        self.synchronize_input();
    }

    /// Capture the current screen contents as plain text.
    pub fn capture_screen(&self) -> String {
        self.capture_pane(&self.session_name, false)
    }

    /// Same as [`capture_screen`](Self::capture_screen) but keeps the escape
    /// sequences, so a test can assert on styling the TUI painted (an
    /// underline, a color) and not just on the text.
    pub fn capture_screen_styled(&self) -> String {
        self.capture_pane(&self.session_name, true)
    }

    /// Whether this tmux stores and re-emits OSC 8 hyperlinks through
    /// `capture-pane -e`, which arrived in tmux 3.4. aoe still supports older
    /// tmux on the capture fallback, so a link test skips there rather than
    /// failing on a capability the host does not have.
    pub fn tmux_reemits_hyperlinks() -> bool {
        let Ok(out) = Command::new("tmux").arg("-V").output() else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let version = String::from_utf8_lossy(&out.stdout);
        let digits: String = version
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let mut parts = digits.split('.');
        let major: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        let minor: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        (major, minor) >= (3, 4)
    }

    pub fn capture_session_screen(&self, name: &str) -> String {
        self.capture_pane(name, false)
    }

    fn send_hex_keys<S: AsRef<std::ffi::OsStr>>(&self, bytes: &[S]) {
        assert!(self.spawned, "must call spawn_tui() or spawn() first");
        let output = Command::new("tmux")
            .arg("-S")
            .arg(&self.socket_path)
            .args(["send-keys", "-t", &self.session_name, "-H"])
            .args(bytes)
            .output()
            .expect("failed to send keys");
        assert!(
            output.status.success(),
            "send-keys failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    pub fn terminal_resume_sequence(&self) -> u64 {
        match std::fs::read_to_string(self.home_dir.path().join("input-barrier.resumed")) {
            Ok(value) => value.parse().expect("terminal resume sequence"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => panic!("read terminal resume sequence: {error}"),
        }
    }

    pub fn wait_for_terminal_resume(&self, previous: u64) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let resumed =
                std::fs::read_to_string(self.home_dir.path().join("input-barrier.resumed"))
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok());
            if resumed.is_some_and(|sequence| sequence > previous) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "outer TUI did not regain terminal ownership"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        self.synchronize_input();
    }

    /// Drag the left button between 1-indexed terminal cells (SGR 1006).
    pub fn send_mouse_drag(&self, start: (u16, u16), end: (u16, u16)) {
        let seq = format!(
            "\x1b[<0;{};{}M\x1b[<32;{};{}M\x1b[<0;{};{}m",
            start.0, start.1, end.0, end.1, end.0, end.1,
        );
        self.tmux_ok(
            &["send-keys", "-t", &self.session_name, "-l", &seq],
            "send_mouse_drag",
        );
        self.synchronize_input();
    }

    pub fn resize_window(&self, width: u16, height: u16) {
        self.tmux_ok(
            &[
                "resize-window",
                "-t",
                &self.session_name,
                "-x",
                &width.to_string(),
                "-y",
                &height.to_string(),
            ],
            "resize-window",
        );
    }
    fn synchronize_input(&self) {
        if !self.input_barrier || !self.session_alive() {
            return;
        }
        let current = self.input_sequence();
        let output = Command::new("tmux")
            .arg("-S")
            .arg(&self.socket_path)
            .args(["send-keys", "-t", &self.session_name, "F12"])
            .output()
            .expect("send input barrier");
        if !output.status.success() && !self.session_alive() {
            return;
        }
        assert!(output.status.success(), "input barrier send failed");
        self.wait_for_input_ack(current + 1, Duration::from_secs(10));
    }

    fn input_sequence(&self) -> u64 {
        std::fs::read_to_string(self.home_dir.path().join("input-barrier"))
            .expect("TUI startup acknowledged")
            .parse()
            .expect("input sequence")
    }

    fn wait_for_input_ack(&self, sequence: u64, timeout: Duration) {
        let mut log = std::fs::File::open(self.home_dir.path().join("render.log"))
            .expect("open terminal observation");
        log.seek(SeekFrom::Start(self.render_log_offset.get()))
            .expect("seek terminal observation");
        let token = format!("\x1b]0;aoe-e2e-{sequence}\x07");
        let mut observed = Vec::with_capacity(8192 + token.len());
        let mut chunk = [0u8; 8192];
        let deadline = Instant::now() + timeout;
        loop {
            assert!(
                Instant::now() < deadline,
                "TUI did not render input sequence {sequence}"
            );
            let count = log.read(&mut chunk).expect("read terminal observation");
            if count > 0 {
                self.render_log_offset
                    .set(log.stream_position().expect("terminal observation offset"));
                observed.extend_from_slice(&chunk[..count]);
                if observed
                    .windows(token.len())
                    .any(|window| window == token.as_bytes())
                {
                    // tmux queues pipe output before parsing, in one callback.
                    // A subsequent server command witnesses that callback completing.
                    let parsed = Command::new("tmux")
                        .arg("-S")
                        .arg(&self.socket_path)
                        .args([
                            "display-message",
                            "-p",
                            "-t",
                            &self.session_name,
                            "#{pane_id}",
                        ])
                        .output()
                        .expect("complete terminal parser barrier");
                    assert!(
                        parsed.status.success(),
                        "terminal disappeared before render acknowledgment"
                    );
                    return;
                }
                let discard = observed.len().saturating_sub(token.len() - 1);
                observed.drain(..discard);
                continue;
            }
            if sequence > 0 && !self.session_alive() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "TUI did not render input sequence {sequence}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn capture_pane(&self, name: &str, styled: bool) -> String {
        assert!(self.spawned, "must call spawn_tui() or spawn() first");
        let mut cmd = Command::new("tmux");
        cmd.arg("-S")
            .arg(&self.socket_path)
            .arg("capture-pane")
            .arg("-t")
            .arg(name)
            .arg("-p");
        if styled {
            cmd.arg("-e");
        }
        let output = cmd.output().expect("failed to capture pane");
        assert!(
            output.status.success(),
            "capture-pane failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    /// Poll `capture_screen()` until `text` appears. Panics with a screen dump
    /// if the default timeout (10s) is exceeded.
    pub fn wait_for(&self, text: &str) {
        self.wait_for_timeout(text, Duration::from_secs(10));
    }

    /// Wait for the TUI to reach its ready home screen (the ` aoe ` banner)
    /// after startup.
    ///
    /// On a freshly-isolated `$HOME` the harness has no `.schema_version`, so
    /// the process runs every pending data migration from `v0` behind a
    /// `◐ Running data migrations...` spinner before the banner paints. That
    /// first-run work can outlast the default 10s `wait_for` on a slow or
    /// loaded CI box, so tests that probe the banner right after `spawn_tui`
    /// should use this instead of `wait_for(" aoe ")`; the longer budget only
    /// covers the one-time migration gap and does not relax the default for
    /// the many fast, steady-state waits that follow.
    pub fn wait_for_ready(&self) {
        self.wait_for_timeout(" aoe ", Duration::from_secs(30));
    }

    /// Observe input processing, then await every mutation admitted by that input.
    pub fn wait_for_processed_mutations(&self) {
        self.synchronize_input();
        self.wait_for_runtime_ready();
    }

    /// Wait until the runtime is connected, has applied every change this TUI sent, and grants
    /// native interaction (what the footer once called "Runtime ready"). The TUI reports it in
    /// `AOE_E2E_RUNTIME_STATE`, which every TUI this harness spawns writes.
    pub fn wait_for_runtime_ready(&self) {
        let path = self.home_dir.path().join("runtime-state");
        let timeout = Duration::from_secs(10);
        let start = Instant::now();
        while std::fs::read_to_string(&path).ok().as_deref() != Some("ready") {
            if start.elapsed() > timeout {
                panic!(
                    "Timed out waiting for the runtime after {timeout:?}.\n\n--- Screen capture ---\n{}\n--- End screen capture ---",
                    self.capture_screen()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Like `wait_for` but with a custom timeout.
    pub fn wait_for_timeout(&self, text: &str, timeout: Duration) {
        let start = Instant::now();
        loop {
            let screen = self.capture_screen();
            if screen.contains(text) {
                return;
            }
            if start.elapsed() > timeout {
                panic!(
                    "Timed out waiting for {:?} after {:?}.\n\n--- Screen capture ---\n{}\n--- End screen capture ---",
                    text, timeout, screen
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Poll until `text` disappears from the screen.
    pub fn wait_for_absent(&self, text: &str, timeout: Duration) {
        let start = Instant::now();
        loop {
            let screen = self.capture_screen();
            if !screen.contains(text) {
                return;
            }
            if start.elapsed() > timeout {
                panic!(
                    "Timed out waiting for {:?} to disappear after {:?}.\n\n--- Screen capture ---\n{}\n--- End screen capture ---",
                    text, timeout, screen
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Assert that the screen currently contains `text`.
    /// Retries a few times to handle transient blank captures on macOS CI.
    pub fn assert_screen_contains(&self, text: &str) {
        let mut screen = String::new();
        for _ in 0..5 {
            screen = self.capture_screen();
            if screen.contains(text) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!(
            "Expected screen to contain {:?}.\n\n--- Screen capture ---\n{}\n--- End screen capture ---",
            text, screen
        );
    }

    /// Assert that the screen does NOT contain `text`.
    pub fn assert_screen_not_contains(&self, text: &str) {
        let screen = self.capture_screen();
        assert!(
            !screen.contains(text),
            "Expected screen NOT to contain {:?}.\n\n--- Screen capture ---\n{}\n--- End screen capture ---",
            text,
            screen
        );
    }

    pub fn cli_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.binary_path);
        command
            .args(args)
            .env("HOME", self.home_dir.path())
            .env("XDG_CONFIG_HOME", self.home_dir.path().join(".config"))
            .env("PATH", self.env_path())
            .env_remove("AGENT_OF_EMPIRES_DEBUG")
            .env_remove("AOE_LOG_LEVEL")
            .env_remove("AOE_NO_AUTOSTART")
            .env_remove("AOE_DAEMON_URL")
            .env_remove("AOE_DAEMON_TOKEN")
            // The harness creates only the `default` profile.
            .env_remove("AGENT_OF_EMPIRES_PROFILE")
            // AoE reads the Claude store from this before `$HOME/.claude`.
            .env_remove("CLAUDE_CONFIG_DIR")
            // Host supervisor markers would hold `aoe serve` in the foreground.
            .env_remove("NOTIFY_SOCKET")
            .env_remove("XPC_SERVICE_NAME")
            // `aoe serve` opens a browser by default; record it instead of launching one.
            .env(
                "AOE_OPEN_URL_TO",
                self.home_dir.path().join("browser-opens.txt"),
            )
            .envs(self.extra_env.iter().map(|(key, value)| (key, value)));
        for key in &self.extra_env_remove {
            command.env_remove(key);
        }
        command
    }

    /// Run a subprocess with isolated HOME/PATH and inherited file logging disabled.
    pub fn run_cli(&self, args: &[&str]) -> Output {
        self.cli_command(args)
            .output()
            .expect("failed to run aoe CLI")
    }

    /// Spawn a long-running CLI command with stdout/stderr available to the test.
    pub fn spawn_cli(&self, args: &[&str]) -> std::process::Child {
        self.cli_command(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn aoe CLI")
    }

    /// Write the supplied stdin, close it, then collect the child's output.
    pub fn run_cli_with_stdin(&self, args: &[&str], stdin: &str) -> Output {
        use std::io::Write;
        let mut child = self
            .cli_command(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn aoe CLI");
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(stdin.as_bytes())
            .expect("write stdin");
        child.wait_with_output().expect("collect aoe CLI output")
    }

    /// Path to the isolated home directory for custom test setup.
    pub fn home_path(&self) -> &Path {
        self.home_dir.path()
    }

    /// Create and return a test project directory inside the temp home.
    pub fn project_path(&self) -> PathBuf {
        let p = self.home_dir.path().join("test-project");
        std::fs::create_dir_all(&p).expect("create project dir");
        p
    }

    /// Set `AOE_E2E_DEBUG=1` so the spawned TUI exports its
    /// watcher-config-refresh counter to
    /// `<app_dir>/.aoe_e2e_refresh_count` after every watcher-driven
    /// `apply_config_to_state`. Tests that poll the counter via
    /// `wait_for_watcher_config_refresh_above` must call this before
    /// `spawn_tui`; the env var is read by the TUI process.
    pub fn enable_e2e_debug_signals(&mut self) {
        self.set_env("AOE_E2E_DEBUG", "1");
    }

    /// Read the current watcher-config-refresh counter exported by the
    /// TUI. Returns 0 when the file is missing (TUI has not run any
    /// watcher refresh yet, or `AOE_E2E_DEBUG` was not set on the
    /// process).
    pub fn read_watcher_config_refresh_count(&self) -> u64 {
        let path = app_dir_in(self.home_dir.path()).join(".aoe_e2e_refresh_count");
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|c| c.trim().parse().ok())
            .unwrap_or(0)
    }

    /// Poll the watcher-config-refresh counter until it exceeds
    /// `baseline` or `timeout` elapses. Returns the new count on
    /// success and panics on timeout. Tests must take the baseline
    /// before triggering the config write so a subsequent
    /// watcher-driven refresh is the only way the counter climbs
    /// above it. Requires `enable_e2e_debug_signals` before
    /// `spawn_tui`.
    pub fn wait_for_watcher_config_refresh_above(&self, baseline: u64, timeout: Duration) -> u64 {
        let deadline = Instant::now() + timeout;
        loop {
            let current = self.read_watcher_config_refresh_count();
            if current > baseline {
                return current;
            }
            if Instant::now() >= deadline {
                panic!(
                    "timed out after {:?} waiting for watcher_config_refresh_count > {} (current = {}); \
                     check that enable_e2e_debug_signals() was called before spawn_tui and that the watcher \
                     subscription is wired",
                    timeout, baseline, current
                );
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Check whether the tmux session is still alive.
    pub fn session_alive(&self) -> bool {
        Command::new("tmux")
            .arg("-S")
            .arg(&self.socket_path)
            .arg("has-session")
            .arg("-t")
            .arg(&self.session_name)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Wait until the tmux session terminates (the process exits).
    pub fn wait_for_exit(&self, timeout: Duration) {
        let start = Instant::now();
        loop {
            if !self.session_alive() {
                return;
            }
            if start.elapsed() > timeout {
                panic!(
                    "Timed out waiting for session {} to exit after {:?}",
                    self.session_name, timeout
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// `new_in_tmp` with the fake ACP agent running `script`.
    #[cfg(unix)]
    pub fn new_acp(test_name: &str, script: &str) -> Self {
        let mut harness = Self::new_in_tmp(test_name);
        let script_path = harness.home_path().join("fake-acp-script.json");
        std::fs::write(&script_path, script).expect("write fake-acp script");
        harness.install_acp_shim(&script_path);
        harness.stop_daemon_on_drop();
        harness
    }

    /// `tmux -S <harness socket>`.
    pub fn tmux(&self) -> Command {
        let mut command = Command::new("tmux");
        command.arg("-S").arg(&self.socket_path);
        command
    }

    fn tmux_ok(&self, args: &[&str], what: &str) {
        let output = self.tmux().args(args).output().expect(what);
        assert!(
            output.status.success(),
            "{what} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    pub fn tmux_has_session(&self, name: &str) -> bool {
        self.tmux()
            .args(["has-session", "-t", name])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    pub fn tmux_kill_session(&self, name: &str) {
        let _ = self.tmux().args(["kill-session", "-t", name]).output();
    }

    /// Send a key without the input barrier used by ordinary TUI interactions.
    pub fn send_keys_unfenced(&self, keys: &str) {
        assert!(self.spawned, "must call spawn_tui() or spawn() first");
        self.tmux_ok(&["send-keys", "-t", &self.session_name, keys], "send-keys");
    }

    pub fn run_cli_ok(&self, args: &[&str]) -> String {
        let output = self.run_cli(args);
        assert!(
            output.status.success(),
            "aoe {args:?} failed.\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Run the CLI, expect exit code 1, and return stderr.
    pub fn run_cli_err(&self, args: &[&str]) -> String {
        self.run_cli_exit(1, args)
    }

    /// Run the CLI, expect exactly `code` and no panic, and return stderr.
    pub fn run_cli_exit(&self, code: i32, args: &[&str]) -> String {
        let output = self.run_cli(args);
        assert_exit(&output, code, args)
    }

    /// Tear down every session on this test's private tmux socket.
    fn kill_server(&self) {
        let _ = Command::new("tmux")
            .arg("-S")
            .arg(&self.socket_path)
            .arg("kill-server")
            .output();
    }
}

/// Assert `output` exited with `code` without panicking; return stderr.
/// A bare `!success()` check would accept a panic (exit 101).
fn assert_exit(output: &Output, code: i32, args: &[&str]) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.code() == Some(code)
            && !stdout.contains("panicked at")
            && !stderr.contains("panicked at"),
        "aoe {args:?} expected exit {code} without a panic, got {:?}.\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code(),
    );
    stderr.into_owned()
}

impl Drop for TuiTestHarness {
    fn drop(&mut self) {
        if self.stop_daemon_on_drop || self.spawned {
            let _ = self.cli_command(&["acp", "stop", "--all"]).output();
        }
        if self.stop_daemon_on_drop
            || self.spawned
            || app_dir_in(self.home_dir.path()).join("serve.pid").exists()
        {
            let _ = self.cli_command(&["serve", "--stop"]).output();
        }
        // Reap all sessions on this private socket, including CLI-created panes.
        self.kill_server();

        // Convert recording to GIF if one was produced.
        if let Some(cast_path) = &self.cast_path {
            // Give asciinema a moment to finalize the file after the session ends.
            std::thread::sleep(Duration::from_millis(200));
            if cast_path.exists() {
                convert_cast_to_gif(cast_path);
            }
        }
    }
}

#[cfg(unix)]
#[test]
#[serial_test::parallel]
fn tui_input_barrier_survives_escape_in_same_read() {
    require_tmux!();
    let mut harness = TuiTestHarness::new("escape_fence");
    harness.spawn_tui();
    harness.wait_for("No sessions yet");
    harness.send_keys("n");
    harness.wait_for(" New Session ");

    // One send-keys is one write, so the TUI reads Escape and the fence together.
    let f12 = ["1b", "5b", "32", "34", "7e"];
    let sequence = harness.input_sequence() + 1;
    harness.send_hex_keys(&[ESCAPE_CSI_U, &f12].concat());
    harness.wait_for_input_ack(sequence, Duration::from_secs(10));
    assert!(!harness.capture_screen().contains(" New Session "));
}

#[cfg(unix)]
#[test]
#[serial_test::parallel]
fn tui_input_barrier_handles_shell_metacharacters_in_home() {
    require_tmux!();
    let home = tempfile::Builder::new()
        .prefix("aoe ' $ ` ")
        .tempdir_in("/tmp")
        .unwrap();
    let mut harness = TuiTestHarness::with_home("quoted_home", home);
    harness.spawn_tui();
    harness.wait_for("No sessions yet");
    harness.send_keys("q");
    harness.wait_for("Quit Agent of Empires");
    harness.send_keys("y");
    harness.wait_for_exit(Duration::from_secs(5));
}

#[test]
#[serial_test::parallel]
fn cli_commands_drop_the_callers_claude_config_dir_unless_a_test_sets_it() {
    require_tmux!();
    let mut harness = TuiTestHarness::new("claude_config_dir");
    let env = |harness: &TuiTestHarness| {
        harness
            .cli_command(&["--version"])
            .get_envs()
            .find(|(key, _)| *key == "CLAUDE_CONFIG_DIR")
            .map(|(_, value)| value.map(ToOwned::to_owned))
    };
    assert_eq!(env(&harness), Some(None));
    harness.set_env("CLAUDE_CONFIG_DIR", "/seeded");
    assert_eq!(env(&harness), Some(Some("/seeded".into())));
}

#[cfg(unix)]
#[test]
#[serial_test::parallel]
fn tui_launch_sets_autostart_policy_on_a_running_tmux_server() {
    require_tmux!();
    // (server started with, set_env, value the TUI sees)
    let cases = [(Some("1"), None, "unset"), (None, Some("1"), "1")];
    for (inherited, explicit, expected) in cases {
        let mut harness = TuiTestHarness::new("autostart_policy");
        // The first client fixes the server's environment, as a parent shell
        // exporting the variable would.
        let mut tmux = harness.tmux();
        tmux.env("HOME", harness.home_path())
            .env("XDG_CONFIG_HOME", harness.home_path().join(".config"))
            .env("PATH", harness.env_path())
            .env_remove("AOE_NO_AUTOSTART")
            .env_remove("CLAUDE_CONFIG_DIR")
            .envs(harness.extra_env.iter().map(|(key, value)| (key, value)));
        for key in &harness.extra_env_remove {
            tmux.env_remove(key);
        }
        if let Some(value) = inherited {
            tmux.env("AOE_NO_AUTOSTART", value);
        }
        let output = tmux
            .args(["new-session", "-d", "-s", "server", "sleep 600"])
            .output()
            .expect("start harness tmux server");
        assert!(output.status.success(), "{output:?}");
        if let Some(value) = explicit {
            harness.set_env("AOE_NO_AUTOSTART", value);
        }

        // Stands in for the TUI: reports the policy, then acknowledges startup.
        // Drop runs the binary with arguments to stop the daemon; those calls
        // exit at once.
        let report = harness.home_path().join("autostart-policy");
        let probe = harness.home_path().join("probe");
        write_executable(
            &probe,
            &format!(
                "#!/bin/sh\n[ \"$#\" -eq 0 ] || exit 0\nprintf %s \"${{AOE_NO_AUTOSTART-unset}}\" > {}\nprintf '\\033]0;aoe-e2e-0\\007'\nexec sleep 600\n",
                shell_words::quote(report.to_str().expect("report path"))
            ),
        );
        harness.binary_path = probe;
        harness.spawn_tui();

        assert_eq!(
            std::fs::read_to_string(&report).expect("probe report"),
            expected,
            "server started with {inherited:?}, set_env {explicit:?}"
        );
    }
}

#[cfg(unix)]
#[test]
#[serial_test::parallel]
fn tui_launch_isolates_daemon_endpoint_from_the_tmux_server() {
    require_tmux!();
    const HOSTILE: [(&str, &str); 2] = [
        ("AOE_DAEMON_URL", "http://127.0.0.1:1"),
        ("AOE_DAEMON_TOKEN", "hostile-token"),
    ];
    const EXPLICIT: [(&str, &str); 2] = [
        ("AOE_DAEMON_URL", "http://127.0.0.1:2"),
        ("AOE_DAEMON_TOKEN", "explicit-token"),
    ];
    // (server started with hostile values, set_env, what every pane sees)
    let cases = [
        (true, None, "unset unset"),
        (true, Some(EXPLICIT), "http://127.0.0.1:2 explicit-token"),
        (false, Some(EXPLICIT), "http://127.0.0.1:2 explicit-token"),
    ];
    for (hostile, explicit, expected) in cases {
        let mut harness = TuiTestHarness::new("daemon_env_policy");
        for (key, value) in explicit.into_iter().flatten() {
            harness.set_env(key, value);
        }

        // Stands in for the TUI: reports what it inherited, then acknowledges
        // startup. Drop runs the binary with arguments to stop the daemon;
        // those calls exit at once.
        let report = harness.home_path().join("daemon-env");
        let probe = harness.home_path().join("probe");
        write_executable(
            &probe,
            &format!(
                "#!/bin/sh\n[ \"$#\" -eq 0 ] || exit 0\nprintf '%s %s\\n' \"${{AOE_DAEMON_URL-unset}}\" \"${{AOE_DAEMON_TOKEN-unset}}\" >> {}\nprintf '\\033]0;aoe-e2e-0\\007'\nexec sleep 600\n",
                shell_words::quote(report.to_str().expect("report path"))
            ),
        );
        harness.binary_path = probe;
        // The first client fixes the server's environment, and its own pane
        // is the fresh-server launch.
        let mut panes = 2;
        if hostile {
            panes += 1;
            let mut tmux = harness.tmux();
            tmux.env("HOME", harness.home_path())
                .env("XDG_CONFIG_HOME", harness.home_path().join(".config"))
                .env("PATH", harness.env_path())
                .env_remove("CLAUDE_CONFIG_DIR");
            for (key, value) in &harness.extra_env {
                tmux.env(key, value);
            }
            // Stale server globals must survive the `set_env` overrides.
            tmux.envs(HOSTILE);
            let output = tmux
                .args(["new-session", "-d", "-s", "server"])
                .arg(format!(
                    "env {} {}",
                    harness.pane_env_policy(),
                    harness.binary_path.display()
                ))
                .output()
                .expect("start harness tmux server");
            assert!(output.status.success(), "{output:?}");
        }
        harness.spawn_tui();
        harness.spawn_peer_tui("peer");

        let lines = wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            let text = std::fs::read_to_string(&report).map_err(|e| e.to_string())?;
            let lines: Vec<String> = text.lines().map(str::to_owned).collect();
            if lines.len() == panes {
                Ok(lines)
            } else {
                Err(format!("reports so far: {lines:?}"))
            }
        });
        assert_eq!(
            lines,
            vec![expected; panes],
            "server hostile {hostile}, set_env {explicit:?}"
        );
    }
}

/// Recursively merge `extra` into `base`; scalar and array values in `extra` win.
fn merge_toml(base: &mut toml::Table, extra: toml::Table) {
    for (key, value) in extra {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(base_table)), toml::Value::Table(extra_table)) => {
                merge_toml(base_table, extra_table);
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

#[cfg(unix)]
#[test]
#[serial_test::parallel]
fn assert_exit_rejects_panics_and_wrong_codes() {
    use std::os::unix::process::ExitStatusExt;
    let out = |status: i32, stderr: &str| Output {
        status: std::process::ExitStatus::from_raw(status << 8),
        stdout: Vec::new(),
        stderr: stderr.as_bytes().to_vec(),
    };
    assert_eq!(
        assert_exit(&out(1, "Error: nope"), 1, &["x"]),
        "Error: nope"
    );
    for (case, code) in [
        (out(101, "thread 'main' panicked at src/x.rs:1"), 1),
        (out(1, "thread 'main' panicked at src/x.rs:1"), 1),
        (out(2, "usage"), 1),
        (out(1, "Error"), 2),
    ] {
        let res = std::panic::catch_unwind(|| assert_exit(&case, code, &["x"]));
        assert!(res.is_err());
    }
}
