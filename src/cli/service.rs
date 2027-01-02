//! `aoe service` command implementation: install the Daemon as a login service.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

use crate::cli::serve::{daemon_status, DaemonStatus};
use crate::process::service::{BuildNamespace, ServiceBackend, ServiceDefinition};
use crate::session::config::effective_profile;

const SERVICE_LOG: &str = "service.log";
const RECORD_FILE: &str = "service.json";
const RECORD_SCHEMA: u32 = 1;
const STAGED_UNIT_FILE: &str = "service.staged";

#[derive(Args)]
pub struct ServiceArgs {
    #[command(subcommand)]
    pub command: ServiceCommands,
}

#[derive(Subcommand)]
pub enum ServiceCommands {
    /// Install and start the Daemon as a login service (launchd on macOS, systemd on Linux)
    Install(InstallArgs),
    /// Stop and remove the Daemon login service
    Uninstall(UninstallArgs),
    /// Show whether the Daemon login service is installed and running
    Status(StatusArgs),
}

#[derive(Args)]
pub struct InstallArgs {
    /// The aoe executable the service runs [default: this executable]
    #[arg(long, value_name = "PATH")]
    pub binary: Option<PathBuf>,
    /// Write the unit file without loading or starting it
    #[arg(long)]
    pub no_start: bool,
    /// Replace a service definition at the install path that `aoe service install` did not create
    #[arg(long)]
    pub adopt: bool,
}

#[derive(Args)]
pub struct UninstallArgs {
    /// Remove a service definition that `aoe service install` did not create
    #[arg(long)]
    pub adopt: bool,
}

#[derive(Args)]
pub struct StatusArgs {
    /// Print the status as JSON
    #[arg(long)]
    pub json: bool,
}

/// The service identity chosen at install time, kept so later status and
/// uninstall calls do not depend on the current default profile.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct ServiceRecord {
    schema: u32,
    platform: String,
    namespace: String,
    profile: String,
    is_default_profile: bool,
    name: String,
    unit_path: PathBuf,
    binary: PathBuf,
    /// Whether the manager owns the Daemon lifecycle. A `--no-start` definition
    /// is staged only, but still blocks Client autostart so a manager child
    /// cannot race a Client into starting an unmanaged Daemon.
    supervised: bool,
}

struct ServicePaths {
    home: PathBuf,
    xdg_config_base: PathBuf,
    app_dir: PathBuf,
    path_env: Option<String>,
    namespace: BuildNamespace,
    current_exe: Option<PathBuf>,
}

impl ServicePaths {
    fn from_env() -> Result<Self> {
        let home = dirs::home_dir().context("Cannot find home directory")?;
        let xdg_config_base = crate::session::xdg_config_base()?;
        let app_dir = crate::session::get_app_dir()?;
        Ok(Self {
            home,
            xdg_config_base,
            app_dir,
            path_env: std::env::var("PATH").ok().filter(|path| !path.is_empty()),
            namespace: BuildNamespace::current(),
            current_exe: std::env::current_exe().ok(),
        })
    }

    fn record_path(&self) -> PathBuf {
        self.app_dir.join(RECORD_FILE)
    }
}

struct InstalledIdentity {
    name: String,
    unit_path: PathBuf,
    file_exists: bool,
}

enum ResolvedService {
    Managed(InstalledIdentity),
    Unmanaged { name: String, unit_path: PathBuf },
    None,
}

#[derive(Debug)]
struct StatusOutcome {
    platform: &'static str,
    name: String,
    unit_path: PathBuf,
    installed: bool,
    active: bool,
}

fn backend() -> Result<Box<dyn ServiceBackend>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(
            crate::process::macos_service::MacosBackend::system(),
        ))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(
            crate::process::linux_service::LinuxBackend::system(),
        ))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        bail!("aoe service supports macOS and Linux only")
    }
}

#[tracing::instrument(target = "cli.service", skip_all)]
pub async fn run(profile: &str, command: ServiceCommands) -> Result<()> {
    let paths = ServicePaths::from_env()?;
    let backend = backend()?;
    let target_profile = effective_profile(profile);
    let default_profile = effective_profile("");
    match command {
        ServiceCommands::Install(args) => {
            // Take the service-operation lock before the lifecycle lock so a
            // second install waits here instead of holding the lifecycle lock
            // that the first install's manager child needs.
            let operation = ServiceOperationLock::acquire(&paths)?;
            // Hold the lifecycle lock across the daemon probe, the ownership
            // reservation and the record write, so a Client cannot start an
            // unmanaged Daemon before the manager owns this profile. Release it
            // before waiting for the service manager.
            let reservation = crate::daemon::lifecycle::Transaction::acquire().await?;
            let daemon = tokio::task::spawn_blocking(daemon_status).await?;
            install_with_reserved(
                &*backend,
                &paths,
                &target_profile,
                &default_profile,
                &args,
                daemon,
                InstallGuards {
                    reservation: Some(reservation),
                    _operation: operation,
                },
            )
        }
        ServiceCommands::Uninstall(args) => {
            let operation = ServiceOperationLock::acquire(&paths)?;
            uninstall_with_reserved(
                &*backend,
                &paths,
                &target_profile,
                &default_profile,
                &args,
                operation,
            )
            .map(|_| ())
        }
        ServiceCommands::Status(args) => {
            status_command(&*backend, &paths, &target_profile, &default_profile, &args)
        }
    }
}

#[cfg(test)]
fn install_with(
    backend: &dyn ServiceBackend,
    paths: &ServicePaths,
    profile: &str,
    default_profile: &str,
    args: &InstallArgs,
    daemon: DaemonStatus,
) -> Result<()> {
    let operation = ServiceOperationLock::acquire(paths)?;
    install_with_reserved(
        backend,
        paths,
        profile,
        default_profile,
        args,
        daemon,
        InstallGuards {
            reservation: None,
            _operation: operation,
        },
    )
}

/// Lock guards for the install steps, dropped in order: the lifecycle
/// reservation first, then the service-operation lock.
struct InstallGuards {
    reservation: Option<crate::daemon::lifecycle::Transaction>,
    _operation: ServiceOperationLock,
}

/// Serializes install and uninstall from identity resolution through manager
/// calls and cleanup, without holding the Daemon lifecycle lock while the
/// manager starts its child.
struct ServiceOperationLock(std::fs::File);

/// Serializes a manager child's supervision reservation with a Client's
/// admission decision and spawn, so a Client cannot read `supervised=false`
/// and spawn an unmanaged Daemon after the manager child started.
pub(crate) struct ServiceAdmissionLock {
    _file: std::fs::File,
}

impl ServiceAdmissionLock {
    pub(crate) fn acquire() -> Result<Self> {
        let paths = ServicePaths::from_env()?;
        Self::acquire_in(&paths.app_dir)
    }

    fn acquire_for_record(record_path: &Path) -> Result<Self> {
        let parent = record_path
            .parent()
            .context("service record path has no parent directory")?;
        Self::acquire_in(parent)
    }

    fn acquire_in(app_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(app_dir)
            .with_context(|| format!("creating {}", app_dir.display()))?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(app_dir.join("service-admission.lock"))
            .with_context(|| "opening the service admission lock")?;
        fs2::FileExt::lock_exclusive(&file).context("locking service admission")?;
        Ok(Self { _file: file })
    }
}

impl ServiceOperationLock {
    fn acquire(paths: &ServicePaths) -> Result<Self> {
        use fs2::FileExt as _;
        std::fs::create_dir_all(&paths.app_dir)
            .with_context(|| format!("creating {}", paths.app_dir.display()))?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(paths.app_dir.join("service.lock"))
            .with_context(|| format!("opening {}", paths.app_dir.join("service.lock").display()))?;
        file.lock_exclusive()
            .context("locking the service operation")?;
        Ok(Self(file))
    }
}

impl Drop for ServiceOperationLock {
    fn drop(&mut self) {
        _ = fs2::FileExt::unlock(&self.0);
    }
}

/// The directory entry that was at the unit path before install replaced it.
/// The original bytes are kept on disk next to the unit before replacement so
/// rollback can rename them back even when the filesystem has no free space.
enum PreviousUnit {
    Absent,
    File { backup: PathBuf },
    Symlink { backup: PathBuf },
}

impl PreviousUnit {
    fn backup(&self) -> Option<&Path> {
        match self {
            Self::Absent => None,
            Self::File { backup } | Self::Symlink { backup } => Some(backup),
        }
    }
}

fn capture_previous_unit(path: &Path) -> Result<PreviousUnit> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target =
                std::fs::read_link(path).with_context(|| format!("reading {}", path.display()))?;
            let backup = create_backup_symlink(path, &target)?;
            Ok(PreviousUnit::Symlink { backup })
        }
        Ok(metadata) if metadata.file_type().is_file() => {
            let contents =
                std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            let backup = write_temp_sibling(path, "backup", &contents)?;
            Ok(PreviousUnit::File { backup })
        }
        Ok(_) => bail!(
            "Refusing to replace {}: it is not a file or symlink.",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(PreviousUnit::Absent),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn create_backup_symlink(path: &Path, target: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .context("destination path has no parent directory")?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("destination path has no file name")?;
    loop {
        let candidate = parent.join(format!(
            ".{file_name}.{}.{}.backup",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match std::os::unix::fs::symlink(target, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", candidate.display()))
            }
        }
    }
}

fn restore_previous_unit(path: &Path, previous: &PreviousUnit) -> Result<()> {
    match previous {
        PreviousUnit::Absent => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
        },
        PreviousUnit::File { backup } | PreviousUnit::Symlink { backup } => {
            std::fs::rename(backup, path)
                .with_context(|| format!("restoring {} from {}", path.display(), backup.display()))
        }
    }
}

fn discard_previous_unit_backup(previous: &PreviousUnit) {
    if let Some(backup) = previous.backup() {
        _ = std::fs::remove_file(backup);
    }
}

/// Removes a fresh install's definition and reservation after a failed start,
/// restoring a definition that adoption replaced, and keeping the record when
/// the definition cannot be removed.
fn rollback_fresh_install(
    backend: &dyn ServiceBackend,
    unit_path: &Path,
    record_path: &Path,
    previous: &PreviousUnit,
) -> Result<()> {
    restore_previous_unit(unit_path, previous)?;
    match std::fs::remove_file(record_path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("removing {}", record_path.display()))
        }
    }
    backend.reload()
}

fn install_with_reserved(
    backend: &dyn ServiceBackend,
    paths: &ServicePaths,
    profile: &str,
    default_profile: &str,
    args: &InstallArgs,
    daemon: DaemonStatus,
    guards: InstallGuards,
) -> Result<()> {
    let InstallGuards {
        reservation,
        _operation,
    } = guards;
    ensure_install_profile(&paths.app_dir, profile)?;
    let namespace = paths.namespace;
    let record_path = paths.record_path();
    // Hold record admission from the existing-record read through the write so
    // a manager child cannot mark this record supervised in between.
    let admission = ServiceAdmissionLock::acquire_for_record(&record_path)?;
    let existing_record = read_record(&record_path, backend, namespace)?;
    if let Some(record) = &existing_record {
        if record.profile != profile {
            bail!(
                "A login service is already installed for profile '{}' ({}). Remove it with `aoe -p {} service uninstall` first.",
                record.profile,
                record.name,
                record.profile
            );
        }
    }

    // Keep the installed identity stable when the default profile changes.
    let (name, unit_path, is_default_profile) = match &existing_record {
        Some(record) => (
            record.name.clone(),
            record.unit_path.clone(),
            record.is_default_profile,
        ),
        None => {
            let is_default = profile == default_profile;
            (
                backend.name(namespace, profile, is_default),
                backend.unit_path(
                    namespace,
                    profile,
                    is_default,
                    &paths.home,
                    &paths.xdg_config_base,
                ),
                is_default,
            )
        }
    };
    match classify_unit(backend, &unit_path, &paths.app_dir)? {
        UnitEntry::Unmanaged if !args.adopt => bail!(
            "Refusing to replace {}: it was not created by `aoe service install`. Remove it or pass --adopt to replace it.",
            unit_path.display()
        ),
        _ => {}
    }

    match daemon {
        DaemonStatus::Absent => {}
        DaemonStatus::Verified(pid) => {
            let managed_running =
                existing_record.is_some() && backend.is_active(&name).unwrap_or(false);
            if !managed_running {
                bail!(
                    "A Daemon is already running (process {pid}) and holds this app directory. Stop it with `aoe serve --stop`, then run `aoe service install` again."
                );
            }
        }
        DaemonStatus::Unverified => {
            bail!(
                "A Daemon may already be running and holds this app directory. Stop it with `aoe serve --stop`, then run `aoe service install` again."
            );
        }
    }

    let binary = resolve_service_binary_in(
        args.binary.as_deref(),
        paths.current_exe.as_deref(),
        &std::env::current_dir().context("Cannot read the current directory")?,
    )?;
    let earlier_supervised = existing_record
        .as_ref()
        .is_some_and(|record| record.supervised);
    // Resolve the launch mode before the reservation so a Web-disabled
    // configuration writes a definition the Daemon can actually start.
    let core_only = login_service_core_only()?;
    let definition = ServiceDefinition {
        namespace,
        profile: profile.to_string(),
        is_default_profile,
        binary: binary.clone(),
        home: paths.home.clone(),
        log_path: paths.app_dir.join(SERVICE_LOG),
        path_env: paths.path_env.clone(),
        xdg_config_home: Some(paths.xdg_config_base.display().to_string()),
        run_at_load: if args.no_start {
            earlier_supervised
        } else {
            true
        },
        core_only,
    };
    backend.check_job_origin(&name, &unit_path, args.adopt)?;
    let earlier_supervised = existing_record
        .as_ref()
        .is_some_and(|record| record.supervised);
    let rendered = backend.render(&definition);
    let record = ServiceRecord {
        schema: RECORD_SCHEMA,
        platform: backend.platform_name().to_string(),
        namespace: namespace.as_str().to_string(),
        profile: profile.to_string(),
        is_default_profile,
        name: name.clone(),
        unit_path: unit_path.clone(),
        binary,
        supervised: if args.no_start {
            earlier_supervised
        } else {
            true
        },
    };
    let staged_path = paths.app_dir.join(STAGED_UNIT_FILE);
    if args.no_start {
        // Stage outside the manager's load path so a staged definition cannot
        // be started until an applying install publishes and reserves it.
        // Persist the ownership reservation before the staged definition exists.
        write_record_locked(&record_path, &record)?;
        if let Err(error) = write_atomic(&staged_path, rendered.as_bytes()) {
            match &existing_record {
                None => {
                    _ = std::fs::remove_file(&record_path);
                }
                Some(previous) => {
                    _ = write_record_locked(&record_path, previous);
                }
            }
            return Err(error);
        }
        drop(admission);
        drop(reservation);
        println!(
            "Staged the {} service {} for {}",
            backend.platform_name(),
            name,
            unit_path.display()
        );
        println!(
            "Not started (--no-start). Run `aoe service install` again to publish and activate it."
        );
        return Ok(());
    }
    let previous_unit = capture_previous_unit(&unit_path)?;
    // Persist the ownership reservation before the definition exists, so a
    // failed record write never leaves a RunAtLoad job that no record covers.
    write_record_locked(&record_path, &record)?;
    if let Err(error) = write_atomic(&unit_path, rendered.as_bytes()) {
        match &existing_record {
            None => {
                _ = restore_previous_unit(&unit_path, &previous_unit);
                _ = std::fs::remove_file(&record_path);
            }
            Some(previous) => {
                _ = write_record_locked(&record_path, previous);
            }
        }
        discard_previous_unit_backup(&previous_unit);
        return Err(error);
    }
    drop(admission);
    drop(reservation);
    println!(
        "Installed the {} service {} at {}",
        backend.platform_name(),
        name,
        unit_path.display()
    );
    // Keep the definition and supervision for a retry or uninstall: the
    // manager may already start the service at login, and a concurrent retry
    // may now own the same identity. Roll back only when no login start or
    // job can remain; an uncertain start keeps the record until the manager
    // confirms there is no running or pending job.
    if let Err(failure) = backend.load(&name, &unit_path, args.adopt) {
        let login_start_remains =
            !matches!(backend.scheduled_at_login(&name, &unit_path), Ok(false));
        let job_remains = failure.start_attempted()
            && !matches!(backend.has_running_or_pending_job(&name), Ok(false));
        if !login_start_remains && !job_remains {
            let rollback = match &existing_record {
                None => rollback_fresh_install(backend, &unit_path, &record_path, &previous_unit),
                Some(previous) if !previous.supervised => {
                    restore_previous_unit(&unit_path, &previous_unit)
                        .and_then(|()| write_record(&record_path, previous))
                }
                Some(_) => Ok(()),
            };
            if let Err(rollback_error) = rollback {
                let backup = previous_unit
                    .backup()
                    .map(|path| {
                        format!(
                            " The previous service definition is preserved at {}.",
                            path.display()
                        )
                    })
                    .unwrap_or_default();
                return Err(anyhow::anyhow!(
                    "{}\n\nThe service definition could not be rolled back ({rollback_error:#}).{backup}",
                    failure.into_error()
                ));
            }
        }
        if login_start_remains || job_remains {
            discard_previous_unit_backup(&previous_unit);
        }
        return Err(failure.into_error());
    }
    discard_previous_unit_backup(&previous_unit);
    _ = std::fs::remove_file(&staged_path);
    println!("Started the aoe daemon as a login service. Check it with `aoe service status`.");
    Ok(())
}

#[cfg(test)]
fn uninstall_with(
    backend: &dyn ServiceBackend,
    paths: &ServicePaths,
    profile: &str,
    default_profile: &str,
    args: &UninstallArgs,
) -> Result<bool> {
    let operation = ServiceOperationLock::acquire(paths)?;
    uninstall_with_reserved(backend, paths, profile, default_profile, args, operation)
}

fn uninstall_with_reserved(
    backend: &dyn ServiceBackend,
    paths: &ServicePaths,
    profile: &str,
    default_profile: &str,
    args: &UninstallArgs,
    _operation: ServiceOperationLock,
) -> Result<bool> {
    let resolved = resolve_service(backend, paths, profile, default_profile)?;
    let identity = match resolved {
        ResolvedService::None => {
            println!("No aoe daemon login service is installed.");
            return Ok(false);
        }
        ResolvedService::Unmanaged { name, unit_path } => {
            if !args.adopt {
                bail!(
                    "Refusing to remove {}: it was not created by `aoe service install`. Remove it with your service manager or pass --adopt to remove it.",
                    unit_path.display()
                );
            }
            InstalledIdentity {
                name,
                unit_path,
                file_exists: true,
            }
        }
        ResolvedService::Managed(identity) => identity,
    };

    // Only stop the manager job when the recorded definition file still
    // exists, so we never stop a manual job that merely shares the recorded
    // name. However, when the file has been externally removed we still
    // attempt to stop the managed job so uninstall does not leave a
    // running Daemon. If the job cannot be stopped, retain the record
    // and report the issue.
    backend.stop_and_disable(&identity.name, &identity.unit_path, args.adopt)?;
    if !matches!(
        classify_unit(backend, &identity.unit_path, &paths.app_dir)?,
        UnitEntry::Absent
    ) {
        std::fs::remove_file(&identity.unit_path)
            .with_context(|| format!("removing {}", identity.unit_path.display()))?;
    }
    let record_path = paths.record_path();
    if record_path.exists() {
        std::fs::remove_file(&record_path)
            .with_context(|| format!("removing {}", record_path.display()))?;
    }
    let staged_path = paths.app_dir.join(STAGED_UNIT_FILE);
    if staged_path.exists() {
        std::fs::remove_file(&staged_path)
            .with_context(|| format!("removing {}", staged_path.display()))?;
    }
    backend.reload()?;
    println!(
        "Removed the aoe daemon login service ({})",
        identity.unit_path.display()
    );
    Ok(true)
}

fn status_with(
    backend: &dyn ServiceBackend,
    paths: &ServicePaths,
    profile: &str,
    default_profile: &str,
) -> Result<StatusOutcome> {
    match resolve_service(backend, paths, profile, default_profile)? {
        ResolvedService::Managed(identity) => {
            backend.check_job_origin(&identity.name, &identity.unit_path, false)?;
            let active = backend.is_active(&identity.name)?;
            Ok(StatusOutcome {
                platform: backend.platform_name(),
                name: identity.name,
                unit_path: identity.unit_path,
                installed: identity.file_exists,
                active,
            })
        }
        ResolvedService::Unmanaged { name, unit_path } => Ok(StatusOutcome {
            platform: backend.platform_name(),
            name,
            unit_path,
            installed: false,
            active: false,
        }),
        ResolvedService::None => Ok(StatusOutcome {
            platform: backend.platform_name(),
            name: backend.name(paths.namespace, profile, profile == default_profile),
            unit_path: backend.unit_path(
                paths.namespace,
                profile,
                profile == default_profile,
                &paths.home,
                &paths.xdg_config_base,
            ),
            installed: false,
            active: false,
        }),
    }
}

fn status_command(
    backend: &dyn ServiceBackend,
    paths: &ServicePaths,
    profile: &str,
    default_profile: &str,
    args: &StatusArgs,
) -> Result<()> {
    let status = status_with(backend, paths, profile, default_profile)?;
    let supervised = read_record(&paths.record_path(), backend, paths.namespace)?
        .is_some_and(|record| record.supervised);
    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "platform": status.platform,
                "name": status.name,
                "unit_path": status.unit_path.display().to_string(),
                "installed": status.installed,
                "active": status.active,
                "supervised": supervised,
            })
        );
    } else if status.installed || status.active {
        println!("Service: {} ({})", status.name, status.unit_path.display());
        println!(
            "State:   {}",
            if status.active { "running" } else { "stopped" }
        );
    } else {
        println!("Service: not installed");
    }
    if !status.installed || !status.active {
        return Err(super::Exit(1).into());
    }
    Ok(())
}

fn resolve_service(
    backend: &dyn ServiceBackend,
    paths: &ServicePaths,
    profile: &str,
    default_profile: &str,
) -> Result<ResolvedService> {
    let namespace = paths.namespace;
    if let Some(record) = read_record(&paths.record_path(), backend, namespace)? {
        if record.profile == profile {
            return Ok(
                match classify_unit(backend, &record.unit_path, &paths.app_dir)? {
                    UnitEntry::Absent => ResolvedService::Managed(InstalledIdentity {
                        name: record.name,
                        unit_path: record.unit_path,
                        file_exists: false,
                    }),
                    UnitEntry::Managed => ResolvedService::Managed(InstalledIdentity {
                        name: record.name,
                        unit_path: record.unit_path,
                        file_exists: true,
                    }),
                    UnitEntry::Unmanaged => ResolvedService::Unmanaged {
                        name: record.name,
                        unit_path: record.unit_path,
                    },
                },
            );
        } else {
            // Record exists but for a different profile; reject before discovery.
            return Ok(ResolvedService::None);
        }
    }

    // Without a record, look only at names this profile could have been
    // installed under. A nondefault profile never claims the current default
    // service, which may belong to another profile.
    let candidates: &[bool] = if profile == default_profile {
        &[false, true]
    } else {
        &[false]
    };
    let mut unmanaged = None;
    for &is_default in candidates {
        let name = backend.name(namespace, profile, is_default);
        let unit_path = backend.unit_path(
            namespace,
            profile,
            is_default,
            &paths.home,
            &paths.xdg_config_base,
        );
        match classify_unit(backend, &unit_path, &paths.app_dir)? {
            UnitEntry::Absent => continue,
            UnitEntry::Managed => {
                return Ok(ResolvedService::Managed(InstalledIdentity {
                    name,
                    unit_path,
                    file_exists: true,
                }));
            }
            UnitEntry::Unmanaged => {
                if unmanaged.is_none() {
                    unmanaged = Some((name, unit_path));
                }
            }
        }
    }
    Ok(match unmanaged {
        Some((name, unit_path)) => ResolvedService::Unmanaged { name, unit_path },
        None => ResolvedService::None,
    })
}

#[derive(Debug, PartialEq)]
enum UnitEntry {
    Absent,
    Managed,
    Unmanaged,
}

/// Classifies the directory entry at `path` without following a symlink, so a
/// dangling or hand-managed link counts as an unmanaged definition.
fn classify_unit(backend: &dyn ServiceBackend, path: &Path, app_dir: &Path) -> Result<UnitEntry> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(UnitEntry::Absent),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    if !metadata.file_type().is_file() {
        return Ok(UnitEntry::Unmanaged);
    }
    let contents =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    if !backend.is_managed(&contents) {
        return Ok(UnitEntry::Unmanaged);
    }
    // A managed definition that embeds another app directory belongs to that
    // installation, not this one.
    if backend
        .managed_app_dir(&contents)
        .is_some_and(|dir| dir != app_dir)
    {
        return Ok(UnitEntry::Unmanaged);
    }
    Ok(UnitEntry::Managed)
}

fn ensure_install_profile(app_dir: &Path, profile: &str) -> Result<()> {
    let known = crate::session::list_profiles_in(app_dir)?;
    if known.is_empty() || known.iter().any(|name| name == profile) {
        return Ok(());
    }
    let shown = profile.escape_debug();
    bail!(
        "Profile '{shown}' does not exist. Create it explicitly with `aoe profile create {shown}` first."
    );
}

fn login_service_core_only() -> Result<bool> {
    let config = crate::session::config::Config::load()?;
    Ok(crate::cli::serve::web_disabled(&config))
}

/// Whether a managed login service owns the Daemon lifecycle for this build
/// namespace. A staged `--no-start` definition is outside the manager's load
/// path and does not block local reads.
#[cfg(test)]
pub(crate) fn service_installed() -> Result<bool> {
    let paths = ServicePaths::from_env()?;
    let backend = backend()?;
    Ok(
        read_record(&paths.record_path(), &*backend, paths.namespace)?
            .is_some_and(|record| record.supervised),
    )
}

/// Whether the manager currently owns a running Daemon: a supervised record
/// exists and the manager still owns its job. Stop refuses only in this case,
/// so a Daemon started manually after the manager stopped its job can be
/// stopped with `aoe serve --stop` or `aoe killall`.
pub(crate) fn service_owns_running_daemon() -> Result<bool> {
    let paths = ServicePaths::from_env()?;
    let backend = backend()?;
    service_owns_running_daemon_with(&*backend, &paths)
}

fn service_owns_running_daemon_with(
    backend: &dyn ServiceBackend,
    paths: &ServicePaths,
) -> Result<bool> {
    let Some(record) = read_record(&paths.record_path(), backend, paths.namespace)? else {
        return Ok(false);
    };
    Ok(record.supervised && backend.job_owned_by_manager(&record.name)?)
}

/// Whether a Client must not start an unmanaged Daemon: a supervised record
/// blocks while the manager still owns its job. A staged `--no-start`
/// definition is outside the manager's load path and does not block, and after
/// the manager stops its job a manual start is allowed and Stop allows it too.
pub(crate) fn service_blocks_unmanaged_start() -> Result<bool> {
    let paths = ServicePaths::from_env()?;
    let backend = backend()?;
    service_blocks_unmanaged_start_with(&*backend, &paths)
}

fn service_blocks_unmanaged_start_with(
    backend: &dyn ServiceBackend,
    paths: &ServicePaths,
) -> Result<bool> {
    let Some(record) = read_record(&paths.record_path(), backend, paths.namespace)? else {
        return Ok(false);
    };
    if !record.supervised {
        return Ok(false);
    }
    backend.job_owned_by_manager(&record.name)
}

/// Refuse a profile rename while a login service definition or staged install
/// belongs to the profile, so the installed definition and record never point
/// at a missing profile.
pub(crate) fn ensure_profile_rename_allowed(profile: &str, new_name: &str) -> Result<()> {
    let paths = ServicePaths::from_env()?;
    let backend = backend()?;
    let Some(record) = read_record(&paths.record_path(), &*backend, paths.namespace)? else {
        return Ok(());
    };
    if record.profile == profile {
        bail!(
            "The login service {} is installed for profile '{}'. Run `aoe -p {} service uninstall`, rename the profile to '{}', then run `aoe -p {} service install` again.",
            record.name,
            profile,
            profile,
            new_name,
            new_name
        );
    }
    Ok(())
}

/// A Daemon that a service manager started records that supervision, so a
/// staged install does not let a Client start an unmanaged Daemon.
pub(crate) fn bind_running_supervision() {
    if let Err(error) = bind_running_supervision_with(crate::process::own_service_name().as_deref())
    {
        tracing::warn!(target: "cli.service", %error, "could not record service supervision");
    }
}

fn bind_running_supervision_with(own_service: Option<&str>) -> Result<()> {
    let Some(own_service) = own_service else {
        return Ok(());
    };
    let paths = ServicePaths::from_env()?;
    let backend = backend()?;
    let record_path = paths.record_path();
    let _admission = ServiceAdmissionLock::acquire_for_record(&record_path)?;
    let Some(mut record) = read_record(&record_path, &*backend, paths.namespace)? else {
        return Ok(());
    };
    if record.supervised || record.name != own_service {
        return Ok(());
    }
    record.supervised = true;
    write_record_locked(&record_path, &record)
}

fn read_record(
    path: &Path,
    backend: &dyn ServiceBackend,
    namespace: BuildNamespace,
) -> Result<Option<ServiceRecord>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Could not read the login service record at {}. Your Sessions are safe. Remove the file or run `aoe service install` again.",
                    path.display()
                )
            })
        }
    };
    let record: ServiceRecord = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "The login service record at {} is unreadable or malformed. Your Sessions are safe. Remove the file or run `aoe service install` again.",
            path.display()
        )
    })?;
    if record.platform != backend.platform_name() || record.namespace != namespace.as_str() {
        return Ok(None);
    }
    Ok(Some(record))
}

fn write_record(path: &Path, record: &ServiceRecord) -> Result<()> {
    let _admission = ServiceAdmissionLock::acquire_for_record(path)?;
    write_record_locked(path, record)
}

fn write_record_locked(path: &Path, record: &ServiceRecord) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(record).context("encoding the service record")?;
    write_atomic(path, &bytes)
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_temp_sibling(path: &Path, tag: &str, contents: &[u8]) -> Result<PathBuf> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let parent = path
        .parent()
        .context("destination path has no parent directory")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("destination path has no file name")?;
    let (temp, mut file) = loop {
        let candidate = parent.join(format!(
            ".{file_name}.{}.{}.{tag}.tmp",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", candidate.display()))
            }
        }
    };
    let result = file
        .write_all(contents)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("writing {}", temp.display()));
    if let Err(error) = result {
        _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    Ok(temp)
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let temp = write_temp_sibling(path, "write", contents)?;
    let result =
        std::fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()));
    if result.is_err() {
        _ = std::fs::remove_file(&temp);
    }
    result
}

fn resolve_service_binary_in(
    explicit: Option<&Path>,
    current_exe: Option<&Path>,
    cwd: &Path,
) -> Result<PathBuf> {
    let binary = match explicit {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => cwd.join(path),
        None => {
            let exe = current_exe
                .context("Cannot locate the running aoe executable. Pass --binary PATH.")?;
            stable_install_path(exe)
        }
    };
    if !binary.is_file() {
        bail!(
            "The service executable does not exist: {}. Check the path and try again.",
            binary.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let metadata =
            std::fs::metadata(&binary).with_context(|| format!("reading {}", binary.display()))?;
        if metadata.permissions().mode() & 0o111 == 0 {
            bail!(
                "The service executable is not executable: {}. Run `chmod +x` on it and try again.",
                binary.display()
            );
        }
    }
    Ok(binary)
}

/// Map a Homebrew Cellar path back to the stable `bin/aoe` link when that link
/// exists, so a package upgrade does not leave the service pointing at a
/// removed version.
fn stable_install_path(exe: &Path) -> PathBuf {
    let text = exe.to_string_lossy();
    if let Some((prefix, rest)) = text.split_once("/Cellar/") {
        if rest.starts_with("aoe/") {
            let candidate = Path::new(prefix).join("bin/aoe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    exe.to_path_buf()
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use crate::process::service::LoadFailure;

    use super::*;

    struct FakeBackend {
        marker: &'static str,
        active: Cell<bool>,
        load_fails: Cell<bool>,
        load_start_attempted: Cell<bool>,
        job_present: Cell<bool>,
        stop_fails: Cell<bool>,
        origin_fails: Cell<bool>,
        scheduled_at_login: Cell<bool>,
        scheduled_query_fails: Cell<bool>,
        replaced_unit_with_directory: Cell<bool>,
        loads: RefCell<Vec<String>>,
        stops: RefCell<Vec<String>>,
        reloads: Cell<usize>,
        managed_app_dir: RefCell<Option<PathBuf>>,
    }

    impl FakeBackend {
        fn new() -> Self {
            Self {
                marker: "# fake-service",
                active: Cell::new(false),
                load_fails: Cell::new(false),
                load_start_attempted: Cell::new(false),
                job_present: Cell::new(false),
                stop_fails: Cell::new(false),
                origin_fails: Cell::new(false),
                scheduled_at_login: Cell::new(true),
                scheduled_query_fails: Cell::new(false),
                replaced_unit_with_directory: Cell::new(false),
                loads: RefCell::new(Vec::new()),
                stops: RefCell::new(Vec::new()),
                reloads: Cell::new(0),
                managed_app_dir: RefCell::new(None),
            }
        }
    }

    impl ServiceBackend for FakeBackend {
        fn platform_name(&self) -> &'static str {
            "fake"
        }

        fn name(
            &self,
            namespace: BuildNamespace,
            profile: &str,
            is_default_profile: bool,
        ) -> String {
            if is_default_profile {
                format!("fake-{}-default", namespace.as_str())
            } else {
                format!("fake-{}-{}", namespace.as_str(), profile.replace(' ', "-"))
            }
        }

        fn unit_path(
            &self,
            namespace: BuildNamespace,
            profile: &str,
            is_default_profile: bool,
            home: &Path,
            _xdg_config_base: &Path,
        ) -> PathBuf {
            home.join("fake-units").join(format!(
                "{}.unit",
                self.name(namespace, profile, is_default_profile)
            ))
        }

        fn render(&self, definition: &ServiceDefinition) -> String {
            format!(
                "{}\nprofile={}\nbin={}\ncore_only={}\nxdg={}\n",
                self.marker,
                definition.profile,
                definition.binary.display(),
                definition.core_only,
                definition.xdg_config_home.as_deref().unwrap_or("")
            )
        }

        fn managed_marker(&self) -> &'static str {
            self.marker
        }

        fn managed_app_dir(&self, _contents: &str) -> Option<PathBuf> {
            self.managed_app_dir.borrow().clone()
        }

        fn check_job_origin(&self, _name: &str, _unit_path: &Path, _adopt: bool) -> Result<()> {
            if self.origin_fails.get() {
                bail!("Refusing to replace or stop the job: it comes from another definition.");
            }
            Ok(())
        }

        fn load(&self, name: &str, unit_path: &Path, _adopt: bool) -> Result<(), LoadFailure> {
            self.loads.borrow_mut().push(name.to_string());
            if self.replaced_unit_with_directory.get() {
                _ = std::fs::remove_file(unit_path);
                std::fs::create_dir_all(unit_path).unwrap();
            }
            if self.load_fails.get() {
                let error = anyhow::anyhow!("load failed");
                return Err(if self.load_start_attempted.get() {
                    LoadFailure::StartAttempted(error)
                } else {
                    LoadFailure::BeforeStart(error)
                });
            }
            self.active.set(true);
            self.job_present.set(true);
            Ok(())
        }

        fn has_running_or_pending_job(&self, _name: &str) -> Result<bool> {
            Ok(self.job_present.get())
        }

        fn stop_and_disable(&self, name: &str, _unit_path: &Path, _adopt: bool) -> Result<()> {
            self.stops.borrow_mut().push(name.to_string());
            if self.stop_fails.get() {
                bail!("stop failed");
            }
            self.active.set(false);
            self.job_present.set(false);
            Ok(())
        }

        fn reload(&self) -> Result<()> {
            self.reloads.set(self.reloads.get() + 1);
            Ok(())
        }

        fn is_active(&self, _name: &str) -> Result<bool> {
            Ok(self.active.get())
        }

        fn scheduled_at_login(&self, _name: &str, _unit_path: &Path) -> Result<bool> {
            if self.scheduled_query_fails.get() {
                bail!("scheduled query failed");
            }
            Ok(self.scheduled_at_login.get())
        }
    }

    fn setup(root: &Path) -> (ServicePaths, PathBuf) {
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("aoe");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let paths = ServicePaths {
            home: root.join("home"),
            xdg_config_base: root.join("config"),
            app_dir: root.join("app"),
            path_env: Some("/usr/bin:/bin".to_string()),
            namespace: BuildNamespace::Release,
            current_exe: Some(exe.clone()),
        };
        (paths, exe)
    }

    fn install_args() -> InstallArgs {
        InstallArgs {
            binary: None,
            no_start: false,
            adopt: false,
        }
    }

    fn uninstall_args() -> UninstallArgs {
        UninstallArgs { adopt: false }
    }

    #[test]
    fn install_writes_marker_record_and_loads_the_service() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, exe) = setup(temp.path());
        let backend = FakeBackend::new();
        install_with(
            &backend,
            &paths,
            "work",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        let unit = paths.home.join("fake-units/fake-release-work.unit");
        let rendered = std::fs::read_to_string(&unit).unwrap();
        assert!(rendered.starts_with("# fake-service"));
        assert!(
            rendered.contains(&format!("xdg={}", paths.xdg_config_base.display())),
            "{rendered}"
        );
        let record = read_record(&paths.record_path(), &backend, BuildNamespace::Release)
            .unwrap()
            .unwrap();
        assert_eq!(record.name, "fake-release-work");
        assert_eq!(record.unit_path, unit);
        assert_eq!(record.binary, exe);
        assert_eq!(
            backend.loads.borrow().as_slice(),
            ["fake-release-work".to_string()]
        );
        let status = status_with(&backend, &paths, "work", "main").unwrap();
        assert!(status.installed && status.active);
    }

    #[test]
    fn install_and_uninstall_refuse_unmanaged_definitions_without_adopt() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        let unit = backend.unit_path(
            BuildNamespace::Release,
            "main",
            true,
            &paths.home,
            &paths.xdg_config_base,
        );
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "hand-written\n").unwrap();

        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("not created by `aoe service install`"));
        assert_eq!(std::fs::read_to_string(&unit).unwrap(), "hand-written\n");

        let error =
            uninstall_with(&backend, &paths, "main", "main", &uninstall_args()).unwrap_err();
        assert!(error
            .to_string()
            .contains("not created by `aoe service install`"));
        assert!(unit.exists());

        let adopt = InstallArgs {
            adopt: true,
            ..install_args()
        };
        install_with(
            &backend,
            &paths,
            "main",
            "main",
            &adopt,
            DaemonStatus::Absent,
        )
        .unwrap();
        assert!(std::fs::read_to_string(&unit)
            .unwrap()
            .starts_with("# fake-service"));
    }

    #[test]
    fn failed_adoption_restores_the_previous_unmanaged_definition() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        let unit = backend.unit_path(
            BuildNamespace::Release,
            "main",
            true,
            &paths.home,
            &paths.xdg_config_base,
        );
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "hand-written\n").unwrap();
        backend.load_fails.set(true);
        backend.load_start_attempted.set(false);
        backend.job_present.set(false);
        backend.scheduled_at_login.set(false);
        let adopt = InstallArgs {
            adopt: true,
            ..install_args()
        };
        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &adopt,
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error.to_string().contains("load failed"));
        assert_eq!(std::fs::read_to_string(&unit).unwrap(), "hand-written\n");
        assert!(!paths.record_path().exists());
    }

    #[test]
    fn uninstall_refuses_unmanaged_until_adopted() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        let unit = backend.unit_path(
            BuildNamespace::Release,
            "main",
            true,
            &paths.home,
            &paths.xdg_config_base,
        );
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "hand-written\n").unwrap();
        let error =
            uninstall_with(&backend, &paths, "main", "main", &uninstall_args()).unwrap_err();
        assert!(error
            .to_string()
            .contains("not created by `aoe service install`"));
        assert!(unit.exists());
        uninstall_with(
            &backend,
            &paths,
            "main",
            "main",
            &UninstallArgs { adopt: true },
        )
        .unwrap();
        assert!(!unit.exists());
        assert!(!paths.record_path().exists());
    }

    #[test]
    fn install_refuses_while_another_daemon_holds_the_app_directory() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Verified(42),
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("Stop it with `aoe serve --stop`"));
        assert!(backend.loads.borrow().is_empty());

        install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        backend.active.set(true);
        install_with(
            &backend,
            &paths,
            "main",
            "main",
            &InstallArgs {
                no_start: true,
                ..install_args()
            },
            DaemonStatus::Verified(42),
        )
        .unwrap();
        assert_eq!(backend.loads.borrow().len(), 1);
    }

    #[test]
    fn install_refuses_a_second_profile() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        install_with(
            &backend,
            &paths,
            "work",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        let error = install_with(
            &backend,
            &paths,
            "other",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("already installed for profile 'work'"));
    }

    #[test]
    fn failed_removal_keeps_the_definition_for_a_successful_retry() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        install_with(
            &backend,
            &paths,
            "work",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        let unit = paths.home.join("fake-units/fake-release-work.unit");
        backend.stop_fails.set(true);
        let error =
            uninstall_with(&backend, &paths, "work", "main", &uninstall_args()).unwrap_err();
        assert!(error.to_string().contains("stop failed"));
        assert!(unit.exists());
        assert!(paths.record_path().exists());

        backend.stop_fails.set(false);
        uninstall_with(&backend, &paths, "work", "main", &uninstall_args()).unwrap();
        assert!(!unit.exists());
        assert!(!paths.record_path().exists());
        assert_eq!(backend.reloads.get(), 1);
    }

    #[test]
    fn installed_identity_survives_a_default_profile_change() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        install_with(
            &backend,
            &paths,
            "work",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        // Resolving for the recorded profile must find it even though the
        // default profile changed away from "main". The record is matched by
        // its own profile selector, never deleted because the default changed.
        let status = status_with(&backend, &paths, "work", "main").unwrap();
        assert_eq!(status.name, "fake-release-work");
        assert!(status.installed);
        uninstall_with(&backend, &paths, "work", "work", &uninstall_args()).unwrap();
        assert_eq!(backend.stops.borrow().as_slice(), ["fake-release-work"]);
    }

    #[test]
    fn mismatched_profile_resolution_returns_none_before_discovery() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        // Switch the default to "work". The recorded service is for "main",
        // so asking for "work" must not fall through to discovery or claim
        // the "main" service.
        let status = status_with(&backend, &paths, "work", "work").unwrap();
        assert!(!status.installed);
        assert!(!status.active);
        assert!(backend.stops.borrow().is_empty());
        // Uninstall for "work" must not touch the "main" record or stop it.
        let removed = uninstall_with(&backend, &paths, "work", "work", &uninstall_args()).unwrap();
        assert!(!removed);
        assert!(backend.stops.borrow().is_empty());
        let main_status = status_with(&backend, &paths, "main", "work").unwrap();
        assert!(main_status.installed && main_status.active);
        assert!(paths
            .home
            .join("fake-units/fake-release-default.unit")
            .exists());
        assert!(
            read_record(&paths.record_path(), &backend, BuildNamespace::Release)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn explicit_binary_paths_stay_absolute_without_resolving_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let (_paths, exe) = setup(temp.path());
        let relative =
            resolve_service_binary_in(Some(Path::new("bin/aoe")), None, temp.path()).unwrap();
        assert_eq!(relative, exe);
        #[cfg(unix)]
        {
            let link = temp.path().join("link-aoe");
            std::os::unix::fs::symlink(&exe, &link).unwrap();
            let resolved = resolve_service_binary_in(Some(&link), None, temp.path()).unwrap();
            assert_eq!(resolved, link);
        }
    }

    #[test]
    fn homebrew_cellar_paths_map_to_the_stable_link() {
        let temp = tempfile::tempdir().unwrap();
        let prefix = temp.path().join("homebrew");
        let cellar = prefix.join("Cellar/aoe/1.2.3/bin/aoe");
        std::fs::create_dir_all(cellar.parent().unwrap()).unwrap();
        std::fs::write(&cellar, "bin").unwrap();
        let stable = prefix.join("bin/aoe");
        std::fs::create_dir_all(stable.parent().unwrap()).unwrap();
        std::fs::write(&stable, "bin").unwrap();
        assert_eq!(stable_install_path(&cellar), stable);
        let unrelated = temp.path().join("Cellar/other/1.0/bin/other");
        assert_eq!(stable_install_path(&unrelated), unrelated);
    }

    #[test]
    fn dangling_unmanaged_symlink_is_refused_without_adopt() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        let unit = backend.unit_path(
            BuildNamespace::Release,
            "main",
            true,
            &paths.home,
            &paths.xdg_config_base,
        );
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/nonexistent/dotfiles/aoe.service", &unit).unwrap();
        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("not created by `aoe service install`"));
        #[cfg(unix)]
        assert!(std::fs::symlink_metadata(&unit)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn install_no_start_stages_the_record_without_supervision() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        install_with(
            &backend,
            &paths,
            "main",
            "main",
            &InstallArgs {
                no_start: true,
                ..install_args()
            },
            DaemonStatus::Absent,
        )
        .unwrap();
        let record = read_record(&paths.record_path(), &backend, BuildNamespace::Release)
            .unwrap()
            .unwrap();
        let staged = paths.app_dir.join(STAGED_UNIT_FILE);
        assert!(
            !record.unit_path.exists(),
            "staged outside the manager load path"
        );
        assert!(staged.exists());
        assert!(std::fs::read_to_string(&staged)
            .unwrap()
            .starts_with("# fake-service"));
        assert!(!record.supervised);

        install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        let record = read_record(&paths.record_path(), &backend, BuildNamespace::Release)
            .unwrap()
            .unwrap();
        assert!(record.supervised);
        assert!(record.unit_path.exists());
        assert!(!staged.exists());

        backend.load_fails.set(true);
        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error.to_string().contains("load failed"));
        let record = read_record(&paths.record_path(), &backend, BuildNamespace::Release)
            .unwrap()
            .unwrap();
        assert!(record.supervised, "failed reinstall keeps prior ownership");
        // A fresh reservation whose definition could start at login keeps
        // supervision; one that cannot start releases it.
        let fresh = tempfile::tempdir().unwrap();
        let (paths, _) = setup(fresh.path());
        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error.to_string().contains("load failed"));
        let record = read_record(&paths.record_path(), &backend, BuildNamespace::Release)
            .unwrap()
            .unwrap();
        assert!(
            record.supervised,
            "failed fresh install keeps supervision while login startup may remain"
        );

        let unscheduled = tempfile::tempdir().unwrap();
        let (paths, _) = setup(unscheduled.path());
        backend.scheduled_at_login.set(false);
        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error.to_string().contains("load failed"));
        assert!(!paths.record_path().exists());
        assert!(!paths
            .home
            .join("fake-units/fake-release-default.unit")
            .exists());

        let unknown = tempfile::tempdir().unwrap();
        let (paths, _) = setup(unknown.path());
        backend.scheduled_at_login.set(false);
        backend.scheduled_query_fails.set(true);
        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error.to_string().contains("load failed"));
        assert!(paths.record_path().exists());
        backend.scheduled_query_fails.set(false);
        backend.scheduled_at_login.set(true);
    }

    #[test]
    fn failed_start_attempt_keeps_the_record_while_the_job_remains() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        backend.load_fails.set(true);
        backend.load_start_attempted.set(true);
        backend.job_present.set(true);
        backend.scheduled_at_login.set(false);
        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error.to_string().contains("load failed"));
        assert!(
            paths.record_path().exists(),
            "an uncertain start keeps its removal record"
        );
        assert!(paths
            .home
            .join("fake-units/fake-release-default.unit")
            .exists());

        // A failure before the start is sent rolls back when nothing can start.
        let fresh = tempfile::tempdir().unwrap();
        let (paths, _) = setup(fresh.path());
        backend.load_start_attempted.set(false);
        backend.job_present.set(false);
        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error.to_string().contains("load failed"));
        assert!(!paths.record_path().exists());
        assert!(!paths
            .home
            .join("fake-units/fake-release-default.unit")
            .exists());
    }

    #[test]
    fn malformed_record_refuses_destructive_discovery() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        std::fs::write(paths.record_path(), "{not json").unwrap();
        let error =
            uninstall_with(&backend, &paths, "work", "work", &uninstall_args()).unwrap_err();
        assert!(error.to_string().contains("unreadable or malformed"));
        assert!(backend.stops.borrow().is_empty());
        assert!(paths
            .home
            .join("fake-units/fake-release-default.unit")
            .exists());
    }

    #[test]
    fn status_refuses_a_job_from_another_definition() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        backend.origin_fails.set(true);
        let error = status_with(&backend, &paths, "main", "main").unwrap_err();
        assert!(error.to_string().contains("another definition"));
    }

    #[test]
    fn install_refuses_an_unknown_profile_before_writing() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        std::fs::create_dir_all(paths.app_dir.join("profiles/work")).unwrap();
        let backend = FakeBackend::new();
        let error = install_with(
            &backend,
            &paths,
            "wrok",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap_err();
        assert!(error.to_string().contains("does not exist"));
        assert!(backend.loads.borrow().is_empty());
        assert!(!paths.record_path().exists());
        assert!(!paths.home.join("fake-units").exists());
    }

    #[test]
    fn staged_install_binds_manager_start_to_supervision() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let app_dir = crate::session::get_app_dir().unwrap();
        let backend = backend().unwrap();
        let namespace = BuildNamespace::current();
        let name = backend.name(namespace, "main", true);
        let record = ServiceRecord {
            schema: RECORD_SCHEMA,
            platform: backend.platform_name().to_string(),
            namespace: namespace.as_str().to_string(),
            profile: "main".to_string(),
            is_default_profile: true,
            name: name.clone(),
            unit_path: home.path().join("unit"),
            binary: home.path().join("aoe"),
            supervised: false,
        };
        write_record(&app_dir.join(RECORD_FILE), &record).unwrap();
        assert!(!service_installed().unwrap());
        assert!(!service_blocks_unmanaged_start().unwrap());
        bind_running_supervision_with(Some(&name)).unwrap();
        assert!(service_installed().unwrap());
    }

    #[test]
    fn profile_rename_refuses_while_the_login_service_runs_the_profile() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let app_dir = crate::session::get_app_dir().unwrap();
        let backend = backend().unwrap();
        let namespace = BuildNamespace::current();
        let name = backend.name(namespace, "work", false);
        let record = ServiceRecord {
            schema: RECORD_SCHEMA,
            platform: backend.platform_name().to_string(),
            namespace: namespace.as_str().to_string(),
            profile: "work".to_string(),
            is_default_profile: false,
            name,
            unit_path: home.path().join("unit"),
            binary: home.path().join("aoe"),
            supervised: true,
        };
        write_record(&app_dir.join(RECORD_FILE), &record).unwrap();
        let error = ensure_profile_rename_allowed("work", "job").unwrap_err();
        assert!(error.to_string().contains("service uninstall"), "{error}");
        ensure_profile_rename_allowed("other", "job").unwrap();

        // A staged definition also blocks the rename so the record and unit
        // cannot be left pointing at a missing profile.
        let staged = ServiceRecord {
            supervised: false,
            ..read_record(&app_dir.join(RECORD_FILE), &*backend, namespace)
                .unwrap()
                .unwrap()
        };
        write_record(&app_dir.join(RECORD_FILE), &staged).unwrap();
        let error = ensure_profile_rename_allowed("work", "job").unwrap_err();
        assert!(error.to_string().contains("service uninstall"), "{error}");
    }

    #[tokio::test(start_paused = true)]
    #[serial_test::serial]
    async fn staged_service_does_not_block_the_client_spawn_decision() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let app_dir = crate::session::get_app_dir().unwrap();
        let backend = backend().unwrap();
        let namespace = BuildNamespace::current();
        let name = backend.name(namespace, "main", true);
        let record = ServiceRecord {
            schema: RECORD_SCHEMA,
            platform: backend.platform_name().to_string(),
            namespace: namespace.as_str().to_string(),
            profile: "main".to_string(),
            is_default_profile: true,
            name,
            unit_path: home.path().join("unit"),
            binary: home.path().join("aoe"),
            supervised: false,
        };
        write_record(&app_dir.join(RECORD_FILE), &record).unwrap();
        assert!(!service_installed().unwrap());
        // With no manager job coming, ensure_local_daemon reaches its own
        // spawn decision instead of waiting out the service timeout.
        let error = crate::cli::serve::ensure_local_daemon(Some(""), false)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Local daemon autostart is disabled"),
            "{error}"
        );
    }

    #[test]
    fn failed_adoption_keeps_a_durable_backup_when_restore_fails() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        let unit = backend.unit_path(
            BuildNamespace::Release,
            "main",
            true,
            &paths.home,
            &paths.xdg_config_base,
        );
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        std::fs::write(&unit, "hand-written\n").unwrap();
        backend.load_fails.set(true);
        backend.load_start_attempted.set(false);
        backend.job_present.set(false);
        backend.scheduled_at_login.set(false);
        // Simulate rollback being unable to replace the unit path.
        backend.replaced_unit_with_directory.set(true);
        let adopt = InstallArgs {
            adopt: true,
            ..install_args()
        };
        let error = install_with(
            &backend,
            &paths,
            "main",
            "main",
            &adopt,
            DaemonStatus::Absent,
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("load failed"), "{message}");
        let backup = message
            .split("preserved at ")
            .nth(1)
            .and_then(|rest| rest.strip_suffix('.'))
            .expect("error names the backup path");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "hand-written\n");
        assert!(paths.record_path().exists());
    }

    #[test]
    fn install_pins_the_app_dir_even_when_xdg_config_home_is_unset() {
        let temp = tempfile::tempdir().unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[("HOME", temp.path())])
            .and_unset(&["XDG_CONFIG_HOME"]);
        let home = temp.path().join(".config");
        let paths = ServicePaths::from_env().unwrap();
        assert_eq!(paths.app_dir, crate::session::get_app_dir().unwrap());
        assert_eq!(paths.xdg_config_base, home);
        let backend = FakeBackend::new();
        install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        let unit = backend.unit_path(
            paths.namespace,
            "main",
            true,
            &paths.home,
            &paths.xdg_config_base,
        );
        let rendered = std::fs::read_to_string(unit).unwrap();
        assert!(
            rendered.contains(&format!("xdg={}", home.display())),
            "{rendered}"
        );
    }

    #[test]
    fn manager_stop_allows_a_manual_launch_and_its_stop() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        let record = ServiceRecord {
            schema: RECORD_SCHEMA,
            platform: backend.platform_name().to_string(),
            namespace: BuildNamespace::Release.as_str().to_string(),
            profile: "main".to_string(),
            is_default_profile: true,
            name: "fake-release-default".to_string(),
            unit_path: temp.path().join("unit"),
            binary: temp.path().join("aoe"),
            supervised: true,
        };
        write_record(&paths.record_path(), &record).unwrap();
        // The manager stopped its job: a manual Daemon may start and Stop.
        assert!(!service_blocks_unmanaged_start_with(&backend, &paths).unwrap());
        assert!(!service_owns_running_daemon_with(&backend, &paths).unwrap());
        // While the manager owns the job, admission and Stop both refuse.
        backend.active.set(true);
        assert!(service_blocks_unmanaged_start_with(&backend, &paths).unwrap());
        assert!(service_owns_running_daemon_with(&backend, &paths).unwrap());
        // A staged record lives outside the manager load path and does not
        // block a local Daemon or make Stop refuse.
        backend.active.set(false);
        let staged = ServiceRecord {
            supervised: false,
            ..record
        };
        write_record(&paths.record_path(), &staged).unwrap();
        assert!(!service_blocks_unmanaged_start_with(&backend, &paths).unwrap());
        assert!(!service_owns_running_daemon_with(&backend, &paths).unwrap());
    }

    #[test]
    fn overlapping_install_and_manager_startup_serialize_record_updates() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        let app_dir = crate::session::get_app_dir().unwrap();
        let record_path = app_dir.join(RECORD_FILE);
        let backend = backend().unwrap();
        let namespace = BuildNamespace::current();
        let name = backend.name(namespace, "main", true);
        let record = ServiceRecord {
            schema: RECORD_SCHEMA,
            platform: backend.platform_name().to_string(),
            namespace: namespace.as_str().to_string(),
            profile: "main".to_string(),
            is_default_profile: true,
            name: name.clone(),
            unit_path: home.path().join("unit"),
            binary: home.path().join("aoe"),
            supervised: false,
        };
        write_record(&record_path, &record).unwrap();
        let admission = ServiceAdmissionLock::acquire_for_record(&record_path).unwrap();
        let (finished, done) = std::sync::mpsc::channel();
        let manager = std::thread::spawn(move || {
            let result = bind_running_supervision_with(Some(&name));
            finished
                .send(result.map_err(|error| error.to_string()))
                .unwrap();
        });
        // Install writes while admission is held; the manager child waits, so
        // its supervised update cannot be lost between install's read and write.
        write_record_locked(&record_path, &record).unwrap();
        assert!(done
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_err());
        drop(admission);
        done.recv().unwrap().unwrap();
        manager.join().unwrap();
        let saved = read_record(&record_path, &*backend, namespace)
            .unwrap()
            .unwrap();
        assert!(saved.supervised);
        assert!(
            std::fs::read_dir(&app_dir).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")),
            "private temporary writes are cleaned up"
        );
    }

    #[cfg(feature = "web")]
    #[test]
    #[serial_test::serial]
    fn web_disabled_install_writes_a_core_only_definition() {
        let home = tempfile::tempdir().unwrap();
        let _app = crate::session::test_support::isolate_app_dir_at(home.path());
        crate::session::update_config(|config| {
            config.plugins.entry("aoe.web".into()).or_default().enabled = false;
        })
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        install_with(
            &backend,
            &paths,
            "main",
            "main",
            &install_args(),
            DaemonStatus::Absent,
        )
        .unwrap();
        let unit = paths.home.join("fake-units/fake-release-default.unit");
        let contents = std::fs::read_to_string(unit).unwrap();
        assert!(contents.contains("core_only=true"), "{contents}");
    }

    #[test]
    fn a_managed_definition_from_another_app_dir_is_unmanaged() {
        let temp = tempfile::tempdir().unwrap();
        let (paths, _) = setup(temp.path());
        let backend = FakeBackend::new();
        *backend.managed_app_dir.borrow_mut() = Some(paths.app_dir.join("elsewhere"));
        let unit = paths.home.join("fake-units/fake-release-default.unit");
        std::fs::create_dir_all(unit.parent().unwrap()).unwrap();
        let definition = ServiceDefinition {
            namespace: BuildNamespace::Release,
            profile: "main".to_string(),
            is_default_profile: true,
            binary: paths.home.join("aoe"),
            home: paths.home.clone(),
            log_path: paths.app_dir.join("service.log"),
            path_env: None,
            xdg_config_home: None,
            run_at_load: true,
            core_only: false,
        };
        std::fs::write(&unit, backend.render(&definition)).unwrap();
        assert_eq!(
            classify_unit(&backend, &unit, &paths.app_dir).unwrap(),
            UnitEntry::Unmanaged
        );
        *backend.managed_app_dir.borrow_mut() = Some(paths.app_dir.clone());
        assert_eq!(
            classify_unit(&backend, &unit, &paths.app_dir).unwrap(),
            UnitEntry::Managed
        );
    }
}
