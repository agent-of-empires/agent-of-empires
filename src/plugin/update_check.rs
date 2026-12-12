//! Update-availability checks for installed external plugins.

use serde::Serialize;

use super::fetch::FetchedPlugin;
use super::install::ReservedNamespaceRefusal;
use super::lockfile::{LockedPlugin, Lockfile};
use super::source::PluginSource;
use crate::update::is_newer_version;

#[derive(Debug, Clone, Serialize)]
pub struct UpdateStatus {
    pub id: String,
    pub source: String,
    pub current: String,
    pub available: Option<String>,
    pub needs_update: bool,
    pub error: Option<String>,
}

struct Target {
    id: String,
    source: String,
}

pub async fn outdated() -> Vec<UpdateStatus> {
    let targets: Vec<Target> = super::registry()
        .all()
        .iter()
        .filter_map(|p| {
            Some(Target {
                id: p.id().to_string(),
                source: p.source.clone()?,
            })
        })
        .collect();

    let lock = Lockfile::load();
    let mut out = Vec::with_capacity(targets.len());
    for target in targets {
        out.push(check_one(&target, lock.as_ref()).await);
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

async fn check_one(target: &Target, lock: Result<&Lockfile, &anyhow::Error>) -> UpdateStatus {
    let lock = match lock {
        Ok(lock) => lock,
        Err(e) => return failure(target, format!("reading plugins.lock: {e:#}")),
    };
    let Some(locked) = lock.get(&target.id) else {
        return failure(
            target,
            format!(
                "no lockfile entry for {}; reinstall to record one",
                target.id
            ),
        );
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
    let available = match source {
        Ok(source @ PluginSource::Github { .. }) => github_available(target, &source, locked).await,
        Ok(PluginSource::Local(path)) => local_available(&path, locked).await,
        Err(e) => Err(format!("unparseable source {:?}: {e:#}", target.source)),
    };
    match available {
        Ok(available) => UpdateStatus {
            id: target.id.clone(),
            source: target.source.clone(),
            current,
            needs_update: available.is_some(),
            available,
            error: None,
        },
        Err(msg) => failure(target, msg),
    }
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

    let candidate = PluginSource::Github {
        owner: owner.clone(),
        repo: repo.clone(),
        reference: Some(target_ref),
    };
    // Staging is shared with installs, so a check holds the operation lease it
    // stages under, as preview and update do.
    let operation = super::install::begin_operation().map_err(|e| format!("{e:#}"))?;
    let fetched = super::fetch::fetch(&candidate, Some(operation))
        .await
        .map_err(|e| format!("{e:#}"))?;
    // The ref may have moved since the probe, so report the commit the reviewed
    // candidate actually resolved to.
    let reported_commit = fetched.resolved_commit.clone().unwrap_or(remote);
    let version = candidate_version(target, &fetched);
    fetched.cleanup().await.map_err(|e| format!("{e:#}"))?;
    let Some(version) = version.map_err(|e| format!("{e:#}"))? else {
        return Ok(None);
    };
    match reference {
        Some(_) => Ok((!reported_commit.eq_ignore_ascii_case(&current_commit))
            .then(|| short(&reported_commit))),
        None => Ok(release_is_newer(
            &version,
            &locked.version,
            !reported_commit.eq_ignore_ascii_case(&current_commit),
        )
        .then_some(version)),
    }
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

/// A dotted numeric version of up to three components as `major.minor.patch`;
/// any other version unchanged.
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
    fn a_partial_version_is_compared_numerically() {
        assert!(
            release_is_newer("1.1", "1.0", true),
            "a newer partial version is an update"
        );
        assert!(release_is_newer("1.1", "1.0", false));
        assert!(
            !release_is_newer("1.0", "1.0", true),
            "an equal partial version stays current however the commit moved"
        );
        assert!(
            !release_is_newer("1.0", "1.1", true),
            "an older partial version is never an update"
        );
        assert!(
            !release_is_newer("1.0.0", "1.0", true),
            "a padded equal version stays current"
        );
        assert!(release_is_newer("1.1.0", "1.0.0", false));
        assert!(
            !release_is_newer("1.0.0", "1.0.0", true),
            "an ordered pair the comparator rejects stays current"
        );
        assert!(
            release_is_newer("nightly", "nightly", true),
            "versions with no numeric reading fall back to the moved commit"
        );
    }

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
        ] {
            for commit_moved in [true, false] {
                assert_eq!(
                    release_is_newer(version, locked, commit_moved),
                    newer,
                    "{version} over {locked}, commit moved: {commit_moved}"
                );
            }
        }
        assert!(
            release_is_newer("nightly", "2.0", true),
            "a version with no numeric reading falls back to the moved commit"
        );
        assert!(!release_is_newer("nightly", "2.0", false));
        assert!(
            !release_is_newer("1.2.3.4", "1.2.3.5", true),
            "versions longer than semver still compare numerically"
        );
    }

    #[tokio::test]
    async fn errors_are_redacted() {
        let target = Target {
            id: "p".into(),
            source: "gh:o/r".into(),
        };
        let cause =
            anyhow::anyhow!("clone https://user:hunter2@example.com/o/r failed token=hunter2");
        let status = check_one(&target, Err(&cause)).await;
        let error = status.error.unwrap();
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains("reading plugins.lock"), "{error}");
    }
}
