//! Update check functionality.

pub mod install;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use tracing::warn;

use crate::session::{get_app_dir, get_update_settings};

const GITHUB_OWNER: &str = "agent-of-empires";
const GITHUB_REPO: &str = "agent-of-empires";

pub const UPDATE_CHECK_INTERVAL_HOURS: u64 = 24;

/// `AOE_UPDATE_API_BASE` overrides the GitHub API base for hermetic tests.
fn github_api_base() -> String {
    std::env::var("AOE_UPDATE_API_BASE")
        .unwrap_or_else(|_| crate::github::DEFAULT_GITHUB_API_BASE.to_string())
}

pub fn release_page_url(version: &str) -> String {
    format!(
        "https://github.com/agent-of-empires/agent-of-empires/releases/tag/{}",
        release_tag(version)
    )
}

const NIGHTLY_TAG_PREFIX: &str = "nightly-";

/// Nightly builds are versioned `X.Y.Z-nightly.YYYYMMDD` and tagged `nightly-YYYYMMDD`,
/// outside `v*` so release tooling never mistakes one for a stable release.
pub fn release_tag(version: &str) -> String {
    let version = version.trim_start_matches('v');
    match version.split_once("-nightly.") {
        Some((_, date)) => format!("{NIGHTLY_TAG_PREFIX}{date}"),
        None => format!("v{version}"),
    }
}

pub(crate) fn is_nightly(version: &str) -> bool {
    version.contains("-nightly.")
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateInfo {
    pub available: bool,
    pub current_version: String,
    pub latest_version: String,
}

/// Semver distance only, never a version string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateStatus {
    Unknown,
    Current,
    PatchBehind,
    MinorBehind,
    MajorBehind,
}

/// Complements `UpdateStatus`: `major_behind` with `one_behind` reveals a thin fallback cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleasesBehind {
    Unknown,
    Current,
    OneBehind,
    SeveralBehind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub version: String,
    pub body: String,
    pub published_at: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct UpdateCache {
    checked_at: crate::time::Timestamp,
    latest_version: String,
    #[serde(default)]
    releases: Vec<ReleaseInfo>,
    #[serde(default)]
    nightly: bool,
}

fn cache_path() -> Result<PathBuf> {
    Ok(get_app_dir()?.join("update_cache.json"))
}

fn load_cache() -> Option<UpdateCache> {
    let path = cache_path().ok()?;
    let content = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&content).ok()
}

/// A cache written by a build on the other channel describes the wrong releases. Only a
/// nightly cache may be empty: stable falls back to `releases/latest` instead.
fn load_cache_for(current_version: &str) -> Option<UpdateCache> {
    load_cache().filter(|cache| {
        cache.nightly == is_nightly(current_version)
            && (cache.nightly || !cache.latest_version.is_empty())
    })
}

/// A cache young enough to answer without asking GitHub.
fn load_fresh_cache_for(current_version: &str) -> Option<UpdateCache> {
    let cache = load_cache_for(current_version)?;
    let age = crate::time::Timestamp::now() - cache.checked_at;
    let max_age = crate::time::Duration::hours(UPDATE_CHECK_INTERVAL_HOURS as i64);
    // The user upgraded past the cached latest, so the cache is stale.
    let current_is_newer = is_newer_version(current_version, &cache.latest_version);
    if age >= max_age || current_is_newer {
        return None;
    }
    tracing::debug!(
        target: "update.cache.hit",
        age_hours = age.whole_hours(),
        latest = %cache.latest_version,
        "update cache hit"
    );
    Some(cache)
}

fn save_cache(cache: &UpdateCache) -> Result<()> {
    let path = cache_path()?;
    let content = serde_json::to_string_pretty(cache)?;
    fs::write(&path, content)?;
    Ok(())
}

#[tracing::instrument(target = "update.fetch", skip_all, fields(current = %current_version, force))]
pub async fn check_for_update(current_version: &str, force: bool) -> Result<UpdateInfo> {
    check(current_version, force, false)
        .await
        .map(|(info, _)| info)
}

/// A forced check that also returns the newest nightly ahead of a stable `current_version`,
/// taken from the same release list; `None` when checks are off or the list has none.
pub async fn check_for_update_with_nightly(
    current_version: &str,
) -> Result<(UpdateInfo, Option<String>)> {
    check(current_version, true, true).await
}

async fn check(
    current_version: &str,
    force: bool,
    want_nightly: bool,
) -> Result<(UpdateInfo, Option<String>)> {
    let settings = get_update_settings();

    if !settings.update_check_mode.is_enabled() {
        let info = UpdateInfo {
            available: false,
            current_version: current_version.to_string(),
            latest_version: String::new(),
        };
        return Ok((info, None));
    }

    if !force {
        if let Some(cache) = load_fresh_cache_for(current_version) {
            let info = UpdateInfo {
                available: is_newer_version(&cache.latest_version, current_version),
                current_version: current_version.to_string(),
                latest_version: cache.latest_version,
            };
            return Ok((info, None));
        }
        tracing::info!(target: "update.cache", "no fresh update cache; fetching");
    }

    let client = github_client()?;

    let want_nightly = want_nightly && !is_nightly(current_version);
    let (releases, nightly) = match fetch_releases(&client, current_version, want_nightly).await {
        Ok(r) => r,
        // Nightlies have no fallback; caching an empty list would report "up to date".
        Err(e) if is_nightly(current_version) => return Err(e),
        Err(e) => {
            tracing::debug!(target: "update.fetch", "Failed to fetch releases: {e}");
            (Vec::new(), None)
        }
    };

    let nightly = nightly.filter(|v| is_newer_version(v, current_version));

    let latest_version = releases
        .first()
        .map(|r| r.version.clone())
        .unwrap_or_default();

    // `releases/latest` never returns a prerelease, so it cannot stand in for a nightly.
    if latest_version.is_empty() && !is_nightly(current_version) {
        let release = client.latest_release(GITHUB_OWNER, GITHUB_REPO).await?;
        let release_info = release_info_from(release);
        let version = release_info.version.clone();

        let cache = UpdateCache {
            checked_at: crate::time::Timestamp::now(),
            latest_version: version.clone(),
            releases: vec![release_info],
            nightly: false,
        };
        if let Err(e) = save_cache(&cache) {
            warn!("Failed to save update cache: {}", e);
        }

        let info = UpdateInfo {
            available: is_newer_version(&version, current_version),
            current_version: current_version.to_string(),
            latest_version: version,
        };
        return Ok((info, nightly));
    }

    let cache = UpdateCache {
        checked_at: crate::time::Timestamp::now(),
        latest_version: latest_version.clone(),
        releases,
        nightly: is_nightly(current_version),
    };
    if let Err(e) = save_cache(&cache) {
        warn!("Failed to save update cache: {}", e);
    }

    let available = is_newer_version(&latest_version, current_version);
    tracing::info!(
        target: "update.parse",
        current = %current_version,
        latest = %latest_version,
        available,
        "version compared"
    );

    let info = UpdateInfo {
        available,
        current_version: current_version.to_string(),
        latest_version,
    };
    Ok((info, nightly))
}

fn github_client() -> Result<crate::github::GitHubClient> {
    Ok(crate::github::GitHubClient::unauthenticated(
        crate::github::GitHubClientConfig {
            api_base: github_api_base(),
            user_agent: crate::github::DEFAULT_USER_AGENT.to_string(),
            timeout: std::time::Duration::from_secs(5),
        },
    )?)
}

#[tracing::instrument(target = "update.fetch", skip_all)]
async fn fetch_releases(
    client: &crate::github::GitHubClient,
    current_version: &str,
    want_nightly: bool,
) -> Result<(Vec<ReleaseInfo>, Option<String>)> {
    // Stable tags interleave with nightlies, so finding the newest nightly needs a deep page.
    let per_page = if want_nightly { 100 } else { 20 };
    let releases = client
        .list_releases(GITHUB_OWNER, GITHUB_REPO, per_page)
        .await?;
    let nightly = want_nightly
        .then(|| channel_releases(releases.clone(), true).into_iter().next())
        .flatten()
        .map(|r| r.version);
    Ok((
        channel_releases(releases, is_nightly(current_version)),
        nightly,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Channel {
    Stable,
    Nightly,
}

/// An explicit `aoe update` destination: a channel's newest release, or one exact tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Channel(Channel),
    Tag(String),
}

/// Version of the release `target` names, read live (never from the update cache).
#[tracing::instrument(target = "update.fetch", skip_all)]
pub async fn resolve_target(target: &Target) -> Result<String> {
    let client = github_client()?;
    let release = match target {
        // `releases/latest` never returns a prerelease.
        Target::Channel(Channel::Stable) => Some(release_info_from(
            client.latest_release(GITHUB_OWNER, GITHUB_REPO).await?,
        )),
        Target::Channel(Channel::Nightly) => {
            let releases = client.list_releases(GITHUB_OWNER, GITHUB_REPO, 100).await?;
            channel_releases(releases, true).into_iter().next()
        }
        Target::Tag(tag) => {
            let release = client
                .release_by_tag(GITHUB_OWNER, GITHUB_REPO, &release_tag_for(tag))
                .await
                .map_err(|e| match e {
                    crate::github::GitHubError::NotFound { .. } => {
                        anyhow::anyhow!("no release found for {tag}")
                    }
                    other => anyhow::Error::from(other).context(format!("looking up {tag}")),
                })?;
            let consistent =
                release.tag_name == release_tag_for(tag) && tag_matches_title(&release);
            let info = (!release.draft).then(|| release_info_from(release));
            if let Some(info) = &info {
                let typed = tag.trim_start_matches('v');
                let wrong_prefix = typed.contains("-nightly.") && info.version != typed;
                if wrong_prefix || !consistent {
                    anyhow::bail!("no release found for {tag}");
                }
            }
            info
        }
    };
    release
        .filter(|r| parse_version(&r.version).is_some())
        .map(|r| r.version)
        .with_context(|| match target {
            Target::Channel(channel) => format!("no {channel:?} release found").to_lowercase(),
            Target::Tag(tag) => format!("no release found for {tag}"),
        })
}

/// The release tag a user-typed `--version` names: a `nightly-*` tag as is, otherwise a
/// version (`1.25.0`, `v1.25.0`, `1.26.1-nightly.20261127`) mapped like `release_tag`.
fn release_tag_for(input: &str) -> String {
    if input.starts_with(NIGHTLY_TAG_PREFIX) {
        input.to_string()
    } else {
        release_tag(input)
    }
}

/// Stable to nightly, or any downgrade, may leave data an older binary cannot read.
pub fn needs_migration_warning(current_version: &str, target_version: &str) -> bool {
    (is_nightly(target_version) && !is_nightly(current_version))
        || is_newer_version(current_version, target_version)
}

/// A channel only sees its own releases: stable the non-prereleases, nightly the nightlies.
fn channel_releases(
    releases: Vec<crate::github::GitHubRelease>,
    nightly: bool,
) -> Vec<ReleaseInfo> {
    releases
        .into_iter()
        .filter(|r| {
            !r.draft
                && r.prerelease == nightly
                && r.tag_name.starts_with(NIGHTLY_TAG_PREFIX) == nightly
                && tag_matches_title(r)
        })
        .map(release_info_from)
        .filter(|r| parse_version(&r.version).is_some())
        .collect()
}

/// The installer rebuilds the download tag from the version, so it must map back to the
/// release's own tag.
fn tag_matches_title(release: &crate::github::GitHubRelease) -> bool {
    release_tag(&release_info_from(release.clone()).version) == release.tag_name
}

fn release_info_from(release: crate::github::GitHubRelease) -> ReleaseInfo {
    // A nightly tag only carries its date, so the version comes from the release name.
    let version = if release.tag_name.starts_with(NIGHTLY_TAG_PREFIX) {
        release
            .name
            .as_deref()
            .and_then(|name| name.split_whitespace().last())
            .unwrap_or_default()
    } else {
        release.tag_name.as_str()
    };
    ReleaseInfo {
        version: version.trim_start_matches('v').to_string(),
        body: release.body.unwrap_or_default(),
        published_at: release.published_at,
    }
}

pub fn get_cached_releases(from_version: Option<&str>) -> Vec<ReleaseInfo> {
    let cache = match load_cache_for(env!("CARGO_PKG_VERSION")) {
        Some(c) => c,
        None => return vec![],
    };

    filter_releases(cache.releases, from_version)
}

fn filter_releases(releases: Vec<ReleaseInfo>, from_version: Option<&str>) -> Vec<ReleaseInfo> {
    match from_version {
        Some(from) => releases
            .into_iter()
            .take_while(|r| r.version != from)
            .collect(),
        None => releases,
    }
}

pub(crate) fn is_newer_version(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(latest), Some(current)) => latest.cmp_precedence(&current).is_gt(),
        _ => false,
    }
}

/// Whether both versions parse as semver. An unorderable pair, such as a
/// manifest's `1.0` against `1.1`, needs another signal to call one newer.
pub(crate) fn versions_are_orderable(latest: &str, current: &str) -> bool {
    parse_version(latest).is_some() && parse_version(current).is_some()
}

fn parse_version(v: &str) -> Option<semver::Version> {
    semver::Version::parse(v.trim().trim_start_matches('v')).ok()
}

/// An empty or unparsable latest is `Unknown`, never `Current`.
fn classify_update_status(current: &str, cached_latest: Option<&str>) -> UpdateStatus {
    let Some(latest) = cached_latest.and_then(parse_version) else {
        return UpdateStatus::Unknown;
    };
    let Some(current) = parse_version(current) else {
        return UpdateStatus::Unknown;
    };
    if latest.cmp_precedence(&current).is_le() {
        return UpdateStatus::Current;
    }
    if latest.major > current.major {
        UpdateStatus::MajorBehind
    } else if latest.minor > current.minor {
        UpdateStatus::MinorBehind
    } else {
        UpdateStatus::PatchBehind
    }
}

/// A newer latest missing from the list reports `OneBehind` rather than overstating.
fn classify_releases_behind(
    current: &str,
    cached_latest: Option<&str>,
    releases: &[ReleaseInfo],
) -> ReleasesBehind {
    let Some(latest) = cached_latest.filter(|v| parse_version(v).is_some()) else {
        return ReleasesBehind::Unknown;
    };
    if parse_version(current).is_none() {
        return ReleasesBehind::Unknown;
    }
    if !is_newer_version(latest, current) {
        return ReleasesBehind::Current;
    }
    let newer = releases
        .iter()
        .filter(|r| is_newer_version(&r.version, current))
        .count();
    if newer >= 2 {
        ReleasesBehind::SeveralBehind
    } else {
        ReleasesBehind::OneBehind
    }
}

pub fn cached_version_health(current: &str) -> (UpdateStatus, ReleasesBehind) {
    let cache = load_cache_for(current);
    let latest = cache.as_ref().map(|c| c.latest_version.as_str());
    let releases: &[ReleaseInfo] = cache.as_ref().map(|c| c.releases.as_slice()).unwrap_or(&[]);
    (
        classify_update_status(current, latest),
        classify_releases_behind(current, latest, releases),
    )
}

const NOTICE_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

fn notice_attempt_path() -> Result<PathBuf> {
    Ok(get_app_dir()?.join("update_notice_attempt"))
}

/// Whether a notice may ask GitHub now. The attempt is stamped before the request, because
/// a caller that gives up waiting drops the check before it can record a failure.
fn start_notice_attempt() -> bool {
    let Ok(path) = notice_attempt_path() else {
        return true;
    };
    let last_attempt = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
    if last_attempt
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age < NOTICE_RETRY_INTERVAL)
    {
        return false;
    }
    if let Err(e) = fs::write(&path, "\n") {
        warn!(target: "update.cache", "Failed to record the update check attempt: {e}");
    }
    true
}

/// The notice a command appends after its output, or `None` when the check is
/// off, fails, or nothing is newer. Returned rather than printed so a caller
/// that owns its own streams can place it after them.
pub async fn update_notice() -> Option<String> {
    if !get_update_settings().update_check_mode.notifies() {
        return None;
    }
    let current = env!("CARGO_PKG_VERSION");
    let latest = match load_fresh_cache_for(current) {
        Some(cache) => cache.latest_version,
        None if start_notice_attempt() => {
            check_for_update(current, false).await.ok()?.latest_version
        }
        None => return None,
    };
    is_newer_version(&latest, current)
        .then(|| format!("\n💡 Update available: v{current} → v{latest} (run: aoe update)\n"))
}

pub async fn print_update_notice() {
    if let Some(notice) = update_notice().await {
        eprint!("{notice}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_newer_version_is_strict_so_a_rerun_never_invalidates_the_cache() {
        for (candidate, baseline, newer) in [
            ("1.0.1", "1.0.0", true),
            ("1.1.0", "1.0.9", true),
            ("2.0.0", "1.9.9", true),
            ("0.5.0", "0.4.5", true),
            ("1.0.0", "1.0.0", false),
            ("0.4.5", "0.4.5", false),
            ("1.0.0", "1.0.1", false),
            ("0.4.0", "0.4.5", false),
            ("1.22.2-nightly.20261108", "1.22.1", true),
            ("1.22.2-nightly.20261109", "1.22.2-nightly.20261108", true),
            ("1.22.2", "1.22.2-nightly.20261108", true),
            ("1.22.2-nightly.20261108", "1.22.2", false),
        ] {
            assert_eq!(
                is_newer_version(candidate, baseline),
                newer,
                "{candidate} vs {baseline}"
            );
        }
    }

    /// A fresh cache from the other channel, or an empty stable one, must not answer the
    /// check. An empty nightly cache does, so polls do not refetch while no nightly exists.
    #[tokio::test]
    async fn check_for_update_refetches_over_a_cache_from_the_other_channel() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let releases = serde_json::json!([
            {
                "tag_name": "nightly-20261109",
                "name": "Agent of Empires v1.22.2-nightly.20261109",
                "prerelease": true,
            },
            { "tag_name": "v1.22.1", "name": "Agent of Empires v1.22.1" },
        ]);
        let app = axum::Router::new().route(
            "/repos/agent-of-empires/agent-of-empires/releases",
            axum::routing::get(move || std::future::ready(axum::Json(releases.clone()))),
        );
        tokio::spawn(async move { axum::serve(listener, app).await });

        for (current, cached_latest, cached_nightly, expected) in [
            ("1.22.0", "1.22.3-nightly.20261201", true, "1.22.1"),
            ("1.22.0", "", false, "1.22.1"),
            (
                "1.22.2-nightly.20261101",
                "9.9.9",
                false,
                "1.22.2-nightly.20261109",
            ),
            ("1.22.2-nightly.20261101", "", true, ""),
        ] {
            let home = tempfile::TempDir::new().unwrap();
            let _env = crate::session::test_support::EnvGuard::set(&[
                ("HOME", home.path().as_os_str()),
                ("XDG_CONFIG_HOME", home.path().as_os_str()),
                ("AOE_UPDATE_API_BASE", std::ffi::OsStr::new(&base)),
            ]);
            save_cache(&UpdateCache {
                checked_at: crate::time::Timestamp::now(),
                latest_version: cached_latest.to_string(),
                releases: vec![],
                nightly: cached_nightly,
            })
            .unwrap();

            let info = check_for_update(current, false).await.unwrap();
            assert_eq!(info.latest_version, expected, "{current}");
        }
    }

    #[tokio::test]
    async fn a_hung_notice_check_is_not_retried_within_the_hour() {
        let github = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", github.local_addr().unwrap());
        let home = tempfile::TempDir::new().unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HOME", home.path().as_os_str()),
            ("XDG_CONFIG_HOME", home.path().as_os_str()),
            ("AOE_UPDATE_API_BASE", std::ffi::OsStr::new(&base)),
        ]);
        let reaches_github = || async {
            tokio::select! {
                _ = github.accept() => true,
                notice = update_notice() => {
                    assert_eq!(notice, None);
                    false
                }
            }
        };

        assert!(reaches_github().await);
        assert!(!reaches_github().await, "retried at once");

        let hour_ago = std::time::SystemTime::now() - NOTICE_RETRY_INTERVAL;
        fs::File::options()
            .write(true)
            .open(notice_attempt_path().unwrap())
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();
        assert!(reaches_github().await, "never retried");

        save_cache(&UpdateCache {
            checked_at: crate::time::Timestamp::now(),
            latest_version: "9999.0.0".to_string(),
            releases: vec![],
            nightly: is_nightly(env!("CARGO_PKG_VERSION")),
        })
        .unwrap();
        assert!(update_notice().await.unwrap().contains("9999.0.0"));
    }

    #[test]
    fn migration_warning_covers_nightly_entry_and_downgrades_only() {
        for (current, target, warn) in [
            ("1.22.1", "1.22.2-nightly.20261108", true),
            ("1.22.2-nightly.20261109", "1.22.2-nightly.20261108", true),
            ("1.22.2-nightly.20261109", "1.22.1", true),
            ("1.22.1", "1.22.0", true),
            ("1.22.2-nightly.20261108", "1.22.2-nightly.20261109", false),
            ("1.22.2-nightly.20261108", "1.22.2", false),
            ("1.22.1", "1.23.0", false),
        ] {
            assert_eq!(
                needs_migration_warning(current, target),
                warn,
                "{current} -> {target}"
            );
        }
    }
}
