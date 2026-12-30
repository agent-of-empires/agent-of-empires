use std::fs::File;
use std::future::Future;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fs2::FileExt;

use crate::process::{CapturedProcess, ProcessBirthIdentity};

pub struct Transaction(File);

#[derive(Debug, thiserror::Error)]
#[error("Daemon lifecycle is busy; retry after the current transition finishes")]
pub struct TransactionBusy;

pub struct Lifetime {
    _file: File,
}

const PROGRESS_FILE: &str = "startup.progress";
/// Names the start that a stop reached.
const STOP_FILE: &str = "startup.stop";

/// The start that this process reports, and the [`namespace`] it reports in.
static ATTEMPT: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));

/// Whether [`startup_row`] reports. Off outside the startup repair, because the maintenance
/// loop runs the same per-row work and would hide a stuck start.
static REPORT_ROWS: AtomicBool = AtomicBool::new(false);

/// Reports startup progress until dropped, so that whoever waits for this Daemon can tell a
/// slow start from a stuck one.
pub struct StartupProgress {
    /// Stays the same when a launcher hands its start to the detached Daemon.
    attempt: String,
}

impl StartupProgress {
    pub fn begin() -> Self {
        Self::report(uuid::Uuid::new_v4().to_string())
    }

    /// Takes over the start `attempt` from its launcher. `None` if a stop reached it first.
    pub fn resume(attempt: String) -> Option<Self> {
        let _admitted = admit(&attempt)?;
        Some(Self::report(attempt))
    }

    fn report(attempt: String) -> Self {
        *ATTEMPT.lock().unwrap_or_else(PoisonError::into_inner) = (attempt.clone(), namespace());
        report_progress();
        Self { attempt }
    }

    pub fn attempt(&self) -> &str {
        &self.attempt
    }

    /// Call between startup steps.
    pub fn step(&self) {
        report_progress();
    }

    /// Runs `repair` with [`startup_row`] reporting.
    pub async fn rows<T>(&self, repair: impl Future<Output = T>) -> T {
        REPORT_ROWS.store(true, Ordering::Relaxed);
        let repaired = repair.await;
        REPORT_ROWS.store(false, Ordering::Relaxed);
        repaired
    }
}

impl Drop for StartupProgress {
    fn drop(&mut self) {
        // A process that took the start over reports for itself.
        let own = std::process::id().to_string();
        let taken_over = startup_progress()
            .is_some_and(|report| report.split_whitespace().nth(1) != Some(own.as_str()));
        if let (false, Ok(path)) = (taken_over, lock_path(PROGRESS_FILE)) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Call once per row of a repair loop that startup runs.
pub fn startup_row() {
    if REPORT_ROWS.load(Ordering::Relaxed) {
        report_progress();
    }
}

fn report_progress() {
    static STEP: AtomicU64 = AtomicU64::new(1);
    let step = STEP.fetch_add(1, Ordering::Relaxed);
    static REPORTER: LazyLock<String> = LazyLock::new(|| {
        let pid = std::process::id();
        reporter(
            pid,
            crate::process::process_birth_identity(pid).ok().flatten(),
        )
    });
    let start = ATTEMPT.lock().unwrap_or_else(PoisonError::into_inner);
    let report = format!("{} {} {} {step}", start.0, *REPORTER, start.1);
    let written = lock_path(PROGRESS_FILE).and_then(|path| Ok(std::fs::write(path, report)?));
    if let Err(error) = written {
        tracing::debug!(target: "serve.lifecycle", %error, "could not report startup progress");
    }
}

/// The process fields of a report. A missing birth identity matches no process.
pub(super) fn reporter(pid: u32, birth: Option<ProcessBirthIdentity>) -> String {
    match birth {
        Some(birth) => format!("{pid} {} {}", birth.start_id, birth.boot_id),
        None => format!("{pid} - -"),
    }
}

/// Tells this app dir on this machine from a copy of it.
fn namespace() -> String {
    crate::session::get_app_dir()
        .and_then(|app_dir| super::serve_files::namespace_scope(&app_dir))
        .unwrap_or_else(|_| "-".into())
}

/// Whether the start report names `pid` without proving that it wrote it, here, as the process
/// born at `birth`. Such a process must not be signalled.
pub fn startup_report_disowns(pid: u32, birth: &ProcessBirthIdentity) -> bool {
    let Some(report) = startup_progress() else {
        return false;
    };
    let mut fields = report.split_whitespace().skip(1);
    if fields.next() != Some(pid.to_string().as_str()) {
        return false;
    }
    let own = [&birth.start_id, &birth.boot_id, &namespace()];
    !fields.take(own.len()).eq(own.map(String::as_str))
}

pub fn startup_progress() -> Option<String> {
    std::fs::read_to_string(lock_path(PROGRESS_FILE).ok()?).ok()
}

/// Orders a stop against the takeover and the readiness of a start. Held for a moment only.
pub struct Admission {
    _lock: Option<File>,
}

/// `None` while another process holds the report, which only `wait` waits out.
fn startup_guard(wait: bool) -> Option<Admission> {
    let locked = open_lock("startup.lock").and_then(|file| {
        if wait {
            file.lock_exclusive()?;
        } else {
            file.try_lock_exclusive()?;
        }
        Ok(file)
    });
    match locked {
        Ok(file) => Some(Admission { _lock: Some(file) }),
        Err(error)
            if !wait
                && error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock) =>
        {
            None
        }
        Err(error) => {
            tracing::warn!(target: "serve.lifecycle", %error, "could not lock the startup report");
            Some(Admission { _lock: None })
        }
    }
}

fn unless_stopped(guard: Admission, attempt: &str) -> Option<Admission> {
    let stopped = lock_path(STOP_FILE).and_then(|path| Ok(std::fs::read_to_string(path)?));
    (!stopped.is_ok_and(|stopped| stopped == attempt)).then_some(guard)
}

/// `None` once a stop reached the start `attempt`.
pub fn admit(attempt: &str) -> Option<Admission> {
    unless_stopped(startup_guard(true)?, attempt)
}

/// [`admit`] without waiting: the outer `None` means that the report is held.
pub fn try_admit(attempt: &str) -> Option<Option<Admission>> {
    startup_guard(false).map(|guard| unless_stopped(guard, attempt))
}

/// Marks the reported start as stopped. A missing birth-matched handle leaves the stop unconfirmed
/// and grants no authority to signal the PID or stop its recorded service.
pub fn stop_starting_process() -> Option<(u32, Option<CapturedProcess>)> {
    stop_starting_process_with(|| {})
}

pub(super) fn stop_starting_process_with(
    before_capture: impl FnOnce(),
) -> Option<(u32, Option<CapturedProcess>)> {
    let _guard = startup_guard(true)?;
    let report = startup_progress()?;
    let mut fields = report.split_whitespace();
    let attempt = fields.next()?;
    let pid = fields.next()?.parse().ok()?;
    let birth = ProcessBirthIdentity {
        start_id: fields.next()?.to_owned(),
        boot_id: fields.next()?.to_owned(),
    };
    // A report copied with its app dir names a process of the original.
    if fields.next()? != namespace() {
        return None;
    }
    let marked = lock_path(STOP_FILE).and_then(|path| Ok(std::fs::write(path, attempt)?));
    if let Err(error) = marked {
        tracing::warn!(target: "serve.lifecycle", %error, "could not mark the start as stopped");
    }
    before_capture();
    Some((pid, CapturedProcess::capture(pid, &birth).ok().flatten()))
}

/// Resolves once `progress` has not changed for `limit`.
pub async fn stalled(limit: Duration, mut progress: impl FnMut() -> Option<String>) {
    let mut seen = progress();
    let mut deadline = tokio::time::Instant::now() + limit;
    loop {
        let recheck = tokio::time::Instant::now() + Duration::from_secs(1);
        tokio::time::sleep_until(deadline.min(recheck)).await;
        let current = progress();
        if current != seen {
            seen = current;
            deadline = tokio::time::Instant::now() + limit;
        } else if tokio::time::Instant::now() >= deadline {
            return;
        }
    }
}

fn lock_path(name: &str) -> Result<std::path::PathBuf> {
    let socket = super::host_transport::local_socket_path()?;
    let parent = socket.parent().context("Daemon socket has no directory")?;
    super::host_transport::prepare_runtime_directory(parent)?;
    Ok(parent.join(name))
}

fn open_lock(name: &str) -> Result<File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(lock_path(name)?)?;
    let meta = file.metadata()?;
    anyhow::ensure!(
        meta.is_file()
            && meta.uid() == nix::unistd::geteuid().as_raw()
            && meta.mode() & 0o777 == 0o600
            && meta.nlink() == 1,
        "Unsafe daemon lock file"
    );
    Ok(file)
}

impl Transaction {
    /// Daemon mutations must not wait here: the transition may be waiting for
    /// that same daemon to exit.
    pub fn try_acquire() -> Result<Self> {
        let file = open_lock("transaction.lock")?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Self(file)),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                Err(TransactionBusy.into())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Bound synchronous TUI actions so lifecycle transitions cannot freeze the UI.
    pub(crate) fn acquire_blocking_for(wait: Duration) -> Result<Self> {
        let file = open_lock("transaction.lock")?;
        let deadline = Instant::now() + wait;
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(Self(file)),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    anyhow::ensure!(
                        Instant::now() < deadline,
                        "the aoe serve daemon is starting, restarting or stopping and holds the \
                         daemon lifecycle lock; retry this command in a moment"
                    );
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub async fn acquire() -> Result<Self> {
        let file = open_lock("transaction.lock")?;
        let locked = async {
            loop {
                match file.try_lock_exclusive() {
                    Ok(()) => return Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(error) => return Err(anyhow::Error::from(error)),
                }
            }
        };
        tokio::select! {
            biased;
            locked = locked => locked?,
            () = stalled(Duration::from_secs(60), startup_progress) => {
                anyhow::bail!("Daemon lifecycle transaction timed out")
            }
        }
        Ok(Self(file))
    }

    pub fn receive() -> Result<Self> {
        let file = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        let expected = open_lock("transaction.lock")?.metadata()?;
        let received = file.metadata()?;
        anyhow::ensure!(
            received.dev() == expected.dev() && received.ino() == expected.ino(),
            "Missing daemon transaction handoff"
        );
        file.try_lock_exclusive()
            .context("Invalid daemon transaction handoff")?;
        crate::process::detach_daemon_stdin()?;
        Ok(Self(file))
    }

    pub fn handoff(&self) -> Result<std::process::Stdio> {
        Ok(self.0.try_clone()?.into())
    }

    pub fn lifetime(&self) -> Result<Lifetime> {
        self.try_lifetime()?
            .context("A daemon already owns this namespace")
    }

    pub fn try_lifetime(&self) -> Result<Option<Lifetime>> {
        let file = open_lock("lifetime.lock")?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Lifetime { _file: file })),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}
