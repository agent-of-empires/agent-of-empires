//! Runs an agent's login command in a short-lived helper container over plain pipes.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::code::LoginCode;
use super::AgentLogin;
use crate::containers::RuntimeKind;
use crate::session::config::container_config::{
    ensure_shared_credential_file, login_target_with_command, read_shared_credential,
    CONTAINER_HOME,
};
use crate::session::config::SharedCredentialMode;

const LOG_TARGET: &str = "session.sandbox_login";
const HELPER_LABEL_KEY: &str = "com.agent-of-empires.sandbox-login-helper";
const HELPER_NAME_PREFIX: &str = "aoe-sandbox-login-";
const OUTPUT_CAP: usize = 256 * 1024;
const KILL_WAIT: Duration = Duration::from_secs(10);
const DRAIN_WAIT: Duration = Duration::from_secs(2);
const CLEANUP_WAIT: Duration = Duration::from_secs(30);
const SUCCESS_WITHOUT_CREDENTIAL: &str =
    "the client reported success but the shared credential holds none";
const SUCCESS_WITHOUT_NEW_CREDENTIAL: &str =
    "the client reported success but the shared credential did not change";

#[derive(Debug, Clone, Copy)]
pub(crate) struct HelperTimeouts {
    pub url: Duration,
    pub after_code: Duration,
    pub total: Duration,
    /// How long removing the container may take.
    pub cleanup: Duration,
    /// How long a cancel waits for the supervisor to finish: the kill, the drain of both
    /// readers and the removal.
    pub retire: Duration,
}

impl Default for HelperTimeouts {
    fn default() -> Self {
        Self {
            url: Duration::from_secs(90),
            after_code: Duration::from_secs(120),
            total: Duration::from_secs(600),
            cleanup: CLEANUP_WAIT,
            // The supervisor's worst case, with a margin so it never loses by a hair.
            retire: Duration::from_secs(
                KILL_WAIT.as_secs() + 2 * DRAIN_WAIT.as_secs() + CLEANUP_WAIT.as_secs() + 2,
            ),
        }
    }
}

/// How far a helper got in going away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retired {
    /// The client ended and its container was removed.
    Removed,
    /// The client ended and released the login lock, but the container may remain; the next
    /// start sweeps it.
    Left,
    /// Still ending: it keeps the login lock, so whoever holds it must keep owning it.
    Pending,
}

/// Host files the helper mounts, and where it sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HelperMounts {
    pub credential: PathBuf,
    pub credential_in_container: String,
    pub home_seed: PathBuf,
    pub home_seed_in_container: String,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LoginError {
    #[error("a sandbox login is already running")]
    Busy,
    #[error("sandbox login needs sandbox.shared_credential = \"separate_login\"")]
    NotSeparateLogin,
    #[error("the sandbox credential is already usable; pass --force to log in again")]
    AlreadyLoggedIn,
    #[error(transparent)]
    Unsupported(#[from] crate::session::SandboxLoginUnsupported),
    #[error("the login client did not print a sign-in link:\n{output}")]
    NoUrl { output: String },
    #[error("the sandbox login timed out")]
    Timeout,
    #[error("the sandbox login was cancelled")]
    Cancelled,
    #[error("the sandbox login failed:\n{message}")]
    Failed { message: String },
    #[error("this login is no longer running")]
    Gone,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// `<key>=<16 hex>` from the shared file's path: helpers of different shared files
/// (separate login locks) never sweep each other.
fn helper_label(shared: &Path) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(shared.as_os_str().as_encoded_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{HELPER_LABEL_KEY}={hex}")
}

/// Whether the helper container can run on `kind`. A runtime without it cannot log the
/// sandboxes in, so `separate_login` is refused there instead of holding launches for a
/// login nothing could perform.
pub(crate) fn supports_runtime(kind: RuntimeKind) -> bool {
    kind != RuntimeKind::AppleContainer
}

/// `-v` splits on ':', so such a path would mount the wrong place.
fn check_mount_paths(mounts: &HelperMounts) -> Result<(), LoginError> {
    for path in [&mounts.credential, &mounts.home_seed] {
        if path.as_os_str().as_encoded_bytes().contains(&b':') {
            return Err(anyhow::anyhow!(
                "cannot mount {} into the login helper: the path contains ':'",
                path.display()
            )
            .into());
        }
    }
    Ok(())
}

/// `<binary> run --rm -i ... <image> <login command>`: only the credential and the
/// helper-private seed are mounted, and only `HOME` is set.
pub(crate) fn helper_argv(
    kind: RuntimeKind,
    binary: &str,
    image: &str,
    name: &str,
    mounts: &HelperMounts,
    login: &AgentLogin,
    relabel: bool,
) -> Result<Vec<String>, LoginError> {
    if !supports_runtime(kind) {
        return Err(crate::session::SandboxLoginUnsupported.into());
    }
    if image.starts_with('-') {
        return Err(anyhow::anyhow!(
            "invalid sandbox image {image:?}: an image name cannot start with '-'"
        )
        .into());
    }
    check_mount_paths(mounts)?;
    let z = if relabel { ":z" } else { "" };
    let label = helper_label(&mounts.credential);
    let mut argv: Vec<String> = [
        binary,
        "run",
        "--rm",
        "-i",
        "--name",
        name,
        "--label",
        &label,
        "-v",
        &format!(
            "{}:{}{z}",
            mounts.credential.display(),
            mounts.credential_in_container
        ),
        "-v",
        &format!(
            "{}:{}{z}",
            mounts.home_seed.display(),
            mounts.home_seed_in_container
        ),
        "-e",
        &format!("HOME={CONTAINER_HOME}"),
        image,
    ]
    .map(str::to_string)
    .to_vec();
    argv.extend(login.argv.iter().map(|arg| (*arg).to_string()));
    Ok(argv)
}

/// `text` keeps the newest bytes; `dropped` counts bytes cut from the front so marks stay valid.
#[derive(Default)]
struct Output {
    text: String,
    dropped: usize,
}

impl Output {
    fn push(&mut self, chunk: &str) {
        self.text.push_str(chunk);
        if self.text.len() > OUTPUT_CAP {
            let mut cut = self.text.len() - OUTPUT_CAP;
            while !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            self.text.drain(..cut);
            self.dropped += cut;
        }
    }

    fn mark(&self) -> usize {
        self.dropped + self.text.len()
    }

    fn since(&self, mark: usize) -> &str {
        self.text
            .get(mark.saturating_sub(self.dropped)..)
            .unwrap_or(&self.text)
    }
}

/// Non-blocking lock beside the shared file. Not `.credentials.lock`: come-ups take that one blocking.
struct LoginLock {
    _file: std::fs::File,
}

impl LoginLock {
    fn try_acquire(shared: &Path) -> Result<Self, LoginError> {
        use std::os::unix::fs::OpenOptionsExt;
        let root = create_private_root(shared)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(root.join(".credentials.login-lock"))
            .context("opening the sandbox login lock")?;
        fs2::FileExt::try_lock_exclusive(&file).map_err(|_| LoginError::Busy)?;
        Ok(Self { _file: file })
    }
}

/// The shared file's directory; created 0700 when absent (an existing one is left as is).
fn create_private_root(shared: &Path) -> Result<&Path, LoginError> {
    use std::os::unix::fs::DirBuilderExt;
    let root = shared.parent().context("shared credential has no parent")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .context("creating the sandbox credential dir")?;
    Ok(root)
}

/// Runs `f` on the blocking pool: credential and file I/O must not stall a Tokio worker.
async fn blocking<T, E>(op: &str, f: impl FnOnce() -> Result<T, E> + Send + 'static) -> Result<T, E>
where
    T: Send + 'static,
    E: From<anyhow::Error> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result,
        Err(e) => Err(anyhow::Error::from(e)
            .context(format!("{op} task failed"))
            .into()),
    }
}

/// Why the client ended. `Exited` is the client's own exit, `Killed` is ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelperExit {
    Exited(std::process::ExitStatus),
    Killed(KillReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillReason {
    TimedOut,
    Cancelled,
}

impl HelperExit {
    fn success(self) -> bool {
        matches!(self, Self::Exited(status) if status.success())
    }

    /// `Err` for a kill; otherwise a note like `exit 1` or `signal 9` (no output, no secrets).
    fn note(self) -> Result<String, LoginError> {
        use std::os::unix::process::ExitStatusExt;
        match self {
            Self::Killed(KillReason::TimedOut) => Err(LoginError::Timeout),
            Self::Killed(KillReason::Cancelled) => Err(LoginError::Cancelled),
            Self::Exited(status) => Ok(match (status.code(), status.signal()) {
                (Some(code), _) => format!("exit {code}"),
                (None, Some(signal)) => format!("signal {signal}"),
                (None, None) => "unknown exit".to_string(),
            }),
        }
    }
}

pub(crate) struct LoginHelper {
    /// 16 hex, random, not derived from any secret.
    id: String,
    login: &'static AgentLogin,
    url: OnceLock<String>,
    shared: PathBuf,
    timeouts: HelperTimeouts,
    /// stdout and stderr in arrival order, for failure text.
    output: Arc<std::sync::Mutex<Output>>,
    /// stdout alone, the only place the link is looked for.
    stdout: Arc<std::sync::Mutex<Output>>,
    output_rev: watch::Receiver<u64>,
    /// `Some` once the client ended, its output was drained, cleanup ran and the login
    /// lock was released.
    exit: watch::Receiver<Option<HelperExit>>,
    /// Set before `exit`: the container was removed, or there was none to remove.
    removed: Arc<AtomicBool>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    kill: mpsc::Sender<()>,
    submit: tokio::sync::Mutex<()>,
    /// The dialogs sharing this login, one lease each; the login ends with the last.
    leases: std::sync::Mutex<Leases>,
    /// Whether the code exchange succeeded, set when it ends.
    outcome: OnceLock<bool>,
    /// A code exchange is in progress. Readers of the outcome wait on this, not on `submit`:
    /// a reader holding the lock would make a last-lease release lose its `try_lock` and
    /// leave the login running with no one to end it.
    exchanging: watch::Sender<bool>,
    #[cfg(test)]
    pid: Option<u32>,
}

/// The exchange lock, and the flag readers wait on, cleared when it ends.
struct Exchange<'a> {
    _one: tokio::sync::MutexGuard<'a, ()>,
    exchanging: &'a watch::Sender<bool>,
}

impl Drop for Exchange<'_> {
    fn drop(&mut self) {
        self.exchanging.send_replace(false);
    }
}

#[derive(Default)]
struct Leases {
    held: std::collections::HashSet<String>,
    /// A code exchange began or a cancel took the login down: no one joins it any more.
    sealed: bool,
}

fn random_id() -> String {
    use rand::RngExt;
    format!("{:016x}", rand::rng().random::<u64>())
}

/// What spawns a helper: runs the closure it is given once, or refuses with an error.
pub(crate) type Admit<'a> = &'a (dyn Fn(
    &mut dyn FnMut() -> Result<Arc<LoginHelper>, LoginError>,
) -> Result<Arc<LoginHelper>, LoginError>
         + Send
         + Sync);

/// What `LoginHelper::spawn` needs.
struct Parts {
    id: String,
    login: &'static AgentLogin,
    lock: LoginLock,
    argv: Vec<String>,
    shared: PathBuf,
    cleanup: Option<Vec<String>>,
    timeouts: HelperTimeouts,
}

impl LoginHelper {
    /// Logs in the file the sandboxes of `tool` are gated on, as
    /// [`sandbox_login_status`](crate::session::config::container_config::sandbox_login_status) reads it.
    /// `command` is the one a session's launch runs for `tool` when it overrides the
    /// profile's; `None` is the profile's.
    pub(crate) async fn start(
        profile: &str,
        tool: &str,
        command: Option<&str>,
        force: bool,
    ) -> Result<Arc<Self>, LoginError> {
        let never = tokio_util::sync::CancellationToken::new();
        Self::start_admitted(profile, tool, command, force, &never, &|spawn| spawn()).await
    }

    /// As [`start`](Self::start), spawning through `admit`: it may refuse, and what it does
    /// around the spawn happens before the wait for the sign-in URL, so a caller can own the
    /// helper from its first moment. `cancel` ends the preparation, the image pull included,
    /// and releases the login lock.
    pub(crate) async fn start_admitted(
        profile: &str,
        tool: &str,
        command: Option<&str>,
        force: bool,
        cancel: &tokio_util::sync::CancellationToken,
        admit: Admit<'_>,
    ) -> Result<Arc<Self>, LoginError> {
        let (profile, tool, command) = (
            profile.to_string(),
            tool.to_string(),
            command.map(str::to_string),
        );
        let (config, runtime, target, lock) =
            blocking("the sandbox login preparation", move || {
                let config =
                    crate::session::config::profile_config::resolve_config_or_warn(&profile);
                if config.sandbox.shared_credential != SharedCredentialMode::SeparateLogin {
                    return Err(LoginError::NotSeparateLogin);
                }
                // The target first, as `sandbox_login_status` resolves it: an agent without a
                // sandbox login is told so on every runtime.
                let target = login_target_with_command(&profile, &tool, command.as_deref())
                    .with_context(|| format!("{tool} has no sandbox login"))?;
                // Before the credential file is created: nothing can be logged in on this runtime.
                let runtime = crate::containers::get_container_runtime();
                if !supports_runtime(runtime.kind) {
                    return Err(crate::session::SandboxLoginUnsupported.into());
                }
                create_private_root(&target.credential)?;
                ensure_shared_credential_file(&target.credential)?;
                // The lock first: a login that finishes meanwhile is seen by the check below
                // instead of racing a second one.
                let lock = LoginLock::try_acquire(&target.credential)?;
                let content = read_shared_credential(&target.credential)?;
                if !force && target.login.usable(content.as_deref()) {
                    return Err(LoginError::AlreadyLoggedIn);
                }
                Ok((config, runtime, target, lock))
            })
            .await?;
        // A held flock cannot be interrupted: a cancel takes effect once the step returns.
        if cancel.is_cancelled() {
            return Err(LoginError::Cancelled);
        }
        let login = target.login;
        let shared = target.credential;
        let binary = runtime.base.binary;
        let image = config.sandbox.effective_image();
        let automatic = config.sandbox.picks_automatic_image(&image);
        let root = shared.parent().context("shared credential has no parent")?;
        let id = random_id();
        let name = format!("{HELPER_NAME_PREFIX}{id}");
        let mounts = HelperMounts {
            credential: shared.clone(),
            credential_in_container: target.credential_in_container,
            home_seed: root
                .join(".login-helper")
                .join(login.home_seed.path.trim_start_matches('.')),
            home_seed_in_container: format!("{CONTAINER_HOME}/{}", login.home_seed.path),
        };
        let relabel = config.sandbox.selinux_relabel && runtime.base.supports_selinux_relabel;
        let kind = runtime.kind;
        // Before the sweep or any image work: a path that cannot be mounted must not hide behind a pull error.
        check_mount_paths(&mounts)?;
        if cancel.is_cancelled() {
            return Err(LoginError::Cancelled);
        }
        // Under the lock, and each runtime call can take a cleanup wait: a cancel drops the
        // sweep, which kills its command, instead of holding the lock until it ends.
        tokio::select! {
            () = cancel.cancelled() => return Err(LoginError::Cancelled),
            () = sweep_root(kind, binary, &shared) => {}
        }
        // The automatic image may fall back to its minor tag: the helper runs what was ensured.
        let pull_cancel = cancel.clone();
        let pulled = tokio::task::spawn_blocking(move || {
            runtime
                .ensure_image(&image, automatic, &pull_cancel)
                .map_err(|e| anyhow::anyhow!("pulling the sandbox image: {e}"))
        })
        .await
        .context("the sandbox image task failed")?;
        if cancel.is_cancelled() {
            return Err(LoginError::Cancelled);
        }
        let image = pulled?;
        let argv = helper_argv(kind, binary, &image, &name, &mounts, login, relabel)?;
        let seed = mounts.home_seed.clone();
        let lock = blocking("the login helper seed write", move || {
            write_home_seed(&seed, login.home_seed.content)?;
            Ok::<_, LoginError>(lock)
        })
        .await?;
        if cancel.is_cancelled() {
            return Err(LoginError::Cancelled);
        }
        let cleanup = Some(rm_argv(kind, binary, &[name]));
        let parts = Parts {
            id,
            login,
            lock,
            argv,
            shared,
            cleanup,
            timeouts: HelperTimeouts::default(),
        };
        Self::start_inner(parts, admit).await
    }

    #[cfg(test)]
    pub(crate) async fn start_with(
        login: &'static AgentLogin,
        argv: Vec<String>,
        shared: PathBuf,
        cleanup: Option<Vec<String>>,
        timeouts: HelperTimeouts,
    ) -> Result<Arc<Self>, LoginError> {
        Self::start_with_admission(login, argv, shared, cleanup, timeouts, &|spawn| spawn()).await
    }

    #[cfg(test)]
    pub(crate) async fn start_with_admission(
        login: &'static AgentLogin,
        argv: Vec<String>,
        shared: PathBuf,
        cleanup: Option<Vec<String>>,
        timeouts: HelperTimeouts,
        admit: Admit<'_>,
    ) -> Result<Arc<Self>, LoginError> {
        let lock = LoginLock::try_acquire(&shared)?;
        let parts = Parts {
            id: random_id(),
            login,
            lock,
            argv,
            shared,
            cleanup,
            timeouts,
        };
        Self::start_inner(parts, admit).await
    }

    async fn start_inner(parts: Parts, admit: Admit<'_>) -> Result<Arc<Self>, LoginError> {
        let timeouts = parts.timeouts;
        let deadline = tokio::time::Instant::now() + timeouts.url;
        let mut parts = Some(parts);
        let helper = admit(&mut || Self::spawn(parts.take().context("spawned twice")?))?;
        helper.await_url(deadline).await?;
        Ok(helper)
    }

    /// Spawns the client and its supervisor. Synchronous, so the caller of `admit` can hold a
    /// lock from its check to the helper's registration.
    fn spawn(parts: Parts) -> Result<Arc<Self>, LoginError> {
        let Parts {
            id,
            login,
            lock,
            argv,
            shared,
            cleanup,
            timeouts,
        } = parts;
        let (program, args) = argv.split_first().context("empty helper command")?;
        let spawned = tokio::time::Instant::now();
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .env_remove("INVOCATION_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("starting the sandbox login helper")?;
        let name = format!("{HELPER_NAME_PREFIX}{id}");
        tracing::info!(target: LOG_TARGET, helper = %name, "Sandbox login helper started");
        #[cfg(test)]
        let pid = child.id();
        let stdin = child.stdin.take();
        let output = Arc::new(std::sync::Mutex::new(Output::default()));
        let stdout = Arc::new(std::sync::Mutex::new(Output::default()));
        let (rev_tx, output_rev) = watch::channel(0u64);
        let rev_tx = Arc::new(rev_tx);
        let readers = [
            child
                .stdout
                .take()
                .map(|r| spawn_reader(r, vec![Arc::clone(&output), Arc::clone(&stdout)], &rev_tx)),
            child
                .stderr
                .take()
                .map(|r| spawn_reader(r, vec![Arc::clone(&output)], &rev_tx)),
        ];
        drop(rev_tx);
        let (exit_tx, exit) = watch::channel(None);
        let (kill, kill_rx) = mpsc::channel(1);
        let removed = Arc::new(AtomicBool::new(false));
        tokio::spawn(supervise(Supervised {
            name,
            child,
            readers,
            kill_rx,
            total: spawned + timeouts.total,
            cleanup,
            cleanup_wait: timeouts.cleanup,
            removed: Arc::clone(&removed),
            lock,
            exit_tx,
        }));
        let helper = Arc::new(Self {
            id,
            login,
            url: OnceLock::new(),
            shared,
            timeouts,
            output,
            stdout,
            output_rev,
            exit,
            removed,
            stdin: tokio::sync::Mutex::new(stdin),
            kill,
            submit: tokio::sync::Mutex::new(()),
            leases: std::sync::Mutex::default(),
            outcome: OnceLock::new(),
            exchanging: watch::channel(false).0,
            #[cfg(test)]
            pid,
        });
        Ok(helper)
    }

    async fn await_url(&self, deadline: tokio::time::Instant) -> Result<(), LoginError> {
        let mut rev = self.output_rev.clone();
        let mut rev_open = true;
        let mut exit = self.exit.clone();
        loop {
            // Read the exit before the text: once exited, the drained text is final.
            let exited = *exit.borrow_and_update();
            let stdout = lock(&self.stdout).text.clone();
            if let Some(url) = (self.login.login_url)(&stdout) {
                let _ = self.url.set(url);
                return Ok(());
            }
            if let Some(exited) = exited {
                let note = exited.note()?;
                let text = (self.login.failure_message)(&lock(&self.output).text, &[]);
                return Err(LoginError::NoUrl {
                    output: format!("{text} ({note})"),
                });
            }
            tokio::select! {
                changed = rev.changed(), if rev_open => rev_open = changed.is_ok(),
                changed = exit.changed() => if changed.is_err() {
                    return Err(LoginError::Gone);
                },
                () = tokio::time::sleep_until(deadline) => {
                    tracing::info!(target: LOG_TARGET, helper = %self.name(), "Sandbox login helper timed out");
                    self.kill_and_cleanup().await;
                    return Err(LoginError::Timeout);
                }
            }
        }
    }

    fn name(&self) -> String {
        format!("{HELPER_NAME_PREFIX}{}", self.id)
    }

    /// Names this login to a client (16 hex, not derived from any secret).
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// The shared credential file this helper logs into.
    pub(crate) fn shared(&self) -> &Path {
        &self.shared
    }

    pub(crate) fn url(&self) -> &str {
        self.url.get().map_or("", String::as_str)
    }

    /// One code per helper: `Ok(())` means logged in; any `Err` ends this helper
    /// (a wrong code is `Failed { message }`; trying again needs a new `start`).
    pub(crate) async fn submit_code(&self, code: LoginCode) -> Result<(), LoginError> {
        let _one = self.begin_exchange().await;
        let result = self.exchange(code).await;
        // Set under the lock, so a retry that finds the login gone also finds its outcome.
        if !matches!(result, Err(LoginError::Gone)) {
            let _ = self.outcome.set(result.is_ok());
        }
        result
    }

    /// Takes the exchange lock and seals the login as one step, under the leases mutex: a
    /// joiner or a last-lease release that sees the seal also finds the lock held, never a
    /// sealed login whose exchange has not started and can still be cancelled.
    async fn begin_exchange(&self) -> Exchange<'_> {
        {
            let mut leases = self.leases();
            if let Ok(one) = self.submit.try_lock() {
                leases.sealed = true;
                return self.exchange_guard(one);
            }
        }
        // Held by an exchange or a cancel, which sealed already.
        let one = self.submit.lock().await;
        self.leases().sealed = true;
        self.exchange_guard(one)
    }

    fn exchange_guard<'a>(&'a self, one: tokio::sync::MutexGuard<'a, ()>) -> Exchange<'a> {
        self.exchanging.send_replace(true);
        Exchange {
            _one: one,
            exchanging: &self.exchanging,
        }
    }

    async fn read_credential(&self) -> anyhow::Result<Option<String>> {
        let shared = self.shared.clone();
        blocking("the credential read", move || {
            read_shared_credential(&shared)
        })
        .await
    }

    async fn exchange(&self, code: LoginCode) -> Result<(), LoginError> {
        let Some(mut stdin) = self.stdin.lock().await.take() else {
            return Err(LoginError::Gone);
        };
        if self.is_finished() {
            return Err(LoginError::Gone);
        }
        let mark = lock(&self.output).mark();
        // Only a credential that differs from this one counts as the new login (`--force`).
        let before = self.read_credential().await.ok().flatten();
        // A write error means the client is already gone; its exit decides below.
        let _ = async {
            stdin.write_all(code.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.flush().await
        }
        .await;
        drop(stdin);
        let mut exit = self.exit.clone();
        let mut rev = self.output_rev.clone();
        let mut rev_open = true;
        let deadline = tokio::time::Instant::now() + self.timeouts.after_code;
        let exited = loop {
            // Measured: a rejected code is reported on the terminal and the client then
            // keeps running without ever exiting, so the text has to end the wait.
            let since = lock(&self.output).since(mark).to_string();
            if (self.login.rejected_code)(&since) {
                self.kill_and_cleanup().await;
                let text = (self.login.failure_message)(&since, &[code.as_str(), self.url()]);
                return Err(LoginError::Failed { message: text });
            }
            tokio::select! {
                exited = exit.wait_for(Option::is_some) => break exited.ok().and_then(|e| *e),
                changed = rev.changed(), if rev_open => rev_open = changed.is_ok(),
                () = tokio::time::sleep_until(deadline) => break *self.exit.borrow(),
            }
        };
        let Some(exited) = exited else {
            // The client may have written the credential and still not exited.
            let landed = self.read_credential().await.ok().flatten();
            let logged_in = landed != before && self.login.usable(landed.as_deref());
            tracing::info!(target: LOG_TARGET, helper = %self.name(), logged_in, "Sandbox login helper timed out");
            self.kill_and_cleanup().await;
            return if logged_in {
                Ok(())
            } else {
                Err(LoginError::Timeout)
            };
        };
        let note = exited.note()?;
        if !exited.success() {
            let since = lock(&self.output).since(mark).to_string();
            let text = (self.login.failure_message)(&since, &[code.as_str(), self.url()]);
            return Err(LoginError::Failed {
                message: format!("{text} ({note})"),
            });
        }
        match self.read_credential().await {
            Ok(content) if !self.login.usable(content.as_deref()) => Err(LoginError::Failed {
                message: SUCCESS_WITHOUT_CREDENTIAL.to_string(),
            }),
            Ok(content) if content == before => Err(LoginError::Failed {
                message: SUCCESS_WITHOUT_NEW_CREDENTIAL.to_string(),
            }),
            Ok(_) => Ok(()),
            Err(e) => Err(LoginError::Failed {
                message: format!("could not verify the shared credential after the login: {e:#}"),
            }),
        }
    }

    pub(crate) async fn cancel(&self) -> Retired {
        self.kill_and_cleanup().await
    }

    /// Joins this login: the lease to release when the dialog goes, the `chosen` one when the
    /// dialog names it, so a start it repeats is the same lease. `None` once a code was
    /// submitted or a cancel took it down.
    pub(crate) fn join(&self, chosen: Option<&str>) -> Option<String> {
        let mut leases = self.leases();
        if leases.sealed {
            return None;
        }
        let lease = chosen.map_or_else(random_id, str::to_string);
        leases.held.insert(lease.clone());
        Some(lease)
    }

    /// Whether `lease` is one this login still holds.
    pub(crate) fn holds(&self, lease: &str) -> bool {
        self.leases().held.contains(lease)
    }

    /// Releases `lease`, or every lease when `None`, and cancels once none is left, unless
    /// a code exchange is in progress, which may be about to write the credential. `None`
    /// when it did not cancel. A code arriving meanwhile waits for the cancel and finds the
    /// login gone.
    pub(crate) async fn release(&self, lease: Option<&str>) -> Option<Retired> {
        let one = {
            let mut leases = self.leases();
            match lease {
                Some(lease) => {
                    leases.held.remove(lease);
                }
                None => leases.held.clear(),
            }
            if !leases.held.is_empty() {
                return None;
            }
            let Ok(one) = self.submit.try_lock() else {
                return None;
            };
            leases.sealed = true;
            one
        };
        let retired = self.kill_and_cleanup().await;
        drop(one);
        Some(retired)
    }

    /// Whether the code exchange succeeded, once it ended.
    pub(crate) fn outcome(&self) -> Option<bool> {
        self.outcome.get().copied()
    }

    /// Waits for a code exchange in progress, then gives its outcome.
    pub(crate) async fn settled_outcome(&self) -> Option<bool> {
        let mut running = self.exchanging.subscribe();
        let _ = running.wait_for(|running| !*running).await;
        self.outcome()
    }

    fn leases(&self) -> std::sync::MutexGuard<'_, Leases> {
        self.leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A code exchange is in progress.
    #[cfg(test)]
    pub(crate) fn is_submitting(&self) -> bool {
        self.submit.try_lock().is_err()
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.exit.borrow().is_some()
    }

    /// Whether the container was removed by name. False until then, and when removal failed.
    pub(crate) fn removed(&self) -> bool {
        self.removed.load(Ordering::SeqCst)
    }

    async fn kill_and_cleanup(&self) -> Retired {
        let _ = self.kill.try_send(());
        drop(self.stdin.lock().await.take());
        let mut exit = self.exit.clone();
        let waited =
            tokio::time::timeout(self.timeouts.retire, exit.wait_for(Option::is_some)).await;
        match waited {
            Err(_) => Retired::Pending,
            Ok(exited) => {
                let exited = exited.is_ok();
                if exited && self.removed.load(Ordering::SeqCst) {
                    Retired::Removed
                } else {
                    Retired::Left
                }
            }
        }
    }

    /// Resolves once the helper ended on its own (timeout, kill, client exit), with why.
    /// Not for a submitted code: `submit_code` gives that outcome.
    pub(crate) async fn ended(&self) -> LoginError {
        let mut exit = self.exit.clone();
        let exited = exit.wait_for(Option::is_some).await.ok().and_then(|e| *e);
        let Some(exited) = exited else {
            return LoginError::Gone;
        };
        match exited.note() {
            Err(reason) => reason,
            Ok(note) => {
                let text = (self.login.failure_message)(&lock(&self.output).text, &[self.url()]);
                LoginError::Failed {
                    message: format!("{text} ({note})"),
                }
            }
        }
    }
}

fn lock(output: &std::sync::Mutex<Output>) -> std::sync::MutexGuard<'_, Output> {
    output
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn spawn_reader(
    mut reader: impl AsyncRead + Unpin + Send + 'static,
    outputs: Vec<Arc<std::sync::Mutex<Output>>>,
    rev: &Arc<watch::Sender<u64>>,
) -> JoinHandle<()> {
    let rev = Arc::clone(rev);
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = String::from_utf8_lossy(&buf[..n]);
                    for output in &outputs {
                        lock(output).push(&chunk);
                    }
                    rev.send_modify(|r| *r += 1);
                }
            }
        }
    })
}

struct Supervised {
    name: String,
    child: Child,
    readers: [Option<JoinHandle<()>>; 2],
    kill_rx: mpsc::Receiver<()>,
    total: tokio::time::Instant,
    cleanup: Option<Vec<String>>,
    cleanup_wait: Duration,
    removed: Arc<AtomicBool>,
    lock: LoginLock,
    exit_tx: watch::Sender<Option<HelperExit>>,
}

/// Owns the client: ends it on a kill request, a dropped helper or the total deadline,
/// then drains its output, removes the container and releases the login lock.
async fn supervise(mut s: Supervised) {
    let exited = tokio::select! {
        status = s.child.wait() => match status {
            Ok(status) => HelperExit::Exited(status),
            Err(_) => HelperExit::Killed(KillReason::Cancelled),
        },
        // A closed channel means the helper was dropped: end the client with it.
        _ = s.kill_rx.recv() => {
            kill(&mut s.child).await;
            HelperExit::Killed(KillReason::Cancelled)
        }
        () = tokio::time::sleep_until(s.total) => {
            tracing::info!(target: LOG_TARGET, helper = %s.name, "Sandbox login helper timed out");
            kill(&mut s.child).await;
            HelperExit::Killed(KillReason::TimedOut)
        }
    };
    match exited.note() {
        Ok(note) => {
            tracing::info!(target: LOG_TARGET, helper = %s.name, exit = %note, "Sandbox login helper exited")
        }
        Err(reason) => {
            tracing::info!(target: LOG_TARGET, helper = %s.name, reason = %reason, "Sandbox login helper killed")
        }
    }
    for reader in s.readers.iter_mut().flatten() {
        if tokio::time::timeout(DRAIN_WAIT, &mut *reader)
            .await
            .is_err()
        {
            reader.abort();
        }
    }
    // `--rm` normally removes the container; killing the client alone may leave it running.
    let removed = match &s.cleanup {
        Some(argv) => run_cleanup(argv, s.cleanup_wait).await,
        None => true,
    };
    if !removed {
        tracing::warn!(target: LOG_TARGET, helper = %s.name, "Sandbox login helper container was not removed");
    }
    s.removed.store(removed, Ordering::SeqCst);
    // Released even when the removal failed: the next start sweeps by label.
    drop(s.lock);
    let _ = s.exit_tx.send(Some(exited));
}

async fn kill(child: &mut Child) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(KILL_WAIT, child.wait()).await;
}

/// Whether the command ran and succeeded within `wait`.
async fn run_cleanup(argv: &[String], wait: Duration) -> bool {
    let Some((program, args)) = argv.split_first() else {
        return true;
    };
    let status = tokio::process::Command::new(program)
        .args(args)
        .env_remove("INVOCATION_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    matches!(tokio::time::timeout(wait, status).await, Ok(Ok(status)) if status.success())
}

/// `rm -f` without podman's 10 s stop grace (`-t 0`); Docker's `rm -f` kills at once
/// and has no `-t`.
fn rm_argv(kind: RuntimeKind, binary: &str, ids: &[String]) -> Vec<String> {
    let mut argv = vec![binary.to_string(), "rm".to_string(), "-f".to_string()];
    if kind == RuntimeKind::Podman {
        argv.extend(["-t".to_string(), "0".to_string()]);
    }
    argv.extend(ids.iter().cloned());
    argv
}

/// Removes leftover helpers of `shared`'s file: a dropped runtime (daemon stop, killed
/// CLI) kills only the client, and the container keeps waiting on its closed stdin.
/// The daemon calls this at startup. `Busy` while a live helper of this file holds
/// the login lock, in this or another process.
pub(crate) async fn sweep_stale_helpers(
    runtime: &crate::containers::ContainerRuntime,
    shared: &Path,
) -> Result<(), LoginError> {
    if runtime.kind == RuntimeKind::AppleContainer {
        return Ok(());
    }
    let _lock = LoginLock::try_acquire(shared)?;
    sweep_root(runtime.kind, runtime.base.binary, shared).await;
    Ok(())
}

/// Only called with `shared`'s login lock held, so no live helper of it can match.
async fn sweep_root(kind: RuntimeKind, binary: &str, shared: &Path) {
    let label = format!("label={}", helper_label(shared));
    let ps = tokio::process::Command::new(binary)
        .args(["ps", "-aq", "--filter", &label])
        .env_remove("INVOCATION_ID")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let ids: Vec<String> = match tokio::time::timeout(CLEANUP_WAIT, ps).await {
        Ok(Ok(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(str::to_string)
            .collect(),
        _ => {
            tracing::warn!(target: LOG_TARGET, "Sandbox login helper stale sweep failed");
            return;
        }
    };
    if ids.is_empty() {
        return;
    }
    tracing::info!(target: LOG_TARGET, count = ids.len(), "Removing stale sandbox login helpers");
    if !run_cleanup(&rm_argv(kind, binary, &ids), CLEANUP_WAIT).await {
        tracing::warn!(target: LOG_TARGET, "Removing stale sandbox login helpers failed");
    }
}

/// The helper-private seed file, rewritten before each run.
fn write_home_seed(path: &Path, content: &str) -> Result<(), LoginError> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    let dir = path.parent().context("login helper seed has no parent")?;
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(anyhow::anyhow!(
                "{} is not a directory (a symlink or a file)",
                dir.display()
            )
            .into())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .context("creating the login helper dir")?,
        Err(e) => {
            return Err(anyhow::Error::from(e)
                .context("inspecting the login helper dir")
                .into())
        }
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .context("restricting the login helper dir")?;
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .and_then(|mut file| {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            file.write_all(content.as_bytes())
        })
        .context("writing the login helper seed")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::claude::LOGIN;
    use super::*;
    use crate::session::config::container_config::login_target;
    use crate::session::sandbox_login::test_fake::{bounded, Fake, DEADLINE, MEASURED_URL};
    use tempfile::TempDir;

    const WRONG_LINE: &str = "Login failed: Request failed with status code 400";

    fn code(raw: &str) -> LoginCode {
        LoginCode::parse(raw.to_string()).unwrap()
    }

    fn assert_gone(pid: u32) {
        let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None);
        assert_eq!(
            alive,
            Err(nix::errno::Errno::ESRCH),
            "pid {pid} still exists"
        );
    }

    fn mounts() -> HelperMounts {
        HelperMounts {
            credential: PathBuf::from("/h/.claude/sandbox-v2/.credentials.json"),
            credential_in_container: "/root/.claude/.credentials.json".to_string(),
            home_seed: PathBuf::from("/h/.claude/sandbox-v2/.login-helper/claude.json"),
            home_seed_in_container: "/root/.claude.json".to_string(),
        }
    }

    #[test]
    fn sandbox_login_helper_argv_is_minimal() {
        let name = "aoe-sandbox-login-0123456789abcdef";
        let argv = helper_argv(
            RuntimeKind::Podman,
            "podman",
            "img:tag",
            name,
            &mounts(),
            &LOGIN,
            false,
        )
        .unwrap();
        let label = helper_label(&mounts().credential);
        let hash = label
            .strip_prefix("com.agent-of-empires.sandbox-login-helper=")
            .unwrap();
        assert!(
            hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
            "{label}"
        );
        assert_ne!(
            label,
            helper_label(Path::new("/h/.claude-work/sandbox-v2/.credentials.json")),
            "each shared file has its own label"
        );
        assert_eq!(
            argv,
            [
                "podman",
                "run",
                "--rm",
                "-i",
                "--name",
                name,
                "--label",
                label.as_str(),
                "-v",
                "/h/.claude/sandbox-v2/.credentials.json:/root/.claude/.credentials.json",
                "-v",
                "/h/.claude/sandbox-v2/.login-helper/claude.json:/root/.claude.json",
                "-e",
                "HOME=/root",
                "img:tag",
                "claude",
                "auth",
                "login",
            ]
        );
        for flag in ["-t", "-w", "--network", "-p", "--env-file", "-it"] {
            assert!(!argv.iter().any(|a| a == flag), "{flag}");
        }
        assert_eq!(argv.iter().filter(|a| *a == "-e").count(), 1);
        assert_eq!(argv.iter().filter(|a| *a == "-v").count(), 2);

        let relabeled = helper_argv(
            RuntimeKind::Docker,
            "docker",
            "img:tag",
            name,
            &mounts(),
            &LOGIN,
            true,
        )
        .unwrap();
        let volumes: Vec<&String> = relabeled
            .iter()
            .zip(relabeled.iter().skip(1))
            .filter(|(flag, _)| *flag == "-v")
            .map(|(_, value)| value)
            .collect();
        assert_eq!(volumes.len(), 2);
        assert!(volumes.iter().all(|v| v.ends_with(":z")), "{volumes:?}");

        assert!(matches!(
            helper_argv(
                RuntimeKind::AppleContainer,
                "container",
                "img:tag",
                name,
                &mounts(),
                &LOGIN,
                false
            ),
            Err(LoginError::Unsupported(
                crate::session::SandboxLoginUnsupported
            ))
        ));
        match helper_argv(
            RuntimeKind::Podman,
            "podman",
            "--privileged",
            name,
            &mounts(),
            &LOGIN,
            false,
        ) {
            Err(LoginError::Other(e)) => {
                assert!(e.to_string().contains("cannot start with '-'"), "{e}")
            }
            other => panic!("{other:?}"),
        }
        // `-v` splits on ':', so such a path would mount the wrong place.
        for (credential, home_seed) in [
            ("/h/a:b/sandbox-v2/.credentials.json", "/h/seed/claude.json"),
            ("/h/.credentials.json", "/h/se:ed/claude.json"),
        ] {
            let mounts = HelperMounts {
                credential: PathBuf::from(credential),
                home_seed: PathBuf::from(home_seed),
                ..mounts()
            };
            match helper_argv(
                RuntimeKind::Docker,
                "docker",
                "img:tag",
                name,
                &mounts,
                &LOGIN,
                false,
            ) {
                Err(LoginError::Other(e)) => {
                    assert!(e.to_string().contains("contains ':'"), "{e}")
                }
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            rm_argv(RuntimeKind::Podman, "podman", &[name.to_string()]),
            ["podman", "rm", "-f", "-t", "0", name]
        );
        assert_eq!(
            rm_argv(RuntimeKind::Docker, "docker", &[name.to_string()]),
            ["docker", "rm", "-f", name]
        );
    }

    #[test]
    fn sandbox_login_helper_home_seed_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let seed = tmp.path().join(".login-helper").join("claude.json");
        write_home_seed(&seed, LOGIN.home_seed.content).unwrap();
        assert_eq!(
            std::fs::read_to_string(&seed).unwrap(),
            r#"{"hasCompletedOnboarding":true}"#
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&seed), 0o600);
        assert_eq!(mode(seed.parent().unwrap()), 0o700);

        let planted = TempDir::new().unwrap();
        let linked = tmp.path().join("linked");
        std::os::unix::fs::symlink(planted.path(), &linked).unwrap();
        assert!(write_home_seed(&linked.join("claude.json"), LOGIN.home_seed.content).is_err());
        assert!(!planted.path().join("claude.json").exists());
    }

    /// A second integration (another command, output and credential format) runs the helper
    /// end to end through its descriptor.
    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_runs_a_second_integration() {
        use super::super::fake;
        let tmp = TempDir::new().unwrap();
        let shared = tmp.path().join("sandbox-v2").join(fake::CREDENTIAL_FILE);
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        std::fs::write(&shared, "{}").unwrap();
        let script = r#"echo "starting"; echo "SIGNIN https://example.test/device"; IFS= read -r code; case "$code" in good*) printf TOKEN:9999999999999 > "$CRED"; exit 0 ;; *) echo "BAD CODE"; exec sleep 3600 ;; esac"#;
        let argv = |script: &str| {
            vec![
                "/usr/bin/env".to_string(),
                format!("CRED={}", shared.display()),
                "/bin/sh".to_string(),
                "-c".to_string(),
                script.to_string(),
            ]
        };

        let helper = bounded(LoginHelper::start_with(
            &fake::LOGIN,
            argv(script),
            shared.clone(),
            None,
            HelperTimeouts::default(),
        ))
        .await
        .unwrap();
        assert_eq!(helper.url(), "https://example.test/device");
        bounded(helper.submit_code(code("good-code")))
            .await
            .unwrap();
        let content = read_shared_credential(&shared).unwrap();
        assert_eq!(content.as_deref(), Some("TOKEN:9999999999999"));
        assert!(fake::LOGIN.usable(content.as_deref()));
        assert!(
            !LOGIN.usable(content.as_deref()),
            "not a login of the other integration"
        );

        std::fs::write(&shared, "{}").unwrap();
        let helper = bounded(LoginHelper::start_with(
            &fake::LOGIN,
            argv(script),
            shared.clone(),
            None,
            HelperTimeouts::default(),
        ))
        .await
        .unwrap();
        match bounded(helper.submit_code(code("wrong"))).await {
            Err(LoginError::Failed { message }) => assert_eq!(message, "BAD CODE"),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_happy_path() {
        let fake = Fake::new();
        let helper = fake.start(false).await.unwrap();
        assert_eq!(helper.url(), MEASURED_URL);
        assert_eq!(helper.id.len(), 16);
        assert!(helper.id.bytes().all(|b| b.is_ascii_hexdigit()));
        bounded(helper.submit_code(code("good-code#good-state")))
            .await
            .unwrap();
        let content = read_shared_credential(&fake.shared).unwrap();
        assert!(LOGIN.usable(content.as_deref()));
        assert!(helper.is_finished());
        assert!(fake.cleaned().exists(), "cleanup runs after every exit");
        assert!(matches!(
            bounded(helper.submit_code(code("good-code#good-state"))).await,
            Err(LoginError::Gone)
        ));
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_wrong_code_ends_the_helper() {
        let fake = Fake::new();
        let helper = fake.start(false).await.unwrap();
        match bounded(helper.submit_code(code("wrong-AAAA#BBBB"))).await {
            Err(LoginError::Failed { message }) => {
                assert!(message.contains(WRONG_LINE), "{message}");
                assert!(message.ends_with("(exit 1)"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert!(helper.is_finished());
        assert!(matches!(
            bounded(helper.submit_code(code("wrong-AAAA#BBBB"))).await,
            Err(LoginError::Gone)
        ));
    }

    /// The fake prints the code and the URL back on stdout, the error on stderr.
    async fn echo_flow(fake: &Fake) {
        let helper = fake.start(false).await.unwrap();
        let message = match bounded(helper.submit_code(code("echo-AAAA#BBBB"))).await {
            Err(LoginError::Failed { message }) => message,
            other => panic!("{other:?}"),
        };
        assert!(message.contains(WRONG_LINE), "{message}");
        for leak in [
            "echo-AAAA",
            "BBBB",
            MEASURED_URL,
            "SAMPLEstate",
            "SAMPLEchallenge",
        ] {
            assert!(!message.contains(leak), "{leak} leaked: {message}");
        }
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_failure_message_never_contains_the_code() {
        echo_flow(&Fake::new()).await;
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_exit_without_credential_fails() {
        let fake = Fake::new();
        let helper = fake.start(false).await.unwrap();
        match bounded(helper.submit_code(code("lie"))).await {
            Err(LoginError::Failed { message }) => {
                assert_eq!(message, SUCCESS_WITHOUT_CREDENTIAL)
            }
            other => panic!("{other:?}"),
        }

        // `--force` over a usable credential: exit 0 without a write is no new login.
        let fake = Fake::new();
        let expires = crate::time::Timestamp::now().as_millis() + 3_600_000;
        std::fs::write(
            &fake.shared,
            crate::session::sandbox_login::claude::fixtures::usable(expires as u64),
        )
        .unwrap();
        let helper = fake.start(false).await.unwrap();
        match bounded(helper.submit_code(code("lie"))).await {
            Err(LoginError::Failed { message }) => {
                assert_eq!(message, SUCCESS_WITHOUT_NEW_CREDENTIAL)
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_no_url() {
        let fake = Fake::new();
        let argv = [
            "sh",
            "-c",
            "printf 'Error: getaddrinfo EAI_AGAIN claude.ai\\n' >&2; exit 1",
        ]
        .map(str::to_string)
        .to_vec();
        let result = bounded(LoginHelper::start_with(
            &LOGIN,
            argv,
            fake.shared.clone(),
            fake.cleanup(),
            HelperTimeouts::default(),
        ))
        .await;
        match result {
            Err(LoginError::NoUrl { output }) => {
                assert!(
                    output.contains("Error: getaddrinfo EAI_AGAIN claude.ai"),
                    "{output}"
                );
                assert!(output.ends_with("(exit 1)"), "{output}");
            }
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("a URL was found"),
        }
        assert!(fake.cleaned().exists());
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_total_timeout_kills_and_cleans_up() {
        let fake = Fake::new();
        let helper = fake
            .start_timed(
                true,
                HelperTimeouts {
                    url: Duration::from_secs(5),
                    after_code: Duration::from_secs(5),
                    total: Duration::from_secs(1),
                    ..HelperTimeouts::default()
                },
            )
            .await
            .unwrap();
        assert!(matches!(bounded(helper.ended()).await, LoginError::Timeout));
        assert!(fake.cleaned().exists());
        assert_gone(helper.pid.unwrap());
        assert!(matches!(
            bounded(helper.submit_code(code("good-code#good-state"))).await,
            Err(LoginError::Gone)
        ));
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_url_timeout() {
        let url_after = |url: u64, total: u64| HelperTimeouts {
            url: Duration::from_millis(url),
            total: Duration::from_millis(total),
            ..HelperTimeouts::default()
        };
        // (case, output before hanging, timeouts): a link without its line end is never taken.
        for (case, prints, timeouts) in [
            ("silent", "", url_after(200, 600_000)),
            ("total deadline first", "", url_after(5_000, 300)),
            (
                "link without newline",
                r#"printf "visit: %s" "$URL";"#,
                url_after(300, 600_000),
            ),
            (
                "half a link",
                r#"printf "visit: %s" "$(printf %s "$URL" | cut -c1-200)";"#,
                url_after(300, 600_000),
            ),
        ] {
            let fake = Fake::new();
            let pid_file = fake.tmp.path().join("pid");
            let argv = vec![
                "/usr/bin/env".to_string(),
                format!("URL={MEASURED_URL}"),
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "echo $$ > '{}'; {prints} exec sleep 3600",
                    pid_file.display()
                ),
            ];
            let result = bounded(LoginHelper::start_with(
                &LOGIN,
                argv,
                fake.shared.clone(),
                fake.cleanup(),
                timeouts,
            ))
            .await;
            assert!(
                matches!(result, Err(LoginError::Timeout)),
                "{case}: {:?}",
                result.err()
            );
            assert!(fake.cleaned().exists(), "{case}");
            let pid = std::fs::read_to_string(&pid_file).unwrap();
            assert_gone(pid.trim().parse().unwrap());
        }
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_a_rejected_code_fails_at_once_and_kills_the_client() {
        // The long after-code timeout must not be what ends this: the client keeps running.
        let timeouts = HelperTimeouts {
            after_code: Duration::from_secs(60),
            ..HelperTimeouts::default()
        };
        let fake = Fake::new();
        let helper = fake.start_timed(true, timeouts).await.unwrap();
        let pid = helper.pid.unwrap();
        let result = bounded(helper.submit_code(code("invalid-AAAA#BBBB"))).await;
        match result {
            Err(LoginError::Failed { message }) => {
                assert!(message.contains("Invalid code"), "{message}");
                assert!(!message.contains("invalid-AAAA"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert!(fake.cleaned().exists());
        assert_gone(pid);
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_after_code_timeout_checks_the_credential() {
        let timeouts = HelperTimeouts {
            after_code: Duration::from_millis(300),
            ..HelperTimeouts::default()
        };
        // (code, expected): the client wrote a credential but never exited, or wrote none.
        for (raw, logged_in) in [("late-AAAA#BBBB", true), ("hang", false)] {
            let fake = Fake::new();
            let helper = fake.start_timed(true, timeouts).await.unwrap();
            let pid = helper.pid.unwrap();
            let result = bounded(helper.submit_code(code(raw))).await;
            if logged_in {
                result.unwrap();
            } else {
                assert!(matches!(result, Err(LoginError::Timeout)), "{result:?}");
            }
            assert!(fake.cleaned().exists(), "{raw}");
            assert_gone(pid);
        }
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_dropped_while_waiting_kills_and_cleans_up() {
        let fake = Fake::new();
        let helper = fake.start(true).await.unwrap();
        let pid = helper.pid.unwrap();
        drop(helper);
        // The lock is released only after the kill and the cleanup.
        let next = bounded(async {
            loop {
                match LoginHelper::start_with(
                    &LOGIN,
                    fake.argv(true),
                    fake.shared.clone(),
                    None,
                    HelperTimeouts::default(),
                )
                .await
                {
                    Err(LoginError::Busy) => tokio::time::sleep(Duration::from_millis(20)).await,
                    other => break other,
                }
            }
        })
        .await
        .unwrap();
        assert!(fake.cleaned().exists());
        assert_gone(pid);
        bounded(next.cancel()).await;
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_sweep_stays_in_its_root() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let shared = |dir: &str| tmp.path().join(dir).join("sandbox-v2/.credentials.json");
        let (a, b) = (shared(".claude"), shared(".claude-work"));
        let hash = |p: &Path| helper_label(p).rsplit('=').next().unwrap().to_string();
        // A fake runtime: `ps --filter label=<key>=<hash>` lists the ids stored under the
        // hash, a bare `label=<key>` filter matches every helper, `rm` records its arguments.
        let runtime_dir = tmp.path().join("runtime");
        let ids = runtime_dir.join("ids");
        std::fs::create_dir_all(&ids).unwrap();
        std::fs::write(ids.join(hash(&a)), "helper-a\n").unwrap();
        std::fs::write(ids.join(hash(&b)), "helper-b\n").unwrap();
        let log = runtime_dir.join("rm.log");
        let script = runtime_dir.join("podman");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
case "$1" in
  ps) filter=${{4#label=}}
      case "$filter" in
        *=*) cat '{ids}'/"${{filter##*=}}" 2>/dev/null ;;
        *) cat '{ids}'/* ;;
      esac ;;
  rm) shift; echo "$@" >> '{log}' ;;
esac
"#,
                ids = ids.display(),
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let binary: &'static str = Box::leak(script.display().to_string().into_boxed_str());
        let runtime = crate::containers::ContainerRuntime {
            base: crate::containers::runtime_base::RuntimeBase {
                binary,
                ..crate::containers::runtime_base::RuntimeBase::PODMAN
            },
            kind: RuntimeKind::Podman,
        };

        // A's helper is live: its login lock is held.
        let _live_a = LoginLock::try_acquire(&a).unwrap();
        assert!(matches!(
            sweep_stale_helpers(&runtime, &a).await,
            Err(LoginError::Busy)
        ));
        sweep_stale_helpers(&runtime, &b).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "-f -t 0 helper-b\n",
            "only B's helper is removed"
        );
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_cancel_kills() {
        let fake = Fake::new();
        let helper = fake.start(true).await.unwrap();
        assert!(!helper.is_finished());
        bounded(helper.cancel()).await;
        assert!(helper.is_finished());
        assert!(fake.cleaned().exists());
        assert_gone(helper.pid.unwrap());
        assert!(matches!(
            bounded(helper.ended()).await,
            LoginError::Cancelled
        ));
    }

    async fn start_cleaning_with(
        fake: &Fake,
        cleanup: &str,
        timeouts: HelperTimeouts,
    ) -> Arc<LoginHelper> {
        bounded(LoginHelper::start_with(
            &LOGIN,
            fake.argv(true),
            fake.shared.clone(),
            Some(vec!["sh".into(), "-c".into(), cleanup.into()]),
            timeouts,
        ))
        .await
        .unwrap()
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_a_cancel_says_how_far_the_removal_got() {
        let quick = HelperTimeouts {
            cleanup: Duration::from_millis(300),
            ..HelperTimeouts::default()
        };
        // (cleanup command, what the cancel reports)
        for (cleanup, expected) in [
            ("true", Retired::Removed),
            // The client ended and the lock is free, but the container may remain.
            ("exit 1", Retired::Left),
            ("sleep 5", Retired::Left),
        ] {
            let fake = Fake::new();
            let helper = start_cleaning_with(&fake, cleanup, quick).await;
            assert_eq!(bounded(helper.cancel()).await, expected, "{cleanup}");
            assert!(helper.is_finished(), "{cleanup}");
        }
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_a_cancel_that_runs_out_of_wait_keeps_its_ownership() {
        let fake = Fake::new();
        let helper = start_cleaning_with(
            &fake,
            "sleep 2",
            HelperTimeouts {
                cleanup: Duration::from_secs(5),
                retire: Duration::from_millis(300),
                ..HelperTimeouts::default()
            },
        )
        .await;
        assert_eq!(bounded(helper.cancel()).await, Retired::Pending);
        assert!(!helper.is_finished(), "still removing");
        assert!(
            matches!(fake.start(true).await, Err(LoginError::Busy)),
            "the login lock is still held"
        );
        // A later cancel finds it done.
        bounded(helper.ended()).await;
        assert_eq!(bounded(helper.cancel()).await, Retired::Removed);
    }

    /// A code and a last-lease release meeting: whichever comes first wins whole.
    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_release_and_submit_never_split_an_exchange() {
        // Release first: the login is gone, a late code finds that and no one joins it.
        let fake = Fake::new();
        let helper = fake.start(true).await.unwrap();
        assert_eq!(bounded(helper.release(None)).await, Some(Retired::Removed));
        assert!(matches!(
            bounded(helper.submit_code(code("good-code#good-state"))).await,
            Err(LoginError::Gone)
        ));
        assert!(helper.join(None).is_none());

        // Submit first: the release leaves the exchange alone, and so does a later join.
        let fake = Fake::new();
        let helper = fake.start(true).await.unwrap();
        let lease = helper.join(None).unwrap();
        let submitting = {
            let helper = Arc::clone(&helper);
            tokio::spawn(async move { helper.submit_code(code("good-code#good-state")).await })
        };
        let result = bounded(async {
            while !helper.is_submitting() {
                tokio::task::yield_now().await;
            }
            assert_eq!(helper.release(Some(&lease)).await, None);
            assert!(helper.join(None).is_none());
            submitting.await.unwrap()
        })
        .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(helper.outcome(), Some(true));
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_a_code_queued_behind_the_lock_survives_a_release() {
        let fake = Fake::new();
        let helper = fake.start(true).await.unwrap();
        // The lock is taken, as a cancel in progress holds it.
        let holder = helper.submit.lock().await;
        let submitting = {
            let helper = Arc::clone(&helper);
            tokio::spawn(async move { helper.submit_code(code("good-code#good-state")).await })
        };
        tokio::task::yield_now().await;
        assert_eq!(helper.release(None).await, None, "the lock is taken");
        drop(holder);
        let result = bounded(submitting).await.unwrap();
        assert!(result.is_ok(), "{result:?}");
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_ended_by_client_exit_redacts_the_link() {
        let fake = Fake::new();
        let script = r#"printf 'visit: %s\n' "$URL"; printf 'crashed\n' >&2; exit 4"#;
        let argv = [
            "/usr/bin/env",
            &format!("URL={MEASURED_URL}"),
            "/bin/sh",
            "-c",
            script,
        ]
        .map(str::to_string)
        .to_vec();
        let helper = bounded(LoginHelper::start_with(
            &LOGIN,
            argv,
            fake.shared.clone(),
            fake.cleanup(),
            HelperTimeouts::default(),
        ))
        .await
        .unwrap();
        match bounded(helper.ended()).await {
            LoginError::Failed { message } => {
                assert!(message.contains("crashed"), "{message}");
                assert!(message.ends_with("(exit 4)"), "{message}");
                for leak in [MEASURED_URL, "SAMPLEstate", "SAMPLEchallenge"] {
                    assert!(!message.contains(leak), "{leak} leaked: {message}");
                }
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_second_start_is_busy() {
        let fake = Fake::new();
        let first = fake.start(false).await.unwrap();
        assert!(matches!(fake.start(false).await, Err(LoginError::Busy)));
        bounded(first.submit_code(code("good-code#good-state")))
            .await
            .unwrap();
        let next = fake.start(true).await.unwrap();
        bounded(next.cancel()).await;
    }

    #[tokio::test]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_does_not_hold_the_config_lock() {
        let fake = Fake::new();
        let helper = fake.start(true).await.unwrap();
        let shared = fake.shared.clone();
        let locked = tokio::task::spawn_blocking(move || {
            crate::hooks::with_config_lock_policy(
                &shared,
                "lock",
                crate::hooks::SymlinkPolicy::Never,
                || Ok(()),
            )
        });
        tokio::time::timeout(Duration::from_secs(2), locked)
            .await
            .expect("the config lock is free while a helper waits")
            .unwrap()
            .unwrap();
        bounded(helper.cancel()).await;
    }

    /// Every helper test shares the `sandbox_login_helper` key: helper events emitted on
    /// other test threads while this capture runs can leave its callsites disabled.
    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_logs_no_secrets() {
        let capture = crate::session::test_support::LogCapture::start();
        let fake = Fake::new();
        echo_flow(&fake).await;
        let helper = fake.start(false).await.unwrap();
        bounded(helper.submit_code(code("good-code#good-state")))
            .await
            .unwrap();
        let logs = capture.contents();
        assert!(logs.contains("Sandbox login helper started"), "{logs}");
        assert!(logs.contains("Sandbox login helper exited"), "{logs}");
        for leak in [
            "echo-AAAA",
            "good-code",
            "good-state",
            "BBBB",
            MEASURED_URL,
            "oauth/authorize",
            "SAMPLEstate",
            "SAMPLEchallenge",
        ] {
            assert!(!logs.contains(leak), "{leak} leaked: {logs}");
        }
    }

    /// A credential path `-v` cannot mount is reported before the sweep or any image work, so a
    /// failing pull never hides it.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_helper_start_names_an_unmountable_path_before_touching_the_runtime() {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, calls) =
            crate::session::test_support::probing_container_runtime(home.path());
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
            c.session
                .custom_agents
                .insert("colon".to_string(), "claude".to_string());
            c.session
                .agent_config_dir
                .insert("colon".to_string(), "~/.claude:x".to_string());
        })
        .unwrap();
        let profile = crate::session::config::effective_profile("");
        let error = LoginHelper::start(&profile, "colon", None, false)
            .await
            .err()
            .expect("an unmountable path refuses the login");
        assert!(error.to_string().contains("contains ':'"), "{error}");
        let logged = std::fs::read_to_string(&calls).unwrap_or_default();
        assert_eq!(logged, "", "the runtime was called: {logged}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_helper_start_refuses_outside_separate_login() {
        let home = crate::session::test_support::isolate_app_dir();
        let profile = crate::session::config::effective_profile("");
        assert!(matches!(
            LoginHelper::start(&profile, "claude", None, false).await,
            Err(LoginError::NotSeparateLogin)
        ));
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
        })
        .unwrap();
        let shared = login_target(&profile, "claude").unwrap().credential;
        assert!(shared.starts_with(home.path()));
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            + 3_600_000;
        std::fs::write(
            &shared,
            crate::session::sandbox_login::claude::fixtures::usable(expires_at as u64),
        )
        .unwrap();
        assert!(matches!(
            LoginHelper::start(&profile, "claude", None, false).await,
            Err(LoginError::AlreadyLoggedIn)
        ));
    }

    /// The already-logged-in check reads the credential under the login lock: while a login
    /// holds the lock the credential is still changing, so a second start is `Busy` and never
    /// judges (or begins a login on) a file that login is about to write.
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_helper_start_checks_the_credential_under_the_login_lock() {
        let _home = crate::session::test_support::isolate_app_dir();
        let profile = crate::session::config::effective_profile("");
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
        })
        .unwrap();
        let shared = login_target(&profile, "claude").unwrap().credential;
        std::fs::create_dir_all(shared.parent().unwrap()).unwrap();
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            + 3_600_000;
        std::fs::write(
            &shared,
            crate::session::sandbox_login::claude::fixtures::usable(expires_at as u64),
        )
        .unwrap();

        let held = LoginLock::try_acquire(&shared).unwrap();
        for force in [false, true] {
            assert!(
                matches!(
                    LoginHelper::start(&profile, "claude", None, force).await,
                    Err(LoginError::Busy)
                ),
                "force={force}: a login in progress holds the lock"
            );
        }
        drop(held);
        assert!(matches!(
            LoginHelper::start(&profile, "claude", None, false).await,
            Err(LoginError::AlreadyLoggedIn)
        ));
    }

    /// The login lock is taken before the image pull: a cancel in the pull ends it at once
    /// and lets the next start take the lock, instead of waiting out the pull.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_helper_a_cancel_during_the_image_pull_releases_the_lock() {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, calls) =
            crate::session::test_support::hanging_pull_container_runtime(home.path());
        let profile = crate::session::config::effective_profile("");
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
            c.sandbox.container_runtime = crate::session::config::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let start = tokio::spawn({
            let (profile, cancel) = (profile.clone(), cancel.clone());
            async move {
                LoginHelper::start_admitted(&profile, "claude", None, true, &cancel, &|spawn| {
                    spawn()
                })
                .await
                .map(|_| ())
            }
        });
        // The pull is under way, with the lock held.
        tokio::time::timeout(DEADLINE, async {
            while !std::fs::read_to_string(&calls)
                .unwrap_or_default()
                .contains("pull")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the image pull started");
        let shared = login_target(&profile, "claude").unwrap().credential;
        assert!(matches!(
            LoginLock::try_acquire(&shared),
            Err(LoginError::Busy)
        ));

        cancel.cancel();

        let ended = tokio::time::timeout(DEADLINE, start)
            .await
            .expect("the cancel ends the start well before the pull would")
            .unwrap();
        assert!(matches!(ended, Err(LoginError::Cancelled)), "{ended:?}");
        LoginLock::try_acquire(&shared).expect("the lock is free for the next start");
    }

    /// The pre-start sweep of stale helpers runs under the login lock and can wait out a
    /// runtime call: a cancel while the listing is blocked ends the start and frees the lock.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_helper_a_cancel_during_the_stale_sweep_releases_the_lock() {
        let home = crate::session::test_support::isolate_app_dir();
        let (_runtime, calls) =
            crate::session::test_support::hanging_listing_container_runtime(home.path());
        let profile = crate::session::config::effective_profile("");
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
            c.sandbox.container_runtime = crate::session::config::ContainerRuntimeName::Docker;
        })
        .unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let start = tokio::spawn({
            let (profile, cancel) = (profile.clone(), cancel.clone());
            async move {
                LoginHelper::start_admitted(&profile, "claude", None, true, &cancel, &|spawn| {
                    spawn()
                })
                .await
                .map(|_| ())
            }
        });
        // The listing is under way, with the lock held.
        tokio::time::timeout(DEADLINE, async {
            while !std::fs::read_to_string(&calls)
                .unwrap_or_default()
                .contains("ps")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the stale sweep started its listing");
        let shared = login_target(&profile, "claude").unwrap().credential;
        assert!(matches!(
            LoginLock::try_acquire(&shared),
            Err(LoginError::Busy)
        ));

        cancel.cancel();

        let ended = tokio::time::timeout(DEADLINE, start)
            .await
            .expect("the cancel ends the start well before the listing would")
            .unwrap();
        assert!(matches!(ended, Err(LoginError::Cancelled)), "{ended:?}");
        LoginLock::try_acquire(&shared).expect("the lock is free for the next start");
    }

    /// Apple Container cannot run the helper: the login refuses with the setting's message
    /// before it creates or reads anything, even with a usable credential or `--force`.
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_helper_start_refuses_on_apple_container() {
        let home = crate::session::test_support::isolate_app_dir();
        let profile = crate::session::config::effective_profile("");
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
            c.sandbox.container_runtime =
                crate::session::config::ContainerRuntimeName::AppleContainer;
        })
        .unwrap();
        for force in [false, true] {
            let error = LoginHelper::start(&profile, "claude", None, force)
                .await
                .err()
                .expect("refused");
            assert!(
                matches!(error, LoginError::Unsupported(_)),
                "{force}: {error:?}"
            );
            assert_eq!(
                error.to_string(),
                "sandbox.shared_credential is separate_login, which is not supported with Apple Container; use host_seed or Docker/Podman"
            );
        }
        let shared = login_target(&profile, "claude").unwrap().credential;
        assert!(shared.starts_with(home.path()));
        assert!(!shared.exists(), "nothing was created");
    }

    /// The target is resolved before the runtime is checked: an agent without a sandbox
    /// login is told so on Apple Container too, not given the Apple refusal.
    #[tokio::test]
    #[serial_test::serial]
    async fn sandbox_login_helper_start_names_a_tool_without_login_on_apple_container() {
        let _home = crate::session::test_support::isolate_app_dir();
        let profile = crate::session::config::effective_profile("");
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
            c.sandbox.container_runtime =
                crate::session::config::ContainerRuntimeName::AppleContainer;
        })
        .unwrap();
        let error = LoginHelper::start(&profile, "codex", None, false)
            .await
            .err()
            .expect("refused");
        assert!(
            matches!(error, LoginError::Other(_)),
            "not the Apple refusal: {error:?}"
        );
        assert_eq!(error.to_string(), "codex has no sandbox login");
    }

    /// A wrapper agent (own `agent_config_dir`, detected as claude) is gated on its own
    /// file: status and start read that file, and the login of that tool releases it.
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_wrapper_agent_gate_status_and_login_share_one_file() {
        use crate::session::config::container_config::{sandbox_login_status, SandboxLoginStatus};

        let (_hg, _, _base) = crate::hooks::test_support::BaseGuard::ready();
        let home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
            c.session
                .custom_agents
                .insert("claude-personal".to_string(), "claude".to_string());
            c.session
                .agent_detect_as
                .insert("claude-personal".to_string(), "claude".to_string());
            c.session.agent_config_dir.insert(
                "claude-personal".to_string(),
                "~/.claude-personal".to_string(),
            );
        })
        .unwrap();
        let profile = crate::session::config::effective_profile("");
        let wrapper = login_target(&profile, "claude-personal")
            .unwrap()
            .credential;
        let plain = login_target(&profile, "claude").unwrap().credential;
        assert_eq!(
            wrapper,
            home.path()
                .join(".claude-personal/sandbox-v2/.credentials.json")
        );
        assert_ne!(wrapper, plain);

        let mut session = crate::session::Instance::new("wrapper", "/tmp/aoe-login-wrapper");
        session.tool = "claude-personal".to_string();
        session.command = "claude".to_string();
        session.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "aoe-login-wrapper".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        assert!(session.ensure_sandbox_login().is_err(), "held");
        assert_eq!(
            sandbox_login_status(&profile, "claude-personal", None),
            SandboxLoginStatus::Needed
        );

        // A usable login for plain claude does not release, nor does it answer `--check`.
        std::fs::create_dir_all(plain.parent().unwrap()).unwrap();
        let expires_at = crate::time::Timestamp::now().as_millis() + 3_600_000;
        std::fs::write(
            &plain,
            crate::session::sandbox_login::claude::fixtures::usable(expires_at as u64),
        )
        .unwrap();
        assert_eq!(
            sandbox_login_status(&profile, "claude", None),
            SandboxLoginStatus::Ok {
                refresh_expires_at: None
            }
        );
        assert_eq!(
            sandbox_login_status(&profile, "claude-personal", None),
            SandboxLoginStatus::Needed
        );
        assert!(session.ensure_sandbox_login().is_err(), "still held");

        // The helper fills the file a start for that tool resolves.
        let fake = Fake::at(TempDir::new().unwrap(), wrapper.clone());
        let helper = fake.start(false).await.unwrap();
        bounded(helper.submit_code(code("good-code#good-state")))
            .await
            .unwrap();
        assert_eq!(
            sandbox_login_status(&profile, "claude-personal", None),
            SandboxLoginStatus::Ok {
                refresh_expires_at: None
            }
        );
        assert!(session.ensure_sandbox_login().is_ok(), "released");
        // `start` reads the wrapper's file, not plain claude's, now emptied.
        std::fs::write(&plain, "{}").unwrap();
        assert!(matches!(
            LoginHelper::start(&profile, "claude-personal", None, false).await,
            Err(LoginError::AlreadyLoggedIn)
        ));
    }

    /// `custom_agents.personal = "codex"` with `agent_command_override.personal = "claude"`
    /// launches claude: the gate, `--check`, `start` and the sweep all read that tool's file.
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_command_override_target_is_the_one_the_gate_reads() {
        use crate::session::config::container_config::{sandbox_login_status, SandboxLoginStatus};

        let (_hg, _, _base) = crate::hooks::test_support::BaseGuard::ready();
        let home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
            c.session
                .custom_agents
                .insert("personal".to_string(), "codex".to_string());
            c.session
                .agent_command_override
                .insert("personal".to_string(), "claude".to_string());
            c.session
                .agent_config_dir
                .insert("personal".to_string(), "~/.claude-personal".to_string());
        })
        .unwrap();
        let profile = crate::session::config::effective_profile("");
        let target = home
            .path()
            .join(".claude-personal/sandbox-v2/.credentials.json");

        // What the builder gives a session of this tool: the override as its command.
        let mut session = crate::session::Instance::new("override", "/tmp/aoe-login-override");
        session.tool = "personal".to_string();
        session.command = "claude".to_string();
        session.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "aoe-login-override".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        assert!(session.ensure_sandbox_login().is_err(), "held");

        assert_eq!(
            login_target(&profile, "personal").map(|t| t.credential),
            Some(target.clone())
        );
        assert_eq!(
            sandbox_login_status(&profile, "personal", None),
            SandboxLoginStatus::Needed,
            "not `not applicable`"
        );

        let fake = Fake::at(TempDir::new().unwrap(), target.clone());
        let helper = fake.start(false).await.unwrap();
        bounded(helper.submit_code(code("good-code#good-state")))
            .await
            .unwrap();
        assert!(session.ensure_sandbox_login().is_ok(), "released");
        assert!(matches!(
            LoginHelper::start(&profile, "personal", None, false).await,
            Err(LoginError::AlreadyLoggedIn)
        ));
    }

    /// A tool the profile runs as Codex, with its own `agent_config_dir`, whose session was
    /// created with `command_override = "claude"`: the gate reads the file of that launch.
    /// `login --tool personal --command claude` reaches the same file, `--tool personal`
    /// alone still resolves the profile's command.
    #[tokio::test]
    #[serial_test::serial]
    #[serial_test::serial(hook_base)]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_command_flag_targets_the_file_of_a_session_command_override() {
        use crate::session::config::container_config::{
            login_target_with_command, sandbox_login_status, SandboxLoginStatus,
        };

        let (_hg, _, _base) = crate::hooks::test_support::BaseGuard::ready();
        let home = crate::session::test_support::isolate_app_dir();
        crate::session::config::update_config(|c| {
            c.sandbox.shared_credential = SharedCredentialMode::SeparateLogin;
            c.session
                .custom_agents
                .insert("personal".to_string(), "codex".to_string());
            c.session
                .agent_config_dir
                .insert("personal".to_string(), "~/.codex-personal".to_string());
        })
        .unwrap();
        let profile = crate::session::config::effective_profile("");
        let target = home
            .path()
            .join(".codex-personal/sandbox-v2/.credentials.json");

        let mut session = crate::session::Instance::new("override", "/tmp/aoe-login-command");
        session.tool = "personal".to_string();
        session.command = "claude".to_string();
        session.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".to_string(),
            container_name: "aoe-login-command".to_string(),
            extra_env: None,
            custom_instruction: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            container_workdir: None,
            workspace_root_identity: None,
        });
        let held = session.ensure_sandbox_login().unwrap_err();
        assert_eq!(held.command.as_deref(), Some("claude"));

        assert_eq!(
            login_target_with_command(&profile, "personal", Some("claude")).map(|t| t.credential),
            Some(target.clone()),
            "--command resolves the file of the gate"
        );
        assert!(
            login_target(&profile, "personal").is_none(),
            "--tool alone resolves the profile's command, Codex, which has no login"
        );
        assert_eq!(
            sandbox_login_status(&profile, "personal", Some("claude")),
            SandboxLoginStatus::Needed
        );
        assert_eq!(
            sandbox_login_status(&profile, "personal", None),
            SandboxLoginStatus::NotApplicable
        );
        assert!(matches!(
            LoginHelper::start(&profile, "personal", None, false).await,
            Err(LoginError::Other(_))
        ));

        let fake = Fake::at(TempDir::new().unwrap(), target.clone());
        let helper = fake.start(false).await.unwrap();
        bounded(helper.submit_code(code("good-code#good-state")))
            .await
            .unwrap();
        assert!(session.ensure_sandbox_login().is_ok(), "released");
        assert!(matches!(
            LoginHelper::start(&profile, "personal", Some("claude"), false).await,
            Err(LoginError::AlreadyLoggedIn)
        ));
    }

    /// Holds the credential config lock on a std thread for at most `hold`, or until the
    /// returned sender fires. Returns once the lock is held; the thread yields whether the
    /// sender, not the timeout, released it.
    fn hold_credential_lock(
        shared: PathBuf,
        hold: Duration,
    ) -> (std::thread::JoinHandle<bool>, std::sync::mpsc::Sender<()>) {
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            crate::hooks::with_config_lock_policy(
                &shared,
                "lock",
                crate::hooks::SymlinkPolicy::Never,
                || {
                    acquired_tx.send(()).unwrap();
                    Ok(release_rx.recv_timeout(hold).is_ok())
                },
            )
            .unwrap()
        });
        acquired_rx
            .recv_timeout(DEADLINE)
            .expect("the credential lock was taken");
        (holder, release_tx)
    }

    fn median(samples: &mut [Duration]) -> Duration {
        samples.sort();
        samples[samples.len() / 2]
    }

    /// Run with `cargo nextest run --run-ignored only --no-capture`: how late a Tokio worker
    /// runs while the credential lock is held elsewhere.
    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial(sandbox_login_helper)]
    #[ignore = "measurement, not a check"]
    async fn sandbox_login_measure_worker_lateness_under_credential_lock() {
        const TICK: Duration = Duration::from_millis(10);
        const ITERATIONS: usize = 30;
        let mut latency = Vec::new();
        let mut lateness = Vec::new();
        for _ in 0..ITERATIONS {
            let fake = Fake::new();
            let helper = fake.start(false).await.unwrap();
            let (holder, _release) =
                hold_credential_lock(fake.shared.clone(), Duration::from_millis(500));
            let max_late = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let ticker = {
                let max_late = max_late.clone();
                tokio::spawn(async move {
                    let mut interval = tokio::time::interval(TICK);
                    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    interval.tick().await;
                    let mut last = tokio::time::Instant::now();
                    let _ = ready_tx.send(());
                    loop {
                        interval.tick().await;
                        let now = tokio::time::Instant::now();
                        let late = (now - last).saturating_sub(TICK);
                        max_late.fetch_max(late.as_micros() as u64, Ordering::Relaxed);
                        last = now;
                    }
                })
            };
            ready_rx.await.unwrap();
            let started = std::time::Instant::now();
            bounded(helper.submit_code(code("good-code#good-state")))
                .await
                .unwrap();
            latency.push(started.elapsed());
            ticker.abort();
            holder.join().unwrap();
            lateness.push(Duration::from_micros(max_late.load(Ordering::Relaxed)));
        }
        println!(
            "helper operation latency median: {:?}",
            median(&mut latency)
        );
        let median_late = median(&mut lateness);
        println!("max tick lateness per iteration, median: {median_late:?}");
        println!(
            "max tick lateness per iteration, p99: {:?}",
            lateness[(lateness.len() * 99).div_ceil(100) - 1]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    #[serial_test::serial(sandbox_login_helper)]
    async fn sandbox_login_credential_lock_contention_does_not_stall_the_runtime() {
        let fake = Fake::new();
        let helper = fake.start(false).await.unwrap();
        // The watchdog frees the lock if the test fails, so the stalled runtime recovers.
        let (holder, release) = hold_credential_lock(fake.shared.clone(), Duration::from_secs(2));
        let probe = tokio::spawn(async {
            let started = std::time::Instant::now();
            tokio::time::sleep(Duration::from_millis(50)).await;
            started.elapsed()
        });
        let submit = tokio::spawn(async move {
            helper
                .submit_code(code("good-code#good-state"))
                .await
                .map(|()| helper)
        });
        let elapsed = probe.await.unwrap();
        let waiting_on_the_lock = !submit.is_finished();
        let _ = release.send(());
        let released_by_the_test = holder.join().unwrap();
        bounded(submit).await.unwrap().unwrap();
        assert!(
            released_by_the_test && waiting_on_the_lock,
            "the lock was not held while the submission waited on it"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "a timer 50 ms out fired after {elapsed:?}: the lock wait stalled the runtime"
        );
    }
}
