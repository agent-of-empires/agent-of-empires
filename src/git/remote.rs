//! Git remote operations: repo cloning and origin-URL parsing.

use std::path::Path;

use super::error::{GitError, Result};
use super::open_repo_at;

/// Clone into `destination`, which must not exist. `shallow` fetches only the
/// latest commit. Killed after 5 minutes, so an unresponsive remote or an SSH
/// prompt cannot hang forever.
#[tracing::instrument(target = "git.fetch", skip_all, fields(url = %redact_url(url), shallow))]
pub fn clone_repo(url: &str, destination: &Path, shallow: bool) -> Result<()> {
    if destination.exists() {
        return Err(GitError::CloneFailed(format!(
            "Destination already exists: {}",
            destination.display()
        )));
    }

    let dest_str = destination
        .to_str()
        .ok_or_else(|| GitError::CloneFailed("Invalid destination path".to_string()))?;

    let mut args = vec!["clone"];
    if shallow {
        args.extend(["--depth", "1"]);
    }
    args.extend(["--", url, dest_str]);

    // Null stdin so an SSH passphrase prompt fails instead of hanging.
    let redacted_url = redact_url(url);
    let redacted_args: Vec<&str> = args
        .iter()
        .map(|a| if *a == url { redacted_url.as_str() } else { *a })
        .collect();
    tracing::debug!(
        target: "git.command",
        args = ?redacted_args,
        "spawning git clone"
    );
    let mut cmd = std::process::Command::new("git");
    cmd.args(&args).stdin(std::process::Stdio::null());

    // The helper does not wait for end of file, so a grandchild inheriting
    // the handles cannot hang the wait past the timeout.
    let timeout = std::time::Duration::from_secs(300);

    match crate::process::run_with_timeout_keeping_tail(&mut cmd, timeout) {
        Ok(Some(output)) if output.status.success() => Ok(()),
        Ok(Some(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(GitError::CloneFailed(stderr))
        }
        Ok(None) => {
            if destination.exists() {
                // Best effort: preserve the clone timeout even if the partial checkout cannot be removed.
                _ = std::fs::remove_dir_all(destination);
            }
            Err(GitError::CloneFailed(
                "Clone timed out after 5 minutes".to_string(),
            ))
        }
        Err(e) => Err(GitError::CloneFailed(format!(
            "Failed to run git clone: {e}"
        ))),
    }
}

/// Strip userinfo (`user:token@`) from a URL so credentials don't reach logs.
fn redact_url(url: &str) -> String {
    if let Some(scheme_end) = url.find("://") {
        let after = &url[scheme_end + 3..];
        if let Some(at_off) = after.find('@') {
            let prefix = &url[..scheme_end + 3];
            let rest = &after[at_off + 1..];
            return format!("{prefix}***@{rest}");
        }
    }
    url.to_string()
}

/// Split a git remote URL into its host and the path segment after it,
/// rejecting any URL that is not a canonical hosted remote: a known scheme
/// (`http`/`https`/`ssh`) or SSH shorthand (`user@host:path`). Local schemes
/// (`file://`), bare/absolute filesystem paths, and relative paths all
/// return `None` so they can never be mistaken for a hosted `owner/repo`.
fn split_host_and_path(url: &str) -> Option<(&str, &str)> {
    if !url.contains("://") {
        // SSH shorthand: git@host:owner/repo.git
        let colon_pos = url.find(':')?;
        let userinfo = &url[..colon_pos];
        if !userinfo.contains('@') {
            return None;
        }
        let path = &url[colon_pos + 1..];
        // An absolute path (`git@host:/foo/bar.git`) is a filesystem path,
        // not a hosted owner/repo slug; reject it.
        if path.starts_with('/') {
            return None;
        }
        let host = userinfo.rsplit_once('@').map_or(userinfo, |(_, h)| h);
        if host.is_empty() {
            return None;
        }
        return Some((host, path));
    }

    let (scheme, without_scheme) = url.split_once("://")?;
    if !matches!(scheme, "http" | "https" | "ssh") {
        return None;
    }
    let slash_pos = without_scheme.find('/')?;
    let host_part = &without_scheme[..slash_pos];
    let host = host_part.rsplit_once('@').map_or(host_part, |(_, h)| h);
    if host.is_empty() {
        return None;
    }
    Some((host, &without_scheme[slash_pos + 1..]))
}

/// The owner segment of a hosted remote URL, via
/// [`parse_slug_from_remote_url`] so a local path's first component can never
/// pass as one.
pub(crate) fn parse_owner_from_remote_url(url: &str) -> Option<String> {
    parse_slug_from_remote_url(url)
        .and_then(|s| s.split_once('/').map(|(owner, _)| owner.to_string()))
}

/// The owner from a repo's `origin` remote, or `None` when there is no repo,
/// no origin, or no parse.
pub fn get_remote_owner(path: &Path) -> Option<String> {
    let repo = open_repo_at(path).ok()?;
    let remote = repo.find_remote("origin").ok()?;
    let url = remote.url().ok()?;
    parse_owner_from_remote_url(url)
}

/// The bare owner for display plus an `owner@host` key for grouping, from one
/// parse, so two same-named owners on different hosts never share a bucket.
/// `None` under the same conditions as [`parse_owner_from_remote_url`].
pub(crate) fn parse_owner_with_key_from_remote_url(url: &str) -> Option<(String, String)> {
    let owner = parse_owner_from_remote_url(url)?;
    let (host, _) = split_host_and_path(url)?;
    // Hostnames are case-insensitive, so two spellings of one host must not
    // produce two buckets.
    let key = format!("{owner}@{}", host.to_ascii_lowercase());
    Some((owner, key))
}

/// `parse_owner_with_key_from_remote_url` against a repo's `origin`, in one
/// lookup. `None` under the same conditions as [`get_remote_owner`].
pub fn get_remote_owner_with_key(path: &Path) -> Option<(String, String)> {
    let repo = open_repo_at(path).ok()?;
    let remote = repo.find_remote("origin").ok()?;
    let url = remote.url().ok()?;
    parse_owner_with_key_from_remote_url(url)
}

/// The `owner/repo` slug of a remote URL, without any `.git` suffix or
/// trailing slash. `None` unless the URL is a canonical hosted repo: an
/// `http`, `https` or `ssh` scheme, or SSH shorthand, with exactly an
/// `owner/repo` path.
pub(crate) fn parse_slug_from_remote_url(url: &str) -> Option<String> {
    let (_, path) = split_host_and_path(url)?;
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut segments = path.split('/').filter(|s| !s.is_empty());
    let owner = segments.next()?;
    let repo = segments.next()?;
    // A hosted repo is exactly `owner/repo`; anything deeper is not one.
    if segments.next().is_some() {
        return None;
    }
    Some(format!("{}/{}", owner, repo))
}

/// A repo's `origin` URL verbatim, unparsed, for the CityHall bundle.
pub fn get_remote_url(path: &Path) -> Option<String> {
    let repo = open_repo_at(path).ok()?;
    let remote = repo.find_remote("origin").ok()?;
    remote.url().ok().map(str::to_string)
}

/// The slug from a repo's `origin` remote, or `None` when there is no repo,
/// no origin, or no parse.
pub fn get_remote_slug(path: &Path) -> Option<String> {
    let repo = open_repo_at(path).ok()?;
    let remote = repo.find_remote("origin").ok()?;
    let url = remote.url().ok()?;
    parse_slug_from_remote_url(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_repo_refuses_an_existing_directory_and_reads_a_dash_url_as_a_repository() {
        // A developer's `protocol.file.allow=never` would fail the local clones.
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ])
        .and_unset(&[
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_ALLOW_PROTOCOL",
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing");
        let err = clone_repo(missing.to_str().unwrap(), tmp.path(), false).unwrap_err();
        assert!(
            err.to_string().contains("Destination already exists"),
            "{err}"
        );
        for shallow in [false, true] {
            let err = clone_repo("--no-hardlinks", &missing, shallow).unwrap_err();
            assert!(err.to_string().contains("--no-hardlinks"), "{err}");
        }
        let source = tmp.path().join("source.git");
        git2::Repository::init_bare(&source).unwrap();
        for shallow in [false, true] {
            let dest = tmp.path().join(format!("clone-{shallow}"));
            clone_repo(source.to_str().unwrap(), &dest, shallow).unwrap();
            assert!(git2::Repository::open(&dest).is_ok());
        }
    }

    /// The key scopes the owner by host, lowercased, so one login on two
    /// hosts never shares a bucket and two spellings of one host always do.
    /// A non-hosted remote resolves to no identity at all.
    #[test]
    fn parse_owner_with_key_scopes_identity_by_lowercased_host() {
        let cases = [
            ("git@github.com:acme/x.git", Some("acme@github.com")),
            ("https://gitlab.com/acme/y.git", Some("acme@gitlab.com")),
            ("git@GitHub.COM:acme/x.git", Some("acme@github.com")),
            ("https://GitHub.com/acme/x.git", Some("acme@github.com")),
            ("file:///srv/git/foo.git", None),
        ];
        for (url, key) in cases {
            assert_eq!(
                parse_owner_with_key_from_remote_url(url),
                key.map(|key| ("acme".to_string(), key.to_string())),
                "{url}"
            );
        }
    }
}
