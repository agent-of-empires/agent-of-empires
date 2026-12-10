//! Adds featured-index pins for plugin releases published since the newest pinned one.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use toml_edit::DocumentMut;

const INDEX_PATH: &str = "plugins/featured.toml";
const MANIFEST_FILE: &str = "aoe-plugin.toml";

/// Pin featured plugin releases newer than the newest pinned version
#[derive(Parser)]
struct Args {
    /// Write one line per added pin naming the source tree it was hashed from
    #[arg(long)]
    summary: Option<PathBuf>,
    /// Index to bump; the workflow gives each plugin its own copy
    #[arg(long, default_value = INDEX_PATH)]
    index: PathBuf,
    /// Pin only this plugin id
    #[arg(long, value_name = "ID")]
    only: Option<String>,
    /// Print the featured plugin ids, one per line, and exit
    #[arg(long)]
    list_ids: bool,
}

fn main() {
    let args = Args::parse();
    if args.list_ids {
        match list_ids(&args.index) {
            Ok(()) => return,
            Err(error) => {
                eprintln!("{error:#}");
                std::process::exit(1);
            }
        }
    }
    match bump(&args.index, args.only.as_deref(), args.summary.as_deref()) {
        Ok(0) => println!("Featured pins are current."),
        Ok(added) => println!("Added {added} pin(s) to {}.", args.index.display()),
        Err(error) => {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
    }
}

/// The plugin ids the index knows, in file order, so one run can cover them.
fn list_ids(path: &Path) -> Result<()> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let document: DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let plugins = document
        .get("plugins")
        .and_then(|plugins| plugins.as_table())
        .ok_or_else(|| anyhow!("{} has no [plugins] table", path.display()))?;
    for (id, _) in plugins.iter() {
        println!("{id}");
    }
    Ok(())
}

/// The ids a run covers: all of them, or the one it was asked for.
fn selected_ids(ids: Vec<String>, only: Option<&str>) -> Result<Vec<String>> {
    let Some(only) = only else {
        return Ok(ids);
    };
    let selected: Vec<String> = ids.into_iter().filter(|id| id == only).collect();
    if selected.is_empty() {
        bail!("the index has no featured entry {only}");
    }
    Ok(selected)
}

/// One release pin, kept so `--summary` can name the source tree behind it.
struct Pin {
    id: String,
    version: semver::Version,
    tag: String,
    repository: String,
}

impl Pin {
    /// A reviewers' line: the hash says nothing readable, so a pinned release is
    /// only reviewable through the tree it was hashed from.
    fn review_line(&self) -> String {
        format!(
            "- {} {}: https://github.com/{}/tree/{}",
            self.id, self.version, self.repository, self.tag
        )
    }
}

/// Pins every release above a plugin's newest pinned version, so an install naming
/// any published `@ref` verifies. Returns how many pins were added.
fn bump(path: &Path, only: Option<&str>, summary: Option<&Path>) -> Result<usize> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut document: DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let plugins = document
        .get_mut("plugins")
        .and_then(|plugins| plugins.as_table_mut())
        .ok_or_else(|| anyhow!("{} has no [plugins] table", path.display()))?;

    let mut added = 0;
    let mut pins = Vec::new();
    let mut failures = Vec::new();
    let ids = selected_ids(plugins.iter().map(|(id, _)| id.to_owned()).collect(), only)?;
    for id in ids {
        let entry = plugins
            .get_mut(&id)
            .and_then(|entry| entry.as_table_mut())
            .ok_or_else(|| anyhow!("featured entry {id} is not a table"))?;
        let Some(repository) = entry
            .get("source")
            .and_then(|source| source.as_str())
            .and_then(|source| source.strip_prefix("gh:"))
        else {
            continue;
        };
        let repository = repository.to_owned();
        let versions = entry
            .get_mut("versions")
            .and_then(|versions| versions.as_inline_table_mut())
            .ok_or_else(|| anyhow!("featured entry {id} has no inline `versions` table"))?;

        let newest = versions
            .iter()
            .filter_map(|(pinned, _)| semver::Version::parse(pinned).ok())
            .max();
        let missing = match published_releases(&repository) {
            Ok(releases) => releases_to_pin(releases, newest.as_ref()),
            Err(error) => {
                failures.push(format!("{id} ({repository}): {error:#}"));
                continue;
            }
        };

        if let Some((left, right)) = ambiguous_versions(&missing) {
            failures.push(format!(
                "{id} ({repository}): tags {left} and {right} name one version"
            ));
            continue;
        }

        // Oldest first, and stop at the first failure: a newer pin would raise
        // this plugin's newest pinned version past it, so the failed release
        // would never be retried. A release the featured installer refuses
        // anyway is skipped instead, so it does not block the ones above it.
        for (version, tag) in missing {
            match tree_hash_at(&repository, &tag) {
                Ok(hash) => {
                    println!("  {id} {version} {hash}");
                    versions.insert(version.to_string(), hash.into());
                    pins.push(Pin {
                        id: id.clone(),
                        version,
                        tag,
                        repository: repository.clone(),
                    });
                    added += 1;
                }
                Err(Unpinned::Skipped(reason)) => {
                    println!("  {id} {version} not pinned: {reason}");
                }
                Err(Unpinned::Failed(error)) => {
                    failures.push(format!("{id} ({repository} at {tag}): {error:#}"));
                    break;
                }
            }
        }
        // `insert` gives the last value a trailing space the hand-written rows lack.
        for (_, value) in versions.iter_mut() {
            value.decor_mut().set_suffix("");
        }
    }

    if added > 0 {
        std::fs::write(path, document.to_string())
            .with_context(|| format!("writing {}", path.display()))?;
    }
    if let Some(summary) = summary {
        write_summary(summary, &pins)?;
    }
    if !failures.is_empty() {
        bail!(
            "could not pin {} release(s):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    Ok(added)
}

/// Written even when some releases failed to pin, because the pins that did land
/// are committed and each one needs its source tree named for review.
fn write_summary(path: &Path, pins: &[Pin]) -> Result<()> {
    let mut body = String::new();
    for pin in pins {
        body.push_str(&pin.review_line());
        body.push('\n');
    }
    std::fs::write(path, body).with_context(|| format!("writing {}", path.display()))
}

/// The releases a plugin still needs pinned: everything above its newest pinned
/// version, oldest first, so a backfill reads in order. Compares versions rather
/// than release dates, because the pin key is the version.
fn releases_to_pin(
    mut releases: Vec<(semver::Version, String)>,
    newest: Option<&semver::Version>,
) -> Vec<(semver::Version, String)> {
    releases.retain(|(version, _)| newest.is_none_or(|newest| version > newest));
    releases.sort_by(|left, right| left.0.cmp(&right.0));
    releases
}

/// Sorted releases can hold one version twice (`v1.2.3` and `1.2.3`) while the
/// tags point at different trees, so that version has no unambiguous pin.
fn ambiguous_versions(releases: &[(semver::Version, String)]) -> Option<(&str, &str)> {
    releases.windows(2).find_map(|pair| match pair {
        [(version, left), (next, right)] if version == next => {
            Some((left.as_str(), right.as_str()))
        }
        _ => None,
    })
}

/// Published stable GitHub Releases, because that is what an install without an
/// explicit `@ref` resolves: a bare tag can be unpublished or a prerelease, and
/// pinning one would raise the floor past the release that installs resolve.
fn published_releases(repository: &str) -> Result<Vec<(semver::Version, String)>> {
    let output = Command::new("gh")
        .args([
            "release",
            "list",
            "--repo",
            repository,
            "--limit",
            "1000",
            "--json",
            "tagName,isDraft,isPrerelease",
        ])
        .env("GH_PROMPT_DISABLED", "1")
        .output()
        .with_context(|| format!("listing releases of {repository} (is gh on PATH?)"))?;
    if !output.status.success() {
        bail!(
            "gh release list {repository} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let releases: Vec<Release> = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("reading the release list of {repository}"))?;
    Ok(releases
        .into_iter()
        .filter(|release| !release.is_draft && !release.is_prerelease)
        .filter_map(|release| {
            release_version(&release.tag_name).map(|version| (version, release.tag_name))
        })
        .collect())
}

#[derive(serde::Deserialize)]
struct Release {
    #[serde(rename = "tagName")]
    tag_name: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    #[serde(rename = "isPrerelease")]
    is_prerelease: bool,
}

/// `v1.2.3` and `1.2.3` both name version `1.2.3`; a prerelease is not what an
/// install without a `@ref` resolves, so it is not pinned.
fn release_version(tag: &str) -> Option<semver::Version> {
    let version = semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag)).ok()?;
    version.pre.is_empty().then_some(version)
}

/// Why a release got no pin. `Skipped` moves a plugin's floor past a release the
/// featured installer would refuse anyway; `Failed` is a transient problem, so
/// nothing above it is pinned and the next run retries from there.
enum Unpinned {
    Skipped(String),
    Failed(anyhow::Error),
}

fn tree_hash_at(repository: &str, tag: &str) -> Result<String, Unpinned> {
    let temp = tempfile::tempdir().map_err(failed)?;
    let tree = temp.path().join("tree");
    let url = repository_url(repository);
    let output = Command::new("git")
        .args([
            "-c",
            "core.autocrlf=false",
            "clone",
            "--quiet",
            "--depth",
            "1",
            "--branch",
            tag,
            "--",
            &url,
        ])
        .arg(&tree)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map_err(failed)?;
    if !output.status.success() {
        return Err(Unpinned::Failed(anyhow!(
            "git clone {url} at {tag} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    std::fs::remove_dir_all(tree.join(".git")).map_err(failed)?;
    let manifest =
        std::fs::read_to_string(tree.join(MANIFEST_FILE)).map_err(manifest_read_error)?;
    featurable(&manifest).map_err(|error| Unpinned::Skipped(format!("{error:#}")))?;
    aoe_plugin_api::integrity::tree_hash(&tree).map_err(|error| {
        Unpinned::Failed(anyhow!(error).context(format!("hashing {repository} at {tag}")))
    })
}

fn failed(error: impl Into<anyhow::Error>) -> Unpinned {
    Unpinned::Failed(error.into())
}

/// A release tree without a manifest is not a plugin release, so it is skipped
/// rather than blocking the releases above it. Any other read error is retried.
fn manifest_read_error(error: std::io::Error) -> Unpinned {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            Unpinned::Skipped(format!("the release tree has no {MANIFEST_FILE}"))
        }
        _ => Unpinned::Failed(anyhow!(error).context(format!("reading {MANIFEST_FILE}"))),
    }
}

/// The featured installer refuses a release-binary worker, so pinning one would
/// only add an entry no install can use.
fn featurable(manifest_toml: &str) -> Result<()> {
    let manifest = aoe_plugin_api::PluginManifest::from_toml_str(manifest_toml)
        .map_err(|error| anyhow!("{MANIFEST_FILE} does not parse: {error}"))?;
    if matches!(
        manifest.runtime,
        Some(aoe_plugin_api::RuntimeSpec::ReleaseBinary { .. })
    ) {
        bail!(
            "{} ships a release-binary worker, which the featured index cannot pin",
            manifest.id
        );
    }
    Ok(())
}

fn repository_url(repository: &str) -> String {
    format!("https://github.com/{repository}.git")
}

#[cfg(test)]
mod tests {
    use super::{
        ambiguous_versions, featurable, manifest_read_error, release_version, releases_to_pin,
        selected_ids, Pin, Unpinned,
    };

    fn version(text: &str) -> semver::Version {
        semver::Version::parse(text).expect("test version parses")
    }

    fn tagged(versions: &[&str]) -> Vec<(semver::Version, String)> {
        versions
            .iter()
            .map(|text| (version(text), format!("v{text}")))
            .collect()
    }

    fn tags(selected: &[(semver::Version, String)]) -> Vec<String> {
        selected.iter().map(|(_, tag)| tag.clone()).collect()
    }

    #[test]
    fn pins_every_release_above_the_newest_pinned_one_oldest_first() {
        let above = releases_to_pin(
            tagged(&["1.0.0", "1.2.0", "1.1.0", "0.9.0"]),
            Some(&version("1.1.0")),
        );
        assert_eq!(tags(&above), vec!["v1.2.0"]);

        let backfill = releases_to_pin(tagged(&["0.2.0", "0.1.0"]), Some(&version("0.0.9")));
        assert_eq!(tags(&backfill), vec!["v0.1.0", "v0.2.0"]);

        let unpinned = releases_to_pin(tagged(&["0.2.0", "0.1.0"]), None);
        assert_eq!(
            tags(&unpinned),
            vec!["v0.1.0", "v0.2.0"],
            "nothing pinned yet"
        );
    }

    #[test]
    fn one_version_with_two_tags_is_reported_rather_than_picked() {
        let releases = vec![
            (version("1.0.0"), "v1.0.0".to_owned()),
            (version("1.1.0"), "1.1.0".to_owned()),
            (version("1.1.0"), "v1.1.0".to_owned()),
        ];
        assert_eq!(ambiguous_versions(&releases), Some(("1.1.0", "v1.1.0")));
        assert_eq!(ambiguous_versions(&releases[..2]), None);
    }

    #[test]
    fn a_release_binary_worker_is_not_pinned() {
        let manifest = |runtime: &str| {
            format!(
                "id = \"acme.thing\"\nname = \"Thing\"\nversion = \"1.0.0\"\napi_version = 2\n\
                 capabilities = [\"runtime.worker\"]\n[runtime]\n{runtime}"
            )
        };
        featurable(&manifest("kind = \"command\"\ncommand = [\"bin/w\"]"))
            .expect("a command worker is featurable");
        let error = featurable(&manifest(
            "kind = \"release-binary\"\nasset = \"w\"\nbin = \"bin/w\"",
        ))
        .expect_err("a release-binary worker has no source tree to pin");
        assert!(error.to_string().contains("release-binary"), "{error:#}");
    }

    #[test]
    fn a_missing_manifest_skips_the_release_instead_of_blocking_it() {
        let missing = manifest_read_error(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(matches!(missing, Unpinned::Skipped(_)));

        let denied =
            manifest_read_error(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert!(matches!(denied, Unpinned::Failed(_)));
    }

    #[test]
    fn a_run_covers_one_plugin_only_when_asked() {
        let ids = || vec!["acme.one".to_owned(), "acme.two".to_owned()];
        assert_eq!(selected_ids(ids(), None).unwrap(), ids());
        assert_eq!(
            selected_ids(ids(), Some("acme.two")).unwrap(),
            vec!["acme.two"]
        );
        let error = selected_ids(ids(), Some("acme.typo")).unwrap_err();
        assert!(error.to_string().contains("acme.typo"), "{error:#}");
    }

    #[test]
    fn a_pin_names_the_source_tree_a_reviewer_reads() {
        let pin = Pin {
            id: "acme.thing".to_owned(),
            version: version("1.2.0"),
            tag: "v1.2.0".to_owned(),
            repository: "acme/plugin-thing".to_owned(),
        };
        assert_eq!(
            pin.review_line(),
            "- acme.thing 1.2.0: https://github.com/acme/plugin-thing/tree/v1.2.0"
        );
    }

    #[test]
    fn release_tags_are_versioned_with_or_without_a_v_prefix() {
        assert_eq!(release_version("v1.2.3"), Some(version("1.2.3")));
        assert_eq!(release_version("1.2.3"), Some(version("1.2.3")));
        assert_eq!(release_version("v1.2"), None, "not a release version");
        assert_eq!(release_version("nightly"), None);
        assert_eq!(
            release_version("v2.0.0-rc.1"),
            None,
            "an install with no @ref never resolves a prerelease"
        );
    }
}
