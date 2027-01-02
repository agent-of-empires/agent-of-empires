//! Update-availability checks for installed external plugins.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::execution::Budget;
use super::fetch::FetchedPlugin;
use super::install::{
    FallbackVersionMismatch, FeaturedReleaseResolution, ReservedNamespaceRefusal,
};
use super::lockfile::{LockedPlugin, Lockfile};
use super::source::PluginSource;
use crate::session::Config;
use crate::update::UPDATE_CHECK_INTERVAL_HOURS;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub id: String,
    pub source: String,
    pub installation_id: Option<String>,
    /// Supplied in API responses. On disk, `Entry` owns the timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<crate::time::Timestamp>,
    pub current: String,
    pub available: Option<String>,
    pub needs_update: bool,
    pub error: Option<String>,
}

/// An update worth telling the user about, and the version a dismissal is keyed on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUpdate {
    pub id: String,
    /// The install source the version came from. Another source under the same
    /// id is not dismissed by it.
    pub source: String,
    pub version: String,
}

/// The last judged check of each plugin, shared by the Daemon and every Client.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Cache {
    build: String,
    entries: BTreeMap<String, Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    checked_at: crate::time::Timestamp,
    /// The installed publication the verdict was judged against.
    installed: String,
    /// Legacy commit-only entries keep their verdict and age, but cannot skip a fetch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    candidate: Option<CandidateKey>,
    status: UpdateStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CandidateKey {
    commit: String,
    /// A release asset is looked up under the selected tag, not the commit.
    reference: String,
    /// Fallback requires this exact manifest version; ordinary latest does not.
    expected_version: Option<String>,
}

/// Reaching a verdict controls check cadence, even if it cannot be reused.
enum CandidateReview {
    Unreached,
    Judged,
    Reusable(CandidateKey),
}

impl Entry {
    fn into_status(self) -> UpdateStatus {
        UpdateStatus {
            checked_at: Some(self.checked_at),
            ..self.status
        }
    }
}

struct Target<'a> {
    id: &'a str,
    source: &'a str,
}

/// Checks every installed external plugin and reports whether the result was saved.
pub async fn check_now(
    shutdown: &CancellationToken,
    save: bool,
) -> anyhow::Result<(Vec<UpdateStatus>, bool)> {
    check_all(shutdown, true, save).await
}

/// Standalone CLI check, without Daemon cancellation or a shared cache write.
pub async fn outdated_unsaved() -> anyhow::Result<Vec<UpdateStatus>> {
    Ok(check_now(&CancellationToken::new(), false).await?.0)
}

/// Probes non-local plugins whose checks are missing or older than the update interval.
pub async fn refresh_stale(shutdown: &CancellationToken) {
    if let Err(error) = check_all(shutdown, false, true).await {
        tracing::warn!(target: "plugin.install", "could not refresh plugin updates: {error:#}");
    }
}

fn step_budget(shutdown: &CancellationToken) -> Budget {
    Budget::lasting(super::CHECK_BUDGET).stopped_by(shutdown)
}

fn targets(config: &Config) -> impl Iterator<Item = Target<'_>> {
    config.plugins.iter().filter_map(|(id, plugin)| {
        Some(Target {
            id,
            source: plugin.source.as_deref()?,
        })
    })
}

/// `force` judges every plugin now, release assets included.
async fn check_all(
    shutdown: &CancellationToken,
    force: bool,
    save: bool,
) -> anyhow::Result<(Vec<UpdateStatus>, bool)> {
    if shutdown.is_cancelled() {
        return Ok((Vec::new(), false));
    }
    // Read from disk rather than the registry, which may miss another process's install.
    let config = Config::load()?;
    let lock = Lockfile::load();
    let mut cache = load_cache();
    let now = crate::time::Timestamp::now();
    let max_age = crate::time::Duration::hours(UPDATE_CHECK_INTERVAL_HOURS as i64);
    let mut out = Vec::new();
    let mut entries = BTreeMap::new();
    for target in targets(&config) {
        if shutdown.is_cancelled() {
            return Ok((Vec::new(), false));
        }
        // Periodic checks do not walk local source trees. The merge retains valid manual checks.
        if !force
            && matches!(
                PluginSource::parse(target.source),
                Ok(PluginSource::Local(_))
            )
        {
            continue;
        }
        let installed = lock.as_ref().ok().and_then(|l| installed(l, target.id));
        let previous = cache
            .entries
            .remove(target.id)
            .filter(|e| e.matches(target.source, installed.as_deref()));
        let status = match previous {
            Some(entry) if !force && now - entry.checked_at < max_age => {
                out.push(UpdateStatus {
                    checked_at: Some(entry.checked_at),
                    ..entry.status.clone()
                });
                entries.insert(target.id.to_owned(), entry);
                continue;
            }
            previous => {
                // A forced or failed check judges the candidate again.
                let known = previous.as_ref().filter(|e| {
                    // An offered update is judged again: its release can change
                    // under the same tag.
                    !force && e.status.error.is_none() && e.status.available.is_none()
                });
                let Some((status, review)) =
                    check_one(&target, lock.as_ref(), known, force, shutdown).await
                else {
                    return Ok((Vec::new(), false));
                };
                if let Some(entry) = settle(previous, &status, review, installed, now) {
                    entries.insert(target.id.to_owned(), entry);
                }
                status
            }
        };
        out.push(UpdateStatus {
            checked_at: Some(now),
            ..status
        });
    }
    if shutdown.is_cancelled() {
        return Ok((Vec::new(), false));
    }
    let saved = save && lock.is_ok() && merge_and_save(entries, shutdown)?;
    if shutdown.is_cancelled() && !saved {
        return Ok((Vec::new(), false));
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((out, saved))
}

/// Saves this run's entries without overwriting a newer one another process
/// saved meanwhile.
fn merge_and_save(
    mut entries: BTreeMap<String, Entry>,
    shutdown: &CancellationToken,
) -> anyhow::Result<bool> {
    if shutdown.is_cancelled() {
        return Ok(false);
    }
    // Held from the read to the write; released when dropped.
    let _lock = match lock_cache() {
        Ok(lock) => lock,
        Err(e) => {
            tracing::warn!(target: "plugin.install", "not saving the plugin update cache: {e:#}");
            return Ok(false);
        }
    };
    let config = Config::load()?;
    let lockfile = Lockfile::load()?;
    let still_installed = |id: &str, entry: &Entry| {
        config
            .plugins
            .get(id)
            .and_then(|plugin| plugin.source.as_deref())
            .is_some_and(|source| entry.matches(source, installed(&lockfile, id).as_deref()))
    };
    entries.retain(|id, entry| still_installed(id, entry));
    for (id, stored) in load_cache().entries {
        let newer = entries
            .get(&id)
            .is_none_or(|e| e.checked_at < stored.checked_at);
        if newer && still_installed(&id, &stored) {
            entries.insert(id, stored);
        }
    }
    Ok(!shutdown.is_cancelled()
        && save_cache(&Cache {
            build: build_key(),
            entries,
        }))
}

fn lock_cache() -> anyhow::Result<std::fs::File> {
    let file = std::fs::File::create(cache_path()?.with_extension("lock"))?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

/// What a check leaves in the cache. A candidate that was judged, even as a
/// failure, waits for the next interval; a check that never got that far keeps
/// the old verdict and its age, so the next tick retries.
fn settle(
    previous: Option<Entry>,
    status: &UpdateStatus,
    review: CandidateReview,
    installed: Option<String>,
    now: crate::time::Timestamp,
) -> Option<Entry> {
    match installed {
        Some(installed)
            if status.error.is_none() || !matches!(review, CandidateReview::Unreached) =>
        {
            Some(Entry {
                checked_at: now,
                installed,
                candidate: match review {
                    CandidateReview::Reusable(key) => Some(key),
                    _ => None,
                },
                status: status.clone(),
            })
        }
        _ => previous,
    }
}

/// The cached entries that still describe what is installed. No network.
fn current_entries(config: &Config, lock: &Lockfile) -> Vec<Entry> {
    let mut cache = load_cache();
    targets(config)
        .filter_map(|t| {
            let installed = installed(lock, t.id);
            cache
                .entries
                .remove(t.id)
                .filter(|e| e.matches(t.source, installed.as_deref()))
        })
        .collect()
}

fn statuses(entries: Vec<Entry>) -> Vec<UpdateStatus> {
    let mut out: Vec<UpdateStatus> = entries.into_iter().map(Entry::into_status).collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// What the Daemon tells a Client about the cached checks.
#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub updates: Vec<UpdateStatus>,
    /// The updates to announce: none with checks off, none the user dismissed.
    pub pending: Vec<PendingUpdate>,
    /// The oldest of the checks, so "checked" never claims more than is true.
    pub checked_at: Option<crate::time::Timestamp>,
}

/// One read of the cache, so a concurrent save cannot mix two results.
pub fn snapshot() -> anyhow::Result<Snapshot> {
    let config = Config::load()?;
    let entries = current_entries(&config, &Lockfile::load()?);
    let checked_at = entries.iter().map(|e| e.checked_at).min();
    let updates = statuses(entries);
    let pending = if config.updates.update_check_mode.is_enabled() {
        announce(updates.clone(), &config.app_state.dismissed_plugin_updates)
    } else {
        Vec::new()
    };
    Ok(Snapshot {
        updates,
        pending,
        checked_at,
    })
}

fn announce(
    statuses: Vec<UpdateStatus>,
    dismissed: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<PendingUpdate> {
    statuses
        .into_iter()
        .filter(|s| s.needs_update)
        // A local source only ever reports "modified", which is not a new version.
        .filter(|s| !matches!(PluginSource::parse(&s.source), Ok(PluginSource::Local(_))))
        .filter_map(|s| {
            let version = s.available?;
            let seen = dismissed
                .get(&s.id)
                .is_some_and(|all| all.contains(&dismissal(&s.source, &version)));
            (!seen).then_some(PendingUpdate {
                id: s.id,
                source: s.source,
                version,
            })
        })
        .collect()
}

/// The stored form of a dismissal: the same version from another source is news.
fn dismissal(source: &str, version: &str) -> String {
    format!("{source} {version}")
}

/// What a notice calls a fetched candidate: the commit for a ref-tracked
/// source, else its version.
pub(super) fn notice_version(source: &str, version: &str, commit: Option<&str>) -> String {
    match (PluginSource::parse(source), commit) {
        (
            Ok(PluginSource::Github {
                reference: Some(_), ..
            }),
            Some(commit),
        ) => short(commit),
        _ => version.to_string(),
    }
}

/// Stops announcing these versions; a newer one is announced again. Only adds,
/// so a late dismissal of an older version never restores a newer notice.
pub fn dismiss(updates: &[PendingUpdate]) -> anyhow::Result<()> {
    crate::session::update_app_state(|state| -> anyhow::Result<()> {
        // Read under the lock: a late write for a replaced source must not
        // land over its successor's dismissal.
        let config = Config::load()?;
        let current = updates.iter().filter(|u| {
            config.plugins.get(&u.id).and_then(|p| p.source.as_deref()) == Some(u.source.as_str())
        });
        for update in current {
            state
                .dismissed_plugin_updates
                .entry(update.id.clone())
                .or_default()
                .insert(dismissal(&update.source, &update.version));
        }
        Ok(())
    })?
}

/// The line a CLI command appends after its output, like the AoE update notice.
/// `how` names where to act, which depends on the Daemon the command used.
pub fn notice(pending: &[PendingUpdate], how: &str) -> Option<String> {
    if pending.is_empty() {
        return None;
    }
    let ids: Vec<&str> = pending.iter().map(|u| u.id.as_str()).collect();
    let mut ids = ids.join(", ");
    // They can come from a remote Daemon.
    ids.retain(|c| !c.is_control());
    Some(format!("\n💡 Plugin updates: {ids} ({how})\n"))
}

impl Entry {
    fn matches(&self, source: &str, installed: Option<&str>) -> bool {
        self.status.source == source && installed == Some(self.installed.as_str())
    }
}

fn installed(lock: &Lockfile, id: &str) -> Option<String> {
    lock.get(id).map(LockedPlugin::identity)
}

fn cache_path() -> anyhow::Result<std::path::PathBuf> {
    Ok(crate::session::get_app_dir()?.join("plugin_update_cache.json"))
}

/// The version and the featured pins: a source build can change one without the other.
fn build_key() -> String {
    use sha2::Digest;
    let pins = super::fetch::sha256_label(&sha2::Sha256::digest(super::featured::EMBEDDED));
    format!("{} {pins}", env!("CARGO_PKG_VERSION"))
}

/// A cache from another AoE build is void: its featured index pins other releases.
fn load_cache() -> Cache {
    cache_path()
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|content| serde_json::from_str::<Cache>(&content).ok())
        .filter(|cache| cache.build == build_key())
        .unwrap_or_default()
}

fn save_cache(cache: &Cache) -> bool {
    let saved = cache_path()
        .and_then(|path| crate::session::atomic_write(&path, &serde_json::to_vec_pretty(cache)?));
    if let Err(e) = &saved {
        tracing::warn!(target: "plugin.install", "failed to save the plugin update cache: {e:#}");
    }
    saved.is_ok()
}

async fn check_one(
    target: &Target<'_>,
    lock: Result<&Lockfile, &anyhow::Error>,
    known: Option<&Entry>,
    with_binary: bool,
    shutdown: &CancellationToken,
) -> Option<(UpdateStatus, CandidateReview)> {
    if shutdown.is_cancelled() {
        return None;
    }
    let lock = match lock {
        Ok(lock) => lock,
        Err(e) => {
            return Some((
                failure(target, None, format!("reading plugins.lock: {e:#}")),
                CandidateReview::Unreached,
            ));
        }
    };
    let Some(locked) = lock.get(target.id) else {
        let message = format!(
            "no lockfile entry for {}; reinstall to record one",
            target.id
        );
        return Some((failure(target, None, message), CandidateReview::Unreached));
    };

    let source = PluginSource::parse(target.source);
    // A branch-tracked plugin reports commits on both sides; every other source
    // reports its manifest version.
    let current = match &source {
        Ok(PluginSource::Github {
            reference: Some(_), ..
        }) => locked
            .resolved_commit
            .as_deref()
            .map_or_else(|| locked.version.clone(), short),
        _ => locked.version.clone(),
    };
    let mut review = CandidateReview::Unreached;
    let available = match source {
        Ok(source @ PluginSource::Github { .. }) => {
            github_available(
                target,
                &source,
                locked,
                known,
                with_binary,
                &mut review,
                shutdown,
            )
            .await
        }
        Ok(PluginSource::Local(path)) => local_available(&path, locked, shutdown).await,
        Err(e) => Err(format!("unparseable source {:?}: {e:#}", target.source)),
    };
    if shutdown.is_cancelled() {
        return None;
    }
    let status = match available {
        Ok(available) => UpdateStatus {
            id: target.id.to_owned(),
            source: target.source.to_owned(),
            installation_id: Some(locked.identity()),
            checked_at: None,
            current,
            needs_update: available.is_some(),
            available,
            error: None,
        },
        Err(msg) => failure(target, Some(locked), msg),
    };
    Some((status, review))
}

fn failure(target: &Target<'_>, locked: Option<&LockedPlugin>, msg: String) -> UpdateStatus {
    tracing::warn!(target: "plugin.install", plugin = %target.id, error = %msg, "plugin update check failed");
    UpdateStatus {
        id: target.id.to_owned(),
        source: target.source.to_owned(),
        installation_id: locked.map(LockedPlugin::identity),
        checked_at: None,
        current: String::new(),
        available: None,
        needs_update: false,
        error: Some(crate::logging::redact(&msg)),
    }
}

async fn github_available(
    target: &Target<'_>,
    source: &PluginSource,
    locked: &LockedPlugin,
    known: Option<&Entry>,
    with_binary: bool,
    review: &mut CandidateReview,
    shutdown: &CancellationToken,
) -> Result<Option<String>, String> {
    let PluginSource::Github {
        owner,
        repo,
        reference,
    } = source
    else {
        return Ok(None);
    };
    let Some(url) = source.github_clone_url() else {
        return Err("github source without a clone url".to_string());
    };
    let Some(current_commit) = locked.resolved_commit.clone() else {
        return Err("lockfile has no resolved commit".to_string());
    };
    // The manifest version is authoritative, so a release tag only serves as
    // the ref to fetch; never decode it as a version.
    let (target_ref, resolved_remote, expected_version) = match reference {
        Some(reference) => (reference.clone(), None, None),
        None => {
            let Some(latest_tag) = step_budget(shutdown)
                .network(super::fetch::latest_release_tag(owner, repo))
                .await
                .map_err(|e| format!("{e:#}"))?
            else {
                return Ok(None);
            };
            match super::install::resolve_featured_update_tag(
                target.id,
                source,
                &latest_tag,
                Some(&locked.version),
                false,
                None,
                step_budget(shutdown),
            )
            .await
            .map_err(|e| format!("{e:#}"))?
            {
                FeaturedReleaseResolution::NoNewerPinned => return Ok(None),
                FeaturedReleaseResolution::UseTag {
                    tag,
                    resolved_commit,
                    expected_version,
                    ..
                } => (tag, resolved_commit, expected_version),
            }
        }
    };
    let remote = match resolved_remote {
        Some(remote) => remote,
        None => {
            let probe = target_ref.clone();
            let probe_budget = step_budget(shutdown);
            tokio::task::spawn_blocking(move || {
                super::fetch::ls_remote(&url, Some(&probe), &probe_budget)
            })
            .await
            .map_err(|e| format!("ls-remote task failed: {e}"))?
            .map_err(|e| format!("{e:#}"))?
        }
    };
    if remote.eq_ignore_ascii_case(&current_commit) {
        return Ok(None);
    }
    let mut key = CandidateKey {
        commit: remote,
        reference: target_ref,
        expected_version,
    };
    if known.and_then(|entry| entry.candidate.as_ref()) == Some(&key) {
        *review = CandidateReview::Reusable(key);
        return Ok(None);
    }

    let candidate = PluginSource::Github {
        owner: owner.clone(),
        repo: repo.clone(),
        reference: Some(key.reference.clone()),
    };
    let budget = step_budget(shutdown);
    budget.check_shutdown().map_err(|e| format!("{e:#}"))?;
    let operation = super::install::begin_operation().map_err(|e| format!("{e:#}"))?;
    let fetched = if with_binary {
        super::fetch::fetch_within(&candidate, Some(operation), budget).await
    } else {
        super::fetch::fetch_source(&candidate, Some(operation), budget).await
    };
    let mut fetched = fetched.map_err(|e| {
        // A refusal advances the check timestamp but gives us no verified commit.
        if e.is::<super::fetch::Rejected>() {
            *review = CandidateReview::Judged;
        }
        format!("{e:#}")
    })?;
    if shutdown.is_cancelled() {
        fetched.cleanup().await.map_err(|e| format!("{e:#}"))?;
        return Err(super::execution::Cancelled.to_string());
    }
    let version = candidate_version(target, &fetched, key.expected_version.as_deref());
    let asset = (!with_binary)
        .then(|| super::fetch::ReleaseAsset::of(&fetched))
        .flatten();
    // The ref may have moved since the probe. Report and cache only the commit
    // that was actually fetched under this ref and checked against this pin.
    key.commit = fetched
        .resolved_commit
        .take()
        .expect("GitHub checkout commit");
    fetched.cleanup().await.map_err(|e| format!("{e:#}"))?;
    let downloadable = match asset {
        Some(asset) => step_budget(shutdown)
            .network(asset.exists())
            .await
            .map_err(|e| format!("{e:#}"))?,
        None => true,
    };
    *review = CandidateReview::Judged;
    // An error, so the verdict is not reused: assets can arrive after the tag.
    if !downloadable {
        return Err("the release has no asset for this platform yet".to_string());
    }
    let available = version.map_err(|e| format!("{e:#}"))?.and_then(|version| {
        let moved = !key.commit.eq_ignore_ascii_case(&current_commit);
        match reference {
            Some(_) => moved.then(|| short(&key.commit)),
            None => release_is_newer(&version, &locked.version, moved).then_some(version),
        }
    });
    if available.is_none() {
        *review = CandidateReview::Reusable(key);
    }
    Ok(available)
}

/// Whether the fetched release is an update of the locked one. A manifest may
/// declare a partial version (`1.0`), which installs and updates fine, so it is
/// padded to semver first. A pair semver still cannot order compares
/// numerically, or falls back to the commit, which must have moved.
fn release_is_newer(version: &str, locked_version: &str, commit_moved: bool) -> bool {
    super::featured::version_ordering(version, locked_version)
        .map_or(commit_moved, |ord| ord.is_gt())
}

/// The fetched candidate's version, or `None` when the update path would refuse
/// it: an uninstallable candidate is not an update, and not a check error.
fn candidate_version(
    target: &Target<'_>,
    fetched: &FetchedPlugin,
    expected_version: Option<&str>,
) -> anyhow::Result<Option<String>> {
    anyhow::ensure!(
        fetched.manifest.id.as_str() == target.id,
        "source now resolves to plugin {:?}, not {}",
        fetched.manifest.id.as_str(),
        target.id
    );
    match super::install::review_update_candidate(fetched, false, expected_version) {
        Ok(_) => Ok(Some(fetched.manifest.version.clone())),
        Err(error)
            if error.is::<ReservedNamespaceRefusal>() || error.is::<FallbackVersionMismatch>() =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

async fn local_available(
    path: &std::path::Path,
    locked: &LockedPlugin,
    shutdown: &CancellationToken,
) -> Result<Option<String>, String> {
    let pinned = locked.tree_hash.clone();
    let probe = path.to_path_buf();
    let shutdown = shutdown.clone();
    let rehash = tokio::task::spawn_blocking(move || {
        super::integrity::tree_hash_interruptible(&probe, || shutdown.is_cancelled())
    })
    .await;
    match rehash {
        Ok(Ok(hash)) => {
            let needs = !pinned.is_empty() && hash != pinned;
            Ok(needs.then(|| "modified".to_string()))
        }
        Ok(Err(e)) => Err(format!("re-hashing {}: {e:#}", path.display())),
        Err(e) => Err(format!("hash task failed: {e}")),
    }
}

fn short(commit: &str) -> String {
    commit.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_partial_version_is_ordered_against_full_semver() {
        for (version, locked, newer) in [
            ("1.9.0+build.42", "2.0", false),
            ("2.0.0+build.42", "2.0", false),
            ("2.0.0-rc.1", "2.0", false),
            ("2.1.0+build.42", "2.0", true),
            ("2.0", "1.9.0+build.42", true),
            ("2.0", "2.0.0-rc.1", true),
            ("2", "2.0.1-rc.1", false),
            ("1.2.2+build.1", "1.2.3.0", false),
            ("1.2.4+build.1", "1.2.3.0", true),
        ] {
            for commit_moved in [true, false] {
                assert_eq!(
                    release_is_newer(version, locked, commit_moved),
                    newer,
                    "{version} over {locked}, commit moved: {commit_moved}"
                );
            }
        }
    }

    #[tokio::test]
    async fn errors_are_redacted() {
        let target = Target {
            id: "p",
            source: "gh:o/r",
        };
        let cause =
            anyhow::anyhow!("clone https://user:hunter2@example.com/o/r failed token=hunter2");
        let (status, _) = check_one(&target, Err(&cause), None, true, &CancellationToken::new())
            .await
            .unwrap();
        let error = status.error.unwrap();
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains("reading plugins.lock"), "{error}");
    }

    fn status(id: &str, source: &str, available: Option<&str>) -> UpdateStatus {
        UpdateStatus {
            id: id.into(),
            source: source.into(),
            installation_id: None,
            checked_at: None,
            current: "1.0.0".into(),
            available: available.map(Into::into),
            needs_update: available.is_some(),
            error: None,
        }
    }

    #[test]
    fn a_dismissed_version_stays_quiet_until_a_newer_one() {
        let statuses = vec![
            status("dismissed", "gh:o/a", Some("1.1.0")),
            status("newer", "gh:o/b", Some("1.2.0")),
            status("current", "gh:o/c", None),
            status("local", "/tmp/plugin", Some("modified")),
        ];
        let dismissed = BTreeMap::from([
            (
                "dismissed".to_string(),
                BTreeSet::from([dismissal("gh:o/a", "1.1.0")]),
            ),
            (
                "newer".to_string(),
                BTreeSet::from([dismissal("gh:o/b", "1.1.0")]),
            ),
        ]);
        let pending = announce(statuses, &dismissed);
        assert_eq!(
            notice(&pending, "run: aoe plugin outdated").unwrap(),
            "\n💡 Plugin updates: newer (run: aoe plugin outdated)\n"
        );
    }

    #[test]
    fn the_notice_strips_control_characters_a_daemon_sent() {
        let pending = [PendingUpdate {
            id: "a\u{1b}]52;c\u{7}\nb".into(),
            source: "gh:o/a".into(),
            version: "1.0.0".into(),
        }];
        assert_eq!(
            notice(&pending, "how").unwrap(),
            "\n💡 Plugin updates: a]52;cb (how)\n"
        );
    }

    #[test]
    fn a_cached_verdict_is_void_once_the_install_changes() {
        let now = crate::time::Timestamp::now();
        let entry: Entry = serde_json::from_value(serde_json::json!({
            "checked_at": now,
            "installed": "commit-a tree-a",
            "remote": "commit-b",
            "status": status("p", "gh:o/r", Some("1.1.0")),
        }))
        .unwrap();
        // A legacy entry keeps its verdict and age, not its commit-only reuse key.
        assert_eq!(entry.status.available.as_deref(), Some("1.1.0"));
        assert_eq!(entry.checked_at, now);
        assert!(entry.candidate.is_none());
        assert!(entry.matches("gh:o/r", Some("commit-a tree-a")));
        assert!(!entry.matches("gh:o/r", Some("commit-b tree-b")));
        assert!(!entry.matches("gh:other/r", Some("commit-a tree-a")));
        assert!(!entry.matches("gh:o/r", None));
    }

    #[test]
    fn a_judged_candidate_waits_and_an_unreached_one_retries() {
        let now = crate::time::Timestamp::now();
        let mut failed = status("p", "gh:o/r", None);
        failed.error = Some("requires a newer aoe".into());
        let settled = |review| settle(None, &failed, review, Some("commit-a tree-a".into()), now);
        let entry = settled(CandidateReview::Judged).expect("judged: not refetched immediately");
        assert_eq!(entry.checked_at, now);
        assert!(entry.candidate.is_none(), "judged does not mean reusable");
        assert!(
            settled(CandidateReview::Unreached).is_none(),
            "never reached: retried"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_saved_verdict_is_announced_until_that_version_is_dismissed() {
        let _home = crate::session::test_support::isolate_app_dir();
        crate::session::update_config(|config| {
            let plugin = config.plugins.entry("acme.kit".into()).or_default();
            plugin.source = Some("gh:acme/kit".into());
        })
        .unwrap();
        let mut lock = Lockfile::default();
        lock.upsert(
            "acme.kit",
            LockedPlugin {
                source: "gh:acme/kit".into(),
                requested_ref: None,
                resolved_commit: Some("abc".into()),
                version: "1.0.0".into(),
                manifest_hash: String::new(),
                tree_hash: "tree".into(),
                installation_id: Some("first-install".into()),
                trust: "community".into(),
                release_tag: None,
                asset_name: None,
                asset_sha256: None,
            },
        );
        lock.save().unwrap();
        let identity = installed(&lock, "acme.kit").unwrap();
        let save = |available: &str| {
            let status = UpdateStatus {
                id: "acme.kit".into(),
                source: "gh:acme/kit".into(),
                installation_id: Some(identity.clone()),
                checked_at: None,
                current: "1.0.0".into(),
                available: Some(available.into()),
                needs_update: true,
                error: None,
            };
            let entry = Entry {
                checked_at: crate::time::Timestamp::now(),
                installed: identity.clone(),
                candidate: None,
                status,
            };
            assert!(merge_and_save(
                BTreeMap::from([("acme.kit".to_string(), entry)]),
                &CancellationToken::new(),
            )
            .unwrap());
        };
        save("1.1.0");
        assert_eq!(snapshot().unwrap().pending[0].version, "1.1.0");
        dismiss(&snapshot().unwrap().pending).unwrap();
        assert!(snapshot().unwrap().pending.is_empty());
        save("1.2.0");
        let mut stale = snapshot().unwrap().pending;
        stale[0].source = "gh:other/kit".into();
        dismiss(&stale).unwrap();
        let newer = snapshot().unwrap().pending;
        assert_eq!(newer[0].version, "1.2.0");
        // A tab still showing 1.1.0 submits after 1.2.0 was dismissed.
        let mut older = newer.clone();
        older[0].version = "1.1.0".into();
        dismiss(&newer).unwrap();
        dismiss(&older).unwrap();
        assert!(snapshot().unwrap().pending.is_empty());

        save("1.3.0");
        let late = load_cache().entries;
        let original = lock.get("acme.kit").unwrap().clone();
        let mut reinstalled = original.clone();
        reinstalled.installation_id = Some("second-install".into());
        assert_eq!(original.revision(), reinstalled.revision());
        assert_eq!(original.tree_hash, reinstalled.tree_hash);
        assert_ne!(original.identity(), reinstalled.identity());
        lock.upsert("acme.kit", reinstalled);
        lock.save().unwrap();
        let after = snapshot().unwrap();
        assert!(after.updates.is_empty());
        assert!(after.pending.is_empty());
        assert!(merge_and_save(late, &CancellationToken::new()).unwrap());
        let after_late_check = snapshot().unwrap();
        assert!(after_late_check.updates.is_empty());
        assert!(after_late_check.pending.is_empty());

        // A directory where the lock file goes: unlocked, nothing is written.
        let lock_path = cache_path().unwrap().with_extension("lock");
        std::fs::remove_file(&lock_path).unwrap();
        std::fs::create_dir(&lock_path).unwrap();
        let before = std::fs::read(cache_path().unwrap()).unwrap();
        let saved = merge_and_save(BTreeMap::new(), &CancellationToken::new()).unwrap();
        assert!(!saved);
        assert_eq!(std::fs::read(cache_path().unwrap()).unwrap(), before);
    }
}
