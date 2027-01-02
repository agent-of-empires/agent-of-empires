//! Private durable provenance for a pending sandboxed structured fork.
//!
//! A transcript-shaped file is never proof. Only a supported committed receipt, bound to
//! the current seed and the descriptors used to read its exact bytes, admits a retry.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, Metadata};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use aoe_plugin_api::agent_integration::TranscriptLayout;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::capture::store::{transcript_layout, transcript_name, DirId};
use super::conversation_carry::{
    complete_lines, fork_store, inspect_proven_through_helper, read_proven_through_helper,
};
use super::{AnchoredDir, Instance, Storage};

pub const REFUSAL_MESSAGE: &str = "The saved fork copy could not be verified. AoE has not changed your source conversation. Restore the original source folder and press Retry, or create a new fork.";

const MAX_RECEIPT: usize = 64 * 1024;
const MAX_TRANSCRIPT: usize = 2 * 1024 * 1024 * 1024;
const MAX_PROJECTS: usize = 4096;

#[derive(Debug, thiserror::Error)]
#[error("The saved fork copy could not be verified. AoE has not changed your source conversation. Restore the original source folder and press Retry, or create a new fork.")]
pub struct StagingRefused;

// Source and destination paths are relative to the transcript root, not the store.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    store_root: DirId,
    transcript_root: DirId,
    transcript_relative_path: PathBuf,
    snapshot_length: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Destination {
    store_root: DirId,
    transcript_root: DirId,
    transcript_relative_path: PathBuf,
    length: u64,
    sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    format: String,
    version: u64,
    profile: String,
    child_session_id: String,
    parent_acp_id: String,
    seed_sha256: String,
    source: Source,
    destination: Destination,
}

/// The final fork gate reopens authoritative metadata and the adapter-selectable bytes.
/// Clones retain cancellation and launch ownership; none cache a successful verification.
#[derive(Clone, Debug)]
pub struct ForkStagingCheck {
    profile: String,
    child_id: String,
    parent_id: String,
    source_store: PathBuf,
    target_store: PathBuf,
    native_agent: String,
    generation: u64,
    seed: String,
    receipt: Value,
    origin: Option<super::AcpOrigin>,
    cancellation: CancellationToken,
}

impl ForkStagingCheck {
    pub fn origin(&self) -> Option<&super::AcpOrigin> {
        self.origin.as_ref()
    }

    pub fn verify(&self) -> Result<()> {
        self.verify_inner().context(StagingRefused)
    }

    /// The launcher must still expose the store whose bytes the receipt proves.
    pub fn verify_store(&self, store: Option<&Path>) -> Result<()> {
        let verify = || -> Result<()> {
            let store = store.context("worker conversation store is unknown")?;
            let actual = AnchoredDir::open_reference(store)?;
            let expected = AnchoredDir::open_reference(&self.target_store)?;
            ensure!(
                DirId::from_anchor(&actual)?.same_directory(&DirId::from_anchor(&expected)?),
                "worker conversation store differs from staged destination"
            );
            self.verify_inner()
        };
        verify().context(StagingRefused)
    }

    pub(crate) fn verify_transcript_root(&self, root: &AnchoredDir) -> Result<()> {
        let verify = || -> Result<()> {
            let storage = Storage::open_unwatched(&self.profile)?;
            let row = authoritative(&storage, &self.child_id)?;
            self.fence(&row)?;
            ensure!(
                row.fork_staging_receipt.as_ref() == Some(&self.receipt),
                "fork receipt changed"
            );
            let receipt = decode(&self.receipt)?;
            verify_binding(&receipt, self)?;
            ensure!(
                receipt
                    .destination
                    .transcript_root
                    .same_directory(&DirId::from_anchor(root)?),
                "held transcript root differs from staged destination"
            );
            verify_source_now(&row, &self.source_store, &receipt)?;
            let target = AnchoredDir::open(&self.target_store)?;
            require_private_destination(
                &row,
                &self.source_store,
                &target,
                transcript_layout_from_receipt(&row)?,
                &self.parent_id,
            )?;
            let current = authoritative(&storage, &self.child_id)?;
            self.fence(&current)?;
            ensure!(
                current.fork_staging_receipt.as_ref() == Some(&self.receipt),
                "fork receipt changed during root verification"
            );
            root.require_current()?;
            Ok(())
        };
        verify().context(StagingRefused)
    }

    fn verify_inner(&self) -> Result<()> {
        let storage = Storage::open_unwatched(&self.profile)?;
        let row = authoritative(&storage, &self.child_id)?;
        self.fence(&row)?;
        ensure!(
            row.fork_staging_receipt.as_ref() == Some(&self.receipt),
            "fork receipt changed"
        );
        let receipt = decode(&self.receipt)?;
        verify_binding(&receipt, self)?;
        verify_source_now(&row, &self.source_store, &receipt)?;
        let target = AnchoredDir::open(&self.target_store)?;
        require_private_destination(
            &row,
            &self.source_store,
            &target,
            transcript_layout_from_receipt(&row)?,
            &self.parent_id,
        )?;
        verify_destination(&row, &self.native_agent, &receipt, &self.cancellation)?;
        // A metadata change during hashing must not be hidden by the initial read.
        let current = authoritative(&storage, &self.child_id)?;
        self.fence(&current)?;
        ensure!(
            current.fork_staging_receipt.as_ref() == Some(&self.receipt),
            "fork receipt changed during verification"
        );
        verify_source_now(&current, &self.source_store, &receipt)?;
        check_cancel(&self.cancellation)?;
        Ok(())
    }

    fn fence(&self, row: &Instance) -> Result<()> {
        check_cancel(&self.cancellation)?;
        ensure!(
            row.lifecycle_generation == self.generation,
            "fork launch generation changed"
        );
        ensure!(
            row.acp_origin == self.origin,
            "fork source attestation changed"
        );
        ensure!(
            seed(
                row,
                &self.profile,
                &self.child_id,
                &self.parent_id,
                &self.source_store,
                &self.target_store,
                &self.native_agent
            )? == self.seed,
            "fork seed changed"
        );
        Ok(())
    }
}

/// Prepare or reuse the parent's exact complete-line snapshot. All scanning, helper work
/// and hashing occur outside profile metadata locks. Publication is nonwaiting per child.
pub fn prepare(
    profile: &str,
    child_id: &str,
    parent_id: &str,
    source_store: &Path,
    native_agent: &str,
    expected_generation: Option<u64>,
    cancellation: &CancellationToken,
) -> Result<ForkStagingCheck> {
    prepare_inner(
        profile,
        child_id,
        parent_id,
        source_store,
        native_agent,
        expected_generation,
        cancellation,
    )
    .context(StagingRefused)
}

fn prepare_inner(
    profile: &str,
    child_id: &str,
    parent_id: &str,
    source_store: &Path,
    native_agent: &str,
    expected_generation: Option<u64>,
    cancellation: &CancellationToken,
) -> Result<ForkStagingCheck> {
    check_cancel(cancellation)?;
    let native_agent = crate::acp::agent_profiles::resolve(native_agent)
        .native_config_agent
        .unwrap_or(native_agent);
    super::validate_instance_id(child_id)?;
    let storage = Storage::open_unwatched(profile)?;
    let row = authoritative(&storage, child_id)?;
    ensure!(
        expected_generation.is_none_or(|generation| generation == row.lifecycle_generation),
        "fork launch generation changed"
    );
    let profile = row.effective_profile();
    let (native, target_path) = fork_store(&row).context("fork has no owned destination store")?;
    ensure!(native.name == native_agent, "fork native agent changed");
    let mut check = ForkStagingCheck {
        profile: profile.clone(),
        child_id: child_id.into(),
        parent_id: parent_id.into(),
        source_store: source_store.into(),
        target_store: target_path.clone(),
        native_agent: native_agent.into(),
        generation: row.lifecycle_generation,
        seed: seed(
            &row,
            &profile,
            child_id,
            parent_id,
            source_store,
            &target_path,
            native_agent,
        )?,
        receipt: Value::Null,
        origin: row.acp_origin.clone(),
        cancellation: cancellation.clone(),
    };
    let layout = transcript_layout(native_agent).context("fork agent has no transcript layout")?;
    let target = AnchoredDir::open(&target_path)?;
    require_private_destination(&row, source_store, &target, layout, parent_id)?;
    let old = &row.fork_staging_receipt;
    // Unknown or malformed values are neither downgraded nor erased, even with a live source.
    if let Some(raw) = old {
        let receipt = decode(raw)?;
        verify_binding(&receipt, &check)?;
        verify_source_now(&row, source_store, &receipt)?;
        if verify_destination(&row, native_agent, &receipt, cancellation).is_ok() {
            check.receipt = raw.clone();
            check.verify_inner()?;
            return Ok(check);
        }
        check_cancel(cancellation)?;
    }

    let mut staged = Staged::new(&target)?;
    let (source, (length, sha256)) = capture(
        &row,
        source_store,
        layout,
        parent_id,
        &mut staged.file,
        cancellation,
    )?;
    staged
        .file
        .sync_all()
        .context("syncing fork snapshot before publication")?;
    let root = match target.child_reference(Path::new(layout.directory)) {
        Ok(root) => root,
        Err(error) if missing(&error) => target.create_child(Path::new(layout.directory))?,
        Err(error) => return Err(error),
    };
    let destination = Destination {
        store_root: DirId::from_anchor(&target)?,
        transcript_root: DirId::from_anchor(&root)?,
        transcript_relative_path: source.transcript_relative_path.clone(),
        length,
        sha256,
    };
    let receipt = Receipt {
        format: "aoe.fork-staging".into(),
        version: 1,
        profile: check.profile.clone(),
        child_session_id: child_id.into(),
        parent_acp_id: parent_id.into(),
        seed_sha256: check.seed.clone(),
        source,
        destination,
    };
    let raw = serde_json::to_value(&receipt)?;
    decode(&raw)?;
    phase(Phase::Captured)?;
    check.fence(&authoritative(&storage, child_id)?)?;

    let profile_dir = super::get_profile_dir_path(&check.profile)?;
    let _publication = super::storage::try_acquire_storage_flock(
        &profile_dir,
        &format!(".fork-staging-{child_id}.lock"),
    )?
    .context("fork publication already in progress")?;
    phase(Phase::BeforeInvalidation)?;
    require_private_destination(&row, source_store, &target, layout, parent_id)?;
    storage.update_fork_staging_receipt(child_id, old.as_ref(), None, |row| check.fence(row))?;
    phase(Phase::Invalidated)?;
    check.fence(&authoritative(&storage, child_id)?)?;
    require_destination_roots(&target, &root, &receipt.destination)?;
    preserve_unproven(&root, layout, parent_id)?;
    phase(Phase::BackedUp)?;
    check.fence(&authoritative(&storage, child_id)?)?;
    let relative = &receipt.destination.transcript_relative_path;
    let parent = relative
        .parent()
        .context("snapshot has no project directory")?;
    let project = root.create_child(parent)?;
    // Both sides are retained descriptors. An unexpected concurrent writer wins a refusal,
    // never an overwrite, and the original copies have already been preserved.
    target.rename_child_exclusive(&staged.relative, &root, relative)?;
    staged.published = true;
    target.sync()?;
    project.sync()?;
    root.sync()?;
    phase(Phase::Published)?;
    verify_destination(&row, native_agent, &receipt, cancellation)?;
    phase(Phase::BeforeCommit)?;
    storage
        .update_fork_staging_receipt(child_id, None, Some(raw.clone()), |row| check.fence(row))?;
    phase(Phase::Committed)?;
    check.receipt = raw;
    check.verify_inner()?;
    Ok(check)
}

fn authoritative(storage: &Storage, child: &str) -> Result<Instance> {
    let mut rows = storage.load_instances_readonly()?;
    ensure!(
        rows.iter().filter(|row| row.id == child).count() == 1,
        "fork row is missing or ambiguous"
    );
    let index = rows
        .iter()
        .position(|row| row.id == child)
        .context("fork row missing")?;
    Ok(rows.swap_remove(index))
}

fn check_cancel(cancellation: &CancellationToken) -> Result<()> {
    ensure!(!cancellation.is_cancelled(), "fork staging cancelled");
    Ok(())
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut encoded, "{byte:02x}").expect("writing to a String cannot fail");
    }
    encoded
}

fn digest(bytes: &[u8]) -> String {
    hex_digest(&Sha256::digest(bytes))
}

// Freeze this projection for version 1. Nulls are explicit, object keys sorted recursively,
// arrays retain order. Runtime status/title and launch generation deliberately are absent.
fn canonical(value: Value) -> Value {
    match value {
        Value::Object(object) => {
            let sorted: BTreeMap<_, _> = object
                .into_iter()
                .map(|(key, value)| (key, canonical(value)))
                .collect();
            Value::Object(sorted.into_iter().collect())
        }
        Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
        value => value,
    }
}

fn directory_seed_v1(directory: &DirId) -> Value {
    let (path, dev, ino) = directory.fork_seed_parts();
    json!({"path": path, "dev": dev, "ino": ino})
}

fn origin_seed_v1(origin: &super::AcpOrigin) -> Value {
    let stores: Vec<_> = origin
        .other_stores
        .iter()
        .map(|store| {
            json!({
                "store": store.store,
                "transcript_root": store.transcript_root.as_ref().map(directory_seed_v1),
            })
        })
        .collect();
    json!({
        "session_id": origin.session_id, "adapter": origin.adapter, "store": origin.store,
        "transcript_root": origin.transcript_root.as_ref().map(directory_seed_v1),
        "other_stores": stores,
    })
}

fn seed(
    row: &Instance,
    profile: &str,
    child: &str,
    parent: &str,
    source: &Path,
    destination: &Path,
    agent: &str,
) -> Result<String> {
    ensure!(row.id == child, "fork ownership changed");
    ensure!(
        row.fork_pending.as_deref() == Some(parent)
            && row.fork_source_store.as_deref() == Some(source),
        "pending fork source changed"
    );
    let layout = transcript_layout(agent).context("fork layout unavailable")?;
    transcript_name(layout, parent)?;
    attested_source(row.acp_origin.as_ref(), parent, agent, source)?;
    ensure!(
        row.sandbox_info.as_ref().is_some_and(|info| info.enabled),
        "fork is no longer sandboxed"
    );
    // The independently checked attestation is not part of the frozen v1 seed projection.
    let projection = json!({
        "format": "aoe.fork-seed", "version": 1,
        "profile": profile, "child_session_id": child, "parent_acp_id": parent,
        "origin": row.acp_origin.as_ref().map(origin_seed_v1), "source_store": source,
        "native_agent": agent, "layout": {"directory": layout.directory, "suffix": layout.suffix},
        "destination_store": destination, "tool": row.tool, "agent_name": row.agent_name,
        "project_path": row.project_path, "source_profile": row.source_profile,
        "sandbox_store_generation": row.sandbox_store_generation,
    });
    Ok(digest(&serde_json::to_vec(&canonical(projection))?))
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn safe_relative(path: &Path) -> bool {
    path.components().count() == 2
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        && path.as_os_str() == path.components().collect::<PathBuf>().as_os_str()
}

fn decode(raw: &Value) -> Result<Receipt> {
    // Count through a writer: a malicious opaque value need not allocate another huge buffer.
    struct Limit(usize);
    impl Write for Limit {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .filter(|size| *size <= MAX_RECEIPT)
                .ok_or_else(|| std::io::Error::other("oversized fork receipt"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Limit(0), raw)?;
    for (side, field) in [
        ("source", "store_root"),
        ("source", "transcript_root"),
        ("destination", "store_root"),
        ("destination", "transcript_root"),
    ] {
        let identity = raw
            .get(side)
            .and_then(|side| side.get(field))
            .and_then(Value::as_object)
            .context("receipt root identity is malformed")?;
        ensure!(
            identity.len() == 3
                && identity
                    .keys()
                    .all(|key| matches!(key.as_str(), "path" | "dev" | "ino")),
            "receipt root identity has unsupported fields"
        );
    }
    let receipt: Receipt =
        serde_json::from_value(raw.clone()).context("unsupported or malformed fork receipt")?;
    ensure!(
        receipt.format == "aoe.fork-staging" && receipt.version == 1,
        "unsupported fork receipt version"
    );
    ensure!(
        valid_digest(&receipt.seed_sha256) && valid_digest(&receipt.destination.sha256),
        "invalid receipt digest"
    );
    ensure!(
        [&receipt.source.store_root, &receipt.source.transcript_root, &receipt.destination.store_root, &receipt.destination.transcript_root]
            .iter().all(|root| root.observed() && root.path().is_absolute()
                && !root.path().components().any(|part| matches!(part, Component::ParentDir | Component::CurDir))
                && root.path().as_os_str() == root.path().components().collect::<PathBuf>().as_os_str()),
        "receipt has no observed root identity"
    );
    ensure!(
        safe_relative(&receipt.source.transcript_relative_path)
            && safe_relative(&receipt.destination.transcript_relative_path)
            && receipt.source.transcript_relative_path
                == receipt.destination.transcript_relative_path
            && receipt.destination.length > 0
            && receipt.destination.length <= MAX_TRANSCRIPT as u64
            && receipt.source.snapshot_length == receipt.destination.length,
        "invalid receipt transcript path or length"
    );
    Ok(receipt)
}

fn verify_binding(receipt: &Receipt, check: &ForkStagingCheck) -> Result<()> {
    ensure!(
        receipt.profile == check.profile
            && receipt.child_session_id == check.child_id
            && receipt.parent_acp_id == check.parent_id
            && receipt.seed_sha256 == check.seed,
        "receipt is bound to another fork seed"
    );
    let layout = transcript_layout(&check.native_agent).context("fork layout missing")?;
    ensure!(
        receipt.destination.transcript_relative_path.file_name()
            == Some(std::ffi::OsStr::new(&transcript_name(
                layout,
                &check.parent_id
            )?)),
        "receipt filename does not name parent"
    );
    let (store, root) = attested_source(
        check.origin.as_ref(),
        &check.parent_id,
        &check.native_agent,
        &check.source_store,
    )?;
    ensure!(
        store.same_directory(&receipt.source.store_root)
            && root.same_directory(&receipt.source.transcript_root),
        "receipt differs from the attested parent store"
    );
    for source in [&receipt.source.store_root, &receipt.source.transcript_root] {
        for destination in [
            &receipt.destination.store_root,
            &receipt.destination.transcript_root,
        ] {
            require_separate_directories(source, destination)?;
        }
    }
    Ok(())
}

fn attested_source<'a>(
    origin: Option<&'a super::AcpOrigin>,
    parent: &str,
    agent: &str,
    store: &Path,
) -> Result<(&'a DirId, &'a DirId)> {
    origin
        .filter(|origin| origin.session_id == parent)
        .and_then(|origin| origin.attested_sandbox_roots(agent, store))
        .context("no attested store for the selected parent")
}

fn validate_origin(row: &Instance, source: &DirId, root: &DirId) -> Result<()> {
    // `seed` already matched this origin to the exact conversation, store and declared layout.
    let origin = row.acp_origin.as_ref().context("no parent origin")?;
    let proof = origin
        .sandbox_store
        .as_ref()
        .context("no attested parent store")?;
    let recorded_root = origin
        .transcript_root
        .as_ref()
        .context("no attested parent transcript root")?;
    ensure!(
        proof.store_root.same_directory(source) && recorded_root.same_directory(root),
        "source differs from the attested parent store"
    );
    // Historical path-only aliases cannot weaken the selected, attested pair.
    for (_, recorded) in origin.recorded_stores() {
        if let Some(recorded) = recorded.filter(|recorded| recorded.observed()) {
            ensure!(
                recorded.same_directory(root),
                "source differs from recorded transcript root"
            );
        }
    }
    Ok(())
}

fn verify_source_now(row: &Instance, path: &Path, receipt: &Receipt) -> Result<()> {
    let store = match open_source(path) {
        Ok(store) => store,
        Err(error) if missing(&error) => return Ok(()),
        Err(error) => return Err(error).context("source store is unreadable, not absent"),
    };
    let actual = DirId::from_anchor(&store)?;
    ensure!(
        receipt.source.store_root.same_directory(&actual),
        "live source store changed"
    );
    let layout = transcript_layout_from_receipt(row)?;
    let root = match store.child_reference(Path::new(layout.directory)) {
        Ok(root) => root,
        Err(error) if missing(&error) => return Ok(()),
        Err(error) => {
            return Err(error).context("source transcript root is unreadable, not absent")
        }
    };
    let current = DirId::from_anchor(&root)?;
    ensure!(
        receipt.source.transcript_root.same_directory(&current),
        "live source transcript root changed"
    );
    validate_origin(row, &actual, &current)?;
    Ok(())
}

fn transcript_layout_from_receipt(row: &Instance) -> Result<TranscriptLayout<'static>> {
    let (agent, _) = fork_store(row).context("fork store missing")?;
    transcript_layout(agent.name).context("fork layout missing")
}

fn missing(error: &anyhow::Error) -> bool {
    error.downcast_ref::<nix::errno::Errno>() == Some(&nix::errno::Errno::ENOENT)
        || error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

fn denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<nix::errno::Errno>()
        .is_some_and(|error| matches!(error, nix::errno::Errno::EACCES | nix::errno::Errno::EPERM))
}

fn open_source(path: &Path) -> Result<AnchoredDir> {
    // A user-managed compatibility link may choose the root, never traversal below it.
    AnchoredDir::open_traversal(&path.canonicalize()?)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp(u64, u64, u64, i64, i64, i64, i64);
fn stamp(metadata: &Metadata) -> Stamp {
    Stamp(
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

struct Scan {
    root: Stamp,
    directories: Vec<(PathBuf, Stamp)>,
    files: Vec<PathBuf>,
}

fn scan(root: &AnchoredDir, leaf: &str) -> Result<Scan> {
    let before = stamp(&root.metadata()?);
    let mut names = root.read_dir_complete(Path::new(""), MAX_PROJECTS)?;
    ensure!(names.len() < MAX_PROJECTS, "incomplete transcript scan");
    names.sort();
    let mut directories = Vec::new();
    let mut files = Vec::new();
    for name in &names {
        let relative = Path::new(name);
        let entry = root
            .entry_stat(relative)?
            .context("project entry disappeared")?;
        ensure!(
            entry.st_mode & libc::S_IFMT != libc::S_IFLNK,
            "linked transcript project"
        );
        if entry.st_mode & libc::S_IFMT != libc::S_IFDIR {
            continue;
        }
        let project = root.child(relative)?;
        let before = stamp(&project.metadata()?);
        let candidate = Path::new(name).join(leaf);
        match root.regular_lookup(&candidate)? {
            Some(true) => files.push(candidate),
            Some(false) => bail!("nonregular parent transcript"),
            None => {}
        }
        ensure!(
            before == stamp(&project.metadata()?),
            "project changed during scan"
        );
        directories.push((relative.into(), before));
    }
    let mut after = root.read_dir_complete(Path::new(""), MAX_PROJECTS)?;
    after.sort();
    ensure!(
        names == after && before == stamp(&root.metadata()?),
        "transcript root changed during scan"
    );
    Ok(Scan {
        root: before,
        directories,
        files,
    })
}

fn stable_scan(root: &AnchoredDir, before: &Scan, leaf: &str) -> Result<()> {
    let after = scan(root, leaf)?;
    ensure!(
        before.root == after.root
            && before.directories == after.directories
            && before.files == after.files,
        "transcript selection changed"
    );
    root.require_current()?;
    Ok(())
}

fn hash_reader(
    mut reader: impl Read,
    mut output: Option<&mut File>,
    cancellation: &CancellationToken,
) -> Result<(u64, String)> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut length = 0u64;
    loop {
        check_cancel(cancellation)?;
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        length = length
            .checked_add(read as u64)
            .context("snapshot size overflow")?;
        ensure!(length <= MAX_TRANSCRIPT as u64, "oversized snapshot");
        hash.update(&buffer[..read]);
        if let Some(output) = output.as_mut() {
            output.write_all(&buffer[..read])?;
        }
    }
    Ok((length, hex_digest(&hash.finalize())))
}

fn capture(
    row: &Instance,
    source_path: &Path,
    layout: TranscriptLayout,
    parent: &str,
    output: &mut File,
    cancellation: &CancellationToken,
) -> Result<(Source, (u64, String))> {
    match capture_direct(row, source_path, layout, parent, output, cancellation) {
        Ok(source) => Ok(source),
        Err(error) if denied(&error) => {
            check_cancel(cancellation)?;
            output.set_len(0)?;
            std::io::Seek::rewind(output)?;
            let sandbox = row.sandbox_info.as_ref().context("fork sandbox missing")?;
            let source = read_proven_through_helper(source_path, &sandbox.image, layout, parent)?;
            validate_origin(row, &source.isolation.store, &source.isolation.root)?;
            let lines = complete_lines(source.file, source.length)?;
            let hashed = hash_reader(lines, Some(output), cancellation)?;
            Ok((
                Source {
                    store_root: source.isolation.store,
                    transcript_root: source.isolation.root,
                    transcript_relative_path: source.relative,
                    snapshot_length: hashed.0,
                },
                hashed,
            ))
        }
        Err(error) => Err(error),
    }
}

fn capture_direct(
    row: &Instance,
    path: &Path,
    layout: TranscriptLayout,
    parent: &str,
    output: &mut File,
    cancellation: &CancellationToken,
) -> Result<(Source, (u64, String))> {
    let store = open_source(path)?;
    let root = store.child_reference(Path::new(layout.directory))?;
    let store_id = DirId::from_anchor(&store)?;
    let root_id = DirId::from_anchor(&root)?;
    validate_origin(row, &store_id, &root_id)?;
    let leaf = transcript_name(layout, parent)?;
    let selected = scan(&root, &leaf)?;
    let mut newest: Option<(std::time::SystemTime, PathBuf, File)> = None;
    for relative in &selected.files {
        check_cancel(cancellation)?;
        let file = root
            .open_regular(relative, MAX_TRANSCRIPT)?
            .context("source transcript changed or is oversized")?;
        let modified = file.metadata()?.modified()?;
        if newest.as_ref().is_none_or(|(time, ..)| modified > *time) {
            newest = Some((modified, relative.clone(), file));
        }
    }
    let (_, relative, file) = newest.context("source transcript missing")?;
    let before = stamp(&file.metadata()?);
    let lines = complete_lines(file.try_clone()?, before.2)?;
    let hashed = hash_reader(lines, Some(output), cancellation)?;
    phase(Phase::SourceRead)?;
    ensure!(
        before == stamp(&file.metadata()?),
        "source transcript changed during capture"
    );
    root.require_current_file(&relative, &file)?;
    stable_scan(&root, &selected, &leaf)?;
    store.require_current()?;
    Ok((
        Source {
            store_root: store_id,
            transcript_root: root_id,
            transcript_relative_path: relative,
            snapshot_length: hashed.0,
        },
        hashed,
    ))
}

fn require_separate_directories(left: &DirId, right: &DirId) -> Result<()> {
    ensure!(
        !left.same_directory(right)
            && !left.path().starts_with(right.path())
            && !right.path().starts_with(left.path()),
        "fork destination overlaps source conversation"
    );
    Ok(())
}

fn require_private_destination(
    row: &Instance,
    source_path: &Path,
    target: &AnchoredDir,
    layout: TranscriptLayout,
    parent: &str,
) -> Result<()> {
    let source = match open_source(source_path) {
        Ok(source) => source,
        Err(error) if missing(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    let target_id = DirId::from_anchor(target)?;
    let source_id = DirId::from_anchor(&source)?;
    require_separate_directories(&source_id, &target_id)?;
    let source_root = match source.child_reference(Path::new(layout.directory)) {
        Ok(root) => Some(root),
        Err(error) if missing(&error) => None,
        Err(error) => return Err(error),
    };
    let target_root = match target.child_reference(Path::new(layout.directory)) {
        Ok(root) => Some(root),
        Err(error) if missing(&error) => None,
        Err(error) => return Err(error),
    };
    if let Some(root) = &target_root {
        let root_id = DirId::from_anchor(root)?;
        require_separate_directories(&source_id, &root_id)?;
        if let Some(source_root) = &source_root {
            require_separate_directories(&DirId::from_anchor(source_root)?, &root_id)?;
        }
    }
    let leaf = transcript_name(layout, parent)?;
    let mut source_directories = BTreeSet::from([source.identity()?]);
    let mut source_files = BTreeSet::new();
    if let Some(root) = &source_root {
        require_separate_directories(&DirId::from_anchor(root)?, &target_id)?;
        source_directories.insert(root.identity()?);
        match scan(root, &leaf) {
            Ok(selected) => {
                for (relative, _) in &selected.directories {
                    let project = root.child(relative)?;
                    source_directories.insert(project.identity()?);
                    if let Some(file) = project.entry_stat(Path::new(&leaf))? {
                        source_files.insert((file.st_dev, file.st_ino));
                    }
                }
                stable_scan(root, &selected, &leaf)?;
            }
            Err(error) if denied(&error) => {
                let sandbox = row.sandbox_info.as_ref().context("fork sandbox missing")?;
                let proof =
                    inspect_proven_through_helper(source_path, &sandbox.image, layout, parent)?;
                validate_origin(row, &proof.store, &proof.root)?;
                for &(dev, ino) in &proof.directories {
                    #[cfg(target_os = "macos")]
                    let dev = dev as libc::dev_t;
                    source_directories.insert((dev, ino));
                }
                for &(dev, ino) in &proof.files {
                    #[cfg(target_os = "macos")]
                    let dev = dev as libc::dev_t;
                    source_files.insert((dev, ino));
                }
            }
            Err(error) => return Err(error),
        }
    }
    ensure!(
        !source_directories.contains(&target.identity()?),
        "fork destination shares a source directory"
    );
    if let Some(root) = target_root {
        ensure!(
            !source_directories.contains(&root.identity()?),
            "fork transcript root shares a source directory"
        );
        let selected = scan(&root, &leaf)?;
        for (relative, _) in &selected.directories {
            let project = root.child(relative)?;
            ensure!(
                !source_directories.contains(&project.identity()?),
                "fork project shares a source directory"
            );
            if let Some(file) = project.entry_stat(Path::new(&leaf))? {
                ensure!(
                    file.st_nlink == 1 && !source_files.contains(&(file.st_dev, file.st_ino)),
                    "fork transcript is shared with another path"
                );
            }
        }
        stable_scan(&root, &selected, &leaf)?;
    }
    source.require_current()?;
    target.require_current()?;
    Ok(())
}

fn require_destination_roots(
    store: &AnchoredDir,
    root: &AnchoredDir,
    destination: &Destination,
) -> Result<()> {
    ensure!(
        destination
            .store_root
            .same_directory(&DirId::from_anchor(store)?)
            && destination
                .transcript_root
                .same_directory(&DirId::from_anchor(root)?),
        "fork destination root changed"
    );
    Ok(())
}

fn verify_destination(
    row: &Instance,
    agent: &str,
    receipt: &Receipt,
    cancellation: &CancellationToken,
) -> Result<()> {
    let layout = transcript_layout(agent).context("fork layout unavailable")?;
    let (native, path) = fork_store(row).context("fork destination unavailable")?;
    ensure!(native.name == agent, "fork native agent changed");
    let store = AnchoredDir::open(&path)?;
    let root = store.child_reference(Path::new(layout.directory))?;
    require_destination_roots(&store, &root, &receipt.destination)?;
    let leaf = transcript_name(layout, &receipt.parent_acp_id)?;
    let selected = scan(&root, &leaf)?;
    ensure!(
        selected.files.len() == 1
            && selected.files.first() == Some(&receipt.destination.transcript_relative_path),
        "fork transcript selection is not unique"
    );
    let relative = &receipt.destination.transcript_relative_path;
    let file = root
        .open_regular(relative, MAX_TRANSCRIPT)?
        .context("fork snapshot missing")?;
    let before = stamp(&file.metadata()?);
    let (length, sha256) = hash_reader(&file, None, cancellation)?;
    ensure!(
        before == stamp(&file.metadata()?)
            && length == receipt.destination.length
            && sha256 == receipt.destination.sha256,
        "fork snapshot bytes changed"
    );
    root.require_current_file(relative, &file)?;
    stable_scan(&root, &selected, &leaf)?;
    require_destination_roots(&store, &root, &receipt.destination)?;
    Ok(())
}

fn preserve_unproven(root: &AnchoredDir, layout: TranscriptLayout, parent: &str) -> Result<()> {
    let leaf = transcript_name(layout, parent)?;
    let selected = scan(root, &leaf)?;
    stable_scan(root, &selected, &leaf)?;
    for relative in selected.files {
        let file = root
            .open_regular(&relative, usize::MAX)?
            .context("unproven transcript changed")?;
        root.require_current_file(&relative, &file)?;
        let parent = relative
            .parent()
            .context("unproven transcript has no directory")?;
        let backup = parent.join(format!(
            ".aoe-fork-unproven-{}.bak",
            uuid::Uuid::new_v4().simple()
        ));
        root.rename_child_exclusive(&relative, root, &backup)?;
        root.require_current_file(&backup, &file)?;
        root.child(parent)?.sync()?;
    }
    root.sync()?;
    Ok(())
}

struct Staged<'a> {
    root: &'a AnchoredDir,
    relative: PathBuf,
    file: File,
    published: bool,
}
impl<'a> Staged<'a> {
    fn new(root: &'a AnchoredDir) -> Result<Self> {
        let relative = PathBuf::from(format!(
            ".aoe-fork-stage-{}.bak",
            uuid::Uuid::new_v4().simple()
        ));
        let file = root
            .create_new_regular(&relative)?
            .context("fork stage already exists")?;
        Ok(Self {
            root,
            relative,
            file,
            published: false,
        })
    }
}
impl Drop for Staged<'_> {
    fn drop(&mut self) {
        if !self.published
            && self
                .root
                .require_current_file(&self.relative, &self.file)
                .is_ok()
        {
            _ = self.root.remove_file(&self.relative);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    SourceRead,
    Captured,
    BeforeInvalidation,
    Invalidated,
    BackedUp,
    Published,
    BeforeCommit,
    Committed,
}
fn phase(phase: Phase) -> Result<()> {
    #[cfg(test)]
    HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(phase)
        } else {
            Ok(())
        }
    })?;
    #[cfg(not(test))]
    let _ = phase;
    Ok(())
}

#[cfg(test)]
type PhaseHook = Box<dyn FnMut(Phase) -> Result<()>>;
#[cfg(test)]
thread_local! {
    static HOOK: std::cell::RefCell<Option<PhaseHook>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
pub(crate) use tests::staged_fixture;

#[cfg(test)]
mod tests {
    use super::*;

    const PARENT: &str = "receipt-parent";
    const CHILD: &str = "receipt-child";

    struct Fixture {
        _app: super::super::test_support::AppDirGuard,
        _temp: tempfile::TempDir,
        storage: Storage,
        source: PathBuf,
        target: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let app = super::super::test_support::isolate_app_dir();
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().canonicalize().unwrap().join("source");
            put(&source, "original", b"first\nsecond\npartial");
            let mut row = Instance::new("receipt child", "/tmp");
            row.id = CHILD.into();
            row.source_profile = "default".into();
            row.tool = "claude".into();
            row.sandbox_info = Some(super::super::test_support::sandbox_fixture());
            row.fork_pending = Some(PARENT.into());
            row.fork_source_store = Some(source.clone());
            row.lifecycle_generation = 7;
            row.acp_origin = Some(super::super::AcpOrigin {
                session_id: PARENT.into(),
                adapter: Some("claude".into()),
                store: Some(source.clone()),
                transcript_root: DirId::leading_to(&source.join("projects")),
                sandbox_store: Some(Box::new(super::super::fork::AttestedSandboxStore {
                    source_id: "parent-row".into(),
                    attempt_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                    native_agent: "claude".into(),
                    store_root: DirId::leading_to(&source).unwrap(),
                })),
                other_stores: Vec::new(),
            });
            let (_, target) = fork_store(&row).unwrap();
            std::fs::create_dir_all(&target).unwrap();
            let storage = Storage::new_unwatched("default").unwrap();
            storage
                .update(|rows, _| {
                    rows.push(row);
                    Ok(())
                })
                .unwrap();
            Self {
                _app: app,
                _temp: temp,
                storage,
                source,
                target,
            }
        }

        fn prepare(&self) -> Result<ForkStagingCheck> {
            self.prepare_with(&CancellationToken::new())
        }

        fn prepare_with(&self, cancellation: &CancellationToken) -> Result<ForkStagingCheck> {
            prepare(
                "default",
                CHILD,
                PARENT,
                &self.source,
                "claude",
                Some(7),
                cancellation,
            )
        }

        fn row(&self) -> Instance {
            authoritative(&self.storage, CHILD).unwrap()
        }
        fn staged(&self) -> PathBuf {
            self.target
                .join("projects/original")
                .join(format!("{PARENT}.jsonl"))
        }
        fn forget_source(&self) {
            std::fs::remove_dir_all(&self.source).unwrap();
        }
    }

    pub(crate) fn staged_fixture() -> (impl Sized, ForkStagingCheck, PathBuf) {
        let fixture = Fixture::new();
        let check = fixture.prepare().unwrap();
        let target = fixture.target.clone();
        (fixture, check, target)
    }

    fn put(store: &Path, project: &str, bytes: &[u8]) -> PathBuf {
        let folder = store.join("projects").join(project);
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join(format!("{PARENT}.jsonl"));
        std::fs::write(&file, bytes).unwrap();
        file
    }

    struct Hook;
    impl Hook {
        fn new(hook: impl FnMut(Phase) -> Result<()> + 'static) -> Self {
            HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(hook));
            });
            Self
        }
    }
    impl Drop for Hook {
        fn drop(&mut self) {
            HOOK.with(|slot| {
                slot.borrow_mut().take();
            });
        }
    }

    #[test]
    #[serial_test::serial]
    fn receipt_prepares_exact_complete_lines_and_reuses_after_source_disappears() {
        let fixture = Fixture::new();
        let check = fixture.prepare().unwrap();
        assert!(check.verify_store(None).is_err());
        assert!(check.verify_store(Some(&fixture.source)).is_err());
        check.verify_store(Some(&fixture.target)).unwrap();
        assert_eq!(std::fs::read(fixture.staged()).unwrap(), b"first\nsecond\n");
        let receipt = decode(fixture.row().fork_staging_receipt.as_ref().unwrap()).unwrap();
        assert_eq!(receipt.destination.sha256, digest(b"first\nsecond\n"));
        assert_eq!(receipt.destination.length, 13);
        fixture.forget_source();
        check.verify().unwrap();
        fixture.prepare().unwrap().verify().unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn receipt_reuses_valid_proof_after_source_compatibility_link_dangles() {
        let fixture = Fixture::new();
        let moved = fixture.source.with_extension("moved");
        std::fs::rename(&fixture.source, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &fixture.source).unwrap();
        let check = fixture.prepare().unwrap();
        let receipt = fixture.row().fork_staging_receipt;
        std::fs::remove_dir_all(&moved).unwrap();
        assert!(fixture.source.is_symlink());
        assert!(!fixture.source.exists());
        check.verify().unwrap();
        fixture.prepare().unwrap().verify().unwrap();
        assert_eq!(fixture.row().fork_staging_receipt, receipt);
        assert_eq!(std::fs::read(fixture.staged()).unwrap(), b"first\nsecond\n");
        assert!(fixture.source.is_symlink());
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[serial_test::serial]
    fn receipt_reuses_proof_when_protected_source_transcript_is_deleted() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        let check = fixture.prepare().unwrap();
        let receipt = fixture.row().fork_staging_receipt;
        let protected = fixture.source.join("projects");
        std::fs::remove_file(protected.join("original").join(format!("{PARENT}.jsonl"))).unwrap();
        let _runtime = super::super::conversation_carry::install_proof_runtime(&protected);
        let _restore = super::super::test_support::BlockedFolder(protected.clone());
        std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o000)).unwrap();
        fixture.prepare().unwrap().verify().unwrap();
        check.verify().unwrap();
        assert_eq!(fixture.row().fork_staging_receipt, receipt);
        assert_eq!(std::fs::read(fixture.staged()).unwrap(), b"first\nsecond\n");
    }

    #[test]
    #[serial_test::serial]
    fn receipt_requires_a_parent_attestation_before_staging() {
        let fixture = Fixture::new();
        fixture
            .storage
            .update(|rows, _| {
                rows[0].acp_origin.as_mut().unwrap().sandbox_store = None;
                Ok(())
            })
            .unwrap();
        assert!(fixture.prepare().unwrap_err().is::<StagingRefused>());
        assert!(!fixture.staged().exists());
        assert!(fixture.row().fork_staging_receipt.is_none());
    }

    #[test]
    #[serial_test::serial]
    fn receipt_never_blesses_an_unproven_copy_without_a_source() {
        let fixture = Fixture::new();
        let retained = put(&fixture.target, "retained", b"unproven\n");
        fixture.forget_source();
        assert!(fixture.prepare().unwrap_err().is::<StagingRefused>());
        assert_eq!(std::fs::read(retained).unwrap(), b"unproven\n");
        assert!(fixture.row().fork_staging_receipt.is_none());
    }

    #[test]
    #[serial_test::serial]
    fn receipt_restage_preserves_every_unproven_candidate_as_nontranscript_backup() {
        let fixture = Fixture::new();
        put(&fixture.target, "first", b"old one\n");
        put(&fixture.target, "second", b"old two\n");
        fixture.prepare().unwrap().verify().unwrap();
        for (project, expected) in [("first", b"old one\n"), ("second", b"old two\n")] {
            let files: Vec<_> = std::fs::read_dir(fixture.target.join("projects").join(project))
                .unwrap()
                .map(|file| file.unwrap().path())
                .collect();
            assert_eq!(files.len(), 1);
            let backup = &files[0];
            assert!(backup
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(".aoe-fork-unproven-"));
            assert_eq!(backup.extension().unwrap(), "bak");
            assert_eq!(std::fs::read(backup).unwrap(), expected);
        }
    }

    #[test]
    #[serial_test::serial]
    fn receipt_rejects_replaced_bytes_duplicate_candidates_and_foreign_live_source() {
        let fixture = Fixture::new();
        let check = fixture.prepare().unwrap();
        std::fs::write(fixture.staged(), b"other\n").unwrap();
        assert!(check.verify().is_err());
        // A live valid source repairs invalid destination bytes, preserving those bytes.
        fixture.prepare().unwrap().verify().unwrap();
        let duplicate = put(&fixture.target, "duplicate", b"first\nsecond\n");
        assert!(check.verify().is_err());
        std::fs::remove_file(duplicate).unwrap();
        // A matching byte-for-byte replacement file is allowed inside the same proven roots.
        let replacement = fixture.target.join("replacement.bak");
        std::fs::write(&replacement, b"first\nsecond\n").unwrap();
        std::fs::rename(replacement, fixture.staged()).unwrap();
        fixture.prepare().unwrap().verify().unwrap();
        let saved = fixture.source.with_extension("saved");
        std::fs::rename(&fixture.source, &saved).unwrap();
        put(&fixture.source, "original", b"first\nsecond\n");
        assert!(fixture.prepare().is_err());
        assert!(check.verify().is_err());
        std::fs::remove_dir_all(&fixture.source).unwrap();
        std::fs::rename(saved, &fixture.source).unwrap();
        fixture.prepare().unwrap().verify().unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn receipt_unknown_malformed_and_oversized_values_remain_opaque_and_refuse() {
        let fixture = Fixture::new();
        for value in [
            json!({"format":"aoe.fork-staging","version":2}),
            json!(false),
            json!("x".repeat(MAX_RECEIPT)),
        ] {
            let old = fixture.row().fork_staging_receipt;
            fixture
                .storage
                .update_fork_staging_receipt(CHILD, old.as_ref(), Some(value.clone()), |_| Ok(()))
                .unwrap();
            assert!(fixture.prepare().is_err());
            assert_eq!(fixture.row().fork_staging_receipt, Some(value));
            assert!(!fixture.staged().exists());
        }
    }

    #[test]
    #[serial_test::serial]
    fn receipt_v1_decoder_refuses_malformed_fields_without_repairing_them() {
        let fixture = Fixture::new();
        fixture.prepare().unwrap();
        let valid = fixture.row().fork_staging_receipt.unwrap();
        let mut cases = Vec::new();
        let mut value = valid.clone();
        value["destination"]["transcript_relative_path"] = json!("../receipt-parent.jsonl");
        cases.push(value);
        let mut value = valid.clone();
        value["destination"]["sha256"] = json!("00");
        cases.push(value);
        let mut value = valid.clone();
        value["source"]["store_root"]["ino"] = json!(0);
        cases.push(value);
        let mut value = valid.clone();
        value["destination"]["length"] = json!(-1);
        cases.push(value);
        let mut value = valid.clone();
        value["source"]["store_root"]["future"] = json!(1);
        cases.push(value);
        let mut value = valid.clone();
        value["extra"] = json!(true);
        cases.push(value);
        let mut value = valid;
        value.as_object_mut().unwrap().remove("source");
        cases.push(value);
        for value in cases {
            let old = fixture.row().fork_staging_receipt;
            fixture
                .storage
                .update_fork_staging_receipt(CHILD, old.as_ref(), Some(value.clone()), |_| Ok(()))
                .unwrap();
            assert!(fixture.prepare().is_err());
            assert_eq!(fixture.row().fork_staging_receipt, Some(value));
            assert_eq!(std::fs::read(fixture.staged()).unwrap(), b"first\nsecond\n");
        }
    }

    #[test]
    #[serial_test::serial]
    fn receipt_crash_boundaries_require_committed_proof_after_restart() {
        for boundary in [
            Phase::Captured,
            Phase::BeforeInvalidation,
            Phase::Invalidated,
            Phase::BackedUp,
            Phase::Published,
            Phase::BeforeCommit,
            Phase::Committed,
        ] {
            let fixture = Fixture::new();
            let retained = put(&fixture.target, "retained", b"retained\n");
            let hook = Hook::new(move |phase| {
                if phase == boundary {
                    bail!("injected interruption at {boundary:?}");
                }
                Ok(())
            });
            assert!(fixture.prepare().is_err());
            drop(hook);
            fixture.forget_source();
            if boundary == Phase::Committed {
                fixture.prepare().unwrap().verify().unwrap();
            } else {
                assert!(fixture.prepare().is_err(), "{boundary:?}");
                assert!(fixture.row().fork_staging_receipt.is_none());
            }
            if matches!(
                boundary,
                Phase::Captured | Phase::BeforeInvalidation | Phase::Invalidated
            ) {
                assert_eq!(std::fs::read(retained).unwrap(), b"retained\n");
            } else {
                let backups: Vec<_> = std::fs::read_dir(fixture.target.join("projects/retained"))
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                assert_eq!(backups.len(), 1, "{boundary:?}");
                assert_eq!(std::fs::read(&backups[0]).unwrap(), b"retained\n");
                assert_eq!(backups[0].extension().unwrap(), "bak");
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn receipt_rejects_changing_source_and_replaced_opened_source_root() {
        for swap in [false, true] {
            let fixture = Fixture::new();
            let source = fixture.source.clone();
            let _hook = Hook::new(move |phase| {
                if phase == Phase::SourceRead {
                    if swap {
                        std::fs::rename(source.join("projects"), source.join("old-projects"))?;
                        put(&source, "original", b"first\nsecond\n");
                    } else {
                        std::fs::write(
                            source
                                .join("projects/original")
                                .join(format!("{PARENT}.jsonl")),
                            b"changed\n",
                        )?;
                    }
                }
                Ok(())
            });
            assert!(fixture.prepare().is_err());
            assert!(fixture.row().fork_staging_receipt.is_none());
            assert!(!fixture.staged().exists());
        }
    }

    #[test]
    #[serial_test::serial]
    fn receipt_fences_cancellation_generation_and_seed_changes_during_capture() {
        for mutation in ["cancel", "generation", "seed"] {
            let fixture = Fixture::new();
            let cancellation = CancellationToken::new();
            let token = cancellation.clone();
            let _hook = Hook::new(move |phase| {
                if phase == Phase::SourceRead {
                    if mutation == "cancel" {
                        token.cancel();
                    } else {
                        Storage::open_unwatched("default")?.update(|rows, _| {
                            if mutation == "generation" {
                                rows[0].lifecycle_generation += 1;
                            } else {
                                rows[0].fork_pending = Some("another-parent".into());
                            }
                            Ok(())
                        })?;
                    }
                }
                Ok(())
            });
            assert!(fixture.prepare_with(&cancellation).is_err(), "{mutation}");
            assert!(fixture.row().fork_staging_receipt.is_none());
            assert!(!fixture.staged().exists());
        }
    }

    #[test]
    #[serial_test::serial]
    fn receipt_publisher_is_nonwaiting_and_final_check_retains_cancellation() {
        let fixture = Fixture::new();
        let profile = super::super::get_profile_dir_path("default").unwrap();
        let guard = super::super::storage::try_acquire_storage_flock(
            &profile,
            &format!(".fork-staging-{CHILD}.lock"),
        )
        .unwrap()
        .unwrap();
        assert!(fixture.prepare().is_err());
        assert!(fixture.row().fork_staging_receipt.is_none());
        drop(guard);
        let cancellation = CancellationToken::new();
        let check = fixture.prepare_with(&cancellation).unwrap();
        cancellation.cancel();
        assert!(check.verify().is_err());
    }

    #[test]
    #[serial_test::serial]
    fn receipt_destination_root_replacement_after_capture_never_commits() {
        let fixture = Fixture::new();
        std::fs::create_dir_all(fixture.target.join("projects")).unwrap();
        let target = fixture.target.clone();
        let _hook = Hook::new(move |phase| {
            if phase == Phase::Captured {
                std::fs::rename(target.join("projects"), target.join("old-projects"))?;
                std::fs::create_dir(target.join("projects"))?;
            }
            Ok(())
        });
        assert!(fixture.prepare().is_err());
        assert!(fixture.row().fork_staging_receipt.is_none());
    }

    #[test]
    #[serial_test::serial]
    fn receipt_final_verifier_rejects_replaced_destination_root_and_changed_launch_owner() {
        let fixture = Fixture::new();
        let check = fixture.prepare().unwrap();
        fixture
            .storage
            .update(|rows, _| {
                rows[0].lifecycle_generation += 1;
                Ok(())
            })
            .unwrap();
        assert!(check.verify().is_err());
        fixture
            .storage
            .update(|rows, _| {
                rows[0].lifecycle_generation = 7;
                Ok(())
            })
            .unwrap();
        let receipt = fixture.row().fork_staging_receipt;
        let saved = fixture.target.join("old-projects");
        std::fs::rename(fixture.target.join("projects"), saved).unwrap();
        put(&fixture.target, "original", b"first\nsecond\n");
        fixture.forget_source();
        assert!(check.verify().is_err());
        assert!(fixture.prepare().is_err());
        assert_eq!(fixture.row().fork_staging_receipt, receipt);
        assert_eq!(std::fs::read(fixture.staged()).unwrap(), b"first\nsecond\n");
    }

    #[test]
    #[serial_test::serial]
    fn receipt_restart_reuses_proof_but_old_launch_check_loses_authority() {
        let fixture = Fixture::new();
        let original = fixture.prepare().unwrap();
        let receipt = fixture.row().fork_staging_receipt;
        fixture.forget_source();
        fixture
            .storage
            .update(|rows, _| {
                rows[0].lifecycle_generation = 8;
                Ok(())
            })
            .unwrap();
        assert!(original.verify().is_err());
        prepare(
            "default",
            CHILD,
            PARENT,
            &fixture.source,
            "claude",
            Some(8),
            &CancellationToken::new(),
        )
        .unwrap()
        .verify()
        .unwrap();
        assert_eq!(fixture.row().fork_staging_receipt, receipt);
    }

    #[test]
    #[serial_test::serial]
    fn receipt_refuses_shared_destination_before_creating_staging_files_or_directories() {
        for alias in [
            "same-store",
            "linked-store",
            "linked-destination-store",
            "same-root",
            "nested-root",
            "nested-store",
            "destination-inside-source",
            "linked-project",
            "hard-linked-file",
        ] {
            let mut fixture = Fixture::new();
            match alias {
                "same-store" | "linked-store" => {
                    put(&fixture.target, "original", b"first\nsecond\npartial");
                    fixture.source = if alias == "same-store" {
                        fixture.target.clone()
                    } else {
                        let link = fixture._temp.path().join("source-alias");
                        std::os::unix::fs::symlink(&fixture.target, &link).unwrap();
                        link
                    };
                }
                "linked-destination-store" => {
                    std::fs::remove_dir(&fixture.target).unwrap();
                    std::os::unix::fs::symlink(&fixture.source, &fixture.target).unwrap();
                }
                "same-root" | "nested-root" => {
                    let source_root = fixture.source.join("projects");
                    let source_root = if alias == "nested-root" {
                        source_root.join("original")
                    } else {
                        source_root
                    };
                    std::os::unix::fs::symlink(source_root, fixture.target.join("projects"))
                        .unwrap();
                }
                "nested-store" => {
                    fixture.source = fixture.target.join("parent");
                    put(&fixture.source, "original", b"first\nsecond\npartial");
                }
                "destination-inside-source" => {
                    fixture.source = fixture.target.parent().unwrap().to_path_buf();
                    put(&fixture.source, "original", b"first\nsecond\npartial");
                }
                "linked-project" => {
                    std::fs::create_dir(fixture.target.join("projects")).unwrap();
                    std::os::unix::fs::symlink(
                        fixture.source.join("projects/original"),
                        fixture.target.join("projects/linked"),
                    )
                    .unwrap();
                }
                "hard-linked-file" => {
                    std::fs::create_dir_all(fixture.target.join("projects/original")).unwrap();
                    std::fs::hard_link(
                        fixture
                            .source
                            .join("projects/original")
                            .join(format!("{PARENT}.jsonl")),
                        fixture.staged(),
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }
            fixture
                .storage
                .update(|rows, _| {
                    rows[0].fork_source_store = Some(fixture.source.clone());
                    let origin = rows[0].acp_origin.as_mut().unwrap();
                    origin.store = Some(fixture.source.clone());
                    origin.transcript_root = DirId::leading_to(&fixture.source.join("projects"));
                    origin.sandbox_store.as_mut().unwrap().store_root =
                        DirId::leading_to(&fixture.source).unwrap();
                    Ok(())
                })
                .unwrap();
            let source = fixture
                .source
                .join("projects/original")
                .join(format!("{PARENT}.jsonl"));
            let source_before = stamp(&std::fs::metadata(&source).unwrap());
            let target_before = stamp(&std::fs::metadata(&fixture.target).unwrap());
            assert!(
                fixture.prepare().unwrap_err().is::<StagingRefused>(),
                "{alias}"
            );
            assert_eq!(
                stamp(&std::fs::metadata(&source).unwrap()),
                source_before,
                "{alias}"
            );
            assert_eq!(
                std::fs::read(&source).unwrap(),
                b"first\nsecond\npartial",
                "{alias}"
            );
            assert_eq!(
                stamp(&std::fs::metadata(&fixture.target).unwrap()),
                target_before,
                "{alias}"
            );
            assert!(fixture.row().fork_staging_receipt.is_none(), "{alias}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn receipt_refuses_source_alias_before_invalidating_an_existing_receipt() {
        let fixture = Fixture::new();
        let check = fixture.prepare().unwrap();
        let receipt = fixture.row().fork_staging_receipt;
        std::fs::remove_dir_all(fixture.target.join("projects")).unwrap();
        std::os::unix::fs::symlink(
            fixture.source.join("projects"),
            fixture.target.join("projects"),
        )
        .unwrap();
        let source = fixture
            .source
            .join("projects/original")
            .join(format!("{PARENT}.jsonl"));
        let source_before = stamp(&std::fs::metadata(&source).unwrap());
        let target_before = stamp(&std::fs::metadata(&fixture.target).unwrap());
        assert!(fixture.prepare().unwrap_err().is::<StagingRefused>());
        assert!(check.verify().is_err());
        assert_eq!(fixture.row().fork_staging_receipt, receipt);
        assert_eq!(stamp(&std::fs::metadata(&source).unwrap()), source_before);
        assert_eq!(std::fs::read(source).unwrap(), b"first\nsecond\npartial");
        assert_eq!(
            stamp(&std::fs::metadata(&fixture.target).unwrap()),
            target_before
        );
        assert!(fixture.target.join("projects").is_symlink());
    }

    #[test]
    #[serial_test::serial]
    fn receipt_refuses_legacy_shared_roots_after_source_disappears() {
        for shared in ["store_root", "transcript_root"] {
            let fixture = Fixture::new();
            fixture.prepare().unwrap();
            let old = fixture.row().fork_staging_receipt.unwrap();
            let mut receipt = old.clone();
            receipt["source"][shared] = receipt["destination"][shared].clone();
            decode(&receipt).unwrap();
            fixture
                .storage
                .update_fork_staging_receipt(CHILD, Some(&old), Some(receipt.clone()), |_| Ok(()))
                .unwrap();
            fixture.forget_source();
            let target_before = stamp(&std::fs::metadata(&fixture.target).unwrap());
            assert!(
                fixture.prepare().unwrap_err().is::<StagingRefused>(),
                "{shared}"
            );
            assert_eq!(fixture.row().fork_staging_receipt, Some(receipt));
            assert_eq!(std::fs::read(fixture.staged()).unwrap(), b"first\nsecond\n");
            assert_eq!(
                stamp(&std::fs::metadata(&fixture.target).unwrap()),
                target_before
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn receipt_accepts_a_compatibility_link_to_the_same_source_root() {
        let fixture = Fixture::new();
        let check = fixture.prepare().unwrap();
        let root = fixture.source.join("projects");
        let moved = fixture.source.join("moved-projects");
        std::fs::rename(&root, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &root).unwrap();
        check.verify().unwrap();
        fixture.prepare().unwrap().verify().unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn receipt_refuses_linked_source_or_destination_without_renaming_retained_bytes() {
        for destination in [false, true] {
            let fixture = Fixture::new();
            let retained = put(&fixture.target, "retained", b"keep me\n");
            let linked = if destination {
                fixture.staged()
            } else {
                fixture
                    .source
                    .join("projects/original")
                    .join(format!("{PARENT}.jsonl"))
            };
            std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
            if linked.exists() {
                std::fs::remove_file(&linked).unwrap();
            }
            std::os::unix::fs::symlink(&retained, &linked).unwrap();
            assert!(fixture.prepare().is_err());
            assert!(fixture.row().fork_staging_receipt.is_none());
            assert_eq!(std::fs::read(retained).unwrap(), b"keep me\n");
            assert!(linked.is_symlink());
        }
    }

    #[test]
    #[serial_test::serial]
    fn receipt_selects_newest_source_without_allowing_multiple_destination_candidates() {
        let fixture = Fixture::new();
        let newest = put(&fixture.source, "newest", b"newest\n");
        let old = fixture
            .source
            .join("projects/original")
            .join(format!("{PARENT}.jsonl"));
        File::options()
            .write(true)
            .open(old)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1)),
            )
            .unwrap();
        File::options()
            .write(true)
            .open(newest)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(2)),
            )
            .unwrap();
        fixture.prepare().unwrap().verify().unwrap();
        assert_eq!(
            std::fs::read(
                fixture
                    .target
                    .join("projects/newest")
                    .join(format!("{PARENT}.jsonl"))
            )
            .unwrap(),
            b"newest\n"
        );
        assert!(!fixture.staged().exists());
    }
}
