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

    let available = match PluginSource::parse(&target.source) {
        Ok(source @ PluginSource::Github { .. }) => github_available(target, &source, locked).await,
        Ok(PluginSource::Local(path)) => local_available(&path, locked).await,
        Err(e) => Err(format!("unparseable source {:?}: {e:#}", target.source)),
    };
    match available {
        Ok(available) => UpdateStatus {
            id: target.id.clone(),
            source: target.source.clone(),
            current: locked.version.clone(),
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
/// declare a version semver cannot order (`1.0`, `1.1`), which installs and
/// updates fine, so a release that moved to a new commit counts there instead of
/// being hidden behind a comparison that cannot say which is newer.
fn release_is_newer(version: &str, locked_version: &str, commit_moved: bool) -> bool {
    is_newer_version(version, locked_version)
        || (commit_moved && !crate::update::versions_are_orderable(version, locked_version))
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
    fn a_moved_release_survives_an_unorderable_version() {
        assert!(
            release_is_newer("1.1", "1.0", true),
            "a release that moved is an update however its version reads"
        );
        assert!(
            !release_is_newer("1.1", "1.0", false),
            "an unorderable version that did not move is not an update"
        );
        assert!(release_is_newer("1.1.0", "1.0.0", false));
        assert!(
            !release_is_newer("1.0.0", "1.0.0", true),
            "an ordered pair the comparator rejects stays current"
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
