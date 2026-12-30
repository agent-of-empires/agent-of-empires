//! The locks that keep `aoe serve`, `aoe migrate` and recovery apart.

use anyhow::{Context, Result};

use super::status::{daemon_status, DaemonStatus};

/// Held by a foreground `aoe serve` for its lifetime and by `aoe migrate` for its run,
/// so the two never overlap. The OS drops it with the process.
#[derive(Debug)]
pub struct ServeLock {
    _file: std::fs::File,
}

pub fn try_lock_serve() -> Result<Option<ServeLock>> {
    try_lock_serve_at(&crate::session::get_app_dir()?.join("serve.lock"))
}

pub fn try_lock_serve_at(path: &std::path::Path) -> Result<Option<ServeLock>> {
    use fs2::FileExt as _;
    let directory =
        crate::session::AnchoredDir::open(path.parent().context("Serve lock has no parent")?)?;
    let (file, _) = directory.open_lock(path.file_name().context("Serve lock has no name")?)?;
    crate::process::validate_recovery_file(&file)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(ServeLock { _file: file })),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub fn with_inactive_serve_state<T>(
    transaction: &crate::daemon::lifecycle::Transaction,
    serve: Option<&ServeLock>,
    operation: impl FnOnce(&ServeLock) -> Result<T>,
) -> Result<T> {
    let owned;
    let serve = match serve {
        Some(serve) => serve,
        None => {
            owned = try_lock_serve()?
                .context("A daemon or migration owns serve.lock; recovery refused")?;
            &owned
        }
    };
    let _lifetime = transaction
        .try_lifetime()?
        .context("A daemon still owns its lifetime; recovery refused")?;
    let _state = lock_serve_state_for_recovery()?;
    anyhow::ensure!(
        daemon_status() == DaemonStatus::Absent,
        "Existing daemon identity is live or ambiguous; recovery refused"
    );
    operation(serve)
}

/// Separate from the lifetime lock a running server holds, which this state is
/// published and cleared under. Publishers hold it from before spawning until the pid
/// and launch files are written; cleanup holds it across its ownership check and deletion.
pub fn lock_serve_state() -> Result<std::fs::File> {
    use fs2::FileExt as _;
    let root = crate::session::AnchoredDir::open(&crate::session::get_app_dir()?)?;
    let (file, path) = root.open_lock("serve.state.lock".as_ref())?;
    crate::process::validate_recovery_file(&file)?;
    file.lock_exclusive()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

/// Never waits for a publisher. Cleanup must not hold up the next lifecycle transition.
pub fn try_lock_serve_state() -> Result<Option<std::fs::File>> {
    use fs2::FileExt as _;
    let root = crate::session::AnchoredDir::open(&crate::session::get_app_dir()?)?;
    let (file, _) = root.open_lock("serve.state.lock".as_ref())?;
    crate::process::validate_recovery_file(&file)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn lock_serve_state_for_recovery() -> Result<std::fs::File> {
    use fs2::FileExt as _;
    let root = crate::session::AnchoredDir::open(&crate::session::get_app_dir()?)?;
    let (file, path) = root.open_lock("serve.state.lock".as_ref())?;
    crate::process::validate_recovery_file(&file)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(file),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            anyhow::bail!(
                "Serve-state publisher owns {}; recovery refused without changing authority",
                path.display()
            )
        }
        Err(error) => Err(error).with_context(|| {
            format!(
                "Acquiring recovery serve-state exclusion {}",
                path.display()
            )
        }),
    }
}
