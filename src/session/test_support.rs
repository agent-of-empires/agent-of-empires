use crate::test_env_lock::{acquire_env_lock, release_env_lock};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use tempfile::TempDir;

/// Writes `text` to `path` with its mtime `age_secs` in the past, or in the future when negative,
/// and runs the config memo's clock past the write's ctime.
#[cfg(test)]
pub(crate) fn write_aged(path: &Path, text: &str, age_secs: i64) {
    crate::session::config::stamp::run_clock_past_racy_window();
    crate::session::atomic_write(path, text.as_bytes()).unwrap();
    let offset = std::time::Duration::from_secs(age_secs.unsigned_abs());
    let now = std::time::SystemTime::now();
    let mtime = if age_secs >= 0 {
        now - offset
    } else {
        now + offset
    };
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(mtime))
        .expect("set mtime");
}

#[cfg(test)]
pub(crate) fn lock_reporting_contention<'a, T>(
    lock: &'a std::sync::Mutex<T>,
    contended: impl FnOnce(),
) -> std::sync::LockResult<MutexGuard<'a, T>> {
    match lock.try_lock() {
        Ok(guard) => Ok(guard),
        Err(std::sync::TryLockError::Poisoned(error)) => Err(error),
        Err(std::sync::TryLockError::WouldBlock) => {
            contended();
            lock.lock()
        }
    }
}

#[cfg(test)]
pub(crate) fn write_reporting_contention<'a, T>(
    lock: &'a std::sync::RwLock<T>,
    contended: impl FnOnce(),
) -> std::sync::LockResult<std::sync::RwLockWriteGuard<'a, T>> {
    match lock.try_write() {
        Ok(guard) => Ok(guard),
        Err(std::sync::TryLockError::Poisoned(error)) => Err(error),
        Err(std::sync::TryLockError::WouldBlock) => {
            contended();
            lock.write()
        }
    }
}

// RAII guard: snapshots an arbitrary set of env vars, applies the requested mutation, and restores
// the prior state on `Drop` (`set_var` when the var was previously set, `remove_var` when it was
// previously unset).
#[must_use = "EnvGuard restores env vars on Drop; bind it to `_guard`, not `_`, or the override ends on the same line and the test body runs against the caller's real env"]
pub struct EnvGuard {
    prev: Vec<(&'static str, Option<OsString>)>,
    _lock: Option<MutexGuard<'static, ()>>,
}

impl EnvGuard {
    pub fn set<V: AsRef<OsStr>>(pairs: &[(&'static str, V)]) -> Self {
        let mut guard = Self {
            prev: Vec::with_capacity(pairs.len()),
            _lock: acquire_env_lock(|| {}),
        };
        for (key, value) in pairs {
            guard.snapshot(key);
            // SAFETY (staged for Rust 2024 edition migration): same
            // invariant as [`restore_or_remove`] below.
            std::env::set_var(key, value.as_ref());
        }
        guard
    }

    pub fn unset(keys: &[&'static str]) -> Self {
        let mut guard = Self {
            prev: Vec::with_capacity(keys.len()),
            _lock: acquire_env_lock(|| {}),
        };
        for key in keys {
            guard.snapshot(key);
            // SAFETY (staged for Rust 2024 edition migration): same
            // invariant as [`restore_or_remove`] below.
            std::env::remove_var(key);
        }
        guard
    }

    pub fn and_set<V: AsRef<OsStr>>(mut self, key: &'static str, value: V) -> Self {
        self.snapshot(key);
        // SAFETY (staged for Rust 2024 edition migration): same
        // invariant as [`restore_or_remove`] below.
        std::env::set_var(key, value.as_ref());
        self
    }

    pub fn and_unset(mut self, keys: &[&'static str]) -> Self {
        for key in keys {
            self.snapshot(key);
            // SAFETY (staged for Rust 2024 edition migration): same
            // invariant as [`restore_or_remove`] below.
            std::env::remove_var(key);
        }
        self
    }

    pub fn read_lock() -> Self {
        Self {
            prev: Vec::new(),
            _lock: acquire_env_lock(|| {}),
        }
    }

    fn snapshot(&mut self, key: &'static str) {
        self.prev.push((key, std::env::var_os(key)));
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, prev) in self.prev.drain(..).rev() {
            restore_or_remove(key, prev);
        }
        release_env_lock(self._lock.is_some());
    }
}

pub fn path_prepended(dir: &Path) -> EnvGuard {
    let guard = EnvGuard::read_lock();
    let inherited = std::env::var_os("PATH").filter(|value| !value.is_empty());
    let path = std::env::join_paths(
        std::iter::once(dir.to_path_buf()).chain(inherited.iter().flat_map(std::env::split_paths)),
    )
    .expect("join test PATH");
    guard.and_set("PATH", path)
}

/// A pin whose runtime is a script that logs its argv to `calls`, prints `stderr` and exits `code`.
pub fn fake_sandbox_pin(
    dir: &Path,
    container_id: &str,
    code: i32,
    stderr: &str,
) -> (crate::session::SandboxPin, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let calls = dir.join("runtime-calls");
    let program = dir.join("fake-runtime");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\necho '{stderr}' >&2\nexit {code}\n",
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let pin = crate::session::SandboxPin {
        runtime: crate::containers::RuntimeExecutionSnapshot {
            kind: crate::session::ContainerRuntimeName::Docker,
            program,
            cwd: dir.to_path_buf(),
            endpoint: "fake://runtime".into(),
            local_mounts: true,
            routing: Vec::new(),
            global_arguments: Vec::new(),
        },
        container_id: container_id.into(),
    };
    (pin, calls)
}

/// A sandbox launch record, as a launch AoE prepared without a native
/// execution leaves it.
#[cfg(test)]
pub(crate) fn sandbox_launch_record(
    root: &Path,
    launch_id: &str,
) -> super::instance::SandboxLaunch {
    super::instance::SandboxLaunch {
        launch_id: launch_id.to_owned(),
        container: crate::containers::launch_stop::fake_container(root, "docker", ""),
    }
}

/// An executable `sh` script at `path`.
#[cfg(unix)]
pub fn write_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Writes an executable stub named `name` into `dir`, for a structured create to find
/// on hosts without the real ACP adapter (CI runners). It speaks no ACP.
pub fn write_stub_adapter(dir: &Path, name: &str) {
    write_script(&dir.join(name), "");
}

/// Puts a stub `claude` CLI on the configured `environment` PATH, ahead of the
/// inherited one, so a structured `claude` create passes the adapter check on a host
/// without Claude Code. It stays up, so a terminal launch of it is not an early exit.
/// Call after isolating the app dir; keep the directory alive.
pub fn stub_claude_adapter_on_agent_path() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = tempfile::tempdir().expect("stub adapter dir");
    let stub = bin.path().join("claude");
    std::fs::write(&stub, "#!/bin/sh\nexec sleep 300\n").expect("write stub claude");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))
        .expect("make stub claude executable");
    let path = std::env::join_paths(
        std::iter::once(bin.path().to_path_buf()).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .expect("join PATH");
    crate::session::config::update_config(|config| {
        config.environment = vec![format!("PATH={}", path.to_string_lossy())];
    })
    .expect("configure the stub adapter's PATH");
    bin
}

/// Puts `docker`, `podman` and `container` on PATH that log every call to the
/// returned file and fail.
#[cfg(unix)]
pub fn failing_container_runtime(root: &Path) -> (EnvGuard, PathBuf) {
    fake_container_runtime(root, "")
}

/// As [`failing_container_runtime`], except the installed and daemon-running
/// probes succeed unlogged, so a sandboxed session can be created.
#[cfg(unix)]
pub fn probing_container_runtime(root: &Path) -> (EnvGuard, PathBuf) {
    fake_container_runtime(
        root,
        "case \"$*\" in --version|info|'system status') exit 0;; esac\n",
    )
}

/// A container runtime that fails every call, `--version` included, as an uninstalled one does.
#[cfg(unix)]
pub fn unavailable_container_runtime(root: &Path) -> EnvGuard {
    fake_container_runtime(root, "").0
}

/// As [`probing_container_runtime`], except inspecting a container or reading its logs is
/// logged and answered as no such container; any other call is logged and fails.
#[cfg(unix)]
pub fn missing_container_runtime(root: &Path) -> (EnvGuard, PathBuf) {
    let calls = root.join("runtime-calls");
    fake_container_runtime(
        root,
        &format!(
            "case \"$*\" in --version|info|'system status') exit 0;; 'container inspect '*|'logs '*) printf '%s\\n' \"$*\" >> '{}'; echo \"Error: No such container: $*\" >&2; exit 1;; esac\n",
            calls.display()
        ),
    )
}

/// As [`probing_container_runtime`], except every session container already exists, built for
/// `agent_tool` and `running` or stopped; any other call is logged and fails.
#[cfg(unix)]
pub fn existing_container_runtime(
    root: &Path,
    agent_tool: &str,
    running: bool,
) -> (EnvGuard, PathBuf) {
    fake_container_runtime(
        root,
        &format!(
            "case \"$*\" in --version|info|'system status') exit 0;; 'container inspect -f {{{{.State.Running}}}} '*) echo {running}; exit 0;; 'container inspect -f '*) echo '{agent_tool}'; exit 0;; 'container inspect '*) exit 0;; esac\n"
        ),
    )
}

/// As [`probing_container_runtime`], except an image pull logs itself and then runs for a
/// minute, as a slow registry would; the image is never present.
#[cfg(test)]
#[cfg(unix)]
pub(crate) fn hanging_pull_container_runtime(root: &Path) -> (EnvGuard, PathBuf) {
    hanging_container_runtime(root, "pull*")
}

/// As [`hanging_pull_container_runtime`], for the listing of containers (`ps`) that the
/// stale-helper sweep starts with.
#[cfg(test)]
#[cfg(unix)]
pub(crate) fn hanging_listing_container_runtime(root: &Path) -> (EnvGuard, PathBuf) {
    hanging_container_runtime(root, "ps*")
}

/// As `hanging_pull_container_runtime`, for inspecting a container.
#[cfg(unix)]
pub fn hanging_inspect_container_runtime(root: &Path) -> (EnvGuard, PathBuf) {
    hanging_container_runtime(root, "'container inspect '*")
}

/// The first inspection finds the container; the next waits at a gate and then reports it missing.
#[cfg(unix)]
pub fn vanishing_container_runtime(root: &Path) -> (EnvGuard, PathBuf, PathBuf) {
    let (seen, waiting, release) = (
        root.join("inspected-once"),
        root.join("vanished"),
        root.join("release-inspect"),
    );
    let (runtime, _) = fake_container_runtime(
        root,
        &format!(
            "case \"$*\" in --version|info|'system status') exit 0;; 'container inspect '*) [ -e '{seen}' ] || {{ : > '{seen}'; exit 0; }}; : > '{waiting}'; i=0; while [ ! -e '{release}' ] && [ $i -lt 600 ]; do sleep 0.02; i=$((i+1)); done; echo \"Error: No such container: $*\" >&2; exit 1;; esac\n",
            seen = seen.display(), waiting = waiting.display(), release = release.display(),
        ),
    );
    (runtime, waiting, release)
}

/// As [`missing_container_runtime`], except an inspection waits about 250ms for a second one, and
/// leaves a `met.*` file in `root` when it comes.
#[cfg(unix)]
pub fn meeting_inspect_container_runtime(root: &Path) -> (EnvGuard, PathBuf) {
    fake_container_runtime(
        root,
        &format!(
            "case \"$*\" in --version|info|'system status') exit 0;; 'container inspect '*) : > '{0}'/probe.$$; i=0; while [ $(ls '{0}' | grep -c '^probe\\.') -lt 2 ] && [ $i -lt 12 ]; do i=$((i + 1)); sleep 0.02; done; [ $i -lt 12 ] && : > '{0}'/met.$$; echo \"Error: No such container: $*\" >&2; exit 1;; esac\n",
            root.display()
        ),
    )
}

/// A runtime whose `exec` runs the command on this machine, then adds a line to the first path.
/// While the second path exists, the command still runs and the exec fails.
#[cfg(unix)]
pub fn local_exec_container_runtime(root: &Path) -> (EnvGuard, PathBuf, PathBuf) {
    let (done, failing) = (root.join("execs"), root.join("exec-fails"));
    let (runtime, _) = fake_container_runtime(
        root,
        &format!(
            "case \"$1\" in --version|info) exit 0;; context) echo '{{\"Name\":\"default\",\"Endpoints\":{{\"docker\":{{\"Host\":\"unix:///var/run/docker.sock\"}}}}}}'; exit 0;; exec) shift 2; \"$@\"; status=$?; echo >> '{}'; [ -e '{}' ] && exit 125; exit $status;; esac\n",
            done.display(), failing.display()
        ),
    );
    (runtime, done, failing)
}

/// The calls matching `verb` (a shell pattern over the arguments) are logged and then run
/// for a minute.
#[cfg(unix)]
fn hanging_container_runtime(root: &Path, verb: &str) -> (EnvGuard, PathBuf) {
    let calls = root.join("runtime-calls");
    fake_container_runtime(
        root,
        &format!(
            "case \"$*\" in --version|info|'system status') exit 0;; {verb}) printf '%s\\n' \"$*\" >> '{}'; exec sleep 60;; esac\n",
            calls.display()
        ),
    )
}

#[cfg(unix)]
fn fake_container_runtime(root: &Path, prelude: &str) -> (EnvGuard, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = root.join("runtime-bin");
    std::fs::create_dir_all(&bin).expect("create fake runtime directory");
    let calls = root.join("runtime-calls");
    let script = format!(
        "#!/bin/sh\n{prelude}printf '%s\\n' \"$*\" >> '{}'\nexit 1\n",
        calls.display()
    );
    for name in ["docker", "podman", "container"] {
        let path = bin.join(name);
        std::fs::write(&path, &script).expect("write fake runtime");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("make fake runtime executable");
    }
    (path_prepended(&bin), calls)
}

/// A fake `container` holding one sandbox container, with Apple Container as the configured
/// runtime. Isolate the app directory first.
#[cfg(unix)]
pub struct FakeAppleContainer {
    root: PathBuf,
    _path: EnvGuard,
}

#[cfg(unix)]
impl FakeAppleContainer {
    pub fn new(root: &Path) -> Self {
        crate::session::config::update_config(|config| {
            config.sandbox.container_runtime = super::ContainerRuntimeName::AppleContainer;
        })
        .expect("select Apple Container");
        let script = r#"#!/bin/sh
cd '@ROOT@' || exit 1
printf '%s\n' "$*" >> calls
case "$1" in
  logs | inspect) [ -e inspect ] || { echo 'container not found' >&2; exit 1; }; cat inspect ;;
  delete) rm -f inspect ;;
  stop) sed 's/"running"/"stopped"/' inspect > next && mv next inspect ;;
  start) sed 's/"stopped"/"running"/' inspect > next && mv next inspect ;;
  run)
    mounts= labels=
    while [ $# -gt 0 ]; do
      case "$1 $2" in
        -v\ *:*) mounts="$mounts,{\"type\":{\"virtiofs\":{}},\"source\":\"${2%%:*}\",\"destination\":\"${2#*:}\",\"options\":[]}" ;;
        --label\ *) labels="$labels,\"${2%%=*}\":\"${2#*=}\"" ;;
      esac
      shift
    done
    printf '[{"id":"new-container","status":"running","configuration":{"mounts":[%s],"labels":{%s}}}]' \
      "${mounts#,}" "${labels#,}" > inspect
    echo new-container ;;
  exec)
    case "$*" in
      *mountinfo*) echo checked ;;
      *'ln -sfn'*) if [ -e links-fail ]; then echo 'ln: read-only' >&2; exit 1; fi ;;
    esac ;;
esac
"#
        .replace("@ROOT@", root.to_str().expect("UTF-8 test path"));
        let _path = install_login_shell_path_command(root, "container", &script);
        Self {
            root: root.to_path_buf(),
            _path,
        }
    }

    /// Puts the container there, as an older AoE created it for Claude: its store dropped
    /// because a file from the store is mounted too, unless `store_mounted`.
    pub fn create_old(
        &self,
        id: &str,
        running: bool,
        store_mounted: bool,
        labels: &[(&str, &str)],
    ) {
        let store = self.root.join(".claude/sandbox-v2").join(id);
        std::fs::create_dir_all(&store).expect("create store");
        std::fs::write(store.join(".claude.json"), "{}").expect("write home file");
        let mount = |source: &Path, destination: &str| {
            serde_json::json!({"type": {"virtiofs": {}}, "source": source,
                "destination": destination, "options": []})
        };
        let mut mounts = vec![mount(&store, "/root/.claude")];
        if !store_mounted {
            mounts.push(mount(&store.join(".claude.json"), "/root/.claude.json"));
        }
        let labels: std::collections::BTreeMap<_, _> = labels.iter().copied().collect();
        let inspect = serde_json::json!([{
            "id": "old-container",
            "status": if running { "running" } else { "stopped" },
            "configuration": {"mounts": mounts, "labels": labels},
        }]);
        std::fs::write(self.root.join("inspect"), inspect.to_string()).expect("write inspect");
    }

    pub fn fail_links(&self) {
        std::fs::write(self.root.join("links-fail"), "").expect("write links-fail");
    }

    /// The calls whose first word is `verb`, since the last [`Self::forget_calls`].
    pub fn calls(&self, verb: &str) -> Vec<String> {
        std::fs::read_to_string(self.root.join("calls"))
            .unwrap_or_default()
            .lines()
            .filter(|line| line.split(' ').next() == Some(verb))
            .map(str::to_owned)
            .collect()
    }

    pub fn forget_calls(&self) {
        remove_fixture_file(&self.root.join("calls"));
    }

    /// Takes the container away.
    pub fn remove(&self) {
        remove_fixture_file(&self.root.join("inspect"));
    }
}

fn remove_fixture_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("remove fixture file {}: {error}", path.display()),
    }
}

pub fn install_login_shell_path_command(root: &Path, name: &str, script: &str) -> EnvGuard {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("create test bin directory");
    let executable = bin.join(name);
    std::fs::write(&executable, script).expect("write test command");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))
            .expect("make test command executable");
    }

    let bin_text = bin.to_str().expect("temporary test path must be UTF-8");
    std::fs::write(
        root.join(".profile"),
        format!(
            "export PATH={}:$PATH\n",
            crate::session::environment::shell_escape(bin_text)
        ),
    )
    .expect("write test login profile");
    path_prepended(&bin).and_set("SHELL", OsString::from("/bin/sh"))
}

// Restores the process-global tied-worktree setting even when a test panics.
#[must_use = "TieWorkdirToNameGuard restores config on Drop"]
pub struct TieWorkdirToNameGuard {
    previous: bool,
    _lock: Option<MutexGuard<'static, ()>>,
}

impl TieWorkdirToNameGuard {
    pub fn set(enabled: bool) -> Self {
        let lock = acquire_env_lock(|| {});
        let previous = super::config::load_config()
            .ok()
            .flatten()
            .unwrap_or_default()
            .session
            .tie_workdir_to_name;
        let guard = Self {
            previous,
            _lock: lock,
        };
        super::config::update_config(|config| {
            config.session.tie_workdir_to_name = enabled;
        })
        .unwrap();
        guard
    }
}

impl Drop for TieWorkdirToNameGuard {
    fn drop(&mut self) {
        if let Err(error) = super::config::update_config(|config| {
            config.session.tie_workdir_to_name = self.previous;
        }) {
            tracing::warn!(
                target: "session.test",
                "failed to restore tie_workdir_to_name after test: {error}"
            );
        }
        release_env_lock(self._lock.is_some());
    }
}

// RAII guard: isolates `HOME`, `XDG_CONFIG_HOME`, and `XDG_DATA_HOME` for one test; restores them
// on `Drop`.
#[must_use = "AppDirGuard restores env vars on Drop; bind it to `_tmp` or `_guard`, not `_`, or the isolation ends on the same line and the test body runs against the caller's real env"]
pub struct AppDirGuard {
    _env: EnvGuard,
    path: PathBuf,
    _temp: Option<TempDir>,
}

impl AppDirGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for AppDirGuard {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

fn restore_or_remove(key: &str, prev: Option<OsString>) {
    // SAFETY (staged for Rust 2024 edition migration, at which point
    // `std::env::set_var` and `std::env::remove_var` become `unsafe fn`):
    // this function mutates a process-global env slot. It is sound to
    // call as long as no other thread is concurrently reading or writing
    // the same env key. The invariant is enforced by:
    //   1. Every `EnvGuard` (and `AppDirGuard`, which delegates to it)
    //      holds `crate::test_env_lock::ENV_LOCK`, the single lock for the
    //      whole process, shared with the server's `RuntimeEnvGuard`, for
    //      its whole lifetime, so the whole call sequence (snapshot ->
    //      set_var -> test body -> Drop -> restore_or_remove) is linearized
    //      against every other guard in
    //      the process. This is structural, not annotation-dependent: it
    //      no longer matters whether a call site carries `#[serial]` or a
    //      matching `serial_test::serial(...)` group, because the mutex
    //      excludes guards across every group (and across un-annotated
    //      tests). `EnvGuard` shims a caller-chosen key (today also
    //      `CODEX_HOME`, `GEMINI_CLI_HOME`, `CLAUDE_CONFIG_DIR`, the sibling
    //      `*_CONFIG_DIR` overrides, and `AOE_MOUSE_CAPTURE`), so no fixed grep
    //      list can bound which readers might race. Routing every env mutation
    //      through the guard is what keeps that open set safe.
    //   2. The `#[tokio::test]` sites that use this helper all run on
    //      the default single-threaded runtime; no worker task reads env
    //      concurrently with the mutation.
    //   3. Raw `std::env::set_var` calls that bypass the guard entirely
    //      (a peer thread, a not-yet-migrated test) are outside this
    //      lock and can still race; the guard only protects code that
    //      goes through it. Prefer `EnvGuard` / `isolate_home` for any
    //      new env mutation in tests.
    match prev {
        Some(v) => std::env::set_var(key, v),
        None => std::env::remove_var(key),
    }
}

/// Unsets every variable that gives a Claude launch an auth route other than the shared
/// login, so a test of the login gate does not depend on the developer's shell.
pub fn unset_claude_auth_routes() -> EnvGuard {
    EnvGuard::unset(crate::session::sandbox_login::claude::OTHER_AUTH_ROUTES)
}

/// Variables that move an agent's config dir away from HOME. The guards that isolate HOME unset them, or a
/// test writes the developer's real agent settings (#7365).
pub(crate) const AGENT_CONFIG_DIR_VARS: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "CURSOR_CONFIG_DIR",
    "GEMINI_CONFIG_DIR",
    "QWEN_CONFIG_DIR",
    "OPENCODE_CONFIG_DIR",
    "PI_CODING_AGENT_DIR",
];

pub fn isolate_app_dir() -> AppDirGuard {
    // Private Unix sockets must fit Darwin's sockaddr_un even when TMPDIR is long.
    let temp_home = TempDir::new_in("/tmp").expect("create tempdir for AppDirGuard");
    let path = temp_home.path().to_path_buf();
    install_env_vars(path, Some(temp_home))
}

/// Isolate the app dir for one test against a caller-owned path.
///
/// Same env-var installation as [`isolate_app_dir`], but the caller owns
/// the tempdir (or any other path they wish to expose as `HOME`). The
/// guard captures neither ownership nor lifetime of `path`; on `Drop`
/// only the env vars are restored.
///
/// The typical shape is:
///
/// ```ignore
/// struct TestEnv {
///     view: HomeView,
///     _guard: crate::session::test_support::AppDirGuard,
///     _temp: tempfile::TempDir,
/// }
/// ```
///
/// Fields drop top-to-bottom, so `view` drops first (any reader of
/// `HOME` runs while the guard is still live), then the guard restores
/// env vars, then `_temp` deletes the tempdir. Declaring `_temp` before
/// `_guard` would delete the dir while `HOME` still points at it.
pub fn isolate_app_dir_at(path: &Path) -> AppDirGuard {
    install_env_vars(path.to_path_buf(), None)
}

fn install_env_vars(path: PathBuf, temp: Option<TempDir>) -> AppDirGuard {
    // Keep the watched native-state ancestor stable when XDG data is first used.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    std::fs::create_dir_all(path.join(".local/share"))
        .expect("create isolated XDG data directory before exposing HOME");
    // Only the vars this target actually mutates are handed to the guard; a var that is never
    // written needs no restore.
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "macos")),
        expect(unused_mut, reason = "Only Linux and macOS add XDG overrides")
    )]
    let mut pairs: Vec<(&'static str, PathBuf)> = vec![("HOME", path.clone())];
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        pairs.push(("XDG_CONFIG_HOME", path.join(".config")));
        pairs.push(("XDG_DATA_HOME", path.join(".local/share")));
    }
    AppDirGuard {
        _env: EnvGuard::set(&pairs).and_unset(AGENT_CONFIG_DIR_VARS),
        path,
        _temp: temp,
    }
}

pub type HomeGuard = EnvGuard;

pub fn isolate_home(temp: &Path) -> HomeGuard {
    EnvGuard::set(&[
        ("HOME", temp.to_path_buf()),
        ("XDG_CONFIG_HOME", temp.join(".config")),
    ])
    .and_unset(AGENT_CONFIG_DIR_VARS)
}

/// A project directory of the test's own under `temp`, for a test whose code reads project files (`.env`, the
/// project config): a fixed path such as `/tmp/x` reads whatever the host left there (#6628).
pub fn project_dir(temp: &Path) -> String {
    let dir = temp.join("project");
    std::fs::create_dir_all(&dir).unwrap();
    dir.display().to_string()
}

/// Reset an optional fixture file without swallowing failures that leave stale test state.
#[cfg(test)]
pub(crate) fn remove_fixture_file_if_present(path: impl AsRef<Path>) {
    let path = path.as_ref();
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("remove fixture {}: {error}", path.display()),
    }
}

/// Writes `profile`'s config with these custom agents, each running `<name>-cmd`.
pub fn declare_profile_agents(profile: &str, agents: &[&str], default_tool: Option<&str>) {
    let default_tool = default_tool
        .map(|tool| format!("default_tool = \"{tool}\"\n"))
        .unwrap_or_default();
    let entries: String = agents
        .iter()
        .map(|agent| format!("{agent} = \"{agent}-cmd\"\n"))
        .collect();
    std::fs::write(
        crate::session::get_profile_dir(profile)
            .expect("profile dir")
            .join("config.toml"),
        format!("[session]\n{default_tool}\n[session.custom_agents]\n{entries}"),
    )
    .expect("profile config");
}

/// Captures every event emitted on the current thread until dropped.
///
/// Scoped on purpose: a process-global capture subscriber serializes every
/// thread's logging behind one lock, stalling unrelated tests.
pub struct LogCapture {
    buf: std::sync::Arc<Mutex<Vec<u8>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

#[derive(Clone)]
struct LogCaptureWriter(std::sync::Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogCaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LogCapture {
    pub fn start() -> Self {
        use tracing_subscriber::layer::SubscriberExt;
        let buf = std::sync::Arc::default();
        let writer = LogCaptureWriter(std::sync::Arc::clone(&buf));
        let subscriber = tracing_subscriber::Registry::default().with(
            tracing_subscriber::fmt::layer()
                .with_writer(move || writer.clone())
                .with_ansi(false),
        );
        let guard = tracing::subscriber::set_default(subscriber);
        // Callsites cached as disabled by another subscriber must be re-evaluated.
        tracing::callsite::rebuild_interest_cache();
        Self { buf, _guard: guard }
    }

    pub fn contents(&self) -> String {
        String::from_utf8_lossy(&self.buf.lock().unwrap_or_else(PoisonError::into_inner))
            .into_owned()
    }
}

/// A launch-owed terminal handoff: it blocks lifecycle claims without any reservation.
pub fn launch_owed_handoff(
    row: &crate::session::Instance,
) -> crate::session::TerminalHandoffIntent {
    crate::session::TerminalHandoffIntent {
        id: uuid::Uuid::new_v4(),
        profile: "default".into(),
        profile_identity: (0, 0),
        generation: row.lifecycle_generation,
        target_generation: row.lifecycle_generation,
        stage: crate::session::TerminalHandoffStage::TerminalLaunchOwed,
        context: crate::session::TerminalHandoffContext::Discard,
        source_acp_session_id: None,
        source_event_seq: 0,
        final_event_seq: None,
        source_conversation: row.conversation_state(),
        runner: crate::session::purge_owners::RunnerCapture::Unresolved {
            error: "retained original authority".into(),
        },
        unborn_fence: None,
        terminal: None,
        outcome: crate::session::TerminalHandoffOutcome::Fresh,
        launch_required: true,
        launch_started: false,
        selector_ended: false,
        preserve_native_history: false,
        launch: None,
    }
}

/// Installs an approved API 21 declaration that takes OMP's listing the way a
/// plugin release supersedes the bundled fallback. Bind an isolated app
/// directory and `crate::plugin::ReloadRegistryOnDrop` around the caller.
#[cfg(test)]
pub(crate) fn install_omp_takeover(command: &str) {
    let manifest = format!(
        r#"
id = "aoe.omp-cutover"
name = "OMP cutover"
version = "1.0.0"
api_version = 21

[[agent_integrations]]
tool = "omp"
command = "{command}"

[agent_integrations.launch.resume]
kind = "flag"
flag = "--resume"

[agent_integrations.launch.capture]
backend = "omp"
host = "pane_scoped"
sandbox = "pane_scoped"
"#
    );
    install_agent_plugin("aoe.omp-cutover", &manifest);
}

/// Installs an approved plugin from `manifest`, granting the capabilities it declares; a
/// reserved-namespace id installs as a local dev plugin, the only unverified way to load one. Bind an isolated app
/// directory and `crate::plugin::ReloadRegistryOnDrop` around the caller.
pub fn install_agent_plugin(id: &str, manifest: &str) {
    let dir = crate::plugin::plugins_dir().unwrap().join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("aoe-plugin.toml"), manifest).unwrap();
    let parsed = aoe_plugin_api::PluginManifest::from_toml_str(manifest).ok();
    let takeover_policy = parsed
        .as_ref()
        .and_then(crate::plugin::agent_integration::fixture_takeover_policy);
    let (capabilities, run_files) = parsed
        .map(|parsed| {
            let capabilities = parsed.capabilities.iter();
            (
                capabilities.map(|c| c.as_str().to_owned()).collect(),
                crate::plugin::run_files::read(&dir, &parsed).unwrap(),
            )
        })
        .unwrap_or_default();
    let reserved = aoe_plugin_api::PluginId::new(id.to_owned())
        .unwrap()
        .is_reserved_namespace();
    crate::session::update_config(|config| {
        config.plugins.insert(
            id.into(),
            crate::session::PluginConfig {
                dev: reserved,
                source: reserved.then(|| "local".to_owned()),
                grant: Some(crate::session::CapabilityGrant {
                    manifest_hash: aoe_plugin_api::PluginManifest::hash_bytes(manifest.as_bytes()),
                    capabilities,
                    env_policy: None,
                    run_files,
                    takeover_policy,
                    adapter_digests: Default::default(),
                    granted_at: crate::time::Timestamp::now(),
                }),
                ..crate::session::PluginConfig::default()
            },
        );
    })
    .unwrap();
    crate::plugin::reload_registry();
}

/// Installs agents whose names and commands overlap: held `zzgrok-cli` runs `zzgrok`, held
/// `zzother` runs `zzgrok-cli`, and active `zzone` and `zztwo` and held `zzdev` all run
/// `zzshared`. "Held" ones are dev plugins, which need remote exposure to be held. Bind an
/// isolated app directory and `crate::plugin::ReloadRegistryOnDrop` around the caller.
pub fn install_overlapping_agent_plugins() {
    for (id, tool, command) in [
        ("agent-of-empires.zzgrok", "zzgrok-cli", "zzgrok"),
        ("agent-of-empires.zzother", "zzother", "zzgrok-cli"),
        ("agent-of-empires.zzdev", "zzdev", "zzshared"),
        ("acme.zzone", "zzone", "zzshared"),
        ("acme.zztwo", "zztwo", "zzshared"),
    ] {
        install_agent_plugin(
            id,
            &format!(
                "id = \"{id}\"\nname = \"Z\"\nversion = \"0.1.0\"\napi_version = 19\n\
                 [[agent_integrations]]\ntool = \"{tool}\"\ncommand = \"{command}\"\n"
            ),
        );
    }
}

/// Installs the approved plugin `acme.host-only`, declaring tool `hostplug` host-only. Bind an
/// isolated app directory and `crate::plugin::ReloadRegistryOnDrop` around the caller.
pub fn install_host_only_agent_plugin() {
    install_agent_plugin(
        "acme.host-only",
        r#"id = "acme.host-only"
name = "Host only"
version = "1.0.0"
api_version = 21

[[agent_integrations]]
tool = "hostplug"
command = "hostplug"

[agent_integrations.launch]
host_only = true
"#,
    );
}

/// Installs the approved plugin `aoe.zeta`, providing ACP agent `zeta` for tool `zeta`, with
/// `extra` TOML appended to its manifest. Bind an isolated app directory and
/// `crate::plugin::ReloadRegistryOnDrop` around the caller.
#[cfg(test)]
pub(crate) fn install_zeta_acp_plugin(extra: &str) {
    let dir = crate::plugin::plugins_dir().unwrap().join("aoe.zeta");
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(dir.join("bin/proxy"), "").unwrap();
    install_agent_plugin(
        "aoe.zeta",
        &format!(
            "id = \"aoe.zeta\"\nname = \"Zeta\"\nversion = \"1.0.0\"\napi_version = 37\n\
             capabilities = [\"acp.agent.provide\"]\n\
             [[agent_integrations]]\ntool = \"zeta\"\n\
             [agent_integrations.acp]\nid = \"zeta\"\ndisplay_name = \"Zeta\"\n\
             failure_policy = \"neutral_boot\"\n\
             [agent_integrations.acp.proxy]\ncommand = \"bin/proxy\"\n\
             protocol_version = 2\nprimitive_schema_version = 4\n{extra}"
        ),
    );
}

/// The error a launch of `tool` refused for the sandbox login carries.
pub fn login_required(tool: &str) -> crate::session::SandboxLoginRequired {
    crate::session::SandboxLoginRequired {
        tool: tool.to_string(),
        credential: PathBuf::from("/test/sandbox-v2/.credentials.json"),
        command: None,
        profile: None,
    }
}

/// As [`login_required`], for the shared credential file under `home`.
pub fn login_required_under(tool: &str, home: &Path) -> crate::session::SandboxLoginRequired {
    crate::session::SandboxLoginRequired {
        tool: tool.to_string(),
        credential: home.join(".claude/sandbox-v2/.credentials.json"),
        command: None,
        profile: Some(crate::session::config::effective_profile("")),
    }
}

/// Puts the app under `home` in `separate_login` mode with an empty shared Claude credential and
/// makes `inst` a sandboxed Claude session, so its launch needs the sandbox login.
/// Returns the shared credential file.
pub fn sandbox_needing_login(home: &Path, inst: &mut crate::session::Instance) -> PathBuf {
    crate::session::config::update_config(|c| {
        c.sandbox.shared_credential = crate::session::config::SharedCredentialMode::SeparateLogin;
    })
    .expect("set separate_login");
    let shared = home.join(".claude/sandbox-v2/.credentials.json");
    std::fs::create_dir_all(shared.parent().expect("credential dir")).expect("create dir");
    std::fs::write(&shared, "{}").expect("write empty credential");
    inst.tool = "claude".to_string();
    inst.sandbox_info = Some(crate::session::SandboxInfo {
        provider: None,
        enabled: true,
        container_id: None,
        image: "test:latest".to_string(),
        container_name: format!("aoe-login-{}", inst.id),
        extra_env: None,
        custom_instruction: None,
        before_start_env: Vec::new(),
        before_start_hook_env: Vec::new(),
        container_workdir: None,
        workspace_root_identity: None,
        container_runtime: None,
    });
    shared
}

/// Creates and certifies `inst`'s private sandbox store, as its first launch does.
pub fn admit_sandbox_store(inst: &crate::session::Instance) {
    drop(crate::migrations::v033_isolate_sandbox_content::admit_fresh_instance(inst).unwrap());
}

#[cfg(unix)]
pub struct BlockedFolder(pub PathBuf);

#[cfg(unix)]
impl Drop for BlockedFolder {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// Gives the host a config file to seed and closes `folder`, relative to `home`, to everyone.
#[cfg(unix)]
pub fn block_config_folder(
    home: &Path,
    inst: &crate::session::Instance,
    folder: &str,
) -> BlockedFolder {
    use std::os::unix::fs::PermissionsExt;
    admit_sandbox_store(inst);
    std::fs::create_dir_all(home.join(".claude")).expect("create host config");
    std::fs::write(home.join(".claude/CLAUDE.md"), "host").expect("write host file");
    let folder = home.join(folder);
    std::fs::create_dir_all(&folder).expect("create folder");
    let folder = folder.canonicalize().expect("canonical folder");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000))
        .expect("block folder");
    BlockedFolder(folder)
}

/// Writes a fake Claude credential valid for an hour, as a login would.
pub fn write_fake_shared_credential(shared: &Path) {
    let expires_at = crate::time::Timestamp::now().as_millis() + 3_600_000;
    std::fs::write(
        shared,
        crate::session::sandbox_login::claude::fixtures::usable(expires_at as u64),
    )
    .expect("write fake credential");
}

/// Reduces `value` to a key/type skeleton: sorted keys, primitives named by type, arrays
/// holding their distinct element skeletons. A null or empty array/object means the sample
/// does not cover that shape, so it is reported unless `allow_empty` lists its path.
#[cfg(test)]
pub(crate) fn shape_skeleton(
    value: &serde_json::Value,
    allow_empty: &[(&str, &str)],
) -> serde_json::Value {
    use serde_json::Value;

    fn walk(
        value: &Value,
        path: &str,
        allow: &[(&str, &str)],
        uncovered: &mut Vec<String>,
    ) -> Value {
        let allowed = allow.iter().any(|(allowed, _reason)| *allowed == path);
        match value {
            Value::Null => {
                if !allowed {
                    uncovered.push(format!("{path}: null"));
                }
                Value::String("null".into())
            }
            Value::Bool(_) => Value::String("boolean".into()),
            Value::Number(_) => Value::String("number".into()),
            Value::String(_) => Value::String("string".into()),
            Value::Array(items) => {
                if items.is_empty() && !allowed {
                    uncovered.push(format!("{path}: empty array"));
                }
                let mut distinct: Vec<Value> = Vec::new();
                for item in items {
                    let skeleton = walk(item, &format!("{path}[]"), allow, uncovered);
                    if !distinct.contains(&skeleton) {
                        distinct.push(skeleton);
                    }
                }
                distinct.sort_by_key(|skeleton| skeleton.to_string());
                Value::Array(distinct)
            }
            Value::Object(map) => {
                if map.is_empty() && !allowed {
                    uncovered.push(format!("{path}: empty object"));
                }
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut out = serde_json::Map::new();
                for key in keys {
                    let child = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    out.insert(key.clone(), walk(&map[key], &child, allow, uncovered));
                }
                Value::Object(out)
            }
        }
    }

    let mut uncovered = Vec::new();
    let skeleton = walk(value, "", allow_empty, &mut uncovered);
    assert!(
        uncovered.is_empty(),
        "the sample does not cover these shapes; populate them or allowlist them with a reason:\n{}",
        uncovered.join("\n")
    );
    skeleton
}

/// Deserializes `sample` into `T` and serializes it back. Fails when a sample key does not
/// survive the round trip, which is how a renamed or removed persisted field shows up.
/// Samples keep integers above the range of any narrower type, so narrowing a field fails too.
#[cfg(test)]
pub(crate) fn round_trip_sample<T>(sample: serde_json::Value) -> serde_json::Value
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    use serde_json::Value;

    fn lost(sample: &Value, out: Option<&Value>, path: &str, report: &mut Vec<String>) {
        match (sample, out) {
            (Value::Object(sample), Some(Value::Object(out))) => {
                for (key, value) in sample {
                    lost(value, out.get(key), &format!("{path}.{key}"), report);
                }
            }
            (Value::Array(sample), Some(Value::Array(out))) => {
                for (index, value) in sample.iter().enumerate() {
                    lost(value, out.get(index), &format!("{path}[{index}]"), report);
                }
            }
            (_, None) => report.push(path.to_string()),
            _ => {}
        }
    }

    let typed: T = serde_json::from_value(sample.clone())
        .unwrap_or_else(|error| panic!("the persisted sample no longer deserializes: {error}"));
    let out = serde_json::to_value(&typed).unwrap();
    let mut report = Vec::new();
    lost(&sample, Some(&out), "", &mut report);
    assert!(
        report.is_empty(),
        "sample fields that no longer serialize (renamed, removed or skipped):\n{}",
        report.join("\n")
    );
    out
}

/// Compares `actual` with the checked-in snapshot at `path`; `UPDATE_PERSISTED_SNAPSHOTS=1`
/// rewrites it.
#[cfg(test)]
pub(crate) fn assert_matches_snapshot(path: &Path, actual: &serde_json::Value) {
    let mut rendered = serde_json::to_string_pretty(actual).unwrap();
    rendered.push('\n');
    if std::env::var_os("UPDATE_PERSISTED_SNAPSHOTS").is_some_and(|v| v == "1") {
        std::fs::write(path, rendered).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
    if expected.as_ref() != Some(actual) {
        panic!(
            "{} does not match the persisted shapes.\n\nexpected:\n{}\n\nactual:\n{rendered}\n\
             A persisted field or the schema version changed. If that is intended, ship a \
             migration (docs/development/adding-a-migration.md), then run\n  \
             UPDATE_PERSISTED_SNAPSHOTS=1 cargo nextest run persisted_shapes\n\
             and commit the updated snapshot.",
            path.display(),
            expected
                .map(|value| serde_json::to_string_pretty(&value).unwrap())
                .unwrap_or_else(|| "<missing or unparsable>".into()),
        );
    }
}

pub fn sandbox_fixture() -> crate::session::SandboxInfo {
    serde_json::from_value(serde_json::json!({
        "enabled": true, "image": "fixture", "container_name": "fixture",
    }))
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolating_home_also_drops_the_parents_agent_config_dirs() {
        let canary = TempDir::new().unwrap();
        let _parent = EnvGuard::set(&[
            ("CLAUDE_CONFIG_DIR", canary.path()),
            ("CODEX_HOME", canary.path()),
        ]);
        let home = TempDir::new().unwrap();
        let guards: [fn(&Path) -> Box<dyn std::any::Any>; 2] = [
            |home| Box::new(isolate_home(home)),
            |home| Box::new(isolate_app_dir_at(home)),
        ];
        for guard in guards {
            let isolated = guard(home.path());
            for var in AGENT_CONFIG_DIR_VARS {
                assert_eq!(
                    crate::hooks::resolve_config_dir_override(var, &[]),
                    None,
                    "{var}"
                );
            }
            drop(isolated);
            assert_eq!(
                std::env::var_os("CLAUDE_CONFIG_DIR").as_deref(),
                Some(canary.path().as_os_str())
            );
        }
    }

    #[test]
    fn env_lock_orders_readers_and_path_derivation() {
        use std::sync::mpsc;
        use std::time::Duration;

        for derive_path in [false, true] {
            let writer = EnvGuard::read_lock();
            let ambient = std::env::var_os("PATH");
            let inherited: Vec<_> = ambient
                .iter()
                .filter(|v| !v.is_empty())
                .flat_map(std::env::split_paths)
                .collect();
            let peer = TempDir::new().unwrap();
            let shim = TempDir::new().unwrap();
            let scrubbed = std::env::join_paths(
                std::iter::once(peer.path().to_path_buf()).chain(inherited.iter().cloned()),
            )
            .unwrap();
            let writer = writer.and_set("PATH", scrubbed);
            let expected = if derive_path {
                Some(
                    std::env::join_paths(
                        std::iter::once(shim.path().to_path_buf()).chain(inherited),
                    )
                    .unwrap(),
                )
            } else {
                ambient
            };
            let (waiting_tx, waiting_rx) = mpsc::channel();
            let (observed_tx, observed_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let (contended, observed, exclusive) = std::thread::scope(|scope| {
                let shim = shim.path();
                let reader = scope.spawn(move || {
                    crate::test_env_lock::observe_env_lock_contention(waiting_tx);
                    let _guard = if derive_path {
                        path_prepended(shim)
                    } else {
                        EnvGuard::read_lock()
                    };
                    observed_tx.send(std::env::var_os("PATH")).unwrap();
                    _ = release_rx.recv();
                });
                let contended = waiting_rx.recv_timeout(Duration::from_secs(30));
                drop(writer);
                let observed = observed_rx.recv_timeout(Duration::from_secs(30));
                let exclusive = crate::test_env_lock::env_lock_is_held_elsewhere();
                drop(release_tx);
                reader.join().unwrap();
                (contended, observed, exclusive)
            });
            contended.expect("reader must encounter the held writer lock");
            assert_eq!(observed.unwrap(), expected, "derive_path={derive_path}");
            assert!(
                exclusive,
                "the reader must retain exclusion until its guard drops"
            );
        }
    }
}
