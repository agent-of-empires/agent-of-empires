//! Update-availability checks for installed external plugins.

use serde::Serialize;

use super::featured::FeaturedIndex;
use super::install::FeaturedGate;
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
    let Some(url) = source.github_clone_url() else {
        return Err("github source without a clone url".to_string());
    };
    let Some(current_commit) = locked.resolved_commit.clone() else {
        return Err("lockfile has no resolved commit".to_string());
    };
    match source.reference() {
        Some(reference) => {
            let reference = reference.to_string();
            let remote = tokio::task::spawn_blocking(move || {
                super::fetch::ls_remote(&url, Some(&reference))
            })
            .await
            .map_err(|e| format!("ls-remote task failed: {e}"))?
            .map_err(|e| format!("{e:#}"))?;
            Ok((!remote.eq_ignore_ascii_case(&current_commit)).then(|| short(&remote)))
        }
        None => release_available(target, source, &locked.version).await,
    }
}

/// The version a release-based update would install, or `None` when this build
/// would not install it. Runs the same featured verification and reserved
/// namespace gate as the update path so the check never advertises a release
/// `aoe plugin update` then refuses.
async fn release_available(
    target: &Target,
    source: &PluginSource,
    current_version: &str,
) -> Result<Option<String>, String> {
    let PluginSource::Github { owner, repo, .. } = source else {
        return Ok(None);
    };
    let Some(tag) = super::fetch::latest_release_tag(owner, repo)
        .await
        .map_err(|e| format!("{e:#}"))?
    else {
        return Ok(None);
    };
    let featured =
        FeaturedIndex::load().map_err(|e| format!("reading featured plugin index: {e:#}"))?;
    if featured
        .get(&target.id)
        .is_some_and(|entry| !entry.is_pinned_version(tag.trim_start_matches('v')))
    {
        // A newer upstream release this build has no vetted tree for.
        return Ok(None);
    }
    if !tag_may_be_newer(&tag, current_version) {
        return Ok(None);
    }

    let candidate = PluginSource::Github {
        owner: owner.clone(),
        repo: repo.clone(),
        reference: Some(tag),
    };
    let fetched = super::fetch::fetch(&candidate, None)
        .await
        .map_err(|e| format!("{e:#}"))?;
    let verdict = candidate_version(target, &featured, &fetched, current_version);
    fetched.cleanup().await.map_err(|e| format!("{e:#}"))?;
    verdict.map_err(|e| format!("{e:#}"))
}

fn candidate_version(
    target: &Target,
    featured: &FeaturedIndex,
    fetched: &super::fetch::FetchedPlugin,
    current_version: &str,
) -> anyhow::Result<Option<String>> {
    anyhow::ensure!(
        fetched.manifest.id.as_str() == target.id,
        "source now resolves to plugin {:?}, not {}",
        fetched.manifest.id.as_str(),
        target.id
    );
    let gate = super::install::featured_gate(featured, fetched)?;
    if fetched.manifest.id.is_reserved_namespace() && gate != FeaturedGate::Verified {
        // The update path refuses this candidate, so it is not an update.
        return Ok(None);
    }
    let version = &fetched.manifest.version;
    Ok(is_newer_version(version, current_version).then(|| version.clone()))
}

/// An unparseable tag falls through to the fetched manifest version.
fn tag_may_be_newer(tag: &str, current: &str) -> bool {
    match (
        semver::Version::parse(tag.trim_start_matches('v')),
        semver::Version::parse(current),
    ) {
        (Ok(tag), Ok(current)) => tag.cmp_precedence(&current).is_gt(),
        _ => true,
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

    #[test]
    fn a_tag_only_shadows_a_newer_version_when_both_parse() {
        assert!(tag_may_be_newer("v1.1.0", "1.0.0"));
        assert!(!tag_may_be_newer("v1.0.0", "1.0.0"));
        assert!(!tag_may_be_newer("v0.9.0", "1.0.0"));
        assert!(
            tag_may_be_newer("nightly", "1.0.0"),
            "an unparseable tag defers to the fetched manifest"
        );
    }
}
