//! tmux integration module

pub mod composite;
pub mod detect;
pub mod env;
pub mod home_terminal;
pub mod osc8;
mod session;
mod session_kind;
pub mod status_bar;
pub(crate) mod status_detection;
pub mod status_rules;
mod terminal_session;
#[cfg(any(test, debug_assertions))]
pub mod test_helpers;
pub mod theme_background;
pub mod tool_retirement;
mod tool_session;
pub mod utils;
#[cfg(unix)]
pub mod vt;
pub(crate) mod wraps;

pub use composite::PaneGeom;
pub use detect::{HookObservation, InputLine, InputLineWait, Observation, ObservationKey};
pub use session::{InputPane, InputTargetChanged};
pub use session::{
    PaneCursor, PaneEnvMutation, ReadyIn, Session, SIZE_OWNER_HEARTBEAT, SIZE_OWNER_TTL,
    VT_OWNER_TTL,
};
pub use status_bar::{get_session_info_for_current, get_status_for_current_session};
pub(crate) use status_detection::has_pane_detector;
pub use status_detection::{
    detect_status_from_content_for, detect_status_from_content_in, detector_applies,
    is_bundled_fallback_without_pane_detector, no_detector_verdict, DetectionPlan,
    NoDetectorVerdict,
};
pub use terminal_session::{ContainerTerminalSession, TerminalSession};
pub use tool_session::ToolSession;
pub use tool_session::{LegacyToolScope, LegacyToolUnavailable};
pub use utils::{attach_return_hint, first_pane_id, tmux_prefix_display};

pub use session_kind::{append_session_kind_args, SessionKind};

#[doc(hidden)]
pub fn tmux_shell_move_version_supported(version: &str) -> bool {
    #[cfg(unix)]
    {
        vt::parse_tmux_version(version).is_some_and(|version| version >= (3, 4))
    }
    #[cfg(not(unix))]
    {
        let _ = version;
        false
    }
}

#[doc(hidden)]
#[cfg(debug_assertions)]
pub fn tmux_pipe_version_supported(version: &str) -> bool {
    #[cfg(unix)]
    {
        vt::parse_tmux_pipe_support(version) == Some(true)
    }
    #[cfg(not(unix))]
    {
        let _ = version;
        false
    }
}

#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub mod test_support {
    pub use super::env::{
        get_hidden_env, get_hidden_env_batch, remove_hidden_env, set_hidden_env,
        set_hidden_env_batch, AOE_CAPTURED_SESSION_ID_KEY, AOE_INSTANCE_ID_KEY,
    };
}

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
#[cfg(any(test, debug_assertions))]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

/// Environment variable that overrides the tmux socket path. Set by the e2e
/// harness (and available for opt-in isolation) so a spawned `aoe` routes all
/// tmux calls to a known per-test socket instead of relying on `$TMUX`.
pub const TMUX_SOCKET_ENV: &str = "AOE_TMUX_SOCKET";

/// Resolve the config layer that governs a session's `[tmux]` options.
///
/// `[tmux]` is profile-overridable like any other section, so every consumer of
/// [`crate::session::config::resolve_tmux_setting`] resolves
/// through here rather than reading the global `config.toml`: doing the latter
/// made a profile's `[tmux]` block silently inert (issue #3207). An empty
/// profile name resolves to the default profile, matching every other
/// profile-scoped read.
pub(crate) fn tmux_option_config(profile: &str) -> crate::session::Config {
    crate::session::config::profile_config::resolve_config_or_warn(profile)
}

/// How aoe points tmux at a specific server, if at all.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TmuxSocket {
    /// A full socket path, passed as `tmux -S <path>`. Used for build/test
    /// isolation and the `AOE_TMUX_SOCKET` override, where aoe owns the exact
    /// path.
    Path(PathBuf),
    /// A socket name, passed as `tmux -L <name>`. Used for the user-facing
    /// segmentation setting (#2267); tmux owns the socket directory
    /// (`$TMUX_TMPDIR`, else `/tmp/tmux-<UID>/`) and its `0700` perms.
    Name(String),
}

/// Resolve which tmux server this build talks to, or `None` to use tmux's
/// default per-user socket. Cached: neither the process env nor the config are
/// re-read at runtime (moving live sessions across servers is not meaningful).
///
/// - `AOE_TMUX_SOCKET` set -> that path via `-S` (e2e / opt-in isolation).
/// - unit tests            -> a shared temp socket, so `cargo test` never
///   touches the developer's real tmux server.
/// - debug builds          -> `<app_dir>/tmux.sock`, giving `cargo run` and
///   e2e their own tmux server so they can never poison an installed release
///   build's shared server (#2608); the app dir is already namespaced
///   (`~/.agent-of-empires-dev`).
/// - `tmux.socket_name` config set -> that name via `-L` (#2267): the user
///   opts into a private tmux server so their hand-managed `tmux ls` no longer
///   lists aoe's sessions. Release builds only; debug/test already isolate onto
///   their own socket above.
/// - release builds        -> `None`: keep tmux's default socket so upgrading
///   does not orphan the release build's live sessions.
fn tmux_socket() -> Option<TmuxSocket> {
    static SOCKET: OnceLock<Option<TmuxSocket>> = OnceLock::new();
    SOCKET
        .get_or_init(|| {
            let mut env = std::env::var_os(TMUX_SOCKET_ENV);
            // Per-process so concurrent test binaries never share a server.
            if crate::test_mode::on() {
                env = env.filter(|v| !v.is_empty()).or_else(|| {
                    Some(
                        std::env::temp_dir()
                            .join(format!("aoe-unit-test-tmux-{}.sock", std::process::id()))
                            .into_os_string(),
                    )
                });
            }
            resolve_socket(env, BUILD_KIND, debug_app_dir, configured_socket_name)
        })
        .clone()
}

/// Which socket namespace this binary belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildKind {
    Release,
    Debug,
}

const BUILD_KIND: BuildKind = if cfg!(debug_assertions) {
    BuildKind::Debug
} else {
    BuildKind::Release
};

/// The pure resolution behind [`tmux_socket`]: `env_socket` is the
/// `AOE_TMUX_SOCKET` value, `app_dir` yields the debug build's app directory
/// (`None` if unavailable) and `configured_name` yields the `tmux.socket_name`
/// setting. Each provider is called only when no higher-priority socket wins.
fn resolve_socket(
    env_socket: Option<OsString>,
    kind: BuildKind,
    app_dir: impl FnOnce() -> Option<PathBuf>,
    configured_name: impl FnOnce() -> Option<String>,
) -> Option<TmuxSocket> {
    if let Some(explicit) = env_socket.filter(|v| !v.is_empty()) {
        return Some(TmuxSocket::Path(PathBuf::from(explicit)));
    }
    if kind == BuildKind::Debug {
        if let Some(dir) = app_dir() {
            return Some(TmuxSocket::Path(dir.join("tmux.sock")));
        }
    }
    socket_from_config_name(configured_name())
}

/// The app directory a debug build isolates its tmux socket in. `None` for
/// release and unit-test builds, or when the directory cannot be resolved.
fn debug_app_dir() -> Option<PathBuf> {
    if BUILD_KIND == BuildKind::Release || crate::test_mode::on() {
        return None;
    }
    match crate::session::get_app_dir() {
        Ok(dir) => Some(dir),
        Err(e) => {
            tracing::warn!(
                target: "tmux.socket",
                error = %e,
                "get_app_dir() failed; debug build falling back to tmux's default socket, \
                 which a dev build can share with (and poison for) release (#2608)"
            );
            None
        }
    }
}

/// The user-configured tmux socket name (`tmux.socket_name`), if any.
fn configured_socket_name() -> Option<String> {
    crate::session::config::Config::load()
        .ok()
        .and_then(|c| c.tmux.socket_name)
}

/// Turn a configured socket name into a `-L` socket, or `None` to fall back to
/// the default socket. A name containing a path separator is rejected (tmux
/// `-L` takes a bare name and owns the directory itself) so a stray `/` cannot
/// silently redirect the server; use `AOE_TMUX_SOCKET` for a full path.
fn socket_from_config_name(name: Option<String>) -> Option<TmuxSocket> {
    let trimmed = name?.trim().to_string();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        tracing::warn!(
            target: "tmux.socket",
            socket_name = %trimmed,
            "tmux.socket_name must be a bare name (no path separators); ignoring and using the default socket"
        );
        return None;
    }
    Some(TmuxSocket::Name(trimmed))
}

/// A directory that outlives any session worktree, used as the tmux client's
/// cwd. The first tmux command starts the server, which inherits this cwd and
/// keeps it; if it points into a worktree that is later purged, tmux silently
/// ignores `-c` for every new pane on that server.
fn tmux_client_cwd() -> Option<PathBuf> {
    crate::session::get_app_dir().ok().or_else(dirs::home_dir)
}

/// A `tmux` [`Command`] preconfigured with this build's socket flag (`-S` for a
/// path, `-L` for a name) when one applies. Every tmux invocation in aoe MUST
/// go through this so all commands hit the same server; a raw
/// `Command::new("tmux")` would fall back to the default socket and split state
/// across two servers.
pub fn tmux_command() -> Command {
    match tmux_socket() {
        Some(TmuxSocket::Path(path)) => tmux_client_command(Some(("-S", path.as_os_str()))),
        Some(TmuxSocket::Name(name)) => tmux_client_command(Some(("-L", name.as_ref()))),
        None => tmux_client_command(None),
    }
}

fn tmux_client_command(socket: Option<(&str, &std::ffi::OsStr)>) -> Command {
    #[cfg(any(test, debug_assertions))]
    fork_probe::record();
    let mut cmd = Command::new("tmux");
    if let Some((flag, value)) = socket {
        cmd.arg(flag).arg(value);
    }
    if let Some(cwd) = tmux_client_cwd() {
        cmd.current_dir(cwd);
    }
    // The first command starts the server, which gives its environment to every pane and keeps
    // the descriptors it inherits.
    for name in env::SECRET_ENV {
        cmd.env_remove(name);
    }
    crate::process::close_descriptors_on_exec(&mut cmd);
    // Attach runs while aoe ignores SIGINT/SIGQUIT, and SIG_IGN survives exec;
    // restore defaults so Ctrl+C still works in a hung tmux child.
    #[cfg(unix)]
    crate::process::reset_signals_on_exec(&mut cmd);
    cmd
}

/// Like [`tmux_command`], but pins `LC_MESSAGES=C` so tmux's connection-failure
/// messages on stderr stay stable English for callers that match them. tmux's
/// `client.c` prints `error connecting to <socket> (strerror(errno))` for a
/// non-`ECONNREFUSED` connect failure, and glibc localizes `strerror` by
/// `LC_MESSAGES`, so on a non-English host the `(No such file or directory)`
/// ENOENT marker for an absent socket (#3337) would not match. `LC_ALL` is
/// removed so it cannot override that. Global `-u` keeps format output intact
/// (separators, session names, pane titles) even when the caller has
/// `LC_CTYPE=C` or when `LC_ALL` was the only UTF-8 locale source, since tmux
/// prints anything outside printable ASCII as `_` to a non-UTF-8 client. Used
/// for every query whose output aoe parses, and by `kill_session_if_present`. NOT folded into
/// [`tmux_command`]: the interactive attach/switch-client/capture-pane paths must
/// keep the user's locale for UTF-8 and status-bar rendering, and `-u` would
/// assert UTF-8 to a terminal that may not be.
pub fn tmux_query_command() -> Command {
    let mut cmd = tmux_command();
    cmd.arg("-u");
    cmd.env_remove("LC_ALL");
    cmd.env("LC_MESSAGES", "C");
    cmd
}

pub fn native_socket_locator() -> Option<PathBuf> {
    let output = run_tmux_command_with_timeout(tmux_query_command().args([
        "display-message",
        "-p",
        "#{socket_path}",
    ]))
    .ok()?;
    let text = if output.status.success() {
        std::str::from_utf8(&output.stdout).ok()?
    } else {
        if !tmux_no_server_running(&output.stderr) {
            return None;
        }
        std::str::from_utf8(&output.stderr).ok()?
    };
    let text = text.strip_suffix('\n').unwrap_or(text);
    // A missing server still reports its selected socket in the C-locale diagnostic.
    let path = if output.status.success() {
        text
    } else if let Some(path) = text.strip_prefix("no server running on ") {
        path
    } else {
        text.strip_prefix("error connecting to ")?
            .rsplit_once(" (")?
            .0
    };
    let path = PathBuf::from(path);
    path.is_absolute().then_some(path)
}

pub(crate) fn tmux_query_command_for_socket(socket: &str) -> Command {
    let mut cmd = Command::new("tmux");
    cmd.args(["-S", socket, "-u"]);
    cmd.env_remove(env::SERVE_TOKEN_ENV);
    cmd.env_remove("TMUX");
    cmd.env_remove("TMUX_PANE");
    cmd.env_remove("LC_ALL");
    cmd.env("LC_MESSAGES", "C");
    #[cfg(unix)]
    crate::process::reset_signals_on_exec(&mut cmd);
    cmd
}

struct Prefixes {
    session: &'static str,
    terminal: &'static str,
    container_terminal: &'static str,
    tool: &'static str,
    page: &'static str,
    home_terminal: &'static str,
}

const fn prefixes(kind: BuildKind) -> Prefixes {
    match kind {
        BuildKind::Release => Prefixes {
            session: "aoe_",
            terminal: "aoe_term_",
            container_terminal: "aoe_cterm_",
            tool: "aoe_tool_",
            page: "aoe_pluginpage_",
            home_terminal: "aoe_hometerm_",
        },
        BuildKind::Debug => Prefixes {
            session: "aoe_dev_",
            terminal: "aoe_dev_term_",
            container_terminal: "aoe_dev_cterm_",
            tool: "aoe_dev_tool_",
            page: "aoe_dev_pluginpage_",
            home_terminal: "aoe_dev_hometerm_",
        },
    }
}

// Debug builds use a separate socket and prefix so dev and release sessions never mix.
pub const SESSION_PREFIX: &str = prefixes(BUILD_KIND).session;
pub const TERMINAL_PREFIX: &str = prefixes(BUILD_KIND).terminal;
pub const CONTAINER_TERMINAL_PREFIX: &str = prefixes(BUILD_KIND).container_terminal;
pub const TOOL_PREFIX: &str = prefixes(BUILD_KIND).tool;
pub const PAGE_PREFIX: &str = prefixes(BUILD_KIND).page;
pub const HOME_TERMINAL_PREFIX: &str = prefixes(BUILD_KIND).home_terminal;

#[derive(Debug, Clone)]
pub enum ToolPaneOwner {
    Unmarked,
    Named {
        instance_id: String,
        tool_name: String,
    },
    Invalid,
}

/// Pre-fetched pane metadata from a single `tmux list-panes -a` call.
#[derive(Debug, Clone)]
pub struct PaneMetadata {
    pub server: Option<std::sync::Arc<crate::session::TmuxServerIdentity>>,
    pub session_id: String,
    pub pane_id: String,
    pub session_kind: Option<String>,
    pub tool_owner: ToolPaneOwner,
    pub pane_dead: bool,
    pub pane_current_command: Option<String>,
    pub pane_start_command_is_protected: bool,
    pub pane_pid: Option<u32>,
    /// Whether this is pane 0 of the session's first window, the pane
    /// `process::get_pane_pid` reads. False when a later window supplied it.
    pub first_window: bool,
    /// OSC 0/2 title: None is unavailable; Some("") is observed empty.
    pub pane_title: Option<String>,
    /// tmux's last-output timestamp for the pane's window, used to skip a
    /// capture when nothing has been drawn since the last one.
    pub window_activity: Option<i64>,
    /// Observed `(window_width, window_height)`. Window, not pane: a resize
    /// by another client changes the window, while pane splits and status-bar
    /// chrome only redistribute rows inside an unchanged window, so this is
    /// the signal the passive-resize reconcile can compare against what it
    /// applied without false mismatches.
    pub window_size: Option<(u16, u16)>,
}

static SESSION_REFRESH_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(any(test, debug_assertions))]
static FORCED_SESSION_CACHE_GUARDS: AtomicUsize = AtomicUsize::new(0);

/// Whether a test owns SESSION_CACHE through a live SessionCacheGuard, in
/// which case refresh_session_cache must leave the forced snapshot alone.
/// serial_test only orders serial tests against each other, so a parallel test
/// can already be past its staleness check and blocked on the list-sessions
/// fork when the guard forces a snapshot, then land its write mid-test. On a
/// host with no tmux server that write is data: None, which reads back as
/// SessionExistence::Unknown and flips the assertion the guard meant to pin.
#[cfg(any(test, debug_assertions))]
fn forced_session_cache_active() -> bool {
    FORCED_SESSION_CACHE_GUARDS.load(Ordering::SeqCst) > 0
}

#[cfg(not(any(test, debug_assertions)))]
fn forced_session_cache_active() -> bool {
    false
}
static SESSION_CACHE: RwLock<SessionCache> = RwLock::new(SessionCache {
    data: None,
    time: None,
    refresh_id: 0,
    outcome: SessionCacheRefresh::Unknown,
});

/// One live tmux session, as the shared `list-sessions` scan sees it.
#[derive(Debug, Clone)]
pub struct LiveSession {
    /// tmux's `#{session_activity}` epoch seconds.
    activity: i64,
    /// The kind this session was stamped with at creation, absent for a
    /// session created before [`session_kind::KIND_OPTION`] existed.
    kind: Option<SessionKind>,
}

#[cfg(any(test, debug_assertions))]
impl LiveSession {
    /// A session as an older build (or a tmux that never answered the option)
    /// leaves it: present, with nothing recorded about its kind.
    fn unmarked() -> Self {
        Self {
            activity: 0,
            kind: None,
        }
    }
}

struct SessionCache {
    data: Option<HashMap<String, LiveSession>>,
    time: Option<Instant>,
    refresh_id: u64,
    outcome: SessionCacheRefresh,
}

/// Shared tmux list-panes snapshot behind pane_dead_for_display, mirroring
/// SESSION_CACHE's TTL and its data: None "the server could not answer" state.
static PANE_META_REFRESH_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PANE_META_CACHE: RwLock<PaneMetaCache> = RwLock::new(PaneMetaCache {
    data: None,
    time: None,
    refresh_id: 0,
});

struct PaneMetaCache {
    data: Option<std::sync::Arc<HashMap<String, PaneMetadata>>>,
    time: Option<Instant>,
    refresh_id: u64,
}
pub const TMUX_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

/// One wall-clock budget shared by every tmux subprocess in a logical
/// operation. Composite capture uses this so its layout fallback cannot turn
/// one stalled preview sample into two consecutive full timeouts.
pub struct TmuxCommandDeadline {
    deadline: Instant,
    #[cfg(any(test, debug_assertions))]
    budget: Option<CommandBudget>,
}

/// Test-only stand-in for the wall clock: the first `commands` runs get the
/// standard timeout and every later one reports the budget as spent. Lets a
/// test expire a deadline at a chosen command instead of racing the tmux
/// forks that precede it.
#[cfg(any(test, debug_assertions))]
struct CommandBudget(std::sync::atomic::AtomicI64);

impl TmuxCommandDeadline {
    pub fn new() -> Self {
        Self {
            deadline: Instant::now() + TMUX_COMMAND_TIMEOUT,
            #[cfg(any(test, debug_assertions))]
            budget: None,
        }
    }

    /// [`Self::new`] cut short at `at`, for a command inside a caller's own polling budget.
    pub fn until(at: Instant) -> Self {
        Self {
            deadline: at.min(Instant::now() + TMUX_COMMAND_TIMEOUT),
            #[cfg(any(test, debug_assertions))]
            budget: None,
        }
    }

    #[cfg(test)]
    fn with_timeout(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            budget: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn expiring_after_commands(commands: i64) -> Self {
        Self {
            deadline: Instant::now() + TMUX_COMMAND_TIMEOUT,
            budget: Some(CommandBudget(std::sync::atomic::AtomicI64::new(commands))),
        }
    }

    fn remaining(&self) -> Duration {
        #[cfg(any(test, debug_assertions))]
        if let Some(budget) = &self.budget {
            return if budget.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed) > 0 {
                TMUX_COMMAND_TIMEOUT
            } else {
                Duration::ZERO
            };
        }
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub fn run(&self, cmd: &mut Command) -> std::io::Result<Output> {
        self.run_with_stdin(cmd, Stdio::null())
    }

    pub(crate) fn run_with_stdin(
        &self,
        cmd: &mut Command,
        stdin: Stdio,
    ) -> std::io::Result<Output> {
        let remaining = self.remaining();
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "tmux operation deadline elapsed",
            ));
        }
        run_tmux_command_with_timeout_inner(cmd.stdin(stdin), remaining)
    }
}

impl Default for TmuxCommandDeadline {
    fn default() -> Self {
        Self::new()
    }
}
#[cfg(test)]
thread_local! {
    pub(crate) static TMUX_COMMAND_EXECUTIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Sessions whose exact-target commands time out, one entry per live [`TmuxTimeoutGuard`].
#[cfg(any(test, debug_assertions))]
static TIMED_OUT_SESSIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Test-only: every deadline-bounded tmux command aimed at the exact session `=name` (or one of
/// its windows or panes) times out until the guard drops, as when the server is too slow to
/// answer. Keyed by name, so a parallel test's commands run normally.
#[cfg(any(test, debug_assertions))]
pub struct TmuxTimeoutGuard(String);

#[cfg(any(test, debug_assertions))]
impl TmuxTimeoutGuard {
    pub fn arm(session_name: &str) -> Self {
        TIMED_OUT_SESSIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(session_name.to_owned());
        Self(session_name.to_owned())
    }

    fn times_out(cmd: &Command) -> bool {
        let sessions = TIMED_OUT_SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        cmd.get_args().any(|arg| {
            let arg = arg.to_string_lossy();
            arg.strip_prefix('=').is_some_and(|target| {
                sessions.iter().any(|name| {
                    target == name
                        || target
                            .strip_prefix(name.as_str())
                            .is_some_and(|rest| rest.starts_with(':'))
                })
            })
        })
    }
}

#[cfg(any(test, debug_assertions))]
impl Drop for TmuxTimeoutGuard {
    fn drop(&mut self) {
        let mut sessions = TIMED_OUT_SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = sessions.iter().position(|name| *name == self.0) {
            sessions.remove(at);
        }
    }
}

fn run_tmux_command_with_timeout_inner(
    cmd: &mut Command,
    timeout: Duration,
) -> std::io::Result<Output> {
    #[cfg(test)]
    TMUX_COMMAND_EXECUTIONS.with(|count| count.set(count.get() + 1));
    #[cfg(any(test, debug_assertions))]
    if TmuxTimeoutGuard::times_out(cmd) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "tmux command timed out (test)",
        ));
    }
    match crate::process::run_with_timeout(cmd, timeout)? {
        Some(output) => Ok(output),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("tmux command timed out after {}s", timeout.as_secs_f64()),
        )),
    }
}

pub(crate) fn run_tmux_command_with_timeout(cmd: &mut Command) -> std::io::Result<Output> {
    TmuxCommandDeadline::new().run(cmd)
}

/// Held while a kill may end tmux's server and while `new-session` runs, so that a session
/// started beside a kill does not reach a server that is exiting: tmux can accept that connection
/// and then drop it. A holder that is stuck delays the others, but does not stop them.
static SERVER_LIFE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

pub(crate) fn run_new_session(cmd: &mut Command) -> std::io::Result<Output> {
    run_new_session_with_spawn(cmd, Command::spawn)
}

fn run_new_session_with_spawn(
    cmd: &mut Command,
    spawn: impl FnOnce(&mut Command) -> std::io::Result<std::process::Child>,
) -> std::io::Result<Output> {
    let _alone = SERVER_LIFE.try_lock_for(TMUX_COMMAND_TIMEOUT);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    spawn(cmd)?.wait_with_output()
}

/// Runs a command that kills a session. If it was the last, also waits for the server to be gone.
pub(crate) fn run_kill(cmd: &mut Command) -> std::io::Result<Output> {
    let _alone = SERVER_LIFE.try_lock_for(TMUX_COMMAND_TIMEOUT);
    let output = run_tmux_command_with_timeout(cmd)?;
    if output.status.success() {
        if let Err(error) = wait_for_settled_server(Duration::from_secs(2)) {
            tracing::warn!(target: "tmux.command", %error, "tmux did not settle after a kill");
        }
    }
    Ok(output)
}

/// Waits until the tmux server holds a session or is gone, and so is not exiting.
fn wait_for_settled_server(timeout: Duration) -> Result<(), String> {
    // One budget for the probes and the retries, so a server that never answers fails here too.
    let deadline = TmuxCommandDeadline::until(Instant::now() + timeout);
    loop {
        let out = deadline
            .run(tmux_query_command().args([
                "show-options",
                "-gv",
                "exit-empty",
                ";",
                "list-sessions",
                "-F",
                "x",
            ]))
            .map_err(|error| error.to_string())?;
        if out.status.success() {
            // An empty server exits once this client leaves, unless exit-empty is off.
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut lines = stdout.lines();
            if lines.next() == Some("off") || lines.next().is_some() {
                return Ok(());
            }
        } else if tmux_no_server_running(&out.stderr) {
            return Ok(());
        }
        if deadline.remaining().is_zero() {
            return Err(format!("{out:?}"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Result of the authoritative `list-sessions` scan performed by
/// [`refresh_session_cache`]. The shared cache intentionally keeps both
/// no-server and unexpected failures as `data: None` so status pollers retain
/// their existing conservative `Unknown` behavior; rekeying uses this outcome
/// to suppress a warning only for the recognized no-server case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCacheRefresh {
    Populated,
    NoServer,
    Unknown,
}

// Printable and absent from sanitized names; C0 bytes are reserved for the tail.
const FIELD_SEP: char = '|';
/// Separator for the two trailing fields. pane_start_command may itself
/// contain FIELD_SEP, which is why it was last in the original format. A C0
/// control byte cannot appear in a shell command or terminal title. tmux 3.4
/// escapes it as ESCAPED_TAIL_SEP, while newer versions emit it raw.
const TAIL_SEP: char = '\x1f';
const ESCAPED_TAIL_SEP: &str = r"\037";

/// tmux exits non-zero with `no server running on <socket>` on stderr when
/// there is no server on the resolved socket (zero sessions, or the socket's
/// server has died): the normal state for a structured-view user who never
/// opens a terminal. It also exits non-zero with
/// `error connecting to <socket> (No such file or directory)` when the socket
/// file itself is absent (issue #3337), which is likewise the empty case, not
/// an error. Both are treated as empty: callers log at trace and return an
/// empty result, reserving warn for a genuinely unexpected non-zero exit.
///
/// A transient glitch on an existing socket stays on the error path: tmux
/// (`client.c`) emits `error connecting to <socket> (<strerror>)` for a
/// non-`ECONNREFUSED` connect failure, so `(Permission denied)` (EACCES) and
/// `(Socket operation on non-socket)` (ENOTSOCK) do NOT match. The ENOENT
/// marker (and the `no server running` marker) is matched anchored per line,
/// so a socket path that happens to contain either phrase cannot fake the
/// empty case on a different errno. Callers MUST use [`tmux_query_command`] so
/// the `strerror` text is stable English (see #3327/#3328).
pub(crate) fn tmux_no_server_running(stderr: &[u8]) -> bool {
    let s = String::from_utf8_lossy(stderr);
    // tmux (`client.c`) prints both markers at the start of their own line
    // (`no server running on <socket>` / `error connecting to <socket>
    // (<strerror>)`), so anchor to the line rather than scanning the whole
    // buffer, where an arbitrary socket path could otherwise spoof a match.
    s.lines().any(|line| {
        let line = line.trim();
        line.starts_with("no server running")
            || (line.starts_with("error connecting to ")
                && line.ends_with("(No such file or directory)"))
    })
}

fn next_refresh_id(counter: &std::sync::atomic::AtomicU64) -> u64 {
    counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

fn publish_session_cache(
    refresh_id: u64,
    data: Option<HashMap<String, LiveSession>>,
    outcome: SessionCacheRefresh,
    respect_forced_guard: bool,
) -> SessionCacheRefresh {
    let Ok(mut cache) = SESSION_CACHE.write() else {
        return SessionCacheRefresh::Unknown;
    };
    if respect_forced_guard && forced_session_cache_active() {
        return outcome;
    }
    if refresh_id <= cache.refresh_id {
        return cache.outcome;
    }
    // An unexpected failure keeps the last good list for display lookups.
    if outcome != SessionCacheRefresh::Unknown {
        cache.data = data;
    }
    cache.time = Some(Instant::now());
    cache.refresh_id = refresh_id;
    cache.outcome = outcome;
    outcome
}
/// One authoritative scan, parsed: the same command and parser the shared
/// cache uses, for a caller that needs a fresh answer rather than the cache's.
/// `None` when the tmux server could not be reached, which is not evidence
/// that anything is absent.
pub fn probe_live_sessions() -> Option<HashMap<String, LiveSession>> {
    match scan_live_sessions() {
        LiveScan::Sessions(sessions) => Some(sessions),
        LiveScan::NoServer | LiveScan::Unknown => None,
    }
}

/// [`probe_live_sessions`] keeping "no tmux server" (nothing is live) apart
/// from a failed scan (unknown).
pub(crate) enum LiveScan {
    Sessions(HashMap<String, LiveSession>),
    NoServer,
    Unknown,
}

pub(crate) fn scan_live_sessions() -> LiveScan {
    let Ok(output) = run_tmux_command_with_timeout(&mut session_scan_command()) else {
        return LiveScan::Unknown;
    };
    if output.status.success() {
        LiveScan::Sessions(parse_session_scan(&String::from_utf8_lossy(&output.stdout)))
    } else if tmux_no_server_running(&output.stderr) {
        LiveScan::NoServer
    } else {
        LiveScan::Unknown
    }
}

/// Whether any live pane belongs to `session_id`: the agent, paired and
/// container terminals including `_t<N>` extras, and tool sub-sessions.
/// Matches on the `_<id8>` tail alone so an unverifiable tool still counts.
pub fn any_owned_live_pane<'a>(
    live: impl IntoIterator<Item = &'a str>,
    session_id: &str,
    pane_dead: impl Fn(&str) -> bool,
) -> bool {
    live.into_iter()
        .any(|name| is_owned_name(name, session_id) && !pane_dead(name))
}

fn is_owned_name(name: &str, session_id: &str) -> bool {
    name.starts_with(SESSION_PREFIX)
        && name
            .rsplit_once(&id_suffix(session_id))
            .is_some_and(|(_, tail)| {
                tail.is_empty()
                    || tail.strip_prefix("_t").is_some_and(|index| {
                        !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
                    })
            })
}

/// [`any_owned_live_pane`] restricted to the agent's own session, so a paired
/// terminal or tool pane that outlives a stopped agent does not count.
pub(crate) fn any_owned_live_agent_pane(
    live: &HashMap<String, LiveSession>,
    session_id: &str,
    pane_dead: impl Fn(&str) -> bool,
) -> bool {
    let agents = marked_names(live)
        .filter(|(name, marker)| SessionKind::of(name, *marker) == Some(SessionKind::Agent))
        .map(|(name, _)| name);
    any_owned_live_pane(agents, session_id, pane_dead)
}

/// Every live session as `(name, kind marker)` pairs, the shape the id
/// lookups take.
pub fn marked_names(
    sessions: &HashMap<String, LiveSession>,
) -> impl Iterator<Item = (&str, Option<&str>)> {
    sessions
        .iter()
        .map(|(name, session)| (name.as_str(), session.kind.map(SessionKind::as_marker)))
}

/// The one scan every kind-aware lookup reads: the inheritable `@aoe_kind`
/// scopes (see [`parse_session_scan`]) followed by one line per live session.
fn session_scan_command() -> Command {
    let mut command = tmux_query_command();
    append_session_scan_args(&mut command);
    command
}

fn append_session_scan_args(command: &mut Command) {
    for flags in INHERITABLE_KIND_SCOPES {
        command.args(["show-options", flags, session_kind::KIND_OPTION, ";"]);
    }
    command.args(["list-sessions", "-F", SESSION_SCAN_FORMAT]);
}

/// The server-wide option scopes a `list-sessions` `#{@aoe_kind}` reads, as
/// `show-options` flag sets, each read back so [`parse_session_scan`] can
/// subtract it.
///
/// Measured on tmux 3.6, highest first: `-s` > `-gw` > `-w` > a session's own
/// value > `-g`. Only `-g` is a fall-through; the rest OVERRIDE the mark aoe
/// wrote, so a user who sets one does not shadow aoe's answer selectively,
/// they hide every mark on the server and put the whole fleet back on the
/// name-shape guess. Subtracting them is therefore never able to discard a
/// legitimate mark: when they are set, no legitimate mark is visible anyway.
///
/// `-w` and `-p` reach the format too but are per-window and per-pane, so a
/// single subtracted value cannot cover them. Setting `@aoe_kind` yourself
/// stays unsupported (`docs/guides/tmux-status-bar.md`).
const INHERITABLE_KIND_SCOPES: [&str; 3] = ["-gqv", "-sqv", "-gwqv"];

const SESSION_SCAN_FORMAT: &str = "#{session_name}|#{session_activity}|#{@aoe_kind}";

/// Whether a scan line is a session rather than one of the leading
/// [`INHERITABLE_KIND_SCOPES`] values.
///
/// A session line is `<name>|<activity>|<marker>`, so its second field is
/// always `#{session_activity}`'s integer. Testing that rather than the mere
/// presence of a [`FIELD_SEP`] keeps a scope value that happens to contain one
/// from ending the scope block early, which would leave every later scope
/// unsubtracted and hand a paired terminal the agent's kind.
fn is_session_line(line: &str) -> bool {
    let mut fields = line.split(FIELD_SEP);
    fields.next();
    fields
        .next()
        .is_some_and(|activity| activity.parse::<i64>().is_ok())
}

/// Parse the [`session_scan_command`] output.
///
/// A session line is `<name>|<activity>|<kind marker>`, the marker empty for a
/// session with no mark, so a line that is short or empty there is an unmarked
/// session and not a parse failure.
///
/// The leading lines are the [`INHERITABLE_KIND_SCOPES`] values, printed only
/// for a scope the user set one in and told apart by [`is_session_line`].
/// They have to be subtracted: a session that sets none of its own reads the
/// broadest scope that is set, so a user who sets one would otherwise mark
/// their whole server as agents and a paired terminal would pass as an agent
/// pane. A session whose value merely equals one of them is treated as
/// unmarked, which is the name-shape fallback rather than a wrong answer.
///
/// aoe-created names are sanitized to `[A-Za-z0-9_-]`, but the shared server
/// also carries foreign sessions, whose names tmux does allow `|` in. Such a
/// name splits into a nonsense key that no `_<id8>` lookup can match, which is
/// the same outcome it had before the kind field existed.
fn parse_session_scan(stdout: &str) -> HashMap<String, LiveSession> {
    let mut lines = stdout.lines().peekable();
    let mut inherited: Vec<&str> = Vec::new();
    while let Some(line) = lines.next_if(|line| !is_session_line(line)) {
        if !line.is_empty() {
            inherited.push(line);
        }
    }

    let mut map = HashMap::new();
    for line in lines {
        let Some((name, rest)) = line.split_once(FIELD_SEP) else {
            continue;
        };
        let (activity, marker) = match rest.split_once(FIELD_SEP) {
            Some((activity, marker)) => (activity, Some(marker)),
            None => (rest, None),
        };
        map.insert(
            name.to_string(),
            LiveSession {
                activity: activity.parse().unwrap_or(0),
                kind: marker
                    .filter(|marker| !inherited.contains(marker))
                    .and_then(SessionKind::from_marker),
            },
        );
    }
    map
}

pub fn refresh_session_cache() -> SessionCacheRefresh {
    let refresh_id = next_refresh_id(&SESSION_REFRESH_ID);
    let start = Instant::now();
    let scan = || run_tmux_command_with_timeout(&mut session_scan_command());
    let mut output = scan();
    if output
        .as_ref()
        .is_ok_and(|out| out.stderr.trim_ascii() == b"server exited unexpectedly")
    {
        // The connection was lost, which does not prove that the server is gone. Ask once more.
        _ = wait_for_settled_server(Duration::from_secs(2));
        output = scan();
    }
    let (new_data, outcome) = match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            (
                Some(parse_session_scan(&stdout)),
                SessionCacheRefresh::Populated,
            )
        }
        Ok(out) if tmux_no_server_running(&out.stderr) => {
            tracing::trace!(target: "tmux.cache", "no tmux server running; cache cleared");
            (None, SessionCacheRefresh::NoServer)
        }
        Ok(out) => {
            tracing::warn!(
                target: "tmux.cache",
                status = ?out.status,
                stderr_bytes = out.stderr.len(),
                "list-sessions returned non-zero; cache state unknown",
            );
            (None, SessionCacheRefresh::Unknown)
        }
        Err(e) => {
            tracing::warn!(target: "tmux.cache", error = %e, "list-sessions spawn failed; cache state unknown");
            (None, SessionCacheRefresh::Unknown)
        }
    };

    // Trace: the TUI polls this every ~2s.
    let sessions = new_data.as_ref().map(|m| m.len()).unwrap_or(0);
    tracing::trace!(
        target: "tmux.cache",
        sessions,
        duration_ms = start.elapsed().as_millis() as u64,
        "session cache refreshed",
    );

    publish_session_cache(refresh_id, new_data, outcome, true)
}

/// Classify the currently selected agent session without letting an
/// ambiguous title-derived resolution turn "another live name carries this
/// id" into confirmed absence.
fn resolved_agent_existence(
    id: &str,
    session: &Session,
    refresh: SessionCacheRefresh,
) -> SessionExistence {
    match refresh {
        SessionCacheRefresh::NoServer => return SessionExistence::Absent,
        SessionCacheRefresh::Unknown => return SessionExistence::Unknown,
        SessionCacheRefresh::Populated => {}
    }
    let cache = match SESSION_CACHE.read() {
        Ok(cache) if cache.time.is_some_and(|time| time.elapsed() <= CACHE_TTL) => cache,
        _ => return SessionExistence::Unknown,
    };
    let Some(names) = cache.data.as_ref() else {
        return SessionExistence::Unknown;
    };
    if names.contains_key(session.name()) {
        return SessionExistence::Present;
    }
    let suffix = id_suffix(id);
    let shape = NameShape::agent(&suffix);
    if !names.keys().any(|name| shape.matches(name)) {
        return SessionExistence::Absent;
    }
    // Multiple id-shaped candidates make `Session::new` deliberately retain
    // the derived name. That is unresolved, not absence.
    SessionExistence::Unknown
}

/// Rekey a live title-derived tmux session after its new title is durable.
///
/// Returns `Ok(false)` only when tmux authoritatively confirms that no live
/// session exists. Title writers must persist first while holding the
/// per-session title and lifecycle locks through this call; rekeying before
/// commit can strand the pane when persistence fails.
pub(crate) fn rekey_session(id: &str, old_title: &str, new_title: &str) -> anyhow::Result<bool> {
    let renamed = rekey_session_name(id, old_title, new_title)?;
    if renamed {
        // Every `Ok(true)` path leaves the session under the new derived name.
        status_bar::refresh_session_title(&Session::generate_name(id, new_title), new_title);
    }
    Ok(renamed)
}

/// The rename half of [`rekey_session`]: resolves the live session for `id`
/// and moves it to the name derived from `new_title`.
fn rekey_session_name(id: &str, old_title: &str, new_title: &str) -> anyhow::Result<bool> {
    // Force a fresh scan so a stale snapshot cannot target the old name.
    let initial_refresh = refresh_session_cache();
    let session = Session::new(id, old_title)?;
    match resolved_agent_existence(id, &session, initial_refresh) {
        SessionExistence::Present => {}
        SessionExistence::Absent => return Ok(false),
        SessionExistence::Unknown => {
            anyhow::bail!("Could not determine whether the tmux session exists")
        }
    }

    let new_name = Session::generate_name(id, new_title);
    let original_name = session.name().to_string();
    let original_error = match session.rename(&new_name) {
        Ok(()) => {
            refresh_session_cache();
            return Ok(true);
        }
        Err(error) => error,
    };

    // Another process may have rekeyed meanwhile: re-resolve by id suffix and
    // retry once. A failed query keeps the original rename error.
    let retry_refresh = refresh_session_cache();
    let refreshed = Session::new(id, old_title)?;
    match resolved_agent_existence(id, &refreshed, retry_refresh) {
        SessionExistence::Absent => return Ok(false),
        SessionExistence::Unknown => return Err(original_error),
        SessionExistence::Present => {}
    }
    if refreshed.name() == new_name {
        return Ok(true);
    }
    if refreshed.name() == original_name {
        return Err(original_error);
    }

    let retry_error = match refreshed.rename(&new_name) {
        Ok(()) => {
            refresh_session_cache();
            return Ok(true);
        }
        Err(error) => error,
    };
    let final_refresh = refresh_session_cache();
    let final_session = Session::new(id, old_title)?;
    match resolved_agent_existence(id, &final_session, final_refresh) {
        SessionExistence::Absent => Ok(false),
        SessionExistence::Unknown => Err(original_error),
        SessionExistence::Present if final_session.name() == new_name => Ok(true),
        SessionExistence::Present => Err(retry_error),
    }
}

/// True for any tmux session name owned by this aoe namespace. Every session
/// kind (agent, terminal, container terminal, tool, plugin page) is prefixed with
/// `SESSION_PREFIX` (`aoe_` in release, `aoe_dev_` in debug), so the single
/// root prefix matches all of them and never a release session from a debug
/// build (or vice versa).
fn is_aoe_session(name: &str) -> bool {
    name.starts_with(SESSION_PREFIX)
}

/// The `_<id8>` tail every tmux session name aoe derives for a session id
/// carries. Immutable across renames: only the title portion of the name
/// moves, so this is the durable handle from a session row to its panes.
fn id_suffix(session_id: &str) -> String {
    format!("_{}", crate::util::truncate_id(session_id, 8))
}

/// How one kind of aoe tmux session's name is shaped for one session id, so a
/// live session can still be found after the title embedded in the name has
/// gone stale. Every name of a given kind is
/// `<prefix><sanitized title><suffix>`, and only the title in the middle moves.
///
/// - agent: prefix `aoe_`, suffix `_<id8>`, excluding the auxiliary prefixes
/// - paired terminal: prefix `aoe_term_`, suffix `_<id8>` (or `_<id8>_t<N>`)
/// - container terminal: prefix `aoe_cterm_`, same suffixes
/// - tool: prefix `aoe_tool_<tool>_`, suffix `_<id8>`
pub(crate) struct NameShape<'a> {
    pub prefix: &'a str,
    pub suffix: &'a str,
    /// The kind a name of this shape belongs to. A live session is matched
    /// against this rather than against the prefix alone: the auxiliary
    /// prefixes nest under `SESSION_PREFIX`, and a sanitized title can carry
    /// a name into another kind's shape, so only [`SessionKind`] separates
    /// them (see [`session_kind`]).
    pub kind: SessionKind,
}

impl NameShape<'_> {
    /// The agent shape for a session id. The suffix must outlive the shape, so
    /// the caller owns it (see [`id_suffix`]).
    pub(crate) fn agent<'a>(suffix: &'a str) -> NameShape<'a> {
        NameShape {
            prefix: SESSION_PREFIX,
            suffix,
            kind: SessionKind::Agent,
        }
    }

    /// The paired-terminal shape for a session id.
    pub(crate) fn terminal<'a>(suffix: &'a str) -> NameShape<'a> {
        NameShape {
            prefix: TERMINAL_PREFIX,
            suffix,
            kind: SessionKind::Terminal,
        }
    }

    /// The container-terminal shape for a session id.
    pub(crate) fn container<'a>(suffix: &'a str) -> NameShape<'a> {
        NameShape {
            prefix: CONTAINER_TERMINAL_PREFIX,
            suffix,
            kind: SessionKind::ContainerTerminal,
        }
    }

    /// True when the live session `name`, stamped with kind marker `marker`,
    /// is this shape's session for this id. `marker` is `None` for a session
    /// created before [`session_kind::KIND_OPTION`] existed, which classifies
    /// by name shape and so cannot tell an agent titled `term Foo` from the
    /// paired terminal of a row titled `Foo`.
    fn matches_marked(&self, name: &str, marker: Option<&str>) -> bool {
        name.starts_with(self.prefix)
            && name.ends_with(self.suffix)
            && SessionKind::of(name, marker) == Some(self.kind)
    }

    /// [`Self::matches_marked`] for a caller holding only the name.
    fn matches(&self, name: &str) -> bool {
        self.matches_marked(name, None)
    }
}

/// True when `tmux_name` is the agent tmux session belonging to `session_id`,
/// whatever title was embedded in it when it was created. Use this instead of
/// comparing against `Session::generate_name`: the stored title moves under a
/// rename (smart rename, or a manual one whose tmux rename failed) while the
/// live session keeps the name it was created with, so an equality check
/// against the freshly derived name misses the very session it is looking for.
pub fn agent_session_belongs_to(tmux_name: &str, session_id: &str) -> bool {
    NameShape::agent(&id_suffix(session_id)).matches(tmux_name)
}

pub fn agent_session_belongs_to_marked(
    tmux_name: &str,
    kind: Option<SessionKind>,
    session_id: &str,
) -> bool {
    NameShape::agent(&id_suffix(session_id))
        .matches_marked(tmux_name, kind.map(SessionKind::as_marker))
}

/// A live session's name paired with the kind marker the scan read for it,
/// absent for a session created before the marker existed.
pub(crate) type MarkedSessionName = (String, Option<SessionKind>);

/// One tmux observation shared by a batch of per-instance liveness lookups.
///
/// A pass that asks "is this instance's pane live?" once per stored session
/// otherwise pays a `list-sessions` fork per instance, plus a `pane_dead`
/// fork per match. `compose_exclusion_with_persisted_peers` walks every
/// session sharing the project path, trashed ones included, so on a store of
/// a few hundred that is a few hundred `fork`+`exec` round-trips per pass, on
/// the thread that also serves input.
///
/// The observations are *fresh*, not cached: the session cache's answers are
/// asymmetric (a hit proves existence, a miss only means "not seen at the last
/// scan"), and liveness here decides both peer exclusion and env publication,
/// where a false negative and a false positive are each harmful. One live
/// observation per pass leaves the decision exactly as authoritative as the
/// per-item probe it replaces.
///
/// Each observation is taken on first use, and only if used: a pass that ends
/// up asking nothing, because no stored peer shares the project path or every
/// row short-circuits before the liveness clause, forks nothing, and a caller
/// that only needs session names never forks `list-panes`.
///
/// An unreachable server is preserved rather than collapsed into "absent":
/// `LiveSessionSnapshot::sessions` returns `None`, so a one-shot caller that
/// cannot retry can tell Unknown from Absent and probe per row instead (see
/// `Instance::tmux_env_session_name_in_or_probe`).
#[derive(Default)]
pub struct LiveSessionSnapshot {
    sessions: OnceLock<Option<Vec<MarkedSessionName>>>,
    panes: OnceLock<Option<HashMap<String, PaneMetadata>>>,
}

impl LiveSessionSnapshot {
    /// A snapshot for one pass: at most one `list-sessions` and at most one
    /// `list-panes -a`, however many instances are then looked up.
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep a Session record when an owned tmux session exists or the inventory is uncertain.
    pub fn session_resources_absent(&self, id: &str) -> bool {
        self.sessions().is_some_and(|sessions| {
            !any_owned_live_pane(sessions.iter().map(|(name, _)| name.as_str()), id, |_| {
                false
            })
        })
    }

    /// Build a snapshot from already-known parts, for tests that must not
    /// depend on a live tmux server.
    #[cfg(any(test, debug_assertions))]
    pub fn from_parts(
        names: Option<Vec<String>>,
        panes: Option<HashMap<String, PaneMetadata>>,
    ) -> Self {
        Self::from_marked_parts(
            names.map(|names| names.into_iter().map(|name| (name, None)).collect()),
            panes,
        )
    }

    /// [`Self::from_parts`] for a test that needs the sessions stamped with
    /// the kind marker a live scan would have read.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn from_marked_parts(
        names: Option<Vec<MarkedSessionName>>,
        panes: Option<HashMap<String, PaneMetadata>>,
    ) -> Self {
        Self {
            sessions: OnceLock::from(names),
            panes: OnceLock::from(panes),
        }
    }

    /// `None` for an unknown observation; a missing server is an empty list.
    pub(crate) fn sessions(&self) -> Option<&[MarkedSessionName]> {
        self.sessions
            .get_or_init(|| {
                match refresh_session_cache() {
                    SessionCacheRefresh::NoServer => return Some(Vec::new()),
                    SessionCacheRefresh::Unknown => return None,
                    SessionCacheRefresh::Populated => {}
                }
                SESSION_CACHE.read().ok().and_then(|cache| {
                    cache.data.as_ref().map(|sessions| {
                        sessions
                            .iter()
                            .map(|(name, session)| (name.clone(), session.kind))
                            .collect()
                    })
                })
            })
            .as_deref()
    }

    /// [`Self::sessions`] for a caller that only needs the names.
    pub(crate) fn names(&self) -> Option<impl Iterator<Item = &str>> {
        Some(self.sessions()?.iter().map(|(name, _)| name.as_str()))
    }

    /// Whether `name`'s first pane is dead, mirroring `utils::is_pane_dead`
    /// but read from the batched metadata. An absent entry is reported alive,
    /// matching the per-item probe's `unwrap_or(false)` on a failed query.
    ///
    /// Only reachable once [`Self::names`] has produced a candidate, so an
    /// unreachable server never pays for this observation.
    pub(crate) fn pane_dead(&self, name: &str) -> bool {
        self.panes
            .get_or_init(|| batch_pane_metadata().ok())
            .as_ref()
            .and_then(|panes| panes.get(name))
            .map(|meta| meta.pane_dead)
            .unwrap_or(false)
    }
}

/// The unique live agent pane for a poller seed. Marked panes use their durable
/// kind; legacy unmarked panes retain name-shape filtering. Multiple live
/// matches are ambiguous and cannot safely seed a poller.
pub(crate) fn live_agent_name_for_id_in(
    snapshot: &LiveSessionSnapshot,
    session_id: &str,
) -> Option<String> {
    live_agent_name_for_id(
        snapshot
            .sessions()?
            .iter()
            .map(|(name, kind)| (name.as_str(), kind.map(SessionKind::as_marker))),
        session_id,
        |name| snapshot.pane_dead(name),
    )
}

/// [`live_agent_name_for_id_in`] against a scan the caller has just taken,
/// as `(name, kind marker)` pairs.
pub(crate) fn live_agent_name_for_id<'a>(
    live: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    session_id: &str,
    pane_dead: impl Fn(&str) -> bool,
) -> Option<String> {
    let suffix = id_suffix(session_id);
    let agent = NameShape::agent(&suffix);
    let mut matches = live
        .into_iter()
        .filter(|(name, marker)| agent.matches_marked(name, *marker) && !pane_dead(name));
    let (name, _) = matches.next()?;
    matches.next().is_none().then(|| name.to_owned())
}

/// [`live_any_kind_name_for_id`] against an already-taken snapshot, so a batch
/// of lookups costs one observation instead of one per instance.
pub(crate) fn live_any_kind_name_for_id_in(
    snapshot: &LiveSessionSnapshot,
    session_id: &str,
) -> Option<String> {
    let sessions = snapshot.sessions()?;
    live_any_kind_name_for_id(
        sessions
            .iter()
            .map(|(name, kind)| (name.as_str(), kind.map(SessionKind::as_marker))),
        session_id,
        |name| snapshot.pane_dead(name),
    )
}

/// The live tmux session name carrying `session_id`'s `_<id8>` tail, preferring
/// the agent pane, then a paired terminal, then a container terminal, skipping
/// dead panes (tool sub-sessions never match any of these shapes). Unlike
/// [`resolve_agent_session_name`] this takes no title-derived name: it is an
/// id -> live-name lookup for liveness checks and poller-spawn resolution,
/// where any live pane for the id is evidence the session exists. Matching runs
/// through [`NameShape`] so the name shapes stay the single source of truth.
pub(crate) fn live_any_kind_name_for_id<'a>(
    live: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    session_id: &str,
    pane_dead: impl Fn(&str) -> bool,
) -> Option<String> {
    let suffix = id_suffix(session_id);
    let agent = NameShape::agent(&suffix);
    let terminal = NameShape::terminal(&suffix);
    let container = NameShape::container(&suffix);
    let (mut agent_hit, mut terminal_hit, mut container_hit) = (None, None, None);
    for (name, marker) in live {
        let bucket = if agent.matches_marked(name, marker) {
            &mut agent_hit
        } else if terminal.matches_marked(name, marker) {
            &mut terminal_hit
        } else if container.matches_marked(name, marker) {
            &mut container_hit
        } else {
            continue;
        };
        if bucket.is_none() && !pane_dead(name) {
            *bucket = Some(name.to_string());
        }
    }
    agent_hit.or(terminal_hit).or(container_hit)
}

/// Name-only pairs for a caller with no kind markers to offer.
#[cfg(test)]
fn unmarked<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> impl Iterator<Item = (&'a str, Option<&'a str>)> {
    names.into_iter().map(|name| (name, None))
}

/// The tmux session name to act on for one of a session's panes, resolved
/// against `live_names` (any iterator of live tmux session names).
///
/// `derived` is the title-derived name and stays the answer unless it is absent
/// from `live_names` while exactly one other live session fits `shape`. That
/// one case is a session whose stored title moved without its tmux session
/// being renamed: adopting the live name keeps stop / archive / trash / attach
/// / status pointed at the running pane instead of a name that never existed,
/// and keeps `create` from spawning a second pane beside it. Two candidates are
/// ambiguous, so `derived` wins there as well.
pub(crate) fn resolve_session_name<'a>(
    live: impl IntoIterator<Item = (&'a str, Option<&'a str>)>,
    derived: &'a str,
    shape: &NameShape,
) -> &'a str {
    let mut adopted: Option<&str> = None;
    let mut ambiguous = false;
    let mut derived_is_live = false;
    for (name, marker) in live {
        // A live derived name wins even if it fails the shape, unless it is marked
        // as another kind.
        if name == derived {
            derived_is_live = SessionKind::from_marker(marker.unwrap_or_default())
                .is_none_or(|kind| kind == shape.kind);
            continue;
        }
        if !shape.matches_marked(name, marker) {
            continue;
        }
        if adopted.replace(name).is_some() {
            ambiguous = true;
        }
    }
    match adopted {
        Some(name) if !derived_is_live && !ambiguous => name,
        _ => derived,
    }
}

pub(crate) fn pane_metadata_for_shape<'a>(
    panes: &'a HashMap<String, PaneMetadata>,
    derived: &str,
    shape: &NameShape,
) -> anyhow::Result<Option<(&'a str, &'a PaneMetadata)>> {
    if let Some((name, metadata)) = panes.get_key_value(derived) {
        return Ok(Some((name.as_str(), metadata)));
    }
    let mut matches = panes.iter().filter(|(name, _)| shape.matches(name));
    let found = matches.next();
    anyhow::ensure!(matches.next().is_none(), "Pane identity is ambiguous");
    Ok(found.map(|(name, metadata)| (name.as_str(), metadata)))
}

pub fn agent_pane_metadata_in<'a>(
    panes: &'a HashMap<String, PaneMetadata>,
    id: &str,
    title: &str,
) -> anyhow::Result<Option<(&'a str, &'a PaneMetadata)>> {
    let derived = Session::generate_name(id, title);
    pane_metadata_for_shape(panes, &derived, &NameShape::agent(&id_suffix(id)))
}

/// Launch admission never treats multiple marked candidates as an absent
/// title-derived name. Keep this stricter view separate from display resolution.
fn with_unique_agent_session_name<T>(
    id: &str,
    read: impl FnOnce(Option<&str>) -> T,
) -> anyhow::Result<T> {
    use crate::session::LaunchIndeterminateCause;
    match refresh_session_cache() {
        SessionCacheRefresh::NoServer => return Ok(read(None)),
        SessionCacheRefresh::Unknown => {
            return Err(LaunchIndeterminateCause::ObservationFailed.into());
        }
        SessionCacheRefresh::Populated => {}
    }
    let cache = SESSION_CACHE
        .read()
        .map_err(|_| LaunchIndeterminateCause::ObservationFailed)?;
    let sessions = cache
        .data
        .as_ref()
        .ok_or(LaunchIndeterminateCause::ObservationFailed)?;
    let suffix = id_suffix(id);
    let shape = NameShape::agent(&suffix);
    let mut candidates = sessions.iter().filter(|(name, session)| {
        shape.matches_marked(name, session.kind.map(SessionKind::as_marker))
    });
    let selected = candidates.next();
    anyhow::ensure!(
        candidates.next().is_none(),
        LaunchIndeterminateCause::OwnershipUnproven
    );
    Ok(read(selected.map(|(name, _)| name.as_str())))
}

/// Select a fresh, unique Agent candidate, including corpses; unknown or
/// ambiguous inventory is an error, not absence or a readiness observation.
pub fn unique_agent_session_name(id: &str) -> anyhow::Result<Option<String>> {
    with_unique_agent_session_name(id, |name| name.map(str::to_owned))
}

/// Check the same launch-only uniqueness contract without copying a name.
pub(crate) fn unique_agent_session_presence(id: &str) -> anyhow::Result<SessionExistence> {
    with_unique_agent_session_name(id, |name| {
        if name.is_some() {
            SessionExistence::Present
        } else {
            SessionExistence::Absent
        }
    })
}

/// `resolve_session_name` for the agent pane, against names alone: with no
/// kind marker every name falls back to its shape, which cannot separate an
/// agent titled `term Foo` from a paired terminal. Callers reading the shared
/// scan resolve through `live_session_name`, which does have the markers.
pub fn resolve_agent_session_name<'a>(
    live_names: impl IntoIterator<Item = &'a str>,
    session_id: &str,
    derived: &'a str,
) -> String {
    let suffix = id_suffix(session_id);
    resolve_session_name(
        live_names.into_iter().map(|name| (name, None)),
        derived,
        &NameShape::agent(&suffix),
    )
    .to_owned()
}

/// [`resolve_agent_session_name`] against a [`batch_pane_metadata`] snapshot
/// the caller is about to index, with an O(1) fast path for the overwhelmingly
/// common case where the derived name is live. Without it the per-instance poll
/// loops would each scan every live session on every pass.
pub fn resolve_agent_session_name_in(
    pane_metadata: &HashMap<String, PaneMetadata>,
    session_id: &str,
    derived: &str,
) -> String {
    if pane_metadata.contains_key(derived) {
        return derived.to_string();
    }
    resolve_agent_session_name(
        pane_metadata.keys().map(String::as_str),
        session_id,
        derived,
    )
}

/// [`resolve_session_name`] against the shared session cache, refreshing a
/// stale snapshot once. Falls back to `derived` when the tmux server cannot be
/// reached, matching every other lookup here: an unreachable server is not
/// evidence about any name.
///
/// Every session kind's `resolve_name` goes through this, so a retitled
/// session's agent pane, paired terminals, and tool sub-sessions all stay
/// reachable under their original names.
pub(crate) fn live_session_name(derived: &str, shape: &NameShape) -> String {
    if let Some(name) = session_name_from_cache(derived, shape) {
        return name;
    }
    refresh_session_cache();
    session_name_from_cache(derived, shape).unwrap_or_else(|| derived.to_string())
}

/// Display variant of live_session_name, answered from the last successful
/// snapshot only and never refreshing. Display keeps using that map while it
/// is stale or an unexpected refresh fails; only a populated miss or recognized
/// no-server response changes visible liveness. Paint must never wait on tmux,
/// so this path has no synchronous fallback.
pub(crate) fn session_name_for_display(derived: &str, shape: &NameShape) -> String {
    let Ok(cache) = SESSION_CACHE.read() else {
        return derived.to_string();
    };
    resolve_session_name_from_snapshot(cache.data.as_ref(), derived, shape)
}

/// `session_name_for_display` for the agent pane.
pub(crate) fn agent_session_name_for_display(session_id: &str, derived: &str) -> String {
    let suffix = id_suffix(session_id);
    session_name_for_display(derived, &NameShape::agent(&suffix))
}

/// `live_session_name` for the agent pane.
pub fn live_agent_session_name(session_id: &str, derived: &str) -> String {
    let suffix = id_suffix(session_id);
    live_session_name(derived, &NameShape::agent(&suffix))
}

fn resolve_session_name_from_snapshot(
    sessions: Option<&HashMap<String, LiveSession>>,
    derived: &str,
    shape: &NameShape,
) -> String {
    let Some(sessions) = sessions else {
        return derived.to_string();
    };
    // The fast path requires the live derived name to be this kind.
    if sessions
        .get(derived)
        .is_some_and(|session| session.kind.is_none_or(|kind| kind == shape.kind))
    {
        return derived.to_string();
    }
    resolve_session_name(
        sessions
            .iter()
            .map(|(name, session)| (name.as_str(), session.kind.map(SessionKind::as_marker))),
        derived,
        shape,
    )
    .to_owned()
}

/// Resolve from the current authoritative cache snapshot without spawning.
/// Returns None only when the snapshot is stale or the lock is poisoned, so
fn session_name_from_cache(derived: &str, shape: &NameShape) -> Option<String> {
    let cache = SESSION_CACHE.read().ok()?;
    let fresh = cache
        .time
        .map(|t| t.elapsed() <= CACHE_TTL)
        .unwrap_or(false);
    if !fresh {
        return None;
    }
    if cache.outcome == SessionCacheRefresh::Unknown {
        return Some(derived.to_string());
    }
    Some(resolve_session_name_from_snapshot(
        cache.data.as_ref(),
        derived,
        shape,
    ))
}

/// Force-stop every aoe-owned tmux session in this namespace.
/// Return the number killed and refresh the session cache once.
///
/// `Err` means the `tmux list-sessions` process could not be spawned (e.g.
/// tmux is not installed), which callers should treat as a failed surface. A
/// non-zero exit (no server running, hence no sessions) is `Ok(0)`, and
/// per-session kills stay best-effort.
///
/// ponytail: per-session `kill_process_tree` is sequential and each does a
/// fixed 100ms SIGTERM grace, so a sweep of N sessions blocks ~N*100ms. Fine
/// for a panic button with a handful of sessions; if counts grow, batch the
/// SIGTERM across all pids, wait once, then SIGKILL survivors.
pub fn stop_all_sessions() -> anyhow::Result<usize> {
    let output = tmux_query_command()
        .args(["list-sessions", "-F", "#{session_name}"])
        .output()
        .map_err(|e| anyhow::anyhow!("tmux list-sessions spawn failed: {e}"))?;

    let mut matched = false;
    let killed = if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        stop_aoe_sessions(stdout.lines(), |name| {
            matched = true;
            if let Some(pid) = crate::process::get_pane_pid(name) {
                crate::process::kill_process_tree(pid);
            }
            utils::kill_session_if_present(name).is_ok()
        })
    } else {
        0
    };

    if matched {
        refresh_session_cache();
    }
    Ok(killed)
}

fn stop_aoe_sessions<'a>(
    names: impl Iterator<Item = &'a str>,
    mut stop: impl FnMut(&str) -> bool,
) -> usize {
    names
        .filter(|name| is_aoe_session(name))
        .filter(|name| stop(name))
        .count()
}

const PANE_METADATA_FORMAT: &str = concat!(
    "#{session_name}|#{session_id}|#{pane_id}|#{@aoe_kind}|#{pane_index}|#{window_index}|#{pane_dead}|#{window_width}|#{window_height}",
    "|#{pane_current_command}",
    "|#{pane_start_command}|#{pane_pid}\x1f#{window_activity}\x1f#{@aoe_tool_owner}\x1f#{pane_title}"
);

/// Read pane zero of the first window without querying unrelated sessions.
pub fn agent_pane_metadata_by_name(
    name: &str,
    deadline: &TmuxCommandDeadline,
) -> anyhow::Result<Option<PaneMetadata>> {
    read_agent_pane_metadata(name, None, deadline)
}

pub fn agent_pane_metadata_on_server(
    name: &str,
    server: &crate::session::TmuxServerIdentity,
    deadline: &TmuxCommandDeadline,
) -> anyhow::Result<Option<PaneMetadata>> {
    read_agent_pane_metadata(name, Some(server), deadline)
}

fn read_agent_pane_metadata(
    name: &str,
    server: Option<&crate::session::TmuxServerIdentity>,
    deadline: &TmuxCommandDeadline,
) -> anyhow::Result<Option<PaneMetadata>> {
    let target = format!("={name}:");
    let mut command = match server {
        Some(server) => {
            let mut command = tmux_query_command_for_socket(&server.socket);
            command.args([
                "list-panes",
                "-t",
                &target,
                "-F",
                "#{?pane_active,#{pid},}",
                ";",
            ]);
            command
        }
        None => tmux_query_command(),
    };
    command.args([
        "list-panes",
        "-s",
        "-t",
        &target,
        "-F",
        PANE_METADATA_FORMAT,
    ]);
    let output = deadline.run(&mut command)?;
    anyhow::ensure!(output.status.success(), "agent pane inspection failed");
    let mut rows = std::str::from_utf8(&output.stdout)?;
    if let Some(server) = server {
        let Some((pid, panes)) = rows.trim_start_matches('\n').split_once('\n') else {
            return Ok(None);
        };
        if pid.trim().parse::<u32>().ok() != Some(server.pid)
            || !crate::process::process_birth_is_live(server.pid, &server.birth)?
        {
            return Ok(None);
        }
        rows = panes;
    }
    Ok(parse_pane_metadata(rows)
        .remove(name)
        .filter(|pane| pane.first_window))
}

/// Fetch the first pane of each aoe session.
///
/// An empty map proves absence. A missing server or a successful empty session
/// inventory also proves absence when `list-panes` has no current target.
/// Other query failures return `Err`; recovery and status pollers must retain
/// possibly-live resources until a later successful inventory.
pub fn batch_pane_metadata() -> anyhow::Result<HashMap<String, PaneMetadata>> {
    batch_pane_metadata_before(&TmuxCommandDeadline::new())
}

pub(crate) fn batch_pane_metadata_before(
    deadline: &TmuxCommandDeadline,
) -> anyhow::Result<HashMap<String, PaneMetadata>> {
    let start = Instant::now();
    let format = PANE_METADATA_FORMAT;
    let mut command = tmux_query_command();
    command.args(["list-panes", "-a", "-F", format]);
    let output = deadline.run(&mut command);

    let result: anyhow::Result<HashMap<String, PaneMetadata>> = match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut panes = parse_pane_metadata(&stdout);
            // Exact agent capture, like legacy tool adoption, needs the server birth that
            // owned the pane IDs. Ordinary pane status remains usable without that proof.
            // An unmarked legacy agent can have a title that looks like an auxiliary name.
            let agent_candidate = |pane: &PaneMetadata| {
                pane.session_kind
                    .as_deref()
                    .is_none_or(|marker| marker == SessionKind::Agent.as_marker())
            };
            if panes.iter().any(|(name, pane)| {
                agent_candidate(pane)
                    || (name.starts_with(TOOL_PREFIX)
                        && (pane.pane_dead || matches!(pane.tool_owner, ToolPaneOwner::Unmarked)))
            }) {
                if let Ok(server) = ToolSession::server_identity_before(deadline) {
                    let mut command = tmux_query_command_for_socket(&server.socket);
                    command.args([
                        "display-message",
                        "-p",
                        "#{pid}",
                        ";",
                        "list-panes",
                        "-a",
                        "-F",
                        format,
                    ]);
                    if let Ok(output) = deadline.run(&mut command) {
                        let output_text = String::from_utf8_lossy(&output.stdout);
                        if let Some((pid, rows)) = output_text.split_once('\n') {
                            if output.status.success()
                                && pid.trim().parse::<u32>().ok() == Some(server.pid)
                                && crate::process::process_birth_is_live(server.pid, &server.birth)
                                    .unwrap_or(false)
                            {
                                panes = parse_pane_metadata(rows);
                                let server = std::sync::Arc::new(server);
                                for (name, pane) in &mut panes {
                                    if agent_candidate(pane) || name.starts_with(TOOL_PREFIX) {
                                        pane.server = Some(server.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Ok(panes)
        }
        Ok(out) => {
            let confirmed_empty = if out.stderr.trim_ascii() == b"no current target" {
                let inventory = deadline.run(tmux_query_command().args([
                    "list-sessions",
                    "-F",
                    "#{session_name}",
                ]))?;
                inventory.status.success() && inventory.stdout.is_empty()
            } else {
                false
            };
            if tmux_no_server_running(&out.stderr) || confirmed_empty {
                tracing::trace!(target: "tmux.pane", "tmux inventory confirms no panes");
                Ok(HashMap::new())
            } else {
                tracing::warn!(
                    target: "tmux.pane",
                    status = ?out.status,
                    stderr_bytes = out.stderr.len(),
                    "list-panes returned non-zero",
                );
                Err(anyhow::anyhow!(
                    "tmux list-panes returned non-zero status: {:?}",
                    out.status
                ))
            }
        }
        Err(e) => {
            tracing::warn!(target: "tmux.pane", error = %e, "list-panes spawn failed");
            Err(anyhow::Error::new(e).context("tmux list-panes spawn failed"))
        }
    };

    // Trace: polled every ~2s.
    tracing::trace!(
        target: "tmux.pane",
        sessions = result.as_ref().map(|m| m.len()).unwrap_or(0),
        duration_ms = start.elapsed().as_millis() as u64,
        "batch pane metadata fetched",
    );
    result
}

/// Names of aoe tmux sessions that currently have at least one attached
/// client, from a single `tmux list-sessions` call.
///
/// Used by the idle auto-stop reapers (#1690) to spare a session the user is
/// reading. Returns `Err` when the underlying tmux call fails to spawn or
/// exits non-zero: callers MUST treat `Err` as "don't know, skip this reap
/// pass" rather than "nothing attached", so a transient tmux glitch cannot
/// kill a pane the user is sitting in.
pub fn attached_session_names() -> anyhow::Result<HashSet<String>> {
    let output = tmux_query_command()
        .args(["list-sessions", "-F", "#{session_name}|#{session_attached}"])
        .output();

    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let mut attached = HashSet::new();
            for line in stdout.lines() {
                if let Some((name, flag)) = line.split_once(FIELD_SEP) {
                    // `#{session_attached}` is the attached client count; any
                    // non-zero value means a client is attached.
                    if name.starts_with(SESSION_PREFIX) && flag.trim() != "0" {
                        attached.insert(name.to_string());
                    }
                }
            }
            Ok(attached)
        }
        Ok(out) => {
            if tmux_no_server_running(&out.stderr) {
                tracing::trace!(target: "tmux.cache", "no tmux server running; nothing attached");
                Ok(HashSet::new())
            } else {
                tracing::warn!(
                    target: "tmux.cache",
                    status = ?out.status,
                    "list-sessions (attached) returned non-zero",
                );
                Err(anyhow::anyhow!(
                    "tmux list-sessions returned non-zero status: {:?}",
                    out.status
                ))
            }
        }
        Err(e) => {
            tracing::warn!(target: "tmux.cache", error = %e, "list-sessions (attached) spawn failed");
            Err(anyhow::anyhow!("tmux list-sessions spawn failed: {}", e))
        }
    }
}

/// Names of aoe tmux sessions in use: a client is attached, a live view holds the size, or a pane
/// is open beside the agent's own, whatever runs in it. `Err` means "don't know", as in
/// [`attached_session_names`].
pub fn busy_session_names() -> anyhow::Result<HashSet<String>> {
    let format =
        "#{session_name}|#{session_attached}|#{@aoe_size_owner_hb}|#{@aoe_kind}|#{pane_dead}";
    let mut command = tmux_query_command();
    command.args(["list-panes", "-a", "-F", format]);
    let output = run_tmux_command_with_timeout(&mut command)?;
    if output.status.success() {
        let panes = String::from_utf8_lossy(&output.stdout);
        let now_ms = crate::time::Timestamp::now().as_millis();
        return Ok(parse_busy_sessions(&panes, now_ms));
    }
    // A server without sessions has no current target.
    let empty = tmux_no_server_running(&output.stderr)
        || output.stderr.trim_ascii() == b"no current target";
    anyhow::ensure!(empty, "tmux list-panes returned {}", output.status);
    Ok(HashSet::new())
}

fn parse_busy_sessions(panes: &str, now_ms: i64) -> HashSet<String> {
    let mut busy = HashSet::new();
    let mut previous = "";
    for pane in panes.lines() {
        let fields: Vec<&str> = pane.split(FIELD_SEP).collect();
        let [name, attached, heartbeat, marker, dead] = fields[..] else {
            continue;
        };
        // tmux lists the agent's own pane first. A container terminal has the agent's marker too.
        let agents_own = std::mem::replace(&mut previous, name) != name
            && SessionKind::of(name, Some(marker)) == Some(SessionKind::Agent)
            && !name.starts_with(CONTAINER_TERMINAL_PREFIX);
        let shown = attached != "0"
            || heartbeat
                .parse::<i64>()
                .is_ok_and(|at| now_ms - at <= SIZE_OWNER_TTL.as_millis() as i64);
        if shown || !agents_own && dead != "1" {
            busy.insert(name.to_owned());
        }
    }
    busy
}

fn find_escaped_tail_sep(line: &str, from: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let separator = ESCAPED_TAIL_SEP.as_bytes();
    let mut offset = from;
    while offset + separator.len() <= bytes.len() {
        if bytes[offset..].starts_with(separator) {
            let preceding_slashes = bytes[..offset]
                .iter()
                .rev()
                .take_while(|&&byte| byte == b'\\')
                .count();
            if preceding_slashes % 2 == 0 {
                return Some(offset);
            }
        }
        offset += 1;
    }
    None
}

fn split_pane_metadata_field(line: &str) -> (&str, Option<&str>) {
    if let Some((field, rest)) = line.split_once(TAIL_SEP) {
        return (field, Some(rest));
    }
    match find_escaped_tail_sep(line, 0) {
        Some(index) => (
            &line[..index],
            Some(&line[index + ESCAPED_TAIL_SEP.len()..]),
        ),
        None => (line, None),
    }
}

fn split_pane_metadata_tail(line: &str) -> (&str, Option<&str>, Option<&str>, Option<&str>) {
    let (head, tail) = split_pane_metadata_field(line);
    let Some(tail) = tail else {
        return (head, None, None, None);
    };
    let (activity, tail) = split_pane_metadata_field(tail);
    let Some(tail) = tail else {
        return (head, Some(activity), None, None);
    };
    let (owner, title) = split_pane_metadata_field(tail);
    (head, Some(activity), Some(owner), title)
}

/// Parse the output of `tmux list-panes -a` into a map of session name to pane metadata.
/// Filters to aoe sessions, pane index 0, and takes only the first window per session.
fn parse_pane_metadata(output: &str) -> HashMap<String, PaneMetadata> {
    let mut map = HashMap::new();
    // Lowest window index per session, and the window each kept pane came from.
    let mut lowest_window: HashMap<String, u32> = HashMap::new();
    let mut kept_window: HashMap<String, Option<u32>> = HashMap::new();

    for line in output.lines() {
        // tmux 3.4 renders TAIL_SEP in octal; newer versions emit the raw byte.
        let (line, activity, tool_owner, pane_title) = split_pane_metadata_tail(line);
        let tool_owner = match tool_owner {
            None | Some("") => ToolPaneOwner::Unmarked,
            Some(value) => match serde_json::from_str::<(String, String)>(value) {
                Ok((instance_id, tool_name)) => ToolPaneOwner::Named {
                    instance_id,
                    tool_name,
                },
                Err(_) => ToolPaneOwner::Invalid,
            },
        };
        let window_activity = activity.and_then(|a| a.trim().parse::<i64>().ok());
        let mut parts = line.splitn(11, FIELD_SEP);
        let (
            Some(session_name),
            Some(session_id),
            Some(pane_id),
            Some(session_kind),
            Some(pane_index),
            Some(window_index),
            Some(pane_dead),
            Some(window_width),
            Some(window_height),
            Some(pane_current_command),
            Some(rest),
        ) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        )
        else {
            continue;
        };
        if !session_id
            .strip_prefix('$')
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|ch| ch.is_ascii_digit()))
            || !utils::is_pane_id(pane_id)
        {
            continue;
        }
        let window_size = window_width
            .parse::<u16>()
            .ok()
            .zip(window_height.parse::<u16>().ok());
        // The start command may contain the separator, so split the pid off the end.
        let Some((pane_start_command, pane_pid)) = rest.rsplit_once(FIELD_SEP) else {
            continue;
        };
        let pane_pid = pane_pid
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|&pid| pid > 0 && i32::try_from(pid).is_ok());
        if !session_name.starts_with(SESSION_PREFIX) {
            continue;
        }

        let window_index = window_index.parse::<u32>().ok();
        if let Some(window) = window_index {
            let lowest = lowest_window
                .entry(session_name.to_string())
                .or_insert(window);
            *lowest = (*lowest).min(window);
        }

        // Only take pane 0 (the agent pane). aoe pins pane-base-index to 0.
        if pane_index != "0" {
            continue;
        }

        // First occurrence per session = first window's pane 0 (list-panes
        // returns windows in index order).
        if map.contains_key(session_name) {
            continue;
        }

        kept_window.insert(session_name.to_string(), window_index);
        map.insert(
            session_name.to_string(),
            PaneMetadata {
                server: None,
                session_id: session_id.to_owned(),
                pane_id: pane_id.to_owned(),
                session_kind: (!session_kind.is_empty()).then(|| session_kind.to_owned()),
                tool_owner,
                pane_dead: pane_dead == "1",
                pane_pid,
                first_window: false,
                pane_current_command: if pane_current_command.is_empty() {
                    None
                } else {
                    Some(pane_current_command.to_string())
                },
                pane_start_command_is_protected: pane_start_command
                    .contains(utils::PANE_ENV_FILE_PREFIX),
                pane_title: pane_title.map(str::to_owned),
                window_activity,
                window_size,
            },
        );
    }

    for (name, pane) in &mut map {
        pane.first_window = matches!(
            (kept_window.get(name), lowest_window.get(name)),
            (Some(Some(kept)), Some(lowest)) if kept == lowest
        );
    }
    map
}

/// Observed window geometry for `session_name` from the shared list-panes
/// snapshot, with the snapshot's observation time: the instant captured
/// before the `list-panes` fork, not when the result was published. `None`
/// when the snapshot is absent, failed, or does not include the session.
pub fn observed_window_size_from_cache(session_name: &str) -> Option<((u16, u16), Instant)> {
    let cache = PANE_META_CACHE.read().ok()?;
    let time = cache.time?;
    let size = cache.data.as_ref()?.get(session_name)?.window_size?;
    Some((size, time))
}

/// Test-only: inject a synthetic session name into the cache so
/// callers of `session_exists_from_cache` see it as present. Used
/// by live-send tests that install a fake `LiveSendState` without a
/// real tmux pane; without this the per-keystroke drift check
/// (which calls `session_exists_from_cache`) trips in CI runs that
/// have already populated the cache via the e2e suite, causing the
/// drift detector to flag the fake session as gone.
#[cfg(any(test, debug_assertions))]
pub fn test_inject_session_into_cache(name: &str) {
    if let Ok(mut cache) = SESSION_CACHE.write() {
        let map = cache.data.get_or_insert_with(HashMap::new);
        map.insert(name.to_string(), LiveSession::unmarked());
        cache.time = Some(Instant::now());
        cache.outcome = SessionCacheRefresh::Populated;
    }
}

/// Test-only instrumentation at the process's single tmux entry point.
///
/// `tmux_command()` records one hit per invocation on the *current* thread
/// while that thread is armed, so a paint-path regression test can assert
/// zero forks from the render thread while worker threads (capture, live
/// send) fork freely. Never compiled outside `cfg(test)`.
#[cfg(any(test, debug_assertions))]
pub mod fork_probe {
    use std::cell::Cell;

    thread_local! {
        static ARMED: Cell<bool> = const { Cell::new(false) };
        static COUNT: Cell<u64> = const { Cell::new(0) };
    }

    /// Arms fork counting for the calling thread until the guard drops.
    pub struct Guard;

    pub fn arm() -> Guard {
        ARMED.with(|a| a.set(true));
        Guard
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            ARMED.with(|a| a.set(false));
        }
    }

    pub(crate) fn record() {
        if ARMED.with(Cell::get) {
            COUNT.with(|c| c.set(c.get() + 1));
        }
    }

    /// Returns the armed thread's fork count since the last call.
    pub fn take() -> u64 {
        COUNT.with(|c| {
            let n = c.get();
            c.set(0);
            n
        })
    }
}

/// Test-only RAII guard for tests that force `SESSION_CACHE` into a known
/// state (e.g. simulating a server-unreachable snapshot for
/// [`probe_session_existence`]). Captures the prior cache on construction and
/// restores it on `Drop`, so a mid-test panic can never leak a forced cache
/// state into a later test; pair with `#[serial_test::serial]` since the
/// cache is process-global.
#[cfg(any(test, debug_assertions))]
pub struct SessionCacheGuard {
    prev_data: Option<HashMap<String, LiveSession>>,
    prev_time: Option<Instant>,
    prev_refresh_id: u64,
    prev_outcome: SessionCacheRefresh,
    forced_snapshot: bool,
}

#[cfg(any(test, debug_assertions))]
impl SessionCacheGuard {
    pub fn capture() -> Self {
        Self::capture_inner(true)
    }

    /// Save and restore the cache without suppressing refresh publication.
    #[cfg(test)]
    pub(crate) fn capture_restore_only() -> Self {
        Self::capture_inner(false)
    }

    fn capture_inner(forced_snapshot: bool) -> Self {
        // The lock makes guard registration and the state snapshot atomic
        // against a concurrent refresh publisher.
        let cache = SESSION_CACHE.write().expect("session cache lock");
        if forced_snapshot {
            FORCED_SESSION_CACHE_GUARDS.fetch_add(1, Ordering::SeqCst);
        }
        Self {
            prev_data: cache.data.clone(),
            prev_time: cache.time,
            prev_refresh_id: cache.refresh_id,
            prev_outcome: cache.outcome,
            forced_snapshot,
        }
    }

    /// Force a fresh "server unreachable" snapshot: mirrors what
    /// `refresh_session_cache` writes when `list-sessions` fails.
    pub fn force_unreachable(&self) {
        if let Ok(mut cache) = SESSION_CACHE.write() {
            cache.data = None;
            cache.time = Some(Instant::now());
            cache.outcome = SessionCacheRefresh::Unknown;
        }
    }

    /// Pin names in a snapshot that never expires: the guard blocks refreshes, so past
    /// `CACHE_TTL` a slow test would read its own live session as unreachable.
    pub fn force_present(&self, names: &[&str]) {
        if let Ok(mut cache) = SESSION_CACHE.write() {
            cache.data = Some(
                names
                    .iter()
                    .map(|n| (n.to_string(), LiveSession::unmarked()))
                    .collect(),
            );
            cache.time = Some(Instant::now() + Duration::from_secs(3600));
            cache.outcome = SessionCacheRefresh::Populated;
        }
    }

    /// Force an EXPIRED snapshot with data intact: what the shared cache
    /// looks like just past `CACHE_TTL` after a successful refresh. Paint
    /// must answer from it anyway instead of re-forking.
    pub fn force_stale(&self) {
        if let Ok(mut cache) = SESSION_CACHE.write() {
            cache.time = Some(Instant::now() - CACHE_TTL - Duration::from_secs(1));
        }
    }
}

#[cfg(any(test, debug_assertions))]
impl Drop for SessionCacheGuard {
    fn drop(&mut self) {
        // Deregistered under the same lock the restore takes, mirroring
        // `capture`: a refresh arriving mid-drop is either suppressed or lands
        // on top of the restored snapshot, never dropped on the floor.
        let mut cache = SESSION_CACHE.write();
        if let Ok(cache) = cache.as_mut() {
            cache.data = self.prev_data.take();
            cache.time = self.prev_time;
            cache.refresh_id = self.prev_refresh_id;
            cache.outcome = self.prev_outcome;
        }
        if self.forced_snapshot {
            FORCED_SESSION_CACHE_GUARDS.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// [`SessionCacheGuard`] for `PANE_META_CACHE`: captures the prior snapshot
/// and restores it on `Drop` so a mid-test panic cannot leak a forced state
/// into a later test. Pair with `#[serial_test::serial]`.
#[cfg(any(test, debug_assertions))]
pub struct PaneMetaCacheGuard {
    prev_data: Option<std::sync::Arc<HashMap<String, PaneMetadata>>>,
    prev_time: Option<Instant>,
    prev_refresh_id: u64,
}

#[cfg(any(test, debug_assertions))]
impl PaneMetaCacheGuard {
    pub fn capture() -> Self {
        let cache = PANE_META_CACHE.read().expect("pane meta cache lock");
        Self {
            prev_data: cache.data.clone(),
            prev_time: cache.time,
            prev_refresh_id: cache.refresh_id,
        }
    }

    /// Force a fresh snapshot that carries no data: what `refresh_pane_meta_cache`
    /// writes when `batch_pane_metadata` fails.
    pub fn force_failed_refresh(&self) {
        if let Ok(mut cache) = PANE_META_CACHE.write() {
            cache.data = None;
            cache.time = Some(Instant::now());
        }
    }
    /// Force an EXPIRED snapshot: the past-`CACHE_TTL` state that paint must
    /// answer from without re-forking once display helpers are cache-only.
    pub fn force_stale(&self) {
        if let Ok(mut cache) = PANE_META_CACHE.write() {
            cache.time = Some(Instant::now() - CACHE_TTL - Duration::from_secs(1));
        }
    }
}
#[cfg(any(test, debug_assertions))]
impl Drop for PaneMetaCacheGuard {
    fn drop(&mut self) {
        if let Ok(mut cache) = PANE_META_CACHE.write() {
            cache.data = self.prev_data.take();
            cache.time = self.prev_time;
            cache.refresh_id = self.prev_refresh_id;
        }
    }
}

/// Test-only owner for a held [`AGENT_PROBE_LOCK`] guard plus the worker that
/// is blocked on it. `Drop` releases the lock and then joins, so a panicking
/// assertion cannot detach the worker and let it clear the memo after
/// [`AgentAvailabilityGuard`] has restored it. Declare it after that guard so
/// it drops first.
#[cfg(test)]
pub(crate) struct BlockedProbeWorker<'a> {
    guard: Option<std::sync::MutexGuard<'a, ()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(test)]
impl<'a> BlockedProbeWorker<'a> {
    pub(crate) fn new(
        guard: std::sync::MutexGuard<'a, ()>,
        handle: std::thread::JoinHandle<()>,
    ) -> Self {
        Self {
            guard: Some(guard),
            handle: Some(handle),
        }
    }

    /// Release the lock and wait for the worker, so assertions after this run
    /// against a settled memo. Idempotent; `Drop` is then a no-op.
    pub(crate) fn release_and_join(&mut self) {
        drop(self.guard.take());
        if let Some(handle) = self.handle.take() {
            handle.join().expect("probe worker");
        }
    }
}

#[cfg(test)]
impl Drop for BlockedProbeWorker<'_> {
    fn drop(&mut self) {
        drop(self.guard.take());
        if let Some(handle) = self.handle.take() {
            _ = handle.join();
        }
    }
}

/// Test-only RAII guard for tests that seed `AGENT_AVAILABILITY` into a known
/// state. Same shape and reason as [`SessionCacheGuard`]: the memo is
/// process-global, so a mid-test panic must not leak a seeded entry into a
/// later test and make it order-dependent. Pair with `#[serial_test::serial]`.
#[cfg(any(test, debug_assertions))]
pub struct AgentAvailabilityGuard {
    prev: Option<HashMap<String, (bool, std::time::Instant)>>,
}

#[cfg(any(test, debug_assertions))]
impl AgentAvailabilityGuard {
    pub fn capture() -> Self {
        Self {
            prev: AGENT_AVAILABILITY
                .read()
                .expect("agent availability lock")
                .clone(),
        }
    }

    /// Seed one memoized answer, as a completed probe would have published it.
    pub fn seed(&self, agent: &str, available: bool) {
        if let Ok(mut cache) = AGENT_AVAILABILITY.write() {
            cache
                .get_or_insert_with(HashMap::new)
                .insert(agent.to_string(), (available, std::time::Instant::now()));
        }
    }

    /// Backdate one entry past the TTL, as if it had been published long ago.
    #[cfg(test)]
    pub(crate) fn age_past_ttl(&self, agent: &str) {
        use std::time::{Duration, Instant};
        if let Ok(mut cache) = AGENT_AVAILABILITY.write() {
            if let Some(map) = cache.as_mut() {
                if let Some(entry) = map.get_mut(agent) {
                    entry.1 = Instant::now()
                        .checked_sub(AGENT_AVAILABILITY_TTL + Duration::from_secs(1))
                        .unwrap_or(Instant::now());
                }
            }
        }
    }

    /// Clear the memo, as `invalidate_agent_availability` does.
    #[cfg(test)]
    pub(crate) fn clear(&self) {
        if let Ok(mut cache) = AGENT_AVAILABILITY.write() {
            *cache = None;
        }
    }

    /// Whether the memo currently holds any answer.
    #[cfg(test)]
    pub(crate) fn is_populated(&self) -> bool {
        AGENT_AVAILABILITY
            .read()
            .ok()
            .and_then(|c| c.as_ref().map(|m| !m.is_empty()))
            .unwrap_or(false)
    }
}

#[cfg(any(test, debug_assertions))]
impl Drop for AgentAvailabilityGuard {
    fn drop(&mut self) {
        if let Ok(mut cache) = AGENT_AVAILABILITY.write() {
            *cache = self.prev.take();
        }
    }
}

/// How long a [`SESSION_CACHE`] snapshot is trusted before a lookup must
/// force a fresh `refresh_session_cache()` call.
const CACHE_TTL: Duration = Duration::from_secs(2);

pub fn session_exists_from_cache(name: &str) -> Option<bool> {
    let cache = SESSION_CACHE.read().ok()?;

    if cache.time.map(|t| t.elapsed() > CACHE_TTL).unwrap_or(true)
        || cache.outcome == SessionCacheRefresh::Unknown
    {
        return None;
    }

    cache.data.as_ref().map(|m| m.contains_key(name))
}

/// Cached tmux `#{session_activity}` epoch (seconds) for `name`, else `None`.
/// Read-only view over the private `SESSION_CACHE`; caller refreshes first if needed.
/// Ignores the snapshot TTL on purpose: this is a best-effort AGE hint for
/// `aoe ps`, not a liveness decision.
pub fn session_activity(name: &str) -> Option<i64> {
    let cache = SESSION_CACHE.read().ok()?;
    cache
        .data
        .as_ref()?
        .get(name)
        .map(|session| session.activity)
}

/// Tri-state result of probing whether an aoe tmux session exists, per
/// [`probe_session_existence`]. Unlike a plain `bool`, this keeps "the tmux
/// server itself was unreachable" distinct from "the server answered and the
/// session is not in its list": callers must treat `Unknown` as "don't know,
/// don't act" rather than collapsing it into `Absent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionExistence {
    /// The tmux server answered and the session is in its list.
    Present,
    /// The tmux server answered and the session is not in its list.
    Absent,
    /// The shared cache cannot establish liveness (including a recognized
    /// no-server response or an unexpected query failure). This is NOT
    /// evidence the session is gone.
    Unknown,
}

/// Derive a [`SessionExistence`] from the current cache snapshot, without
/// spawning anything. Returns `None` when the snapshot is stale (older than
/// [`CACHE_TTL`]) or the cache lock is poisoned, meaning the caller must
/// refresh before it can say anything.
fn session_existence_from_cache(name: &str) -> Option<SessionExistence> {
    let cache = SESSION_CACHE.read().ok()?;

    let fresh = cache
        .time
        .map(|t| t.elapsed() <= CACHE_TTL)
        .unwrap_or(false);
    if !fresh {
        return None;
    }
    if cache.outcome == SessionCacheRefresh::Unknown {
        return Some(SessionExistence::Unknown);
    }

    Some(match &cache.data {
        Some(map) if map.contains_key(name) => SessionExistence::Present,
        Some(_) => SessionExistence::Absent,
        // A recognized no-server response is conservative for lifecycle
        // callers: it still means the session cannot be proven absent.
        None => SessionExistence::Unknown,
    })
}
/// Read the current session cache without refreshing it. A stale or poisoned
/// snapshot remains unknown so async request handlers never spawn tmux.
pub(crate) fn cached_session_existence(name: &str) -> SessionExistence {
    session_existence_from_cache(name).unwrap_or(SessionExistence::Unknown)
}
/// Probe whether an aoe tmux session exists, distinguishing "confirmed
/// absent" from "couldn't tell because the tmux server was unreachable".
///
/// Reuses `SESSION_CACHE`: a fresh snapshot answers immediately, a stale
/// one triggers a single [`refresh_session_cache`] call and re-derives from
/// the result. Callers that only care about "known-live" (never latch a
/// destructive action on an `Unknown`) should treat `Unknown` the same as a
/// skipped pass, mirroring [`batch_pane_metadata`] and
/// [`attached_session_names`]'s `Err` convention.
pub fn probe_session_existence(name: &str) -> SessionExistence {
    if let Some(existence) = session_existence_from_cache(name) {
        return existence;
    }
    refresh_session_cache();
    session_existence_from_cache(name).unwrap_or(SessionExistence::Unknown)
}

/// Cached-positive existence hint; misses probe tmux live.
/// Claiming or creating a physical name requires `session_exists_live`.
pub fn session_exists(name: &str) -> bool {
    if session_exists_from_cache(name) == Some(true) {
        return true;
    }
    session_exists_live(name)
}

/// Probe current exact-name existence without consulting the snapshot cache.
pub(crate) fn session_exists_live(name: &str) -> bool {
    let mut command = tmux_command();
    command.args(["has-session", "-t"]).arg(format!("={name}"));
    run_tmux_command_with_timeout(&mut command)
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// tmux answered that the named session, or the whole server, does not exist.
pub fn tmux_session_absent(stderr: &[u8]) -> bool {
    tmux_no_server_running(stderr)
        || String::from_utf8_lossy(stderr)
            .lines()
            .any(|line| line.trim().starts_with("can't find "))
}

/// `true` only when tmux confirmed the session is absent; a timeout or spawn
/// failure is not evidence of absence.
pub fn session_confirmed_absent_live(name: &str) -> bool {
    let mut command = tmux_query_command();
    command.args(["has-session", "-t"]).arg(format!("={name}"));
    run_tmux_command_with_timeout(&mut command)
        .is_ok_and(|o| !o.status.success() && tmux_session_absent(&o.stderr))
}

/// Session liveness for a **render path**, answered from the shared snapshot
/// only: never a per-name probe, never a synchronous refresh.
///
/// [`session_exists`] falls through to a live `has-session` on a cache miss so
/// teardown and drift decisions can't act on a cached false negative. A row
/// glyph is neither of those, and that fallback costs one fork per call: the
/// Terminal-view list called it once per visible row per frame, which measured
/// 52ms/frame at 30 rows (1.7ms/row) against 47us for the agent view, whose
/// rows read `Instance.status` straight from the poller's batched snapshot.
///
/// The trade is that a session created since the last scan reads as absent for
/// up to `CACHE_TTL`, and an expired snapshot reads as absent until the
/// background [`spawn_snapshot_poller`] refreshes it. Call sites that start or
/// kill a pane already force a [`refresh_session_cache`], so the glyph flips
/// immediately there; the poller covers panes created behind this process's
/// back. Paint must never wait on tmux, so there is no synchronous fallback.
/// An expired or unexpectedly failed refresh retains the last successful map;
/// a populated miss or recognized no-server response removes the session.
pub fn session_exists_for_display(name: &str) -> bool {
    SESSION_CACHE
        .read()
        .ok()
        .and_then(|cache| cache.data.as_ref().map(|map| map.contains_key(name)))
        .unwrap_or(false)
}

/// Pane-dead state for a **render path**, from a shared `list-panes -a`
/// snapshot refreshed at most once per `CACHE_TTL`.
///
/// The per-name `utils::is_pane_dead` forks a `display-message` on every
/// call, so the Tool view paid two forks per row per frame (this plus
/// existence). See [`session_exists_for_display`] for the measurement and the
/// staleness trade.
///
/// Returns `false` ("not known to be dead") for a session missing from the
/// snapshot and whenever the snapshot could not be produced, matching
/// [`batch_pane_metadata`]'s contract that an `Err` means "don't know" rather
/// than "everything is dead". Callers gate on existence first, so a missing
/// key is an absent session rather than a live pane.
pub fn pane_dead_for_display(name: &str) -> bool {
    pane_dead_from_cache(name).unwrap_or(false)
}

/// Resolve from the current pane snapshot without spawning. `None` only when
/// the snapshot is stale or the lock is poisoned, so the caller knows a
/// refresh could still change the answer. A fresh snapshot with no data is an
/// answer (`Some(false)`, "can't tell, don't claim dead"), not a stale one, or
/// every row would re-refresh into the same failure.
fn pane_dead_from_cache(name: &str) -> Option<bool> {
    let cache = PANE_META_CACHE.read().ok()?;
    if cache.time.map(|t| t.elapsed() > CACHE_TTL).unwrap_or(true) {
        return None;
    }
    Some(
        cache
            .data
            .as_ref()
            .and_then(|map| map.get(name))
            .is_some_and(|meta| meta.pane_dead),
    )
}

/// Repopulate [`PANE_META_CACHE`]. The timestamp is stamped even when the
/// query fails, so a tmux outage costs one fork per poller cycle
/// ([`CACHE_TTL`] / 2) instead of one per row per frame.
///
/// `taken_at` must be captured BEFORE the `list-panes` fork: consumers
/// compare it against their own write times (`passive_synced_contradicted`),
/// and a publish-time stamp would let a listing that read pre-resize sizes,
/// then stalled past the resize's adoption, masquerade as a fresher
/// observation.
fn publish_pane_meta_cache(
    refresh_id: u64,
    data: Option<std::sync::Arc<HashMap<String, PaneMetadata>>>,
    taken_at: Instant,
) -> bool {
    let Ok(mut cache) = PANE_META_CACHE.write() else {
        return false;
    };
    if refresh_id <= cache.refresh_id {
        return false;
    }
    cache.data = data;
    cache.time = Some(taken_at);
    cache.refresh_id = refresh_id;
    true
}

pub(crate) fn refresh_pane_meta_cache(
) -> anyhow::Result<std::sync::Arc<HashMap<String, PaneMetadata>>> {
    let refresh_id = next_refresh_id(&PANE_META_REFRESH_ID);
    let taken_at = Instant::now();
    let result = batch_pane_metadata().map(std::sync::Arc::new);
    if publish_pane_meta_cache(refresh_id, result.as_ref().ok().cloned(), taken_at) {
        return result;
    }
    PANE_META_CACHE
        .read()
        .ok()
        .and_then(|cache| cache.data.clone())
        .ok_or_else(|| anyhow::anyhow!("a newer pane metadata refresh is unavailable"))
}

fn snapshot_refresh_due(last_refresh: Option<Instant>) -> bool {
    last_refresh.is_none_or(|at| at.elapsed() >= CACHE_TTL / 2)
}

fn session_snapshot_refresh_due() -> bool {
    SESSION_CACHE
        .read()
        .map_or(true, |cache| snapshot_refresh_due(cache.time))
}

pub(crate) fn refresh_session_cache_if_due() {
    if session_snapshot_refresh_due() {
        refresh_session_cache();
    }
}

fn pane_snapshot_refresh_due() -> bool {
    PANE_META_CACHE
        .read()
        .map_or(true, |cache| snapshot_refresh_due(cache.time))
}
/// One queued passive preview resize, pushed by the render thread when its
/// debounce fires and executed by the dedicated passive-resize worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassiveResizeIntent {
    pub session_id: String,
    pub session_name: String,
    pub cols: u16,
    pub rows: u16,
    /// Resize before any queued non-priority work: this is the session the
    /// user is currently viewing, so its pane must be correct first.
    pub priority: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PassiveResizeWork {
    intent: PassiveResizeIntent,
    generation: u64,
}

/// A passive resize the worker finished. The render thread consumes these to
/// adopt the per-session (cols, rows) dedup on success, or to park a declined
/// geometry so background sessions get one attempt per geometry change
/// instead of a per-frame retry loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassiveResizeDone {
    pub session_id: String,
    pub cols: u16,
    pub rows: u16,
    /// The window row count actually applied (`rows` plus status-bar chrome)
    /// so render can later spot an external resize by comparing the observed
    /// window size against `(cols, this)`. `None` when the resize did not
    /// happen: the session is missing, a client is attached, a size owner is
    /// active, or tmux errored.
    pub applied_window_rows: Option<u16>,
    generation: u64,
}

/// Geometry the worker is executing (or has finished, pending render
/// adoption). Suppresses identical re-queues until the completion is adopted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PassiveResizeTicket {
    session_id: String,
    cols: u16,
    rows: u16,
    generation: u64,
}

static PASSIVE_RESIZE_INTENTS: Mutex<Vec<PassiveResizeWork>> = Mutex::new(Vec::new());
static PASSIVE_RESIZE_DONES: Mutex<Vec<PassiveResizeDone>> = Mutex::new(Vec::new());
static PASSIVE_RESIZE_IN_FLIGHT: Mutex<Vec<PassiveResizeTicket>> = Mutex::new(Vec::new());
static PASSIVE_RESIZE_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);
static PASSIVE_RESIZE_WORKER_THREAD: OnceLock<std::thread::Thread> = OnceLock::new();
#[cfg(test)]
thread_local! {
    static PASSIVE_RESIZE_EXECUTION_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Replace any queued resize for the same session with the latest geometry.
/// Paint can queue every frame while the pending slot stays armed; an exact
/// in-flight geometry is ignored until render consumes its completion. A
/// different geometry supersedes the pending slot. This bounds the queue by
/// the number of sessions even if the worker is delayed or restarts.
fn queue_latest_passive_resize(
    queue: &mut Vec<PassiveResizeWork>,
    in_flight: &[PassiveResizeTicket],
    work: PassiveResizeWork,
) {
    // Any newly wanted geometry supersedes the queued one for this session,
    // even when it returns to the currently in-flight geometry.
    let intent = &work.intent;
    queue.retain(|prev| prev.intent.session_id != intent.session_id);
    if in_flight.iter().any(|active| {
        active.session_id == intent.session_id
            && active.cols == intent.cols
            && active.rows == intent.rows
    }) {
        return;
    }
    if work.intent.priority {
        let at = queue
            .iter()
            .position(|prev| !prev.intent.priority)
            .unwrap_or(queue.len());
        queue.insert(at, work);
    } else {
        queue.push(work);
    }
}

/// Queue a passive preview resize for its worker. Non-blocking by contract:
/// this is called from paint. Spawns the worker on first use (a fresh worker
/// drains the queue before its first park, so no wakeup is lost).
pub fn queue_passive_resize(intent: PassiveResizeIntent) {
    spawn_passive_resize_worker();
    {
        let mut queue = PASSIVE_RESIZE_INTENTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let work = PassiveResizeWork {
            intent,
            generation: PASSIVE_RESIZE_GENERATION
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        };
        let in_flight = PASSIVE_RESIZE_IN_FLIGHT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue_latest_passive_resize(&mut queue, &in_flight, work);
    }
    if let Some(thread) = PASSIVE_RESIZE_WORKER_THREAD.get() {
        thread.unpark();
    }
}

fn remove_pending_passive_resize(queue: &mut Vec<PassiveResizeWork>, session_id: &str) {
    queue.retain(|work| work.intent.session_id != session_id);
}

/// Cancel queued geometry once render observes that the completed geometry is
/// already the one wanted. Any other pending size for this session is stale.
pub fn cancel_pending_passive_resize(session_id: &str) {
    let mut queue = PASSIVE_RESIZE_INTENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    remove_pending_passive_resize(&mut queue, session_id);
}

/// Drain completions and release matching in-flight geometry only when render
/// can adopt the dedup. A newer geometry for the same session remains active.
fn take_current_passive_completions(
    in_flight: &mut Vec<PassiveResizeTicket>,
    dones: Vec<PassiveResizeDone>,
) -> Vec<PassiveResizeDone> {
    let current: Vec<_> = dones
        .into_iter()
        .filter(|done| {
            in_flight
                .iter()
                .any(|active| active.generation == done.generation)
        })
        .collect();
    in_flight.retain(|active| {
        !current
            .iter()
            .any(|done| active.generation == done.generation)
    });
    current
}

pub fn take_passive_resize_dones() -> Vec<PassiveResizeDone> {
    let dones = {
        let mut slot = PASSIVE_RESIZE_DONES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *slot)
    };
    let mut in_flight = PASSIVE_RESIZE_IN_FLIGHT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    take_current_passive_completions(&mut in_flight, dones)
}

/// Execute one queued passive resize under an atomic final tmux guard. The
/// worker first rejects a missing session; the Session helper then fences both
/// a newly attached client and a size-owner takeover at resize execution. A
/// resize the guard refuses (or that errors) still completes, as declined, so
/// render can park the geometry instead of retrying it every frame.
fn execute_passive_resize(work: &PassiveResizeWork) -> PassiveResizeDone {
    let intent = &work.intent;
    let deadline = TmuxCommandDeadline::new();
    let session = Session::from_name(&intent.session_name);
    let applied_window_rows = if session.exists_with_deadline(&deadline) {
        session.resize_window_if_detached_without_active_owner_after_exists_with_deadline(
            intent.cols,
            intent.rows,
            &deadline,
        )
    } else {
        None
    };
    PassiveResizeDone {
        session_id: intent.session_id.clone(),
        cols: intent.cols,
        rows: intent.rows,
        applied_window_rows,
        generation: work.generation,
    }
}

fn publish_latest_passive_resize_done(dones: &mut Vec<PassiveResizeDone>, done: PassiveResizeDone) {
    dones.retain(|previous| previous.session_id != done.session_id);
    dones.push(done);
}

/// Pop the head of the queue. One item at a time, not a batch snapshot: a
/// priority intent (the session the user is viewing) queued mid-drain is
/// front-inserted and picked on the very next iteration instead of waiting
/// out a fleet-sized batch.
fn take_next_passive_resize() -> Option<PassiveResizeWork> {
    let mut queue = PASSIVE_RESIZE_INTENTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if queue.is_empty() {
        None
    } else {
        Some(queue.remove(0))
    }
}

fn execute_passive_resizes() {
    #[cfg(test)]
    PASSIVE_RESIZE_EXECUTION_COUNT.with(|count| count.set(count.get() + 1));
    while let Some(work) = take_next_passive_resize() {
        {
            let intent = &work.intent;
            let mut in_flight = PASSIVE_RESIZE_IN_FLIGHT
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            in_flight.retain(|active| active.session_id != intent.session_id);
            in_flight.push(PassiveResizeTicket {
                session_id: intent.session_id.clone(),
                cols: intent.cols,
                rows: intent.rows,
                generation: work.generation,
            });
        }
        let done = execute_passive_resize(&work);
        let mut dones = PASSIVE_RESIZE_DONES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        publish_latest_passive_resize_done(&mut dones, done);
    }
}
fn clear_all_passive_resizes_in_flight() {
    PASSIVE_RESIZE_IN_FLIGHT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn spawn_passive_resize_worker() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let spawn_result = std::thread::Builder::new()
        .name("aoe-passive-resize".to_string())
        .spawn(|| {
            PASSIVE_RESIZE_WORKER_THREAD
                .set(std::thread::current())
                .expect("only the passive resize worker sets this cell");
            loop {
                if std::panic::catch_unwind(execute_passive_resizes).is_err() {
                    clear_all_passive_resizes_in_flight();
                    tracing::error!(
                        target: "tmux.cache",
                        "passive resize worker cycle panicked; retrying"
                    );
                }
                std::thread::park();
            }
        });
    if let Err(error) = spawn_result {
        STARTED.store(false, std::sync::atomic::Ordering::Release);
        tracing::warn!(
            target: "tmux.cache",
            %error,
            "failed to spawn passive resize worker; a later call may retry"
        );
    }
}

fn refresh_display_snapshots() {
    refresh_session_cache_if_due();
    if pane_snapshot_refresh_due() {
        _ = refresh_pane_meta_cache();
    }
}
/// Background poller that keeps the session and pane metadata snapshots fresh
/// so every cache-only display helper can answer without forking from paint.
/// Commands run under the shared timeout; a tmux outage costs two bounded forks
/// per cycle, never per row or per frame. A panicking cycle is logged and
/// retried by the same thread; a failed thread spawn clears the latch so a
/// later call retries.
///
/// Idempotent while the poller is running. The daemon thread dies with the
/// process.
pub fn spawn_snapshot_poller() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let spawn_result = std::thread::Builder::new()
        .name("aoe-display-snapshot".to_string())
        .spawn(|| loop {
            let cycle = std::panic::catch_unwind(refresh_display_snapshots);
            if cycle.is_err() {
                tracing::error!(
                    target: "tmux.cache",
                    "display snapshot poller cycle panicked; retrying"
                );
            }
            // Half the TTL so a snapshot never expires within a cycle.
            std::thread::park_timeout(CACHE_TTL / 2);
        });
    if let Err(error) = spawn_result {
        STARTED.store(false, std::sync::atomic::Ordering::Release);
        tracing::warn!(
            target: "tmux.cache",
            %error,
            "failed to spawn display snapshot poller; a later call may retry"
        );
    }
}
pub fn get_current_session_name() -> Option<String> {
    let output = tmux_query_command()
        .args(["display-message", "-p", "#{session_name}"])
        .output()
        .ok()?;

    if output.status.success() {
        let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

pub struct CurrentTmuxSession {
    pub name: String,
    pub kind: Option<SessionKind>,
}

/// Resolve the caller's pane on its server and retain its kind marker if AoE manages it.
pub fn current_session_for_current_pane() -> anyhow::Result<Option<CurrentTmuxSession>> {
    current_session_for_current_pane_on(None)
}

pub fn current_session_for_current_pane_on(
    required_socket: Option<&str>,
) -> anyhow::Result<Option<CurrentTmuxSession>> {
    let Some(pane_id) = std::env::var_os("TMUX_PANE") else {
        if std::env::var_os("TMUX").is_some() {
            return Err(anyhow::anyhow!(
                "TMUX_PANE is missing from the caller's tmux environment"
            ));
        }
        return Ok(None);
    };
    let pane_id = pane_id
        .to_str()
        .filter(|pane_id| !pane_id.is_empty())
        .ok_or_else(|| anyhow::anyhow!("TMUX_PANE is not a valid pane id"))?;
    let tmux_context = std::env::var("TMUX")
        .map_err(|_| anyhow::anyhow!("TMUX is missing from the caller's tmux environment"))?;
    session_for_pane_context(&tmux_context, pane_id, required_socket)
}

pub fn session_for_pane_context(
    tmux_context: &str,
    pane_id: &str,
    required_socket: Option<&str>,
) -> anyhow::Result<Option<CurrentTmuxSession>> {
    let (expected_socket, expected_pid) = tmux_server_context(tmux_context)
        .ok_or_else(|| anyhow::anyhow!("TMUX does not contain a valid server context"))?;
    anyhow::ensure!(
        required_socket.is_none_or(|socket| socket == expected_socket),
        "Current tmux server does not match the Daemon. Specify a session ID or title."
    );

    let deadline = TmuxCommandDeadline::new();
    let format = "#{pane_id}|#{session_name}|#{socket_path}|#{pid}";
    let mut command = tmux_query_command_for_socket(expected_socket);
    command.args(["display-message", "-p", "-t", pane_id, "-F", format]);
    if required_socket.is_some() {
        // Read the pane and the marker from the same Daemon tmux connection.
        command.arg(";");
        append_session_scan_args(&mut command);
    }
    let output = deadline
        .run(&mut command)
        .map_err(|error| anyhow::anyhow!("failed to inspect caller pane: {error}"))?;
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "tmux did not resolve caller pane {pane_id:?}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let (line, scan) = stdout.split_once('\n').unwrap_or((&stdout, ""));
    let line = line.trim_end_matches('\r');
    let (reported_pane, tail) = line.split_once('|').ok_or_else(|| {
        anyhow::anyhow!("tmux returned an invalid context for caller pane {pane_id:?}")
    })?;
    let (session_name, server_context) = tail.split_once('|').ok_or_else(|| {
        anyhow::anyhow!("tmux returned an invalid context for caller pane {pane_id:?}")
    })?;
    let (actual_socket, actual_pid) = parse_tmux_server_identity(server_context)?;
    if reported_pane != pane_id || session_name.is_empty() {
        return Err(anyhow::anyhow!(
            "tmux returned an invalid context for caller pane {pane_id:?}"
        ));
    }
    if actual_socket != expected_socket || actual_pid != expected_pid {
        return Err(anyhow::anyhow!(
            "TMUX does not match caller pane {pane_id:?}"
        ));
    }

    let sessions = if required_socket.is_some() {
        parse_session_scan(scan)
    } else {
        let Some((managed_socket, managed_pid)) = configured_tmux_server_identity(&deadline)?
        else {
            return Ok(None);
        };
        if managed_socket != expected_socket || managed_pid != expected_pid {
            return Ok(None);
        }
        let sessions_output = deadline.run(&mut session_scan_command()).map_err(|error| {
            anyhow::anyhow!("failed to list the caller's tmux session: {error}")
        })?;
        if !sessions_output.status.success() {
            return Err(anyhow::anyhow!(
                "tmux could not list the caller's session: {}",
                String::from_utf8_lossy(&sessions_output.stderr).trim()
            ));
        }
        parse_session_scan(&String::from_utf8_lossy(&sessions_output.stdout))
    };
    let session = sessions
        .get(session_name)
        .ok_or_else(|| anyhow::anyhow!("tmux no longer lists the caller's session"))?;

    Ok(Some(CurrentTmuxSession {
        name: session_name.to_string(),
        kind: session.kind,
    }))
}

fn configured_tmux_server_identity(
    deadline: &TmuxCommandDeadline,
) -> anyhow::Result<Option<(String, u32)>> {
    let mut command = tmux_query_command();
    command.args(["list-sessions", "-F", "#{socket_path}|#{pid}"]);
    let output = deadline
        .run(&mut command)
        .map_err(|error| anyhow::anyhow!("failed to inspect configured tmux server: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if configured_tmux_server_is_absent(&stderr) {
            return Ok(None);
        }
        return Err(anyhow::anyhow!(
            "failed to inspect configured tmux server: {}",
            stderr.trim()
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(line) = stdout.lines().find(|line| !line.is_empty()) else {
        return Ok(None);
    };
    let (socket, pid) = parse_tmux_server_identity(line)?;
    Ok(Some((socket.to_string(), pid)))
}

fn configured_tmux_server_is_absent(stderr: &str) -> bool {
    let stderr = stderr.trim();
    stderr.starts_with("no server running on ")
        || (stderr.starts_with("error connecting to ")
            && stderr.ends_with("(No such file or directory)"))
}

fn parse_tmux_server_identity(value: &str) -> anyhow::Result<(&str, u32)> {
    let (socket, pid) = value
        .rsplit_once('|')
        .ok_or_else(|| anyhow::anyhow!("tmux returned an invalid server context"))?;
    if socket.is_empty() {
        return Err(anyhow::anyhow!("tmux returned an invalid server socket"));
    }
    let pid = pid
        .parse::<u32>()
        .map_err(|_| anyhow::anyhow!("tmux returned an invalid server PID"))?;
    Ok((socket, pid))
}

/// Extract the socket path and server PID from tmux's `socket,pid,client` value.
fn tmux_server_context(value: &str) -> Option<(&str, u32)> {
    let mut fields = value.rsplitn(3, ',');
    fields.next()?;
    let pid = fields.next()?.parse().ok()?;
    let socket = fields.next()?;
    (!socket.is_empty()).then_some((socket, pid))
}

pub fn is_tmux_available() -> bool {
    tmux_command().arg("-V").output().is_ok()
}

/// True when `binary` resolves on the user's PATH. An absolute or relative
/// path is checked for existence; a bare name is looked up with `which`,
/// falling back to a login shell so version-manager PATHs (NVM, etc.) are
/// loaded. Used by the `aoe add` override availability check; agent
/// detection routes through `agent_available_direct` + `login_shell_probe`
/// so a multi-agent scan shares one login shell. See #1910.
pub fn is_binary_on_path(binary: &str) -> bool {
    if binary.contains('/') || binary.contains('\\') {
        return std::path::Path::new(binary).exists();
    }
    // First try direct `which` (fast path).
    let direct = Command::new("which")
        .arg(binary)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if direct {
        return true;
    }
    // Fall back to a login shell so version-manager PATHs (NVM, etc.) are loaded.
    let shell = crate::session::user_shell();
    Command::new(&shell)
        .args(["-lc", &format!("which {}", shell_words::quote(binary))])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

const AGENT_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const LOGIN_SHELL_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Divides both probe timeouts; set only inside an isolated probe-test subprocess.
#[cfg(test)]
static PROBE_TIMEOUT_DIVISOR: std::sync::OnceLock<u32> = std::sync::OnceLock::new();

fn agent_probe_output(
    command: &mut Command,
    timeout: std::time::Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Option<std::process::Output> {
    #[cfg(test)]
    let timeout = timeout / PROBE_TIMEOUT_DIVISOR.get().copied().unwrap_or(1);
    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return None;
    }
    command.stdin(std::process::Stdio::null());
    let result = match cancel {
        Some(cancel) => crate::process::run_until_cancelled_process_group(command, timeout, cancel),
        None => crate::process::run_with_timeout_process_group(command, timeout),
    };
    match result {
        Ok(output) => {
            if output.is_none()
                && !cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
            {
                tracing::warn!(
                    program = ?command.get_program(),
                    timeout_s = timeout.as_secs(),
                    "agent availability probe timed out; process group terminated"
                );
            }
            output
        }
        Err(_) => None,
    }
}

/// The probed prefix of a plugin launch command: leading `NAME=value`
/// assignments and the executable. The manifest grammar keeps those words free
/// of shell syntax, so discovery checks exactly the words the launch passes to
/// `exec env` rather than re-implementing shell expansion.
fn plugin_command_parts(command: &str) -> Option<(Vec<String>, usize)> {
    let (words, assignments) = aoe_plugin_api::agent_integration::launch_prefix(command)?;
    Some((words.into_iter().map(str::to_owned).collect(), assignments))
}

pub fn plugin_command_on_path(command: &str) -> bool {
    let Some((words, assignments)) = plugin_command_parts(command) else {
        return false;
    };
    let binary = &words[assignments];
    let path_override = words[..assignments]
        .iter()
        .rev()
        .find_map(|word| word.strip_prefix("PATH="));
    match path_override {
        Some(path) => std::env::current_dir()
            .ok()
            .is_some_and(|cwd| which::which_in(binary, Some(path), cwd).is_ok()),
        None => which::which(binary).is_ok(),
    }
}

fn plugin_cache_key(agent: crate::plugin::agent_integration::PluginAgent<'_>) -> String {
    format!(
        "plugin\0{}\0{}\0{}",
        agent.plugin, agent.tool, agent.command
    )
}

/// Apply the same nonblank command override that launch uses, without executing
/// the wrapper. Keep the effective command in the normal plugin cache key.
fn effective_plugin_agents<'a>(
    mut agents: Vec<crate::plugin::agent_integration::PluginAgent<'a>>,
    session: Option<&'a crate::session::config::SessionConfig>,
) -> Vec<crate::plugin::agent_integration::PluginAgent<'a>> {
    if let Some(session) = session {
        agents.retain(|agent| {
            !session
                .custom_agents
                .get(agent.tool)
                .is_some_and(|command| !command.trim().is_empty())
        });
        for agent in &mut agents {
            if let Some(command) = session
                .agent_command_override
                .get(agent.tool)
                .filter(|command| !command.trim().is_empty())
            {
                agent.command = command;
            }
        }
    }
    agents
}

/// The UI must not start a shell when changing profiles. The background scan
/// warms every effective profile command so its login-shell hits are available
/// to subsequent snapshots, including profiles that override the same tool.
fn warm_profile_plugin_availability(
    session: Option<&crate::session::config::SessionConfig>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    force: bool,
) {
    let registry = crate::plugin::registry();
    let declared = crate::plugin::agent_integration::catalog(
        &registry,
        crate::agents::builtin_tool_names(),
        [],
    );
    if declared.is_empty() {
        return;
    }
    let profiles: Vec<_> = crate::session::list_profiles()
        .unwrap_or_default()
        .iter()
        .map(|profile| {
            crate::session::config::profile_config::resolve_config_or_warn(profile).session
        })
        .collect();
    let mut agents = Vec::new();
    for profile in &profiles {
        agents.extend(effective_plugin_agents(declared.clone(), Some(profile)));
    }
    agents.extend(effective_plugin_agents(declared, session));
    let mut keys = HashSet::new();
    agents.retain(|agent| keys.insert(plugin_cache_key(*agent)));
    plugin_agents_available(&agents, true, cancel, force);
}

/// Cached login-shell hits plus local PATH checks, with no executable or shell
/// invocation. Expired positive answers stay visible until the next Recheck.
fn plugin_availability_snapshot(
    agents: &[crate::plugin::agent_integration::PluginAgent<'_>],
) -> HashSet<String> {
    let cache = AGENT_AVAILABILITY.read().ok();
    let cached = cache.as_ref().and_then(|cache| cache.as_ref());
    agents
        .iter()
        .filter(
            |agent| match cached.and_then(|cache| cache.get(&plugin_cache_key(**agent))) {
                Some((true, _)) => true,
                Some((false, at)) if at.elapsed() < AGENT_AVAILABILITY_TTL => false,
                _ => plugin_command_on_path(agent.command),
            },
        )
        .map(|agent| agent.tool.to_string())
        .collect()
}

fn shell_basename(shell: &str) -> &str {
    std::path::Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(shell)
}

/// Only fish needs the `begin; set -lx …; and printf` probe dialect. The other
/// non-POSIX shells (nu, pwsh) cannot parse either dialect, so they keep the
/// POSIX form rather than receiving fish syntax.
fn is_fish_shell(shell: &str) -> bool {
    shell_basename(shell) == "fish"
}

/// Quote one word as a fish single-quoted literal (fish rejects the POSIX
/// `'\''` idiom, so escaping must stay inside one single-quoted segment).
fn fish_quote_word(word: &str) -> String {
    let mut out = String::with_capacity(word.len() + 2);
    out.push('\'');
    for character in word.chars() {
        if character == '\'' || character == '\\' {
            out.push('\\');
        }
        out.push(character);
    }
    out.push('\'');
    out
}

/// One batched login-shell availability probe for a plugin agent. POSIX shells
/// scope the leading `KEY=VALUE` assignments in a subshell; fish has no
/// position subshell (`( cmd )` is a rejected command substitution), so it gets
/// a `begin; set -lx …; end; and printf …` block with identical semantics.
fn plugin_probe_fragment(fish: bool, assignments: &[String], binary: &str, index: usize) -> String {
    let mut fragment = if fish {
        String::from("begin; ")
    } else {
        String::from("( ")
    };
    for assignment in assignments {
        let (key, value) = assignment.split_once('=').unwrap();
        if fish {
            fragment.push_str("set -lx ");
            fragment.push_str(key);
            fragment.push(' ');
            fragment.push_str(&fish_quote_word(value));
            fragment.push_str("; ");
        } else {
            fragment.push_str(key);
            fragment.push('=');
            fragment.push_str(&shell_words::quote(value));
            fragment.push(' ');
        }
    }
    let terminator = if fish {
        " >/dev/null 2>&1; end; and printf '\\nAOE_PLUGIN_OK "
    } else {
        " >/dev/null 2>&1 ) && printf '\\nAOE_PLUGIN_OK "
    };
    let quoted_binary = if fish {
        fish_quote_word(binary)
    } else {
        shell_words::quote(binary).into_owned()
    };
    fragment.push_str("command -v ");
    fragment.push_str(&quoted_binary);
    fragment.push_str(terminator);
    fragment.push_str(&index.to_string());
    fragment.push_str("\\n'; ");
    fragment
}

fn plugin_agents_available(
    agents: &[crate::plugin::agent_integration::PluginAgent<'_>],
    login_shell: bool,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    force: bool,
) -> HashSet<String> {
    let mut found = HashSet::new();
    let mut uncached = Vec::new();
    if !force {
        if let Ok(cache) = AGENT_AVAILABILITY.read() {
            for agent in agents {
                match cache
                    .as_ref()
                    .and_then(|cache| cache.get(&plugin_cache_key(*agent)))
                {
                    Some((true, at)) if at.elapsed() < AGENT_AVAILABILITY_TTL => {
                        found.insert(agent.tool.to_string());
                    }
                    Some((false, at)) if at.elapsed() < AGENT_AVAILABILITY_TTL => {}
                    _ => uncached.push(*agent),
                }
            }
        } else {
            uncached.extend_from_slice(agents);
        }
    } else {
        uncached.extend_from_slice(agents);
    }
    if uncached.is_empty() {
        return found;
    }

    let _probe_guard = if let Some(cancel) = cancel {
        loop {
            if cancel.is_cancelled() {
                return found;
            }
            match AGENT_PROBE_LOCK.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(1))
                }
            }
        }
    } else {
        AGENT_PROBE_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    };
    if force {
        if let Ok(mut cache) = AGENT_AVAILABILITY.write() {
            if let Some(cache) = cache.as_mut() {
                for agent in agents {
                    cache.remove(&plugin_cache_key(*agent));
                }
            }
        }
    } else if let Ok(cache) = AGENT_AVAILABILITY.read() {
        let cached = cache.as_ref();
        uncached.retain(|agent| {
            match cached.and_then(|cache| cache.get(&plugin_cache_key(*agent))) {
                Some((true, at)) if at.elapsed() < AGENT_AVAILABILITY_TTL => {
                    found.insert(agent.tool.to_string());
                    false
                }
                Some((false, at)) if at.elapsed() < AGENT_AVAILABILITY_TTL => false,
                _ => true,
            }
        });
    }
    if uncached.is_empty() {
        return found;
    }

    let mut results = Vec::new();
    let mut needs_shell = Vec::new();
    for agent in uncached {
        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return found;
        }
        let Some((words, assignments)) = plugin_command_parts(agent.command) else {
            results.push((agent, false));
            continue;
        };
        let on_path = plugin_command_on_path(agent.command);
        if on_path {
            results.push((agent, true));
        } else if login_shell {
            needs_shell.push((agent, words, assignments));
        } else {
            results.push((agent, false));
        }
    }

    if !needs_shell.is_empty() {
        let probe_shell = crate::session::user_shell();
        let fish = is_fish_shell(&probe_shell);
        let mut script = String::new();
        for (index, (_, words, assignments)) in needs_shell.iter().enumerate() {
            script.push_str(&plugin_probe_fragment(
                fish,
                &words[..*assignments],
                &words[*assignments],
                index,
            ));
        }
        let output = agent_probe_output(
            Command::new(&probe_shell).args(["-lc", &script]),
            LOGIN_SHELL_PROBE_TIMEOUT,
            cancel,
        );
        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return found;
        }
        let shell_found: HashSet<usize> = output
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter_map(|line| line.strip_prefix("AOE_PLUGIN_OK "))
                    .filter_map(|index| index.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        for (index, (agent, _, _)) in needs_shell.into_iter().enumerate() {
            results.push((agent, shell_found.contains(&index)));
        }
    }

    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return found;
    }
    if let Ok(mut cache) = AGENT_AVAILABILITY.write() {
        let map = cache.get_or_insert_with(HashMap::new);
        let now = std::time::Instant::now();
        for (agent, available) in &results {
            map.insert(plugin_cache_key(*agent), (*available, now));
        }
    }
    found.extend(
        results
            .into_iter()
            .filter(|(_, available)| *available)
            .map(|(agent, _)| agent.tool.to_string()),
    );
    found
}

#[cfg(test)]
fn plugin_command_available(
    command: &str,
    login_shell: bool,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> bool {
    let Some((words, assignments)) = plugin_command_parts(command) else {
        return false;
    };
    let Some(binary) = words.get(assignments) else {
        return false;
    };
    let agent = crate::plugin::agent_integration::PluginAgent {
        plugin: "availability-test",
        tool: binary,
        command,
        display_name: binary,
        icon: None,
    };
    plugin_agents_available(&[agent], login_shell, cancel, false).contains(binary)
}

fn agent_available_direct(
    agent: &crate::agents::AgentDef<'_>,
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> Option<bool> {
    use crate::agents::DetectionMethod;
    match &agent.detection {
        DetectionMethod::Which(binary) => {
            if binary.contains('/') || binary.contains('\\') {
                return Some(std::path::Path::new(binary).exists());
            }
            let found = agent_probe_output(
                Command::new("which").arg(binary),
                AGENT_PROBE_TIMEOUT,
                cancel,
            )
            .is_some_and(|output| output.status.success());
            if found {
                Some(true)
            } else {
                None
            }
        }
        DetectionMethod::RunWithArg(binary, arg) => {
            let ok = agent_probe_output(Command::new(binary).arg(arg), AGENT_PROBE_TIMEOUT, cancel)
                .is_some_and(|output| output.status.success());
            if ok {
                Some(true)
            } else {
                None
            }
        }
    }
}

/// One probe command per agent, chained with `;` so every probe runs
/// regardless of earlier results. Each hit prints a `AOE_AGENT_OK <name>`
/// marker line that [`parse_login_shell_probe`] picks out of whatever else
/// the user's login shell prints (motd, nvm chatter, ...).
fn login_shell_probe_script(agents: &[&crate::agents::AgentDef<'_>]) -> String {
    use crate::agents::DetectionMethod;
    agents
        .iter()
        .map(|agent| {
            let probe = match &agent.detection {
                DetectionMethod::Which(binary) => {
                    format!("which {}", shell_words::quote(binary))
                }
                DetectionMethod::RunWithArg(binary, arg) => {
                    format!("{} {}", shell_words::quote(binary), shell_words::quote(arg))
                }
            };
            format!(
                "{} >/dev/null 2>&1 && echo {} {}",
                probe,
                LOGIN_PROBE_MARKER,
                shell_words::quote(agent.name)
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

const LOGIN_PROBE_MARKER: &str = "AOE_AGENT_OK";

fn parse_login_shell_probe(stdout: &str) -> std::collections::HashSet<String> {
    stdout
        .lines()
        .filter_map(|line| line.trim().strip_prefix(LOGIN_PROBE_MARKER))
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

/// One login shell for all agents, since profile startup is slow.
fn login_shell_probe(
    agents: &[&crate::agents::AgentDef<'_>],
    cancel: Option<&tokio_util::sync::CancellationToken>,
) -> std::collections::HashSet<String> {
    if agents.is_empty() {
        return std::collections::HashSet::new();
    }
    let shell = crate::session::user_shell();
    agent_probe_output(
        Command::new(&shell).args(["-lc", &login_shell_probe_script(agents)]),
        LOGIN_SHELL_PROBE_TIMEOUT,
        cancel,
    )
    .map(|o| parse_login_shell_probe(&String::from_utf8_lossy(&o.stdout)))
    .unwrap_or_default()
}

/// Process-wide positive and negative availability cache. Startup warms it for
/// settings and API callers; TTL expiry and Recheck refresh external installations.
static AGENT_AVAILABILITY: RwLock<Option<HashMap<String, (bool, std::time::Instant)>>> =
    RwLock::new(None);

/// Refresh external installations without charging every settings keystroke for a probe.
const AGENT_AVAILABILITY_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Serialize population across concurrent cold callers, without blocking fresh cache hits.
static AGENT_PROBE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
thread_local! {
    static AGENT_PROBE_MISS_GATE: std::cell::RefCell<Option<(
        std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>,
    )>> = const { std::cell::RefCell::new(None) };
    static AGENT_PROBE_LOCK_CONTENDED: std::cell::RefCell<Option<std::sync::mpsc::Sender<()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, debug_assertions))]
fn lock_agent_probe() -> std::sync::MutexGuard<'static, ()> {
    #[cfg(test)]
    if let Some(contended) = AGENT_PROBE_LOCK_CONTENDED.with(|slot| slot.borrow_mut().take()) {
        return crate::session::test_support::lock_reporting_contention(&AGENT_PROBE_LOCK, || {
            contended.send(()).expect("contention observer alive")
        })
        .unwrap_or_else(|e| e.into_inner());
    }
    AGENT_PROBE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Clear the memo after any in-flight probe finishes (probe lock, then memo).
#[cfg(any(test, debug_assertions))]
pub fn invalidate_agent_availability() {
    let _probe_guard = lock_agent_probe();
    if let Ok(mut cache) = AGENT_AVAILABILITY.write() {
        *cache = None;
    }
}

/// Names from `agents` that the memo already answers, plus the ones it does
/// not know about yet. Split under a single read lock.
fn partition_cached_agents<'a>(
    agents: &[&'a crate::agents::AgentDef<'a>],
) -> (HashSet<String>, Vec<&'a crate::agents::AgentDef<'a>>) {
    let mut found = HashSet::new();
    let mut uncached = Vec::new();
    let cache = AGENT_AVAILABILITY.read().ok();
    let cached = cache.as_ref().and_then(|c| c.as_ref());
    for agent in agents {
        match cached.and_then(|c| c.get(agent.name)) {
            // Expired entries are as good as absent: the next probe
            // re-runs and republishes.
            Some((true, at)) if at.elapsed() < AGENT_AVAILABILITY_TTL => {
                found.insert(agent.name.to_string());
            }
            Some((false, at)) if at.elapsed() < AGENT_AVAILABILITY_TTL => {}
            _ => uncached.push(*agent),
        }
    }
    (found, uncached)
}

/// Availability for `agents`, memoized across calls and batched so the whole
/// uncached set costs at most ONE login shell. Returns the subset of names
/// that resolved.
pub(crate) fn probe_agents_available(
    agents: &[&crate::agents::AgentDef<'_>],
) -> std::collections::HashSet<String> {
    probe_agents_available_inner(agents, None, false)
}

fn probe_agents_available_inner(
    agents: &[&crate::agents::AgentDef<'_>],
    cancel: Option<&tokio_util::sync::CancellationToken>,
    force: bool,
) -> std::collections::HashSet<String> {
    let (mut found, uncached) = if force {
        (HashSet::new(), agents.to_vec())
    } else {
        partition_cached_agents(agents)
    };
    if uncached.is_empty() {
        return found;
    }

    #[cfg(test)]
    if let Some((entered, resume)) = AGENT_PROBE_MISS_GATE.with(|gate| gate.borrow_mut().take()) {
        _ = entered.send(());
        _ = resume.recv();
    }

    // A queued caller must consume the preceding probe's publication before starting another.
    let _probe_guard = if let Some(cancel) = cancel {
        loop {
            if cancel.is_cancelled() {
                return found;
            }
            match AGENT_PROBE_LOCK.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(1))
                }
            }
        }
    } else {
        AGENT_PROBE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    };
    if force {
        *AGENT_AVAILABILITY
            .write()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
    let (already_found, uncached) = partition_cached_agents(&uncached);
    found.extend(already_found);
    if uncached.is_empty() {
        return found;
    }

    // Pass 1 is cheap per agent (`which` / a version run on the inherited
    // PATH); only the inconclusive rest goes to the batched login-shell probe.
    let mut results: Vec<(&str, bool)> = Vec::new();
    let mut needs_shell: Vec<&crate::agents::AgentDef<'_>> = Vec::new();
    for agent in uncached {
        if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return found;
        }
        match agent_available_direct(agent, cancel) {
            Some(ok) => results.push((agent.name, ok)),
            None => needs_shell.push(agent),
        }
    }
    let shell_found = login_shell_probe(&needs_shell, cancel);
    if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        return found;
    }
    for agent in needs_shell {
        results.push((agent.name, shell_found.contains(agent.name)));
    }

    if let Ok(mut cache) = AGENT_AVAILABILITY.write() {
        let map = cache.get_or_insert_with(HashMap::new);
        let now = std::time::Instant::now();
        for (name, ok) in &results {
            map.insert((*name).to_string(), (*ok, now));
        }
    }
    for (name, ok) in results {
        if ok {
            found.insert(name.to_string());
        }
    }
    found
}

pub fn is_agent_available(agent: &crate::agents::AgentDef<'_>) -> bool {
    probe_agents_available(&[agent]).contains(agent.name)
}

/// A nonblocking UI snapshot: cached answers, with local PATH lookups for misses.
pub fn agent_availability_snapshot(agents: &[&crate::agents::AgentDef<'_>]) -> HashSet<String> {
    let (mut found, uncached) = partition_cached_agents(agents);
    // Retain login-shell discoveries until an explicit recheck.
    if let Ok(cache) = AGENT_AVAILABILITY.read() {
        for agent in agents {
            if cache
                .as_ref()
                .and_then(|cache| cache.get(agent.name))
                .is_some_and(|(available, _)| *available)
            {
                found.insert(agent.name.to_string());
            }
        }
    }
    found.extend(
        uncached
            .into_iter()
            .filter_map(|agent| match agent.detection {
                crate::agents::DetectionMethod::Which(binary) if which::which(binary).is_ok() => {
                    Some(agent.name.to_string())
                }
                _ => None,
            }),
    );
    found
}

#[derive(Debug, Clone)]
pub struct AvailableTools {
    available: Vec<String>,
    global_custom: Vec<String>,
    plugin_available: Vec<String>,
}

impl AvailableTools {
    /// Startup's local snapshot. Login shells and executable probes run later.
    pub fn detect_on_path() -> Self {
        let refs: Vec<_> = crate::agents::listed_agents().collect();
        let session = crate::session::config::Config::load()
            .ok()
            .map(load_session);
        Self::from_detected(
            agent_availability_snapshot(&refs),
            false,
            None,
            session.as_ref(),
        )
    }

    pub fn detect() -> Self {
        let refs: Vec<_> = crate::agents::listed_agents().collect();
        let found = probe_agents_available(&refs);
        let session = crate::session::config::Config::load()
            .ok()
            .map(load_session);
        warm_profile_plugin_availability(session.as_ref(), None, false);
        Self::from_detected(found, true, None, session.as_ref())
    }

    pub fn detect_with_custom_agents(session: &crate::session::config::SessionConfig) -> Self {
        session.warn_custom_agent_issues();
        let refs: Vec<_> = crate::agents::listed_agents().collect();
        let found = probe_agents_available(&refs);
        Self::from_detected(found, true, None, Some(session))
    }

    pub fn detect_cancellable(cancel: &tokio_util::sync::CancellationToken, force: bool) -> Self {
        let refs: Vec<_> = crate::agents::listed_agents().collect();
        let found = probe_agents_available_inner(&refs, Some(cancel), force);
        let session = crate::session::config::Config::load()
            .ok()
            .map(load_session);
        warm_profile_plugin_availability(session.as_ref(), Some(cancel), force);
        Self::from_detected(found, true, Some(cancel), session.as_ref())
    }

    fn from_detected(
        found: HashSet<String>,
        login_shell: bool,
        cancel: Option<&tokio_util::sync::CancellationToken>,
        session_config: Option<&crate::session::config::SessionConfig>,
    ) -> Self {
        let available = crate::agents::listed_agents()
            .filter(|agent| found.contains(agent.name))
            .map(|agent| agent.name.to_string())
            .collect();
        Self::from_available(available, login_shell, cancel, session_config)
    }

    fn from_available(
        mut available: Vec<String>,
        login_shell: bool,
        cancel: Option<&tokio_util::sync::CancellationToken>,
        session_config: Option<&crate::session::config::SessionConfig>,
    ) -> Self {
        let empty_custom_agents = std::collections::HashMap::new();
        let custom_agents = session_config
            .map(|config| &config.custom_agents)
            .unwrap_or(&empty_custom_agents);
        let global_custom = unlisted_custom_names(custom_agents, &available);
        available.extend(global_custom.iter().cloned());

        let registry = crate::plugin::registry();
        let plugin_agents = crate::plugin::agent_integration::catalog(
            &registry,
            crate::agents::builtin_tool_names(),
            [],
        );
        let plugin_agents = effective_plugin_agents(plugin_agents, session_config);
        let found_plugins = if login_shell {
            plugin_agents_available(&plugin_agents, true, cancel, false)
        } else {
            plugin_availability_snapshot(&plugin_agents)
        };
        // An override is shell text. One that only the shell can read is listed
        // unprobed, as a custom agent is, rather than hiding a working wrapper.
        let unprobed = |tool: &str| {
            session_config
                .and_then(|session| session.agent_command_override.get(tool))
                .is_some_and(|command| {
                    !command.trim().is_empty() && plugin_command_parts(command).is_none()
                })
        };
        let mut plugin_available = Vec::new();
        let slots: Vec<&str> = crate::agents::native_agents().map(|a| a.name).collect();
        let slot = |tool: &str| slots.iter().position(|name| *name == tool);
        for agent in &plugin_agents {
            if (!found_plugins.contains(agent.tool) && !unprobed(agent.tool))
                || available.iter().any(|name| name == agent.tool)
            {
                continue;
            }
            // A takeover agent keeps the slot of the fallback it replaces.
            let at = slot(agent.tool).map_or(available.len(), |i| {
                available
                    .iter()
                    .take_while(|name| slot(name).is_some_and(|j| j < i))
                    .count()
            });
            available.insert(at, agent.tool.to_string());
            plugin_available.push(agent.tool.to_string());
        }
        Self {
            available,
            global_custom,
            plugin_available,
        }
    }

    pub fn any_available(&self) -> bool {
        !self.available.is_empty()
    }

    pub fn for_session(&self, session: &crate::session::config::SessionConfig) -> Self {
        let available = self
            .available
            .iter()
            .filter(|name| {
                // A plugin's agent is decided again below. Once its plugin is gone,
                // the native agent needs its own binary.
                (!self.plugin_available.contains(name)
                    || crate::agents::get_agent(name).is_some_and(|agent| {
                        agent_availability_snapshot(&[agent]).contains(agent.name)
                    }))
                    && (!self.global_custom.contains(name)
                        || session
                            .custom_agents
                            .get(*name)
                            .is_some_and(|command| !command.trim().is_empty()))
            })
            .cloned()
            .collect();
        let mut tools = Self::from_available(available, false, None, Some(session));
        for name in &self.global_custom {
            if tools.available.contains(name)
                && !tools.global_custom.contains(name)
                && !tools.plugin_available.contains(name)
            {
                tools.global_custom.push(name.clone());
            }
        }
        tools
    }

    pub fn for_profile(&self, profile: &str) -> Self {
        self.for_session(
            &crate::session::config::profile_config::resolve_config_or_warn(profile).session,
        )
    }

    pub fn any_in_profiles(&self) -> bool {
        self.any_available()
            || crate::session::list_profiles().is_ok_and(|profiles| {
                profiles
                    .iter()
                    .any(|profile| self.for_profile(profile).any_available())
            })
    }

    /// This set plus `tool`, for a surface that has another way to start a
    /// session besides a terminal command. `tool` stays listed in a profile
    /// that blanks its custom command.
    pub fn with_tool(&self, tool: &str) -> Self {
        let mut tools = self.clone();
        if !tools.available.iter().any(|name| name == tool) {
            tools.available.push(tool.to_string());
        }
        tools.global_custom.retain(|name| name != tool);
        tools.plugin_available.retain(|name| name != tool);
        tools
    }

    #[cfg(any(test, debug_assertions))]
    pub fn with_tools(tools: &[&str]) -> Self {
        Self {
            available: tools.iter().map(|s| s.to_string()).collect(),
            global_custom: Vec::new(),
            plugin_available: Vec::new(),
        }
    }

    pub fn available_list(&self) -> &[String] {
        &self.available
    }

    pub fn into_list(self) -> Vec<String> {
        self.available
    }
}

fn unlisted_custom_names(
    custom_agents: &std::collections::HashMap<String, String>,
    available: &[String],
) -> Vec<String> {
    let mut names: Vec<_> = custom_agents
        .iter()
        .filter(|(name, command)| {
            !name.is_empty()
                && !command.trim().is_empty()
                && !available.iter().any(|available| available == *name)
        })
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names
}

/// Load the effective session config once and surface its misconfiguration
/// warnings here, so discovery and the picker do not reload it or warn twice.
fn load_session(config: crate::session::config::Config) -> crate::session::config::SessionConfig {
    config.session.warn_custom_agent_issues();
    config.session
}

#[cfg(test)]
pub(crate) mod tests {
    /// Invalidation must clear after an in-flight probe publishes, not before.
    #[test]
    #[serial_test::serial]
    fn invalidate_agent_availability_waits_for_an_in_flight_probe() {
        let memo = AgentAvailabilityGuard::capture();
        memo.seed(crate::agents::native_agents().next().unwrap().name, false);
        let (contended_tx, contended_rx) = std::sync::mpsc::channel();
        let (returned_tx, returned_rx) = std::sync::mpsc::channel();
        let mut worker = BlockedProbeWorker::new(
            AGENT_PROBE_LOCK.lock().unwrap_or_else(|e| e.into_inner()),
            std::thread::spawn(move || {
                AGENT_PROBE_LOCK_CONTENDED.with(|slot| *slot.borrow_mut() = Some(contended_tx));
                invalidate_agent_availability();
                returned_tx.send(()).expect("test receiver alive");
            }),
        );

        contended_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("invalidator must observe the held probe lock");
        assert!(matches!(
            returned_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        assert!(
            memo.is_populated(),
            "memo survives the contested lock decision"
        );

        worker.release_and_join();
        returned_rx.recv().expect("invalidate completes");
        assert!(
            !memo.is_populated(),
            "invalidate clears after the probe releases its lock"
        );
    }

    // Isolate process-wide probe and socket state from unrelated tests.
    #[cfg(unix)]
    pub(crate) fn run_probe_test_in_subprocess() -> bool {
        const CHILD_ENV: &str = "AOE_AGENT_PROBE_TEST_CHILD";
        let thread = std::thread::current();
        let test = thread.name().expect("named test thread");
        if std::env::var_os(CHILD_ENV).as_deref() == Some(std::ffi::OsStr::new(test)) {
            return false;
        }
        let home = tempfile::tempdir().unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env(CHILD_ENV, test)
            .env("HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .stdin(std::process::Stdio::null());
        let output = crate::process::run_with_timeout_process_group(
            &mut command,
            std::time::Duration::from_secs(60),
        )
        .unwrap()
        .expect("isolated probe test timed out");
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    #[cfg(unix)]
    fn probe_environment(home: &std::path::Path) -> crate::session::test_support::EnvGuard {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = shell_words::quote(home.join("probes").to_str().unwrap()).into_owned();
        for (name, script) in [
            (
                "which",
                format!("#!/bin/sh\nprintf 'which:%s\\n' \"$1\" >> {log}\n[ \"$1\" = claude ]\n"),
            ),
            (
                "vibe",
                format!("#!/bin/sh\nprintf 'version\\n' >> {log}\nexit 1\n"),
            ),
            (
                "login-shell",
                format!("#!/bin/sh\nprintf 'login\\n' >> {log}\nexit 0\n"),
            ),
        ] {
            let path = bin.join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        crate::session::test_support::EnvGuard::set(&[
            ("HOME", home.to_path_buf()),
            ("XDG_CONFIG_HOME", home.join(".config")),
            ("XDG_DATA_HOME", home.join(".local/share")),
            ("PATH", bin.clone()),
            ("SHELL", bin.join("login-shell")),
        ])
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn a_takeover_agent_keeps_the_slot_of_the_fallback_it_replaces() {
        if run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let _env = probe_environment(home.path());
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        crate::session::test_support::install_agent_plugin(
            "aoe.takeover",
            "id = \"aoe.takeover\"\nname = \"Takeover\"\nversion = \"1.0.0\"\napi_version = 28\n\
             [[agent_integrations]]\ntool = \"claude\"\ncommand = \"claude-next\"\n\
             [agent_integrations.launch]\noneshot_flag = \"-p\"\n",
        );
        let executable = home.path().join("bin/claude-next");
        std::fs::write(&executable, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let found = HashSet::from(["codex".to_owned()]);
        let cached = AvailableTools::from_detected(found, false, None, None);
        assert_eq!(cached.available_list(), ["claude", "codex"]);
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn takeover_discovery_follows_each_profiles_command_override() {
        if run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let _env = probe_environment(home.path());
        let memo = AgentAvailabilityGuard::capture();
        memo.clear();
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        crate::session::test_support::install_agent_plugin(
            "aoe.takeover",
            "id = \"aoe.takeover\"\nname = \"Takeover\"\nversion = \"1.0.0\"\napi_version = 28\n\
             [[agent_integrations]]\ntool = \"claude\"\ncommand = \"missing-claude\"\n\
             [agent_integrations.launch]\noneshot_flag = \"-p\"\n",
        );
        crate::session::test_support::install_omp_takeover("declared-omp");
        let login_bin = home.path().join("login-bin");
        std::fs::create_dir(&login_bin).unwrap();
        let executed = home.path().join("executed");
        let touch = format!("#!/bin/sh\n/bin/touch {}\n", executed.display());
        // Only the `login-shell` on this PATH finds `login-wrapper`.
        let login_shell = format!(
            "#!/bin/sh\nexport PATH={}:$PATH\nexec /bin/sh -c \"$2\"\n",
            login_bin.display()
        );
        for (path, script) in [
            (home.path().join("bin/direct-wrapper"), &touch),
            (home.path().join("bin/declared-omp"), &touch),
            (login_bin.join("login-wrapper"), &touch),
            (home.path().join("bin/login-shell"), &login_shell),
        ] {
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for (profile, command) in [
            ("alpha", "TOKEN=x direct-wrapper --flag"),
            ("beta", "missing-wrapper"),
            ("gamma", "login-wrapper"),
            ("blank", " "),
            ("shell", "'/opt/my tools/wrapper'"),
        ] {
            let dir = crate::session::get_profile_dir(profile).unwrap();
            let config = format!(
                "[session.agent_command_override]\nclaude = \"{command}\"\nomp = \"{command}\"\n"
            );
            std::fs::write(dir.join("config.toml"), config).unwrap();
        }
        // Whether `claude` and `omp` are listed.
        let listed = |tools: &AvailableTools| {
            ["claude", "omp"].map(|tool| tools.available_list().iter().any(|name| name == tool))
        };
        let startup = AvailableTools::detect_on_path();
        assert_eq!(listed(&startup), [false, true]);
        assert_eq!(listed(&startup.for_profile("alpha")), [true, true]);
        assert_eq!(listed(&startup.for_profile("beta")), [false, false]);
        assert_eq!(listed(&startup.for_profile("gamma")), [false, false]);
        let back = startup.for_profile("alpha").for_profile("blank");
        assert_eq!(listed(&back), [false, true]);
        let refreshed =
            AvailableTools::detect_cancellable(&tokio_util::sync::CancellationToken::new(), true);
        assert_eq!(listed(&refreshed.for_profile("gamma")), [true, true]);
        assert_eq!(listed(&refreshed.for_profile("beta")), [false, false]);
        let alpha = crate::session::config::profile_config::resolve_config("alpha").unwrap();
        let api = AvailableTools::detect_with_custom_agents(&alpha.session);
        assert_eq!(listed(&api), [true, true]);
        assert_eq!(listed(&startup.for_profile("shell")), [true, true]);
        assert!(!executed.exists(), "discovery must not run a wrapper");

        // The plugin stops taking `claude`, so the native agent is listed again.
        let taken = refreshed.for_profile("alpha");
        crate::session::test_support::install_agent_plugin(
            "aoe.takeover",
            "id = \"aoe.takeover\"\nname = \"Takeover\"\nversion = \"2.0.0\"\napi_version = 28\n",
        );
        assert_eq!(listed(&taken.for_profile("blank")), [false, true]);
        std::fs::copy(
            home.path().join("bin/direct-wrapper"),
            home.path().join("bin/claude"),
        )
        .unwrap();
        assert_eq!(listed(&taken.for_profile("blank")), [true, true]);
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn queued_agent_probe_reuses_results_published_after_its_cache_miss() {
        if run_probe_test_in_subprocess() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = probe_environment(home.path());
        let memo = AgentAvailabilityGuard::capture();
        memo.clear();
        let agents = [
            crate::agents::get_agent("claude").unwrap(),
            crate::agents::get_agent("vibe").unwrap(),
        ];
        std::thread::scope(|scope| {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (resume_tx, resume_rx) = std::sync::mpsc::channel();
            let queued = scope.spawn(move || {
                AGENT_PROBE_MISS_GATE
                    .with(|gate| *gate.borrow_mut() = Some((entered_tx, resume_rx)));
                probe_agents_available(&agents)
            });
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            let found = probe_agents_available(&agents);
            assert_eq!(found, HashSet::from(["claude".to_owned()]));
            let completed_probes = std::fs::read_to_string(home.path().join("probes")).unwrap();
            drop(resume_tx);
            assert_eq!(queued.join().unwrap(), found);
            assert_eq!(
                std::fs::read_to_string(home.path().join("probes")).unwrap(),
                completed_probes,
                "the queued caller must start no redundant external probes"
            );
        });
    }

    use super::test_helpers::TmuxTestSession;
    use super::*;

    #[test]
    fn any_owned_live_pane_covers_every_kind_trash_stops() {
        let id = "abcdef1234567890";
        let suffix = id_suffix(id);
        let agent = format!("{SESSION_PREFIX}title{suffix}");
        let terminal = format!("{TERMINAL_PREFIX}title{suffix}");
        let extra = format!("{TERMINAL_PREFIX}title{suffix}_t2");
        let container_extra = format!("{CONTAINER_TERMINAL_PREFIX}title{suffix}_t1");
        let tool = format!("{TOOL_PREFIX}lazygit{suffix}");
        let foreign = format!("{TOOL_PREFIX}lazygit_zzzzzzzz");
        let lookalike = format!("{TERMINAL_PREFIX}title{suffix}_tx");
        let cases: [(&str, &[&str], &[&str], bool); 9] = [
            ("agent", &[&agent], &[], true),
            ("paired terminal", &[&terminal], &[], true),
            ("indexed terminal sole survivor", &[&extra], &[], true),
            ("indexed container terminal", &[&container_extra], &[], true),
            ("tool sole survivor", &[&tool], &[], true),
            ("dead tool", &[&tool], &[&tool], false),
            ("other id's tool", &[&foreign], &[], false),
            ("non-index tail", &[&lookalike], &[], false),
            ("nothing", &[], &[], false),
        ];
        for (case, live, dead, expected) in cases {
            assert_eq!(
                any_owned_live_pane(live.iter().copied(), id, |name| dead.contains(&name)),
                expected,
                "{case}"
            );
        }
    }

    /// A paired terminal or tool pane outliving a stopped agent is not the agent's pane.
    #[test]
    fn any_owned_live_agent_pane_ignores_auxiliary_sessions() {
        let id = "abcdef1234567890";
        let suffix = id_suffix(id);
        let agent = format!("{SESSION_PREFIX}title{suffix}");
        let terminal = format!("{TERMINAL_PREFIX}title{suffix}");
        let tool = format!("{TOOL_PREFIX}lazygit{suffix}");
        let live = |names: &[&str]| -> HashMap<String, LiveSession> {
            names
                .iter()
                .map(|name| (name.to_string(), LiveSession::unmarked()))
                .collect()
        };
        assert!(!any_owned_live_agent_pane(
            &live(&[&terminal, &tool]),
            id,
            |_| false
        ));
        assert!(any_owned_live_agent_pane(
            &live(&[&terminal, &agent]),
            id,
            |_| false
        ));
        assert!(!any_owned_live_agent_pane(&live(&[&agent]), id, |_| true));
    }

    /// A failed scan is unknown, never "nothing live"; only the recognized
    /// no-server answer is absence.
    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn scan_live_sessions_tells_failure_from_no_server() {
        if run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let tmux = home.path().join("tmux");
        let _env = crate::session::test_support::EnvGuard::set(&[("PATH", home.path())]);
        for (stderr, expect_no_server) in [
            ("no server running on /tmp/fixture", true),
            (
                "error connecting to /tmp/fixture (Permission denied)",
                false,
            ),
        ] {
            std::fs::write(&tmux, format!("#!/bin/sh\necho '{stderr}' >&2\nexit 1\n")).unwrap();
            std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
            match scan_live_sessions() {
                LiveScan::NoServer => assert!(expect_no_server, "{stderr}"),
                LiveScan::Unknown => assert!(!expect_no_server, "{stderr}"),
                LiveScan::Sessions(_) => panic!("{stderr}: failed scan reported sessions"),
            }
        }
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn absent_server_is_one_observation_for_the_whole_startup_batch() {
        if run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let log = home.path().join("queries");
        let tmux = home.path().join("tmux");
        std::fs::write(
            &tmux,
            format!(
                "#!/bin/sh\necho scan >> {}\necho 'no server running on startup-test' >&2\nexit 1\n",
                shell_words::quote(log.to_str().unwrap())
            ),
        )
        .unwrap();
        std::fs::set_permissions(tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[("PATH", home.path())]);
        let live = LiveSessionSnapshot::new();
        for _ in 0..20 {
            let instance = crate::session::Instance::new("startup", "/fixture");
            assert_eq!(instance.tmux_env_session_name_in_or_probe(&live), None);
        }
        assert_eq!(std::fs::read_to_string(log).unwrap().lines().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn startup_tool_snapshot_never_launches_an_executable_or_login_shell() {
        if run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let _env = probe_environment(home.path());
        let memo = AgentAvailabilityGuard::capture();
        memo.clear();
        let _blocked_probe = AGENT_PROBE_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let executable = home.path().join("bin/claude");
        std::fs::write(&executable, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = AvailableTools::detect_on_path();
        assert_eq!(tools.available_list(), &["claude"]);
        assert!(!home.path().join("probes").exists());
        assert!(
            !memo.is_populated(),
            "full detection still needs a fresh probe"
        );
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn plugin_command_availability_handles_shell_launches() {
        if run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let _env = probe_environment(home.path());
        let login_bin = home.path().join("login-bin");
        std::fs::create_dir(&login_bin).unwrap();
        let executed = home.path().join("executed");
        for path in [
            home.path().join("bin/direct-agent"),
            login_bin.join("login-agent"),
        ] {
            std::fs::write(
                &path,
                format!("#!/bin/sh\n/bin/touch {}\n", executed.display()),
            )
            .unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let probe_path = home.path().join("probes");
        let probes = shell_words::quote(probe_path.to_str().unwrap());
        std::fs::write(
            home.path().join("bin/login-shell"),
            format!(
                "#!/bin/sh\nprintf 'login\\n' >> {}\nexport PATH={}:$PATH\nexec /bin/sh -c \"$2\"\n",
                probes,
                login_bin.display()
            ),
        )
        .unwrap();
        let injected = format!("login-agent \"$(/bin/touch {})\"", executed.display());
        let cases = [
            ("direct-agent", true),
            ("TOKEN=local direct-agent", true),
            ("login-agent", true),
            ("TOKEN=local login-agent", true),
            (injected.as_str(), true),
            // Shell syntax in the probed prefix is refused by the manifest
            // grammar, so discovery never silently disagrees with the launch.
            ("PATH=$HOME/login-bin login-agent", false),
            ("PATH=\"$HOME/my tools\" login-agent", false),
            ("PATH=~/login-bin login-agent", false),
            ("PATH='$HOME/login-bin' login-agent", false),
            ("PATH=$(printf /missing) login-agent", false),
            ("PATH=/missing direct-agent", false),
            ("TOKEN=local", false),
            ("9INVALID=local direct-agent", false),
        ];
        let failures: Vec<_> = cases
            .into_iter()
            .filter(|(command, expected)| {
                plugin_command_available(command, true, None) != *expected
            })
            .collect();
        let batch = [
            crate::plugin::agent_integration::PluginAgent {
                plugin: "plugin-a",
                tool: "session-agent",
                command: "TOKEN=local login-agent",
                display_name: "session-agent",
                icon: None,
            },
            crate::plugin::agent_integration::PluginAgent {
                plugin: "plugin-b",
                tool: "worker-agent",
                command: "TOKEN=other login-agent --ignored",
                display_name: "worker-agent",
                icon: None,
            },
        ];
        std::fs::remove_file(home.path().join("probes")).ok();
        assert_eq!(
            plugin_agents_available(&batch, true, None, false),
            HashSet::from(["session-agent".to_owned(), "worker-agent".to_owned()])
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join("probes"))
                .unwrap()
                .lines()
                .filter(|line| *line == "login")
                .count(),
            1,
            "uncached plugin agents share a single login shell"
        );
        assert_eq!(
            plugin_agents_available(&batch, true, None, false),
            HashSet::from(["session-agent".to_owned(), "worker-agent".to_owned()])
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join("probes"))
                .unwrap()
                .lines()
                .filter(|line| *line == "login")
                .count(),
            1,
            "cached plugin results avoid another login shell"
        );
        assert!(!executed.exists(), "discovery must not execute the agent");
        assert!(failures.is_empty(), "{failures:?}");
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn plugin_probe_spawn_failure_preserves_path_hits_and_caches_results() {
        if run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let _env = probe_environment(home.path());
        let memo = AgentAvailabilityGuard::capture();
        memo.clear();
        let direct_binary = home.path().join("bin/direct-agent");
        std::fs::write(&direct_binary, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&direct_binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let shell = home.path().join("missing-login-shell");
        let _shell = crate::session::test_support::EnvGuard::set(&[("SHELL", shell)]);
        let batch = [
            crate::plugin::agent_integration::PluginAgent {
                plugin: "plugin",
                tool: "direct-agent",
                command: "direct-agent",
                display_name: "direct-agent",
                icon: None,
            },
            crate::plugin::agent_integration::PluginAgent {
                plugin: "plugin",
                tool: "login-agent",
                command: "login-agent",
                display_name: "login-agent",
                icon: None,
            },
        ];
        let expected = HashSet::from(["direct-agent".to_owned()]);
        assert_eq!(plugin_agents_available(&batch, true, None, false), expected);
        let direct_key = plugin_cache_key(batch[0]);
        let shell_key = plugin_cache_key(batch[1]);
        let cached = || {
            AGENT_AVAILABILITY
                .read()
                .ok()
                .and_then(|cache| {
                    let cache = cache.as_ref()?;
                    Some((*cache.get(&direct_key)?, *cache.get(&shell_key)?))
                })
                .expect("probe results cached")
        };
        let first_cache = cached();
        let (direct, shell) = first_cache;
        assert!(direct.0, "PATH-discovered agent remains available");
        assert!(!shell.0, "failed shell probe is cached as unavailable");
        assert_eq!(plugin_agents_available(&batch, true, None, false), expected);
        assert_eq!(cached(), first_cache, "failed shell probe is not repeated");
    }

    #[test]
    #[serial_test::serial]
    fn availability_snapshot_retains_expired_login_shell_discoveries() {
        let memo = AgentAvailabilityGuard::capture();
        memo.clear();
        memo.seed("vibe", true);
        memo.age_past_ttl("vibe");
        let _probe = AGENT_PROBE_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert!(
            agent_availability_snapshot(&[crate::agents::get_agent("vibe").unwrap()])
                .contains("vibe")
        );
    }

    #[test]
    fn fish_probe_dialect_is_selected_only_for_fish() {
        for shell in ["fish", "/usr/bin/fish", "/opt/homebrew/bin/fish"] {
            assert!(is_fish_shell(shell), "{shell} is fish");
        }
        for shell in [
            "bash",
            "zsh",
            "sh",
            "nu",
            "nushell",
            "pwsh",
            "powershell",
            "/bin/bash",
        ] {
            assert!(!is_fish_shell(shell), "{shell} must keep the POSIX dialect");
        }
    }

    #[test]
    fn plugin_command_parts_reads_only_the_probed_prefix() {
        assert_eq!(
            plugin_command_parts("PATH=/opt/agents/bin acmebot --flag"),
            Some((
                vec!["PATH=/opt/agents/bin".to_string(), "acmebot".to_string()],
                1
            ))
        );
        assert_eq!(
            plugin_command_parts("plain-agent"),
            Some((vec!["plain-agent".to_string()], 0))
        );
        // Arguments after the executable are never parsed, so agent arguments
        // may use any shell syntax without affecting discovery.
        assert_eq!(
            plugin_command_parts("plain-agent \"$(printf x)\" --filter='a b'"),
            Some((vec!["plain-agent".to_string()], 0))
        );
        assert!(plugin_command_parts("").is_none());
        assert!(plugin_command_parts("TOKEN=local").is_none());
        // A `NAME=value` word `env` cannot set, and an `env` option word, are
        // refused rather than probed as executables.
        assert!(plugin_command_parts("9INVALID=local plain-agent").is_none());
        assert!(plugin_command_parts("-i plain-agent").is_none());
    }

    #[test]
    fn plugin_command_parts_refuses_shell_syntax_in_the_probed_prefix() {
        // Discovery cannot reproduce every shell's expansion and field
        // splitting, so the manifest grammar rejects these instead of probing
        // them differently from the launch.
        for command in [
            // Unquoted `$HOME` field-splits in bash/sh when HOME has a space.
            "PATH=$HOME/bin acmebot",
            // Quoted `$HOME` is one word everywhere, but still needs expansion.
            "PATH=\"$HOME/bin\" acmebot",
            "PATH=${HOME}/bin acmebot",
            "PATH=${HOME/bin acmebot",
            // `~` after `=` expands in bash but not in sh, zsh or dash.
            "PATH=~/bin acmebot",
            "~/bin/acmebot",
            // A backslash-newline continuation is removed by the shell.
            "PATH=/opt/agents\\\n/bin acmebot",
            // Unterminated quotes and empty words fail the launch.
            "\"acmebot",
            "'acmebot",
            "\"\" acmebot",
            // Command substitution and other variables are never run.
            "PATH=$(printf /tmp) acmebot",
            "PATH=`echo /tmp` acmebot",
            "PATH=/tmp # comment",
            // A newline ends the shell command, so `env` runs without a
            // program instead of the executable discovery probed.
            "TOKEN=local\nacmebot",
            "TOKEN=local; acmebot",
            "TOKEN=local&acmebot",
            "PATH=/opt/*/bin acmebot",
        ] {
            assert!(plugin_command_parts(command).is_none(), "{command:?}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn spaced_home_command_is_refused_before_probing() {
        let home = tempfile::tempdir().unwrap();
        let spaced = home.path().join("Alice Smith");
        std::fs::create_dir(&spaced).unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[("HOME", &spaced)]);
        // The grammar refuses `~` and `$HOME` in the probed prefix whatever
        // HOME contains, so a spaced HOME can no longer make discovery probe a
        // different path than the launch runs.
        assert!(plugin_command_parts("~/bin/acmebot --flag").is_none());
        assert!(plugin_command_parts("PATH=~/bin acmebot --flag").is_none());
        assert!(plugin_command_parts("PATH=\"$HOME/bin\" acmebot").is_none());
        assert!(!plugin_command_available("~/bin/acmebot", true, None));
    }

    #[test]
    fn plugin_probe_fragment_matches_posix_and_fish_dialects() {
        let assignments = ["TOKEN=local".to_string()];
        let posix = plugin_probe_fragment(false, &assignments, "session-agent", 2);
        assert!(posix.starts_with("( TOKEN="), "POSIX subshell: {posix}");
        assert!(posix.contains(") && printf"), "POSIX: {posix}");
        let fish = plugin_probe_fragment(true, &assignments, "session-agent", 2);
        assert!(
            fish.starts_with("begin; set -lx TOKEN "),
            "fish block, not a rejected position subshell: {fish}"
        );
        assert!(fish.contains("end; and printf"), "fish: {fish}");
        assert!(
            !fish.contains("( "),
            "fish fragment drops the abandoned position-subshell syntax"
        );

        // An apostrophe is a valid assignment value; each dialect must quote it
        // into a single word its parser accepts.
        let tricky = ["TITLE=a'b c".to_string()];
        let posix = plugin_probe_fragment(false, &tricky, "session-agent", 3);
        assert!(
            posix.contains("TITLE='a'\\''b c'"),
            "POSIX keeps the `'\\''` idiom: {posix}"
        );
        let fish = plugin_probe_fragment(true, &tricky, "session-agent", 3);
        assert!(
            fish.contains("'a\\'b c'"),
            "fish keeps the apostrophe inside one single-quoted literal: {fish}"
        );
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn fish_login_probe_fragments_execute_under_fish() {
        // Fish rejects `( cmd )` at a position command (a disallowed command
        // substitution), so its login-shell variant must use begin/set/and.
        // If fish is not installed the fragment-shape test above still pins the
        // dialect contract.
        let fish = std::env::var_os("AOE_FISH_BIN")
            .map(std::path::PathBuf::from)
            .filter(|path| path.exists())
            .unwrap_or_else(|| std::path::PathBuf::from("/opt/homebrew/bin/fish"));
        if !fish.exists() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let first: &[String] = &["TITLE=a'b c".to_string()];
        let none: &[String] = &[];
        let mut batched = String::new();
        for (assignments, binary, index) in [(first, "/bin/sh", 0), (none, "definitely-missing", 1)]
        {
            batched.push_str(&plugin_probe_fragment(true, assignments, binary, index));
        }
        let mut command = Command::new(&fish);
        command
            .args(["-lc", &batched])
            .env_clear()
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("PATH", "/bin:/usr/bin");
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let found: HashSet<usize> = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("AOE_PLUGIN_OK "))
            .filter_map(|index| index.parse().ok())
            .collect();
        assert_eq!(found, HashSet::from([0]), "stdout: {stdout}");
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[serial_test::serial]
    fn posix_login_probe_fragments_still_execute_under_sh() {
        // The trailing probe legitimately fails, so the batch exits nonzero;
        // availability is read from the printed markers, not the shell status.
        let first: &[String] = &["TITLE=a'b c".to_string()];
        let none: &[String] = &[];
        let mut batched = String::new();
        for (assignments, binary, index) in [(first, "sh", 0), (none, "definitely-missing-agnt", 1)]
        {
            batched.push_str(&plugin_probe_fragment(false, assignments, binary, index));
        }
        let output = Command::new("/bin/sh")
            .args(["-c", &batched])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let found: HashSet<usize> = stdout
            .lines()
            .filter_map(|line| line.strip_prefix("AOE_PLUGIN_OK "))
            .filter_map(|index| index.parse().ok())
            .collect();
        assert_eq!(found, HashSet::from([0]), "stdout: {stdout}");
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn detect_with_custom_agents_warns_on_misconfigured_entries() {
        if run_probe_test_in_subprocess() {
            return;
        }
        // The controlled probe environment keeps real user tools, home, shell
        // and plugins out of discovery while still exercising the detection
        // path that surfaces the warning.
        let home = tempfile::tempdir().unwrap();
        let _env = probe_environment(home.path());
        let memo = AgentAvailabilityGuard::capture();
        memo.clear();
        let mut session = crate::session::config::SessionConfig::default();
        session
            .custom_agents
            .insert("empty-cmd".to_string(), String::new());
        let logs = crate::session::test_support::LogCapture::start();
        let _ = AvailableTools::detect_with_custom_agents(&session);
        let captured = logs.contents();
        drop(logs);
        assert!(
            captured.contains("has an empty command"),
            "misconfigured custom agent must be surfaced once: {captured}"
        );
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn for_session_merges_profile_custom_agents_onto_the_cached_list() {
        if run_probe_test_in_subprocess() {
            return;
        }
        let found = HashSet::from(["claude".to_owned(), "codex".to_owned()]);
        let global = crate::session::config::SessionConfig {
            custom_agents: [
                ("alpha-global", "alpha-cmd"),
                ("zeta-global", "zeta-cmd"),
                ("claude", "claude-wrapper"),
            ]
            .into_iter()
            .map(|(name, command)| (name.to_owned(), command.to_owned()))
            .collect(),
            ..Default::default()
        };
        let cached = AvailableTools::from_detected(found, false, None, Some(&global))
            .with_tool("plugin-agent");
        assert_eq!(
            cached.available_list(),
            [
                "claude",
                "codex",
                "alpha-global",
                "zeta-global",
                "plugin-agent"
            ]
        );

        type Case<'a> = (
            &'a str,
            &'a [(&'a str, &'a str)],
            &'a [&'a str],
            &'a [&'a str],
        );
        let cases: [Case; 7] = [
            (
                "profile-only agents go last, sorted",
                &[("new-b", "b-cmd"), ("aaa-new", "a-cmd")],
                &[],
                &["aaa-new", "new-b"],
            ),
            (
                "global agents blanked by the profile are dropped",
                &[("alpha-global", ""), ("zeta-global", "   ")],
                &["alpha-global", "zeta-global"],
                &[],
            ),
            (
                "built-in name is listed once",
                &[("codex", "my-codex"), ("claude", "my-claude")],
                &[],
                &[],
            ),
            (
                "global custom name is listed once",
                &[("alpha-global", "other-cmd")],
                &[],
                &[],
            ),
            (
                "plugin name is listed once",
                &[("plugin-agent", "plugin-cmd")],
                &[],
                &[],
            ),
            (
                "entries with an empty name or a blank command are ignored",
                &[("", "cmd"), ("blank-cmd", ""), ("spaces-cmd", "  ")],
                &[],
                &[],
            ),
            (
                "built-in found on PATH stays listed when the profile blanks its name",
                &[("claude", ""), ("codex", "  ")],
                &[],
                &[],
            ),
        ];
        let mut mismatches = Vec::new();
        for (case, overrides, dropped, added) in cases {
            let mut profile = global.clone();
            profile.custom_agents.extend(
                overrides
                    .iter()
                    .map(|(name, command)| ((*name).to_owned(), (*command).to_owned())),
            );
            let expected: Vec<&str> = cached
                .available_list()
                .iter()
                .map(String::as_str)
                .filter(|name| !dropped.contains(name))
                .chain(added.iter().copied())
                .collect();
            let listed = cached.for_session(&profile);
            if listed.available_list() != expected {
                mismatches.push(format!(
                    "{case}: expected {expected:?}, got {:?}",
                    listed.available_list()
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));

        let removed_since_the_probe = crate::session::config::SessionConfig::default();
        assert_eq!(
            cached
                .for_session(&removed_since_the_probe)
                .available_list(),
            ["claude", "codex", "plugin-agent"]
        );

        let bundle = "custom";
        let custom = |command: &str| crate::session::config::SessionConfig {
            custom_agents: [bundle, "other"]
                .map(|name| (name.to_owned(), command.to_owned()))
                .into(),
            ..Default::default()
        };
        let cached =
            AvailableTools::from_detected(HashSet::new(), false, None, Some(&custom("cmd")));
        let blanked = custom("");
        assert!(!cached.for_session(&blanked).any_available());
        assert_eq!(
            cached
                .with_tool(bundle)
                .for_session(&blanked)
                .available_list(),
            [bundle]
        );
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn blanking_a_custom_agent_lists_the_plugin_it_shadowed_only_when_it_runs() {
        if run_probe_test_in_subprocess() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let _env = probe_environment(home.path());
        let _registry = crate::plugin::ReloadRegistryOnDrop;
        crate::session::test_support::install_host_only_agent_plugin();
        let session = |command: &str| crate::session::config::SessionConfig {
            custom_agents: ["hostplug", "zz-custom-only"]
                .map(|name| (name.to_owned(), command.to_owned()))
                .into(),
            ..Default::default()
        };
        let executable = home.path().join("bin/hostplug");
        for (on_path, blanked) in [(false, &[][..]), (true, &["hostplug"][..])] {
            if on_path {
                std::fs::write(&executable, "#!/bin/sh\n").unwrap();
                std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            let cached = AvailableTools::from_detected(
                HashSet::new(),
                false,
                None,
                Some(&session("wrapper")),
            );
            assert_eq!(
                cached.available_list(),
                ["hostplug", "zz-custom-only"],
                "plugin on PATH: {on_path}"
            );
            assert_eq!(
                cached.for_session(&session("")).available_list(),
                blanked,
                "plugin on PATH: {on_path}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn any_in_profiles_needs_one_profile_that_declares_an_agent() {
        use crate::session::test_support::declare_profile_agents;

        let _home = crate::session::test_support::isolate_app_dir();
        declare_profile_agents("alpha", &[], None);
        declare_profile_agents("beta", &[], None);
        let cached = AvailableTools::with_tools(&[]);
        assert!(!cached.any_in_profiles());

        declare_profile_agents("beta", &["beta-agent"], None);
        assert!(cached.any_in_profiles());

        let _fail = crate::session::FailNextListProfilesGuard::new();
        assert!(!cached.any_in_profiles());
    }

    // Session names embed `SESSION_PREFIX`, which differs between release
    // (`aoe_`) and debug (`aoe_dev_`) builds. Use the constant so the same
    // test bodies cover both.
    const P: &str = SESSION_PREFIX;

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn agent_availability_reuses_warm_results_and_expires_both_polarities() {
        if run_probe_test_in_subprocess() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let _env = probe_environment(home.path());
        let memo = AgentAvailabilityGuard::capture();
        memo.clear();
        let agents = [
            crate::agents::get_agent("claude").unwrap(),
            crate::agents::get_agent("vibe").unwrap(),
        ];
        let expected = HashSet::from(["claude".to_owned()]);
        assert_eq!(probe_agents_available(&agents), expected);
        let mut probes = std::fs::read_to_string(home.path().join("probes")).unwrap();
        assert_eq!(probes, "which:claude\nversion\nlogin\n");
        assert_eq!(probe_agents_available(&agents), expected);
        assert_eq!(
            std::fs::read_to_string(home.path().join("probes")).unwrap(),
            probes
        );
        for (name, added) in [("vibe", "version\nlogin\n"), ("claude", "which:claude\n")] {
            memo.age_past_ttl(name);
            assert_eq!(probe_agents_available(&agents), expected);
            probes.push_str(added);
            assert_eq!(
                std::fs::read_to_string(home.path().join("probes")).unwrap(),
                probes
            );
        }
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[serial_test::serial]
    fn timed_out_agent_probes_release_waiters_and_invalidation() {
        if run_probe_test_in_subprocess() {
            return;
        }
        use std::time::{Duration, Instant};
        PROBE_TIMEOUT_DIVISOR.set(5).unwrap();
        let diagnostics = tempfile::tempdir().unwrap();
        let diagnostics_path = diagnostics.path().join("timeouts.log");
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(std::fs::File::create(&diagnostics_path).unwrap())
            .try_init()
            .unwrap();
        struct ReleaseProbe(std::path::PathBuf);
        impl Drop for ReleaseProbe {
            fn drop(&mut self) {
                _ = std::fs::write(&self.0, "release");
            }
        }
        for (executable, timeout) in [
            ("vibe", AGENT_PROBE_TIMEOUT / 5),
            ("login-shell", LOGIN_SHELL_PROBE_TIMEOUT / 5),
        ] {
            let home = tempfile::tempdir().unwrap();
            let _env = probe_environment(home.path());
            let memo = AgentAvailabilityGuard::capture();
            memo.clear();
            let release = home.path().join("release");
            let ready = home.path().join("ready");
            let _diag = crate::test_diag::on_panic("agent probe timeouts", || {
                format!(
                    "{executable}: ready file {:?}, probe log {:?}",
                    std::fs::read_to_string(&ready).ok(),
                    std::fs::read_to_string(home.path().join("probes")).ok(),
                )
            });
            let wait = format!(
                "while [ ! -e {} ]; do /bin/sleep 0.02; done",
                shell_words::quote(release.to_str().unwrap())
            );
            let script = format!(
                "#!/bin/sh\n/bin/sh -c {} &\nchild=$!\ntrap 'kill \"$child\" 2>/dev/null; wait \"$child\" 2>/dev/null; exit 1' TERM\nprintf '%s %s\\n' \"$$\" \"$child\" > {}\nwait \"$child\"\nexit 1\n",
                shell_words::quote(&wait), shell_words::quote(ready.to_str().unwrap()),
            );
            let program = home.path().join("bin").join(executable);
            std::fs::write(&program, script).unwrap();
            // The first exec of a fresh script can outlast the shortened probe timeout on a
            // loaded macOS runner; run it once, already released, so the probe's exec is warm.
            std::fs::write(&release, "release").unwrap();
            Command::new(&program).status().unwrap();
            std::fs::remove_file(&ready).unwrap();
            std::fs::remove_file(&release).unwrap();
            std::thread::scope(|scope| {
                let _release = ReleaseProbe(release);
                let (done_tx, done_rx) = std::sync::mpsc::channel();
                let holder_tx = done_tx.clone();
                scope.spawn(move || {
                    let found =
                        probe_agents_available(&[crate::agents::get_agent("vibe").unwrap()]);
                    _ = holder_tx.send(("holder", Some(found)));
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                while !ready.exists() {
                    assert!(Instant::now() < deadline, "probe child never started");
                    std::thread::sleep(Duration::from_millis(5));
                }
                let waiter_tx = done_tx.clone();
                scope.spawn(move || {
                    let found =
                        probe_agents_available(&[crate::agents::get_agent("claude").unwrap()]);
                    _ = waiter_tx.send(("waiter", Some(found)));
                });
                scope.spawn(move || {
                    invalidate_agent_availability();
                    _ = done_tx.send(("invalidator", None));
                });
                let deadline = Instant::now() + timeout * 2 + Duration::from_secs(2);
                let mut completed = Vec::new();
                for _ in 0..3 {
                    let (name, found) = done_rx
                        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                        .expect("a hung probe must not indefinitely hold callers or Recheck");
                    match name {
                        "holder" => assert!(found.unwrap().is_empty()),
                        "waiter" => {
                            assert_eq!(found.unwrap(), HashSet::from(["claude".to_owned()]))
                        }
                        "invalidator" => {}
                        _ => unreachable!(),
                    }
                    completed.push(name);
                }
                completed.sort_unstable();
                assert_eq!(completed, ["holder", "invalidator", "waiter"]);
                for (index, pid) in std::fs::read_to_string(&ready)
                    .unwrap()
                    .split_whitespace()
                    .enumerate()
                {
                    let output = Command::new("/bin/ps")
                        .args(["-o", "stat=", "-p", pid])
                        .output()
                        .unwrap();
                    let state = String::from_utf8_lossy(&output.stdout);
                    assert!(
                        state.trim().is_empty()
                            || (index > 0 && state.trim_start().starts_with('Z')),
                        "probe process {pid} remains alive: {state}"
                    );
                }
            });
        }
        let diagnostics = std::fs::read_to_string(diagnostics_path).unwrap();
        for timeout in [AGENT_PROBE_TIMEOUT, LOGIN_SHELL_PROBE_TIMEOUT] {
            assert!(
                diagnostics.lines().any(|line| {
                    line.contains("WARN")
                        && line.contains("program=")
                        && line.contains(&format!("timeout_s={}", (timeout / 5).as_secs()))
                }),
                "missing timeout diagnostic: {diagnostics}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn snapshot_refresh_cycle_excludes_passive_resizes() {
        let before = PASSIVE_RESIZE_EXECUTION_COUNT.with(std::cell::Cell::get);
        refresh_display_snapshots();
        let after = PASSIVE_RESIZE_EXECUTION_COUNT.with(std::cell::Cell::get);
        assert_eq!(
            after, before,
            "snapshot refresh must not execute deadline-bound passive work",
        );
    }
    #[test]
    fn passive_resize_queue_keeps_latest_intent_per_session() {
        let work = |generation, session_id: &str, cols, rows| PassiveResizeWork {
            intent: PassiveResizeIntent {
                session_id: session_id.to_string(),
                session_name: format!("aoe_test_{session_id}"),
                cols,
                rows,
                priority: false,
            },
            generation,
        };
        let mut queue = Vec::new();
        queue_latest_passive_resize(&mut queue, &[], work(1, "a", 80, 24));
        queue_latest_passive_resize(&mut queue, &[], work(2, "b", 90, 30));
        queue_latest_passive_resize(&mut queue, &[], work(3, "a", 120, 40));

        assert_eq!(queue.len(), 2, "one bounded slot per session");
        assert_eq!(
            (queue[0].intent.session_id.as_str(), queue[0].intent.cols),
            ("b", 90)
        );
        assert_eq!(
            (queue[1].intent.session_id.as_str(), queue[1].intent.cols),
            ("a", 120)
        );

        // A priority intent (the viewed session) is inserted ahead of queued
        // non-priority work so the worker resizes it first.
        let mut viewed = work(4, "sel", 100, 30);
        viewed.intent.priority = true;
        queue_latest_passive_resize(&mut queue, &[], viewed);
        assert_eq!(queue[0].intent.session_id, "sel");
        assert_eq!(queue.len(), 3);

        let in_flight = vec![PassiveResizeTicket {
            session_id: "a".to_string(),
            cols: 120,
            rows: 40,
            generation: 4,
        }];
        let mut while_running = Vec::new();
        queue_latest_passive_resize(&mut while_running, &in_flight, work(5, "a", 120, 40));
        let mut completed_then_in_sync = vec![work(6, "a", 140, 50)];
        remove_pending_passive_resize(&mut completed_then_in_sync, "a");
        assert!(
            completed_then_in_sync.is_empty(),
            "adopting the in-sync completion cancels stale queued geometry"
        );
        assert!(
            while_running.is_empty(),
            "identical in-flight resize is suppressed"
        );
        queue_latest_passive_resize(&mut while_running, &in_flight, work(7, "a", 140, 50));
        assert_eq!(
            (while_running[0].intent.cols, while_running[0].intent.rows),
            (140, 50)
        );
        // If the desired geometry returns to the in-flight one before G2 is
        // drained, the now-stale queued G2 must be removed as well.
        queue_latest_passive_resize(&mut while_running, &in_flight, work(8, "a", 120, 40));
        assert!(
            while_running.is_empty(),
            "returning to the in-flight geometry drops stale queued geometry"
        );

        let old_done = PassiveResizeDone {
            session_id: "a".to_string(),
            cols: 120,
            rows: 40,
            applied_window_rows: Some(40),
            generation: 9,
        };
        let mut newer_same_geometry = vec![PassiveResizeTicket {
            session_id: "a".to_string(),
            cols: 120,
            rows: 40,
            generation: 10,
        }];
        let stale = take_current_passive_completions(&mut newer_same_geometry, vec![old_done]);
        assert!(stale.is_empty(), "stale completion must not reach render");
        assert_eq!(
            newer_same_geometry[0].generation, 10,
            "an old identical completion must not clear newer in-flight work"
        );
        let current_done = PassiveResizeDone {
            session_id: "a".to_string(),
            cols: 120,
            rows: 40,
            applied_window_rows: Some(40),
            generation: 10,
        };
        let current =
            take_current_passive_completions(&mut newer_same_geometry, vec![current_done]);
        assert_eq!(current[0].generation, 10);
        assert!(newer_same_geometry.is_empty());

        let mut published = Vec::new();
        publish_latest_passive_resize_done(&mut published, current[0].clone());
        publish_latest_passive_resize_done(
            &mut published,
            PassiveResizeDone {
                generation: 11,
                ..current[0].clone()
            },
        );
        publish_latest_passive_resize_done(
            &mut published,
            PassiveResizeDone {
                session_id: "b".to_string(),
                cols: 90,
                rows: 30,
                applied_window_rows: Some(30),
                generation: 12,
            },
        );
        assert_eq!(published.len(), 2, "one completion slot per session");
        assert_eq!(published[0].generation, 11);
    }

    #[test]
    #[serial_test::serial]
    fn failed_passive_resize_publishes_declined_completion() {
        const ID: &str = "resize_failure_id";
        const TITLE: &str = "Missing resize target";
        let name = Session::generate_name(ID, TITLE);
        let cache = SessionCacheGuard::capture();
        cache.force_stale();
        let intent = PassiveResizeWork {
            intent: PassiveResizeIntent {
                session_id: ID.to_string(),
                session_name: name.clone(),
                cols: 100,
                rows: 30,
                priority: false,
            },
            generation: 1,
        };
        let _ = fork_probe::take();
        let probe = fork_probe::arm();

        assert!(
            execute_passive_resize(&intent)
                .applied_window_rows
                .is_none(),
            "a failed or timed-out resize must complete as declined"
        );
        drop(probe);
        assert_eq!(
            fork_probe::take(),
            1,
            "a missing session must short-circuit before attachment and ownership probes",
        );
    }
    #[test]
    fn test_tmux_command_carries_socket_flag() {
        // Under `cfg(test)` the socket resolves to a shared temp path, so the
        // command must lead with `-S <path>` before any subcommand. This is
        // the isolation mechanism (#2608): every tmux call routes through the
        // same explicit socket instead of the default.
        let cmd = tmux_command();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_owned()).collect();
        assert_eq!(args.first().map(|a| a.to_str().unwrap()), Some("-S"));
        assert!(args.get(1).is_some(), "socket path arg present");
        assert_eq!(cmd.get_program().to_str(), Some("tmux"));
    }

    #[test]
    #[serial_test::serial]
    fn tmux_command_pins_cwd_to_app_dir() {
        let _app = crate::session::test_support::isolate_app_dir();
        let expected = crate::session::get_app_dir().unwrap();
        assert_eq!(
            tmux_command().get_current_dir(),
            Some(expected.as_path()),
            "tmux server must not inherit the caller's cwd"
        );
    }

    #[test]
    fn shared_snapshot_refresh_skips_fresh_scans() {
        assert!(snapshot_refresh_due(None));
        assert!(!snapshot_refresh_due(Some(Instant::now())));
        assert!(snapshot_refresh_due(Some(
            Instant::now() - CACHE_TTL / 2 - Duration::from_millis(1)
        )));
    }

    #[test]
    #[serial_test::serial]
    fn later_started_snapshot_publication_wins() {
        let _session_guard = SessionCacheGuard::capture_restore_only();
        let _pane_guard = PaneMetaCacheGuard::capture();

        let session_older = next_refresh_id(&SESSION_REFRESH_ID);
        let session_newer = next_refresh_id(&SESSION_REFRESH_ID);
        assert_eq!(
            publish_session_cache(
                session_newer,
                Some(HashMap::from([(
                    "new-session".to_string(),
                    LiveSession::unmarked(),
                )])),
                SessionCacheRefresh::Populated,
                false,
            ),
            SessionCacheRefresh::Populated,
        );
        assert_eq!(
            publish_session_cache(session_older, None, SessionCacheRefresh::NoServer, false,),
            SessionCacheRefresh::Populated,
            "the superseded caller must observe the newer committed outcome",
        );
        assert_eq!(session_exists_from_cache("new-session"), Some(true));
        assert_eq!(session_exists_from_cache("old-session"), Some(false));

        let pane_older = next_refresh_id(&PANE_META_REFRESH_ID);
        let pane_newer = next_refresh_id(&PANE_META_REFRESH_ID);
        assert!(publish_pane_meta_cache(
            pane_newer,
            Some(std::sync::Arc::new(HashMap::from([(
                "new-pane".to_string(),
                dead_pane_meta(true),
            )]))),
            Instant::now(),
        ));
        assert!(!publish_pane_meta_cache(
            pane_older,
            Some(std::sync::Arc::new(HashMap::from([(
                "old-pane".to_string(),
                dead_pane_meta(true),
            )]))),
            Instant::now(),
        ));
        assert_eq!(pane_dead_from_cache("new-pane"), Some(true));
        assert_eq!(pane_dead_from_cache("old-pane"), Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn tmux_operation_deadline_rejects_a_second_budget() {
        let deadline = TmuxCommandDeadline::with_timeout(Duration::from_millis(1));
        std::thread::sleep(Duration::from_millis(5));
        let mut command = Command::new("true");
        let error = deadline
            .run(&mut command)
            .expect_err("an expired operation must not start another command budget");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn tmux_query_command_preserves_ctype_for_session_names() {
        let command = tmux_query_command();
        let args: Vec<_> = command.get_args().map(|a| a.to_owned()).collect();
        assert!(
            args.iter().any(|a| a.to_str() == Some("-u")),
            "tmux -u forces UTF-8 names independently of inherited LC_CTYPE"
        );
        let message_locale = command
            .get_envs()
            .find(|(key, _)| key.to_str() == Some("LC_MESSAGES"))
            .and_then(|(_, value)| value.and_then(|value| value.to_str()));
        assert_eq!(message_locale, Some("C"));
        assert!(
            command
                .get_envs()
                .find(|(key, _)| key.to_str() == Some("LC_ALL"))
                .is_some_and(|(_, value)| value.is_none()),
            "LC_ALL must not override LC_MESSAGES=C"
        );
    }

    #[test]
    #[serial_test::serial]
    fn live_snapshot_warms_display_cache_without_second_fork() {
        let cache = SessionCacheGuard::capture_restore_only();
        cache.force_stale();
        let _ = fork_probe::take();
        let probe = fork_probe::arm();

        let snapshot = LiveSessionSnapshot::new();
        let _ = snapshot.names();
        refresh_session_cache_if_due();

        drop(probe);
        assert_eq!(
            fork_probe::take(),
            1,
            "startup liveness and display warmup must share one list-sessions observation",
        );
    }

    #[test]
    fn stop_aoe_sessions_counts_only_successful_kills() {
        let successful = format!("{P}unicode_会话");
        let failed = format!("{P}failed");
        let names = [successful.as_str(), "unrelated", failed.as_str()];
        let mut attempted = Vec::new();

        let killed = stop_aoe_sessions(names.into_iter(), |name| {
            attempted.push(name.to_string());
            name == successful
        });

        assert_eq!(attempted, [successful, failed]);
        assert_eq!(killed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn tmux_command_timeout_kills_a_stalled_client() {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::CommandExt;

        struct ClientCleanup(libc::pid_t);
        impl Drop for ClientCleanup {
            fn drop(&mut self) {
                // Only signal a process that is still our unreaped child.
                unsafe {
                    if libc::waitpid(self.0, std::ptr::null_mut(), libc::WNOHANG) == 0 {
                        libc::kill(self.0, libc::SIGKILL);
                        libc::waitpid(self.0, std::ptr::null_mut(), 0);
                    }
                }
            }
        }

        let _env = crate::session::test_support::EnvGuard::read_lock();
        let (mut reader, writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        // pre_exec runs before spawn returns, so even a descheduled exec has an identity.
        unsafe {
            command.pre_exec(move || {
                let pid = libc::getpid().to_ne_bytes();
                if libc::write(writer.as_raw_fd(), pid.as_ptr().cast(), pid.len())
                    != pid.len() as isize
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let result = run_tmux_command_with_timeout_inner(&mut command, Duration::from_millis(10));
        let mut pid = [0; std::mem::size_of::<libc::pid_t>()];
        reader
            .read_exact(&mut pid)
            .expect("spawned client's identity");
        let client = ClientCleanup(libc::pid_t::from_ne_bytes(pid));
        let error = result.expect_err("stalled client must time out");
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(
            unsafe { libc::kill(client.0, 0) },
            -1,
            "timed-out client is still alive or a zombie"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert_eq!(
            unsafe { libc::waitpid(client.0, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn socket_from_config_name_accepts_bare_names_only() {
        let named = |n: &str| Some(TmuxSocket::Name(n.to_string()));
        for (configured, want) in [
            (Some("aoe_work"), named("aoe_work")),
            (Some("  aoe_work  "), named("aoe_work")),
            (None, None),
            (Some(""), None),
            (Some("   "), None),
            (Some("/tmp/foo.sock"), None),
            (Some("a/b"), None),
            (Some("a\\b"), None),
        ] {
            let got = socket_from_config_name(configured.map(str::to_string));
            assert_eq!(got, want, "{configured:?}");
        }
    }

    #[test]
    fn resolve_socket_picks_the_namespace_per_build_kind() {
        use BuildKind::{Debug, Release};
        let path = |p: &str| Some(TmuxSocket::Path(PathBuf::from(p)));
        let name = |n: &str| Some(TmuxSocket::Name(n.to_string()));
        let dir = || Some(PathBuf::from("/app"));
        let cfg = || Some("work".to_string());
        let env = |v: &str| Some(OsString::from(v));
        for (label, env_socket, kind, app_dir, configured, want) in [
            (
                "env wins, release",
                env("/e.sock"),
                Release,
                dir(),
                cfg(),
                path("/e.sock"),
            ),
            (
                "env wins, debug",
                env("/e.sock"),
                Debug,
                dir(),
                cfg(),
                path("/e.sock"),
            ),
            (
                "empty env, debug",
                env(""),
                Debug,
                dir(),
                cfg(),
                path("/app/tmux.sock"),
            ),
            (
                "empty env, release",
                env(""),
                Release,
                dir(),
                cfg(),
                name("work"),
            ),
            (
                "debug uses app dir",
                None,
                Debug,
                dir(),
                cfg(),
                path("/app/tmux.sock"),
            ),
            (
                "debug without app dir",
                None,
                Debug,
                None,
                cfg(),
                name("work"),
            ),
            (
                "release ignores app dir",
                None,
                Release,
                dir(),
                cfg(),
                name("work"),
            ),
            ("release without config", None, Release, dir(), None, None),
            ("debug without anything", None, Debug, None, None, None),
        ] {
            let env_wins = env_socket.as_ref().is_some_and(|v| !v.is_empty());
            let app_dir_wins = kind == Debug && app_dir.is_some();
            let app_dir_calls = std::cell::Cell::new(0);
            let configured_calls = std::cell::Cell::new(0);
            let got = resolve_socket(
                env_socket,
                kind,
                || {
                    app_dir_calls.set(app_dir_calls.get() + 1);
                    app_dir
                },
                || {
                    configured_calls.set(configured_calls.get() + 1);
                    configured
                },
            );
            assert_eq!(got, want, "{label}");
            if env_wins || kind == Release {
                assert_eq!(app_dir_calls.get(), 0, "{label}: app dir not needed");
            }
            if env_wins || app_dir_wins {
                assert_eq!(configured_calls.get(), 0, "{label}: config not needed");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn probe_session_existence_returns_present_when_fresh_cache_has_name() {
        let guard = SessionCacheGuard::capture();
        let name = format!("{P}probe_present_abc12345");
        guard.force_present(&[&name]);
        assert_eq!(probe_session_existence(&name), SessionExistence::Present);
    }

    #[test]
    #[serial_test::serial]
    fn probe_session_existence_returns_absent_when_fresh_cache_lacks_name() {
        let guard = SessionCacheGuard::capture();
        let name = format!("{P}probe_absent_abc12345");
        // Populated map, but not containing `name`: the server answered and
        // confirmed this session is not in its list.
        guard.force_present(&[&format!("{P}some_other_session")]);
        assert_eq!(probe_session_existence(&name), SessionExistence::Absent);
    }

    #[test]
    #[serial_test::serial]
    fn probe_session_existence_returns_unknown_when_server_unreachable() {
        let guard = SessionCacheGuard::capture();
        let name = format!("{P}probe_unknown_abc12345");
        // Simulates `list-sessions` failing unexpectedly (permission denied,
        // malformed socket, or spawn failure): the cache is fresh but has no
        // data. This must resolve straight from the cache, without falling
        // back to a fresh `has-session` subprocess call.
        guard.force_unreachable();
        assert_eq!(probe_session_existence(&name), SessionExistence::Unknown);
    }

    #[test]
    #[serial_test::serial]
    fn cached_session_existence_keeps_stale_snapshot_unknown() {
        let guard = SessionCacheGuard::capture();
        let name = format!("{P}cached_stale_abc12345");
        guard.force_present(&[&name]);
        guard.force_stale();

        assert_eq!(cached_session_existence(&name), SessionExistence::Unknown);
    }
    /// A confirmed missing server is absence; an unreachable one, or several
    /// live candidates, is not confirmed either way; a live derived name is
    /// present even when its title looks like an aux prefix.
    #[test]
    #[serial_test::serial]
    fn resolved_agent_existence_only_confirms_what_tmux_confirmed() {
        use SessionCacheRefresh::{NoServer, Populated, Unknown};
        let guard = SessionCacheGuard::capture();
        // (id, title, live names, or None for an unreachable server, refresh) -> existence
        let cases: [(
            &str,
            &str,
            Option<&[&str]>,
            SessionCacheRefresh,
            SessionExistence,
        ); 4] = [
            (
                "noserverdeadbeef",
                "derived",
                None,
                NoServer,
                SessionExistence::Absent,
            ),
            (
                "noserverdeadbeef",
                "derived",
                None,
                Unknown,
                SessionExistence::Unknown,
            ),
            (
                "ambig123deadbeef",
                "derived",
                Some(&["first_ambig123", "second_ambig123"]),
                Populated,
                SessionExistence::Unknown,
            ),
            (
                "auxshapedeadbeef",
                "term rewriting",
                Some(&[]),
                Populated,
                SessionExistence::Present,
            ),
        ];
        for (id, title, live, refresh, expected) in cases {
            let session = Session::new(id, title).unwrap();
            match live {
                None => guard.force_unreachable(),
                Some([]) => guard.force_present(&[session.name()]),
                Some(titles) => {
                    let names: Vec<String> = titles.iter().map(|t| format!("{P}{t}")).collect();
                    guard.force_present(&names.iter().map(String::as_str).collect::<Vec<_>>());
                }
            }
            assert_eq!(
                resolved_agent_existence(id, &session, refresh),
                expected,
                "{id} {refresh:?}"
            );
        }
    }

    /// A session id long enough that `truncate_id(.., 8)` actually truncates,
    /// so the tests exercise the real `_<id8>` tail.
    const ID: &str = "abc12345deadbeef";
    const ID8: &str = "abc12345";

    #[test]
    fn resolve_agent_session_name_follows_a_single_live_retitle() {
        let agent = |title: &str| format!("{P}{title}_{ID8}");
        let stale = agent("Vikings");
        let others = [
            format!("{TERMINAL_PREFIX}Vikings_{ID8}"),
            format!("{CONTAINER_TERMINAL_PREFIX}Vikings_{ID8}"),
            format!("{TOOL_PREFIX}lazygit_Vikings_{ID8}"),
            // Agent-shaped, but a different session's id.
            format!("{P}Vikings_99999999"),
            // Not ours at all.
            "vim".to_string(),
        ];
        // (derived, live names, expected)
        let cases = [
            // A live derived name is never overridden.
            (
                agent("Refactor_billing"),
                vec![agent("Refactor_billing"), stale.clone()],
                agent("Refactor_billing"),
            ),
            (
                agent("Refactor_billing_mod"),
                vec![stale.clone()],
                stale.clone(),
            ),
            // Other kinds and other ids are not this session's agent pane.
            (agent("Refactor"), others.to_vec(), agent("Refactor")),
            // Two candidates are ambiguous.
            (
                agent("Refactor"),
                vec![stale.clone(), agent("Aztecs")],
                agent("Refactor"),
            ),
            // A title shaped like an aux prefix still resolves, and still wins when live.
            (agent("term_rewriting"), vec![stale.clone()], stale.clone()),
            (
                agent("term_rewriting"),
                vec![stale.clone(), agent("term_rewriting")],
                agent("term_rewriting"),
            ),
        ];
        for (derived, names, expected) in cases {
            assert_eq!(
                resolve_agent_session_name(names.iter().map(String::as_str), ID, &derived),
                expected,
                "{derived} among {names:?}"
            );
        }
    }

    #[test]
    fn resolve_agent_session_name_in_agrees_with_the_scan_on_both_paths() {
        // The poll loops go through the map wrapper for its O(1) hit path; it
        // must not diverge from the scan it short-circuits.
        let meta = |names: &[&str]| -> HashMap<String, PaneMetadata> {
            names
                .iter()
                .map(|n| {
                    (
                        n.to_string(),
                        PaneMetadata {
                            server: None,
                            session_id: "$42".into(),
                            pane_id: "%42".into(),
                            session_kind: None,
                            tool_owner: ToolPaneOwner::Unmarked,
                            pane_dead: false,
                            pane_current_command: None,
                            pane_start_command_is_protected: false,
                            pane_pid: None,
                            first_window: true,
                            pane_title: None,
                            window_activity: None,
                            window_size: None,
                        },
                    )
                })
                .collect()
        };
        let derived = format!("{P}Refactor_{ID8}");
        let stale = format!("{P}Vikings_{ID8}");

        for names in [
            vec![derived.as_str()],
            vec![stale.as_str()],
            vec![derived.as_str(), stale.as_str()],
            vec![],
        ] {
            let map = meta(&names);
            assert_eq!(
                resolve_agent_session_name_in(&map, ID, &derived),
                resolve_agent_session_name(names.iter().copied(), ID, &derived),
                "fast path and scan disagree for {names:?}"
            );
        }
    }

    #[test]
    fn agent_session_belongs_to_matches_by_id_not_title() {
        // The inverse lookup (`aoe session current` and friends): map a live
        // tmux session name back to its row without knowing the title it was
        // created under.
        assert!(agent_session_belongs_to(&format!("{P}Vikings_{ID8}"), ID));
        assert!(agent_session_belongs_to(&format!("{P}Anything_{ID8}"), ID));
        assert!(!agent_session_belongs_to(
            &format!("{TERMINAL_PREFIX}Vikings_{ID8}"),
            ID
        ));
        assert!(!agent_session_belongs_to(
            &format!("{P}Vikings_99999999"),
            ID
        ));
        assert!(!agent_session_belongs_to("vim", ID));
    }

    #[test]
    fn marked_agent_identity_overrides_an_auxiliary_shaped_title() {
        let ambiguous = format!("{TERMINAL_PREFIX}Foo_{ID8}");

        assert!(!agent_session_belongs_to(&ambiguous, ID));
        assert!(agent_session_belongs_to_marked(
            &ambiguous,
            Some(SessionKind::Agent),
            ID
        ));
        assert!(!agent_session_belongs_to_marked(
            &ambiguous,
            Some(SessionKind::Terminal),
            ID
        ));
    }

    fn dead_pane_meta(dead: bool) -> PaneMetadata {
        PaneMetadata {
            server: None,
            session_id: "$42".into(),
            pane_id: "%42".into(),
            session_kind: None,
            tool_owner: ToolPaneOwner::Unmarked,
            pane_dead: dead,
            pane_current_command: None,
            pane_start_command_is_protected: false,
            pane_pid: None,
            first_window: true,
            pane_title: None,
            window_activity: None,
            window_size: None,
        }
    }

    #[test]
    fn snapshot_lookup_matches_the_per_item_probe() {
        let agent = format!("{P}Refactor_{ID8}");
        let snapshot = |pane_dead: Option<bool>| match pane_dead {
            Some(dead) => LiveSessionSnapshot::from_parts(
                Some(vec![agent.clone()]),
                Some(HashMap::from([(agent.clone(), dead_pane_meta(dead))])),
            ),
            None => LiveSessionSnapshot::from_parts(None, None),
        };
        // A dead pane and an unreachable server are both not live.
        for (pane_dead, expected) in [
            (Some(false), Some(agent.as_str())),
            (Some(true), None),
            (None, None),
        ] {
            assert_eq!(
                live_any_kind_name_for_id_in(&snapshot(pane_dead), ID).as_deref(),
                expected,
                "pane_dead = {pane_dead:?}"
            );
        }
    }

    /// The agent pane wins, then the paired terminal, then the container
    /// terminal; tool sub-sessions and other ids never match.
    #[test]
    #[serial_test::serial]
    fn live_any_kind_name_for_id_prefers_agent_then_terminal_then_container() {
        // None of these fake names is a live tmux session, so the internal
        // `is_pane_dead` probe returns false for all of them and the ordering
        // under test is the kind-preference, not liveness.
        let agent = format!("{P}Refactor_{ID8}");
        let terminal = format!("{TERMINAL_PREFIX}Refactor_{ID8}");
        let container = format!("{CONTAINER_TERMINAL_PREFIX}Refactor_{ID8}");
        let others = [
            format!("{TOOL_PREFIX}lazygit_Refactor_{ID8}"),
            format!("{P}Refactor_99999999"),
            format!("{TERMINAL_PREFIX}Refactor_99999999"),
            "vim".to_string(),
        ];
        let cases: [(Vec<&str>, Option<&str>); 4] = [
            (vec![&agent, &terminal, &container], Some(&agent)),
            (vec![&terminal, &container], Some(&terminal)),
            (vec![&container], Some(&container)),
            (others.iter().map(String::as_str).collect(), None),
        ];
        for (names, expected) in cases {
            assert_eq!(
                live_any_kind_name_for_id(unmarked(names.iter().copied()), ID, utils::is_pane_dead)
                    .as_deref(),
                expected,
                "{names:?}"
            );
        }
    }

    /// The poller must not accept a paired terminal or container pane as
    /// evidence of a live agent: seeded with that name it probes a pane that
    /// really is alive and holds a budget slot for an agent that is gone.
    #[test]
    #[serial_test::serial]
    fn live_agent_name_for_id_ignores_terminal_and_container_panes() {
        let agent = format!("{P}Refactor_{ID8}");
        let terminal = format!("{TERMINAL_PREFIX}Refactor_{ID8}");
        let container = format!("{CONTAINER_TERMINAL_PREFIX}Refactor_{ID8}");

        let snapshot = LiveSessionSnapshot::from_parts(
            Some(vec![agent.clone(), terminal.clone(), container.clone()]),
            Some(HashMap::new()),
        );
        assert_eq!(
            live_agent_name_for_id_in(&snapshot, ID).as_deref(),
            Some(agent.as_str()),
        );
        // The case that leaked the slot: agent gone, terminal still up.
        let snapshot = LiveSessionSnapshot::from_parts(
            Some(vec![terminal.clone(), container.clone()]),
            Some(HashMap::new()),
        );
        assert_eq!(
            live_agent_name_for_id_in(&snapshot, ID),
            None,
            "a surviving terminal is not a live agent pane"
        );
        // And the any-kind lookup still answers it, since peer exclusion and
        // the TUI reload legitimately want any live pane for the id.
        assert_eq!(
            live_any_kind_name_for_id(
                unmarked([terminal.as_str(), container.as_str()]),
                ID,
                utils::is_pane_dead
            )
            .as_deref(),
            Some(terminal.as_str()),
        );

        // A title sanitizing under an auxiliary prefix is refused, and stays
        // refused: `aoe_term_Foo_<id>` is simultaneously the agent name for
        // title `term_Foo` and the paired-terminal name for title `Foo`, so
        // accepting it would let a surviving terminal pass as the agent.
        let shadowed = format!("{TERMINAL_PREFIX}rewriting_{ID8}");
        let snapshot =
            LiveSessionSnapshot::from_parts(Some(vec![shadowed.clone()]), Some(HashMap::new()));
        assert_eq!(live_agent_name_for_id_in(&snapshot, ID), None);
    }

    /// The scan is where a marker becomes usable at all: a wrong split
    /// silently unmarks every session and puts the whole fleet back on the
    /// ambiguous name-shape guess.
    #[test]
    fn session_scan_reads_the_kind_field_and_tolerates_its_absence() {
        let parsed = parse_session_scan(
            "aoe_Vikings_abcd1234|1789065184|agent\n\
             aoe_term_Vikings_abcd1234|1789065184|term\n\
             unmarked_session|1789065184|\n\
             short_line|1789065184\n\
             aoe_Weird_abcd1234|1789065184|from-a-newer-build\n\
             garbage-with-no-separator",
        );

        assert_eq!(
            parsed.get("aoe_Vikings_abcd1234").unwrap().kind,
            Some(SessionKind::Agent)
        );
        assert_eq!(
            parsed.get("aoe_term_Vikings_abcd1234").unwrap().kind,
            Some(SessionKind::Terminal)
        );
        assert_eq!(
            parsed.get("unmarked_session").unwrap().activity,
            1789065184,
            "an empty kind field still carries the session and its activity"
        );
        assert_eq!(parsed.get("unmarked_session").unwrap().kind, None);
        assert_eq!(parsed.get("short_line").unwrap().kind, None);
        assert_eq!(
            parsed.get("aoe_Weird_abcd1234").unwrap().kind,
            None,
            "a marker this build does not know is not evidence of a kind"
        );
        assert!(!parsed.contains_key("garbage-with-no-separator"));
    }

    /// `#{@aoe_kind}` falls through to the server, global-window and
    /// global-session options, so a user who sets one would otherwise have
    /// every unmarked session on their server claim that kind, which is how a
    /// paired terminal would pass as an agent pane again. The scan prints
    /// those scopes first so they can be subtracted.
    #[test]
    fn an_inherited_kind_option_marks_nothing() {
        let agent = format!("{P}Vikings{ID8}");
        let terminal = format!("{TERMINAL_PREFIX}Vikings{ID8}");
        let scan = format!(
            "agent\n\
             {agent}|1789065184|agent\n\
             {terminal}|1789065184|agent\n\
             {terminal}_t1|1789065184|term"
        );

        let parsed = parse_session_scan(&scan);
        assert_eq!(
            parsed.get(&terminal).unwrap().kind,
            None,
            "a value the global could have produced is not a mark"
        );
        assert_eq!(
            parsed.get(&agent).unwrap().kind,
            None,
            "including on a session that really is an agent: unmarked falls \
             back to the name shape, which is right for it"
        );
        assert_eq!(
            parsed.get(&format!("{terminal}_t1")).unwrap().kind,
            Some(SessionKind::Terminal),
            "a value the global cannot explain is still a mark"
        );

        // Without a global line every mark stands.
        let parsed = parse_session_scan(&format!("{terminal}|1789065184|agent"));
        assert_eq!(
            parsed.get(&terminal).unwrap().kind,
            Some(SessionKind::Agent)
        );

        // `#{@aoe_kind}` inherits from the server and global-window scopes as
        // well, so the scan reads back one line per scope and every value has
        // to be subtracted, not just the first.
        let parsed = parse_session_scan(&format!(
            "term\n\
             agent\n\
             {agent}|1789065184|agent\n\
             {terminal}|1789065184|term\n\
             {terminal}_t1|1789065184|tool"
        ));
        assert_eq!(parsed.get(&agent).unwrap().kind, None);
        assert_eq!(parsed.get(&terminal).unwrap().kind, None);
        assert_eq!(
            parsed.get(&format!("{terminal}_t1")).unwrap().kind,
            Some(SessionKind::Tool),
            "a value no scope could have produced is still a mark"
        );

        // A separator inside one scope's value must not end the scope block:
        // the scopes are printed in a fixed order, so a `|` in the first one
        // would otherwise leave the rest unsubtracted and hand this terminal
        // the agent kind.
        let parsed = parse_session_scan(&format!(
            "a|b\n\
             agent\n\
             {terminal}|1789065184|agent"
        ));
        assert_eq!(
            parsed.get(&terminal).unwrap().kind,
            None,
            "a later scope is still subtracted when an earlier one holds a separator"
        );
        assert!(!parsed.contains_key("a"), "a scope value is not a session");
    }

    #[test]
    #[serial_test::serial]
    fn live_agent_lookup_rejects_multiple_live_matches() {
        let first = format!("{P}first_{ID8}");
        let second = format!("{TERMINAL_PREFIX}second_{ID8}");
        let names = vec![
            (first.clone(), Some(SessionKind::Agent)),
            (second.clone(), Some(SessionKind::Agent)),
        ];
        let snapshot =
            LiveSessionSnapshot::from_marked_parts(Some(names.clone()), Some(HashMap::new()));
        assert_eq!(live_agent_name_for_id_in(&snapshot, ID), None);
        assert_eq!(
            live_agent_name_for_id(
                names
                    .iter()
                    .map(|(name, kind)| (name.as_str(), kind.map(SessionKind::as_marker))),
                ID,
                |name| name == second,
            ),
            Some(first),
            "a dead duplicate must not disqualify the only live agent",
        );
    }

    /// The kind marker is what name shape cannot say, in both directions: an
    /// agent whose title sanitizes into a terminal's shape is still the agent
    /// pane (#3888), and a paired terminal is never one however its name
    /// reads (#3880).
    #[test]
    #[serial_test::serial]
    fn live_agent_lookup_follows_the_marker_over_the_name_shape() {
        // `aoe_term_rewriting_<id8>`: the agent name for title `term
        // rewriting`, and the paired-terminal name for title `rewriting`.
        let ambiguous = format!("{TERMINAL_PREFIX}rewriting_{ID8}");

        let as_agent = LiveSessionSnapshot::from_marked_parts(
            Some(vec![(ambiguous.clone(), Some(SessionKind::Agent))]),
            Some(HashMap::new()),
        );
        assert_eq!(
            live_agent_name_for_id_in(&as_agent, ID).as_deref(),
            Some(ambiguous.as_str()),
            "a marked agent is the row's agent pane whatever its title sanitized to"
        );

        let as_terminal = LiveSessionSnapshot::from_marked_parts(
            Some(vec![(ambiguous.clone(), Some(SessionKind::Terminal))]),
            Some(HashMap::new()),
        );
        assert_eq!(
            live_agent_name_for_id_in(&as_terminal, ID),
            None,
            "a marked terminal never passes as the agent pane"
        );

        let unmarked_snapshot =
            LiveSessionSnapshot::from_parts(Some(vec![ambiguous.clone()]), Some(HashMap::new()));
        assert_eq!(
            live_agent_name_for_id_in(&unmarked_snapshot, ID),
            None,
            "a session created before the marker keeps the old, ambiguous guess"
        );

        // The any-kind lookup buckets by the same classifier, so the marked
        // agent is preferred over a terminal rather than mistaken for one.
        let terminal = format!("{TERMINAL_PREFIX}other_{ID8}");
        assert_eq!(
            live_any_kind_name_for_id(
                [
                    (terminal.as_str(), Some("term")),
                    (ambiguous.as_str(), Some("agent")),
                ],
                ID,
                |_| false
            )
            .as_deref(),
            Some(ambiguous.as_str()),
        );
    }

    /// The collision a smart rename creates: a row titled `Foo` gets the
    /// paired terminal `aoe_term_Foo_<id8>`, is retitled to `term Foo`, and
    /// that terminal now holds the agent's derived name. Adopting it would
    /// point every lifecycle operation, and the session-id poller, at the
    /// wrong pane.
    #[test]
    fn a_session_marked_another_kind_is_not_the_live_derived_name() {
        let derived = format!("{TERMINAL_PREFIX}Foo_{ID8}");
        let agent = format!("{P}Foo_{ID8}");

        assert_eq!(
            resolve_session_name(
                [
                    (derived.as_str(), Some("term")),
                    (agent.as_str(), Some("agent")),
                ],
                &derived,
                &NameShape::agent(&id_suffix(ID))
            ),
            agent,
            "the marked agent wins over a terminal wearing the derived name"
        );
        assert_eq!(
            resolve_agent_session_name([derived.as_str(), agent.as_str()], ID, &derived),
            derived,
            "unmarked keeps the pre-marker answer: a live derived name wins"
        );
    }

    #[test]
    #[serial_test::serial]
    fn session_new_resolves_onto_a_retitled_sessions_live_name() {
        // End to end through the constructor every lifecycle op goes through
        // (`Instance::tmux_session`): with only the pre-rename session live,
        // `Session::new` under the NEW title must target it, so trash/archive
        // stop the running agent and `create` adopts it instead of spawning a
        // second one.
        let guard = SessionCacheGuard::capture();
        let stale = Session::generate_name(ID, "Vikings");
        let derived = Session::generate_name(ID, "Refactor billing module");
        for (live, expected) in [(vec![stale.as_str()], &stale), (vec![], &derived)] {
            guard.force_present(&live);
            let session = Session::new(ID, "Refactor billing module").expect("session");
            assert_eq!(session.name(), expected, "{live:?}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn live_agent_session_name_answers_from_an_unreachable_snapshot_without_refreshing() {
        // No tmux server (the common state for a user who has not opened a
        // session yet) is an answer, not a stale snapshot: resolution must
        // return the derived name straight from the cache rather than spawn a
        // doomed `list-sessions` on every call from a render loop.
        let guard = SessionCacheGuard::capture();
        guard.force_unreachable();
        let derived = format!("{P}Vikings_{ID8}");
        assert_eq!(live_agent_session_name(ID, &derived), derived);
        assert_eq!(
            session_name_from_cache(&derived, &NameShape::agent(&id_suffix(ID))),
            Some(derived),
            "the snapshot must satisfy the lookup, so no refresh is attempted"
        );
    }

    #[test]
    fn is_aoe_session_matches_every_kind_and_rejects_foreign() {
        assert!(is_aoe_session(&format!("{P}my_proj_abc12345")));
        assert!(is_aoe_session(&format!("{TERMINAL_PREFIX}x")));
        assert!(is_aoe_session(&format!("{CONTAINER_TERMINAL_PREFIX}x")));
        assert!(is_aoe_session(&format!("{TOOL_PREFIX}x")));
        assert!(!is_aoe_session("vim"));
        assert!(!is_aoe_session("my_aoe_session"));
    }

    #[test]
    #[serial_test::serial]
    fn session_exists_trusts_a_cache_hit_without_tmux() {
        // A cached hit proves recent existence; session_exists must return
        // true from the fast path without a live query.
        //
        // Serial + guard: this writes the process-global SESSION_CACHE, and
        // running it in parallel with the serial probe_session_existence
        // tests turns their carefully-forced cache states into flakes (a
        // mid-test injection makes an "unreachable" cache look populated).
        let _guard = SessionCacheGuard::capture();
        let name = format!("{P}exists_probe_cache_hit");
        test_inject_session_into_cache(&name);
        assert!(session_exists(&name));
    }

    #[test]
    #[serial_test::serial]
    fn session_exists_does_not_accept_a_sibling_name_prefix() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let guard = SessionCacheGuard::capture();
        let primary = test_helpers::TmuxTestSession::new(&format!("{TERMINAL_PREFIX}exact_probe"));
        let sibling = test_helpers::TmuxTestSession::from_name(format!("{}_t1", primary.name()));
        let created = tmux_command()
            .args(["new-session", "-d", "-s", sibling.name(), "sleep 60"])
            .output()
            .expect("tmux new-session");
        assert!(created.status.success());
        guard.force_present(&[]);
        assert!(session_exists(sibling.name()));
        assert!(
            !session_exists(primary.name()),
            "an extra tab does not establish primary-terminal existence"
        );
        assert!(
            !Session::from_name(primary.name()).exists_with_deadline(&TmuxCommandDeadline::new())
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_forced_cache_snapshot_survives_a_concurrent_refresh() {
        // See `forced_session_cache_active`: a refresh a parallel test
        // started must not land inside a guarded window.
        let guard = SessionCacheGuard::capture();
        let name = format!("{P}forced_snapshot_survives_refresh");
        guard.force_present(&[name.as_str()]);

        refresh_session_cache();

        assert_eq!(
            probe_session_existence(&name),
            SessionExistence::Present,
            "a live SessionCacheGuard must own the snapshot"
        );
    }

    /// tmux can accept a client while it exits and then drop it, so a session started right after
    /// the last one was killed failed (#7773).
    #[test]
    #[serial_test::serial]
    fn a_kill_and_a_listing_wait_for_an_exiting_server() {
        use std::os::unix::fs::PermissionsExt;
        let home = crate::session::test_support::isolate_app_dir();
        let drops = home.path().join("drops");
        let drop_clients = || std::fs::write(&drops, "3").unwrap();
        // After a kill, the server drops three clients and is gone.
        let tmux = home.path().join("tmux");
        let script = r#"#!/bin/sh
drops=$(cat "${0%/*}/drops")
case "$*" in
*kill-session*) echo 3 >"${0%/*}/drops"; exit ;;
esac
if [ "$drops" -gt 0 ]; then
    echo $((drops - 1)) >"${0%/*}/drops"
    echo "server exited unexpectedly" >&2
    exit 1
fi
case "$*" in
*new-session*) exit ;;
esac
echo "no server running on /s" >&2
exit 1
"#;
        std::fs::write(&tmux, script).unwrap();
        std::fs::set_permissions(&tmux, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _path = crate::session::test_support::path_prepended(home.path());

        drop_clients();
        utils::kill_session_if_present("last").unwrap();
        let started = run_new_session(tmux_command().arg("new-session")).unwrap();
        assert!(started.status.success(), "{started:?}");

        drop_clients();
        assert_eq!(refresh_session_cache(), SessionCacheRefresh::NoServer);
    }

    #[test]
    fn tmux_no_server_running_matches_only_a_missing_server() {
        let cases: [(&[u8], bool); 11] = [
            (b"no server running on /tmp/tmux-501/default\n", true),
            (b"no server running on /path.sock", true),
            (b"error connecting to /path.sock (No such file or directory)", true),
            (
                b"error connecting to /tmp/No such file or directory.sock (No such file or directory)",
                true,
            ),
            (b"can't find session: aoe_foo", false),
            (b"usage: list-sessions", false),
            (b"", false),
            (b"error connecting to /path.sock (Permission denied)", false),
            (b"error connecting to /path.sock (Socket operation on non-socket)", false),
            (
                b"error connecting to /tmp/No such file or directory.sock (Permission denied)",
                false,
            ),
            (
                b"error connecting to /tmp/no server running.sock (Permission denied)",
                false,
            ),
        ];
        for (stderr, expected) in cases {
            assert_eq!(
                tmux_no_server_running(stderr),
                expected,
                "{:?}",
                String::from_utf8_lossy(stderr)
            );
        }
    }

    #[test]
    fn a_session_is_busy_when_shown_or_with_a_terminal_beside_its_agent() {
        let now_ms = 100_000;
        let cases: [(&str, &str, &[&str], bool); 8] = [
            ("agent alone", P, &["0||agent|0"], false),
            ("attached", P, &["1||agent|0"], true),
            ("live view", P, &["0|99000|agent|0"], true),
            ("ended view", P, &["0|1000|agent|0"], false),
            ("second pane", P, &["0||agent|0", "0||agent|0"], true),
            ("side terminal", TERMINAL_PREFIX, &["0||term|0"], true),
            ("dead pane", TERMINAL_PREFIX, &["0||term|1"], false),
            (
                "container terminal",
                CONTAINER_TERMINAL_PREFIX,
                &["0||agent|0"],
                true,
            ),
        ];
        for (what, prefix, panes, busy) in cases {
            let name = format!("{prefix}proj_abc12345");
            let output: String = panes.iter().map(|p| format!("{name}|{p}\n")).collect();
            let found = parse_busy_sessions(&output, now_ms);
            assert_eq!(found.contains(&name), busy, "{what}");
        }
    }

    #[test]
    fn test_parse_pane_metadata_basic() {
        let output = format!("{P}my_proj_abc12345|$42|%42||0|0|0|190|52|claude|claude|4242\n");
        let map = parse_pane_metadata(&output);
        assert_eq!(map.len(), 1);
        let meta = map.get(&format!("{P}my_proj_abc12345")).unwrap();
        assert!(!meta.pane_dead);
        assert_eq!(meta.pane_current_command.as_deref(), Some("claude"));
        assert!(!meta.pane_start_command_is_protected);
        assert_eq!(meta.pane_pid, Some(4242));
        assert_eq!(meta.session_id, "$42");
        assert_eq!(meta.pane_id, "%42");
        assert_eq!(meta.session_kind, None);
        assert_eq!(meta.window_size, Some((190, 52)));
    }

    #[test]
    fn test_parse_pane_metadata_reads_the_tail_fields() {
        let output = format!(
            "{P}proj_abc12345|$42|%42||0|0|0|190|52|claude|claude|4242{TAIL_SEP}1770000000{TAIL_SEP}{TAIL_SEP}✶ Working\n"
        );
        let meta = parse_pane_metadata(&output)
            .remove(&format!("{P}proj_abc12345"))
            .unwrap();
        assert_eq!(meta.window_activity, Some(1770000000));
        assert_eq!(meta.pane_title.as_deref(), Some("✶ Working"));

        // tmux 3.4 renders the control separators as unescaped octal tokens.
        // A doubled backslash belongs to the title and must not split it.
        let escaped_output = format!(
            "{P}proj_escaped_abc12345|$42|%42||0|0|0|190|52|claude|claude literal{}{ESCAPED_TAIL_SEP}|4242{ESCAPED_TAIL_SEP}1770000001{ESCAPED_TAIL_SEP}{ESCAPED_TAIL_SEP}literal{}{ESCAPED_TAIL_SEP}title{}",
            char::from(92),
            char::from(92),
            char::from(10)
        );
        let escaped_meta = parse_pane_metadata(&escaped_output)
            .remove(&format!("{P}proj_escaped_abc12345"))
            .unwrap();
        assert_eq!(escaped_meta.pane_pid, Some(4242));
        assert_eq!(escaped_meta.window_activity, Some(1770000001));
        assert_eq!(
            escaped_meta.pane_title,
            Some(format!("literal{}{ESCAPED_TAIL_SEP}title", char::from(92)))
        );

        let odd = format!(
            "{P}proj_def67890|$42|%42||0|0|0|||claude|claude|4242{TAIL_SEP}{TAIL_SEP}{TAIL_SEP}\n"
        );
        let meta = parse_pane_metadata(&odd)
            .remove(&format!("{P}proj_def67890"))
            .unwrap();
        assert_eq!(meta.window_activity, None);
        assert_eq!(meta.window_size, None);
        let id = "abc12345full";
        let name = ToolSession::generate_name(id, "T", "git|log");
        let owner = serde_json::to_string(&(id, "git|log")).unwrap();
        for separator in ["\x1f", ESCAPED_TAIL_SEP] {
            let output = format!("{name}|$42|%42|tool|0|0|0|80|24|sh|sh|4242{separator}1770000000{separator}{owner}{separator}title\n");
            let panes = parse_pane_metadata(&output);
            assert_eq!(
                ToolSession::from_snapshot(id, "renamed", "git|log", &panes)
                    .unwrap()
                    .session_name(),
                name
            );
            assert!(ToolSession::from_snapshot(id, "T", "git_log", &panes).is_err());
        }
    }
    #[test]
    fn test_parse_pane_metadata_protected_wrapper_shell_is_not_stale() {
        let output = format!(
            "{P}protected_abc12345|$42|%42||0|0|0|190|52|sh|/bin/sh -c 'prepare | . /tmp/aoe-pane-env-123 | exec claude'|4242\n\
             {P}interactive_def67890|$42|%42||0|0|0|190|52|sh|sh|4242\n"
        );
        let map = parse_pane_metadata(&output);

        let cases = [
            (format!("{P}protected_abc12345"), false),
            (format!("{P}interactive_def67890"), true),
        ];
        for (name, expected_shell_stale) in cases {
            let meta = map.get(&name).unwrap();
            assert_eq!(
                utils::is_pane_running_shell_command(
                    meta.pane_current_command.as_deref().unwrap(),
                    meta.pane_start_command_is_protected,
                ),
                expected_shell_stale,
                "{name}"
            );
        }
    }

    #[test]
    fn test_parse_pane_metadata_dead_pane() {
        let output = format!("{P}proj_abc12345|$42|%42||0|0|1|190|52|bash|bash|4242\n");
        let map = parse_pane_metadata(&output);
        let meta = map.get(&format!("{P}proj_abc12345")).unwrap();
        assert!(meta.pane_dead);
    }

    #[test]
    fn test_parse_pane_metadata_filters_non_aoe_sessions() {
        let output = format!(
            "user_session|$42|%42||0|0|0|190|52|bash|bash|4242\n{P}proj_abc12345|$42|%42||0|0|0|190|52|claude|claude|4242\nmy_tmux|$42|%42||0|0|0|190|52|vim|vim|4242\n"
        );
        let map = parse_pane_metadata(&output);
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(&format!("{P}proj_abc12345")));
    }

    #[test]
    fn test_parse_pane_metadata_filters_non_zero_panes() {
        let output = format!(
            "{P}proj_abc12345|$42|%42||0|0|0|190|52|claude|claude|4242\n{P}proj_abc12345|$42|%42||1|0|0|190|52|bash|bash|4242\n"
        );
        let map = parse_pane_metadata(&output);
        assert_eq!(map.len(), 1);
        let meta = map.get(&format!("{P}proj_abc12345")).unwrap();
        assert_eq!(meta.pane_current_command.as_deref(), Some("claude"));
    }

    #[test]
    fn test_parse_pane_metadata_first_window_wins() {
        // Two windows both have pane 0, first window's data should be kept
        let output = format!(
            "{P}proj_abc12345|$42|%42||0|0|0|190|52|claude|claude|4242\n{P}proj_abc12345|$42|%42||0|0|1|190|52|bash|bash|4242\n"
        );
        let map = parse_pane_metadata(&output);
        assert_eq!(map.len(), 1);
        let meta = map.get(&format!("{P}proj_abc12345")).unwrap();
        assert!(!meta.pane_dead);
        assert_eq!(meta.pane_current_command.as_deref(), Some("claude"));
    }

    #[test]
    fn test_parse_pane_metadata_empty_output() {
        assert!(parse_pane_metadata("").is_empty());
    }

    #[test]
    fn parse_marks_whether_pane_zero_is_in_the_first_window() {
        let row = |name: &str, window: u32, pane: u32| {
            format!("{P}{name}|$42|%{window}{pane}||{pane}|{window}|0|190|52|sh|sh|4242\n")
        };
        let output = [
            row("first_abc12345", 1, 0),
            row("first_abc12345", 2, 0),
            row("later_def67890", 1, 1),
            row("later_def67890", 2, 0),
        ]
        .concat();
        let map = parse_pane_metadata(&output);
        assert!(map[&format!("{P}first_abc12345")].first_window);
        assert!(!map[&format!("{P}later_def67890")].first_window);
    }

    #[test]
    fn test_parse_pane_metadata_malformed_lines() {
        let output = format!(
            "too|few|fields\n{P}proj_abc12345|$42|%42||0|0|0|190|52|claude|claude|4242\n\n"
        );
        let map = parse_pane_metadata(&output);
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn test_parse_pane_metadata_empty_command() {
        let output = format!("{P}proj_abc12345|$42|%42||0|0|0|190|52||sh|4242\n");
        let map = parse_pane_metadata(&output);
        let meta = map.get(&format!("{P}proj_abc12345")).unwrap();
        assert!(meta.pane_current_command.is_none());
    }

    #[test]
    fn test_parse_pane_metadata_drops_zero_and_out_of_range_pane_pid() {
        let valid_max = i32::MAX as u32;
        let overflow = valid_max + 1;
        let output = format!(
            "{P}empty_abc12345|$42|%42||0|0|0|190|52|claude|claude|0\n\
             {P}overflow_def67890|$43|%43||0|0|0|190|52|claude|claude|{overflow}\n\
             {P}max_ghi11111|$44|%44||0|0|0|190|52|claude|claude|{valid_max}\n"
        );
        let map = parse_pane_metadata(&output);

        let empty = map.get(&format!("{P}empty_abc12345")).unwrap();
        assert_eq!(empty.pane_pid, None);
        assert_eq!(empty.session_id, "$42");
        assert_eq!(empty.pane_id, "%42");
        assert_eq!(empty.pane_current_command.as_deref(), Some("claude"));
        assert_eq!(empty.window_size, Some((190, 52)));

        assert_eq!(
            map.get(&format!("{P}overflow_def67890")).unwrap().pane_pid,
            None
        );
        assert_eq!(
            map.get(&format!("{P}max_ghi11111")).unwrap().pane_pid,
            Some(valid_max)
        );
    }

    #[test]
    fn test_parse_pane_metadata_multiple_sessions() {
        let output = format!(
            "{P}proj_a_abc12345|$42|%42||0|0|0|190|52|claude|claude|4242\n{P}proj_b_def67890|$42|%42||0|0|0|190|52|opencode|opencode|4242\n{P}proj_c_ghi11111|$42|%42||0|0|1|190|52|bash|bash|4242\n"
        );
        let map = parse_pane_metadata(&output);
        assert_eq!(map.len(), 3);
        assert_eq!(
            map.get(&format!("{P}proj_a_abc12345"))
                .unwrap()
                .pane_current_command
                .as_deref(),
            Some("claude")
        );
        assert_eq!(
            map.get(&format!("{P}proj_b_def67890"))
                .unwrap()
                .pane_current_command
                .as_deref(),
            Some("opencode")
        );
        assert!(map.get(&format!("{P}proj_c_ghi11111")).unwrap().pane_dead);
    }

    fn tmux_available() -> bool {
        tmux_command()
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    #[test]
    #[serial_test::serial]
    fn a_failed_pane_snapshot_is_an_answer_so_rows_do_not_re_fork() {
        // `refresh_pane_meta_cache` stamps `time` even when `batch_pane_metadata`
        // fails, and `pane_dead_from_cache` gates on `time` alone. That pairing is
        // what bounds a tmux outage to one fork per poller cycle (CACHE_TTL / 2)
        // instead of one per row per frame: if a fresh-but-empty snapshot
        // resolved to `None`, every Tool row would drive another doomed refresh,
        // which is the per-row fork this whole change removes.
        let guard = PaneMetaCacheGuard::capture();
        guard.force_failed_refresh();

        assert_eq!(
            pane_dead_from_cache("aoe_tool_absent_00000000"),
            Some(false),
            "a fresh snapshot with no data must answer \"can't tell, not dead\", \
             not report itself stale"
        );
        assert!(
            !pane_dead_for_display("aoe_tool_absent_00000000"),
            "and the display helper must not claim a pane it cannot see is dead"
        );
    }

    #[test]
    #[serial_test::serial]
    fn display_lookups_keep_last_good_snapshot_until_authoritative_absence() {
        let guard = SessionCacheGuard::capture();
        let derived = format!("{P}Current_{ID8}");
        let last_good = format!("{P}Previous_{ID8}");
        let suffix = id_suffix(ID);
        let shape = NameShape::agent(&suffix);

        guard.force_present(&[last_good.as_str()]);
        guard.force_stale();
        assert!(session_exists_for_display(&last_good));
        assert_eq!(session_name_for_display(&derived, &shape), last_good);
        let unknown_refresh_id = SESSION_CACHE.read().expect("session cache").refresh_id + 1;
        assert_eq!(
            publish_session_cache(
                unknown_refresh_id,
                None,
                SessionCacheRefresh::Unknown,
                false,
            ),
            SessionCacheRefresh::Unknown,
        );
        assert_eq!(
            session_existence_from_cache(&last_good),
            Some(SessionExistence::Unknown),
        );
        assert_eq!(session_exists_from_cache(&last_good), None);
        assert_eq!(
            session_name_from_cache(&derived, &shape),
            Some(derived.clone())
        );
        assert!(session_exists_for_display(&last_good));
        assert_eq!(session_name_for_display(&derived, &shape), last_good);

        guard.force_present(&[]);
        assert!(!session_exists_for_display(&last_good));
        assert_eq!(session_name_for_display(&derived, &shape), derived);

        guard.force_present(&[last_good.as_str()]);
        let no_server_refresh_id = SESSION_CACHE.read().expect("session cache").refresh_id + 1;
        publish_session_cache(
            no_server_refresh_id,
            None,
            SessionCacheRefresh::NoServer,
            false,
        );
        assert!(!session_exists_for_display(&last_good));
        assert_eq!(session_name_for_display(&derived, &shape), derived);
    }

    #[test]
    #[serial_test::serial]
    fn display_liveness_answers_from_the_snapshot_instead_of_probing_per_name() {
        // The render path's contract: `session_exists_for_display` reads the
        // shared snapshot, where `session_exists` falls through to a live
        // `has-session` on a miss. Only a snapshot that DISAGREES with tmux
        // separates them, so force one that says "server reachable, zero
        // sessions" while a real pane is live. Getting this wrong costs one
        // fork per row per frame (~1.7ms each), which is what stalled the
        // Terminal-view list at ~19fps.
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let guard = SessionCacheGuard::capture();
        let session = test_helpers::TmuxTestSession::new(&format!("{SESSION_PREFIX}display_probe"));
        let created = tmux_command()
            .args(["new-session", "-d", "-s", session.name(), "sleep 60"])
            .output()
            .expect("tmux new-session");
        assert!(created.status.success());

        guard.force_present(&[]);
        assert!(
            !session_exists_for_display(session.name()),
            "display path must answer from the snapshot, not probe tmux"
        );
        assert!(
            session_exists(session.name()),
            "the probing path must see the live pane the snapshot missed; \
             without this the test would pass on a broken snapshot too"
        );

        // And a snapshot that lists the session resolves live without tmux
        // being consulted at all.
        guard.force_present(&[session.name()]);
        assert!(session_exists_for_display(session.name()));
    }

    #[test]
    #[serial_test::serial]
    fn rekey_session_adopts_peer_renamed_pane() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let start_name = Session::generate_name(ID, "Fix login bug");
        let peer_name = Session::generate_name(ID, "Peer rename");
        let final_name = Session::generate_name(ID, "Final rename");
        let start_guard = TmuxTestSession::from_name(start_name.clone());
        let peer_guard = TmuxTestSession::from_name(peer_name.clone());
        let final_guard = TmuxTestSession::from_name(final_name.clone());
        let created = tmux_command()
            .args(["new-session", "-d", "-s", start_guard.name(), "sleep 60"])
            .output()
            .expect("tmux new-session");
        assert!(created.status.success());
        refresh_session_cache();

        // A sibling process renames the live pane without refreshing this
        // process's cache. `rekey_session` must scan first, adopt the
        // id-matching peer name, and move that same pane to the destination.
        let peer_rename = tmux_command()
            .args(["rename-session", "-t", &start_name, &peer_name])
            .output()
            .expect("peer tmux rename");
        assert!(peer_rename.status.success());
        assert!(rekey_session(ID, "Fix login bug", "Final rename").unwrap());
        assert!(Session::from_name(&final_name).exists());
        drop((start_guard, peer_guard, final_guard));
    }

    #[test]
    #[serial_test::serial]
    fn rekey_session_refreshes_the_status_bar_title() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        let start_name = Session::generate_name(ID, "Britons");
        let final_name = Session::generate_name(ID, "Fix detach hint");
        let start_guard = TmuxTestSession::from_name(start_name.clone());
        let final_guard = TmuxTestSession::from_name(final_name.clone());
        let created = tmux_command()
            .args(["new-session", "-d", "-s", start_guard.name(), "sleep 60"])
            .output()
            .expect("tmux new-session");
        assert!(created.status.success());
        // Seed the option the way `apply_status_bar` does at session start.
        let seeded = tmux_command()
            .args(["set-option", "-t", &start_name, "@aoe_title", "Britons"])
            .output()
            .expect("tmux set-option @aoe_title");
        assert!(seeded.status.success());
        refresh_session_cache();

        assert!(rekey_session(ID, "Britons", "Fix detach hint").unwrap());

        // `status-right` renders `#{@aoe_title}`, so a stale value keeps the
        // pre-rename title on the bar until the session is restarted.
        let shown = tmux_command()
            .args(["show-options", "-t", &final_name, "-v", "@aoe_title"])
            .output()
            .expect("tmux show-options @aoe_title");
        assert_eq!(
            String::from_utf8_lossy(&shown.stdout).trim(),
            "Fix detach hint"
        );
        drop((start_guard, final_guard));
    }

    #[test]
    #[serial_test::serial]
    fn rekey_session_reports_false_for_vanished_pane() {
        if !tmux_available() {
            crate::test_require::skip_or_fail("tmux not available");
            return;
        }
        // Keep the isolated tmux server alive after the target is killed, so
        // the assertion distinguishes an absent session from a vanished server.
        let dummy_guard = TmuxTestSession::new("aoe_test_rekey_dummy");
        let dummy_created = tmux_command()
            .args(["new-session", "-d", "-s", dummy_guard.name(), "sleep 60"])
            .output()
            .expect("dummy tmux new-session");
        assert!(dummy_created.status.success());
        let name = Session::generate_name(ID, "Final rename");
        let guard = TmuxTestSession::from_name(name.clone());
        let created = tmux_command()
            .args(["new-session", "-d", "-s", guard.name(), "sleep 60"])
            .output()
            .expect("tmux new-session");
        assert!(created.status.success());
        // Populate a positive cache entry, then remove the target without
        // refreshing it. The authoritative refresh inside `rekey_session` must
        // classify the vanished pane as `Ok(false)`, keeping API/TUI callers
        // from showing a warning.
        refresh_session_cache();
        let killed = tmux_command()
            .args(["kill-session", "-t", &name])
            .output()
            .expect("tmux kill-session");
        assert!(killed.status.success());
        assert!(!rekey_session(ID, "Final rename", "No live pane").unwrap());
        drop((guard, dummy_guard));
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn login_shell_probe_batches_agents_and_continues_after_a_miss() {
        if run_probe_test_in_subprocess() {
            return;
        }
        // Scaled timeouts: the login shell outlives the per-agent timeout but not its own.
        PROBE_TIMEOUT_DIVISOR.set(5).unwrap();
        let home = tempfile::tempdir().unwrap();
        let _env = probe_environment(home.path());
        let log = shell_words::quote(home.path().join("probes").to_str().unwrap()).into_owned();
        std::fs::write(
            home.path().join("bin/login-shell"),
            format!(
                "#!/bin/sh\nprintf 'login\n' >> {log}\n/bin/sleep 1.2\nexec /bin/sh -c \"$2\"\n"
            ),
        )
        .unwrap();
        let found = login_shell_probe(
            &[
                crate::agents::get_agent("vibe").unwrap(),
                crate::agents::get_agent("claude").unwrap(),
            ],
            None,
        );
        assert_eq!(found, HashSet::from(["claude".to_owned()]));
        assert_eq!(
            std::fs::read_to_string(home.path().join("probes")).unwrap(),
            "login\nversion\nwhich:claude\n"
        );
    }

    #[test]
    fn parse_login_shell_probe_extracts_markers_amid_login_noise() {
        let stdout = "\
Welcome to zsh!\n\
nvm is lazily loading node v22.1.0...\n\
AOE_AGENT_OK kimi\n\
some other banner AOE_AGENT_OK not-a-marker-line\n\
  AOE_AGENT_OK omp  \n\
AOE_AGENT_OK\n";
        let found = parse_login_shell_probe(stdout);
        assert_eq!(
            found,
            ["kimi", "omp"].iter().map(|s| s.to_string()).collect(),
            "markers parse through profile noise; mid-line and empty markers are ignored"
        );
    }
}
