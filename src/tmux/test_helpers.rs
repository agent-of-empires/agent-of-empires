//! Test-only tmux session guard and pane helpers.

use std::sync::atomic::{AtomicU64, Ordering};

pub struct TmuxTestSession {
    name: String,
}

impl TmuxTestSession {
    pub fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        Self {
            name: format!("{}_{}_{}", prefix, std::process::id(), n),
        }
    }

    pub fn from_name(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for TmuxTestSession {
    fn drop(&mut self) {
        _ = crate::tmux::run_tmux_command_with_timeout(crate::tmux::tmux_command().args([
            "kill-session",
            "-t",
            &self.name,
        ]));
        // Never panics: the test may already be unwinding.
        _ = wait_for_settled_server();
    }
}

/// Waits until this process's tmux server is running or gone, not exiting, so a following
/// `new-session` can't reach a server that is exiting after its last session was killed: tmux can
/// accept that connection and then drop it ("server exited unexpectedly"). Dropping a
/// [`TmuxTestSession`] waits too; call this after ending a session any other way.
pub fn settle_server() {
    wait_for_settled_server().unwrap_or_else(|error| panic!("tmux server never settled: {error}"));
}

fn wait_for_settled_server() -> Result<(), String> {
    crate::tmux::wait_for_settled_server(std::time::Duration::from_secs(5))
}

/// The server's answer to `list-sessions`, for a failure's diagnostics. Bounded like any tmux
/// command, since a panic that unwinds into it would otherwise wait on a stuck server.
pub fn server_state() -> String {
    match crate::tmux::run_tmux_command_with_timeout(
        crate::tmux::tmux_command().arg("list-sessions"),
    ) {
        Ok(out) => format!(
            "tmux list-sessions: {}, stdout {:?}, stderr {:?}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(error) => format!("tmux list-sessions: {error}"),
    }
}

pub fn pane_field(target: &str, format: &str) -> String {
    let output = crate::tmux::tmux_command()
        .args(["display-message", "-t", target, "-p", format])
        .output()
        .expect("tmux display-message");
    assert!(
        output.status.success(),
        "tmux probe for {target} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf8")
        .trim()
        .to_string()
}

/// Creates session `name` in a group with `target`, so both show the same window.
///
/// tmux first starts a pane for `name`, then drops it for the group's window. On macOS zsh can
/// then wait forever to open that pane's terminal, so the pane runs a command that never opens it.
pub fn create_grouped_session(name: &str, target: &str) {
    let tmux = |args: &[&str]| {
        crate::tmux::tmux_command()
            .args(args)
            .output()
            .expect("run tmux")
    };
    let stdout = |output: std::process::Output| {
        assert!(
            output.status.success(),
            "tmux cannot group {name} with {target}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("utf8")
    };
    let option = |key: &str| {
        let mut value = stdout(tmux(&["show-options", "-gv", key]));
        if value.ends_with('\n') {
            value.pop();
        }
        value
    };
    let shell = option("default-shell");
    let command = option("default-command");
    let set = ["set-option", "-g"];
    let restore = [
        &set[..],
        &["default-shell", shell.as_str(), ";"],
        &set,
        &["default-command", command.as_str()],
    ]
    .concat();
    let grouped = tmux(
        &[
            &set[..],
            &["default-shell", "/bin/sh", ";"],
            &set,
            &["default-command", "exec true", ";"],
            &["new-session", "-d", "-s", name, "-t", target, ";"],
            &restore[..],
        ]
        .concat(),
    );
    // After an error tmux skips the rest of the list, so restore again before any panic.
    let restored = tmux(&restore);
    stdout(grouped);
    stdout(restored);
}

pub fn only_pane_id(session_name: &str) -> String {
    let id = pane_field(session_name, "#{pane_id}");
    assert!(
        id.starts_with('%'),
        "no pane id for session {session_name}: {id:?}"
    );
    id
}

/// Wait for the real agent beneath the protected-environment pane shell.
/// A pane's command can remain `sh` while its launched child has already exec'd.
pub fn wait_for_pane_agent_command(
    pane_id: &str,
    agent_pid_file: &std::path::Path,
    expected: &str,
) -> u32 {
    let pane_pid = pane_field(pane_id, "#{pane_pid}")
        .parse::<u32>()
        .expect("pane PID");
    let pane_birth = crate::process::process_birth_identity(pane_pid)
        .unwrap()
        .expect("live pane birth before agent readiness");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(pid) = std::fs::read_to_string(agent_pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
        {
            if let Some((_, argv0)) = crate::process::parent_and_argv0(pid) {
                if std::path::Path::new(&argv0).file_name() == Some(std::ffi::OsStr::new(expected))
                {
                    let agent_birth = crate::process::process_birth_identity(pid)
                        .unwrap()
                        .expect("agent command has a real process birth");
                    let mut ancestor = pid;
                    while ancestor != pane_pid && ancestor > 1 {
                        ancestor = crate::process::parent_and_argv0(ancestor)
                            .expect("read actual agent ancestry")
                            .0;
                    }
                    assert_eq!(ancestor, pane_pid, "agent must belong to this exact pane");
                    assert!(crate::process::process_birth_is_live(pid, &agent_birth).unwrap());
                    assert!(crate::process::process_birth_is_live(pane_pid, &pane_birth).unwrap());
                    assert_eq!(pane_field(pane_id, "#{pane_pid}"), pane_pid.to_string());
                    assert_eq!(pane_field(pane_id, "#{pane_dead}"), "0");
                    return pid;
                }
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "pane {pane_id} never launched a real {expected:?} agent from {}",
            agent_pid_file.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
/// Whether this tmux exposes `#{pane_pipe_pid}`; probes by piping the pane
/// briefly, then closing the pipe.
#[cfg(test)]
pub(crate) fn pane_pipe_pid_supported(pane: &str) -> bool {
    let probe = crate::tmux::tmux_command()
        .args(["pipe-pane", "-O", "-t", pane, "cat >/dev/null"])
        .output()
        .expect("probe pipe-pane");
    assert!(probe.status.success());
    let supported = !pane_field(pane, "#{pane_pipe_pid}").is_empty();
    assert!(crate::tmux::tmux_command()
        .args(["pipe-pane", "-t", pane])
        .status()
        .expect("close the test probe pipe")
        .success());
    supported
}

pub fn test_agent_identity(pane_id: &str) -> crate::daemon::AgentPaneIdentity {
    crate::daemon::AgentPaneIdentity {
        pane_id: pane_id.to_owned(),
        pane_pid: 42,
        foreground_pid: 42,
        foreground_birth: crate::daemon::ProcessBirthIdentity {
            boot_id: "fixture".into(),
            start_id: "fixture".into(),
        },
        foreground_command: "cat".into(),
        foreground_image: None,
    }
}

pub fn observe_test_agent(session: &str, pane: &str) -> crate::daemon::AgentPaneIdentity {
    crate::tmux::Session::from_name(session)
        .agent_pane_identity(pane, &crate::tmux::TmuxCommandDeadline::new())
        .expect("probe agent pane")
        .expect("agent identity")
}

pub fn wait_for_pane_command(pane_id: &str, expected: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let current = pane_field(pane_id, "#{pane_current_command}");
        if current == expected {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "pane {pane_id} still reports {current:?}, expected {expected:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

pub fn wait_for_pane_text(pane_id: &str, expected: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let output = crate::tmux::tmux_command()
            .args(["capture-pane", "-p", "-t", pane_id])
            .output()
            .expect("capture pane");
        let text = String::from_utf8_lossy(&output.stdout);
        if text.contains(expected) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "pane {pane_id} never showed {expected:?}, last capture {text:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Waits for a live, unprotected shell and returns its foreground command.
pub fn wait_for_pane_shell(pane_id: &str) -> String {
    use super::utils::{is_pane_running_shell_command, PANE_ENV_FILE_PREFIX};

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let state = pane_field(
            pane_id,
            "#{pane_dead}|#{pane_current_command}|#{pane_start_command}",
        );
        if let Some((current, _)) = state
            .strip_prefix("0|")
            .and_then(|s| s.split_once('|'))
            .filter(|(current, start)| {
                is_pane_running_shell_command(current, start.contains(PANE_ENV_FILE_PREFIX))
            })
        {
            return current.to_owned();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected a live unprotected shell in pane {pane_id}, got dead|current|start={state:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

pub fn wait_for_pane_dead(pane_id: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let dead = pane_field(pane_id, "#{pane_dead}");
        if dead == "1" {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "pane {pane_id} did not exit: pane_dead={dead:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

pub fn tmux_available() -> bool {
    crate::tmux::tmux_command()
        .arg("-V")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Return early from a test when no tmux binary is usable.
#[macro_export]
macro_rules! require_tmux {
    () => {
        if !$crate::tmux::test_helpers::tmux_available() {
            $crate::test_require::skip_or_fail("tmux not available");
            return;
        }
    };
}
pub use require_tmux;

static DRAFT_WATCHERS: std::sync::Mutex<Vec<(String, std::sync::mpsc::Sender<()>)>> =
    std::sync::Mutex::new(Vec::new());

/// Signals the first time each input-line wait reads a draft in `pane`.
pub fn watch_drafts(pane: &str) -> std::sync::mpsc::Receiver<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    DRAFT_WATCHERS.lock().unwrap().push((pane.to_string(), tx));
    rx
}

pub(crate) fn observe_draft(pane: &str) {
    for (watched, tx) in DRAFT_WATCHERS.lock().unwrap().iter() {
        if watched == pane {
            _ = tx.send(());
        }
    }
    for hook in take_hooks(&DRAFT_SEEN_HOOKS, pane) {
        hook();
    }
}

static DRAFT_SEEN_HOOKS: HookRegistry = std::sync::Mutex::new(Vec::new());

/// Runs `hook` once, on the waiting thread, the first time an input-line wait reads a draft in
/// `pane`, before it sleeps.
pub fn on_draft_seen(pane: &str, hook: impl FnOnce() + Send + 'static) {
    DRAFT_SEEN_HOOKS
        .lock()
        .unwrap()
        .push((pane.to_string(), Box::new(hook)));
}

/// Claude's input box drawn by hand: `cat` on a cooked tty echoes typed keys after the `❯`,
/// between two rules, above the footer that holds Claude's ready marker.
pub const INPUT_BOX_SCRIPT: &str =
    "printf '%s\\n\\n%s\\n%s\\n' ──────── ──────── '? for shortcuts'; \
     printf '\\033[3A❯ '; exec cat";

/// Splits `session`'s first window, running `script` in the new pane, and returns its `#{pane_id}`.
pub fn split_pane(session: &str, script: &str) -> String {
    let output = crate::tmux::tmux_command()
        .args([
            "split-window",
            "-d",
            "-t",
            &format!("={session}:"),
            "-P",
            "-F",
            "#{pane_id}",
            "sh",
            "-c",
            script,
        ])
        .output()
        .expect("tmux split-window");
    assert!(
        output.status.success(),
        "tmux split-window: {}, {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf8")
        .trim()
        .to_string()
}

type InputCheckHook = Box<dyn FnOnce() + Send>;
type HookRegistry = std::sync::Mutex<Vec<(String, InputCheckHook)>>;
static INPUT_CHECK_HOOKS: HookRegistry = std::sync::Mutex::new(Vec::new());

/// Removes and returns the hooks registered for `pane`.
fn take_hooks(registry: &HookRegistry, pane: &str) -> Vec<InputCheckHook> {
    let mut all = registry.lock().unwrap();
    let (mine, rest) = std::mem::take(&mut *all)
        .into_iter()
        .partition::<Vec<_>, _>(|(watched, _)| watched == pane);
    *all = rest;
    mine.into_iter().map(|(_, hook)| hook).collect()
}

/// Runs `hook` once, between a send's input-line check of `pane` and its keys.
pub fn on_input_checked(pane: &str, hook: impl FnOnce() + Send + 'static) {
    INPUT_CHECK_HOOKS
        .lock()
        .unwrap()
        .push((pane.to_string(), Box::new(hook)));
}

pub fn after_input_check(pane: &str) {
    for hook in take_hooks(&INPUT_CHECK_HOOKS, pane) {
        hook();
    }
}

static INPUT_CAPTURED_HOOKS: HookRegistry = std::sync::Mutex::new(Vec::new());

/// Runs `hook` once, after an input-line read has captured `pane` and before it classifies it.
pub fn on_input_captured(pane: &str, hook: impl FnOnce() + Send + 'static) {
    INPUT_CAPTURED_HOOKS
        .lock()
        .unwrap()
        .push((pane.to_string(), Box::new(hook)));
}

pub(crate) fn after_input_captured(pane: &str) {
    for hook in take_hooks(&INPUT_CAPTURED_HOOKS, pane) {
        hook();
    }
}

static INPUT_WAIT_DEADLINES: std::sync::Mutex<Vec<(String, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());

pub(crate) fn record_input_wait_deadline(pane: &str, deadline: std::time::Instant) {
    // Entries stay, so a debug daemon keeps none.
    if !crate::test_mode::on() {
        return;
    }
    let mut all = INPUT_WAIT_DEADLINES.lock().unwrap();
    all.retain(|(watched, _)| watched != pane);
    all.push((pane.to_string(), deadline));
}

/// The deadline of the latest input-line wait on `pane`.
pub fn input_wait_deadline(pane: &str) -> Option<std::time::Instant> {
    INPUT_WAIT_DEADLINES
        .lock()
        .unwrap()
        .iter()
        .find(|(watched, _)| watched == pane)
        .map(|(_, deadline)| *deadline)
}

static HOOK_OBSERVED_HOOKS: HookRegistry = std::sync::Mutex::new(Vec::new());

/// Runs `hook` once, after a marked-pane check of `pane` has read the hook file.
pub fn on_hook_observed(pane: &str, hook: impl FnOnce() + Send + 'static) {
    HOOK_OBSERVED_HOOKS
        .lock()
        .unwrap()
        .push((pane.to_string(), Box::new(hook)));
}

pub(crate) fn after_hook_observed(pane: &str) {
    for hook in take_hooks(&HOOK_OBSERVED_HOOKS, pane) {
        hook();
    }
}

static MARKED_PANE_READ_HOOKS: HookRegistry = std::sync::Mutex::new(Vec::new());

/// Runs `hook` once, after a marked-pane check of `pane` has its verdict and before it decides
/// whether to type.
pub fn on_marked_pane_read(pane: &str, hook: impl FnOnce() + Send + 'static) {
    MARKED_PANE_READ_HOOKS
        .lock()
        .unwrap()
        .push((pane.to_string(), Box::new(hook)));
}

pub(crate) fn after_marked_pane_read(pane: &str) {
    for hook in take_hooks(&MARKED_PANE_READ_HOOKS, pane) {
        hook();
    }
}

static SCREEN_CAPTURED_HOOKS: HookRegistry = std::sync::Mutex::new(Vec::new());

/// Runs `hook` once, after an automatic-input check has captured `pane` and before it reads
/// the capture.
pub fn on_screen_captured(pane: &str, hook: impl FnOnce() + Send + 'static) {
    SCREEN_CAPTURED_HOOKS
        .lock()
        .unwrap()
        .push((pane.to_string(), Box::new(hook)));
}

pub fn after_screen_captured(pane: &str) {
    for hook in take_hooks(&SCREEN_CAPTURED_HOOKS, pane) {
        hook();
    }
}

static FAILED_INPUT_CAPTURES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Fail only the input check, not readiness or the target pane's liveness checks.
pub fn fail_input_captures(pane: &str) -> impl Drop {
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            let mut failed = FAILED_INPUT_CAPTURES.lock().unwrap();
            if let Some(i) = failed.iter().position(|p| p == &self.0) {
                failed.swap_remove(i);
            }
        }
    }
    FAILED_INPUT_CAPTURES.lock().unwrap().push(pane.to_owned());
    Guard(pane.to_owned())
}

pub(crate) fn input_capture_fails(pane: &str) -> bool {
    FAILED_INPUT_CAPTURES
        .lock()
        .unwrap()
        .iter()
        .any(|p| p == pane)
}

static FAILED_SCREEN_CAPTURES: std::sync::Mutex<Vec<(String, usize)>> =
    std::sync::Mutex::new(Vec::new());

/// Makes the next `count` readiness captures of `pane` fail.
pub fn fail_screen_captures(pane: &str, count: usize) {
    FAILED_SCREEN_CAPTURES
        .lock()
        .unwrap()
        .push((pane.to_string(), count));
}

/// Whether this readiness capture of `pane` is one [`fail_screen_captures`] asked to fail.
pub fn screen_capture_fails(pane: &str) -> bool {
    let mut failing = FAILED_SCREEN_CAPTURES.lock().unwrap();
    let Some(entry) = failing.iter_mut().find(|(p, n)| p == pane && *n > 0) else {
        return false;
    };
    entry.1 -= 1;
    true
}

thread_local! {
    static FAILED_PANE_CAPTURES: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Within `read`, fail every capture of `pane` on this thread, without affecting its metadata.
pub fn with_failed_pane_captures<R>(pane: &str, read: impl FnOnce() -> R) -> R {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = FAILED_PANE_CAPTURES.replace(self.0.take());
        }
    }
    let _restore = Restore(FAILED_PANE_CAPTURES.replace(Some(pane.to_owned())));
    read()
}

pub(super) fn pane_capture_fails(pane: &str) -> bool {
    FAILED_PANE_CAPTURES.with_borrow(|target| target.as_deref() == Some(pane))
}

static PASTE_BUFFER_LOADED_HOOKS: HookRegistry = std::sync::Mutex::new(Vec::new());

/// Runs once at the end of buffer loading, before admission or a pane write.
pub fn on_paste_buffer_loaded(pane: &str, hook: impl FnOnce() + Send + 'static) {
    PASTE_BUFFER_LOADED_HOOKS
        .lock()
        .unwrap()
        .push((pane.to_string(), Box::new(hook)));
}

pub(crate) fn after_paste_buffer_loaded(pane: &str) {
    for hook in take_hooks(&PASTE_BUFFER_LOADED_HOOKS, pane) {
        hook();
    }
}

static TEXT_TYPED_HOOKS: HookRegistry = std::sync::Mutex::new(Vec::new());

/// Runs `hook` once, after a checked-pane send has typed its text into `pane` and before its
/// membership check for Enter.
pub fn on_text_typed(pane: &str, hook: impl FnOnce() + Send + 'static) {
    TEXT_TYPED_HOOKS
        .lock()
        .unwrap()
        .push((pane.to_string(), Box::new(hook)));
}

pub(crate) fn after_text_typed(pane: &str) {
    for hook in take_hooks(&TEXT_TYPED_HOOKS, pane) {
        hook();
    }
}

#[cfg(test)]
static FOREGROUND_CHECK_STEPS: std::sync::Mutex<Vec<(String, String)>> =
    std::sync::Mutex::new(Vec::new());

/// Runs the shell command `step` once, at the end of the next guarded write's foreground check
/// of `pane`.
#[cfg(test)]
pub(crate) fn on_foreground_checked(pane: &str, step: &str) {
    FOREGROUND_CHECK_STEPS
        .lock()
        .unwrap()
        .push((pane.to_string(), step.to_string()));
}

/// The registered step as a suffix for the check, empty when there is none.
#[cfg(test)]
pub(crate) fn foreground_check_step(pane: &str) -> String {
    let mut steps = FOREGROUND_CHECK_STEPS.lock().unwrap();
    match steps.iter().position(|(watched, _)| watched == pane) {
        Some(index) => format!(" && {}", steps.remove(index).1),
        None => String::new(),
    }
}
