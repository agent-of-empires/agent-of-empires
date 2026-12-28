use std::fs::File;
use std::future::Future;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::LazyLock;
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

/// Whether [`startup_row`] reports. Off outside the startup repair, because the maintenance
/// loop runs the same per-row work and would hide a stuck start.
static REPORT_ROWS: AtomicBool = AtomicBool::new(false);

/// Reports startup progress until dropped, so that whoever waits for this Daemon can tell a
/// slow start from a stuck one.
pub struct StartupProgress(());

impl StartupProgress {
    pub fn begin() -> Self {
        report_progress();
        Self(())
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
        if let Ok(path) = lock_path(PROGRESS_FILE) {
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
        match crate::process::process_birth_identity(pid) {
            Ok(Some(birth)) => format!("{pid} {} {}", birth.start_id, birth.boot_id),
            _ => pid.to_string(),
        }
    });
    let written = lock_path(PROGRESS_FILE)
        .and_then(|path| Ok(std::fs::write(path, format!("{} {step}", *REPORTER))?));
    if let Err(error) = written {
        tracing::debug!(target: "serve.lifecycle", %error, "could not report startup progress");
    }
}

pub fn startup_progress() -> Option<String> {
    std::fs::read_to_string(lock_path(PROGRESS_FILE).ok()?).ok()
}

/// The process that last reported startup progress, if it still runs. A killed one leaves its
/// report behind, and its PID can then belong to any process.
pub fn starting_process() -> Option<(u32, CapturedProcess)> {
    let report = startup_progress()?;
    let mut fields = report.split_whitespace();
    let pid = fields.next()?.parse().ok()?;
    let birth = ProcessBirthIdentity {
        start_id: fields.next()?.to_owned(),
        boot_id: fields.next()?.to_owned(),
    };
    Some((pid, CapturedProcess::capture(pid, &birth).ok()??))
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
