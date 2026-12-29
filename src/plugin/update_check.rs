//! Update-availability checks for installed external plugins.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use super::fetch::FetchedPlugin;
use super::install::ReservedNamespaceRefusal;
use super::lockfile::{LockedPlugin, Lockfile};
use super::source::PluginSource;
use crate::update::{is_newer_version, UPDATE_CHECK_INTERVAL_HOURS};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateStatus {
    pub id: String,
    pub source: String,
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
    /// The lockfile commit and tree the verdict was judged against.
    installed: String,
    /// The candidate commit probed, so it is staged once and not at every check.
    remote: Option<String>,
    status: UpdateStatus,
}

struct Target {
    id: String,
    source: String,
}

/// Checks every installed external plugin now and saves the result. Daemon only:
/// a Client asks the Daemon, or uses [`outdated_unsaved`].
pub async fn outdated() -> Vec<UpdateStatus> {
    outdated_saving().await.0
}

/// [`outdated`], also telling whether the shared cache took the result.
pub async fn outdated_saving() -> (Vec<UpdateStatus>, bool) {
    check_all(true, true).await
}

/// [`outdated`] that leaves the shared cache alone, for a read-only Daemon and
/// a standalone CLI check.
pub async fn outdated_unsaved() -> Vec<UpdateStatus> {
    check_all(true, false).await.0
}

/// The periodic check: probes only the plugins whose cached result is older than
/// the AoE update interval.
pub async fn refresh_stale() {
    check_all(false, true).await;
}

static STOPPED: AtomicBool = AtomicBool::new(false);

/// Ends a running check's Git step, for a Daemon that is exiting. Dropping the check
/// does not: the step is on a blocking thread, which runtime teardown waits for.
pub fn stop() {
    STOPPED.store(true, Ordering::SeqCst);
}

pub(super) fn step_budget() -> super::execution::Budget {
    super::execution::Budget::lasting(super::CHECK_BUDGET).stopped_by(&STOPPED)
}

/// Read from disk rather than the registry, which does not see an install made
/// by another process until this one reloads.
fn targets() -> Vec<Target> {
    crate::session::Config::load_or_warn()
        .plugins
        .into_iter()
        .filter_map(|(id, plugin)| {
            Some(Target {
                id,
                source: plugin.source?,
            })
        })
        .collect()
}

/// `force` judges every plugin now, release assets included.
async fn check_all(force: bool, save: bool) -> (Vec<UpdateStatus>, bool) {
    let targets = targets();
    let lock = Lockfile::load();
    let mut cache = load_cache();
    let now = crate::time::Timestamp::now();
    let max_age = crate::time::Duration::hours(UPDATE_CHECK_INTERVAL_HOURS as i64);
    let mut out = Vec::with_capacity(targets.len());
    let mut entries = BTreeMap::new();
    for target in targets {
        let installed = lock.as_ref().ok().and_then(|l| installed(l, &target.id));
        let previous = cache
            .entries
            .remove(&target.id)
            .filter(|e| e.matches(&target.source, installed.as_deref()));
        let status = match previous {
            Some(entry) if !force && now - entry.checked_at < max_age => {
                out.push(entry.status.clone());
                entries.insert(target.id, entry);
                continue;
            }
            previous => {
                // A forced or failed check judges the candidate again.
                let known = previous.as_ref().filter(|e| {
                    // An offered update is judged again: its release can change
                    // under the same tag.
                    !force && e.status.error.is_none() && e.status.available.is_none()
                });
                let (status, remote) = check_one(&target, lock.as_ref(), known, force).await;
                if let Some(entry) = settle(previous, &status, remote, installed, now) {
                    entries.insert(target.id, entry);
                }
                status
            }
        };
        out.push(status);
    }
    // With no lockfile nothing can be matched, so keep what is stored.
    let saved = save && lock.is_ok() && merge_and_save(entries);
    out.sort_by(|a, b| a.id.cmp(&b.id));
    (out, saved)
}

/// Saves this run's entries without overwriting a newer one another process
/// saved meanwhile.
fn merge_and_save(mut entries: BTreeMap<String, Entry>) -> bool {
    // Held from the read to the write; released when dropped.
    let _lock = cache_path()
        .and_then(|path| {
            let file = std::fs::File::create(path.with_extension("lock"))?;
            fs2::FileExt::lock_exclusive(&file)?;
            Ok(file)
        })
        .inspect_err(|e| {
            tracing::warn!(target: "plugin.install", "saving the plugin update cache unlocked: {e:#}");
        });
    let installed: Vec<String> = targets().into_iter().map(|t| t.id).collect();
    for (id, stored) in load_cache().entries {
        let newer = entries
            .get(&id)
            .is_none_or(|e| e.checked_at < stored.checked_at);
        if newer && installed.contains(&id) {
            entries.insert(id, stored);
        }
    }
    save_cache(&Cache {
        build: build_key(),
        entries,
    })
}

/// What a check leaves in the cache. A candidate that was judged, even as a
/// failure, waits for the next interval; a check that never got that far keeps
/// the old verdict and its age, so the next tick retries.
fn settle(
    previous: Option<Entry>,
    status: &UpdateStatus,
    remote: Option<String>,
    installed: Option<String>,
    now: crate::time::Timestamp,
) -> Option<Entry> {
    match installed {
        Some(installed) if status.error.is_none() || remote.is_some() => Some(Entry {
            checked_at: now,
            installed,
            remote,
            status: status.clone(),
        }),
        _ => previous,
    }
}

/// The cached entries that still describe what is installed. No network.
fn current_entries() -> Vec<Entry> {
    let Ok(lock) = Lockfile::load() else {
        return Vec::new();
    };
    let mut cache = load_cache();
    targets()
        .into_iter()
        .filter_map(|t| {
            let installed = installed(&lock, &t.id);
            cache
                .entries
                .remove(&t.id)
                .filter(|e| e.matches(&t.source, installed.as_deref()))
        })
        .collect()
}

pub fn cached() -> Vec<UpdateStatus> {
    statuses(current_entries())
}

fn statuses(entries: Vec<Entry>) -> Vec<UpdateStatus> {
    let mut out: Vec<UpdateStatus> = entries.into_iter().map(|e| e.status).collect();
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
pub fn snapshot() -> Snapshot {
    let entries = current_entries();
    let checked_at = entries.iter().map(|e| e.checked_at).min();
    let updates = statuses(entries);
    let enabled = crate::session::get_update_settings()
        .update_check_mode
        .is_enabled();
    let pending = if enabled {
        let dismissed = crate::session::Config::load_or_warn()
            .app_state
            .dismissed_plugin_updates;
        announce(updates.clone(), &dismissed)
    } else {
        Vec::new()
    };
    Snapshot {
        updates,
        pending,
        checked_at,
    }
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
    crate::session::update_app_state(|state| {
        // Read under the lock: a late write for a replaced source must not
        // land over its successor's dismissal.
        let installed = targets();
        let current = updates.iter().filter(|u| {
            installed
                .iter()
                .any(|t| t.id == u.id && t.source == u.source)
        });
        for update in current {
            state
                .dismissed_plugin_updates
                .entry(update.id.clone())
                .or_default()
                .insert(dismissal(&update.source, &update.version));
        }
    })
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
    let locked = lock.get(id)?;
    Some(format!(
        "{} {}",
        locked.resolved_commit.as_deref().unwrap_or_default(),
        locked.tree_hash
    ))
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
    target: &Target,
    lock: Result<&Lockfile, &anyhow::Error>,
    known: Option<&Entry>,
    with_binary: bool,
) -> (UpdateStatus, Option<String>) {
    let lock = match lock {
        Ok(lock) => lock,
        Err(e) => {
            return (
                failure(target, format!("reading plugins.lock: {e:#}")),
                None,
            )
        }
    };
    let Some(locked) = lock.get(&target.id) else {
        let message = format!(
            "no lockfile entry for {}; reinstall to record one",
            target.id
        );
        return (failure(target, message), None);
    };

    let source = PluginSource::parse(&target.source);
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
    // The candidate commit, once there is one to judge.
    let mut probed = None;
    let available = match source {
        Ok(source @ PluginSource::Github { .. }) => {
            github_available(target, &source, locked, known, with_binary, &mut probed).await
        }
        Ok(PluginSource::Local(path)) => local_available(&path, locked).await,
        Err(e) => Err(format!("unparseable source {:?}: {e:#}", target.source)),
    };
    let status = match available {
        Ok(available) => UpdateStatus {
            id: target.id.clone(),
            source: target.source.clone(),
            current,
            needs_update: available.is_some(),
            available,
            error: None,
        },
        Err(msg) => failure(target, msg),
    };
    (status, probed)
}

fn failure(target: &Target, msg: String) -> UpdateStatus {
    tracing::warn!(target: "plugin.install", plugin = %target.id, error = %msg, "plugin update check failed");
    UpdateStatus {
        id: target.id.clone(),
        source: target.source.clone(),
        current: String::new(),
        available: None,
        needs_update: false,
        error: Some(crate::logging::redact(&msg)),
    }
}

async fn github_available(
    target: &Target,
    source: &PluginSource,
    locked: &LockedPlugin,
    known: Option<&Entry>,
    with_binary: bool,
    probed: &mut Option<String>,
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
    let target_ref = match reference {
        Some(reference) => reference.clone(),
        None => match super::fetch::latest_release_tag(owner, repo)
            .await
            .map_err(|e| format!("{e:#}"))?
        {
            Some(tag) => tag,
            None => return Ok(None),
        },
    };
    let probe = target_ref.clone();
    let remote = tokio::task::spawn_blocking(move || super::fetch::ls_remote(&url, Some(&probe)))
        .await
        .map_err(|e| format!("ls-remote task failed: {e}"))?
        .map_err(|e| format!("{e:#}"))?;
    if remote.eq_ignore_ascii_case(&current_commit) {
        return Ok(None);
    }
    if let Some(entry) = known.filter(|e| e.remote.as_deref() == Some(remote.as_str())) {
        *probed = Some(remote);
        return Ok(entry.status.available.clone());
    }

    let candidate = PluginSource::Github {
        owner: owner.clone(),
        repo: repo.clone(),
        reference: Some(target_ref),
    };
    // Staging is shared with installs, so a check holds the operation lease it
    // stages under, as preview and update do.
    let operation = super::install::begin_operation().map_err(|e| format!("{e:#}"))?;
    // The periodic check leaves the release binary to the update itself, so it
    // holds the operation lock briefly and can be abandoned at any point.
    let budget = step_budget();
    let fetched = if with_binary {
        super::fetch::fetch_within(&candidate, Some(operation), budget).await
    } else {
        super::fetch::fetch_source(&candidate, Some(operation), budget).await
    };
    let fetched = fetched.map_err(|e| {
        // A refused candidate is judged; only an unreached one is retried.
        if e.downcast_ref::<super::fetch::Rejected>().is_some() {
            *probed = Some(remote.clone());
        }
        format!("{e:#}")
    })?;
    // The ref may have moved since the probe, so report the commit the reviewed
    // candidate actually resolved to.
    let reported_commit = fetched
        .resolved_commit
        .clone()
        .unwrap_or_else(|| remote.clone());
    let version = candidate_version(target, &fetched);
    let asset = (!with_binary)
        .then(|| super::fetch::ReleaseAsset::of(&fetched))
        .flatten();
    fetched.cleanup().await.map_err(|e| format!("{e:#}"))?;
    let downloadable = match asset {
        Some(asset) => asset.exists().await.map_err(|e| format!("{e:#}"))?,
        None => true,
    };
    *probed = Some(reported_commit.clone());
    // An error, so the verdict is not reused: assets can arrive after the tag.
    if !downloadable {
        return Err("the release has no asset for this platform yet".to_string());
    }
    let Some(version) = version.map_err(|e| format!("{e:#}"))? else {
        return Ok(None);
    };
    let moved = !reported_commit.eq_ignore_ascii_case(&current_commit);
    let available = match reference {
        Some(_) => moved.then(|| short(&reported_commit)),
        None => release_is_newer(&version, &locked.version, moved).then_some(version),
    };
    Ok(available)
}

/// Whether the fetched release is an update of the locked one. A manifest may
/// declare a partial version (`1.0`), which installs and updates fine, so it is
/// padded to semver first. A pair semver still cannot order compares
/// numerically, or falls back to the commit, which must have moved.
fn release_is_newer(version: &str, locked_version: &str, commit_moved: bool) -> bool {
    let (new, locked) = (padded_version(version), padded_version(locked_version));
    if crate::update::versions_are_orderable(&new, &locked) {
        return is_newer_version(&new, &locked);
    }
    match (numeric_version(version), numeric_version(locked_version)) {
        (Some(new), Some(locked)) => new > locked,
        _ => commit_moved,
    }
}

/// A dotted numeric version padded to `major.minor.patch`, others unchanged.
fn padded_version(version: &str) -> String {
    match numeric_version(version).as_deref() {
        Some([major]) => format!("{major}.0.0"),
        Some([major, minor]) => format!("{major}.{minor}.0"),
        Some([major, minor, patch]) => format!("{major}.{minor}.{patch}"),
        _ => version.to_owned(),
    }
}

/// Dotted numeric components of a partial version (`1.0`, `1`), or `None` when
/// any component is not a number. Trailing zeros are dropped so `1.0` and
/// `1.0.0` compare equal.
fn numeric_version(version: &str) -> Option<Vec<u64>> {
    let mut parts: Vec<u64> = version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

/// The fetched candidate's version, or `None` when the update path would refuse
/// it: an uninstallable candidate is not an update, and not a check error.
fn candidate_version(target: &Target, fetched: &FetchedPlugin) -> anyhow::Result<Option<String>> {
    anyhow::ensure!(
        fetched.manifest.id.as_str() == target.id,
        "source now resolves to plugin {:?}, not {}",
        fetched.manifest.id.as_str(),
        target.id
    );
    match super::install::review_update_candidate(fetched, false) {
        Ok(_) => Ok(Some(fetched.manifest.version.clone())),
        Err(error) if error.is::<ReservedNamespaceRefusal>() => Ok(None),
        Err(error) => Err(error),
    }
}

async fn local_available(
    path: &std::path::Path,
    locked: &LockedPlugin,
) -> Result<Option<String>, String> {
    let pinned = locked.tree_hash.clone();
    let probe = path.to_path_buf();
    let rehash = tokio::task::spawn_blocking(move || super::integrity::tree_hash(&probe)).await;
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
            id: "p".into(),
            source: "gh:o/r".into(),
        };
        let cause =
            anyhow::anyhow!("clone https://user:hunter2@example.com/o/r failed token=hunter2");
        let (status, _) = check_one(&target, Err(&cause), None, true).await;
        let error = status.error.unwrap();
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains("reading plugins.lock"), "{error}");
    }

    fn status(id: &str, source: &str, available: Option<&str>) -> UpdateStatus {
        UpdateStatus {
            id: id.into(),
            source: source.into(),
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
        let entry = Entry {
            checked_at: crate::time::Timestamp::now(),
            installed: "commit-a tree-a".into(),
            remote: None,
            status: status("p", "gh:o/r", Some("1.1.0")),
        };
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
        let settled = |remote: Option<&str>| {
            settle(
                None,
                &failed,
                remote.map(Into::into),
                Some("commit-a tree-a".into()),
                now,
            )
        };
        assert!(settled(Some("commit-b")).is_some(), "judged: not refetched");
        assert!(settled(None).is_none(), "never reached: retried");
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
                trust: "community".into(),
                release_tag: None,
                asset_name: None,
                asset_sha256: None,
            },
        );
        lock.save().unwrap();
        let save = |available: &str| {
            let status = UpdateStatus {
                id: "acme.kit".into(),
                source: "gh:acme/kit".into(),
                current: "1.0.0".into(),
                available: Some(available.into()),
                needs_update: true,
                error: None,
            };
            let entry = Entry {
                checked_at: crate::time::Timestamp::now(),
                installed: "abc tree".into(),
                remote: None,
                status,
            };
            merge_and_save(BTreeMap::from([("acme.kit".to_string(), entry)]));
        };
        save("1.1.0");
        assert_eq!(snapshot().pending[0].version, "1.1.0");
        dismiss(&snapshot().pending).unwrap();
        assert!(snapshot().pending.is_empty());
        save("1.2.0");
        let mut stale = snapshot().pending;
        stale[0].source = "gh:other/kit".into();
        dismiss(&stale).unwrap();
        let newer = snapshot().pending;
        assert_eq!(newer[0].version, "1.2.0");
        // A tab still showing 1.1.0 submits after 1.2.0 was dismissed.
        let mut older = newer.clone();
        older[0].version = "1.1.0".into();
        dismiss(&newer).unwrap();
        dismiss(&older).unwrap();
        assert!(snapshot().pending.is_empty());
    }
}
