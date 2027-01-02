//! Plugin enable/disable and external install / update / uninstall.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use aoe_plugin_api::agent_integration::{AcpDeclaration, AcpEnv, AgentIntegrationContribution};
use aoe_plugin_api::{BuildStep, PluginId, PluginManifest, RuntimeSpec, UiContribution};
use serde::{Deserialize, Serialize};

use crate::session::{update_config, CapabilityGrant, Config, PluginConfig, StorageFlock};

use super::changelog::UpdateChangelog;
use super::featured::{FeaturedIndex, PinMismatch, VerifiedEntry};
use super::fetch::{self, FetchedPlugin};
use super::lockfile::{LockedPlugin, Lockfile};
use super::registry::ValidationState;
use super::source::PluginSource;
use super::NodeEnv;

mod publication;

pub enum OperationLog {
    Inherit,
    File(std::fs::File),
}

impl OperationLog {
    pub(crate) fn try_clone(&self) -> Result<Self> {
        match self {
            OperationLog::Inherit => Ok(OperationLog::Inherit),
            OperationLog::File(file) => Ok(OperationLog::File(
                file.try_clone().context("cloning plugin job log handle")?,
            )),
        }
    }

    pub fn file(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating plugin job log dir {}", parent.display()))?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts
            .open(path)
            .with_context(|| format!("opening plugin job log {}", path.display()))?;
        Ok(OperationLog::File(file))
    }

    fn line(&self, msg: &str) {
        match self {
            OperationLog::Inherit => eprintln!("{msg}"),
            OperationLog::File(file) => {
                // Losing a progress log does not change the installation result.
                _ = writeln!(&mut &*file, "{msg}");
            }
        }
    }

    fn child_stdio(&self) -> Result<(Stdio, Stdio)> {
        match self {
            OperationLog::Inherit => Ok((Stdio::inherit(), Stdio::inherit())),
            OperationLog::File(file) => {
                let out = file.try_clone().context("cloning plugin job log handle")?;
                let err = file.try_clone().context("cloning plugin job log handle")?;
                Ok((Stdio::from(out), Stdio::from(err)))
            }
        }
    }
}

struct RecoveryState {
    roots: BTreeSet<PathBuf>,
    unknown_root: bool,
}

static RECOVERY_STATE: parking_lot::Mutex<RecoveryState> = parking_lot::Mutex::new(RecoveryState {
    roots: BTreeSet::new(),
    unknown_root: false,
});

pub(super) fn log_recovery<T>(result: &Result<T>) {
    if let Err(error) = result {
        let marker = match crate::session::get_app_dir() {
            Ok(root) => {
                let marker = root.join(RECOVERY_MARKER);
                RECOVERY_STATE.lock().roots.insert(root);
                Some(marker)
            }
            Err(path_error) => {
                RECOVERY_STATE.lock().unknown_root = true;
                tracing::error!(target: "plugin.install", %path_error, "plugin recovery root unavailable; manual recovery is required before restarting");
                None
            }
        };
        super::request_registry_reload();
        let mut cause = crate::logging::redact(&format!("{error:#}"));
        tracing::error!(target: "plugin.install", error = %cause, "plugin mutation ownership retained for recovery");
        cause.push('\n');
        if let Some(marker) = marker {
            let persist = (|| -> Result<()> {
                let mut file = std::fs::File::create(&marker)?;
                file.write_all(cause.as_bytes())?;
                file.sync_all()?;
                std::fs::File::open(marker.parent().expect("recovery marker parent"))?
                    .sync_all()?;
                Ok(())
            })();
            if let Err(persist_error) = persist {
                tracing::error!(target: "plugin.install", %persist_error, "plugin recovery marker could not be persisted; manual recovery is required before restarting");
            }
        }
    }
}

pub(crate) const OPERATION_LOCK: &str = ".plugin-operation.lock";
const REGISTRY_SNAPSHOT_LOCK: &str = ".plugin-registry-snapshot.lock";
pub(crate) const STAGING_MARKER: &str = ".plugin-staging-active";
pub(crate) const RECOVERY_MARKER: &str = ".plugin-recovery-required";
/// How to lift the fence that [`RECOVERY_MARKER`] keeps.
pub(crate) const RECOVERY_STEPS: &str = "stop the Daemon, check that no plugin command or worker still runs, check that the installed plugins, config.toml and plugins.lock agree or restore them, detach any mounted staging image, delete .plugin-recovery-required from its app folder, then start it again. Details, and what to check before deleting any other recovery file: https://www.agent-of-empires.com/docs/plugins/";
static LIVE_STAGING: parking_lot::Mutex<BTreeSet<PathBuf>> =
    parking_lot::Mutex::new(BTreeSet::new());

#[cfg(test)]
fn register_staging(marker: &Path) {
    LIVE_STAGING.lock().insert(marker.to_path_buf());
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StagingEvidence {
    schema: u32,
    owner_pid: u32,
    owner_birth: crate::process::ProcessBirthIdentity,
    #[cfg(target_os = "linux")]
    owner_scope: crate::process::StagingRecoveryScope,
    mount: PathBuf,
    directory_identity: (u64, u64),
    mount_identity: (u64, u64),
    #[serde(default, skip_serializing_if = "Option::is_none")]
    removal: Option<StagingRemovalProof>,
    custody: crate::process::StagingCustody,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StagingRemovalProof {
    plugins_identity: (u64, u64),
    plugins_created: std::time::SystemTime,
    directory_created: std::time::SystemTime,
    mount_created: std::time::SystemTime,
}

fn staging_directory_identity(directory: &crate::session::AnchoredDir) -> Result<(u64, u64)> {
    let (device, inode) = directory.identity()?;
    #[cfg(target_os = "macos")]
    let device = device as u64;
    Ok((device, inode))
}

fn staging_evidence(
    root: &crate::session::AnchoredDir,
) -> Result<(StagingEvidence, Vec<crate::process::StagingProcess>, bool)> {
    use std::io::Read as _;
    let file = root
        .open_regular(Path::new(STAGING_MARKER), 1024 * 1024)?
        .context("plugin staging evidence is missing or not a bounded regular file")?;
    crate::process::validate_recovery_file(&file)?;
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= 1024 * 1024,
        "plugin staging journal exceeds its bound"
    );
    anyhow::ensure!(
        bytes.last() == Some(&b'\n'),
        "incomplete plugin staging journal"
    );
    let mut lines = bytes[..bytes.len() - 1].split(|byte| *byte == b'\n');
    let mut evidence: StagingEvidence =
        serde_json::from_slice(lines.next().context("missing plugin staging header")?)
            .context("plugin staging evidence has no complete ownership proof")?;
    anyhow::ensure!(
        evidence.schema == 1,
        "unsupported plugin staging evidence schema"
    );
    anyhow::ensure!(
        evidence.owner_pid > 1
            && evidence.owner_pid <= i32::MAX as u32
            && !evidence.owner_birth.boot_id.is_empty()
            && !evidence.owner_birth.start_id.is_empty(),
        "incomplete staging owner identity"
    );
    uuid::Uuid::parse_str(&evidence.owner_birth.boot_id)
        .context("invalid staging owner boot identity")?;
    #[cfg(target_os = "linux")]
    anyhow::ensure!(
        evidence
            .owner_birth
            .start_id
            .strip_prefix("proc:")
            .is_some_and(|start| start.parse::<u64>().is_ok_and(|start| start > 0)),
        "invalid staging owner birth identity"
    );
    #[cfg(target_os = "macos")]
    anyhow::ensure!(
        evidence
            .owner_birth
            .start_id
            .strip_prefix("audit:")
            .is_some_and(
                |token| token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
            ),
        "invalid staging owner birth identity"
    );
    let mut writers = Vec::new();
    let mut cleanup_started = false;
    for line in lines {
        anyhow::ensure!(!cleanup_started, "records after staging cleanup intent");
        if line == b"D" {
            anyhow::ensure!(evidence.removal.is_some(), "missing staging removal proof");
            cleanup_started = true;
            continue;
        }
        let mut fields = std::str::from_utf8(line)?.split_ascii_whitespace();
        if line == b"U" {
            evidence.custody = crate::process::StagingCustody::Uncertain;
            continue;
        }
        anyhow::ensure!(fields.next() == Some("W"), "unknown staging journal record");
        let pid: u32 = fields
            .next()
            .context("missing staging writer PID")?
            .parse()?;
        let start: u64 = fields
            .next()
            .context("missing staging writer birth")?
            .parse()?;
        anyhow::ensure!(
            pid > 1 && start > 0 && fields.next().is_none(),
            "invalid staging writer identity"
        );
        writers.push(crate::process::StagingProcess {
            pid,
            birth: crate::process::ProcessBirthIdentity {
                boot_id: evidence.owner_birth.boot_id.clone(),
                start_id: format!("proc:{start}"),
            },
        });
    }
    Ok((evidence, writers, cleanup_started))
}

pub(crate) fn record_staging_custody(
    mount: &Path,
    custody: crate::process::StagingCustody,
) -> Result<std::fs::File> {
    let app = mount
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .context("staging mount has no application root")?;
    let root = crate::session::AnchoredDir::open(app)?;
    let (mut evidence, writers, cleanup_started) = staging_evidence(&root)?;
    anyhow::ensure!(
        writers.is_empty() && !cleanup_started,
        "staging custody cannot replace admitted writers"
    );
    anyhow::ensure!(
        evidence.owner_pid == std::process::id()
            && crate::process::process_birth_identity(evidence.owner_pid)?.as_ref()
                == Some(&evidence.owner_birth)
            && app.join(&evidence.mount) == mount,
        "plugin staging custody does not belong to this process"
    );
    evidence.custody = custody;
    let mut bytes = serde_json::to_vec(&evidence)?;
    bytes.push(b'\n');
    root.bind_file(std::ffi::OsStr::new(STAGING_MARKER))?
        .replace(&bytes)?;
    root.sync()
        .context("persisting staging custody replacement")?;
    open_staging_journal(&root)
}

fn open_staging_journal(root: &crate::session::AnchoredDir) -> Result<std::fs::File> {
    use nix::fcntl::{openat, OFlag};
    use nix::sys::stat::Mode;
    use std::os::unix::fs::MetadataExt as _;
    let fd = openat(
        root.descriptor(),
        STAGING_MARKER,
        OFlag::O_WRONLY
            | OFlag::O_APPEND
            | OFlag::O_NOFOLLOW
            | OFlag::O_CLOEXEC
            | OFlag::O_NONBLOCK,
        Mode::empty(),
    )?;
    let journal = std::fs::File::from(fd);
    crate::process::validate_recovery_file(&journal)?;
    let observed = root
        .open_regular(Path::new(STAGING_MARKER), 1024 * 1024)?
        .context("staging journal changed before opening")?;
    anyhow::ensure!(
        (journal.metadata()?.dev(), journal.metadata()?.ino())
            == (observed.metadata()?.dev(), observed.metadata()?.ino()),
        "staging journal identity changed"
    );
    Ok(journal)
}

pub(super) fn mark_staging_publication(marker: &Path) -> Result<()> {
    let app = marker
        .parent()
        .context("staging marker has no application root")?;
    let root = crate::session::AnchoredDir::open(app)?;
    let (evidence, _, cleanup_started) = staging_evidence(&root)?;
    anyhow::ensure!(
        !cleanup_started
            && evidence.owner_pid == std::process::id()
            && crate::process::process_birth_identity(evidence.owner_pid)?.as_ref()
                == Some(&evidence.owner_birth),
        "staging publication owner changed"
    );
    let mut journal = open_staging_journal(&root)?;
    journal.write_all(b"U\n")?;
    journal.sync_all()?;
    Ok(())
}

fn recover_staging(root_path: &Path) -> Result<()> {
    let root = crate::session::AnchoredDir::open(root_path)?;
    let marker_identity = root
        .entry_stat(Path::new(STAGING_MARKER))?
        .context("staging marker disappeared before recovery")?;
    let (evidence, writers, cleanup_started) = staging_evidence(&root)?;
    let boot = crate::process::boot_id().context("plugin staging boot identity unavailable")?;
    let previous_boot = boot != evidence.owner_birth.boot_id;
    #[cfg(target_os = "linux")]
    evidence.owner_scope.prove_current(previous_boot)?;
    if let crate::process::StagingCustody::LinuxPidNamespace { holder, init } = &evidence.custody {
        anyhow::ensure!(
            holder.birth.boot_id == evidence.owner_birth.boot_id
                && init.birth.boot_id == evidence.owner_birth.boot_id,
            "staging namespace and owner boot identities differ"
        );
    }
    if !previous_boot {
        match crate::process::process_birth_identity(evidence.owner_pid)? {
            Some(current) if current != evidence.owner_birth => {
                bail!("plugin staging owner PID was reused; native resource inventory is required")
            }
            Some(_) if crate::process::process_executing(evidence.owner_pid)? => {
                bail!("plugin staging owner is still live")
            }
            _ => {}
        }
    }
    crate::process::prove_staging_custody_gone(&evidence.custody, &writers, previous_boot)?;
    let directory = staging_directory_leaf(&evidence.mount)?;
    let check_marker = || -> Result<()> {
        let current = root
            .entry_stat(Path::new(STAGING_MARKER))?
            .context("staging marker disappeared during recovery")?;
        anyhow::ensure!(
            current.st_dev == marker_identity.st_dev
                && current.st_ino == marker_identity.st_ino
                && current.st_mode == marker_identity.st_mode,
            "staging marker identity changed during recovery"
        );
        Ok(())
    };
    let plugins = root.child(Path::new("plugins"))?;
    if let Some(proof) = &evidence.removal {
        root.require_owned_directory()?;
        plugins.require_owned_directory()?;
        anyhow::ensure!(
            staging_directory_identity(&plugins)? == proof.plugins_identity
                && plugins.created() == Some(proof.plugins_created),
            "plugin staging parent identity changed"
        );
    }
    if !cleanup_started || plugins.entry_stat(directory)?.is_some() {
        let stage = plugins.child(directory)?;
        anyhow::ensure!(
            staging_directory_identity(&stage)? == evidence.directory_identity,
            "plugin staging directory identity changed"
        );
        crate::process::prove_staging_host_mount_absent(plugins.descriptor(), stage.descriptor())?;
        if let Some(proof) = &evidence.removal {
            stage.require_owned_directory()?;
            anyhow::ensure!(
                stage.created() == Some(proof.directory_created),
                "plugin staging directory birth changed"
            );
        }

        let volume = Path::new("volume");
        let mount = if !cleanup_started || stage.entry_stat(volume)?.is_some() {
            let mount = stage.child(volume)?;
            anyhow::ensure!(
                staging_directory_identity(&mount)? == evidence.mount_identity
                    && mount.read_dir_complete(Path::new(""), 1)?.is_empty()
                    && stage.read_dir_complete(Path::new(""), 2)?
                        == [std::ffi::OsString::from("volume")],
                "plugin staging mount changed or staging is not empty"
            );
            crate::process::prove_staging_host_mount_absent(
                stage.descriptor(),
                mount.descriptor(),
            )?;
            Some(mount)
        } else {
            None
        };
        if let Some(proof) = &evidence.removal {
            if let Some(mount) = &mount {
                mount.require_owned_directory()?;
                anyhow::ensure!(
                    mount.created() == Some(proof.mount_created),
                    "plugin staging mount birth changed"
                );
            }
            // Persist intent before either rmdir, so a retry need not infer deletion.
            let mut journal = open_staging_journal(&root)?;
            check_marker()?;
            if !cleanup_started {
                journal.write_all(b"D\n")?;
            }
            journal.sync_all()?;
            root.require_current_child(Path::new("plugins"), &plugins)?;
            if let Some(mount) = &mount {
                plugins.require_current_child(directory, &stage)?;
                stage.remove_empty_child(volume, mount)?;
            }
            stage.sync()?;
            plugins.remove_empty_child(directory, &stage)?;
        }
    }
    if evidence.removal.is_some() {
        plugins.sync()?;
    }
    check_marker()?;
    root.remove_file(Path::new(STAGING_MARKER))?;
    root.sync()?;
    Ok(())
}

fn staging_directory_leaf(mount: &Path) -> Result<&Path> {
    use std::path::Component::Normal;

    let mut components = mount.components();
    let (Some(Normal(plugins)), Some(Normal(directory)), Some(Normal(volume)), None) = (
        components.next(),
        components.next(),
        components.next(),
        components.next(),
    ) else {
        bail!("plugin staging evidence names an unexpected mount");
    };
    anyhow::ensure!(
        plugins == "plugins"
            && directory
                .to_str()
                .is_some_and(|name| name.starts_with(".staging-"))
            && volume == "volume",
        "plugin staging evidence names an unexpected mount"
    );
    Ok(Path::new(directory))
}

pub(super) fn create_staging_marker(marker: &Path, mount: &Path) -> Result<()> {
    // Readers hold this same lock while inspecting evidence, so an acquisition
    // cannot briefly appear to belong to a crashed process.
    let mut live = LIVE_STAGING.lock();
    let parent = marker
        .parent()
        .context("plugin staging marker has no parent")?;
    let root = crate::session::AnchoredDir::open(parent)?;
    let relative = mount.strip_prefix(parent)?;
    let directory = staging_directory_leaf(relative)?;
    let plugins = root.child(Path::new("plugins"))?;
    let stage = plugins.child(directory)?;
    let mount_dir = stage.child(Path::new("volume"))?;
    let owned = [&root, &plugins, &stage, &mount_dir]
        .into_iter()
        .all(|dir| dir.require_owned_directory().is_ok());
    let removal = match (plugins.created(), stage.created(), mount_dir.created()) {
        (Some(plugins_created), Some(directory_created), Some(mount_created)) if owned => {
            stage.sync()?;
            plugins.sync()?;
            Some(StagingRemovalProof {
                plugins_identity: staging_directory_identity(&plugins)?,
                plugins_created,
                directory_created,
                mount_created,
            })
        }
        _ => None,
    };
    let evidence_record = StagingEvidence {
        schema: 1,
        owner_pid: std::process::id(),
        owner_birth: crate::process::process_birth_identity(std::process::id())?
            .context("plugin staging owner birth identity unavailable")?,
        #[cfg(target_os = "linux")]
        owner_scope: crate::process::StagingRecoveryScope::capture()?,
        mount: relative.to_path_buf(),
        directory_identity: staging_directory_identity(&stage)?,
        mount_identity: staging_directory_identity(&mount_dir)?,
        removal,
        custody: crate::process::StagingCustody::Prepared,
    };
    let mut evidence = root
        .create_new_regular(Path::new(STAGING_MARKER))?
        .context("plugin staging evidence already exists")?;
    let persist = (|| -> Result<()> {
        serde_json::to_writer(&mut evidence, &evidence_record)?;
        evidence.write_all(b"\n")?;
        evidence
            .sync_all()
            .context("persisting plugin staging marker")?;
        root.sync()?;
        Ok(())
    })();
    if let Err(error) = persist {
        let cleanup = (|| -> Result<()> {
            std::fs::remove_file(marker)?;
            std::fs::File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if let Err(cleanup) = cleanup {
            return Err(super::execution::RecoveryRequired(format!(
                "plugin staging marker publication failed: {error:#}; marker cleanup unproven: {cleanup:#}"
            )).into());
        }
        return Err(error);
    }
    live.insert(marker.to_path_buf());
    Ok(())
}

pub(super) fn unregister_staging(marker: &Path) {
    LIVE_STAGING.lock().remove(marker);
}

pub(crate) fn recover_stale_staging() -> Result<()> {
    let root = crate::session::get_app_dir()?;
    let live = LIVE_STAGING.lock();
    if live.contains(&root.join(STAGING_MARKER)) {
        return Ok(());
    }
    match std::fs::symlink_metadata(root.join(STAGING_MARKER)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("inspecting plugin staging evidence"),
        Ok(_) => {}
    }
    let _operation = crate::session::try_acquire_storage_flock(&root, OPERATION_LOCK)?
        .context("another plugin operation owns staging recovery")?;
    recover_staging(&root)
}

/// A plugin change refused by the fence of an earlier command.
#[derive(Debug, thiserror::Error)]
#[error("{0}; {steps}", steps = RECOVERY_STEPS)]
struct RecoveryPending(String);

/// Whether `error` leaves plugin changes fenced until someone clears the recovery evidence.
pub fn is_fenced(error: &anyhow::Error) -> bool {
    error.is::<super::execution::RecoveryRequired>() || error.is::<RecoveryPending>()
}

pub fn check_recovery_evidence() -> Result<()> {
    recover_stale_staging()?;
    check_recovery_evidence_inner(true)
}

fn check_not_fenced_by_this_process(root: &Path) -> Result<()> {
    let state = RECOVERY_STATE.lock();
    if state.unknown_root || state.roots.contains(root) {
        return Err(
            RecoveryPending("plugin recovery is required in this Daemon process".into()).into(),
        );
    }
    Ok(())
}

fn check_recovery_evidence_inner(allow_live_staging: bool) -> Result<()> {
    let root = crate::session::get_app_dir()?;
    check_not_fenced_by_this_process(&root)?;
    let live = LIVE_STAGING.lock();
    for name in [RECOVERY_MARKER, STAGING_MARKER, publication::MARKER] {
        if name == STAGING_MARKER && allow_live_staging && live.contains(&root.join(name)) {
            continue;
        }
        check_recovery_marker(&root, name)?;
    }
    Ok(())
}

// Order: operation, snapshot, per-plugin publication, then config and featured cache.
fn lock_registry_publication() -> Result<StorageFlock> {
    crate::session::acquire_storage_flock(&crate::session::get_app_dir()?, REGISTRY_SNAPSHOT_LOCK)
}

/// The follower never waits for a build or attempts recovery.
pub(super) fn try_registry_snapshot() -> Result<Option<StorageFlock>> {
    let root = crate::session::get_app_dir()?;
    check_not_fenced_by_this_process(&root)?;
    check_recovery_marker(&root, RECOVERY_MARKER)?;
    let Some(snapshot) = crate::session::try_acquire_storage_flock(&root, REGISTRY_SNAPSHOT_LOCK)?
    else {
        return Ok(None);
    };
    check_recovery_marker(&root, RECOVERY_MARKER)?;
    check_recovery_marker(&root, publication::MARKER)?;
    // Foreign staging may be live preparation, not abandoned publication.
    if !LIVE_STAGING.lock().contains(&root.join(STAGING_MARKER)) {
        if let Err(evidence) = check_recovery_marker(&root, STAGING_MARKER) {
            if !is_fenced(&evidence) {
                return Err(evidence);
            }
            let Some(_operation) =
                crate::session::try_acquire_storage_flock(&root, OPERATION_LOCK)?
            else {
                return Ok(None);
            };
            check_recovery_marker(&root, STAGING_MARKER)?;
        }
    }
    Ok(Some(snapshot))
}

fn check_recovery_marker(root: &Path, name: &str) -> Result<()> {
    let path = root.join(name);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => Err(RecoveryPending(format!(
            "plugin recovery evidence exists at {}",
            path.display()
        ))
        .into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("checking plugin recovery evidence at {}", path.display())),
    }
}

// Keep the snapshot lock until a failed publication is fenced or staging cleanup settles.
fn finish_publication<T, P>(
    operation: Arc<StorageFlock>,
    prepared: P,
    apply: impl FnOnce(&P) -> Result<T>,
    close: impl FnOnce(P) -> Result<()>,
) -> Result<T> {
    let _snapshot = match lock_registry_publication() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            close(prepared)?;
            return Err(error);
        }
    };
    let result = super::execution::catch_panic(|| apply(&prepared));
    if super::execution::needs_recovery(&result) {
        log_recovery(&result);
        std::mem::forget(prepared);
        std::mem::forget(operation);
    } else {
        close(prepared)?;
    }
    result
}

/// Plugins whose old version is set aside: an update puts the new files in place before their approval.
pub(super) fn plugins_being_updated() -> Result<Vec<String>> {
    let entries = match std::fs::read_dir(super::plugins_dir()?) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut ids = Vec::new();
    for entry in entries {
        if let Some(id) = entry?.file_name().to_string_lossy().strip_suffix(".bak") {
            ids.push(id.to_owned());
        }
    }
    Ok(ids)
}

pub fn recover_stale_publication() -> Result<()> {
    let app = crate::session::get_app_dir()?;
    if !publication::exists(&app)? {
        return Ok(());
    }
    let _operation = crate::session::try_acquire_storage_flock(&app, OPERATION_LOCK)?
        .context("another plugin operation owns publication recovery")?;
    let _snapshot = lock_registry_publication()?;
    publication::recover(&app)
}

pub fn begin_operation() -> Result<Arc<StorageFlock>> {
    let root = crate::session::get_app_dir()?;
    #[cfg(any(test, debug_assertions))]
    fetch::test_gate::reach(&root, "operation-admission");
    let lock = crate::session::try_acquire_storage_flock(&root, OPERATION_LOCK)
        .context("acquiring plugin operation lock")?
        .map(Arc::new);
    // An operation that ended in recovery keeps the lock, so it must not read as a running one.
    check_not_fenced_by_this_process(&root)?;
    let Some(lock) = lock else {
        // Another process can hold the lock for the same reason.
        if std::fs::symlink_metadata(root.join(RECOVERY_MARKER)).is_ok() {
            return Err(RecoveryPending("plugin recovery is required".into()).into());
        }
        bail!("another plugin operation is running; inspect its outcome before retrying");
    };
    let pending = |marker| RecoveryPending(format!("cannot recover from {marker}"));
    if publication::exists(&root)? {
        let _snapshot = lock_registry_publication()?;
        publication::recover(&root).map_err(|error| error.context(pending(publication::MARKER)))?;
    }
    if !LIVE_STAGING.lock().contains(&root.join(STAGING_MARKER))
        && std::fs::symlink_metadata(root.join(STAGING_MARKER)).is_ok()
    {
        recover_staging(&root).map_err(|error| error.context(pending(STAGING_MARKER)))?;
    }
    check_recovery_evidence_inner(false)?;
    Ok(lock)
}

pub fn set_enabled(plugin_id: &str, enabled: bool) -> Result<()> {
    let _operation = begin_operation()?;
    let registry = super::reload_registry();
    if registry.get(plugin_id).is_none() {
        bail!("unknown plugin {plugin_id:?}; see `aoe plugin list`");
    }
    enable_in_config(plugin_id, enabled)?;
    super::reload_registry();
    if !enabled {
        super::page_terminal::stop_undeclared();
    }
    tracing::info!(target: "plugin.host", plugin = %plugin_id, enabled, "plugin toggled");
    Ok(())
}

#[derive(Debug)]
pub enum LiveToggle {
    Daemon,
    Local,
    LocalDaemonStale { reason: String },
}

pub(crate) const WEB_TOGGLE_RECOVERY: &str =
    "Local transport/404: run `aoe serve --stop`, inspect state, then retry";

pub fn web_toggle_error(error: anyhow::Error) -> anyhow::Error {
    use crate::acp::client::HttpError;
    use crate::daemon::DaemonClientError;
    let daemon_recoverable = |error: &DaemonClientError| {
        matches!(
            error,
            DaemonClientError::UnixTransport
                | DaemonClientError::Transport
                | DaemonClientError::Timeout
        ) || matches!(error, DaemonClientError::Status { status, .. } if *status == reqwest::StatusCode::NOT_FOUND)
    };
    let recoverable = error.chain().any(|cause| {
        cause
            .downcast_ref::<HttpError>()
            .is_some_and(|error| match error {
                HttpError::Transport => true,
                HttpError::Server { status, .. } => *status == reqwest::StatusCode::NOT_FOUND,
                HttpError::Daemon(error) => daemon_recoverable(error),
                _ => false,
            })
            || cause
                .downcast_ref::<DaemonClientError>()
                .is_some_and(daemon_recoverable)
    });
    if recoverable {
        error.context(WEB_TOGGLE_RECOVERY)
    } else {
        error
    }
}

/// Web RPC errors are terminal: idempotent local writes would bypass daemon
/// authorization and live-worker reconciliation. Other plugins retain local fallback.
pub async fn set_enabled_live(plugin_id: &str, enabled: bool) -> Result<LiveToggle> {
    if super::registry().get(plugin_id).is_none() {
        bail!("unknown plugin {plugin_id:?}; see `aoe plugin list`");
    }
    let endpoint = match crate::acp::client::discovery::discover_local() {
        Ok(endpoint) => endpoint,
        Err(_) => {
            set_enabled(plugin_id, enabled)?;
            return Ok(LiveToggle::Local);
        }
    };
    let daemon_result = async {
        let client = crate::acp::client::HttpClient::new(endpoint)?;
        client.set_plugin_enabled(plugin_id, enabled).await
    }
    .await;
    match daemon_result {
        Ok(()) => {
            super::reload_registry();
            Ok(LiveToggle::Daemon)
        }
        Err(e) if plugin_id == "aoe.web" => Err(web_toggle_error(e.into())),
        Err(e) => {
            set_enabled(plugin_id, enabled)?;
            Ok(LiveToggle::LocalDaemonStale {
                reason: format!("{e}"),
            })
        }
    }
}

#[derive(Debug)]
pub enum LiveRestart {
    Daemon,
    NoDaemon,
    /// Runs no worker, but keeps the plugins it loaded when it started.
    ReadOnlyDaemon,
    DaemonStale {
        reason: String,
    },
}

pub async fn restart_worker_live(plugin_id: &str) -> LiveRestart {
    let Ok(endpoint) = crate::acp::client::discovery::discover_local() else {
        return LiveRestart::NoDaemon;
    };
    restart_worker_at(endpoint, plugin_id).await
}

pub async fn restart_worker_at(
    endpoint: crate::daemon::DaemonEndpoint,
    plugin_id: &str,
) -> LiveRestart {
    let result = async {
        let client = crate::acp::client::HttpClient::new(endpoint)?;
        client.restart_plugin_worker(plugin_id).await
    }
    .await;
    match result {
        Ok(()) => LiveRestart::Daemon,
        Err(crate::acp::client::HttpError::ReadOnly) => LiveRestart::ReadOnlyDaemon,
        Err(e) => LiveRestart::DaemonStale {
            reason: format!("{e}"),
        },
    }
}

fn enable_in_config(plugin_id: &str, enabled: bool) -> Result<()> {
    update_config(|config| {
        config
            .plugins
            .entry(plugin_id.to_string())
            .or_insert_with(PluginConfig::default)
            .enabled = enabled;
    })
}

#[derive(Debug)]
pub struct InstallReport {
    pub id: String,
    pub version: String,
    pub capabilities: Vec<String>,
    pub granted: bool,
    pub validation: ValidationState,
}

fn install_validation(featured_verified: bool, dev: bool, source: &str) -> ValidationState {
    if dev {
        ValidationState::Dev
    } else if featured_verified {
        ValidationState::Featured
    } else if source.starts_with("gh:") {
        ValidationState::Community
    } else {
        ValidationState::Local
    }
}

fn trust_label(featured_verified: bool, dev: bool) -> &'static str {
    if dev {
        "dev"
    } else if featured_verified {
        "featured"
    } else {
        "community"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentMode {
    Interactive,
    AssumeYes,
    CleanOnlyNonInteractive,
}

#[derive(Debug)]
pub enum UpdateOutcome {
    Applied(InstallReport),
    Skipped {
        id: String,
        reason: String,
        fingerprint: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiView {
    pub slot: String,
    pub id: String,
    /// The command of a page's terminal view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
}

fn ui_views(ui: &[UiContribution]) -> Vec<UiView> {
    ui.iter()
        .map(|u| UiView {
            slot: u.slot.as_str().to_string(),
            id: u.id.clone(),
            terminal: terminal_command(u),
        })
        .collect()
}

/// What approving a capability allows, where its name does not say so. `CapabilityList` in the web dashboard says the
/// same.
pub fn capability_note(id: &str) -> Option<&'static str> {
    match id {
        "speech.input" => Some("While one of its pages is open, it can start your microphone without a press. The sound goes to your Speech server; the plugin gets the text."),
        "search.provide" => Some("It gets everything you type in the search (Ctrl+K), also when you look for a Session or a command, and its results show there."),
        _ => None,
    }
}

/// The command a page's terminal view runs, quoted so that its arguments can be told apart.
pub fn terminal_command(ui: &UiContribution) -> Option<String> {
    let shown: Vec<_> = ui
        .terminal
        .iter()
        .map(|arg| super::agent_integration::display_arg(arg))
        .collect();
    (!shown.is_empty()).then(|| shown.join(" "))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateConsent {
    pub id: String,
    pub from_version: String,
    pub to_version: String,
    pub prior_capabilities: Vec<String>,
    pub new_capabilities: Vec<String>,
    pub added_capabilities: Vec<String>,
    pub removed_capabilities: Vec<String>,
    pub ui: Vec<UiView>,
    pub build_steps: Vec<String>,
    pub agent_integrations: Vec<AgentIntegrationContribution>,
    /// Where a sandboxed provider's reports are read, as the container sees it.
    pub sandbox_report_dir: String,
    pub runtime_change: Option<String>,
    pub trust_downgrade: bool,
    /// Files the plugin runs that were edited since the last approval; the update discards the edits.
    #[serde(default)]
    pub replaced_files: Vec<String>,
    pub fingerprint: String,
    pub stays_active_if_declined: bool,
    pub changelog: UpdateChangelog,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UpdatePreview {
    NoUpdate {
        fingerprint: String,
        notice: String,
    },
    SafeUpdate {
        to_version: String,
        fingerprint: String,
        changelog: UpdateChangelog,
        notice: String,
    },
    ConsentRequired {
        consent: Box<UpdateConsent>,
        dismissed: bool,
        notice: String,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("{id} is already installed; run `aoe plugin update {id}` or uninstall it first")]
pub struct PluginAlreadyInstalled {
    id: String,
}

impl PluginAlreadyInstalled {
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Why a candidate cannot claim a reserved (`aoe.*` / `agent-of-empires.*`) id.
/// Each reason is its own error so a Client can name the refusal instead of
/// reporting a generic preview failure.
#[derive(Debug, thiserror::Error)]
pub enum ReservedNamespaceRefusal {
    #[error("plugin id {id:?} uses a reserved namespace (aoe.* / agent-of-empires.*); only a featured-verified plugin may claim one")]
    Unlisted { id: String },
    #[error("plugin {id:?} release {version} is not a pinned featured release; {pinned_hint}")]
    UnpinnedVersion {
        id: String,
        version: String,
        pinned_hint: String,
    },
    #[error("plugin {id:?} release {version} does not hash to its pinned featured tree; the release may have been replaced")]
    TreeHashMismatch { id: String, version: String },
}

/// A featured fallback release tag resolved to a different manifest version
/// than the pinned version selected by fallback.
#[derive(Debug, thiserror::Error)]
#[error(
    "plugin {id:?} fallback release resolved to version {actual}, expected pinned version {expected}; refusing update"
)]
pub(super) struct FallbackVersionMismatch {
    pub(super) id: String,
    pub(super) expected: String,
    pub(super) actual: String,
}

#[derive(Debug)]
pub(super) struct CandidateVerification {
    entry: Option<VerifiedEntry>,
    source: PluginSource,
    fingerprint: String,
}

fn candidate_fingerprint(fetched: &FetchedPlugin) -> Result<String> {
    let content = serde_json::to_vec(&(
        fetched.manifest.id.as_str(),
        &fetched.manifest.version,
        &fetched.tree_hash,
        &fetched.requested_ref,
        &fetched.resolved_commit,
        &fetched.asset_sha256,
    ))?;
    Ok(PluginManifest::hash_bytes(&content))
}

struct PreparedInstall {
    verification: Option<CandidateVerification>,
    persisted_source: String,
    unverified: bool,
    notice: String,
    fetched: FetchedPlugin,
    featured_verified: bool,
    dev: bool,
    id: String,
    capabilities: Vec<String>,
    manifest_hash: String,
    env_policy: Option<String>,
    takeover_policy: Option<String>,
    adapter_digests: BTreeMap<String, String>,
    fingerprint: String,
    validation: ValidationState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallConsent {
    pub id: String,
    pub version: String,
    pub source: String,
    pub notice: String,
    pub unverified: bool,
    pub validation: String,
    pub capabilities: Vec<String>,
    pub ui: Vec<UiView>,
    pub build_steps: Vec<String>,
    pub agent_integrations: Vec<AgentIntegrationContribution>,
    /// Where a sandboxed provider's reports are read, as the container sees it.
    pub sandbox_report_dir: String,
    pub fingerprint: String,
}

async fn prepare_install(
    input: &str,
    dev: bool,
    operation: Option<Arc<StorageFlock>>,
) -> Result<PreparedInstall> {
    let source = PluginSource::parse(input)?;
    if dev && !matches!(source, PluginSource::Local(_)) {
        bail!("--dev requires a local plugin directory");
    }
    if matches!(source, PluginSource::Github { .. }) {
        super::featured_remote::refresh().await;
    }
    let resolved = resolve_source(source, true, None, dev, operation.clone()).await?;
    let mut staged = Some(match resolved.fetched {
        Some(fetched) => fetched,
        None => fetch::fetch(&resolved.source, operation).await?,
    });
    let result = (|| {
        let fetched = staged.as_ref().unwrap();

        let id = fetched.manifest.id.as_str().to_string();
        if let PluginSource::Github {
            reference: Some(reference),
            ..
        } = &resolved.source
        {
            if crate::plugin::fetch::is_full_commit_sha(reference) {
                let expected = reference.to_ascii_lowercase();
                if fetched.resolved_commit.as_deref() != Some(expected.as_str()) {
                    bail!(
                        "pinned plugin source resolved to commit {:?}, expected {expected}",
                        fetched.resolved_commit
                    );
                }
            }
        }
        let (gate, verification) = candidate_gate(fetched, dev)?;
        let featured_verified = !dev && gate == FeaturedGate::Verified;
        reject_reserved_or_builtin(&fetched.manifest, gate, dev)?;
        reject_incompatible_host(&fetched.manifest)?;

        if super::plugins_dir()?.join(&id).exists() {
            return Err(PluginAlreadyInstalled { id }.into());
        }

        let capabilities = capability_strings(&fetched.manifest)?;
        let manifest_hash = PluginManifest::hash_bytes(&fetched.manifest_bytes);
        let trust = trust_label(featured_verified, dev);
        let env_policy = super::agent_integration::inherited_env_policy(
            &id,
            &fetched.manifest.agent_integrations,
        );
        let takeover_policy =
            super::agent_integration::TakeoverPolicy::for_manifest(&fetched.manifest).digest();
        let adapter_digests = super::agent_integration::adapter_digests(
            &fetched.tree,
            &fetched.manifest.agent_integrations,
        );
        let fingerprint = fingerprint(
            &fetched.tree_hash,
            fetched.asset_sha256.as_deref(),
            trust,
            env_policy.as_deref(),
            takeover_policy.as_deref(),
        );
        let persisted_source = persisted_source(&resolved.source, input);
        let validation = install_validation(featured_verified, dev, &persisted_source);

        Ok(PreparedInstall {
            verification,
            persisted_source,
            unverified: resolved.unverified,
            notice: resolved.notice,
            fetched: staged.take().unwrap(),
            featured_verified,
            dev,
            id,
            capabilities,
            manifest_hash,
            env_policy,
            takeover_policy,
            adapter_digests,
            fingerprint,
            validation,
        })
    })();
    if let Some(fetched) = staged {
        fetched.cleanup().await?;
    }
    result
}

#[derive(Serialize)]
struct PriorMetadata {
    config: Option<PluginConfig>,
    locked: Option<LockedPlugin>,
}

impl PriorMetadata {
    fn capture(id: &str) -> Result<Self> {
        Ok(Self {
            config: Config::load()?.plugins.get(id).cloned(),
            locked: Lockfile::load()?.get(id).cloned(),
        })
    }

    fn restore(&self, id: &str) -> Result<()> {
        let config_result = (|| -> Result<()> {
            let current = Config::load()?.plugins.remove(id);
            if current != self.config {
                update_config(|config| match &self.config {
                    Some(prior) => {
                        config.plugins.insert(id.to_owned(), prior.clone());
                    }
                    None => {
                        config.plugins.remove(id);
                    }
                })?;
            }
            Ok(())
        })();
        let lock_result = (|| -> Result<()> {
            let mut lock = Lockfile::load()?;
            if lock.get(id) != self.locked.as_ref() {
                match &self.locked {
                    Some(prior) => lock.upsert(id, prior.clone()),
                    None => {
                        lock.remove(id);
                    }
                }
                lock.save()?;
            }
            Ok(())
        })();
        match (config_result, lock_result) {
            (Ok(()), Ok(())) => Ok(()),
            (config, lock) => {
                bail!("target config restoration: {config:?}; target lock restoration: {lock:?}")
            }
        }
    }
}

fn apply_prepared_install(
    p: &PreparedInstall,
    node_env: &NodeEnv,
    log: &OperationLog,
) -> Result<InstallReport> {
    let final_dir = super::plugins_dir()?.join(&p.id);
    let _publication = crate::session::acquire_storage_flock(
        &crate::session::get_app_dir()?,
        &publication_lock_name(&p.id),
    )?;
    let prior = PriorMetadata::capture(&p.id)?;
    if final_dir.exists() {
        bail!(
            "{} is already installed; run `aoe plugin update {}` or uninstall it first",
            p.id,
            p.id
        );
    }
    ensure_candidate_current(&p.fetched, p.verification.as_ref(), p.dev)?;

    log.line(&format!(
        "installing {} {}",
        p.id, p.fetched.manifest.version
    ));
    if p.fetched.journals_publication() {
        with_publication_transaction(&p.fetched, &final_dir, &prior, false, |tree, journal| {
            place_publication_tree(journal.as_deref(), tree, &final_dir)?;
            settle_install(p, &final_dir, node_env, log, &prior, journal)
        })?;
    } else {
        move_into_place(&p.fetched, &final_dir)?;
        settle_install(p, &final_dir, node_env, log, &prior, None)?;
    }
    refresh_after_publication();
    log.line(&format!(
        "installed {} {}",
        p.id, p.fetched.manifest.version
    ));
    tracing::info!(target: "plugin.install", plugin = %p.id, version = %p.fetched.manifest.version, "plugin installed");

    Ok(InstallReport {
        id: p.id.clone(),
        version: p.fetched.manifest.version.clone(),
        capabilities: p.capabilities.clone(),
        granted: true,
        validation: p.validation,
    })
}

fn settle_install(
    p: &PreparedInstall,
    final_dir: &Path,
    node_env: &NodeEnv,
    log: &OperationLog,
    prior: &PriorMetadata,
    mut journal: Option<&mut publication::Journal>,
) -> Result<Option<std::fs::File>> {
    let built = (|| -> Result<()> {
        before_publication_build(
            &mut journal,
            final_dir,
            &p.fetched,
            p.verification.as_ref(),
            p.dev,
        )?;
        build_in_place(
            &p.id,
            final_dir,
            &p.fetched.manifest,
            node_env,
            log,
            p.fetched.budget,
        )?;
        ensure_build_kept_adapter_inputs(&p.id, final_dir, &p.fetched.manifest, &p.adapter_digests)
    })();
    if let Err(e) = built {
        if e.downcast_ref::<super::execution::RecoveryRequired>()
            .is_some()
        {
            return Err(e);
        }
        remove_published_tree(journal.as_deref(), final_dir).map_err(|error| {
            super::execution::RecoveryRequired(format!(
                "removing failed install {}: {error}; original failure: {e:#}",
                final_dir.display()
            ))
        })?;
        return Err(e);
    }

    #[cfg(any(test, debug_assertions))]
    fetch::test_gate::reach(final_dir, "metadata-commit");
    publication_working(&mut journal, final_dir)?;
    // Held through a rollback, so no adapter publishes for a grant that does not stand.
    let mut _grant_lock = None;
    // Returned through publication cleanup on success; released before config rollback on failure.
    let mut cache_lock = None;
    let persisted = (|| -> Result<()> {
        _grant_lock = Some(crate::acp::adapters::lock_grant(
            &crate::session::get_app_dir()?,
        )?);
        cache_lock = persist_install(
            &p.persisted_source,
            &p.id,
            CapabilityGrant {
                manifest_hash: p.manifest_hash.clone(),
                capabilities: p.capabilities.clone(),
                env_policy: p.env_policy.clone(),
                run_files: super::run_files::read(final_dir, &p.fetched.manifest)?,
                takeover_policy: p.takeover_policy.clone(),
                adapter_digests: p.adapter_digests.clone(),
                granted_at: crate::time::Timestamp::now(),
            },
            p.dev,
            || lock_candidate_current(&p.fetched, p.verification.as_ref(), p.dev),
        )?;
        write_lock(
            &p.id,
            &p.fetched,
            &p.manifest_hash,
            trust_label(p.featured_verified, p.dev),
        )
    })();
    if let Err(e) = persisted {
        drop(cache_lock.take());
        #[cfg(any(test, debug_assertions))]
        fetch::test_gate::reach(final_dir, "rollback");
        let metadata = prior.restore(&p.id);
        let tree = remove_published_tree(journal.as_deref(), final_dir);
        if metadata.is_err() || tree.is_err() {
            return Err(super::execution::RecoveryRequired(format!(
                "install {} failed: {e:#}; metadata restoration: {metadata:?}; tree restoration: {tree:?}", p.id
            )).into());
        }
        return Err(e);
    }
    publication_committed(journal, final_dir)?;
    Ok(cache_lock)
}

/// How a bundle apply may approve a plugin candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleInstallApproval {
    /// The configured publisher path: approve without a prompt, but only a candidate the featured
    /// index verifies or that is pinned to a full commit sha.
    Publisher,
    /// Interactive import without a preview: approve only a candidate that needs no approval.
    Interactive,
}

fn approve_bundle_candidate(
    prepared: &PreparedInstall,
    approval: &BundleInstallApproval,
) -> Result<()> {
    match approval {
        BundleInstallApproval::Publisher => {
            if prepared.featured_verified || pinned_to_commit(&prepared.fetched) {
                Ok(())
            } else {
                bail!(
                    "plugin {} is not featured-verified and not pinned to a full commit sha in @ref; the bundle cannot approve it unattended",
                    prepared.id
                );
            }
        }
        BundleInstallApproval::Interactive => {
            let build = build_steps(&prepared.fetched.manifest);
            if prepared.unverified
                || install_needs_consent(
                    &prepared.capabilities,
                    build,
                    &prepared.fetched.manifest.ui,
                    &prepared.fetched.manifest.agent_integrations,
                )
            {
                bail!(
                    "plugin {} needs approval; run `aoe plugin install {}` to review and approve it, then apply the bundle again to report it as preserved",
                    prepared.id, prepared.persisted_source
                );
            }
            Ok(())
        }
    }
}

fn pinned_to_commit(fetched: &FetchedPlugin) -> bool {
    let Some(reference) = fetched.source.reference() else {
        return false;
    };
    crate::plugin::fetch::is_full_commit_sha(reference)
        && fetched
            .resolved_commit
            .as_deref()
            .is_some_and(|sha| sha.eq_ignore_ascii_case(reference))
}

/// Install one bundle plugin with its approval decision made against the prepared candidate.
pub async fn install_bundle_plugin(
    input: &str,
    approval: BundleInstallApproval,
    dev: bool,
    log: OperationLog,
) -> Result<InstallReport> {
    let operation = begin_operation()?;
    let prepared = prepare_install(input, dev, Some(operation.clone())).await?;
    if let Err(error) = approve_bundle_candidate(&prepared, &approval) {
        prepared.fetched.cleanup().await?;
        return Err(error);
    }
    let node_env = apply_node_env(&prepared.fetched.manifest).await;
    tokio::task::spawn_blocking(move || {
        finish_publication(
            operation,
            prepared,
            |p| apply_prepared_install(p, &node_env, &log),
            |p| p.fetched.close(),
        )
    })
    .await
    .context("plugin install task failed")?
}

pub async fn install(input: &str, assume_yes: bool, dev: bool) -> Result<InstallReport> {
    let operation = begin_operation()?;
    let prepared = prepare_install(input, dev, Some(operation.clone())).await?;
    eprintln!("{}", prepared.notice);
    let approval = (|| -> Result<()> {
        if prepared.unverified && !assume_yes && !confirm_unverified()? {
            bail!("install cancelled; the unverified source was not approved");
        }
        let build = build_steps(&prepared.fetched.manifest);
        let granted = if assume_yes
            || !install_needs_consent(
                &prepared.capabilities,
                build,
                &prepared.fetched.manifest.ui,
                &prepared.fetched.manifest.agent_integrations,
            ) {
            true
        } else {
            confirm_capabilities(
                &prepared.id,
                &prepared.capabilities,
                &prepared.fetched.manifest.ui,
                build,
                &prepared.fetched.manifest.agent_integrations,
            )?
        };
        if !granted {
            bail!("install cancelled; no capabilities were granted");
        }
        Ok(())
    })();
    if let Err(error) = approval {
        prepared.fetched.cleanup().await?;
        return Err(error);
    }
    let node_env = apply_node_env(&prepared.fetched.manifest).await;
    tokio::task::spawn_blocking(move || {
        finish_publication(
            operation,
            prepared,
            |p| apply_prepared_install(p, &node_env, &OperationLog::Inherit),
            |p| p.fetched.close(),
        )
    })
    .await
    .context("plugin install task failed")?
}

pub async fn preview_install(input: &str, dev: bool) -> Result<InstallConsent> {
    let operation = begin_operation()?;
    let p = prepare_install(input, dev, Some(operation)).await?;
    let consent = InstallConsent {
        id: p.id.clone(),
        version: p.fetched.manifest.version.clone(),
        source: p.persisted_source,
        notice: p.notice,
        unverified: p.unverified,
        validation: p.validation.as_str().to_string(),
        capabilities: p.capabilities,
        ui: ui_views(&p.fetched.manifest.ui),
        build_steps: build_steps(&p.fetched.manifest)
            .iter()
            .map(|s| s.command.join(" "))
            .collect(),
        agent_integrations: disclosure_integrations(&p.id, &p.fetched.manifest.agent_integrations),
        sandbox_report_dir: crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER.to_string(),
        fingerprint: p.fingerprint,
    };
    p.fetched.cleanup().await?;
    Ok(consent)
}

pub async fn apply_install(
    input: &str,
    expected_fingerprint: &str,
    dev: bool,
    log: OperationLog,
) -> Result<InstallReport> {
    let operation = begin_operation()?;
    let prepared = prepare_install(input, dev, Some(operation.clone())).await?;
    if prepared.fingerprint != expected_fingerprint {
        prepared.fetched.cleanup().await?;
        bail!(
            "the plugin at {input} changed since it was shown; review it again before installing"
        );
    }
    let node_env = apply_node_env(&prepared.fetched.manifest).await;
    tokio::task::spawn_blocking(move || {
        finish_publication(
            operation,
            prepared,
            |p| apply_prepared_install(p, &node_env, &log),
            |p| p.fetched.close(),
        )
    })
    .await
    .context("plugin install task failed")?
}

pub async fn update(id: &str, assume_yes: bool) -> Result<InstallReport> {
    let mode = if assume_yes {
        ConsentMode::AssumeYes
    } else {
        ConsentMode::Interactive
    };
    match update_with_consent(id, mode).await? {
        UpdateOutcome::Applied(report) => Ok(report),
        UpdateOutcome::Skipped { id, reason, .. } => {
            bail!("update for {id} was skipped unexpectedly: {reason}")
        }
    }
}

pub async fn update_clean(id: &str) -> Result<UpdateOutcome> {
    update_with_consent(id, ConsentMode::CleanOnlyNonInteractive).await
}

struct Prepared {
    verification: Option<CandidateVerification>,
    id: String,
    source_str: String,
    notice: String,
    fetched: FetchedPlugin,
    featured_verified: bool,
    dev: bool,
    prior_grant: Option<CapabilityGrant>,
    capabilities: Vec<String>,
    manifest_hash: String,
    env_policy: Option<String>,
    takeover_policy: Option<String>,
    adapter_digests: BTreeMap<String, String>,
    fingerprint: String,
    prior_fingerprint: Option<String>,
    prior_requested_ref: Option<String>,
    prior_resolved_commit: Option<String>,
    target_requested_ref: Option<String>,
    target_resolved_commit: Option<String>,
    from_version: String,
    caps_changed: bool,
    added_capabilities: Vec<String>,
    removed_capabilities: Vec<String>,
    build_changed: bool,
    ui_changed: bool,
    agents_changed: bool,
    runtime_change: Option<String>,
    trust_downgrade: bool,
    replaced_files: Vec<String>,
    needs_consent: bool,
    installed_matches_source: bool,
    stays_active_if_declined: bool,
}

/// The consent structures serialize to the CLI/TUI/web disclosures, so their
/// agent commands carry the display-escaped form rather than the raw bytes.
/// The runnable command in the manifest is never altered.
fn disclosure_integrations(
    plugin_id: &str,
    integrations: &[AgentIntegrationContribution],
) -> Vec<AgentIntegrationContribution> {
    integrations
        .iter()
        .map(|integration| {
            let mut out = integration.clone();
            if let Some(command) = &out.command {
                out.command = Some(super::agent_integration::display_command(command));
            }
            if !super::agent_integration::applies_sandbox_mounts(plugin_id, integration) {
                out.sandbox_mounts.clear();
            }
            if let Some(acp) = &mut out.acp {
                if acp.env == AcpEnv::default()
                    && super::agent_integration::takes_over(plugin_id, integration)
                {
                    if let Some(inherited) =
                        crate::acp::AgentRegistry::builtin_env_for(&integration.tool)
                    {
                        acp.env = inherited;
                    }
                }
                escape_acp(acp);
            }
            out
        })
        .collect()
}

/// Display-escape every free-form string of an `acp` declaration, `proxy.command` included.
fn escape_acp(acp: &mut AcpDeclaration) {
    use super::agent_integration::display_command as esc;
    let escape_all = |values: &mut Vec<String>| values.iter_mut().for_each(|v| *v = esc(v));
    acp.id = esc(&acp.id);
    acp.display_name = esc(&acp.display_name);
    acp.proxy.command = esc(&acp.proxy.command);
    escape_all(&mut acp.aliases);
    escape_all(&mut acp.adapter_args);
    escape_all(&mut acp.env.allowlist);
    escape_all(&mut acp.env.host_only);
    acp.env.defaults = std::mem::take(&mut acp.env.defaults)
        .into_iter()
        .map(|(key, value)| (esc(&key), esc(&value)))
        .collect();
    if let Some(adapter) = &mut acp.adapter {
        adapter.upstream_package = esc(&adapter.upstream_package);
        adapter.upstream_pin = esc(&adapter.upstream_pin);
        adapter.package_dir = esc(&adapter.package_dir);
    }
    if let Some(compat) = &mut acp.compat {
        compat.expected_agent_name = compat.expected_agent_name.as_deref().map(esc);
        compat.min_version = compat.min_version.as_deref().map(esc);
        compat.capability_min_versions = std::mem::take(&mut compat.capability_min_versions)
            .into_iter()
            .map(|(name, min)| (esc(&name), esc(&min)))
            .collect();
    }
    acp.profile
        .modes
        .iter_mut()
        .for_each(|mode| mode.id = esc(&mode.id));
    acp.profile.initial_mode = acp.profile.initial_mode.as_deref().map(esc);
}

/// Binds a confirmation to the package and the effective host policy shown with it.
fn fingerprint(
    tree_hash: &str,
    asset_sha256: Option<&str>,
    trust: &str,
    env_policy: Option<&str>,
    takeover_policy: Option<&str>,
) -> String {
    let mut value = format!(
        "{tree_hash}|{}|{trust}|{}",
        asset_sha256.unwrap_or(""),
        env_policy.unwrap_or("")
    );
    if let Some(policy) = takeover_policy {
        value.push('|');
        value.push_str(policy);
    }
    value
}

pub(super) fn installed_manifest(id: &str) -> Option<(PluginManifest, String)> {
    let bytes = std::fs::read(super::plugins_dir().ok()?.join(id).join("aoe-plugin.toml")).ok()?;
    let hash = PluginManifest::hash_bytes(&bytes);
    let manifest = PluginManifest::from_toml_str(std::str::from_utf8(&bytes).ok()?).ok()?;
    Some((manifest, hash))
}

fn agent_integrations_changed(
    previous: Option<&[AgentIntegrationContribution]>,
    current: &[AgentIntegrationContribution],
) -> bool {
    let Some(previous) = previous else {
        return !current.is_empty();
    };
    current.iter().any(|current| {
        previous
            .iter()
            .find(|previous| previous.tool == current.tool)
            .is_none_or(|previous| previous != current)
    })
}

async fn prepare_update(
    id: &str,
    allow_local_source: bool,
    refresh_list: bool,
    operation: Option<Arc<StorageFlock>>,
) -> Result<Prepared> {
    let config = Config::load()?;
    let plugin_config = config
        .plugins
        .get(id)
        .ok_or_else(|| anyhow!("{id} is not installed; see `aoe plugin list`"))?;
    let source_str = plugin_config
        .source
        .clone()
        .ok_or_else(|| anyhow!("{id} is a builtin plugin; there is nothing to update"))?;
    let prior_grant = plugin_config.grant.clone();
    let dev = plugin_config.dev;

    let source = PluginSource::parse(&source_str)?;
    if !allow_local_source && (dev || matches!(source, PluginSource::Local(_))) {
        bail!("local plugin directories and --dev require a verified local Unix socket peer");
    }
    if refresh_list && matches!(source, PluginSource::Github { .. }) {
        super::featured_remote::refresh().await;
    }
    let lock = Lockfile::load()?;
    let installed = lock
        .get(id)
        .map(|locked| locked.version.clone())
        .or_else(|| installed_manifest(id).map(|(manifest, _)| manifest.version));
    let withdrawn = if let Some(version) = installed.as_deref().filter(|_| !dev) {
        FeaturedIndex::load()?.is_revoked(id, version)
    } else {
        false
    };
    // Missing version metadata does not authorize an unordered fallback.
    let floor = (!withdrawn).then_some(installed.as_deref().unwrap_or_default());
    let resolved = match resolve_source(source, false, floor, dev, operation.clone()).await {
        Ok(resolved) => resolved,
        Err(error) => {
            if let Some(blocked) = error.downcast_ref::<fetch::ReplacementRequiresNewerHost>() {
                anyhow::ensure!(blocked.id == id,
                    "source {source_str:?} now resolves to plugin {:?}, not {id}. Your plugins did not change.", blocked.id);
            }
            return Err(error);
        }
    };
    let mut staged = Some(match resolved.fetched {
        Some(fetched) => fetched,
        None => fetch::fetch(&resolved.source, operation).await?,
    });
    let result = (|| {
        let fetched = staged.as_ref().unwrap();
        if fetched.manifest.id.as_str() != id {
            bail!(
                "source {source_str:?} now resolves to plugin {:?}, not {id}",
                fetched.manifest.id.as_str()
            );
        }
        let (gate, capabilities, verification) = review_update_candidate(fetched, dev)?;
        let featured_verified = !dev && gate == FeaturedGate::Verified;

        let manifest_hash = PluginManifest::hash_bytes(&fetched.manifest_bytes);
        let installed = prior_grant.as_ref().and_then(|_| installed_manifest(id));
        let installed_dir = super::plugins_dir()?.join(id);
        let grant_valid = installed.as_ref().is_some_and(|(manifest, hash)| {
            prior_grant.as_ref().is_some_and(|grant| {
                super::registry::grant_covers(grant, manifest, hash, &installed_dir)
            })
        });
        let (replaced_files, replaced_digests) = prior_grant
            .as_ref()
            .map(|grant| {
                let manifest = installed.as_ref().map(|(manifest, _)| manifest);
                let now =
                    super::run_files::read_replaced(&installed_dir, manifest, &grant.run_files);
                (super::run_files::changed(&grant.run_files, &now), now)
            })
            .unwrap_or_default();
        let prior_grant = prior_grant.filter(|_| grant_valid);
        let installed_matches_source = grant_valid
            && installed
                .as_ref()
                .is_some_and(|(_, hash)| hash == &manifest_hash);
        let previous_agent_integrations = installed
            .as_ref()
            .filter(|(_, hash)| {
                prior_grant
                    .as_ref()
                    .is_some_and(|grant| &grant.manifest_hash == hash)
            })
            .map(|(manifest, _)| manifest.agent_integrations.as_slice());
        let stays_active_if_declined = grant_valid
            && plugin_config.enabled
            && super::registry()
                .get(id)
                .is_some_and(|plugin| plugin.active());

        let prior_locked = lock.get(id);
        let prior_tree_hash = prior_locked
            .map(|l| l.tree_hash.clone())
            .unwrap_or_default();
        let prior_was_release_binary = prior_locked.is_some_and(|l| l.asset_sha256.is_some());
        let prior_trust = prior_locked.map(|l| l.trust.clone()).unwrap_or_default();
        let from_version = prior_locked
            .map(|l| l.version.clone())
            .unwrap_or_else(|| "?".to_string());
        let prior_requested_ref = prior_locked.and_then(|l| l.requested_ref.clone());
        let prior_resolved_commit = prior_locked.and_then(|l| l.resolved_commit.clone());
        let target_requested_ref = fetched.requested_ref.clone();
        let target_resolved_commit = fetched.resolved_commit.clone();

        let trust = trust_label(featured_verified, dev);
        let env_policy = super::agent_integration::inherited_env_policy(
            id,
            &fetched.manifest.agent_integrations,
        );
        let takeover_policy =
            super::agent_integration::TakeoverPolicy::for_manifest(&fetched.manifest).digest();
        let prior_takeover_policy = installed.as_ref().and_then(|(manifest, _)| {
            super::agent_integration::TakeoverPolicy::for_manifest(manifest).digest()
        });
        let adapter_digests = super::agent_integration::adapter_digests(
            &fetched.tree,
            &fetched.manifest.agent_integrations,
        );
        let prior_fingerprint = prior_locked.map(|l| {
            let prior_policy = installed.as_ref().and_then(|(manifest, _)| {
                super::agent_integration::inherited_env_policy(id, &manifest.agent_integrations)
            });
            fingerprint(
                &l.tree_hash,
                l.asset_sha256.as_deref(),
                &l.trust,
                prior_policy.as_deref(),
                prior_takeover_policy.as_deref(),
            )
        });
        let mut fingerprint = fingerprint(
            &fetched.tree_hash,
            fetched.asset_sha256.as_deref(),
            trust,
            env_policy.as_deref(),
            takeover_policy.as_deref(),
        );
        // Any change to the files the preview names, or to their contents, needs a new one. With
        // none there is no suffix, so the result still compares equal to `prior_fingerprint`.
        if !replaced_files.is_empty() {
            let edits = format!("{replaced_files:?}{replaced_digests:?}");
            let edits = PluginManifest::hash_bytes(edits.as_bytes());
            fingerprint = format!("{fingerprint}|{edits}");
        }

        let prior_caps: BTreeSet<&str> = prior_grant
            .as_ref()
            .map(|g| g.capabilities.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let new_caps: BTreeSet<&str> = capabilities.iter().map(String::as_str).collect();
        let caps_changed = prior_caps != new_caps;
        let added_capabilities: Vec<String> = new_caps
            .difference(&prior_caps)
            .map(|s| s.to_string())
            .collect();
        let removed_capabilities: Vec<String> = prior_caps
            .difference(&new_caps)
            .map(|s| s.to_string())
            .collect();

        let manifest_changed =
            prior_grant.as_ref().map(|g| g.manifest_hash.as_str()) != Some(manifest_hash.as_str());
        let tree_changed = if prior_tree_hash.is_empty() {
            manifest_changed
        } else {
            prior_tree_hash != fetched.tree_hash
        };
        let build_changed = tree_changed && !build_steps(&fetched.manifest).is_empty();
        let ui_changed = manifest_changed && !fetched.manifest.ui.is_empty();
        let adapters_changed = prior_grant
            .as_ref()
            .is_some_and(|g| g.adapter_digests != adapter_digests);
        let agents_changed = adapters_changed
            || agent_integrations_changed(
                previous_agent_integrations,
                &fetched.manifest.agent_integrations,
            );
        let new_is_release_binary = matches!(
            fetched.manifest.runtime,
            Some(RuntimeSpec::ReleaseBinary { .. })
        );
        let runtime_change = if new_is_release_binary && !prior_was_release_binary {
            Some(
                "the worker uses a prebuilt release binary (opaque, not source-auditable)"
                    .to_string(),
            )
        } else if prior_was_release_binary && !new_is_release_binary {
            Some(
                "the worker is now an in-tree command (previously a prebuilt release binary)"
                    .to_string(),
            )
        } else {
            None
        };
        let trust_downgrade = prior_trust == "featured" && !featured_verified;

        let env_changed = prior_grant
            .as_ref()
            .is_some_and(|g| g.env_policy != env_policy);

        let needs_consent = (!capabilities.is_empty() && caps_changed)
            || env_changed
            || build_changed
            || ui_changed
            || agents_changed
            || runtime_change.is_some()
            || trust_downgrade
            || !grant_valid;

        Ok(Prepared {
            verification,
            id: id.to_string(),
            source_str,
            notice: resolved.notice,
            fetched: staged.take().unwrap(),
            featured_verified,
            dev,
            prior_grant,
            capabilities,
            manifest_hash,
            env_policy,
            takeover_policy,
            adapter_digests,
            fingerprint,
            prior_fingerprint,
            prior_requested_ref,
            prior_resolved_commit,
            target_requested_ref,
            target_resolved_commit,
            from_version,
            caps_changed,
            added_capabilities,
            removed_capabilities,
            build_changed,
            ui_changed,
            agents_changed,
            runtime_change,
            trust_downgrade,
            replaced_files,
            needs_consent,
            installed_matches_source,
            stays_active_if_declined,
        })
    })();
    if let Some(fetched) = staged {
        fetched.cleanup().await?;
    }
    result
}

fn ensure_approved(id: &str, needs_consent: bool, grant: Option<&CapabilityGrant>) -> Result<()> {
    if needs_consent && grant.is_none() {
        bail!("update cancelled for {id}; the previously trusted version was kept");
    }
    Ok(())
}

fn apply_prepared(
    prepared: &Prepared,
    grant: Option<CapabilityGrant>,
    node_env: &NodeEnv,
    log: &OperationLog,
) -> Result<InstallReport> {
    let id = prepared.id.as_str();
    let final_dir = super::plugins_dir()?.join(id);
    ensure_approved(id, prepared.needs_consent, grant.as_ref())?;
    let _publication = crate::session::acquire_storage_flock(
        &crate::session::get_app_dir()?,
        &publication_lock_name(id),
    )?;
    ensure_candidate_current(
        &prepared.fetched,
        prepared.verification.as_ref(),
        prepared.dev,
    )?;
    log.line(&format!(
        "updating {id} to {}",
        prepared.fetched.manifest.version
    ));
    let prior = PriorMetadata::capture(id)?;
    let installed = installed_manifest(id).map(|(manifest, _)| manifest);
    let cleanup = persist_suggestions_cleanup(
        id,
        suggestions_spec_changed(installed.as_ref(), &prepared.fetched.manifest),
    )?;
    let granted = grant.is_some();
    // Held through a rollback, so no adapter publishes for a grant that does not stand.
    let mut _grant_lock = None;
    let replaced = replace_and_build(
        (&prepared.fetched, prepared.verification.as_ref()),
        prepared.dev,
        &final_dir,
        node_env,
        log,
        || {
            ensure_build_kept_adapter_inputs(
                id,
                &final_dir,
                &prepared.fetched.manifest,
                &prepared.adapter_digests,
            )?;
            // The build may have made or changed them.
            let grant = match grant {
                Some(grant) => Some(CapabilityGrant {
                    run_files: super::run_files::read(&final_dir, &prepared.fetched.manifest)?,
                    ..grant
                }),
                None => None,
            };
            _grant_lock = Some(crate::acp::adapters::lock_grant(
                &crate::session::get_app_dir()?,
            )?);
            let cache_lock = persist_update(id, &prepared.source_str, grant, || {
                lock_candidate_current(
                    &prepared.fetched,
                    prepared.verification.as_ref(),
                    prepared.dev,
                )
            })?;
            write_lock(
                id,
                &prepared.fetched,
                &prepared.manifest_hash,
                trust_label(prepared.featured_verified, prepared.dev),
            )?;
            Ok(cache_lock)
        },
        &prior,
    );
    drop(_grant_lock);
    if let Err(error) = replaced {
        // Page files listed while the rejected tree was in place must not outlive it. Without a confirmed
        // rollback both trees may be on disk, so the registry and cleanup marker stay until recovery.
        if error
            .downcast_ref::<super::execution::RecoveryRequired>()
            .is_none()
        {
            // The old build and what it published still stand after rollback.
            if cleanup == Cleanup::Persisted {
                if let Err(cleanup_error) = finish_suggestions_cleanup(id) {
                    tracing::warn!(target: "plugin.install", plugin = %id, %cleanup_error, "rollback left suggestions cleanup pending");
                }
            }
            // Defaults would turn off other plugins, so an unreadable config keeps the live registry.
            if let Err(config_error) = super::reload_after_publication() {
                tracing::warn!(target: "plugin.install", plugin = %id, "registry kept after the rollback: {config_error:#}");
                super::registry().forget_page_folders(id);
            }
        }
        return Err(error);
    }
    refresh_after_publication();
    tracing::info!(target: "plugin.install", plugin = %id, version = %prepared.fetched.manifest.version, "plugin updated");

    if prepared.caps_changed && !granted {
        eprintln!(
            "{id} updated but its capability set changed; it stays inactive until you re-approve with `aoe plugin update {id}`."
        );
    }

    Ok(InstallReport {
        id: id.to_string(),
        version: prepared.fetched.manifest.version.clone(),
        capabilities: prepared.capabilities.clone(),
        granted,
        validation: install_validation(
            prepared.featured_verified,
            prepared.dev,
            &prepared.source_str,
        ),
    })
}

async fn update_with_consent(id: &str, mode: ConsentMode) -> Result<UpdateOutcome> {
    let operation = begin_operation()?;
    // An automatic update takes the list the Daemon last fetched, if the user lets it fetch.
    let asked = mode != ConsentMode::CleanOnlyNonInteractive;
    let prepared = prepare_update(id, true, asked, Some(operation.clone())).await?;
    if mode != ConsentMode::CleanOnlyNonInteractive {
        eprintln!("{}", prepared.notice);
    }
    if prepared.needs_consent && mode == ConsentMode::CleanOnlyNonInteractive {
        let skipped = UpdateOutcome::Skipped {
            id: id.to_string(),
            reason: skip_reason(&prepared),
            fingerprint: prepared.fingerprint.clone(),
        };
        prepared.fetched.cleanup().await?;
        return Ok(skipped);
    }

    let grant = (|| -> Result<Option<CapabilityGrant>> {
        Ok(if prepared.needs_consent {
            if mode == ConsentMode::AssumeYes
                || confirm_capabilities(
                    id,
                    &prepared.capabilities,
                    &prepared.fetched.manifest.ui,
                    build_steps(&prepared.fetched.manifest),
                    &prepared.fetched.manifest.agent_integrations,
                )?
            {
                Some(CapabilityGrant {
                    manifest_hash: prepared.manifest_hash.clone(),
                    capabilities: prepared.capabilities.clone(),
                    env_policy: prepared.env_policy.clone(),
                    run_files: Default::default(),
                    takeover_policy: prepared.takeover_policy.clone(),
                    adapter_digests: prepared.adapter_digests.clone(),
                    granted_at: crate::time::Timestamp::now(),
                })
            } else {
                None
            }
        } else if prepared.capabilities.is_empty() {
            Some(CapabilityGrant {
                manifest_hash: prepared.manifest_hash.clone(),
                capabilities: vec![],
                env_policy: prepared.env_policy.clone(),
                run_files: Default::default(),
                takeover_policy: prepared.takeover_policy.clone(),
                adapter_digests: prepared.adapter_digests.clone(),
                granted_at: crate::time::Timestamp::now(),
            })
        } else {
            prepared.prior_grant.clone().map(|g| CapabilityGrant {
                manifest_hash: prepared.manifest_hash.clone(),
                capabilities: g.capabilities,
                env_policy: prepared.env_policy.clone(),
                run_files: Default::default(),
                takeover_policy: prepared.takeover_policy.clone(),
                adapter_digests: prepared.adapter_digests.clone(),
                granted_at: g.granted_at,
            })
        })
    })();
    let grant = match grant {
        Ok(grant) => grant,
        Err(error) => {
            prepared.fetched.cleanup().await?;
            return Err(error);
        }
    };

    finish_update(prepared, grant, operation, |manifest| async move {
        apply_node_env(&manifest).await
    })
    .await
}

/// Refuses an unapproved update before `provision` can fetch Node or any
/// build runs.
async fn finish_update<F, Fut>(
    prepared: Prepared,
    grant: Option<CapabilityGrant>,
    operation: Arc<StorageFlock>,
    provision: F,
) -> Result<UpdateOutcome>
where
    F: FnOnce(PluginManifest) -> Fut,
    Fut: std::future::Future<Output = NodeEnv>,
{
    if let Err(error) = ensure_approved(&prepared.id, prepared.needs_consent, grant.as_ref()) {
        prepared.fetched.cleanup().await?;
        return Err(error);
    }
    let node_env = provision(prepared.fetched.manifest.clone()).await;
    let report = tokio::task::spawn_blocking(move || {
        finish_publication(
            operation,
            prepared,
            |p| apply_prepared(p, grant, &node_env, &OperationLog::Inherit),
            |p| p.fetched.close(),
        )
    })
    .await
    .context("plugin update task failed")??;
    Ok(UpdateOutcome::Applied(report))
}

fn consent_of(p: &Prepared, changelog: UpdateChangelog) -> UpdateConsent {
    UpdateConsent {
        id: p.id.clone(),
        from_version: p.from_version.clone(),
        to_version: p.fetched.manifest.version.clone(),
        prior_capabilities: p
            .prior_grant
            .as_ref()
            .map(|g| g.capabilities.clone())
            .unwrap_or_default(),
        new_capabilities: p.capabilities.clone(),
        added_capabilities: p.added_capabilities.clone(),
        removed_capabilities: p.removed_capabilities.clone(),
        ui: ui_views(&p.fetched.manifest.ui),
        build_steps: build_steps(&p.fetched.manifest)
            .iter()
            .map(|s| s.command.join(" "))
            .collect(),
        agent_integrations: disclosure_integrations(&p.id, &p.fetched.manifest.agent_integrations),
        sandbox_report_dir: crate::hooks::HOOK_STATUS_BASE_IN_CONTAINER.to_string(),
        runtime_change: p.runtime_change.clone(),
        trust_downgrade: p.trust_downgrade,
        replaced_files: p.replaced_files.clone(),
        fingerprint: p.fingerprint.clone(),
        stays_active_if_declined: p.stays_active_if_declined,
        changelog,
    }
}

async fn changelog_of(p: &Prepared) -> UpdateChangelog {
    let source = match PluginSource::parse(&p.source_str) {
        Ok(s) => s,
        Err(_) => return UpdateChangelog::unavailable("Changelog unavailable."),
    };
    super::changelog::build(
        &source,
        p.prior_requested_ref.as_deref(),
        p.prior_resolved_commit.as_deref(),
        p.target_requested_ref.as_deref(),
        p.target_resolved_commit.as_deref(),
    )
    .await
}

pub async fn preview_update(id: &str, allow_local_source: bool) -> Result<UpdatePreview> {
    let operation = begin_operation()?;
    let prepared = prepare_update(id, allow_local_source, true, Some(operation)).await?;
    let preview = if prepared.prior_fingerprint.as_ref() == Some(&prepared.fingerprint)
        && prepared.installed_matches_source
    {
        UpdatePreview::NoUpdate {
            fingerprint: prepared.fingerprint,
            notice: prepared.notice,
        }
    } else {
        let changelog = changelog_of(&prepared).await;
        if !prepared.needs_consent {
            UpdatePreview::SafeUpdate {
                to_version: prepared.fetched.manifest.version.clone(),
                fingerprint: prepared.fingerprint,
                changelog,
                notice: prepared.notice,
            }
        } else {
            let dismissed = Config::load()
                .ok()
                .and_then(|c| c.plugins.get(id).and_then(|p| p.dismissed_update.clone()))
                .as_deref()
                == Some(prepared.fingerprint.as_str());
            UpdatePreview::ConsentRequired {
                consent: Box::new(consent_of(&prepared, changelog)),
                dismissed,
                notice: prepared.notice,
            }
        }
    };
    prepared.fetched.cleanup().await?;
    Ok(preview)
}

pub async fn apply_update(
    id: &str,
    expected_fingerprint: Option<String>,
    allow_local_source: bool,
    log: OperationLog,
) -> Result<InstallReport> {
    let operation = begin_operation()?;
    let prepared = prepare_update(id, allow_local_source, true, Some(operation.clone())).await?;
    match &expected_fingerprint {
        Some(expected) if *expected != prepared.fingerprint => {
            prepared.fetched.cleanup().await?;
            bail!(
                "the available update for {id} changed since it was shown; review it again before approving"
            );
        }
        None if prepared.needs_consent => {
            prepared.fetched.cleanup().await?;
            bail!("approving the update for {id} requires the fingerprint it was previewed with");
        }
        _ => {}
    }
    let grant = Some(CapabilityGrant {
        manifest_hash: prepared.manifest_hash.clone(),
        capabilities: prepared.capabilities.clone(),
        env_policy: prepared.env_policy.clone(),
        run_files: Default::default(),
        takeover_policy: prepared.takeover_policy.clone(),
        adapter_digests: prepared.adapter_digests.clone(),
        granted_at: crate::time::Timestamp::now(),
    });
    let node_env = apply_node_env(&prepared.fetched.manifest).await;
    tokio::task::spawn_blocking(move || {
        finish_publication(
            operation,
            prepared,
            |p| apply_prepared(p, grant, &node_env, &log),
            |p| p.fetched.close(),
        )
    })
    .await
    .context("plugin update task failed")?
}

#[derive(Debug, Clone, Serialize)]
pub struct ReapproveConsent {
    pub id: String,
    pub version: String,
    pub validation: String,
    pub capabilities: Vec<String>,
    pub ui: Vec<UiView>,
    pub agent_integrations: Vec<AgentIntegrationContribution>,
    pub fingerprint: String,
    /// The adapter input digests this approval grants.
    pub adapter_digests: BTreeMap<String, String>,
    /// Files the plugin runs that differ from the last approval.
    pub changed_files: Vec<String>,
}

pub fn reapprove_consent(id: &str) -> Result<ReapproveConsent> {
    reapproval(id).map(|(consent, _)| consent)
}

fn reapproval(id: &str) -> Result<(ReapproveConsent, CapabilityGrant)> {
    let registry = super::registry();
    let plugin = registry
        .get(id)
        .ok_or_else(|| anyhow!("unknown plugin {id:?}; see `aoe plugin list`"))?;
    if plugin.builtin() {
        bail!("{id} is a builtin plugin; it is always granted");
    }
    let adapter_digests = plugin
        .dir
        .as_deref()
        .map(|dir| {
            super::agent_integration::adapter_digests(dir, &plugin.manifest.agent_integrations)
        })
        .unwrap_or_default();
    let run_files = match &plugin.dir {
        Some(dir) => super::run_files::read(dir, &plugin.manifest)
            .with_context(|| format!("reading the files {id} runs"))?,
        None => Default::default(),
    };
    let approved = Config::load()?
        .plugins
        .get(id)
        .and_then(|p| Some(p.grant.as_ref()?.run_files.clone()))
        .unwrap_or_default();
    let changed_files = super::run_files::changed(&approved, &run_files);
    let grant = CapabilityGrant {
        manifest_hash: plugin.manifest_hash.clone(),
        capabilities: capability_strings(&plugin.manifest)?,
        env_policy: super::agent_integration::inherited_env_policy(
            id,
            &plugin.manifest.agent_integrations,
        ),
        run_files,
        takeover_policy: super::agent_integration::TakeoverPolicy::for_manifest(&plugin.manifest)
            .digest(),
        adapter_digests,
        granted_at: crate::time::Timestamp::now(),
    };
    let policy = fingerprint(
        &grant.manifest_hash,
        None,
        plugin.validation.as_str(),
        grant.env_policy.as_deref(),
        grant.takeover_policy.as_deref(),
    );
    let files = PluginManifest::hash_bytes(format!("{:?}", grant.run_files).as_bytes());
    let consent = ReapproveConsent {
        id: id.to_string(),
        version: plugin.manifest.version.clone(),
        validation: plugin.validation.as_str().to_string(),
        capabilities: grant.capabilities.clone(),
        ui: ui_views(&plugin.manifest.ui),
        agent_integrations: disclosure_integrations(id, &plugin.manifest.agent_integrations),
        fingerprint: format!("{policy}|{files}"),
        adapter_digests: grant.adapter_digests.clone(),
        changed_files,
    };
    Ok((consent, grant))
}

pub fn approve_installed(
    id: &str,
    expected_fingerprint: &str,
    expected_adapter_digests: &BTreeMap<String, String>,
) -> Result<()> {
    let _operation = begin_operation()?;
    super::reload_registry();
    let (consent, grant) = reapproval(id)?;
    if consent.fingerprint != expected_fingerprint
        || &consent.adapter_digests != expected_adapter_digests
    {
        bail!("{id} or its effective approval policy changed since disclosure; review it again");
    }
    update_config(|config| {
        let Some(entry) = config.plugins.get_mut(id) else {
            bail!("{id} is not an installed external plugin");
        };
        if entry.source.is_none() {
            bail!("{id} is not an installed external plugin");
        }
        entry.grant = Some(grant);
        Ok(())
    })??;
    super::reload_registry();
    Ok(())
}

pub fn nudge_daemon_enabled(changes: Vec<(String, bool)>) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    static IN_FLIGHT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    if changes.is_empty() {
        return;
    }
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    tokio::spawn(async move {
        let _serialize = IN_FLIGHT.lock().await;
        if GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        let Ok(endpoint) = crate::acp::client::discovery::discover_local() else {
            return;
        };
        let client = match crate::acp::client::HttpClient::new(endpoint) {
            Ok(client) => client,
            Err(e) => {
                tracing::warn!("plugin toggle: daemon client build failed: {e}");
                return;
            }
        };
        for (id, enabled) in changes {
            if GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            // Re-read persisted intent; never replay an enabled value after
            // releasing the settings operation lease.
            if let Err(e) = client.restart_plugin_worker(&id).await {
                tracing::warn!(
                    "plugin toggle: daemon did not refresh {id} (saved enabled={enabled}): {e}; restart the daemon or toggle from the dashboard"
                );
            }
        }
    });
}

pub fn dismiss_update(id: &str, fingerprint: &str) -> Result<()> {
    let _operation = begin_operation()?;
    update_config(|config| {
        let Some(entry) = config.plugins.get_mut(id) else {
            bail!("{id} is not an installed external plugin");
        };
        if entry.source.is_none() {
            bail!("{id} is not an installed external plugin");
        }
        entry.dismissed_update = Some(fingerprint.to_string());
        Ok(())
    })?
}

fn skip_reason(prepared: &Prepared) -> String {
    let mut parts = Vec::new();
    if prepared.caps_changed {
        parts.push("capability change");
    }
    if prepared.build_changed {
        parts.push("build-step change");
    }
    if prepared.ui_changed {
        parts.push("UI change");
    }
    if prepared.agents_changed {
        parts.push("agent launch change");
    }
    if prepared.runtime_change.is_some() {
        parts.push("runtime change");
    }
    if prepared.trust_downgrade {
        parts.push("trust downgrade");
    }
    if !prepared.replaced_files.is_empty() {
        parts.push("local file change");
    }
    if parts.is_empty() {
        "needs approval".to_string()
    } else {
        format!("{} needs approval", parts.join(" + "))
    }
}

pub fn uninstall(id: &str) -> Result<()> {
    PluginId::new(id.to_string()).map_err(|e| anyhow!("{e}"))?;
    let _operation = begin_operation()?;
    let registry = super::registry();
    let _snapshot = lock_registry_publication()?;
    let result = super::execution::catch_panic(|| {
        if !is_installed_external(id)? {
            bail!("{id} is not an installed external plugin");
        }
        let version = registry.get(id).map(|p| p.manifest.version.clone());
        remove_external(id)?;
        tracing::info!(target: "plugin.install", plugin = %id, ?version, "plugin uninstalled");
        Ok(())
    });
    if super::execution::needs_recovery(&result) {
        log_recovery(&result);
        std::mem::forget(_operation);
    }
    result
}

fn is_installed_external(id: &str) -> Result<bool> {
    let config = Config::load()?;
    Ok(config
        .plugins
        .get(id)
        .and_then(|p| p.source.as_ref())
        .is_some())
}

/// Drop the plugin's directory, config entry and lock entry.
fn remove_external(id: &str) -> Result<()> {
    let _publication = crate::session::acquire_storage_flock(
        &crate::session::get_app_dir()?,
        &publication_lock_name(id),
    )?;
    // Outside the daemon the store is not ours to write: only the obligation is
    // recorded, first so an interruption cannot lose it. The daemon clears the
    // rows once no worker of this plugin runs, now or at its next start.
    persist_suggestions_cleanup(id, true)?;
    // The extension runs inside the agent, so it must not outlive the plugin
    // that owns it. A file the user changed is kept and reported.
    match super::companion_extension::uninstall_plugin(id) {
        Ok(outcome) => {
            for path in &outcome.kept {
                tracing::warn!(target: "plugin.install", plugin = id, path, "kept a companion extension file the user changed");
            }
        }
        Err(error) => bail!("the companion extension of {id} could not be removed: {error}; the plugin is still installed"),
    }
    let dir = super::plugins_dir()?.join(id);
    remove_owned_tree(&dir).with_context(|| format!("removing {}", dir.display()))?;
    update_config(|config| config.plugins.remove(id))?;
    if let Ok(app_dir) = crate::session::get_app_dir() {
        crate::acp::adapters::remove_plugin_adapters(&app_dir, id);
    }
    let mut lock = Lockfile::load()?;
    if lock.remove(id) {
        lock.save()?;
    }
    refresh_after_publication();
    super::page_terminal::stop_undeclared();
    Ok(())
}

fn refresh_after_publication() {
    if let Err(error) = super::reload_after_publication() {
        tracing::warn!(target: "plugin.host", %error, "plugin registry reload remains pending");
    }
}

/// Whether an update replaces the installed `[suggestions]` block; an
/// unknown installed plugin counts as changed.
fn suggestions_spec_changed(current: Option<&PluginManifest>, next: &PluginManifest) -> bool {
    current.is_none_or(|p| p.suggestions != next.suggestions)
}

/// Marker for a published-suggestions cleanup that has not finished, so the
/// next update retries it even when its manifest no longer differs.
fn cleanup_marker(plugin_id: &str) -> Result<std::path::PathBuf> {
    Ok(crate::session::get_app_dir()?
        .join("suggestions-cleanup-pending")
        .join(plugin_id))
}

/// Where an update stands on clearing the plugin's published suggestions.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Cleanup {
    /// Nothing to clear.
    None,
    /// An earlier cleanup is still pending.
    Pending,
    /// This update persisted the obligation; it is undone if the update fails.
    Persisted,
}

/// Persists the obligation to clear the plugin's suggestions when its spec
/// changes or an earlier cleanup is pending. The daemon pays it: this process
/// never writes the store. Runs before the update commits, so an interruption
/// or a write failure cannot lose it, and a failure here stops the update.
pub(crate) fn persist_suggestions_cleanup(plugin_id: &str, spec_changed: bool) -> Result<Cleanup> {
    let marker = cleanup_marker(plugin_id)?;
    if marker.exists() {
        return Ok(Cleanup::Pending);
    }
    if !spec_changed {
        return Ok(Cleanup::None);
    }
    if let Some(dir) = marker.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&marker, b"")?;
    Ok(Cleanup::Persisted)
}

/// Whether a cleanup of the plugin's published suggestions is still owed.
pub(crate) fn suggestions_cleanup_owed(plugin_id: &str) -> bool {
    cleanup_marker(plugin_id).is_ok_and(|marker| marker.exists())
}

/// Plugins whose cleanup is still owed, for a daemon that starts before any
/// worker runs.
pub(crate) fn owed_suggestions_cleanups() -> Vec<String> {
    let Some(dir) = cleanup_marker("").ok() else {
        return Vec::new();
    };
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// Ends the obligation once the daemon's clear has succeeded behind a retired worker.
pub(crate) fn finish_suggestions_cleanup(plugin_id: &str) -> Result<()> {
    match std::fs::remove_file(cleanup_marker(plugin_id)?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

pub fn uninstall_logged(id: &str, log: &OperationLog) -> Result<()> {
    log.line(&format!("uninstalling {id}"));
    uninstall(id)?;
    log.line(&format!("uninstalled {id}"));
    Ok(())
}

fn reject_reserved_or_builtin(
    manifest: &PluginManifest,
    gate: FeaturedGate,
    dev: bool,
) -> Result<()> {
    let id = manifest.id.as_str();
    if super::registry::is_builtin_id(id) {
        bail!("plugin id {id:?} collides with a builtin plugin");
    }
    if !manifest.id.is_reserved_namespace() || gate == FeaturedGate::Verified || dev {
        return Ok(());
    }
    Err(match gate {
        FeaturedGate::Verified => unreachable!("handled above"),
        FeaturedGate::Unlisted => ReservedNamespaceRefusal::Unlisted { id: id.to_string() }.into(),
        FeaturedGate::Unpinned => ReservedNamespaceRefusal::UnpinnedVersion {
            id: id.to_string(),
            version: manifest.version.clone(),
            pinned_hint: pinned_hint(id),
        }
        .into(),
        FeaturedGate::TreeHashMismatch => ReservedNamespaceRefusal::TreeHashMismatch {
            id: id.to_string(),
            version: manifest.version.clone(),
        }
        .into(),
    })
}

/// Publication must use the source and verified entry that preparation actually reviewed.
fn ensure_candidate_current(
    fetched: &FetchedPlugin,
    verification: Option<&CandidateVerification>,
    dev: bool,
) -> Result<()> {
    if dev {
        return Ok(());
    }
    let featured = FeaturedIndex::load()?;
    reject_withdrawn(&featured, &fetched.manifest)?;
    let verification = verification.context(
        "The prepared plugin has no verified source proof. Review it again before installing.",
    )?;
    if verification.source != fetched.source
        || verification.fingerprint != candidate_fingerprint(fetched)?
    {
        bail!("The plugin candidate changed after it was prepared. Your plugins did not change. Review it again before installing.");
    }
    let current = featured
        .get(fetched.manifest.id.as_str())
        .map(|entry| entry.verified_identity())
        .transpose()?;
    if verification.entry.as_ref() != current {
        bail!("The featured entry changed after the plugin was prepared. Your plugins did not change. Review it again before installing.");
    }
    Ok(())
}

/// Called only after taking the config locks. Keep the guard through the publication decision.
fn lock_candidate_current(
    fetched: &FetchedPlugin,
    verification: Option<&CandidateVerification>,
    dev: bool,
) -> Result<Option<std::fs::File>> {
    if dev {
        return Ok(None);
    }
    let lock = super::featured_remote::lock_cached()?;
    ensure_candidate_current(fetched, verification, false)?;
    Ok(Some(lock))
}

fn reject_withdrawn(featured: &FeaturedIndex, manifest: &PluginManifest) -> Result<()> {
    let id = manifest.id.as_str();
    let version = &manifest.version;
    if !featured.is_revoked(id, version) {
        return Ok(());
    }
    let message = || {
        format!("{id} {version} has been withdrawn, so AoE did not install it. Your plugins did not change.")
    };
    // Withdrawn versions are never pinned. Keep the existing typed refusal for a reserved id.
    reject_reserved_or_builtin(manifest, FeaturedGate::Unpinned, false).with_context(message)?;
    bail!("{}", message());
}

/// Excludes replacing or removing a plugin's files while they are being opened.
pub(super) fn publication_lock_name(id: &str) -> String {
    format!(".plugin-publication-{id}.lock")
}

/// Keeps the installed tree in place while opening files, unless publication owns it.
pub(super) fn try_hold_installed_tree(id: &str) -> Result<Option<std::fs::File>> {
    let root = crate::session::get_app_dir()?;
    check_not_fenced_by_this_process(&root)?;
    check_recovery_marker(&root, RECOVERY_MARKER)?;
    std::fs::create_dir_all(&root)?;
    let mut options = std::fs::File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(root.join(publication_lock_name(id)))?;
    match fs2::FileExt::try_lock_shared(&file) {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// What to do about an unpinned release. An installed plugin cannot be installed over.
fn pinned_hint(id: &str) -> String {
    let index = FeaturedIndex::load().unwrap_or_default();
    let Some(entry) = index.get(id) else {
        return "upgrade aoe before installing it".to_string();
    };
    if entry.newest_pinned_version().is_none() {
        return "it has no pinned release yet".to_string();
    }
    let source = &entry.source;
    if super::plugins_dir().is_ok_and(|dir| dir.join(id).exists()) {
        return format!("for the newest pinned release your aoe can run, run `aoe plugin uninstall {id}`, then `aoe plugin install {source}`");
    }
    format!("for the newest pinned release your aoe can run, run `aoe plugin install {source}`")
}

fn reject_incompatible_host(manifest: &PluginManifest) -> Result<()> {
    manifest
        .host_compat(env!("CARGO_PKG_VERSION"))
        .map_err(|msg| anyhow!("{}: {msg}", manifest.id.as_str()))
}

struct ResolvedSource {
    source: PluginSource,
    /// The source's tree, when choosing it already fetched it.
    fetched: Option<FetchedPlugin>,
    unverified: bool,
    notice: String,
}

async fn resolve_source(
    source: PluginSource,
    allow_branch_fallback: bool,
    installed: Option<&str>,
    dev: bool,
    operation: Option<Arc<StorageFlock>>,
) -> Result<ResolvedSource> {
    match &source {
        PluginSource::Local(_) => Ok(ResolvedSource {
            unverified: false,
            notice: "installing from a local directory".to_string(),
            source,
            fetched: None,
        }),
        PluginSource::Github {
            reference: Some(reference),
            ..
        } => {
            let notice = format!("installing the explicit ref {reference:?} (unverified)");
            Ok(ResolvedSource {
                unverified: true,
                notice,
                source,
                fetched: None,
            })
        }
        PluginSource::Github {
            owner,
            repo,
            reference: None,
        } => match fetch::preferred_release(owner, repo, installed, true, dev, operation).await? {
            Some((tag, fetched)) => {
                let notice = format!("installing release {tag}");
                let source = PluginSource::Github {
                    owner: owner.clone(),
                    repo: repo.clone(),
                    reference: Some(tag),
                };
                Ok(ResolvedSource {
                    unverified: false,
                    notice,
                    source,
                    fetched,
                })
            }
            None if allow_branch_fallback
                && !FeaturedIndex::load()?.is_featured_source(&format!("gh:{owner}/{repo}")) => Ok(ResolvedSource {
                unverified: true,
                notice: format!(
                    "{owner}/{repo} has no published release; falling back to the unverified default branch"
                ),
                source,
                fetched: None,
            }),
            None => bail!(
                "No eligible published release of {owner}/{repo} was found. Your plugins did not change."
            ),
        },
    }
}

fn confirm_unverified() -> Result<bool> {
    if !io::stdin().is_terminal() {
        bail!("this is unverified, un-audited code; re-run with --yes to install it");
    }
    println!(
        "This is unverified, un-audited code from an explicit ref or the default branch. Only a\n\
         version marked featured matches a release on the featured list, and a pin is\n\
         not a code review. Install it only if you trust the source."
    );
    print!("Continue? [y/N] ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Every gate `prepare_update` applies to a candidate before consent, with the
/// capabilities an approval would disclose. The update check calls it too, so
/// availability never advertises a release the update path refuses.
pub(super) fn review_update_candidate(
    fetched: &FetchedPlugin,
    dev: bool,
) -> Result<(FeaturedGate, Vec<String>, Option<CandidateVerification>)> {
    let (gate, verification) = candidate_gate(fetched, dev)?;
    reject_reserved_or_builtin(&fetched.manifest, gate, dev)?;
    reject_incompatible_host(&fetched.manifest)?;
    let capabilities = capability_strings(&fetched.manifest)?;
    Ok((gate, capabilities, verification))
}

/// A `--dev` install skips featured verification entirely; everything else is
/// judged against the featured index.
fn candidate_gate(
    fetched: &FetchedPlugin,
    dev: bool,
) -> Result<(FeaturedGate, Option<CandidateVerification>)> {
    if dev {
        return Ok((FeaturedGate::Unlisted, None));
    }
    let featured = FeaturedIndex::load()?;
    reject_withdrawn(&featured, &fetched.manifest)?;
    let gate = featured_gate(&featured, fetched)?;
    let entry = featured
        .get(fetched.manifest.id.as_str())
        .map(|entry| entry.verified_identity().cloned())
        .transpose()?;
    if fetched
        .featured_identity()
        .is_some_and(|selected| Some(selected) != entry.as_ref())
    {
        bail!("The featured entry changed after the release was selected. Your plugins did not change. Review it again before installing.");
    }
    Ok((
        gate,
        Some(CandidateVerification {
            entry,
            source: fetched.source.clone(),
            fingerprint: candidate_fingerprint(fetched)?,
        }),
    ))
}

/// How the featured index judges a fetched candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FeaturedGate {
    /// This exact version and tree are vetted.
    Verified,
    /// The id is not in the index at all.
    Unlisted,
    /// The candidate's version has no vetted tree.
    Unpinned,
    /// The version is vetted, but the fetched tree is not the attested one.
    TreeHashMismatch,
}

pub(super) fn featured_gate(
    featured: &FeaturedIndex,
    fetched: &FetchedPlugin,
) -> Result<FeaturedGate> {
    let id = fetched.manifest.id.as_str();
    let Some(entry) = featured.get(id) else {
        return Ok(FeaturedGate::Unlisted);
    };
    if matches!(
        fetched.manifest.runtime,
        Some(RuntimeSpec::ReleaseBinary { .. })
    ) {
        bail!("{id} is featured but ships a release-binary worker, which the featured index cannot pin yet; refusing install");
    }
    let slug = fetched.source.slug();
    if !slug.eq_ignore_ascii_case(&entry.source) {
        bail!(
            "{id} is featured from {:?} but you are installing from {slug:?}; refusing install",
            entry.source
        );
    }
    Ok(
        match entry.pin_mismatch(&fetched.manifest.version, &fetched.tree_hash) {
            None => FeaturedGate::Verified,
            Some(PinMismatch::Unpinned) => FeaturedGate::Unpinned,
            Some(PinMismatch::TreeHash) => FeaturedGate::TreeHashMismatch,
        },
    )
}

fn capability_strings(manifest: &PluginManifest) -> Result<Vec<String>> {
    let unknown: Vec<&str> = manifest
        .capabilities
        .iter()
        .filter(|c| !c.is_known())
        .map(|c| c.as_str())
        .collect();
    if !unknown.is_empty() {
        bail!(
            "plugin requests capabilities this host does not support: {}; upgrade aoe",
            unknown.join(", ")
        );
    }
    Ok(manifest
        .capabilities
        .iter()
        .map(|c| c.as_str().to_string())
        .collect())
}

fn install_needs_consent(
    capabilities: &[String],
    build: &[BuildStep],
    ui: &[UiContribution],
    integrations: &[AgentIntegrationContribution],
) -> bool {
    !capabilities.is_empty() || !build.is_empty() || !ui.is_empty() || !integrations.is_empty()
}

fn confirm_capabilities(
    id: &str,
    capabilities: &[String],
    ui: &[UiContribution],
    build: &[BuildStep],
    integrations: &[AgentIntegrationContribution],
) -> Result<bool> {
    if !io::stdin().is_terminal() {
        bail!(
            "{id} declares plugin access or executable commands but stdin is not a terminal; re-run with --yes to approve them",
        );
    }
    if !capabilities.is_empty() {
        println!("Plugin {id} requests these capabilities:");
        for capability in capabilities {
            println!("  - {capability}");
        }
    }
    if !ui.is_empty() {
        println!("Plugin {id} will add UI elements to these dashboard slots:");
        for u in ui {
            println!("  - {} ({})", u.slot.as_str(), u.id);
            if let Some(command) = terminal_command(u) {
                println!("    opening it in the terminal runs, as you and unsandboxed: {command}");
            }
        }
    }
    if !build.is_empty() {
        println!(
            "Plugin {id} will run these build commands now, in its install directory,\n\
             as your user and outside capability enforcement:"
        );
        for step in build {
            println!("  $ {}", step.command.join(" "));
        }
    }
    if !integrations.is_empty() {
        println!("Plugin {id} declares these agent behaviors (commands run as you, unsandboxed):");
        for integration in integrations {
            for line in super::agent_integration::consent_lines(id, integration) {
                println!("  {line}");
            }
        }
    }
    println!(
        "Note: installing trusts this plugin. The host checks capabilities at its API boundary,\n\
         but a plugin worker (and any build step) runs without OS-level sandboxing, so a malicious\n\
         plugin is not contained. Build steps run as your user before any capability gate. Only\n\
         install plugins you trust."
    );
    print!("Grant them and install? [y/N] ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Remove only an AoE-owned tree. Never follow links or chmod a pathname:
/// legacy dev-install links are unlinked without touching their user-owned target.
pub(super) fn remove_owned_tree(path: &Path) -> Result<()> {
    remove_owned_tree_inner(path, None)
}

fn remove_owned_tree_checked(
    parent: &crate::session::AnchoredDir,
    leaf: &Path,
    tree: publication::Identity,
) -> Result<()> {
    remove_owned_tree_inner(&parent.path().join(leaf), Some((parent, tree)))
}

fn remove_owned_tree_inner(
    path: &Path,
    expected: Option<(&crate::session::AnchoredDir, publication::Identity)>,
) -> Result<()> {
    use nix::dir::Dir;
    use nix::errno::Errno;
    use nix::fcntl::{open, openat, AtFlags, OFlag};
    use nix::sys::stat::{fchmod, fstat, fstatat, FileStat, Mode};
    use nix::unistd::{geteuid, unlinkat, UnlinkatFlags};
    use std::ffi::CStr;
    use std::os::fd::{AsFd, OwnedFd};

    fn same_entry(left: &FileStat, right: &FileStat) -> bool {
        left.st_dev == right.st_dev
            && left.st_ino == right.st_ino
            && left.st_mode & libc::S_IFMT == right.st_mode & libc::S_IFMT
    }

    fn remove(
        parent: &OwnedFd,
        name: &CStr,
        device: libc::dev_t,
        root: bool,
        expected: Option<publication::Identity>,
        verify_mount: bool,
    ) -> Result<()> {
        let observed = match fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::ENOENT) if expected.is_none() => return Ok(()),
            Err(error) => return Err(error).context("inspecting owned cleanup entry"),
        };
        let kind = observed.st_mode & libc::S_IFMT;
        anyhow::ensure!(
            expected.is_none() || kind == libc::S_IFDIR,
            "owned cleanup root identity changed"
        );
        match kind {
            libc::S_IFDIR => {
                if observed.st_uid != geteuid().as_raw() || device != observed.st_dev {
                    bail!("owned cleanup refuses a foreign directory or mount");
                }
                let fd = openat(
                    parent,
                    name,
                    OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                    Mode::empty(),
                )
                .context("opening owned cleanup directory without following links")?;
                let opened = fstat(&fd)?;
                if !same_entry(&observed, &opened) || opened.st_uid != geteuid().as_raw() {
                    bail!("owned cleanup directory changed before opening");
                }
                if let Some(expected) = expected {
                    anyhow::ensure!(
                        publication::Identity::capture(fd.as_fd())? == expected,
                        "owned cleanup root identity changed"
                    );
                }
                if verify_mount {
                    crate::process::prove_same_mount(parent.as_fd(), fd.as_fd())?;
                }
                if opened.st_mode & 0o700 != 0o700 {
                    fchmod(&fd, Mode::from_bits_truncate(opened.st_mode | 0o700))
                        .context("restoring owner access to owned cleanup directory")?;
                }
                let mut entries = Dir::from_fd(fd.try_clone()?)?;
                for entry in entries.iter() {
                    let entry = entry.context("reading owned cleanup directory")?;
                    let name = entry.file_name();
                    if name.to_bytes() != b"." && name.to_bytes() != b".." {
                        remove(&fd, name, opened.st_dev, false, None, verify_mount)?;
                    }
                }
                let current = fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
                if !same_entry(&opened, &current) {
                    bail!("owned cleanup directory changed before removal");
                }
                unlinkat(parent, name, UnlinkatFlags::RemoveDir)?;
            }
            libc::S_IFLNK | libc::S_IFREG if !root || kind == libc::S_IFLNK => {
                let current = fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW)?;
                if !same_entry(&observed, &current) {
                    bail!("owned cleanup leaf changed before removal");
                }
                unlinkat(parent, name, UnlinkatFlags::NoRemoveDir)?;
            }
            _ => bail!("owned cleanup refuses an unexpected file or special entry"),
        }
        Ok(())
    }

    let leaf = path
        .file_name()
        .context("owned cleanup needs a tree leaf")?;
    let parent = path.parent().context("owned cleanup needs a tree parent")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let parent = if let Some((anchor, _)) = expected {
        anchor.descriptor().try_clone_to_owned()?
    } else {
        match open(
            parent,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(()),
            Err(error) => return Err(error).context("opening owned cleanup parent"),
        }
    };
    use std::os::unix::ffi::OsStrExt;
    let leaf = std::ffi::CString::new(leaf.as_bytes())?;
    let observed = fstat(&parent)?;
    remove(
        &parent,
        &leaf,
        observed.st_dev,
        true,
        expected.map(|(_, tree)| tree),
        expected.is_some(),
    )
    .with_context(|| format!("removing owned tree {}", path.display()))
}

fn with_publication<T>(
    fetched: &FetchedPlugin,
    final_dir: &Path,
    publish: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    with_publication_copy(fetched, final_dir, None, |tree, _| publish(tree))
}

fn with_publication_copy<T>(
    fetched: &FetchedPlugin,
    final_dir: &Path,
    transaction: Option<(&PriorMetadata, bool)>,
    publish: impl FnOnce(&Path, Option<&mut publication::Journal>) -> Result<T>,
) -> Result<T> {
    fetched.begin_publication()?;
    let parent = final_dir
        .parent()
        .context("plugin destination has no parent")?;
    // Keep the path before copying: TempDir::drop silently discards cleanup
    // errors, including partial copies whose directory modes are read-only.
    let directory = tempfile::Builder::new()
        .prefix(".publish-")
        .tempdir_in(parent)
        .context("creating destination-local plugin publication directory")?
        .keep();
    let mut journal = None;
    let result = super::execution::catch_panic(|| {
        let tree = directory.join("tree");
        fetched.copy_for_publication(&tree)?;
        if let Some((prior, update)) = transaction {
            journal = Some(publication::Journal::prepare(
                final_dir, &tree, prior, update,
            )?);
        }
        publish(&tree, journal.as_mut())
    });
    if transaction.is_some() && super::execution::needs_recovery(&result) {
        return result;
    }
    #[cfg(any(test, debug_assertions))]
    fetch::test_gate::reach(final_dir, "publication-cleanup");
    let cleanup = match &journal {
        Some(journal) => journal.clean_container(final_dir),
        None => remove_owned_tree(&directory),
    };
    if let Err(cleanup) = cleanup {
        return Err(super::execution::RecoveryRequired(format!(
            "plugin publication cleanup unproven at {}: {cleanup:#}; publication outcome: {}",
            directory.display(),
            match &result {
                Ok(_) => "succeeded".to_owned(),
                Err(error) => format!("{error:#}"),
            }
        ))
        .into());
    }
    if let Some(journal) = journal {
        journal
            .finish(final_dir, result.is_ok())
            .map_err(publication_error)?;
    }
    result.map_err(|error| {
        if error.is::<publication::PriorBackup>() {
            publication_error(error)
        } else {
            error
        }
    })
}

fn publication_error(error: anyhow::Error) -> anyhow::Error {
    super::execution::RecoveryRequired(format!("plugin publication ownership unproven: {error:#}"))
        .into()
}

fn with_publication_transaction<T>(
    fetched: &FetchedPlugin,
    final_dir: &Path,
    prior: &PriorMetadata,
    update: bool,
    publish: impl FnOnce(&Path, Option<&mut publication::Journal>) -> Result<T>,
) -> Result<T> {
    let transaction = fetched.journals_publication().then_some((prior, update));
    with_publication_copy(fetched, final_dir, transaction, publish)
}

fn before_publication_build(
    journal: &mut Option<&mut publication::Journal>,
    final_dir: &Path,
    fetched: &FetchedPlugin,
    verification: Option<&CandidateVerification>,
    dev: bool,
) -> Result<()> {
    ensure_candidate_current(fetched, verification, dev)?;
    if build_steps(&fetched.manifest).iter().any(|step| {
        step.platforms.is_empty() || step.platforms.iter().any(|os| os == std::env::consts::OS)
    }) {
        publication_working(journal, final_dir)?;
    }
    Ok(())
}

fn publication_working(
    journal: &mut Option<&mut publication::Journal>,
    final_dir: &Path,
) -> Result<()> {
    if let Some(journal) = journal {
        journal.working(final_dir).map_err(publication_error)?;
    }
    Ok(())
}

fn publication_committed(
    journal: Option<&mut publication::Journal>,
    final_dir: &Path,
) -> Result<()> {
    if let Some(journal) = journal {
        journal.committed(final_dir).map_err(publication_error)?;
    }
    Ok(())
}

fn remove_published_tree(journal: Option<&publication::Journal>, final_dir: &Path) -> Result<()> {
    match journal {
        Some(journal) => journal.remove_installed(final_dir),
        None => remove_owned_tree(final_dir),
    }
}

fn rename_publication_tree(tree: &Path, destination: &Path) -> Result<()> {
    place_publication_tree(None, tree, destination)
}

fn place_publication_tree(
    journal: Option<&publication::Journal>,
    tree: &Path,
    destination: &Path,
) -> Result<()> {
    rename_writable(tree, destination, || match journal {
        Some(journal) => journal.place(destination),
        None => std::fs::rename(tree, destination).map_err(Into::into),
    })
    .with_context(|| format!("publishing plugin into {}", destination.display()))
}

/// Runs `rename` of the directory `tree` with owner write granted on it, then
/// restores its mode. A read-only directory cannot otherwise be renamed: macOS
/// 15 refuses even within one parent, and moving across parents updates `..`.
fn rename_writable(
    tree: &Path,
    destination: &Path,
    rename: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use nix::fcntl::{open, OFlag};
    use nix::sys::stat::{fchmod, fstat, Mode};

    let directory = open(
        tree,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .with_context(|| format!("opening {}", tree.display()))?;
    let mode = Mode::from_bits_truncate(fstat(&directory)?.st_mode);
    fchmod(&directory, mode | Mode::S_IWUSR)?;
    let result = rename();
    if let Err(error) = fchmod(&directory, mode) {
        return Err(super::execution::RecoveryRequired(format!(
            "restoring directory permissions for {} -> {}: {error}; rename outcome: {result:?}",
            tree.display(),
            destination.display()
        ))
        .into());
    }
    result
}

fn move_into_place(fetched: &FetchedPlugin, final_dir: &Path) -> Result<()> {
    with_publication(fetched, final_dir, |tree| {
        if final_dir.exists() {
            bail!("plugin destination {} already exists", final_dir.display());
        }
        rename_publication_tree(tree, final_dir)
    })
}

fn build_steps(manifest: &PluginManifest) -> &[BuildStep] {
    match &manifest.runtime {
        Some(RuntimeSpec::Command { build, .. }) => build,
        _ => &[],
    }
}

/// Resolve Node once, off the runtime threads, for the sync apply step.
async fn apply_node_env(manifest: &PluginManifest) -> NodeEnv {
    if !super::needs_node(manifest) {
        return NodeEnv::new();
    }
    super::ensure_node().await;
    tokio::task::spawn_blocking(super::node_env)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(target: "plugin.install", %error, "Node resolution task failed");
            NodeEnv::new()
        })
}

fn build_in_place(
    plugin_id: &str,
    dir: &Path,
    manifest: &PluginManifest,
    node_env: &NodeEnv,
    log: &OperationLog,
    budget: super::execution::Budget,
) -> Result<()> {
    run_build(plugin_id, dir, build_steps(manifest), node_env, log, budget)?;
    if let Some(RuntimeSpec::Command {
        command,
        system: false,
        ..
    }) = &manifest.runtime
    {
        let resolver = super::launch::OsLaunchResolver::new(node_env.clone());
        super::launch::resolve_command(plugin_id, dir, command, &resolver).with_context(|| {
            format!(
                "plugin {plugin_id}: worker command is not runnable after install \
                     (a build step may have been skipped on this platform, or did not produce it)"
            )
        })?;
    }
    if let Some(RuntimeSpec::ReleaseBinary { asset, bin }) = &manifest.runtime {
        super::launch::resolve_release_binary(
            plugin_id,
            dir,
            asset,
            &manifest.version,
            bin.as_deref(),
            &super::launch::OsLaunchResolver::new(node_env.clone()),
        )
        .context("release-binary worker is not runnable after install")?;
    }
    // Pages may share a folder.
    let folders: std::collections::BTreeSet<_> = manifest.page_folders().collect();
    for folder in folders {
        super::page_folder::PageFolder::list(plugin_id, dir, folder).with_context(|| {
            format!("plugin {plugin_id}: page files in {folder} cannot be served")
        })?;
    }
    Ok(())
}

/// The grant binds the fetched adapter inputs; a build must not replace them.
fn ensure_build_kept_adapter_inputs(
    plugin_id: &str,
    dir: &Path,
    manifest: &PluginManifest,
    approved: &BTreeMap<String, String>,
) -> Result<()> {
    let built = super::agent_integration::adapter_digests(dir, &manifest.agent_integrations);
    if let Some(agent) = approved
        .keys()
        .chain(built.keys())
        .find(|agent| approved.get(*agent) != built.get(*agent))
    {
        bail!(
            "plugin {plugin_id}: build changed the adapter inputs of {agent}: package.json or \
             package-lock.json; the lock must be committed in the plugin, not generated at build"
        );
    }
    Ok(())
}

fn run_build(
    plugin_id: &str,
    dir: &Path,
    steps: &[BuildStep],
    node_env: &NodeEnv,
    log: &OperationLog,
    budget: super::execution::Budget,
) -> Result<()> {
    let os = std::env::consts::OS;
    let resolver = super::launch::OsLaunchResolver::new(node_env.clone());
    for (i, step) in steps.iter().enumerate() {
        if !step.platforms.is_empty() && !step.platforms.iter().any(|p| p == os) {
            continue;
        }
        let pretty = step.command.join(" ");
        let (program, args) =
            super::launch::resolve_command(plugin_id, dir, &step.command, &resolver)
                .with_context(|| format!("resolving build step {} ({pretty})", i + 1))?;
        log.line(&format!("  building {plugin_id}: {pretty}"));
        let (stdout, stderr) = log.child_stdio()?;
        let mut command = std::process::Command::new(&program);
        command
            .args(&args)
            .current_dir(dir)
            .env("AOE_PLUGIN_ID", plugin_id)
            .envs(node_env.iter().map(|(k, v)| (*k, v)))
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr);
        let status = budget
            .run(&mut command)
            .with_context(|| format!("running build step {} ({pretty})", i + 1))?
            .status;
        if !status.success() {
            bail!("build step {} ({pretty}) failed with {status}", i + 1);
        }
    }
    Ok(())
}

fn replace_and_build(
    (fetched, verification): (&FetchedPlugin, Option<&CandidateVerification>),
    dev: bool,
    final_dir: &Path,
    node_env: &NodeEnv,
    log: &OperationLog,
    commit_metadata: impl FnOnce() -> Result<Option<std::fs::File>>,
    prior: &PriorMetadata,
) -> Result<()> {
    let plugin_id = fetched.manifest.id.as_str();
    let backup_dir = final_dir.with_file_name(format!("{plugin_id}.bak"));

    if backup_dir.exists() {
        return Err(super::execution::RecoveryRequired(format!(
            "ambiguous prior update backup {}; manual recovery required",
            backup_dir.display()
        ))
        .into());
    }

    // Keep cache acceptance excluded through the commit, backup disposal and journal retirement.
    let mut cache_lock = None;
    // Copy and verify before displacing the prior installation. Rename stays on
    // the destination filesystem even when acquisition used a private mount.
    with_publication_transaction(fetched, final_dir, prior, true, |tree, mut journal| {
        let had_prior = match journal.as_deref() {
            Some(journal) => journal.has_prior_tree(),
            None => final_dir.exists(),
        };
        if had_prior {
            #[cfg(any(test, debug_assertions))]
            fetch::test_gate::reach(final_dir, "publication-backup");
            rename_writable(final_dir, &backup_dir, || match journal.as_deref() {
                Some(journal) => journal.displace(final_dir),
                None => std::fs::rename(final_dir, &backup_dir).map_err(Into::into),
            })
            .with_context(|| format!("backing up current {plugin_id} before update"))?;
        }
        #[cfg(any(test, debug_assertions))]
        fetch::test_gate::reach(final_dir, "publication-displaced");

        let mut placed = false;
        let place_and_build = (|| -> Result<()> {
            place_publication_tree(journal.as_deref(), tree, final_dir)?;
            placed = true;
            before_publication_build(&mut journal, final_dir, fetched, verification, dev)?;
            build_in_place(
                plugin_id,
                final_dir,
                &fetched.manifest,
                node_env,
                log,
                fetched.budget,
            )?;
            #[cfg(any(test, debug_assertions))]
            fetch::test_gate::reach(final_dir, "metadata-commit");
            publication_working(&mut journal, final_dir)?;
            cache_lock = commit_metadata()?;
            publication_committed(journal.as_deref_mut(), final_dir)
        })();

        match place_and_build {
            Ok(()) => {
                if had_prior {
                    #[cfg(any(test, debug_assertions))]
                    fetch::test_gate::reach(final_dir, "backup-cleanup");
                    let cleanup = match journal.as_deref() {
                        Some(journal) => journal.remove_backup(&backup_dir),
                        None => remove_owned_tree(&backup_dir),
                    };
                    if let Err(error) = cleanup {
                        return Err(super::execution::RecoveryRequired(format!(
                        "update {plugin_id} committed, but backup cleanup at {} failed: {error}; do not restore this backup over the committed installation",
                        backup_dir.display()
                    )).into());
                    }
                }
                Ok(())
            }
            Err(e) => {
                // Rollback takes the config locks again; never take them while holding the cache.
                drop(cache_lock.take());
                if e.downcast_ref::<super::execution::RecoveryRequired>()
                    .is_some()
                {
                    return Err(e);
                }
                #[cfg(any(test, debug_assertions))]
                fetch::test_gate::reach(final_dir, "rollback");
                let metadata = prior.restore(plugin_id);
                if placed || journal.is_none() {
                    remove_published_tree(journal.as_deref(), final_dir).map_err(|error| {
                        super::execution::RecoveryRequired(format!(
                            "removing failed update {}: {error}; original failure: {e:#}; metadata restoration: {metadata:?}",
                            final_dir.display()
                        ))
                    })?;
                }
                if had_prior {
                    let restore =
                        rename_writable(&backup_dir, final_dir, || match journal.as_deref() {
                            Some(journal) => journal.restore_backup(final_dir),
                            None => std::fs::rename(&backup_dir, final_dir).map_err(Into::into),
                        });
                    restore.map_err(|error| {
                        super::execution::RecoveryRequired(format!(
                            "restoring {} from {}: {error}; original failure: {e:#}; metadata restoration: {metadata:?}",
                            final_dir.display(),
                            backup_dir.display()
                        ))
                    })?;
                }
                if let Err(error) = metadata {
                    return Err(super::execution::RecoveryRequired(format!(
                        "update {plugin_id} failed: {e:#}; metadata restoration failed: {error:#}"
                    ))
                    .into());
                }
                Err(e)
            }
        }
    })
}

fn persisted_source(source: &PluginSource, input: &str) -> String {
    match source {
        PluginSource::Github { .. } => input.to_string(),
        PluginSource::Local(path) => std::fs::canonicalize(path)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| input.to_string()),
    }
}

fn persist_install<T>(
    source: &str,
    id: &str,
    grant: CapabilityGrant,
    dev: bool,
    eligibility: impl FnOnce() -> Result<T>,
) -> Result<T> {
    #[cfg(any(test, debug_assertions))]
    fetch::test_gate::reach(&super::plugins_dir()?.join(id), "publication-config");
    crate::session::config::try_update_config(|config| {
        let checked = eligibility()?;
        let entry = config
            .plugins
            .entry(id.to_string())
            .or_insert_with(PluginConfig::default);
        entry.source = Some(source.to_string());
        entry.dev = dev;
        entry.grant = Some(grant);
        Ok(checked)
    })
}

fn persist_update<T>(
    id: &str,
    source: &str,
    grant: Option<CapabilityGrant>,
    eligibility: impl FnOnce() -> Result<T>,
) -> Result<T> {
    #[cfg(any(test, debug_assertions))]
    fetch::test_gate::reach(&super::plugins_dir()?.join(id), "publication-config");
    crate::session::config::try_update_config(|config| {
        let checked = eligibility()?;
        let entry = config
            .plugins
            .entry(id.to_string())
            .or_insert_with(PluginConfig::default);
        entry.source = Some(source.to_string());
        entry.grant = grant;
        entry.dismissed_update = None;
        Ok(checked)
    })
}

fn write_lock(id: &str, fetched: &FetchedPlugin, manifest_hash: &str, trust: &str) -> Result<()> {
    let mut lock = Lockfile::load()?;
    lock.upsert(
        id,
        LockedPlugin {
            source: fetched.source.slug(),
            requested_ref: fetched.requested_ref.clone(),
            resolved_commit: fetched.resolved_commit.clone(),
            version: fetched.manifest.version.clone(),
            manifest_hash: manifest_hash.to_string(),
            tree_hash: fetched.tree_hash.clone(),
            trust: trust.to_string(),
            release_tag: fetched.release_tag.clone(),
            asset_name: fetched.asset_name.clone(),
            asset_sha256: fetched.asset_sha256.clone(),
        },
    );
    lock.save()
}

/// An install or update of a fixture plugin that stops at a chosen phase, for crash recovery tests.
#[cfg(any(test, debug_assertions))]
pub mod publication_crash {
    use super::*;

    pub const PUBLICATION_ID: &str = "acme.journal";
    const PUBLICATION_SOURCE: &str = "gh:acme/journal";
    pub const MARKER: &str = publication::MARKER;

    /// Reports on `AOE_PUBLICATION_CRASH_CONTROL` once the phase is reached, then waits there.
    pub async fn publish_until_killed() {
        use std::os::unix::net::UnixStream;

        let Some(home) = std::env::var_os("AOE_PUBLICATION_CRASH_HOME") else {
            return;
        };
        let _home = crate::session::test_support::isolate_app_dir_at(Path::new(&home));
        let phase = std::env::var("AOE_PUBLICATION_CRASH_PHASE").unwrap();
        let _operation = begin_operation().unwrap();
        let final_dir = super::super::plugins_dir().unwrap().join(PUBLICATION_ID);
        let fetched = fetch::stage_remote_fixture(
            PluginSource::parse(PUBLICATION_SOURCE).unwrap(),
            Path::new(&std::env::var_os("AOE_PUBLICATION_CRASH_REPO").unwrap()),
        )
        .unwrap();
        assert!(fetched.journals_publication());
        let mut gate = fetch::test_gate::install(
            &final_dir,
            match phase.as_str() {
                "install-ready" => "metadata-commit",
                "install-committed" => "publication-cleanup",
                "update-displaced" => "publication-displaced",
                "update-committed" => "backup-cleanup",
                "update-partial" => "publication-partial-metadata",
                _ => panic!("unknown crash phase"),
            },
        );
        let task = tokio::task::spawn_blocking(move || {
            let manifest_hash = PluginManifest::hash_bytes(&fetched.manifest_bytes);
            let (_, verification) = candidate_gate(&fetched, false).unwrap();
            if phase.starts_with("install") {
                let prepared = PreparedInstall {
                    verification,
                    persisted_source: PUBLICATION_SOURCE.to_owned(),
                    unverified: true,
                    notice: String::new(),
                    fetched,
                    featured_verified: false,
                    dev: false,
                    id: PUBLICATION_ID.to_owned(),
                    capabilities: Vec::new(),
                    manifest_hash,
                    env_policy: None,
                    takeover_policy: None,
                    adapter_digests: BTreeMap::new(),
                    fingerprint: String::new(),
                    validation: install_validation(false, false, PUBLICATION_SOURCE),
                };
                apply_prepared_install(&prepared, &NodeEnv::new(), &OperationLog::Inherit).unwrap();
            } else {
                std::fs::create_dir(&final_dir).unwrap();
                std::fs::write(final_dir.join("payload"), b"old").unwrap();
                persist_install(
                    PUBLICATION_SOURCE,
                    PUBLICATION_ID,
                    CapabilityGrant {
                        manifest_hash: "old".into(),
                        capabilities: Vec::new(),
                        env_policy: None,
                        run_files: Default::default(),
                        takeover_policy: None,
                        adapter_digests: BTreeMap::new(),
                        granted_at: crate::time::Timestamp::now(),
                    },
                    false,
                    || Ok(()),
                )
                .unwrap();
                write_lock(PUBLICATION_ID, &fetched, "old", "unpinned").unwrap();
                let prior = PriorMetadata::capture(PUBLICATION_ID).unwrap();
                replace_and_build(
                    (&fetched, verification.as_ref()),
                    false,
                    &final_dir,
                    &NodeEnv::new(),
                    &OperationLog::Inherit,
                    || {
                        let cache_lock =
                            persist_update(PUBLICATION_ID, "gh:acme/journal@new", None, || {
                                lock_candidate_current(&fetched, verification.as_ref(), false)
                            })?;
                        fetch::test_gate::reach(&final_dir, "publication-partial-metadata");
                        write_lock(PUBLICATION_ID, &fetched, &manifest_hash, "unpinned")?;
                        Ok(cache_lock)
                    },
                    &prior,
                )
                .unwrap();
            }
        });
        (&mut gate.entered).await.unwrap();
        let mut control =
            UnixStream::connect(std::env::var_os("AOE_PUBLICATION_CRASH_CONTROL").unwrap())
                .unwrap();
        control.write_all(b"R").unwrap();
        task.await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_support::isolate_app_dir;
    use aoe_plugin_api::UiSlot;
    use serial_test::serial;

    #[tokio::test]
    #[serial]
    async fn bundle_plugin_approval_enforces_candidate_policy() {
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        let manifest = source.path().join("aoe-plugin.toml");
        let input = source.path().to_str().unwrap().to_owned();
        let base = "id = \"acme.bundle\"\nname = \"Bundle\"\nversion = \"1.0.0\"\napi_version = 2\ncapabilities = [\"runtime.worker\"]\n[runtime]\nkind = \"command\"\ncommand = [\"sh\"]\nsystem = true\n";
        std::fs::write(&manifest, base).unwrap();

        let error = install_bundle_plugin(
            &input,
            BundleInstallApproval::Publisher,
            false,
            OperationLog::Inherit,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("not featured-verified"),
            "{error:#}"
        );

        let error = install_bundle_plugin(
            &input,
            BundleInstallApproval::Interactive,
            false,
            OperationLog::Inherit,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("needs approval"), "{error:#}");
    }

    #[tokio::test]
    #[serial]
    async fn publication_refuses_missing_or_changed_candidate_proof() {
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("aoe-plugin.toml"),
            "id = \"acme.proof\"\nname = \"Proof\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        let mut prepared = prepare_install(
            source.path().to_str().unwrap(),
            false,
            Some(begin_operation().unwrap()),
        )
        .await
        .unwrap();
        let apply = |prepared: &PreparedInstall| {
            apply_prepared_install(prepared, &NodeEnv::new(), &OperationLog::Inherit)
                .unwrap_err()
                .to_string()
        };
        let verification = prepared.verification.take();
        assert!(apply(&prepared).contains("no verified source proof"));
        prepared.verification = verification;
        let original = std::mem::replace(
            &mut prepared.fetched.source,
            PluginSource::parse("gh:acme/other@main").unwrap(),
        );
        assert!(apply(&prepared).contains("plugin candidate changed"));
        prepared.fetched.source = original;
        prepared.fetched.resolved_commit = Some("f".repeat(40));
        assert!(apply(&prepared).contains("plugin candidate changed"));
        assert!(!super::super::plugins_dir()
            .unwrap()
            .join("acme.proof")
            .exists());
        prepared.fetched.cleanup().await.unwrap();
    }

    #[test]
    fn unpinned_hint_names_a_command_that_works() {
        let pins = tempfile::tempdir().unwrap();
        let index = pins.path().join("featured.toml");
        std::fs::write(
            &index,
            "[plugins.\"acme.board\"]\nsource = \"gh:acme/board\"\nversions = { \"1.9.0\" = \"sha256:a\" }\n[plugins.\"acme.gone\"]\nsource = \"gh:acme/gone\"\nversions = {}\nrevoked = [\"1.0.0\"]\n",
        )
        .unwrap();
        let _featured =
            crate::session::test_support::EnvGuard::set(&[("AOE_FEATURED_INDEX_PATH", &index)]);
        let _home = isolate_app_dir();
        assert!(
            pinned_hint("acme.board").contains("run `aoe plugin install gh:acme/board`"),
            "{}",
            pinned_hint("acme.board")
        );
        std::fs::create_dir_all(crate::plugin::plugins_dir().unwrap().join("acme.board")).unwrap();
        let installed = pinned_hint("acme.board");
        assert!(
            installed.contains("`aoe plugin uninstall acme.board`"),
            "{installed}"
        );
        assert_eq!(pinned_hint("acme.gone"), "it has no pinned release yet");
        assert_eq!(
            pinned_hint("acme.unlisted"),
            "upgrade aoe before installing it"
        );
    }

    #[test]
    #[ignore = "subprocess fixture for staging crash recovery"]
    fn staging_crash_child() {
        use std::io::{Read as _, Write as _};
        use std::os::unix::fs::DirBuilderExt as _;
        use std::os::unix::net::UnixStream;
        let Some(root) = std::env::var_os("AOE_STAGING_CRASH_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let phase = std::env::var("AOE_STAGING_CRASH_PHASE").unwrap();
        #[cfg(target_os = "linux")]
        if phase == "foreign" {
            let error = recover_staging(&root).unwrap_err();
            assert!(
                error.to_string().contains("different PID namespace"),
                "{error:#}"
            );
            assert!(root.join(STAGING_MARKER).exists());
            return;
        }
        let _operation = crate::session::try_acquire_storage_flock(&root, OPERATION_LOCK)
            .unwrap()
            .unwrap();
        let mount = root.join("plugins/.staging-crash/volume");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&mount)
            .unwrap();
        create_staging_marker(&root.join(STAGING_MARKER), &mount).unwrap();
        let mut volume = (phase != "prepared")
            .then(|| crate::process::StagingVolume::create(&mount, 1024 * 1024).unwrap());
        let mut writer = if phase == "writers" {
            let mut command = volume.as_ref().unwrap().git_command();
            command.args([
                "-c",
                "alias.hold=!exec /bin/sh -c 'exec 3>\"$TMPDIR/writer\"; printf x >&3; printf W; while :; do :; done'",
                "hold",
            ]);
            let mut child = command.spawn().unwrap();
            let mut ready = [0];
            child
                .stdout
                .as_mut()
                .unwrap()
                .read_exact(&mut ready)
                .unwrap();
            assert_eq!(ready, *b"W");
            Some(child)
        } else {
            None
        };
        let mut control =
            UnixStream::connect(std::env::var_os("AOE_STAGING_CRASH_CONTROL").unwrap()).unwrap();
        control.write_all(b"R").unwrap();
        let mut release = [0];
        // Either input or EOF releases the fixture if the parent did not crash it.
        _ = control.read(&mut release).unwrap();
        if let Some(writer) = &mut writer {
            _ = writer.kill();
            _ = writer.wait().expect("reap test child");
        }
        if let Some(volume) = &mut volume {
            volume.close().unwrap();
        }
    }

    async fn crash_staging_and_recover(phase: &str, legacy: bool, plugins_mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        use std::time::{Duration, Instant};
        use tokio::io::AsyncReadExt as _;
        use tokio::net::UnixListener;
        let _home = isolate_app_dir();
        let root = crate::session::get_app_dir().unwrap();
        let plugins = root.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::set_permissions(&plugins, std::fs::Permissions::from_mode(plugins_mode)).unwrap();
        let control_dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = control_dir.path().join("control");
        let listener = UnixListener::bind(&socket).unwrap();
        let mut daemon = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "plugin::install::tests::staging_crash_child",
                "--ignored",
                "--nocapture",
            ])
            .env("AOE_STAGING_CRASH_ROOT", &root)
            .env("AOE_STAGING_CRASH_PHASE", phase)
            .env("AOE_STAGING_CRASH_CONTROL", &socket)
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        // `id` returns nothing once the child is reaped.
        let daemon_pid = daemon.id().unwrap();
        let gate = tokio::select! {
            biased;
            status = daemon.wait() => {
                Err(anyhow!("staging daemon exited before its {phase} phase gate: {status:?}"))
            }
            readiness = tokio::time::timeout(Duration::from_secs(120), async {
                let (mut control, _) = listener.accept().await?;
                let mut ready = [0];
                control.read_exact(&mut ready).await?;
                if ready != *b"R" {
                    bail!("unexpected readiness byte: {ready:?}");
                }
                Ok(control)
            }) => match readiness {
                Ok(result) => result.with_context(|| format!("staging daemon {phase} phase gate")),
                Err(_) => Err(anyhow!("staging daemon did not reach its {phase} phase gate")),
            },
        };
        // Keep the connection open until the intentional crash.
        let _control = match gate {
            Ok(control) => control,
            Err(error) => {
                if let Err(cleanup) = daemon.kill().await {
                    panic!("{error:#}; could not kill and reap staging daemon: {cleanup}");
                }
                panic!("{error:#}");
            }
        };
        assert!(
            recover_stale_staging().is_err(),
            "live operation exclusion must hold"
        );
        assert!(
            recover_staging(&root).is_err(),
            "live owner must retain staging"
        );
        assert!(root.join("plugins/.staging-crash/volume").is_dir());
        assert!(begin_operation().is_err());
        let anchored = crate::session::AnchoredDir::open(&root).unwrap();
        let original = anchored
            .read_regular(Path::new(STAGING_MARKER), 1024 * 1024)
            .unwrap()
            .unwrap();

        #[cfg(target_os = "linux")]
        if phase == "writers" {
            let (evidence, writers, _) = staging_evidence(&anchored).unwrap();
            let crate::process::StagingCustody::LinuxPidNamespace { init, .. } = evidence.custody
            else {
                panic!("missing PID namespace custody")
            };
            let members =
                crate::process::runner_group_identities(writers.last().unwrap().pid).unwrap();
            assert!(
                members.len() >= 2,
                "writer must have entered its PID namespace"
            );
            let handles: Vec<_> = members
                .iter()
                .map(|member| {
                    crate::process::CapturedProcess::capture(
                        member.pid,
                        &crate::process::ProcessBirthIdentity {
                            boot_id: init.birth.boot_id.clone(),
                            start_id: member.start_id.clone(),
                        },
                    )
                    .unwrap()
                    .unwrap()
                })
                .collect();
            let init_handle = crate::process::CapturedProcess::capture(init.pid, &init.birth)
                .unwrap()
                .unwrap();
            init_handle.signal(libc::SIGKILL).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while handles.iter().any(|handle| !handle.exited().unwrap()) {
                assert!(
                    Instant::now() < deadline,
                    "kernel did not tear down live staging writers"
                );
                assert!(
                    daemon.try_wait().unwrap().is_none(),
                    "daemon must stay alive during init teardown"
                );
                std::thread::yield_now();
            }
            assert!(
                recover_stale_staging().is_err(),
                "init exit must not bypass live operation exclusion"
            );
        }

        daemon.kill().await.unwrap();
        #[cfg(target_os = "linux")]
        if phase != "prepared" {
            let mut foreign = std::process::Command::new("unshare")
                .args([
                    "--user",
                    "--map-root-user",
                    "--mount",
                    "--pid",
                    "--fork",
                    "--kill-child=KILL",
                    "--mount-proc",
                    "--",
                ])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "plugin::install::tests::staging_crash_child",
                    "--ignored",
                    "--nocapture",
                ])
                .env("AOE_STAGING_CRASH_ROOT", &root)
                .env("AOE_STAGING_CRASH_PHASE", "foreign")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let status = loop {
                if let Some(status) = foreign.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    _ = foreign.kill();
                    _ = foreign.wait();
                    panic!("foreign PID namespace recovery did not finish");
                }
                std::thread::yield_now();
            };
            assert!(
                status.success(),
                "{}",
                std::io::read_to_string(foreign.stderr.take().unwrap()).unwrap()
            );
            assert_eq!(
                anchored
                    .read_regular(Path::new(STAGING_MARKER), 1024 * 1024)
                    .unwrap()
                    .unwrap(),
                original
            );
        }
        let (mut evidence, _, _) = staging_evidence(&anchored).unwrap();
        evidence.owner_pid = std::process::id();
        evidence.owner_birth = crate::process::process_birth_identity(std::process::id())
            .unwrap()
            .unwrap();
        let save_header = |evidence: &StagingEvidence| {
            let mut bytes = serde_json::to_vec(evidence).unwrap();
            bytes.push(b'\n');
            anchored
                .bind_file(std::ffi::OsStr::new(STAGING_MARKER))
                .unwrap()
                .replace(&bytes)
                .unwrap();
        };
        save_header(&evidence);
        assert!(
            recover_staging(&root).is_err(),
            "live owner must not be reclaimed"
        );
        let last = evidence.owner_birth.start_id.pop().unwrap();
        evidence
            .owner_birth
            .start_id
            .push(if last == '0' { '1' } else { '0' });
        save_header(&evidence);
        assert!(
            recover_staging(&root).is_err(),
            "reused PID must not match old custody"
        );
        evidence.owner_pid = daemon_pid;
        evidence.owner_birth = serde_json::from_slice::<StagingEvidence>(
            original.split(|byte| *byte == b'\n').next().unwrap(),
        )
        .unwrap()
        .owner_birth;
        evidence.custody = crate::process::StagingCustody::Uncertain;
        save_header(&evidence);
        assert!(
            recover_staging(&root).is_err(),
            "unknown native resources must remain Recovery"
        );
        anchored
            .bind_file(std::ffi::OsStr::new(STAGING_MARKER))
            .unwrap()
            .replace(&original[..original.len() - 1])
            .unwrap();
        assert!(
            recover_staging(&root).is_err(),
            "torn journal must remain Recovery"
        );
        let mut publication = original.clone();
        publication.extend_from_slice(b"U\n");
        anchored
            .bind_file(std::ffi::OsStr::new(STAGING_MARKER))
            .unwrap()
            .replace(&publication)
            .unwrap();
        assert!(
            recover_staging(&root).is_err(),
            "publication may have orphaned non-journalled builds"
        );
        anchored
            .bind_file(std::ffi::OsStr::new(STAGING_MARKER))
            .unwrap()
            .replace(&original)
            .unwrap();
        let stage = root.join("plugins/.staging-crash");
        let mount = stage.join("volume");
        let unrelated = root.join("plugins/.staging-unrelated");
        std::fs::create_dir(&unrelated).unwrap();
        let (mut evidence, _, _) = staging_evidence(&anchored).unwrap();
        let may_remove = !legacy
            && plugins_mode & 0o022 == 0
            && [&root.join("plugins"), &stage, &mount].iter().all(|path| {
                std::fs::metadata(path)
                    .and_then(|metadata| metadata.created())
                    .is_ok()
            });
        if plugins_mode & 0o022 != 0 {
            assert!(evidence.removal.is_none());
        }
        if legacy {
            evidence.removal = None;
            save_header(&evidence);
        }
        if phase == "prepared" && !legacy {
            let outside = tempfile::tempdir().unwrap();
            std::fs::write(outside.path().join("retained"), b"untouched").unwrap();
            let empty_replacement = stage.with_file_name(".staging-replacement");
            std::fs::rename(&stage, &empty_replacement).unwrap();
            std::fs::create_dir_all(&mount).unwrap();
            assert!(recover_staging(&root).is_err());
            assert!(mount.is_dir(), "replacement stage must survive");
            std::fs::remove_dir(&mount).unwrap();
            std::fs::remove_dir(&stage).unwrap();
            std::fs::rename(&empty_replacement, &stage).unwrap();

            for dir in [&stage, &mount] {
                let retained = dir.join("retained");
                std::fs::write(&retained, b"untouched").unwrap();
                assert!(recover_staging(&root).is_err());
                assert_eq!(std::fs::read(&retained).unwrap(), b"untouched");
                assert!(mount.is_dir(), "nonempty staging must remain intact");
                std::fs::remove_file(retained).unwrap();
            }
            let saved = mount.with_file_name("saved");
            std::fs::rename(&mount, &saved).unwrap();
            std::os::unix::fs::symlink(outside.path(), &mount).unwrap();
            assert!(
                recover_staging(&root).is_err(),
                "recovery must not follow a replaced mountpoint"
            );
            assert_eq!(
                std::fs::read(outside.path().join("retained")).unwrap(),
                b"untouched"
            );
            std::fs::remove_file(&mount).unwrap();
            assert!(
                recover_staging(&root).is_err(),
                "missing mount without cleanup intent"
            );
            std::fs::rename(&saved, &mount).unwrap();

            if let Some(proof) = evidence.removal.as_mut() {
                proof.directory_created += Duration::from_secs(1);
                save_header(&evidence);
                assert!(recover_staging(&root).is_err());
                assert!(
                    mount.is_dir(),
                    "device and inode alone cannot authorize removal"
                );
                anchored
                    .bind_file(std::ffi::OsStr::new(STAGING_MARKER))
                    .unwrap()
                    .replace(&original)
                    .unwrap();
            }
        }
        if may_remove && phase == "prepared" {
            use std::os::unix::fs::PermissionsExt;

            let permissions = std::fs::metadata(&mount).unwrap().permissions();
            std::fs::set_permissions(
                &mount,
                std::fs::Permissions::from_mode(permissions.mode() | 0o022),
            )
            .unwrap();
            let error = recover_staging(&root).unwrap_err();
            assert_eq!(
                error.to_string(),
                "anchored directory is not owned or permits shared writes"
            );
            assert!(mount.is_dir(), "shared-writable mount must survive");
            assert_eq!(
                anchored
                    .read_regular(Path::new(STAGING_MARKER), 1024 * 1024)
                    .unwrap()
                    .unwrap(),
                original
            );
            std::fs::set_permissions(&mount, permissions).unwrap();

            crate::session::anchored_fs::FAIL_SYNC_ONCE.set(Some(stage.clone()));
            assert!(recover_stale_staging().is_err());
            assert!(
                stage.is_dir(),
                "cleanup was interrupted after mountpoint removal"
            );
            assert!(!mount.exists());
            assert!(root.join(STAGING_MARKER).exists());
            std::fs::rename(&unrelated, &mount).unwrap();
            assert!(recover_stale_staging().is_err());
            assert!(mount.is_dir(), "a retry must preserve a replacement mount");
            std::fs::rename(&mount, &unrelated).unwrap();
            crate::session::anchored_fs::FAIL_SYNC_ONCE.set(Some(root.join("plugins")));
            assert!(recover_stale_staging().is_err());
            assert!(!stage.exists());
            assert!(root.join(STAGING_MARKER).exists());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match recover_stale_staging() {
                Ok(()) => break,
                Err(error) => {
                    assert!(
                        Instant::now() < deadline,
                        "settled staging was not reclaimed: {error:#}"
                    );
                    std::thread::yield_now();
                }
            }
        }
        assert!(check_recovery_evidence().is_ok());
        assert!(begin_operation().is_ok());
        assert!(!root.join(STAGING_MARKER).exists());
        if may_remove {
            assert!(std::fs::symlink_metadata(&stage)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound));
        } else {
            assert!(
                mount.is_dir(),
                "a journal without deletion authority cannot remove staging"
            );
        }
        assert!(
            unrelated.is_dir(),
            "recovery must not scan other staging directories"
        );
    }

    #[tokio::test]
    #[serial]
    async fn startup_reclaims_preacquisition_after_real_daemon_crash() {
        for mode in [0o755, 0o775] {
            crash_staging_and_recover("prepared", false, mode).await;
        }
    }

    #[tokio::test]
    #[serial]
    async fn startup_reclaims_legacy_journal_without_removing_staging_directory() {
        crash_staging_and_recover("prepared", true, 0o755).await;
    }

    #[tokio::test]
    #[serial]
    #[cfg(target_os = "linux")]
    #[ignore = "requires private user/PID/mount namespaces, nsenter, Git, and bubblewrap"]
    async fn startup_reclaims_bounded_linux_volume_after_real_daemon_crash() {
        for phase in ["volume", "writers"] {
            crash_staging_and_recover(phase, false, 0o755).await;
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[ignore = "requires mount --bind in a private mount namespace"]
    fn journal_cleanup_refuses_same_device_bind_mount() {
        use crate::session::AnchoredDir;

        struct Mounted(PathBuf);
        impl Drop for Mounted {
            fn drop(&mut self) {
                _ = std::process::Command::new("umount").arg(&self.0).status();
            }
        }

        let fixture = tempfile::tempdir().unwrap();
        let root = AnchoredDir::open(fixture.path()).unwrap();
        let tree = root.create_child(Path::new("tree")).unwrap();
        let outside = root.create_child(Path::new("outside")).unwrap();
        let mount = tree.create_child(Path::new("mount")).unwrap();
        let outside_file = outside.path().join("retain");
        std::fs::write(&outside_file, b"outside").unwrap();
        assert_eq!(tree.identity().unwrap().0, outside.identity().unwrap().0);

        let status = std::process::Command::new("mount")
            .arg("--bind")
            .arg(outside.path())
            .arg(mount.path())
            .status()
            .unwrap();
        assert!(status.success());
        let _mount = Mounted(mount.path().to_path_buf());
        let error = remove_owned_tree_checked(
            &root,
            Path::new("tree"),
            publication::Identity::capture(tree.descriptor()).unwrap(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("operation crosses a host mount"));
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"outside");
    }

    struct RestoreMode(Vec<std::path::PathBuf>);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for path in &self.0 {
                _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
            }
        }
    }

    #[test]
    fn owned_cleanup_unlinks_legacy_and_internal_links_without_changing_targets() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let fixture = tempfile::tempdir().unwrap();
        let outside = fixture.path().join("user-source");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("retained"), b"user bytes").unwrap();
        let mut restore = RestoreMode(vec![outside.clone()]);
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o555)).unwrap();
        let before = std::fs::metadata(&outside).unwrap();
        let legacy = fixture.path().join("legacy-dev");
        symlink(&outside, &legacy).unwrap();
        remove_owned_tree(&legacy).unwrap();
        assert!(std::fs::symlink_metadata(&legacy).is_err());
        let owned = fixture.path().join("owned");
        std::fs::create_dir(&owned).unwrap();
        std::fs::create_dir(owned.join("nested")).unwrap();
        std::fs::write(owned.join("nested/payload"), b"owned bytes").unwrap();
        restore.0.push(owned.clone());
        restore.0.push(owned.join("nested"));
        std::fs::set_permissions(owned.join("nested"), std::fs::Permissions::from_mode(0o555))
            .unwrap();
        symlink(&outside, owned.join("outside")).unwrap();
        symlink(fixture.path().join("missing"), owned.join("dangling")).unwrap();
        std::fs::set_permissions(&owned, std::fs::Permissions::from_mode(0o555)).unwrap();
        remove_owned_tree(&owned).unwrap();
        assert!(!owned.exists());
        let after = std::fs::metadata(&outside).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        assert_eq!(after.permissions().mode(), before.permissions().mode());
        assert_eq!(
            std::fs::read(outside.join("retained")).unwrap(),
            b"user bytes"
        );
    }

    async fn readonly_installation_cleanup(case: &str) {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        let effects = tempfile::tempdir().unwrap();
        let node = super::super::write_fake_node(effects.path(), "node");
        let _node = crate::session::test_support::EnvGuard::set(&[("AOE_ACP_NODE", &node)]);
        let id = "acme.readonly";
        let base = format!(
            "id = \"{id}\"\nname = \"Readonly\"\nversion = \"1.0.0\"\napi_version = 2\ncapabilities = [\"runtime.worker\"]\n[runtime]\nkind = \"command\"\ncommand = [\"sh\"]\nsystem = true\n"
        );
        let manifest = source.path().join("aoe-plugin.toml");
        std::fs::write(&manifest, &base).unwrap();
        std::fs::create_dir_all(source.path().join("assets/nested")).unwrap();
        std::fs::write(source.path().join("assets/nested/payload"), b"retained").unwrap();
        let directories = [
            source.path().to_path_buf(),
            source.path().join("assets"),
            source.path().join("assets/nested"),
        ];
        let _restore = RestoreMode(directories.to_vec());
        for directory in &directories {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        let source_identity = std::fs::metadata(source.path()).unwrap();
        let input = source.path().to_str().unwrap();
        let final_dir = super::super::plugins_dir().unwrap().join(id);
        let backup = final_dir.with_file_name(format!("{id}.bak"));
        let _installed = RestoreMode(
            [&final_dir, &backup]
                .iter()
                .flat_map(|tree| {
                    [
                        tree.to_path_buf(),
                        tree.join("assets"),
                        tree.join("assets/nested"),
                    ]
                })
                .collect(),
        );
        if case == "failed-install" {
            std::fs::write(
                &manifest,
                format!("{base}\n[[runtime.build]]\ncommand = [\"sh\", \"-c\", \"exit 1\"]\n"),
            )
            .unwrap();
            let result = install(input, true, false).await;
            assert!(!super::super::execution::needs_recovery(&result));
            assert!(format!("{:#}", result.unwrap_err()).contains("build step"));
            assert!(!final_dir.exists());
            assert!(!Config::load().unwrap().plugins.contains_key(id));
            assert!(Lockfile::load().unwrap().get(id).is_none());
            assert!(begin_operation().is_ok());
            for directory in &directories {
                assert_eq!(
                    std::fs::metadata(directory).unwrap().permissions().mode() & 0o777,
                    0o555
                );
            }
            return;
        }
        install(input, true, false).await.unwrap();
        assert_eq!(
            std::fs::metadata(final_dir.join("assets/nested"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        if case != "uninstall" {
            let before_hash = super::super::integrity::tree_hash(&final_dir).unwrap();
            let before_config = serde_json::to_value(&Config::load().unwrap().plugins[id]).unwrap();
            let before_lock = Lockfile::load().unwrap().get(id).cloned();
            let mut next = base.replace("1.0.0", "2.0.0");
            if case == "failed-build" {
                next.push_str("\n[[runtime.build]]\ncommand = [\"sh\", \"-c\", \"exit 1\"]\n");
            }
            std::fs::write(&manifest, &next).unwrap();
            let fingerprint = match preview_update(id, true).await.unwrap() {
                UpdatePreview::SafeUpdate { fingerprint, .. } => fingerprint,
                UpdatePreview::ConsentRequired { consent, .. } => consent.fingerprint,
                other => panic!("expected update: {other:?}"),
            };
            let result = apply_update(id, Some(fingerprint), true, OperationLog::Inherit).await;
            if case == "failed-build" {
                assert!(!super::super::execution::needs_recovery(&result));
                assert!(format!("{:#}", result.unwrap_err()).contains("build step"));
                assert_eq!(
                    super::super::integrity::tree_hash(&final_dir).unwrap(),
                    before_hash
                );
                assert_eq!(
                    serde_json::to_value(&Config::load().unwrap().plugins[id]).unwrap(),
                    before_config
                );
                assert_eq!(Lockfile::load().unwrap().get(id), before_lock.as_ref());
            } else {
                assert_eq!(result.unwrap().version, "2.0.0");
            }
            assert!(!final_dir.with_file_name(format!("{id}.bak")).exists());
        }
        assert_eq!(
            std::fs::metadata(&final_dir).unwrap().permissions().mode() & 0o777,
            0o555
        );
        uninstall(id).unwrap();
        assert!(!final_dir.exists());
        assert!(!Config::load().unwrap().plugins.contains_key(id));
        assert!(Lockfile::load().unwrap().get(id).is_none());
        let after = std::fs::metadata(source.path()).unwrap();
        assert_eq!(
            (after.dev(), after.ino()),
            (source_identity.dev(), source_identity.ino())
        );
        for directory in &directories {
            assert_eq!(
                std::fs::metadata(directory).unwrap().permissions().mode() & 0o777,
                0o555
            );
        }
        assert_eq!(
            std::fs::read(source.path().join("assets/nested/payload")).unwrap(),
            b"retained"
        );
        assert!(begin_operation().is_ok());
    }

    #[tokio::test]
    #[serial]
    async fn readonly_nonempty_installation_uninstalls() {
        readonly_installation_cleanup("uninstall").await;
    }

    #[tokio::test]
    #[serial]
    async fn readonly_nonempty_failed_install_removes_uncommitted_tree() {
        readonly_installation_cleanup("failed-install").await;
    }

    #[tokio::test]
    #[serial]
    async fn readonly_nonempty_failed_build_restores_prior_installation() {
        readonly_installation_cleanup("failed-build").await;
    }

    #[tokio::test]
    #[serial]
    async fn readonly_nonempty_update_removes_old_backup() {
        readonly_installation_cleanup("update").await;
    }

    #[test]
    #[serial]
    fn staging_marker_blocks_admission_after_process_ownership_is_lost() {
        let _home = isolate_app_dir();
        let marker = crate::session::get_app_dir().unwrap().join(STAGING_MARKER);
        std::fs::write(&marker, "staging acquisition interrupted").unwrap();
        assert!(check_recovery_evidence().is_err());
        assert!(begin_operation().is_err());
        register_staging(&marker);
        assert!(check_recovery_evidence().is_ok());
        assert!(begin_operation().is_err());
        unregister_staging(&marker);
        assert!(check_recovery_evidence().is_err());
        std::fs::remove_file(marker).unwrap();
        assert!(begin_operation().is_ok());
    }

    #[tokio::test]
    #[serial]
    #[cfg_attr(
        target_os = "linux",
        ignore = "requires private user/mount namespaces and bubblewrap"
    )]
    async fn staging_volume_failed_publication_copy_preserves_prior_install() {
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("aoe-plugin.toml"),
            "id = \"acme.copy\"\nname = \"Copy\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        std::fs::write(source.path().join("worker"), b"new").unwrap();
        let operation = begin_operation().unwrap();
        let prepared = prepare_install(
            source.path().to_str().unwrap(),
            false,
            Some(operation.clone()),
        )
        .await
        .unwrap();
        let final_dir = super::super::plugins_dir().unwrap().join("acme.copy");
        std::fs::create_dir(&final_dir).unwrap();
        std::fs::write(final_dir.join("old"), b"old").unwrap();
        let prior = PriorMetadata::capture("acme.copy").unwrap();
        let changing = prepared.fetched.tree.join("worker");
        let mut gate = fetch::test_gate::install(&changing, "copy");
        let destination = final_dir.clone();
        let task = tokio::task::spawn_blocking(move || {
            let result = replace_and_build(
                (&prepared.fetched, prepared.verification.as_ref()),
                prepared.dev,
                &destination,
                &NodeEnv::new(),
                &OperationLog::Inherit,
                || panic!("metadata must not commit before a verified copy"),
                &prior,
            );
            prepared.fetched.close().unwrap();
            result
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut gate.entered)
            .await
            .unwrap()
            .unwrap();
        std::fs::remove_file(changing).unwrap();
        gate.release();
        assert!(task.await.unwrap().is_err());
        assert_eq!(std::fs::read(final_dir.join("old")).unwrap(), b"old");
        assert!(!final_dir.with_file_name("acme.copy.bak").exists());
        assert_eq!(std::fs::read_dir(final_dir).unwrap().count(), 1);
        assert!(std::fs::read_dir(super::super::plugins_dir().unwrap())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".publish-")));
        drop(operation);
        assert!(begin_operation().is_ok());
    }

    #[tokio::test]
    #[serial]
    #[cfg_attr(
        target_os = "linux",
        ignore = "requires private user/mount namespaces and bubblewrap"
    )]
    async fn staging_volume_readonly_publication_exits_clean_without_displacing_prior_tree() {
        use std::os::unix::fs::PermissionsExt;
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("aoe-plugin.toml"),
            "id = \"acme.copy\"\nname = \"Copy\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        let readonly = source.path().join("readonly");
        std::fs::create_dir(&readonly).unwrap();
        std::fs::write(readonly.join("payload"), b"approved").unwrap();
        let _restore = RestoreMode(vec![readonly.clone()]);
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o555)).unwrap();
        let operation = begin_operation().unwrap();
        let prepared = prepare_install(
            source.path().to_str().unwrap(),
            false,
            Some(operation.clone()),
        )
        .await
        .unwrap();
        let final_dir = super::super::plugins_dir().unwrap().join("acme.copy");
        std::fs::create_dir(&final_dir).unwrap();
        std::fs::write(final_dir.join("old"), b"old").unwrap();
        let before = super::super::integrity::tree_hash(&final_dir).unwrap();
        let prior = PriorMetadata::capture("acme.copy").unwrap();
        let backup = final_dir.with_file_name("acme.copy.bak");
        let mut backup_gate = fetch::test_gate::install(&final_dir, "publication-backup");
        let backup_destination = final_dir.clone();
        let backup_prior = PriorMetadata::capture("acme.copy").unwrap();
        let backup_task = tokio::task::spawn_blocking(move || {
            let error = replace_and_build(
                (&prepared.fetched, prepared.verification.as_ref()),
                prepared.dev,
                &backup_destination,
                &NodeEnv::new(),
                &OperationLog::Inherit,
                || panic!("failed backup must not commit"),
                &backup_prior,
            )
            .unwrap_err();
            assert!(format!("{error:#}").contains("backing up current"));
            prepared
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut backup_gate.entered)
            .await
            .unwrap()
            .unwrap();
        std::fs::create_dir(&backup).unwrap();
        std::fs::write(backup.join("obstruction"), b"retained").unwrap();
        backup_gate.release();
        let prepared = backup_task.await.unwrap();
        remove_owned_tree(&backup).unwrap();
        let destination = final_dir.clone();
        tokio::task::spawn_blocking(move || {
            let fetched = &prepared.fetched;
            // All these exits leave a complete, nonempty read-only copy.
            let exists = move_into_place(fetched, &destination).unwrap_err();
            assert!(format!("{exists:#}").contains("already exists"));
            let rename: Result<()> = with_publication(fetched, &destination, |tree| {
                std::fs::rename(tree, destination.join("missing/child"))?;
                Ok(())
            });
            assert!(rename.is_err());
            let panic: Result<()> = with_publication(fetched, &destination, |_| {
                panic!("controlled publication panic")
            });
            assert!(super::super::execution::needs_recovery(&panic));
            std::fs::write(fetched.tree.join("readonly/payload"), b"changed").unwrap();
            let mismatch = replace_and_build(
                (fetched, prepared.verification.as_ref()),
                prepared.dev,
                &destination,
                &NodeEnv::new(),
                &OperationLog::Inherit,
                || panic!("unverified copy must not commit"),
                &prior,
            )
            .unwrap_err();
            assert!(format!("{mismatch:#}").contains("differs from the approved staging tree"));
            prepared.fetched.close().unwrap();
        })
        .await
        .unwrap();
        assert_eq!(
            super::super::integrity::tree_hash(&final_dir).unwrap(),
            before
        );
        assert!(!final_dir.with_file_name("acme.copy.bak").exists());
        assert!(std::fs::read_dir(super::super::plugins_dir().unwrap())
            .unwrap()
            .all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".publish-")));
        assert_eq!(
            std::fs::metadata(&readonly).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(
            std::fs::read(readonly.join("payload")).unwrap(),
            b"approved"
        );
        drop(operation);
        assert!(begin_operation().is_ok());
    }

    #[tokio::test]
    #[serial]
    #[cfg_attr(
        target_os = "linux",
        ignore = "requires private user/mount namespaces and bubblewrap"
    )]
    async fn staging_volume_publication_cleanup_failure_retains_path_and_exclusion() {
        use nix::sys::stat::Mode;
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("aoe-plugin.toml"),
            "id = \"acme.publish\"\nname = \"Publish\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        let plugins = super::super::plugins_dir().unwrap();
        let final_dir = plugins.join("acme.publish");
        let mut cleanup = fetch::test_gate::install(&final_dir, "publication-cleanup");
        let mut preparation = fetch::test_gate::install(&plugins, "source-prepared");
        let input = source.path().to_str().unwrap().to_owned();
        let task = tokio::spawn(async move { install(&input, true, false).await });
        preparation.wait_for_preparation().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut cleanup.entered)
            .await
            .unwrap()
            .unwrap();
        let publication = std::fs::read_dir(&plugins)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".publish-")
            })
            .unwrap();
        let obstruction = publication.join("unsafe-fifo");
        nix::unistd::mkfifo(&obstruction, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        cleanup.release();
        let error = task.await.unwrap().unwrap_err();
        assert!(error
            .downcast_ref::<super::super::execution::RecoveryRequired>()
            .is_some());
        assert!(format!("{error:#}").contains(publication.to_str().unwrap()));
        assert!(publication.is_dir());
        assert!(final_dir.join("aoe-plugin.toml").is_file());
        assert!(crate::session::get_app_dir()
            .unwrap()
            .join(".plugin-recovery-required")
            .is_file());
        assert!(begin_operation().is_err());
        std::fs::remove_file(obstruction).unwrap();
        remove_owned_tree(&publication).unwrap();
    }

    #[tokio::test]
    #[serial]
    #[cfg_attr(
        target_os = "linux",
        ignore = "requires private user/mount namespaces and bubblewrap"
    )]
    async fn staging_volume_cleanup_failure_retains_marker_and_operation_lock() {
        let _home = isolate_app_dir();
        update_config(|config| config.session.plugin_staging_sandbox = true).unwrap();
        let source = tempfile::tempdir().unwrap();
        let repo = source.path().join("acme/cleanup.git");
        std::fs::create_dir_all(&repo).unwrap();
        let _git_paths = crate::session::test_support::EnvGuard::unset(&[
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_TEMPLATE_DIR",
        ]);
        let clone_base = format!("file://{}", source.path().display());
        let _git = crate::session::test_support::EnvGuard::set(&[
            ("AOE_GITHUB_CLONE_BASE", clone_base.as_str()),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        std::fs::write(
            repo.join("aoe-plugin.toml"),
            "id = \"acme.cleanup\"\nname = \"Cleanup\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        for args in [
            ["init", "--initial-branch=main"].as_slice(),
            ["add", "aoe-plugin.toml"].as_slice(),
            [
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "commit",
                "-m",
                "fixture",
            ]
            .as_slice(),
        ] {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let operation = begin_operation().unwrap();
        let prepared = prepare_install("gh:acme/cleanup@main", false, Some(operation.clone()))
            .await
            .unwrap();
        let marker = crate::session::get_app_dir().unwrap().join(STAGING_MARKER);
        std::fs::remove_file(&marker).unwrap();
        std::fs::create_dir(&marker).unwrap();
        let result = prepared.fetched.cleanup().await;
        assert!(super::super::execution::needs_recovery(&result));
        drop(operation);
        assert!(marker.is_dir());
        assert!(check_recovery_evidence().is_err());
        assert!(begin_operation().is_err());
    }

    #[tokio::test]
    #[serial]
    async fn metadata_failures_restore_target_tree_and_exact_prior_intent() {
        let _reload = super::super::ReloadRegistryOnDrop;
        for operation in ["install", "update", "repair"] {
            for boundary in ["config", "lock", "restoration"] {
                for dev in [false, true] {
                    let _home = isolate_app_dir();
                    let source = tempfile::tempdir().unwrap();
                    let id = "acme.metadata";
                    let manifest = |version| {
                        format!("id = \"{id}\"\nname = \"Metadata\"\nversion = \"{version}\"\napi_version = 2\n")
                    };
                    std::fs::write(source.path().join("aoe-plugin.toml"), manifest("1.0.0"))
                        .unwrap();
                    let input = source.path().display().to_string();
                    if operation != "install" {
                        install(&input, true, dev).await.unwrap();
                    }
                    update_config(|config| {
                        let row = config.plugins.entry(id.into()).or_default();
                        row.enabled = false;
                        row.settings.insert(
                            "retained".into(),
                            toml::Value::String("exact setting".into()),
                        );
                        row.dismissed_update = Some("prior dismissal".into());
                    })
                    .unwrap();
                    let prior_config =
                        serde_json::to_value(&Config::load().unwrap().plugins[id]).unwrap();
                    let prior_lock = Lockfile::load().unwrap().get(id).cloned();
                    let final_dir = super::super::plugins_dir().unwrap().join(id);
                    let prior_tree = if operation == "update" {
                        Some(std::fs::read(final_dir.join("aoe-plugin.toml")).unwrap())
                    } else {
                        if operation == "repair" {
                            std::fs::remove_dir_all(&final_dir).unwrap();
                        }
                        None
                    };
                    std::fs::write(source.path().join("aoe-plugin.toml"), manifest("2.0.0"))
                        .unwrap();
                    let fingerprint = if operation == "install" {
                        preview_install(&input, dev).await.unwrap().fingerprint
                    } else {
                        match preview_update(id, true).await.unwrap() {
                            UpdatePreview::SafeUpdate { fingerprint, .. } => fingerprint,
                            UpdatePreview::ConsentRequired { consent, .. } => consent.fingerprint,
                            other => panic!("expected repair/update candidate: {other:?}"),
                        }
                    };
                    let mut commit = fetch::test_gate::install(&final_dir, "metadata-commit");
                    let mut rollback = fetch::test_gate::install(&final_dir, "rollback");
                    let mut preparation = fetch::test_gate::install(
                        &super::super::plugins_dir().unwrap(),
                        "source-prepared",
                    );
                    let task = tokio::spawn(async move {
                        if operation == "install" {
                            apply_install(&input, &fingerprint, dev, OperationLog::Inherit).await
                        } else {
                            apply_update(id, Some(fingerprint), true, OperationLog::Inherit).await
                        }
                    });
                    preparation.wait_for_preparation().await;
                    tokio::time::timeout(std::time::Duration::from_secs(5), &mut commit.entered)
                        .await
                        .unwrap()
                        .unwrap();
                    update_config(|config| {
                        config.default_profile = "concurrent-unrelated-edit".into()
                    })
                    .unwrap();
                    let path = if boundary == "config" {
                        crate::session::config::config_path().unwrap()
                    } else {
                        crate::session::get_app_dir().unwrap().join("plugins.lock")
                    };
                    let rescue = path.with_extension("saved");
                    let existed = path.exists();
                    if existed {
                        std::fs::rename(&path, &rescue).unwrap();
                    }
                    std::fs::create_dir(&path).unwrap();
                    commit.release();
                    tokio::time::timeout(std::time::Duration::from_secs(5), &mut rollback.entered)
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(crate::session::try_acquire_storage_flock(
                        &crate::session::get_app_dir().unwrap(),
                        crate::acp::adapters::GRANT_LOCK,
                    )
                    .unwrap()
                    .is_none());
                    if boundary != "restoration" {
                        std::fs::remove_dir(&path).unwrap();
                        if existed {
                            std::fs::rename(&rescue, &path).unwrap();
                        }
                    }
                    rollback.release();
                    let error = task.await.unwrap().unwrap_err();
                    if boundary == "restoration" {
                        assert!(
                            error
                                .downcast_ref::<super::super::execution::RecoveryRequired>()
                                .is_some(),
                            "{error:#}"
                        );
                        assert!(crate::session::get_app_dir()
                            .unwrap()
                            .join(".plugin-recovery-required")
                            .exists());
                    } else {
                        assert!(!super::super::execution::needs_recovery::<()>(&Err(error)));
                        assert_eq!(Lockfile::load().unwrap().get(id), prior_lock.as_ref());
                    }
                    assert_eq!(
                        serde_json::to_value(&Config::load().unwrap().plugins[id]).unwrap(),
                        prior_config
                    );
                    assert_eq!(
                        Config::load().unwrap().default_profile,
                        "concurrent-unrelated-edit"
                    );
                    assert_eq!(
                        std::fs::read(final_dir.join("aoe-plugin.toml")).ok(),
                        prior_tree
                    );
                    assert!(source.path().join("aoe-plugin.toml").exists());
                }
            }
        }
    }

    fn ui(slot: UiSlot, id: &str) -> UiContribution {
        UiContribution {
            slot,
            id: id.to_string(),
            title: None,
            icon: None,
            entry: None,
            files: None,
            web_images: false,
            deep_link: false,
            search: None,
            placement: None,
            split_view: false,
            visible_when: None,
            terminal: Vec::new(),
            lazy: false,
        }
    }

    #[test]
    fn a_terminal_command_shows_where_each_argument_ends() {
        let shown = |words: &[&str]| {
            let mut page = ui(UiSlot::Page, "board");
            page.terminal = words.iter().map(|word| word.to_string()).collect();
            ui_views(&[page]).remove(0).terminal
        };
        assert_eq!(shown(&[]), None);
        assert_eq!(shown(&["bin/view", "--all"]).unwrap(), "bin/view --all");
        assert_eq!(
            shown(&["bin/view", "hello  world", ""]).unwrap(),
            "bin/view 'hello  world' ''"
        );
    }

    #[tokio::test]
    #[serial]
    async fn an_install_whose_page_files_cannot_be_served_fails_and_leaves_nothing() {
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        std::fs::write(
            source.path().join("aoe-plugin.toml"),
            format!(
                "id = \"acme.board\"\nname = \"Board\"\nversion = \"1.0.0\"\napi_version = {}\n\n\
                 [[ui]]\nslot = \"page\"\nid = \"board\"\ntitle = \"Board\"\n\
                 entry = \"board.html\"\nfiles = \"dist\"\n",
                aoe_plugin_api::API_VERSION
            ),
        )
        .unwrap();
        std::fs::write(source.path().join("board.html"), "<p>board</p>").unwrap();
        let input = source.path().to_str().unwrap().to_owned();
        let error = install(&input, true, false).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("page files in dist cannot be served"),
            "{error:#}"
        );
        assert!(!super::super::plugins_dir()
            .unwrap()
            .join("acme.board")
            .exists());
    }

    #[tokio::test]
    #[serial]
    async fn a_rejected_update_serves_the_restored_page_files() {
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let (id, source) = ("acme.board", tempfile::tempdir().unwrap());
        let write_manifest = |version: &str| {
            let page = "[[ui]]\nslot = \"page\"\nid = \"board\"\ntitle = \"Board\"\nentry = \"board.html\"\nfiles = \"dist\"\n";
            let head = format!(
                "id = \"{id}\"\nname = \"Board\"\nversion = \"{version}\"\napi_version = {}\n\n",
                aoe_plugin_api::API_VERSION
            );
            std::fs::write(source.path().join("aoe-plugin.toml"), head + page).unwrap();
        };
        write_manifest("1.0.0");
        std::fs::write(source.path().join("board.html"), "<p>board</p>").unwrap();
        std::fs::create_dir(source.path().join("dist")).unwrap();
        std::fs::write(source.path().join("dist/a.js"), "a").unwrap();
        install(source.path().to_str().unwrap(), true, false)
            .await
            .unwrap();
        let listed = || {
            let registry = super::super::registry();
            registry
                .page_folder(registry.get(id).unwrap(), "dist")
                .is_some()
        };
        // A page request while the candidate, which has no folder, is in place.
        let dist = super::super::plugins_dir().unwrap().join(id).join("dist");
        std::fs::rename(&dist, dist.with_extension("away")).unwrap();
        assert!(!listed());
        std::fs::rename(dist.with_extension("away"), &dist).unwrap();

        std::fs::remove_dir_all(source.path().join("dist")).unwrap();
        write_manifest("2.0.0");
        let fingerprint = match preview_update(id, true).await.unwrap() {
            UpdatePreview::SafeUpdate { fingerprint, .. } => fingerprint,
            UpdatePreview::ConsentRequired { consent, .. } => consent.fingerprint,
            other => panic!("expected an update: {other:?}"),
        };
        let result = apply_update(id, Some(fingerprint), true, OperationLog::Inherit).await;
        assert!(format!("{:#}", result.unwrap_err()).contains("cannot be served"));
        assert!(listed(), "the restored folder is served again");
    }

    /// While an update builds, the new files are in place and the old approval doesn't cover them.
    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_terminal_view_outlives_an_update_but_not_turning_the_plugin_off() {
        use crate::plugin::page_terminal::{open, stop_undeclared, OpenError};
        use crate::tmux::utils::{probe_pane, PaneProbe};
        use std::os::unix::fs::PermissionsExt;
        crate::tmux::test_helpers::require_tmux!();
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let id = "acme.board";
        let source = tempfile::tempdir().unwrap();
        let write_manifest = |version: &str| {
            std::fs::write(
                source.path().join("aoe-plugin.toml"),
                format!(
                    "id = \"{id}\"\nname = \"Board\"\nversion = \"{version}\"\napi_version = {}\n\
                     capabilities = [\"process.spawn\"]\n\n[[ui]]\nslot = \"page\"\nid = \"board\"\n\
                     title = \"Board\"\nentry = \"board.html\"\nterminal = [\"view\"]\n",
                    aoe_plugin_api::API_VERSION
                ),
            )
            .unwrap();
        };
        write_manifest("1.0.0");
        std::fs::write(source.path().join("board.html"), "<p>board</p>").unwrap();
        let program = source.path().join("view");
        std::fs::write(&program, "#!/bin/sh\nexec sleep 600\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let input = source.path().to_str().unwrap().to_owned();
        install(&input, true, false).await.unwrap();
        let refused = open(id, "board", None, false, true);
        assert!(matches!(refused, Err(OpenError::NotRunning(_))));
        let opened = open(id, "board", None, false, false).unwrap();
        let name = opened.tmux_session;
        assert!(opened.created, "the refusal started nothing");
        let _session = crate::tmux::test_helpers::TmuxTestSession::from_name(&name);
        assert!(!open(id, "board", None, false, true).unwrap().created);

        write_manifest("2.0.0");
        let fingerprint = match preview_update(id, true).await.unwrap() {
            UpdatePreview::SafeUpdate { fingerprint, .. } => fingerprint,
            UpdatePreview::ConsentRequired { consent, .. } => consent.fingerprint,
            other => panic!("expected an update: {other:?}"),
        };
        let final_dir = super::super::plugins_dir().unwrap().join(id);
        let mut commit = fetch::test_gate::install(&final_dir, "metadata-commit");
        let mut preparation =
            fetch::test_gate::install(&super::super::plugins_dir().unwrap(), "source-prepared");
        let update = tokio::spawn(apply_update(
            id,
            Some(fingerprint),
            true,
            OperationLog::Inherit,
        ));
        preparation.wait_for_preparation().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut commit.entered)
            .await
            .unwrap()
            .unwrap();
        let lock = publication_lock_name(id);
        let app_dir = crate::session::get_app_dir().unwrap();
        let free = crate::session::try_acquire_storage_flock(&app_dir, &lock).unwrap();
        assert!(free.is_none(), "an update holds off view starts");
        // Folder order decides whether the old version, still approved, is loaded for the new one.
        let old = final_dir.with_file_name(format!("{id}.bak"));
        std::fs::remove_file(old.join("aoe-plugin.toml")).unwrap();
        tokio::task::spawn_blocking(stop_undeclared).await.unwrap();
        assert_eq!(probe_pane(&name), PaneProbe::Alive);
        commit.release();
        update.await.unwrap().unwrap();

        // Withdrawing the version that started the view ends it, though the installed one is fine.
        let index = source.path().join("featured.toml");
        let entry = format!("[plugins.\"{id}\"]\nsource = \"gh:acme/board\"\nversions = {{}}\n");
        std::fs::write(&index, entry + "revoked = [\"1.0.0\"]\n").unwrap();
        let _featured =
            crate::session::test_support::EnvGuard::set(&[("AOE_FEATURED_INDEX_PATH", &index)]);
        tokio::task::spawn_blocking(stop_undeclared).await.unwrap();
        assert_eq!(probe_pane(&name), PaneProbe::Missing);
        assert!(open(id, "board", None, false, false).unwrap().created);
        tokio::task::spawn_blocking(stop_undeclared).await.unwrap();
        assert!(!open(id, "board", None, false, false).unwrap().created);

        // An old version that could not be removed must not keep the view of a plugin turned off.
        std::fs::create_dir(&old).unwrap();
        set_enabled(id, false).unwrap();
        assert_eq!(probe_pane(&name), PaneProbe::Missing);
    }

    fn manifest_with_aoe_version(range: Option<&str>) -> PluginManifest {
        let aoe = range
            .map(|r| format!("aoe_version = \"{r}\"\n"))
            .unwrap_or_default();
        PluginManifest::from_toml_str(&format!(
            "id = \"acme.thing\"\nname = \"Thing\"\nversion = \"1.0.0\"\napi_version = 4\n{aoe}"
        ))
        .unwrap()
    }

    /// Declining must neither provision Node nor build nor touch the installed
    /// version; the approved control proves the observations are connected.
    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_declined_update_neither_provisions_nor_builds() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _home = isolate_app_dir();
        let src = tempfile::tempdir().unwrap();
        let manifest = |version: &str, build: &str| {
            format!(
                "id = \"acme.upd\"\nname = \"Upd\"\nversion = \"{version}\"\napi_version = 2\n\
                 capabilities = [\"runtime.worker\"]\n\n[runtime]\nkind = \"command\"\n\
                 command = [\"sh\"]\nsystem = true\n{build}"
            )
        };
        let manifest_path = src.path().join("aoe-plugin.toml");
        std::fs::write(&manifest_path, manifest("0.1.0", "")).unwrap();
        install(src.path().to_str().unwrap(), true, false)
            .await
            .unwrap();
        let installed = super::super::plugins_dir().unwrap().join("acme.upd");
        let installed_version = || {
            Lockfile::load()
                .unwrap()
                .get("acme.upd")
                .unwrap()
                .version
                .clone()
        };

        std::fs::write(
            &manifest_path,
            manifest(
                "0.2.0",
                "\n[[runtime.build]]\ncommand = [\"cp\", \"aoe-plugin.toml\", \"built\"]\n",
            ),
        )
        .unwrap();
        let provisioned = AtomicUsize::new(0);
        let provision = |_: PluginManifest| {
            provisioned.fetch_add(1, Ordering::SeqCst);
            std::future::ready(NodeEnv::new())
        };

        let operation = begin_operation().unwrap();
        let declined = prepare_update("acme.upd", true, true, Some(operation.clone()))
            .await
            .unwrap();
        assert!(declined.needs_consent);
        let err = finish_update(declined, None, operation, provision)
            .await
            .err();
        assert!(err.is_some_and(|e| e.to_string().contains("update cancelled")));
        assert_eq!(provisioned.load(Ordering::SeqCst), 0);
        assert!(!installed.join("built").exists());
        assert_eq!(installed_version(), "0.1.0");

        let operation = begin_operation().unwrap();
        let approved = prepare_update("acme.upd", true, true, Some(operation.clone()))
            .await
            .unwrap();
        let grant_for = |p: &Prepared| CapabilityGrant {
            manifest_hash: p.manifest_hash.clone(),
            capabilities: p.capabilities.clone(),
            env_policy: p.env_policy.clone(),
            run_files: Default::default(),
            takeover_policy: p.takeover_policy.clone(),
            adapter_digests: p.adapter_digests.clone(),
            granted_at: crate::time::Timestamp::now(),
        };
        let grant = grant_for(&approved);
        finish_update(approved, Some(grant), operation, provision)
            .await
            .unwrap();
        assert_eq!(provisioned.load(Ordering::SeqCst), 1);
        assert!(installed.join("built").exists());
        assert_eq!(installed_version(), "0.2.0");

        // A withdrawal after the publication copy must skip the build. One during the build
        // must roll back, including the files, not just leave the old lockfile version in place.
        let external = tempfile::tempdir().unwrap();
        let index = external.path().join("featured.toml");
        let withdrawn = external.path().join("withdrawn.toml");
        let built = external.path().join("build-ran");
        let _featured =
            crate::session::test_support::EnvGuard::set(&[("AOE_FEATURED_INDEX_PATH", &index)]);
        std::fs::write(
            &withdrawn,
            "[plugins.\"acme.upd\"]\nsource = \"gh:acme/upd\"\nversions = {}\nrevoked = [\"0.3.0\"]\n",
        )
        .unwrap();
        let build = format!(
            "\n[[runtime.build]]\ncommand = [\"cp\", \"aoe-plugin.toml\", {built:?}]\n\
             [[runtime.build]]\ncommand = [\"cp\", {withdrawn:?}, {index:?}]\n"
        );
        let candidate = manifest("0.3.0", &build);
        std::fs::write(&manifest_path, &candidate).unwrap();
        let prior_manifest = std::fs::read(installed.join("aoe-plugin.toml")).unwrap();
        for before_build in [true, false] {
            std::fs::write(&index, "").unwrap();
            let operation = begin_operation().unwrap();
            let prepared = prepare_update("acme.upd", true, true, Some(operation))
                .await
                .unwrap();
            let grant = Some(grant_for(&prepared));
            let mut gate = before_build
                .then(|| fetch::test_gate::install(&installed, "publication-displaced"));
            let apply = tokio::task::spawn_blocking(move || {
                let result =
                    apply_prepared(&prepared, grant, &NodeEnv::new(), &OperationLog::Inherit);
                prepared.fetched.close().unwrap();
                result
            });
            if let Some(gate) = &mut gate {
                tokio::time::timeout(std::time::Duration::from_secs(5), &mut gate.entered)
                    .await
                    .expect("update must reach the checkpoint after the copy")
                    .unwrap();
                std::fs::copy(&withdrawn, &index).unwrap();
                gate.release();
            }
            let error = apply.await.unwrap().unwrap_err();
            assert!(error.to_string().contains("withdrawn"), "{error:#}");
            if before_build {
                assert!(
                    !built.exists(),
                    "a withdrawn update must not start its build"
                );
            } else {
                assert_eq!(std::fs::read_to_string(&built).unwrap(), candidate);
            }
            assert_eq!(installed_version(), "0.2.0");
            assert_eq!(
                std::fs::read(installed.join("aoe-plugin.toml")).unwrap(),
                prior_manifest
            );
            assert_eq!(
                std::fs::read(installed.join("built")).unwrap(),
                prior_manifest
            );
            assert!(!installed.with_file_name("acme.upd.bak").exists());
        }

        let operation = begin_operation().unwrap();
        let error = prepare_update("acme.upd", true, true, Some(operation.clone()))
            .await
            .err()
            .expect("prepare must refuse an already withdrawn update");
        assert!(error.to_string().contains("withdrawn"), "{error:#}");
        let input = src.path().to_str().unwrap();
        let error = prepare_install(input, false, Some(operation.clone()))
            .await
            .err()
            .expect("prepare must refuse an already withdrawn install");
        assert!(error.to_string().contains("withdrawn"), "{error:#}");

        std::fs::write(&manifest_path, candidate.replace("acme.upd", "aoe.upd")).unwrap();
        let policy = std::fs::read_to_string(&withdrawn).unwrap();
        std::fs::write(&index, policy.replace("acme.upd", "aoe.upd")).unwrap();
        let error = prepare_install(input, false, Some(operation))
            .await
            .err()
            .expect("prepare must also refuse a withdrawn reserved id");
        assert!(error.to_string().contains("withdrawn"), "{error:#}");
        assert!(matches!(
            error.downcast_ref::<ReservedNamespaceRefusal>(),
            Some(ReservedNamespaceRefusal::UnpinnedVersion { .. })
        ));
    }

    #[derive(Clone, Copy)]
    enum PublicationIndexChange {
        Withdrawal,
        SignedRevision,
    }

    // Separate entry points keep each publication path independently red-provable.
    #[tokio::test]
    #[serial]
    async fn withdrawal_accepted_while_update_waits_on_config_preserves_installation() {
        assert_withdrawal_accepted_while_publication_waits_on_config(
            true,
            PublicationIndexChange::Withdrawal,
        )
        .await;
    }

    #[tokio::test]
    #[serial]
    async fn withdrawal_accepted_while_install_waits_on_config_leaves_no_candidate() {
        assert_withdrawal_accepted_while_publication_waits_on_config(
            false,
            PublicationIndexChange::Withdrawal,
        )
        .await;
    }

    #[tokio::test]
    #[serial]
    async fn signed_revision_accepted_while_update_waits_on_config_preserves_installation() {
        assert_withdrawal_accepted_while_publication_waits_on_config(
            true,
            PublicationIndexChange::SignedRevision,
        )
        .await;
    }

    #[tokio::test]
    #[serial]
    async fn signed_revision_accepted_while_install_waits_on_config_leaves_no_candidate() {
        assert_withdrawal_accepted_while_publication_waits_on_config(
            false,
            PublicationIndexChange::SignedRevision,
        )
        .await;
    }

    async fn assert_withdrawal_accepted_while_publication_waits_on_config(
        update: bool,
        change: PublicationIndexChange,
    ) {
        use crate::git::test_support::run_git;
        use crate::session::test_support::EnvGuard;

        const ID: &str = "agent-of-empires.cron";
        const SOURCE: &str = "gh:agent-of-empires/plugin-cron@main";
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        let repo = source.path().join("agent-of-empires/plugin-cron.git");
        std::fs::create_dir_all(&repo).unwrap();
        let _paths = EnvGuard::unset(&[
            "AOE_FEATURED_INDEX_PATH",
            "AOE_UPDATE_API_BASE",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_TEMPLATE_DIR",
        ]);
        let clone_base = format!("file://{}", source.path().display());
        let _git = EnvGuard::set(&[
            ("AOE_GITHUB_CLONE_BASE", clone_base.as_str()),
            ("AOE_UPDATE_API_BASE", "http://127.0.0.1:0"),
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ]);
        run_git(&repo, &["init", "--initial-branch=main"]);
        let candidate = |version: &str| {
            std::fs::write(
                repo.join("aoe-plugin.toml"),
                format!(
                    "id = \"{ID}\"\nname = \"Publication\"\nversion = \"{version}\"\napi_version = 2\n"
                ),
            )
            .unwrap();
            std::fs::write(repo.join("payload"), version).unwrap();
            run_git(&repo, &["add", "."]);
            run_git(&repo, &["commit", "-qm", version]);
        };
        let cache = super::super::featured_remote::test_support::Cache::new();
        let list = |serial: u64, version: &str, change: Option<PublicationIndexChange>| {
            let withdrawn = matches!(change, Some(PublicationIndexChange::Withdrawal));
            let mut versions = if withdrawn {
                serde_json::json!({})
            } else {
                serde_json::json!({(version): super::super::integrity::tree_hash(&repo).unwrap()})
            };
            if matches!(change, Some(PublicationIndexChange::SignedRevision)) {
                // A new signed revision keeps this candidate exactly pinned and only
                // adds a future release, so withdrawal-only checks still accept it.
                versions["99.0.2"] = serde_json::json!(format!("sha256:{}", "a".repeat(64)));
            }
            cache.store(
                serial,
                serde_json::json!({(ID): {
                    "source": "gh:agent-of-empires/plugin-cron",
                    "versions": versions,
                    "revoked": if withdrawn { vec![version] } else { vec![] },
                }}),
            );
        };
        candidate("99.0.0");
        list(1, "99.0.0", None);
        let operation = begin_operation().unwrap();
        if update {
            let installed = prepare_install(SOURCE, false, Some(operation.clone()))
                .await
                .unwrap();
            apply_prepared_install(&installed, &NodeEnv::new(), &OperationLog::Inherit).unwrap();
            installed.fetched.cleanup().await.unwrap();
            candidate("99.0.1");
            list(2, "99.0.1", None);
        }
        update_config(|config| {
            let entry = config.plugins.entry(ID.into()).or_default();
            entry.enabled = false;
            entry
                .settings
                .insert("retained".into(), "prior setting".into());
            entry.dismissed_update = Some("prior dismissal".into());
        })
        .unwrap();
        let final_dir = super::super::plugins_dir().unwrap().join(ID);
        let prior_tree = update.then(|| super::super::integrity::tree_hash(&final_dir).unwrap());
        let config_path = crate::session::config::config_path().unwrap();
        let mut config_text = std::fs::read_to_string(&config_path).unwrap();
        config_text.push_str("\n# Keep this comment when publication is refused.\n");
        std::fs::write(&config_path, config_text).unwrap();
        let prior_config = std::fs::read(&config_path).unwrap();
        let lock_path = crate::session::get_app_dir().unwrap().join("plugins.lock");
        let prior_lock = std::fs::read(&lock_path).ok();
        let install = if update {
            None
        } else {
            Some(
                prepare_install(SOURCE, false, Some(operation.clone()))
                    .await
                    .unwrap(),
            )
        };
        let prepared_update = if update {
            Some(
                prepare_update(ID, false, false, Some(operation.clone()))
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        let config_lock = crate::session::acquire_storage_flock(
            &crate::session::get_app_dir().unwrap(),
            crate::session::config::CONFIG_LOCK_FILENAME,
        )
        .unwrap();
        let mut publication = fetch::test_gate::install(&final_dir, "publication-config");
        let install = install.map(Arc::new);
        let prepared_update = prepared_update.map(Arc::new);
        let publication_install = install.clone();
        let publication_update = prepared_update.clone();
        let task = tokio::task::spawn_blocking(move || {
            let _operation = operation;
            if let Some(prepared) = publication_update {
                let result = apply_prepared(
                    &prepared,
                    prepared.prior_grant.clone(),
                    &NodeEnv::new(),
                    &OperationLog::Inherit,
                );
                Arc::try_unwrap(prepared)
                    .ok()
                    .unwrap()
                    .fetched
                    .close()
                    .unwrap();
                result
            } else {
                let prepared = publication_install.unwrap();
                let result =
                    apply_prepared_install(&prepared, &NodeEnv::new(), &OperationLog::Inherit);
                Arc::try_unwrap(prepared)
                    .ok()
                    .unwrap()
                    .fetched
                    .close()
                    .unwrap();
                result
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut publication.entered)
            .await
            .expect("publication must reach its final config save before the signed entry changes")
            .unwrap();
        // The metadata call has begun, but cannot take the config flock we still hold.
        // On the old path its final eligibility read has already happened at this checkpoint.
        publication.release();
        let version = if update { "99.0.1" } else { "99.0.0" };
        list(3, version, Some(change));
        assert_eq!(super::super::featured_remote::cached_serial(), Some(3));
        let featured = FeaturedIndex::load().unwrap();
        match change {
            PublicationIndexChange::Withdrawal => assert!(featured.is_revoked(ID, version)),
            PublicationIndexChange::SignedRevision => {
                let fetched = if let Some(prepared) = &prepared_update {
                    &prepared.fetched
                } else {
                    &install.as_ref().unwrap().fetched
                };
                assert_eq!(
                    featured_gate(&featured, fetched).unwrap(),
                    FeaturedGate::Verified
                );
                assert!(!featured.is_revoked(ID, version));
                assert!(featured.get(ID).unwrap().revoked.is_empty());
            }
        }
        // Let the publisher own and clean up its candidate after taking the config lock.
        drop(install);
        drop(prepared_update);
        drop(config_lock);
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("publication must settle once the config lock is released")
            .unwrap()
            .unwrap_err();
        let expected = match change {
            PublicationIndexChange::Withdrawal => "withdrawn",
            PublicationIndexChange::SignedRevision => "featured entry changed",
        };
        assert!(error.to_string().contains(expected), "{error:#}");
        assert_eq!(std::fs::read(&config_path).unwrap(), prior_config);
        assert_eq!(std::fs::read(&lock_path).ok(), prior_lock);
        if let Some(prior_tree) = prior_tree {
            assert_eq!(
                super::super::integrity::tree_hash(&final_dir).unwrap(),
                prior_tree
            );
            assert_eq!(
                std::fs::read_to_string(final_dir.join("payload")).unwrap(),
                "99.0.0"
            );
        } else {
            assert!(
                !final_dir.exists(),
                "a refused install must leave no candidate"
            );
            assert!(Lockfile::load().unwrap().get(ID).is_none());
            let config = Config::load().unwrap();
            assert!(config.plugins[ID].source.is_none());
            assert!(config.plugins[ID].grant.is_none());
        }
        assert!(!final_dir.with_file_name(format!("{ID}.bak")).exists());
    }

    #[test]
    fn reject_incompatible_host_blocks_out_of_range_and_allows_in_range() {
        let in_range = manifest_with_aoe_version(Some(">=1.0.0, <2.0.0"));
        assert!(reject_incompatible_host(&in_range).is_ok());

        let out = manifest_with_aoe_version(Some(">=2.0.0"));
        let err = reject_incompatible_host(&out).unwrap_err().to_string();
        assert!(err.contains("acme.thing"), "{err}");
        assert!(err.contains("plugin requires aoe"), "{err}");

        assert!(reject_incompatible_host(&manifest_with_aoe_version(None)).is_ok());
    }

    #[test]
    fn install_consent_required_for_caps_build_ui_or_agent_integrations() {
        assert!(!install_needs_consent(&[], &[], &[], &[]));
        assert!(install_needs_consent(&["net".to_string()], &[], &[], &[]));
        assert!(install_needs_consent(
            &[],
            &[],
            &[ui(UiSlot::StatusBar, "s")],
            &[],
        ));
        assert!(install_needs_consent(
            &[],
            &[],
            &[],
            &[AgentIntegrationContribution {
                tool: "agent".into(),
                provider_versions: Vec::new(),
                command: Some("agent --flag".into()),
                replies: false,
                ..Default::default()
            }],
        ));
    }

    #[test]
    fn disclosure_integrations_escapes_commands_for_display_but_keeps_manifest_raw() {
        let raw = AgentIntegrationContribution {
            tool: "session-helper".into(),
            provider_versions: Vec::new(),
            command: Some("x\u{202e}tail".into()),
            replies: false,
            ..Default::default()
        };
        let disclosed = disclosure_integrations("acme.x", std::slice::from_ref(&raw));
        // The consent that the CLI/TUI/web serialize carries the escaped form.
        assert_eq!(disclosed[0].command.as_deref(), Some("x\\u{202e}tail"));
        // The manifest / launch command stays raw.
        assert_eq!(raw.command.as_deref(), Some("x\u{202e}tail"));
    }

    #[test]
    fn disclosure_keeps_only_the_sandbox_mounts_a_launch_applies() {
        use aoe_plugin_api::agent_integration::{AgentLaunchDeclaration, AgentSandboxMount};
        let mount = AgentSandboxMount {
            host_dir: ".claude".into(),
            container_dir: ".claude".into(),
            config_dir_env_var: None,
            copy_files: vec![],
            copy_dirs: vec![],
            preserve_files: vec![],
            native_state: vec![],
            host_process_markers: vec![],
            follow_imports_in: vec![],
            retains_native_resume: false,
            home_seed_files: vec![],
        };
        let launch = AgentIntegrationContribution {
            tool: "claude".into(),
            command: Some("claude-next".into()),
            launch: Some(AgentLaunchDeclaration::default()),
            sandbox_mounts: vec![mount],
            ..Default::default()
        };
        let mounts = |id: &str, entry: &AgentIntegrationContribution| {
            disclosure_integrations(id, std::slice::from_ref(entry))[0]
                .sandbox_mounts
                .len()
        };
        assert_eq!(mounts("aoe.claude", &launch), 1);
        assert_eq!(mounts("acme.claude", &launch), 0);
    }

    fn acp_integration() -> AgentIntegrationContribution {
        use aoe_plugin_api::agent_integration::{
            AcpAdapter, AcpCompat, AcpEnv, AcpFailurePolicy, AcpProfile, AcpProxy,
        };
        AgentIntegrationContribution {
            tool: "helper".into(),
            provider_versions: vec![">=1".into()],
            acp: Some(AcpDeclaration {
                structured_fork: None,
                id: "helper-acp".into(),
                aliases: Vec::new(),
                display_name: "Helper".into(),
                proxy: AcpProxy {
                    command: "bin/proxy".into(),
                    protocol_version: 2,
                    primitive_schema_version: 4,
                },
                adapter: Some(AcpAdapter {
                    upstream_package: "@acme/helper-acp".into(),
                    upstream_pin: "2.1.0".into(),
                    package_dir: "adapter".into(),
                    binary: None,
                    agent_cli: None,
                }),
                adapter_args: Vec::new(),
                env: AcpEnv {
                    allowlist: vec!["HELPER_KEY".into()],
                    ..AcpEnv::default()
                },
                compat: Some(AcpCompat {
                    expected_agent_name: Some("@acme/helper-acp".into()),
                    min_version: Some("2.0.0".into()),
                    capability_min_versions: Default::default(),
                }),
                profile: AcpProfile::default(),
                failure_policy: AcpFailurePolicy::Refuse,
                transcript_shared_with_cli: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    #[serial]
    fn terminal_takeover_requires_reapproval_after_host_upgrade() {
        const ID: &str = "aoe.antigravity-fallback";
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let source = include_str!("../../assets/agents/antigravity.toml")
            .replace("command = \"agy\"", "command = \"agy-next\"");
        let hash = PluginManifest::hash_bytes(source.as_bytes());
        let dir = super::super::plugins_dir().unwrap().join(ID);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), &source).unwrap();

        let mut launch_only = PluginManifest::from_toml_str(&source).unwrap();
        launch_only.agent_integrations[0].sandbox_mounts.clear();
        let launch_policy =
            super::super::agent_integration::TakeoverPolicy::for_manifest(&launch_only)
                .digest()
                .unwrap();
        let selected = || {
            super::super::agent_integration::declared_agent(
                super::super::registry(),
                "antigravity",
                std::iter::empty(),
            )
        };
        for takeover_policy in [None, Some(launch_policy.clone())] {
            persist_install(
                "local",
                ID,
                CapabilityGrant {
                    manifest_hash: hash.clone(),
                    capabilities: vec![],
                    env_policy: None,
                    run_files: Default::default(),
                    takeover_policy,
                    adapter_digests: BTreeMap::new(),
                    granted_at: crate::time::Timestamp::now(),
                },
                true,
                || Ok(()),
            )
            .unwrap();
            super::super::reload_registry();
            assert!(super::super::registry().get(ID).unwrap().needs_reapproval());
            assert!(selected().is_none());
            assert_eq!(
                crate::agents::get_agent("antigravity").unwrap().binary,
                "agy"
            );
        }
        let consent = reapprove_consent(ID).unwrap();
        assert!(!consent.agent_integrations[0].sandbox_mounts.is_empty());
        let stale = fingerprint(&hash, None, &consent.validation, None, Some(&launch_policy));
        assert!(approve_installed(ID, &stale, &consent.adapter_digests).is_err());
        approve_installed(ID, &consent.fingerprint, &consent.adapter_digests).unwrap();
        super::super::reload_registry();
        assert_eq!(
            selected().unwrap().contribution().command.as_deref(),
            Some("agy-next")
        );
    }

    #[test]
    #[serial]
    fn acp_only_takeover_requires_reapproval_after_host_upgrade() {
        const ID: &str = "aoe.antigravity-acp";
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let source = r#"
id = "aoe.antigravity-acp"
name = "Antigravity ACP test"
version = "1.0.0"
api_version = 37
capabilities = ["acp.agent.provide"]
[[agent_integrations]]
tool = "antigravity"
[agent_integrations.acp]
id = "antigravity"
display_name = "Antigravity ACP test"
failure_policy = "refuse"
[agent_integrations.acp.proxy]
command = "bin/proxy"
protocol_version = 2
primitive_schema_version = 3
"#;
        let dir = super::super::plugins_dir().unwrap().join(ID);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/proxy"), "").unwrap();
        std::fs::write(dir.join("aoe-plugin.toml"), source).unwrap();
        persist_install(
            "local",
            ID,
            CapabilityGrant {
                manifest_hash: PluginManifest::hash_bytes(source.as_bytes()),
                capabilities: vec!["acp.agent.provide".into()],
                env_policy: None,
                run_files: super::super::run_files::read(
                    &dir,
                    &PluginManifest::from_toml_str(source).unwrap(),
                )
                .unwrap(),
                takeover_policy: None,
                adapter_digests: BTreeMap::new(),
                granted_at: crate::time::Timestamp::now(),
            },
            true,
            || Ok(()),
        )
        .unwrap();
        let available = || {
            crate::acp::AgentRegistry::with_snapshot(&super::super::registry())
                .get("antigravity")
                .is_some()
        };
        super::super::reload_registry();
        assert!(!available());
        // Not an edit, so it does not refuse the bundled agent's sessions.
        assert_eq!(super::super::registry().edited().count(), 0);
        let consent = reapprove_consent(ID).unwrap();
        approve_installed(ID, &consent.fingerprint, &consent.adapter_digests).unwrap();
        assert!(available());
    }

    #[test]
    fn grant_is_bound_to_the_inherited_env_of_a_takeover() {
        use super::super::agent_integration::{inherited_env_digest, inherited_env_policy};
        let mut inheriting = acp_integration();
        inheriting.tool = "claude".into();
        let acp = inheriting.acp.as_mut().unwrap();
        acp.id = "claude".into();
        acp.env = AcpEnv::default();
        let mut manifest = PluginManifest::from_toml_str(
            "id = \"aoe.claude\"\nname = \"C\"\nversion = \"1.0.0\"\napi_version = 28\n",
        )
        .unwrap();
        manifest.agent_integrations = vec![inheriting];
        let grant = |env_policy| CapabilityGrant {
            manifest_hash: "sha256:abc".into(),
            capabilities: vec![],
            env_policy,
            run_files: Default::default(),
            takeover_policy: None,
            adapter_digests: BTreeMap::new(),
            granted_at: crate::time::Timestamp::now(),
        };
        let covers = |g: &CapabilityGrant, m: &PluginManifest| {
            super::super::registry::grant_covers(g, m, "sha256:abc", Path::new("."))
        };

        let policy = inherited_env_policy("aoe.claude", &manifest.agent_integrations);
        assert!(policy.is_some());
        assert!(covers(&grant(policy), &manifest));

        // Same manifest bytes, but the grant was approved under a narrower bundled env.
        let mut narrower = crate::acp::AgentRegistry::builtin_env_for("claude").unwrap();
        narrower.allowlist.pop();
        let stale = inherited_env_digest(vec![("claude".into(), narrower)]);
        assert!(!covers(&grant(stale), &manifest));
        assert!(!covers(&grant(None), &manifest));

        // No inheriting takeover: no policy, and a grant without one still covers.
        manifest.agent_integrations = vec![acp_integration()];
        assert_eq!(
            inherited_env_policy("aoe.claude", &manifest.agent_integrations),
            None
        );
        assert!(covers(&grant(None), &manifest));
        assert!(!covers(&grant(Some("sha256:x".into())), &manifest));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn confirmation_is_bound_to_the_previewed_env_policy() {
        assert_ne!(
            fingerprint("t", None, "dev", None, None),
            fingerprint("t", None, "dev", Some("sha256:a"), None)
        );

        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        let input = source.path().to_str().unwrap().to_owned();
        let manifest = |version: &str| {
            format!(
                "id = \"acme.bound\"\nname = \"Bound\"\nversion = \"{version}\"\napi_version = 2\n"
            )
        };
        std::fs::write(source.path().join("aoe-plugin.toml"), manifest("1.0.0")).unwrap();
        let consent = preview_install(&input, false).await.unwrap();
        let stale = format!("{}sha256:stale", consent.fingerprint);
        let error = apply_install(&input, &stale, false, OperationLog::Inherit)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("changed since it was shown"));
        apply_install(&input, &consent.fingerprint, false, OperationLog::Inherit)
            .await
            .unwrap();

        std::fs::write(source.path().join("aoe-plugin.toml"), manifest("2.0.0")).unwrap();
        let fingerprint = match preview_update("acme.bound", true).await.unwrap() {
            UpdatePreview::SafeUpdate { fingerprint, .. } => fingerprint,
            UpdatePreview::ConsentRequired { consent, .. } => consent.fingerprint,
            UpdatePreview::NoUpdate { .. } => panic!("fixture must update"),
        };
        let stale = format!("{fingerprint}sha256:stale");
        let error = apply_update("acme.bound", Some(stale), true, OperationLog::Inherit)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("changed since it was shown"));
    }

    #[test]
    fn disclosure_integrations_escapes_the_acp_declaration_for_display() {
        let mut raw = acp_integration();
        let acp = raw.acp.as_mut().unwrap();
        acp.proxy.command = "bin/x\u{202e}proxy".into();
        acp.display_name = "H\u{1b}elper".into();
        acp.env.allowlist.push("K\u{202e}".into());
        acp.adapter.as_mut().unwrap().upstream_pin = "2\u{1b}".into();
        let disclosed = disclosure_integrations("acme.x", std::slice::from_ref(&raw));
        let shown = disclosed[0].acp.as_ref().unwrap();
        assert_eq!(shown.proxy.command, "bin/x\\u{202e}proxy");
        assert_eq!(shown.display_name, "H\\u{1b}elper");
        assert_eq!(shown.env.allowlist[1], "K\\u{202e}");
        assert_eq!(shown.adapter.as_ref().unwrap().upstream_pin, "2\\u{1b}");
        assert_eq!(
            raw.acp.as_ref().unwrap().proxy.command,
            "bin/x\u{202e}proxy"
        );
    }

    /// The whole-struct comparison re-prompts for any change of the `acp` part, and for
    /// nothing else.
    #[test]
    fn acp_declaration_changes_require_consent() {
        let base = acp_integration();
        let previous = std::slice::from_ref(&base);
        let cases: [(&str, fn(&mut AgentIntegrationContribution), bool); 8] = [
            ("unchanged", |_| {}, false),
            (
                "adapter lock",
                |i| {
                    i.acp
                        .as_mut()
                        .unwrap()
                        .adapter
                        .as_mut()
                        .unwrap()
                        .upstream_pin = "2.2.0".into()
                },
                true,
            ),
            (
                "proxy command",
                |i| i.acp.as_mut().unwrap().proxy.command = "bin/other".into(),
                true,
            ),
            (
                "env allowlist",
                |i| {
                    i.acp
                        .as_mut()
                        .unwrap()
                        .env
                        .allowlist
                        .push("OTHER_KEY".into())
                },
                true,
            ),
            (
                "compat",
                |i| {
                    i.acp.as_mut().unwrap().compat.as_mut().unwrap().min_version =
                        Some("1.0.0".into())
                },
                true,
            ),
            (
                "provider versions",
                |i| i.provider_versions = vec![">=2".into()],
                true,
            ),
            (
                "failure policy",
                |i| {
                    i.acp.as_mut().unwrap().failure_policy =
                        aoe_plugin_api::agent_integration::AcpFailurePolicy::NeutralBoot
                },
                true,
            ),
            ("acp dropped", |i| i.acp = None, true),
        ];
        for (name, change, expected) in cases {
            let mut next = base.clone();
            change(&mut next);
            assert_eq!(
                agent_integrations_changed(Some(previous), &[next]),
                expected,
                "{name}"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn removing_a_takeover_is_a_safe_update() {
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let path = tempfile::tempdir().unwrap();
        let manifest_path = path.path().join("aoe-plugin.toml");
        let source = include_str!("../../assets/agents/antigravity.toml");
        std::fs::write(&manifest_path, source).unwrap();
        install(path.path().to_str().unwrap(), true, true)
            .await
            .unwrap();
        let (header, _) = source.split_once("[[agent_integrations]]").unwrap();
        std::fs::write(&manifest_path, header.replace("1.0.0", "1.1.0")).unwrap();

        assert!(matches!(
            preview_update("aoe.antigravity-fallback", true)
                .await
                .unwrap(),
            UpdatePreview::SafeUpdate { .. }
        ));
        apply_update(
            "aoe.antigravity-fallback",
            None,
            true,
            OperationLog::Inherit,
        )
        .await
        .unwrap();
        assert_eq!(
            crate::agents::get_agent("antigravity").unwrap().binary,
            "agy"
        );
    }

    #[test]
    fn agent_declaration_changes_require_consent_but_removal_does_not() {
        use aoe_plugin_api::agent_integration::{
            AgentDetectionDeclaration, AgentDetectionMode, AgentKeyDeclaration,
            AgentLaunchDeclaration, AgentReplyDeclaration,
        };
        let base = AgentIntegrationContribution {
            tool: "helper".into(),
            command: Some("helper".into()),
            ..Default::default()
        };
        let previous = std::slice::from_ref(&base);
        assert!(!agent_integrations_changed(Some(previous), previous));
        assert!(!agent_integrations_changed(Some(previous), &[]));
        assert!(agent_integrations_changed(None, previous));
        let mut changed = base.clone();
        changed.command = None;
        assert!(agent_integrations_changed(Some(previous), &[changed]));
        let mut changed = base.clone();
        changed.launch = Some(AgentLaunchDeclaration {
            container_env: [("AGENT_HOME".into(), "/state".into())]
                .into_iter()
                .collect(),
            ..Default::default()
        });
        assert!(agent_integrations_changed(Some(previous), &[changed]));
        let mut changed = base.clone();
        changed.detection = Some(AgentDetectionDeclaration {
            mode: AgentDetectionMode::NativeOnly,
            pane: None,
        });
        assert!(agent_integrations_changed(Some(previous), &[changed]));
        let mut changed = base.clone();
        changed.reply_fallback = Some(AgentReplyDeclaration {
            allow: vec![AgentKeyDeclaration::Literal { value: "y".into() }],
            deny: vec![AgentKeyDeclaration::Literal { value: "n".into() }],
            allow_always: None,
        });
        assert!(agent_integrations_changed(Some(previous), &[changed]));
        let mut changed = base.clone();
        changed.replies = true;
        assert!(agent_integrations_changed(Some(previous), &[changed]));
    }

    /// Outside the daemon an uninstall records the obligation and leaves the store
    /// alone, even one it could not open; the daemon clears the rows.
    #[test]
    #[serial]
    fn uninstall_outside_the_daemon_writes_only_the_cleanup_marker() {
        let _home = isolate_app_dir();
        let db = crate::session::get_app_dir()
            .unwrap()
            .join(super::super::host_api::EVENTS_DB);
        let host = super::super::host_api::HostApiState::open(&db, "default", 100).unwrap();
        host.with_suggestions_db(|conn, _| {
            conn.execute(
                "INSERT INTO suggestion_providers (profile, provider_id, updated_at) VALUES ('p', 'acme.thing', 0)",
                [],
            )
            .unwrap();
        });
        update_config(|config| {
            config.plugins.insert(
                "acme.thing".to_string(),
                PluginConfig {
                    source: Some("gh:acme/thing".to_string()),
                    ..PluginConfig::default()
                },
            );
        })
        .unwrap();
        let dir = super::super::plugins_dir().unwrap().join("acme.thing");
        std::fs::create_dir_all(&dir).unwrap();

        uninstall("acme.thing").unwrap();

        assert!(!dir.exists());
        assert!(
            suggestions_cleanup_owed("acme.thing"),
            "the daemon owes the clear"
        );
        let rows: i64 = host.with_suggestions_db(|conn, _| {
            conn.query_row("SELECT COUNT(*) FROM suggestion_providers", [], |r| {
                r.get(0)
            })
            .unwrap()
        });
        assert_eq!(rows, 1, "the store is the daemon's to write");
        // A same-ID reinstall meets the pending obligation.
        assert_eq!(
            persist_suggestions_cleanup("acme.thing", false).unwrap(),
            Cleanup::Pending
        );
        // A store this process cannot read does not block an uninstall.
        std::fs::write(&db, b"not a sqlite database, long enough to be read as one").unwrap();
        update_config(|config| {
            config.plugins.insert(
                "acme.other".to_string(),
                PluginConfig {
                    source: Some("gh:acme/other".to_string()),
                    ..PluginConfig::default()
                },
            );
        })
        .unwrap();
        uninstall("acme.other").unwrap();
        assert!(suggestions_cleanup_owed("acme.other"));
    }

    /// The obligation is written before the update commits, so a marker that
    /// cannot be written refuses the update instead of losing the cleanup.
    #[test]
    #[serial]
    fn an_obligation_that_cannot_be_persisted_stops_the_update() {
        let _home = isolate_app_dir();
        let marker = cleanup_marker("acme.thing").unwrap();
        // A file where the marker directory belongs.
        std::fs::write(marker.parent().unwrap(), b"in the way").unwrap();
        assert!(persist_suggestions_cleanup("acme.thing", true).is_err());
        assert_eq!(
            persist_suggestions_cleanup("acme.thing", false).unwrap(),
            Cleanup::None,
            "an unchanged spec owes nothing"
        );
    }

    /// Uninstall removes only a configured external plugin's directory: a
    /// malformed id or a bare plugins subdirectory is refused untouched, and a
    /// configured plugin whose directory is gone still has its config removed.
    #[test]
    #[serial]
    fn uninstall_only_removes_installed_external_plugins() {
        let _home = isolate_app_dir();
        let plugins = super::super::plugins_dir().unwrap();
        let jobs = plugins.join("jobs");
        let keep = plugins.join("keepdir");
        for dir in [&jobs, &keep] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("keep.log"), b"keep").unwrap();
        }

        for (id, needle) in [
            ("jobs/../keepdir", "invalid plugin id"),
            ("jobs", "not an installed external plugin"),
        ] {
            let err = uninstall(id).unwrap_err().to_string();
            assert!(err.contains(needle), "{id}: {err}");
        }
        for dir in [&jobs, &keep] {
            assert!(
                dir.join("keep.log").exists(),
                "{} was removed",
                dir.display()
            );
        }

        update_config(|config| {
            config.plugins.insert(
                "acme.thing".to_string(),
                PluginConfig {
                    source: Some("gh:acme/thing".to_string()),
                    ..PluginConfig::default()
                },
            );
        })
        .unwrap();
        uninstall("acme.thing").unwrap();
        assert!(!Config::load().unwrap().plugins.contains_key("acme.thing"));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn source_preparation_keeps_runtime_and_exclusion_through_cancellation() {
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        let input = source.path().to_str().unwrap().to_owned();
        std::fs::write(
            source.path().join("aoe-plugin.toml"),
            "id = \"acme.preparation\"\nname = \"Preparation\"\nversion = \"1.0.0\"\napi_version = 2\n",
        )
        .unwrap();
        let consent = preview_install(&input, false).await.unwrap();
        let mut gate = fetch::test_gate::install(
            &source
                .path()
                .join("aoe-plugin.toml")
                .canonicalize()
                .unwrap(),
            "copy",
        );
        let mut preparation =
            fetch::test_gate::install(&super::super::plugins_dir().unwrap(), "staging-ready");
        let operation = tokio::spawn(async move {
            apply_install(&input, &consent.fingerprint, false, OperationLog::Inherit).await
        });
        preparation.wait_for_preparation().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut gate.entered)
            .await
            .unwrap()
            .unwrap();
        operation.abort();
        assert!(operation.await.unwrap_err().is_cancelled());
        assert!(begin_operation().is_err());
        gate.release();
        let _operation = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(operation) = begin_operation() {
                    break operation;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!Config::load()
            .unwrap()
            .plugins
            .contains_key("acme.preparation"));
        assert!(!super::super::plugins_dir()
            .unwrap()
            .join("acme.preparation")
            .exists());
    }

    #[tokio::test]
    #[serial]
    async fn previews_reject_concurrent_plugin_operations() {
        let _home = isolate_app_dir();
        let _operation = begin_operation().unwrap();
        let install = preview_install("/missing", false).await.unwrap_err();
        let update = preview_update("missing.plugin", false).await.unwrap_err();
        for error in [install, update] {
            assert!(error
                .to_string()
                .contains("another plugin operation is running"));
        }
        // The holder can be another process whose operation ended in recovery.
        let marker = crate::session::get_app_dir().unwrap().join(RECOVERY_MARKER);
        std::fs::write(marker, "unproven").unwrap();
        assert!(is_fenced(
            &preview_install("/missing", false).await.unwrap_err()
        ));
    }

    #[tokio::test]
    #[serial]
    async fn budget_timeout_settles_descendant_before_rollback_and_lease_release() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;
        static EXPIRED: AtomicBool = AtomicBool::new(false);
        EXPIRED.store(false, Ordering::SeqCst);
        struct ExpireOnDrop;
        impl Drop for ExpireOnDrop {
            fn drop(&mut self) {
                EXPIRED.store(true, Ordering::SeqCst);
            }
        }
        let _expire = ExpireOnDrop;
        let _reload = super::super::ReloadRegistryOnDrop;
        let _home = isolate_app_dir();
        let source = tempfile::tempdir().unwrap();
        let effects = tempfile::tempdir().unwrap();
        let manifest = source.path().join("aoe-plugin.toml");
        let base = "id = \"acme.budget\"\nname = \"Budget\"\nversion = \"1.0.0\"\napi_version = 2\ncapabilities = [\"runtime.worker\"]\n[runtime]\nkind = \"command\"\ncommand = [\"sh\"]\nsystem = true\n";
        std::fs::write(&manifest, base).unwrap();
        std::fs::write(source.path().join("original"), b"previous bytes").unwrap();
        install(source.path().to_str().unwrap(), true, false)
            .await
            .unwrap();
        let final_dir = super::super::plugins_dir().unwrap().join("acme.budget");
        let config_path = crate::session::get_app_dir().unwrap().join("config.toml");
        let before_config = std::fs::read(&config_path).unwrap();
        let lock_path = crate::session::get_app_dir().unwrap().join("plugins.lock");
        let before_lock = std::fs::read(&lock_path).unwrap();
        let before_hash = super::super::integrity::tree_hash(&final_dir).unwrap();
        let pid_file = effects.path().join("descendant-pid");
        let ready = effects.path().join("descendant-ready");
        let writer = r#"import os, pathlib, signal, sys, time
if os.fork() == 0:
    os.setpgid(0, 0)
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    pathlib.Path(sys.argv[1]).write_text(str(os.getpid()))
    with open(sys.argv[3], "ab", buffering=0) as output:
        output.write(b"writer")
        pathlib.Path(sys.argv[2]).touch()
        while True:
            output.write(b"writer")
            time.sleep(0.01)
else:
    os.wait()
"#;
        let command = serde_json::to_string(&[
            "python3",
            "-c",
            writer,
            pid_file.to_str().unwrap(),
            ready.to_str().unwrap(),
            final_dir.join("writer-output").to_str().unwrap(),
        ])
        .unwrap();
        std::fs::write(
            &manifest,
            format!(
                "{}\n[[runtime.build]]\ncommand = {command}\n",
                base.replace("1.0.0", "2.0.0")
            ),
        )
        .unwrap();
        let operation = begin_operation().unwrap();
        let mut prepared = prepare_update("acme.budget", true, true, Some(operation.clone()))
            .await
            .unwrap();
        prepared.fetched.budget = super::super::execution::Budget::controlled_for_test(&EXPIRED);
        let mut rollback = fetch::test_gate::install(&final_dir, "rollback");
        let log_path = effects.path().join("operation.log");
        let log = OperationLog::file(&log_path).unwrap();
        let task = tokio::task::spawn_blocking(move || {
            let _operation = operation;
            let result = apply_prepared(
                &prepared,
                prepared.prior_grant.clone(),
                &NodeEnv::new(),
                &log,
            );
            prepared.fetched.close().unwrap();
            result
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !ready.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!(
                "writer readiness: {error}; build finished={}; log={}",
                task.is_finished(),
                std::fs::read_to_string(&log_path).unwrap_or_default()
            )
        });
        let pid: u32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
        let birth = crate::process::process_birth_identity(pid)
            .unwrap()
            .expect("live descendant");
        let process = crate::process::CapturedProcess::capture(pid, &birth)
            .unwrap()
            .expect("live descendant");
        struct Cleanup(Option<crate::process::CapturedProcessTree>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                _ = self.0.take().unwrap().settle(std::time::Duration::ZERO);
            }
        }
        let _cleanup = Cleanup(Some(
            crate::process::CapturedProcessTree::capture(pid).unwrap(),
        ));
        assert!(begin_operation().is_err());
        // Trigger deadline only after the controlled descendant has begun writing.
        EXPIRED.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(10), &mut rollback.entered)
            .await
            .unwrap()
            .unwrap();
        assert!(
            process.exited().unwrap(),
            "physical exit must precede rollback"
        );
        assert!(
            final_dir.join("writer-output").exists(),
            "rollback is still gated"
        );
        assert!(
            begin_operation().is_err(),
            "exclusion must span restoration"
        );
        rollback.release();
        let error = task.await.unwrap().unwrap_err();
        assert!(
            error
                .downcast_ref::<super::super::execution::Exhausted>()
                .is_some(),
            "{error:#}"
        );
        assert_eq!(
            super::super::integrity::tree_hash(&final_dir).unwrap(),
            before_hash
        );
        assert_eq!(
            std::fs::read(final_dir.join("original")).unwrap(),
            b"previous bytes"
        );
        assert_eq!(std::fs::read(&config_path).unwrap(), before_config);
        assert_eq!(std::fs::read(&lock_path).unwrap(), before_lock);
        assert!(std::fs::read_to_string(&log_path)
            .unwrap()
            .contains("building acme.budget"));
        assert!(begin_operation().is_ok());
    }

    #[test]
    #[serial]
    fn recovery_diagnostics_redact_both_filtered_trace_and_marker() {
        for persist in [true, false] {
            let _home = isolate_app_dir();
            let root = crate::session::get_app_dir().unwrap();
            std::fs::create_dir_all(&root).unwrap();
            let marker = root.join(".plugin-recovery-required");
            if !persist {
                std::fs::create_dir(&marker).unwrap();
            }
            let logs = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .with_env_filter("off,plugin.install=error")
                .with_ansi(false)
                .with_writer(logs.reopen().unwrap())
                .finish();
            let result: Result<()> = Err(super::super::execution::RecoveryRequired(
                "command-pid=42 termination unproven".into(),
            )
            .into());
            let result = result.context(
                "build https://alice:private-password@example.test/?token=private-token ghp_privatebaretoken",
            );
            tracing::subscriber::with_default(subscriber, || log_recovery(&result));
            let trace = std::fs::read_to_string(logs.path()).unwrap();
            assert!(
                trace.contains("command-pid=42") && trace.contains("[REDACTED]"),
                "{trace}"
            );
            for secret in [
                "alice",
                "private-password",
                "private-token",
                "ghp_privatebaretoken",
            ] {
                assert!(!trace.contains(secret), "{trace}");
            }
            if persist {
                let saved = std::fs::read_to_string(&marker).unwrap();
                assert!(
                    saved.contains("command-pid=42") && saved.contains("[REDACTED]"),
                    "{saved}"
                );
                for secret in [
                    "alice",
                    "private-password",
                    "private-token",
                    "ghp_privatebaretoken",
                ] {
                    assert!(!saved.contains(secret), "{saved}");
                }
            }
            assert!(check_recovery_evidence().is_err());
        }
    }
}
