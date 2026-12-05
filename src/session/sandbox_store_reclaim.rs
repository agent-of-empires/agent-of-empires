//! Reclaim per-instance agent stores whose session is gone.
//!
//! A sandboxed session mounts `<agent config>/sandbox-v2/<instance id>` as the
//! agent's config directory. Session removal and this orphan pass reclaim
//! only physically certified isolated content, never an unproven original.
//! Old or interrupted-transition data remains in place for explicit recovery.
//!
//! Both paths are deliberately narrow:
//!
//! - A store is an orphan only when its id resolves in no profile of either
//!   build namespace. A registry that cannot be read is never "a profile with
//!   no sessions"; the pass fails and deletes nothing.
//!   Live sessions and retained purge owners across every profile and build
//!   namespace also keep their stores; an incomplete registry or purge journal
//!   aborts the pass instead of shortening the ownership inventory.
//! - A store is removed only when *no* container for its id exists, under any
//!   installed runtime. Not merely "not running": a stopped container can be
//!   started between the check and the removal, and no lock a reclaim can hold
//!   is observed by `docker start`. Requiring absence closes that race by
//!   construction, since a container for an id no session owns cannot be
//!   created either. A runtime that cannot answer reads as "exists", which is
//!   v027's fail-closed posture. Every runtime is asked, not just the one this
//!   build's config names, because ownership spans both build namespaces and
//!   each can name a different one.
//! - A store seeded moments ago is preserved. Container preparation seeds the
//!   store before the session row is inserted (`cli::add` runs `on_create`
//!   hooks, and so `get_container_for_instance`, before it persists), so a
//!   just-created store is briefly indistinguishable from an orphan.
//! - The pass runs under v027's transition lock and refuses while a store move
//!   is mid-flight. It cannot see a half-copied store either way: v027 copies
//!   into `.v027-stage-<id>` and renames, and only a bare 16-hex name is ever a
//!   candidate here, so a store appears to this pass whole or not at all.
//!   Active content journals also defer removal; ownership is durably revoked
//!   before deletion and traversal uses the retained certified directory FD.
//!   Widening that name filter would break the guarantee.

use crate::migrations::v027_isolate_sandbox_stores as v027;
use crate::migrations::v033_isolate_sandbox_content as content;
use crate::session::anchored_fs::AnchoredDir;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Why a store that resolves in no profile was kept anyway.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Preserved {
    /// A container for it still exists, running or stopped, so it may be
    /// started again. A runtime that cannot answer takes this arm too.
    Retained,
    /// Not a plain directory, so what it is cannot be established.
    Ambiguous,
    /// Written to moments ago, so it may be a store being seeded for a session
    /// whose row is not inserted yet.
    Recent,
    /// No physical content certificate proves this is an isolated owned store.
    UnprovenContent,
    /// An interrupted content transaction must settle before its store is removed.
    Transitioning,
}

impl Preserved {
    pub fn label(self) -> &'static str {
        match self {
            Self::Retained => "a container for it still exists, or a runtime could not be asked",
            Self::Ambiguous => "not a plain directory",
            Self::Recent => "written to too recently to rule out a session being created",
            Self::UnprovenContent => "native content ownership is unproven; original preserved",
            Self::Transitioning => "native content transition is pending",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Orphan {
    pub id: String,
    pub path: PathBuf,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct Plan {
    /// Store roots scanned, in path order.
    pub roots: Vec<PathBuf>,
    /// Stores that resolve in no profile and are safe to remove.
    pub orphans: Vec<Orphan>,
    /// Stores that resolve in no profile but were kept.
    pub preserved: Vec<(PathBuf, Preserved)>,
    /// Session rows that claim a store id, across every profile of both
    /// build namespaces.
    pub owners: usize,
}

impl Plan {
    pub fn bytes(&self) -> u64 {
        self.orphans.iter().map(|orphan| orphan.bytes).sum()
    }
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub plan: Plan,
    /// Stores actually removed.
    pub removed: Vec<Orphan>,
    pub failures: Vec<(PathBuf, String)>,
}

impl Outcome {
    pub fn freed(&self) -> u64 {
        self.removed.iter().map(|orphan| orphan.bytes).sum()
    }
}

/// What would be reclaimed, without removing anything.
pub fn report() -> Result<Plan> {
    let app_dir = crate::session::get_app_dir()?;
    let home = dirs::home_dir().context("home directory unavailable for store reclaim")?;
    let _locks = guard(&app_dir)?;
    plan_in(
        &app_dir,
        &also_owned(&app_dir),
        &home,
        CREATION_GRACE,
        &every_runtime_probe(true),
    )
}

/// Remove every store [`report`] would name.
pub fn reclaim() -> Result<Outcome> {
    let app_dir = crate::session::get_app_dir()?;
    let home = dirs::home_dir().context("home directory unavailable for store reclaim")?;
    let _locks = guard(&app_dir)?;
    reclaim_in(
        &app_dir,
        &also_owned(&app_dir),
        &home,
        CREATION_GRACE,
        &every_runtime_probe(true),
    )
}

/// How recently a store may have been written to and still be reclaimed.
///
/// Container preparation seeds a store before the session row exists, so
/// within this window an orphan and a session being created look the same. A
/// store stranded by a purge is minutes to months old, so the cost of the
/// window is nothing and it closes the only gap the locks cannot.
const CREATION_GRACE: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// Whether any installed runtime still has a container for this id, in any
/// state.
///
/// `get_container_runtime` resolves through `Config::load`, whose path is the
/// invoking build's app dir, and each namespace (or profile) can name a
/// different runtime, so asking only ours would miss a container holding the
/// store. Each runtime is asked through v027's own probe, so the fail-closed
/// answer for a runtime that cannot be reached is unchanged; a runtime that is
/// not installed holds no containers and contributes nothing.
fn every_runtime_probe(announce: bool) -> impl Fn(&str) -> Result<bool> {
    let constructors: Vec<fn() -> crate::containers::ContainerRuntime> = vec![
        crate::containers::ContainerRuntime::docker,
        crate::containers::ContainerRuntime::podman,
        // Apple's runtime exists only on macOS; probing it elsewhere would let
        // an unrelated binary named `container` decide whether a store lives.
        #[cfg(target_os = "macos")]
        crate::containers::ContainerRuntime::apple_container,
    ];
    let probes: Vec<Box<v027::RunningProbe<'static>>> = constructors
        .into_iter()
        .map(|new| {
            Box::new(presence_probe(
                move || new().batch_container_states(crate::containers::SANDBOX_NAME_PREFIX),
                move |id| probe_exists_with(new(), id),
                announce,
            )) as Box<v027::RunningProbe<'static>>
        })
        .collect();
    move |id: &str| any_retained(&probes, id)
}

/// One runtime's presence answer, batched.
///
/// Every listed state counts as present, including `Exited` and `Created`. The
/// migration's probe reads the same listing for *liveness*, where a stopped
/// container is `Some(false)` and short-circuits before the fallback; reusing
/// that here would let an ordinary stopped container read as absent and take
/// its store with it. Only a container the listing does not mention reaches
/// the inspect fallback, which is the sole path that can tell "absent" from
/// "could not be asked".
fn presence_probe(
    batch: impl Fn() -> std::collections::HashMap<String, crate::containers::ContainerState>,
    inspect: impl Fn(&str) -> Result<(bool, bool)>,
    announce: bool,
) -> impl Fn(&str) -> Result<bool> {
    v027::batched_probe_with(
        batch,
        |_| Some(true),
        inspect,
        "checking which sandbox containers exist",
        announce,
    )
}

/// Retained if any runtime says so. Short-circuits, so a runtime that cannot
/// answer (and therefore answers "retained") keeps the store without the rest
/// being asked.
fn any_retained(probes: &[Box<v027::RunningProbe<'_>>], id: &str) -> Result<bool> {
    for probe in probes {
        if probe(id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// One runtime's answer for one id, in the shape v027's probe expects: whether
/// a container exists, and whether that is the fail-closed substitute for a
/// runtime that could not be asked. A runtime that is not installed answers a
/// definitive "no": it has no containers to hold this store.
fn probe_exists_with(
    runtime: crate::containers::ContainerRuntime,
    id: &str,
) -> Result<(bool, bool)> {
    let name = crate::containers::DockerContainer::generate_name(id);
    match runtime.does_container_exist(&name) {
        Ok(running) => Ok((running, false)),
        Err(crate::containers::error::DockerError::NotInstalled) => Ok((false, false)),
        Err(error) if v027::runtime_cannot_answer(&error) => {
            tracing::warn!("sandbox reclaim keeping {id}: container runtime unavailable ({error})");
            Ok((true, true))
        }
        Err(error) => Err(error.into()),
    }
}

/// App dirs beyond our own whose sessions still claim a store under these
/// roots. Debug and release builds keep separate app dirs but share `$HOME`,
/// and so share the store roots under it: reading only our own registry would
/// call every session of the other build an orphan and delete its credentials.
fn also_owned(app_dir: &Path) -> Vec<PathBuf> {
    crate::session::sibling_namespace_app_dir()
        .filter(|sibling| sibling != app_dir)
        .into_iter()
        .collect()
}

/// Serialise reclaim passes against each other, and hold v027's transition
/// lock for the duration.
///
/// The transition lock is taken *shared*. Exclusive would also block
/// `Storage::update`, which is what publishes the session row for a store
/// being created: holding it exclusively turns the creation race below into a
/// guaranteed loss by preventing the very insert that would mark the store
/// owned. Shared still excludes v027's own planning and publishing, which take
/// it exclusively, and v027's copy phase holds no transition lock at all, so
/// exclusivity buys nothing there either.
///
/// A row that is merely still on the shared store does not block the pass: it
/// owns no private store to reclaim yet, and the one it will own carries its
/// id, which this pass reads as claimed. Blocking on that instead would refuse
/// forever on any machine holding an archived or trashed pre-transition
/// session, since those keep their shared store until they are started again.
fn guard(app_dir: &Path) -> Result<(crate::session::StorageFlock, crate::session::StorageFlock)> {
    fs::create_dir_all(app_dir)?;
    let pass = crate::session::acquire_storage_flock(app_dir, RECLAIM_LOCK)?;
    let transition = crate::session::acquire_storage_shared_flock(app_dir, v027::LOCK)?;
    if v027::transition_in_flight(app_dir)? {
        bail!(
            "the sandbox store migration is still moving stores; run `aoe migrate` and try again"
        );
    }
    Ok((pass, transition))
}

/// Serialises reclaim passes so two do not race to remove the same store.
const RECLAIM_LOCK: &str = ".sandbox-reclaim.lock";

/// Live and retained purge owners across every profile and namespace.
/// Incomplete registries or journals cannot establish that a store is unowned.
fn owned_ids(app_dir: &Path, also: &[PathBuf]) -> Result<BTreeSet<String>> {
    let mut paths = registry_paths(app_dir)?;
    if paths.is_empty() {
        bail!(
            "no session registry under {}; refusing to treat every agent store as unowned",
            app_dir.display()
        );
    }
    let mut roots = vec![app_dir];
    for dir in also {
        match fs::symlink_metadata(dir) {
            Ok(_) => {
                paths.extend(registry_paths(dir)?);
                roots.push(dir.as_path());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspecting {}", dir.display()));
            }
        }
    }
    let mut ids = BTreeSet::new();
    for path in paths {
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let value: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing {}", path.display()))?;
        let rows = value
            .as_array()
            .with_context(|| format!("{} is not a session array", path.display()))?;
        for row in rows {
            let id = row
                .get("id")
                .and_then(Value::as_str)
                .with_context(|| format!("session row without an id in {}", path.display()))?;
            ids.insert(id.to_string());
        }
    }
    // Purge persists its owner before removing the row: read journals last.
    for root in roots {
        ids.extend(super::purge_owners::session_ids(root)?);
    }
    Ok(ids)
}

/// Every profile's registry, plus the default one. A `sessions.json` that is
/// present but not a regular file is a registry we cannot read, so it fails
/// the pass rather than being skipped.
pub(super) fn registry_paths(app_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = vec![app_dir.to_path_buf()];
    let profiles = app_dir.join("profiles");
    match fs::read_dir(&profiles) {
        Ok(entries) => {
            for entry in entries {
                let path = entry?.path();
                // Resolved, not `DirEntry::file_type`, which does not follow
                // symlinks: a symlinked profile directory would otherwise be
                // skipped and its sessions would read as unowned. An entry we
                // cannot stat at all fails the pass rather than being skipped,
                // for the same reason.
                match fs::metadata(&path) {
                    Ok(metadata) if metadata.is_dir() => dirs.push(path),
                    // A stray file under `profiles/` is not a profile.
                    Ok(_) => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!(
                                "{} cannot be inspected; refusing to reclaim stores \
                                 without reading every profile",
                                path.display()
                            )
                        })
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("reading {}", profiles.display())),
    }
    let mut paths = Vec::new();
    for dir in dirs {
        let path = dir.join("sessions.json");
        // Only a genuinely absent registry is a profile with no sessions.
        // Every other failure means a registry we cannot read, and skipping it
        // would drop its sessions from the ownership inventory and make its
        // stores look like orphans. Presence is decided without following the
        // link, resolution with it, so a dangling symlink fails here rather
        // than reading as absent.
        match fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "{} cannot be inspected; refusing to reclaim stores without reading it",
                        path.display()
                    )
                })
            }
        }
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => paths.push(path),
            Ok(_) => bail!(
                "{} is not a regular file; refusing to reclaim stores without reading it",
                path.display()
            ),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "{} cannot be resolved; refusing to reclaim stores without reading it",
                        path.display()
                    )
                })
            }
        }
    }
    paths.sort();
    Ok(paths)
}

/// Every `sandbox-v2` root any profile can place a store under: the built-in
/// root per agent config mount, plus the root of each `agent_config_dir` a
/// profile declares.
fn store_roots(app_dir: &Path, home: &Path) -> Result<Vec<PathBuf>> {
    let mut roots: BTreeSet<PathBuf> = BTreeSet::new();
    let tools = crate::session::config::container_config::agent_config_mount_tools();
    for tool in &tools {
        roots.extend(
            crate::session::config::container_config::sandbox_store_roots(tool, home, None),
        );
    }
    for path in registry_paths(app_dir)? {
        let profile = v027::profile_for_registry(app_dir, &path);
        let config = crate::session::config::profile_config::resolve_config_or_warn(&profile);
        for tool in &tools {
            let declared = config.session.agent_config_dir_for(tool, home);
            if declared.is_some() {
                roots.extend(
                    crate::session::config::container_config::sandbox_store_roots(
                        tool,
                        home,
                        declared.as_deref(),
                    ),
                );
            }
        }
    }
    Ok(roots.into_iter().collect())
}

fn plan_in(
    app_dir: &Path,
    also_owned: &[PathBuf],
    home: &Path,
    grace: std::time::Duration,
    container_exists: &v027::RunningProbe<'_>,
) -> Result<Plan> {
    let owned = owned_ids(app_dir, also_owned)?;
    let roots = store_roots(app_dir, home)?;
    let mut plan = Plan {
        owners: owned.len(),
        ..Plan::default()
    };
    for root in roots {
        if !root.exists() {
            continue;
        }
        plan.roots.push(root.clone());
        for child in v027::instance_children(&root)? {
            let id = child.to_string_lossy().into_owned();
            if owned.contains(&id) {
                continue;
            }
            let path = root.join(&child);
            match classify(app_dir, also_owned, &path, &id, grace, container_exists)? {
                Some(reason) => plan.preserved.push((path, reason)),
                None => {
                    let bytes = directory_bytes(&path);
                    plan.orphans.push(Orphan { id, path, bytes });
                }
            }
        }
    }
    Ok(plan)
}

/// `None` when the store may be removed. Mirrors v027's orphan gate: a path
/// that is not a plain directory says nothing about what it holds, and a
/// running container is still writing to it.
fn classify(
    app: &Path,
    also_owned: &[PathBuf],
    path: &Path,
    id: &str,
    grace: std::time::Duration,
    container_exists: &v027::RunningProbe<'_>,
) -> Result<Option<Preserved>> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("inspecting {}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Ok(Some(Preserved::Ambiguous));
    }
    if content_transition_pending(app, also_owned, id)? {
        return Ok(Some(Preserved::Transitioning));
    }
    let root = AnchoredDir::open(path)?;
    if !has_content_owner(app, also_owned, id, &root)? {
        return Ok(Some(Preserved::UnprovenContent));
    }
    if written_within(&metadata, grace) {
        return Ok(Some(Preserved::Recent));
    }
    if container_exists(id)? {
        return Ok(Some(Preserved::Retained));
    }
    Ok(None)
}

fn has_content_owner(
    app: &Path,
    also_owned: &[PathBuf],
    id: &str,
    root: &AnchoredDir,
) -> Result<bool> {
    for namespace in std::iter::once(app).chain(also_owned.iter().map(PathBuf::as_path)) {
        if content::owns_content_root(namespace, id, root)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn content_transition_pending(app: &Path, also_owned: &[PathBuf], id: &str) -> Result<bool> {
    for namespace in std::iter::once(app).chain(also_owned.iter().map(PathBuf::as_path)) {
        if content::has_pending_content(namespace, id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn remove_owned_store(app: &Path, also_owned: &[PathBuf], id: &str, path: &Path) -> Result<()> {
    if content_transition_pending(app, also_owned, id)? {
        bail!("native content transition is pending");
    }
    let root = AnchoredDir::open(path)?;
    let mut owned = false;
    for namespace in std::iter::once(app).chain(also_owned.iter().map(PathBuf::as_path)) {
        owned |= content::revoke_content_root(namespace, id, &root)?;
    }
    if !owned {
        bail!(
            "native content ownership changed; original preserved at {}",
            path.display()
        );
    }
    root.remove_contents()?;
    // rmdir never traverses a replacement root or removes its nonempty data.
    fs::remove_dir(path).with_context(|| format!("removing empty owned store {}", path.display()))
}

/// Whether `metadata` was modified inside `window`. An unreadable or
/// future-dated timestamp counts as recent: it is the arm that keeps the
/// store.
fn written_within(metadata: &fs::Metadata, window: std::time::Duration) -> bool {
    let Ok(modified) = metadata.modified() else {
        return true;
    };
    match std::time::SystemTime::now().duration_since(modified) {
        Ok(age) => age < window,
        Err(_) => true,
    }
}

fn reclaim_in(
    app_dir: &Path,
    also_owned: &[PathBuf],
    home: &Path,
    grace: std::time::Duration,
    container_exists: &v027::RunningProbe<'_>,
) -> Result<Outcome> {
    let plan = plan_in(app_dir, also_owned, home, grace, container_exists)?;
    let mut outcome = Outcome {
        plan,
        ..Outcome::default()
    };
    // Ownership is re-read: the pass holds the transition lock shared, so a
    // session created during it can publish its row, and a store that was
    // unclaimed at planning time may be claimed by the time we reach it.
    let owned = owned_ids(app_dir, also_owned)?;
    for orphan in &outcome.plan.orphans {
        // Per candidate, not once for the loop. v027's probe caches its
        // container listing until the liveness epoch moves, and removing an
        // earlier candidate can take a while, so a snapshot taken before the
        // first removal is stale by the last. v027 refreshes for the same
        // reason before it publishes.
        v027::refresh_liveness();
        if owned.contains(&orphan.id) {
            outcome
                .failures
                .push((orphan.path.clone(), "claimed since the scan".to_string()));
            continue;
        }
        // Re-classified against the path as it is now, with fresh container
        // evidence: the last thing standing between a swapped store, or one
        // whose container reappeared, and the pinned ownership-checked deletion.
        match classify(
            app_dir,
            also_owned,
            &orphan.path,
            &orphan.id,
            grace,
            container_exists,
        ) {
            Ok(None) => {}
            Ok(Some(reason)) => {
                outcome
                    .failures
                    .push((orphan.path.clone(), reason.label().to_string()));
                continue;
            }
            Err(error) => {
                outcome
                    .failures
                    .push((orphan.path.clone(), error.to_string()));
                continue;
            }
        }
        match remove_owned_store(app_dir, also_owned, &orphan.id, &orphan.path) {
            Ok(()) => {
                tracing::info!(target: "session.store",
                    "reclaimed orphan agent store {}", orphan.path.display());
                outcome.removed.push(orphan.clone());
            }
            Err(error) => outcome
                .failures
                .push((orphan.path.clone(), error.to_string())),
        }
    }
    Ok(outcome)
}

/// Bytes held by a directory tree, counting symlinks themselves rather than
/// what they point at.
fn directory_bytes(root: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        // Sizing is advisory, so a subtree that cannot be read is counted as
        // zero rather than failing the report. A store that cannot be read
        // also cannot be removed, and that failure is reported per store.
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            // `DirEntry::metadata` does not traverse symlinks.
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(entry.path());
            } else {
                total += metadata.len();
            }
        }
    }
    total
}

/// Remove the stores of one session being purged.
///
/// Returns the paths removed and the bytes they held. A session still on a
/// shared legacy store owns no per-instance directory to remove, and v027 may
/// be publishing the private one it will own, so it is left to the reclaim
/// pass.
pub(crate) fn remove_stores_for(
    instance: &crate::session::Instance,
    _config: &crate::session::Config,
) -> Result<(Vec<PathBuf>, u64)> {
    if instance.sandbox_store_generation
        < crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION
    {
        return Ok((Vec::new(), 0));
    }
    let home = dirs::home_dir().context("home directory unavailable for store removal")?;
    let config = crate::session::config::profile_config::resolve_config_or_warn(
        &instance.effective_profile(),
    );
    let Some(agent) = crate::session::config::container_config::resolve_active_agent(
        &instance.tool,
        Some(&instance.get_tool_command()),
        &config.session,
    ) else {
        return Ok((Vec::new(), 0));
    };
    let declared = config.session.agent_config_dir_for(&instance.tool, &home);
    let app = crate::session::get_app_dir()?;
    let other_namespaces = also_owned(&app);
    let mut removed = Vec::new();
    let mut freed = 0;
    for path in crate::session::config::container_config::sandbox_store_dirs(
        agent.name,
        &home,
        declared.as_deref(),
        &instance.id,
    )? {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => {
                tracing::warn!(target: "session.store",
                    "leaving agent store {}: not a plain directory", path.display());
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("inspecting {}", path.display()))
            }
        }
        let root = AnchoredDir::open(&path)?;
        if !has_content_owner(&app, &other_namespaces, &instance.id, &root)? {
            tracing::warn!(target: "session.store", path = %path.display(), "preserving sandbox original with unproven native content ownership");
            continue;
        }
        let bytes = directory_bytes(&path);
        remove_owned_store(&app, &other_namespaces, &instance.id, &path)?;
        freed += bytes;
        removed.push(path);
    }
    Ok((removed, freed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_rows(app: &Path, rows: &[&str]) {
        let ids: Vec<String> = rows
            .iter()
            .map(|id| format!(r#"{{"id":"{id}"}}"#))
            .collect();
        fs::write(app.join("sessions.json"), format!("[{}]", ids.join(","))).unwrap();
        super::super::purge_owners::initialize(app).unwrap();
    }

    fn unproven_store(home: &Path, id: &str, bytes: usize) -> PathBuf {
        let path = home.join(".claude").join("sandbox-v2").join(id);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(".credentials.json"), vec![b'x'; bytes]).unwrap();
        path
    }

    fn store(home: &Path, id: &str, bytes: usize) -> PathBuf {
        unproven_store(home, id, bytes)
    }

    fn owned_store(app: &Path, home: &Path, id: &str, bytes: usize) -> PathBuf {
        let path = unproven_store(home, id, bytes);
        content::certify_owned_test_root(app, id, &path).unwrap();
        path
    }

    /// Tests plant a store and reclaim it in the same millisecond, so the
    /// creation grace period is opted out of except where it is the subject.
    const NO_GRACE: std::time::Duration = std::time::Duration::ZERO;

    /// No container anywhere for this id.
    fn gone(_: &str) -> Result<bool> {
        Ok(false)
    }

    #[test]
    #[serial_test::serial]
    fn retained_purge_owners_protect_stores_across_namespaces() {
        for sibling in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let app = dir.path().join("app");
            let other = dir.path().join("other");
            let home = dir.path().join("home");
            fs::create_dir_all(&app).unwrap();
            fs::create_dir_all(&other).unwrap();
            let _isolation = crate::session::test_support::isolate_app_dir_at(&app);
            app_with_rows(&app, &[]);
            app_with_rows(&other, &[]);
            let owner_app = if sibling { &other } else { &app };
            let storage = crate::session::Storage::new_for_test_path(
                "default",
                owner_app.join("sessions.json"),
            );
            let row = crate::session::Instance::new("retained", home.to_str().unwrap());
            let protected = store(&home, &row.id, 40);
            let unclaimed = store(&home, "2222222222222222", 10);
            let _owner = super::super::purge_owners::PurgeOwner::record(
                &storage,
                &row,
                super::super::purge_owners::PurgeCapture::new(&row).unwrap(),
            )
            .unwrap();
            let namespaces = [other.clone()];

            reclaim_in(&app, &namespaces, &home, NO_GRACE, &gone).unwrap();
            assert!(
                protected.join(".credentials.json").exists(),
                "a retained purge owner lost its store (sibling={sibling})"
            );
            assert!(unclaimed.exists(), "unproven stores must be retained");

            let journal = owner_app.join(super::super::purge_owners::FILE_NAME);
            // A sibling journal that exists but does not parse is corruption:
            // the pass must refuse rather than reclaim on a guess.
            fs::write(&journal, b"{").unwrap();
            let unclaimed = store(&home, "2222222222222222", 10);
            assert!(reclaim_in(&app, &namespaces, &home, NO_GRACE, &gone).is_err());
            assert!(protected.join(".credentials.json").exists());
            assert!(unclaimed.join(".credentials.json").exists());

            // An absent sibling journal is the pre-v036 shape, not corruption:
            // that namespace never recorded a pending purge, so it holds none,
            // and the pass completes instead of failing the whole reclaim.
            fs::remove_file(&journal).unwrap();
            let unclaimed = store(&home, "3333333333333333", 10);
            reclaim_in(&app, &namespaces, &home, NO_GRACE, &gone).unwrap_or_else(|e| {
                panic!("an absent sibling journal must not fail the pass: {e:#}")
            });
            assert!(
                protected.join(".credentials.json").exists(),
                "a pass that succeeded must not have destroyed a live store"
            );
            assert!(unclaimed.exists(), "unproven stores stay retained");

            // Back to a healthy journal, so the last step still exercises the
            // retained-owner path on a store that exists.
            super::super::purge_owners::initialize(owner_app).unwrap();
            let protected = store(&home, &row.id, 40);
            reclaim_in(&app, &namespaces, &home, NO_GRACE, &gone).unwrap();
            assert!(
                protected.join(".credentials.json").exists(),
                "unproven store must remain once the sibling journal is healthy"
            );
        }
    }

    /// One pass over every kind of store (#3820): only the certified, unclaimed,
    /// containerless directory named like an instance id is removed. Claims count from
    /// every profile of both build namespaces, and a container under any runtime keeps
    /// its store.
    #[cfg(unix)]
    #[test]
    fn a_pass_removes_only_the_unclaimed_unattached_owned_store() {
        const MAIN: &str = "1111111111111111";
        const OTHER_PROFILE: &str = "2222222222222222";
        const SIBLING_BUILD: &str = "3333333333333333";
        const ORPHAN: &str = "4444444444444444";
        const LIVE: &str = "7777777777777777";
        const LINKED: &str = "8888888888888888";
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let sibling = dir.path().join("app-dev");
        let home = dir.path().join("home");
        let work = app.join("profiles").join("work");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        app_with_rows(&app, &[MAIN]);
        app_with_rows(&work, &[OTHER_PROFILE]);
        app_with_rows(&sibling, &[SIBLING_BUILD]);
        let claimed: Vec<PathBuf> = [MAIN, OTHER_PROFILE, SIBLING_BUILD]
            .iter()
            .map(|id| owned_store(&app, &home, id, 10))
            .collect();
        let orphan = owned_store(&app, &home, ORPHAN, 40);
        let live = owned_store(&app, &home, LIVE, 40);
        let target = dir.path().join("elsewhere");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep"), b"keep").unwrap();
        let root = home.join(".claude").join("sandbox-v2");
        let link = root.join(LINKED);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let staging = root.join(".v027-staging");
        fs::create_dir_all(&staging).unwrap();
        // LIVE has a container only under a runtime this build does not use.
        let probes: Vec<Box<v027::RunningProbe<'_>>> =
            vec![Box::new(|_| Ok(false)), Box::new(|id| Ok(id == LIVE))];
        let any = move |id: &str| any_retained(&probes, id);

        let outcome = reclaim_in(&app, &[sibling], &home, NO_GRACE, &any).unwrap();

        // One comparison, so a regression names every store it changed.
        let ids = |orphans: &[Orphan]| orphans.iter().map(|o| o.id.clone()).collect::<Vec<_>>();
        let mut preserved = outcome.plan.preserved.clone();
        preserved.sort_by(|a, b| a.0.cmp(&b.0));
        let paths: Vec<PathBuf> = claimed
            .iter()
            .chain([&orphan, &live, &link, &staging, &target.join("keep")])
            .cloned()
            .collect();
        let exists = |expect: bool| -> Vec<(PathBuf, bool)> {
            paths
                .iter()
                .map(|path| {
                    (
                        path.clone(),
                        if expect {
                            path != &orphan
                        } else {
                            path.exists()
                        },
                    )
                })
                .collect()
        };
        assert_eq!(
            (
                outcome.plan.owners,
                ids(&outcome.plan.orphans),
                outcome.plan.bytes(),
                preserved,
                ids(&outcome.removed),
                outcome.freed(),
                outcome.failures,
                exists(false),
            ),
            (
                3,
                vec![ORPHAN.to_string()],
                40,
                vec![
                    (live.clone(), Preserved::Retained),
                    (link.clone(), Preserved::Ambiguous)
                ],
                vec![ORPHAN.to_string()],
                40,
                Vec::new(),
                exists(true),
            )
        );
    }

    /// A registry that cannot be read, parsed, or resolved, or no registry at all, fails
    /// the pass (#3820): skipping it would make its sessions' stores look like orphans.
    /// Dangling symlinks stand in for unreadable files because tests may run as root.
    #[cfg(unix)]
    #[test]
    fn an_unusable_registry_aborts_the_pass_before_removing_anything() {
        type Plant = fn(&Path);
        let cases: &[(&str, Plant, &str)] = &[
            (
                "not an array",
                |app| {
                    fs::write(
                        app.join("profiles/work/sessions.json"),
                        r#"{"not":"an array"}"#,
                    )
                    .unwrap()
                },
                "session array",
            ),
            (
                "truncated",
                |app| fs::write(app.join("profiles/work/sessions.json"), "{").unwrap(),
                "sessions.json",
            ),
            (
                "row without id",
                |app| {
                    fs::write(
                        app.join("profiles/work/sessions.json"),
                        r#"[{"title":"no id"}]"#,
                    )
                    .unwrap()
                },
                "sessions.json",
            ),
            (
                "no registry",
                |app| fs::remove_file(app.join("sessions.json")).unwrap(),
                "refusing",
            ),
            (
                "dangling profile directory",
                |app| {
                    fs::remove_dir(app.join("profiles/work")).unwrap();
                    std::os::unix::fs::symlink(app.join("nowhere"), app.join("profiles/work"))
                        .unwrap();
                },
                "refusing",
            ),
            (
                "dangling registry file",
                |app| {
                    std::os::unix::fs::symlink(
                        app.join("nowhere"),
                        app.join("profiles/work/sessions.json"),
                    )
                    .unwrap();
                },
                "refusing",
            ),
        ];

        let mut failures = Vec::new();
        for (name, plant, cause) in cases {
            let dir = tempfile::tempdir().unwrap();
            let app = dir.path().join("app");
            let home = dir.path().join("home");
            fs::create_dir_all(app.join("profiles/work")).unwrap();
            app_with_rows(&app, &[]);
            let orphan = owned_store(&app, &home, "2222222222222222", 40);
            plant(&app);

            match reclaim_in(&app, &[], &home, NO_GRACE, &gone) {
                Ok(_) => failures.push(format!("{name}: the pass succeeded")),
                Err(error) if !error.chain().any(|c| c.to_string().contains(cause)) => {
                    failures.push(format!("{name}: {error:#}"))
                }
                Err(_) => {}
            }
            if !orphan.exists() {
                failures.push(format!("{name}: a store was removed despite the failure"));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn a_move_in_flight_blocks_the_pass_but_a_parked_session_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        fs::create_dir_all(&app).unwrap();
        // Archived and trashed rows keep their shared store until they are
        // started again, so this one is pending for as long as it exists.
        fs::write(
            app.join("sessions.json"),
            r#"[{"id":"1111111111111111","sandbox_info":{"enabled":true},"archived_at":"2026-01-01T00:00:00Z"}]"#,
        )
        .unwrap();

        guard(&app).expect("a parked pre-transition session must not block the pass");

        fs::write(
            app.join("sessions.json"),
            r#"[{"id":"1111111111111111","sandbox_info":{"enabled":true},"sandbox_store_transition_paths":[{"source":"/a","destination":"/b"}]}]"#,
        )
        .unwrap();

        assert!(guard(&app).is_err(), "a move in flight must block the pass");
    }

    /// Container preparation seeds the store before the session row is
    /// inserted, so a store written to moments ago may belong to a session
    /// being created right now rather than to no one.
    #[test]
    fn a_store_being_created_is_preserved_until_the_grace_period_lapses() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let home = dir.path().join("home");
        fs::create_dir_all(&app).unwrap();
        app_with_rows(&app, &[]);
        let seeding = owned_store(&app, &home, "2222222222222222", 40);

        let outcome =
            reclaim_in(&app, &[], &home, std::time::Duration::from_secs(600), &gone).unwrap();

        assert!(seeding.exists(), "a store being seeded was reclaimed");
        assert_eq!(
            outcome.plan.preserved,
            vec![(seeding, Preserved::Recent)],
            "and the report says why"
        );
    }

    /// A store unclaimed when the plan was made can be claimed by the time the
    /// pass reaches it: the transition lock is held shared precisely so that
    /// insert is not blocked, so the delete phase has to look again.
    #[test]
    fn a_store_claimed_after_the_scan_is_not_removed() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let home = dir.path().join("home");
        fs::create_dir_all(&app).unwrap();
        app_with_rows(&app, &[]);
        let path = owned_store(&app, &home, "2222222222222222", 40);

        // The probe runs between planning and deletion, which is where a
        // concurrent `aoe add` would publish its row.
        let claim_on_probe = |_: &str| {
            app_with_rows(&app, &["2222222222222222"]);
            Ok(false)
        };
        let outcome = reclaim_in(&app, &[], &home, NO_GRACE, &claim_on_probe).unwrap();

        assert!(path.exists(), "a store claimed mid-pass was reclaimed");
        assert!(outcome.removed.is_empty());
    }

    /// A container of a runtime this build's config does not name still holds
    /// the store it has mounted, so every runtime is asked and any one of them
    /// saying live is enough.
    #[test]
    fn liveness_is_the_union_of_every_runtime_asked() {
        let quiet: Box<v027::RunningProbe<'_>> = Box::new(|_| Ok(false));
        let busy: Box<v027::RunningProbe<'_>> = Box::new(|_| Ok(true));
        let angry: Box<v027::RunningProbe<'_>> =
            Box::new(|_| Err(anyhow::anyhow!("runtime exploded")));

        assert!(!any_retained(&[], "1111111111111111").unwrap());
        assert!(!any_retained(std::slice::from_ref(&quiet), "1111111111111111").unwrap());
        assert!(any_retained(&[quiet, busy, angry], "1111111111111111").unwrap());

        let angry: Box<v027::RunningProbe<'_>> =
            Box::new(|_| Err(anyhow::anyhow!("runtime exploded")));
        assert!(
            any_retained(&[angry], "1111111111111111").is_err(),
            "a real fault must fail the pass, not read as quiescent"
        );
    }

    /// The batch listing is read for presence, not liveness. A stopped
    /// container is listed, and the migration's own probe answers `Some(false)`
    /// for it and short-circuits before the existence fallback; reading the
    /// listing that way here would let every ordinary stopped container's
    /// store be reclaimed out from under a restart.
    ///
    /// Drives the composed probe with an injected listing rather than a final
    /// boolean, which is the layer the bug lived in.
    #[test]
    fn a_listed_stopped_container_counts_as_present() {
        use crate::containers::{ContainerState, DockerContainer};

        let id = "2222222222222222";
        let listed = |state: ContainerState| {
            let probe = presence_probe(
                move || {
                    let mut states = std::collections::HashMap::new();
                    states.insert(DockerContainer::generate_name(id), state);
                    states
                },
                // Would report the container absent. Reaching it at all for a
                // listed container is the defect.
                |_| Ok((false, false)),
                false,
            );
            probe(id).unwrap()
        };

        for state in [
            ContainerState::Exited,
            ContainerState::Created,
            ContainerState::Dead,
            ContainerState::Running,
            ContainerState::Paused,
            ContainerState::Restarting,
            ContainerState::Other,
        ] {
            v027::refresh_liveness();
            assert!(listed(state), "{state:?} was read as absent");
        }

        // Not listed at all: only then does the fallback decide, and it is the
        // one answer that can distinguish absent from unanswerable.
        v027::refresh_liveness();
        let absent = presence_probe(
            std::collections::HashMap::new,
            |_| Ok((false, false)),
            false,
        );
        assert!(!absent(id).unwrap());
        v027::refresh_liveness();
        let unanswerable =
            presence_probe(std::collections::HashMap::new, |_| Ok((true, true)), false);
        assert!(
            unanswerable(id).unwrap(),
            "an unreachable runtime must keep the store"
        );
    }

    /// `remove_stores_for` must not follow a symlink out of the store root.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn purging_wrapper_store_removes_owned_data_without_following_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(dir.path());
        let target = dir.path().join("elsewhere");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep"), b"keep").unwrap();
        let mut instance = crate::session::Instance::new("t", "/tmp/p");
        instance.command = "claude-wrapper".into();
        let root = dir.path().join(".claude").join("sandbox-v2");
        fs::create_dir_all(&root).unwrap();
        let link = root.join(&instance.id);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        instance.sandbox_store_generation =
            crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION;

        let (removed, freed) =
            remove_stores_for(&instance, &crate::session::Config::default()).unwrap();

        assert!(removed.is_empty(), "{removed:?}");
        assert_eq!(freed, 0);
        assert!(link.exists(), "the symlink was removed");
        assert!(
            target.join("keep").exists(),
            "the symlink target was followed"
        );
        fs::remove_file(&link).unwrap();
        fs::create_dir(&link).unwrap();
        fs::write(link.join("owned"), b"owned").unwrap();
        content::certify_owned_test_root(
            &crate::session::get_app_dir().unwrap(),
            &instance.id,
            &link,
        )
        .unwrap();
        let (removed, _) =
            remove_stores_for(&instance, &crate::session::config::Config::default()).unwrap();
        assert_eq!(removed, vec![link.clone()]);
        assert!(!link.exists());
        assert_eq!(fs::read(target.join("keep")).unwrap(), b"keep");
    }

    /// A declaration supersedes the bundled OMP listing, but the tool keeps the
    /// identity its own contract names: the declaration's command still owns
    /// OMP's store, `agent_execution_as` still names it, and purge still
    /// reaches the certified store.
    #[test]
    #[serial_test::serial]
    fn declared_omp_keeps_the_identity_its_stores_and_wrappers_resolve() {
        let dir = tempfile::tempdir().unwrap();
        // Declared first so it reloads after the app directory is restored.
        let _reload = crate::plugin::ReloadRegistryOnDrop;
        let _app = crate::session::test_support::isolate_app_dir_at(dir.path());
        crate::session::test_support::install_omp_takeover("omp-next");
        let resolve =
            |tool: &str, command: &str, session: &crate::session::config::SessionConfig| {
                crate::session::config::container_config::resolve_active_agent(
                    tool,
                    Some(command),
                    session,
                )
                .map(|agent| agent.name)
            };
        let default = crate::session::config::SessionConfig::default();
        assert_eq!(resolve("omp", "omp-next", &default), Some("omp"));
        let mut wrapper = crate::session::config::SessionConfig::default();
        wrapper
            .agent_execution_as
            .insert("wrapper".into(), "omp".into());
        wrapper
            .agent_config_dir
            .insert("wrapper".into(), "~/.wrapper".into());
        assert_eq!(resolve("wrapper", "wrapper-next", &wrapper), Some("omp"));

        let mut instance = crate::session::Instance::new("t", "/tmp/p");
        instance.tool = "omp".into();
        instance.command = "omp-next".into();
        instance.sandbox_info = Some(crate::session::SandboxInfo {
            provider: None,
            enabled: true,
            container_id: None,
            image: "test:latest".into(),
            container_name: "aoe-sandbox-omp-takeover".into(),
            extra_env: None,
            custom_instruction: None,
            container_workdir: None,
            before_start_env: Vec::new(),
            before_start_hook_env: Vec::new(),
            workspace_root_identity: None,
        });
        instance.sandbox_store_generation =
            crate::session::config::container_config::CURRENT_SANDBOX_STORE_GENERATION;
        // Real admission, not a hand-made certificate: the takeover must not
        // block the store the tool's own identity owns.
        drop(
            crate::migrations::v033_isolate_sandbox_content::admit_fresh_instance(&instance)
                .expect("an approved takeover must still admit omp's own store"),
        );
        let store = dir
            .path()
            .join(".omp")
            .join("sandbox-v2")
            .join(&instance.id);
        assert!(store.exists(), "admission must create the isolated store");
        let (removed, _) =
            remove_stores_for(&instance, &crate::session::config::Config::default()).unwrap();
        assert_eq!(removed, vec![store.clone()]);
        assert!(!store.exists(), "the certified store was left behind");
    }

    /// Removing one store takes time, and a container for a later candidate
    /// can appear while it happens. Evidence has to be re-taken per candidate,
    /// not once for the loop.
    #[test]
    fn a_candidate_whose_container_appears_mid_pass_survives() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let home = dir.path().join("home");
        fs::create_dir_all(&app).unwrap();
        app_with_rows(&app, &[]);
        let first = owned_store(&app, &home, "2222222222222222", 40);
        let second = owned_store(&app, &home, "3333333333333333", 40);

        // Stands in for a container coming up during the first removal: both
        // stores are unattached while the plan is made, and the second gains a
        // container the moment the first is gone.
        let gate = first.clone();
        let appears = move |_: &str| Ok(!gate.exists());

        let outcome = reclaim_in(&app, &[], &home, NO_GRACE, &appears).unwrap();

        assert!(!first.exists(), "the first orphan should still be removed");
        assert!(
            second.exists(),
            "a store whose container appeared mid-pass was removed"
        );
        assert_eq!(
            outcome.plan.orphans.len(),
            2,
            "both were candidates when the plan was made"
        );
        assert_eq!(outcome.removed.len(), 1);
    }

    #[test]
    #[serial_test::serial]
    fn session_removal_preserves_uncertified_original() {
        let directory = tempfile::tempdir().unwrap();
        let _environment = crate::session::test_support::isolate_app_dir_at(directory.path());
        let home = dirs::home_dir().unwrap();
        let mut instance =
            crate::session::Instance::new("original", directory.path().to_str().unwrap());
        instance.tool = "claude".into();
        instance.detect_as = "claude".into();
        instance.sandbox_store_generation = 2;
        let root = unproven_store(&home, &instance.id, 0);
        fs::create_dir_all(root.join("projects")).unwrap();
        fs::write(
            root.join("projects/original.jsonl"),
            b"UNCERTIFIED_ORIGINAL_CONTEXT",
        )
        .unwrap();
        remove_stores_for(&instance, &crate::session::Config::default()).unwrap();
        assert_eq!(
            fs::read(root.join("projects/original.jsonl")).unwrap(),
            b"UNCERTIFIED_ORIGINAL_CONTEXT"
        );
    }

    /// Neither an unproven store nor an owned one whose ownership was revoked mid-deletion
    /// may be reclaimed: both hold native context aoe cannot prove it created.
    #[test]
    fn a_pass_preserves_stores_without_certified_ownership() {
        type Setup = fn(&Path, &Path) -> PathBuf;
        let cases: [(&str, Setup); 2] = [
            ("projects/original.jsonl", |_, home| {
                unproven_store(home, "4444444444444444", 0)
            }),
            ("new-native-context", |app, home| {
                let id = "6666666666666666";
                let root = owned_store(app, home, id, 0);
                let anchor = AnchoredDir::open(&root).unwrap();
                content::revoke_content_root(app, id, &anchor).unwrap();
                root
            }),
        ];
        for (file, setup) in cases {
            let directory = tempfile::tempdir().unwrap();
            let app = directory.path().join("app");
            let home = directory.path().join("home");
            fs::create_dir_all(&app).unwrap();
            app_with_rows(&app, &[]);
            let path = setup(&app, &home).join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"UNCERTIFIED_CONTEXT").unwrap();
            reclaim_in(&app, &[], &home, NO_GRACE, &gone).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"UNCERTIFIED_CONTEXT", "{file}");
        }
    }

    #[test]
    fn replacement_after_the_final_probe_preserves_the_new_original() {
        let directory = tempfile::tempdir().unwrap();
        let app = directory.path().join("app");
        let home = directory.path().join("home");
        fs::create_dir_all(&app).unwrap();
        app_with_rows(&app, &[]);
        let root = owned_store(&app, &home, "5555555555555555", 0);
        let retired = directory.path().join("retired");
        let calls = std::cell::Cell::new(0);
        let probe = |_: &str| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                fs::rename(&root, &retired)?;
                fs::create_dir_all(root.join("projects"))?;
                fs::write(
                    root.join("projects/original.jsonl"),
                    b"REPLACEMENT_ORIGINAL",
                )?;
            }
            Ok(false)
        };
        let outcome = reclaim_in(&app, &[], &home, NO_GRACE, &probe).unwrap();
        assert_eq!(
            fs::read(root.join("projects/original.jsonl")).unwrap(),
            b"REPLACEMENT_ORIGINAL"
        );
        assert!(outcome.removed.is_empty());
    }
}
