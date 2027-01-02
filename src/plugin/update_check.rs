//! Update-availability checks for installed external plugins.

use anyhow::{Context, Result};
use serde::Serialize;

use super::featured::{FeaturedIndex, Withdrawn};
use super::fetch::{FetchedPlugin, ReplacementRequiresNewerHost};
use super::install::{FallbackVersionMismatch, ReservedNamespaceRefusal};
use super::lockfile::{LockedPlugin, Lockfile};
use super::source::PluginSource;
use crate::session::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateBlocker {
    RequiresNewerHost,
}

impl UpdateBlocker {
    pub fn guidance(self) -> &'static str {
        match self {
            Self::RequiresNewerHost => {
                "A verified replacement needs a newer version of AoE. Upgrade AoE to install it."
            }
        }
    }
}

enum Availability {
    None,
    Update(String),
    Blocked(UpdateBlocker),
}

impl From<Option<String>> for Availability {
    fn from(version: Option<String>) -> Self {
        version.map_or(Self::None, Self::Update)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateStatus {
    pub id: String,
    pub source: String,
    pub current: String,
    pub available: Option<String>,
    pub needs_update: bool,
    /// Set when the installed version was withdrawn, also when looking for its replacement failed.
    pub withdrawn: Option<Withdrawn>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<UpdateBlocker>,
    /// [`FeaturedIndex::revision`] when the check started.
    pub featured_revision: Option<String>,
    pub error: Option<String>,
}

struct Target {
    id: String,
    source: String,
    dev: bool,
}

/// Downloads the featured list first, so only for a check that the user asked for.
/// Fails without a readable config, which names the installed plugins.
pub async fn outdated() -> Result<Vec<UpdateStatus>> {
    let config = Config::load().context(
        "Could not check for updates, because the AoE configuration could not be read. Your plugins did not change. Fix it, then check again.",
    )?;
    if config
        .plugins
        .values()
        .any(|p| p.source.as_deref().is_some_and(|s| s.starts_with("gh:")))
    {
        super::featured_remote::refresh().await;
    }
    let statuses = check_installed(&config).await;
    // Clients show this beside the registry, which may not have the new list yet.
    let registry = super::registry();
    if statuses
        .iter()
        .any(|s| s.withdrawn.is_some() && registry.get(&s.id).is_some())
    {
        super::featured_remote::reload().await;
    }
    Ok(statuses)
}

/// [`outdated`] against the featured list already on this host.
pub(super) async fn check_installed(config: &Config) -> Vec<UpdateStatus> {
    // Not from the registry, which leaves out a withdrawn plugin.
    let targets: Vec<Target> = config
        .plugins
        .iter()
        .filter_map(|(id, plugin)| {
            Some(Target {
                id: id.clone(),
                source: plugin.source.clone()?,
                dev: plugin.dev,
            })
        })
        .collect();

    let lock = Lockfile::load();
    let mut out = Vec::with_capacity(targets.len());
    for target in targets {
        let featured_revision = FeaturedIndex::load()
            .ok()
            .and_then(|index| index.revision(&target.id));
        out.push(UpdateStatus {
            featured_revision,
            ..check_one(&target, lock.as_ref()).await
        });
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

    let withdrawn = FeaturedIndex::load()
        .ok()
        .filter(|_| !target.dev)
        .and_then(|index| index.withdrawn(&target.id, &locked.version, Some(&target.source)));
    if matches!(
        withdrawn,
        Some(Withdrawn::Reinstall | Withdrawn::NoReplacement)
    ) {
        return UpdateStatus {
            id: target.id.clone(),
            source: target.source.clone(),
            current: locked.version.clone(),
            available: None,
            needs_update: false,
            withdrawn,
            reason: None,
            featured_revision: None,
            error: None,
        };
    }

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
        Ok(source @ PluginSource::Github { .. }) => {
            github_available(target, &source, locked, withdrawn.is_some()).await
        }
        Ok(PluginSource::Local(path)) => {
            local_available(&path, locked).await.map(Availability::from)
        }
        Err(e) => Err(format!("unparseable source {:?}: {e:#}", target.source)),
    };
    match available {
        Ok(outcome) => {
            let (available, reason) = match outcome {
                Availability::None => (None, None),
                Availability::Update(version) => (Some(version), None),
                Availability::Blocked(reason) => (None, Some(reason)),
            };
            UpdateStatus {
                id: target.id.clone(),
                source: target.source.clone(),
                current,
                needs_update: available.is_some(),
                available,
                withdrawn,
                reason,
                featured_revision: None,
                error: None,
            }
        }
        Err(msg) => UpdateStatus {
            withdrawn,
            ..failure(target, msg)
        },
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
        withdrawn: None,
        reason: None,
        featured_revision: None,
        error: Some(crate::logging::redact(&msg)),
    }
}

async fn github_available(
    target: &Target,
    source: &PluginSource,
    locked: &LockedPlugin,
    withdrawn: bool,
) -> Result<Availability, String> {
    let PluginSource::Github {
        owner,
        repo,
        reference,
    } = source
    else {
        return Ok(Availability::None);
    };
    let Some(url) = source.github_clone_url() else {
        return Err("github source without a clone url".to_string());
    };
    let Some(current_commit) = locked.resolved_commit.clone() else {
        return Err("lockfile has no resolved commit".to_string());
    };
    // The manifest version is authoritative, so a release tag only serves as
    // the ref to fetch; never decode it as a version.
    let (target_ref, chosen) = match reference {
        Some(reference) => (reference.clone(), None),
        None => {
            let installed = (!withdrawn).then_some(locked.version.as_str());
            match super::fetch::preferred_release(owner, repo, installed, true, target.dev, None)
                .await
            {
                Ok(Some(release)) => release,
                Ok(None) => return Ok(Availability::None),
                Err(e) => {
                    if let Some(blocked) = e.downcast_ref::<ReplacementRequiresNewerHost>() {
                        if blocked.id != target.id {
                            return Err(format!(
                                "source now resolves to plugin {:?}, not {}",
                                blocked.id, target.id
                            ));
                        }
                        return Ok(Availability::Blocked(UpdateBlocker::RequiresNewerHost));
                    }
                    if e.is::<ReservedNamespaceRefusal>() || e.is::<FallbackVersionMismatch>() {
                        return Ok(Availability::None);
                    }
                    return Err(format!("{e:#}"));
                }
            }
        }
    };
    let fetched = match chosen {
        Some(fetched) => fetched,
        None => {
            let probe = target_ref.clone();
            let remote =
                tokio::task::spawn_blocking(move || super::fetch::ls_remote(&url, Some(&probe)))
                    .await
                    .map_err(|e| format!("ls-remote task failed: {e}"))?
                    .map_err(|e| format!("{e:#}"))?;
            if remote.eq_ignore_ascii_case(&current_commit) {
                return Ok(Availability::None);
            }
            let candidate = PluginSource::Github {
                owner: owner.clone(),
                repo: repo.clone(),
                reference: Some(target_ref),
            };
            // Staging is shared with installs, so a check holds the operation lease it
            // stages under, as preview and update do.
            let operation = super::install::begin_operation().map_err(|e| format!("{e:#}"))?;
            super::fetch::fetch(&candidate, Some(operation))
                .await
                .map_err(|e| format!("{e:#}"))?
        }
    };
    // The ref may have moved since the probe, so report the commit the reviewed
    // candidate actually resolved to.
    let reported_commit = fetched.resolved_commit.clone().unwrap_or_default();
    let version = candidate_version(target, &fetched);
    fetched.cleanup().await.map_err(|e| format!("{e:#}"))?;
    let Some(version) = version.map_err(|e| format!("{e:#}"))? else {
        return Ok(Availability::None);
    };
    let moved = !reported_commit.eq_ignore_ascii_case(&current_commit);
    let update = match reference {
        Some(_) => moved.then(|| short(&reported_commit)),
        // A withdrawn version is replaced even by an older pin.
        None => {
            (release_is_newer(&version, &locked.version, moved) || withdrawn).then_some(version)
        }
    };
    Ok(update.into())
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
fn candidate_version(target: &Target, fetched: &FetchedPlugin) -> anyhow::Result<Option<String>> {
    anyhow::ensure!(
        fetched.manifest.id.as_str() == target.id,
        "source now resolves to plugin {:?}, not {}",
        fetched.manifest.id.as_str(),
        target.id
    );
    match super::install::review_update_candidate(fetched, target.dev) {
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
            dev: false,
        };
        let cause =
            anyhow::anyhow!("clone https://user:hunter2@example.com/o/r failed token=hunter2");
        let status = check_one(&target, Err(&cause)).await;
        let error = status.error.unwrap();
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains("reading plugins.lock"), "{error}");
    }
}
