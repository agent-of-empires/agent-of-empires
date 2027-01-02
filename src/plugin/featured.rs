//! The curated / featured plugin index.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::featured_remote::SignedList;

const EMBEDDED: &str = include_str!("../../plugins/featured.toml");

/// The verified repository and exact index content that authorized a candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VerifiedEntry {
    source: String,
    fingerprint: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeaturedEntry {
    pub source: String,
    pub versions: BTreeMap<String, String>,
    /// Withdrawn versions, never pinned again: hosts merge lists of different ages, so
    /// only a permanent withdrawal gives them all the same answer.
    #[serde(default)]
    pub revoked: BTreeSet<String>,
    /// The plugin's manifest declares `[suggestions]`; the Marketplace marks it
    /// without fetching the manifest.
    #[serde(default)]
    pub suggestions: bool,
    /// Agent ids the plugin provides, so a missing plugin can be named for them.
    #[serde(default)]
    pub provides_agents: Vec<String>,
    #[serde(skip)]
    verified: Option<VerifiedEntry>,
}

/// How a user replaces an installed version that was withdrawn. Each Client words it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Withdrawn {
    /// An update installs a pinned release.
    Update,
    /// Only an uninstall and a new install do, because of how it was installed.
    Reinstall,
    NoReplacement,
}

/// Why a fetched candidate is not a release this build vouches for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinMismatch {
    /// The candidate's version has no vetted tree in the index.
    Unpinned,
    /// The version is vetted, but the fetched tree is a different one.
    TreeHash,
}

impl FeaturedEntry {
    pub(super) fn verified_identity(&self) -> Result<&VerifiedEntry> {
        self.verified
            .as_ref()
            .filter(|identity| identity.source.eq_ignore_ascii_case(&self.source))
            .context("featured entry has no verified provenance; refresh the featured list and review the candidate again")
    }

    fn bind_verified(&mut self, fingerprint: &str) {
        self.verified = Some(VerifiedEntry {
            source: self.source.to_ascii_lowercase(),
            fingerprint: fingerprint.to_owned(),
        });
    }

    pub fn verifies(&self, tree_hash: &str) -> bool {
        self.versions.values().any(|v| v == tree_hash)
    }

    pub fn is_pinned_version(&self, version: &str) -> bool {
        self.versions.contains_key(version)
    }

    /// Which pin a release tag (`v1.2.3`, `1.2.3`, or an equivalent partial
    /// spelling like `v1.2` for `1.2.0`) names.
    pub(super) fn pinned_version_for_tag(&self, tag: &str) -> Option<&str> {
        let trimmed = tag.trim();
        let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
        if let Some((version, _)) = self.versions.get_key_value(bare) {
            return Some(version);
        }
        if let Some(parsed) = parse_orderable_version(trimmed) {
            return self.versions.keys().find_map(|version| {
                (parse_orderable_version(version).as_ref() == Some(&parsed))
                    .then_some(version.as_str())
            });
        }
        let numeric = numeric_version(trimmed)?;
        self.versions.keys().find_map(|version| {
            (numeric_version(version).as_ref() == Some(&numeric)).then_some(version.as_str())
        })
    }

    /// `None` only when `version` is pinned at exactly `tree_hash`: the version
    /// that shipped the tree is part of the attestation.
    pub fn pin_mismatch(&self, version: &str, tree_hash: &str) -> Option<PinMismatch> {
        match self.versions.get(version) {
            None => Some(PinMismatch::Unpinned),
            Some(pinned) if pinned != tree_hash => Some(PinMismatch::TreeHash),
            Some(_) => None,
        }
    }

    /// Pinned stable versions ordered newest first.
    pub fn pinned_versions_desc(&self) -> Vec<&str> {
        let mut parsed: Vec<(semver::Version, &str)> = self
            .versions
            .keys()
            .filter_map(|raw| {
                let version = parse_orderable_version(raw)?;
                version.pre.is_empty().then_some((version, raw.as_str()))
            })
            .collect();
        parsed.sort_by(|(a, a_raw), (b, b_raw)| b.cmp_precedence(a).then_with(|| b_raw.cmp(a_raw)));
        parsed.into_iter().map(|(_, raw)| raw).collect()
    }

    /// Newest pinned stable version in this entry.
    pub fn newest_pinned_version(&self) -> Option<&str> {
        self.pinned_versions_desc().into_iter().next()
    }

    /// Pinned stable versions that can replace an unpinned `latest_tag` (newest first):
    /// strictly below `latest_tag` (when orderable) and above `installed_version`
    /// (or equal when `include_equal` is true).
    pub fn pinned_fallback_versions(
        &self,
        latest_tag: &str,
        installed_version: Option<&str>,
        include_equal: bool,
    ) -> Vec<String> {
        self.pinned_versions_desc()
            .into_iter()
            .filter(|candidate| {
                if let Some(ordering) = version_ordering(candidate, latest_tag) {
                    if !ordering.is_lt() {
                        return false;
                    }
                }
                installed_version.is_none_or(|installed| {
                    version_ordering(candidate, installed).is_some_and(|ordering| {
                        ordering.is_gt() || (include_equal && ordering.is_eq())
                    })
                })
            })
            .map(str::to_owned)
            .collect()
    }
}

/// Parse a release version or tag (`v1.2.3`, `1.2.3`, or a partial numeric
/// version like `1.0`) as semver.
pub(super) fn parse_orderable_version(raw: &str) -> Option<semver::Version> {
    let trimmed = raw.trim();
    let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let padded = match numeric_version(bare).as_deref() {
        Some([major]) => format!("{major}.0.0"),
        Some([major, minor]) => format!("{major}.{minor}.0"),
        Some([major, minor, patch]) => format!("{major}.{minor}.{patch}"),
        _ => bare.to_owned(),
    };
    semver::Version::parse(&padded).ok()
}

/// Dotted numeric components with trailing zeros stripped so `1.0` and `1.0.0`
/// compare equal, or `None` when any component is not numeric.
fn numeric_version(version: &str) -> Option<Vec<u64>> {
    let trimmed = version.trim();
    let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let mut parts: Vec<u64> = bare
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    while parts.len() > 1 && parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}

/// Order two version strings by semver precedence (padding partial versions) or
/// numerically when semver cannot parse them.
pub(super) fn version_ordering(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    if let (Some(left), Some(right)) = (
        parse_orderable_version(left),
        parse_orderable_version(right),
    ) {
        return Some(left.cmp_precedence(&right));
    }
    match (numeric_version(left), numeric_version(right)) {
        (Some(left), Some(right)) => Some(left.cmp(&right)),
        _ => None,
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FeaturedIndex {
    #[serde(default)]
    plugins: BTreeMap<String, FeaturedEntry>,
}

impl FeaturedIndex {
    /// The built-in list with the stored signed list merged in. No network.
    pub fn load() -> Result<Self> {
        #[cfg(debug_assertions)]
        if let Ok(path) = std::env::var("AOE_FEATURED_INDEX_PATH") {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading AOE_FEATURED_INDEX_PATH {path}"))?;
            return Self::from_verified_toml(&text);
        }
        let mut index = Self::from_verified_toml(EMBEDDED)?;
        if let Some(list) = super::featured_remote::cached() {
            index.merge(list)?;
        }
        Ok(index)
    }

    fn from_verified_toml(text: &str) -> Result<Self> {
        let mut index = Self::from_toml_str(text)?;
        let fingerprint = aoe_plugin_api::PluginManifest::hash_bytes(text.as_bytes());
        for entry in index.plugins.values_mut() {
            entry.bind_verified(&fingerprint);
        }
        Ok(index)
    }

    /// Adds the pins and withdrawals of plugins this build knows, from the same repository.
    /// Everything else about an entry stays as built in.
    fn merge(&mut self, list: SignedList) -> Result<()> {
        let fingerprint = list.verified_payload_fingerprint()?.to_owned();
        for (id, listed) in list.plugins {
            let Some(entry) = self.plugins.get_mut(&id) else {
                continue;
            };
            if !entry.source.eq_ignore_ascii_case(&listed.source) {
                tracing::warn!(target: "plugin.install", plugin = %id, source = %listed.source, "the signed featured list names another repository; ignoring its entry");
                continue;
            }
            for (version, tree_hash) in listed.versions {
                entry.versions.entry(version).or_insert(tree_hash);
            }
            entry.revoked.extend(listed.revoked);
            entry.versions.retain(|v, _| !entry.revoked.contains(v));
            entry.bind_verified(&fingerprint);
        }
        Ok(())
    }

    pub fn from_toml_str(text: &str) -> Result<Self> {
        let index: Self = toml::from_str(text).context("parsing featured plugin index")?;
        index.validate_agent_providers()?;
        index.validate_revocations()?;
        Ok(index)
    }

    fn validate_revocations(&self) -> Result<()> {
        for (id, entry) in &self.plugins {
            if let Some(version) = entry.versions.keys().find(|v| entry.revoked.contains(*v)) {
                bail!("featured plugin `{id}` both pins and revokes {version}");
            }
        }
        Ok(())
    }

    fn validate_agent_providers(&self) -> Result<()> {
        let mut seen = BTreeMap::new();
        for (id, entry) in &self.plugins {
            for agent in &entry.provides_agents {
                if let Some(first) = seen.insert(agent.as_str(), id.as_str()) {
                    bail!("featured agent `{agent}` is provided by both `{first}` and `{id}`");
                }
            }
        }
        Ok(())
    }

    /// The featured plugin id and entry that provides agent `tool`.
    pub fn provider_of_agent(&self, tool: &str) -> Option<(&str, &FeaturedEntry)> {
        self.plugins
            .iter()
            .find(|(_, entry)| entry.provides_agents.iter().any(|agent| agent == tool))
            .map(|(id, entry)| (id.as_str(), entry))
    }

    /// Every agent id a featured entry provides.
    pub fn provided_agents(&self) -> impl Iterator<Item = &str> {
        self.plugins
            .values()
            .flat_map(|entry| entry.provides_agents.iter().map(String::as_str))
    }

    pub fn get(&self, id: &str) -> Option<&FeaturedEntry> {
        self.plugins.get(id)
    }

    pub fn for_source(&self, slug: &str) -> Option<&FeaturedEntry> {
        self.plugins
            .values()
            .find(|e| e.source.eq_ignore_ascii_case(slug))
    }

    /// The withdrawn versions of each plugin that has some.
    pub fn revoked(&self) -> impl Iterator<Item = (&str, &BTreeSet<String>)> {
        let plugins = self.plugins.iter().map(|(id, e)| (id.as_str(), &e.revoked));
        plugins.filter(|(_, revoked)| !revoked.is_empty())
    }

    pub fn is_revoked(&self, id: &str, version: &str) -> bool {
        self.get(id).is_some_and(|e| e.revoked.contains(version))
    }

    /// Changes with the pins and withdrawals of `id`; `None` when it is not featured. An update
    /// check made under another one may offer a withdrawn release.
    pub fn revision(&self, id: &str) -> Option<String> {
        let entry = self.get(id)?;
        let policy = format!("{:?}{:?}", entry.versions, entry.revoked);
        Some(aoe_plugin_api::PluginManifest::hash_bytes(
            policy.as_bytes(),
        ))
    }

    pub fn withdrawn(&self, id: &str, version: &str, source: Option<&str>) -> Option<Withdrawn> {
        let entry = self.get(id).filter(|e| e.revoked.contains(version))?;
        // An update takes a new release only for a repository installed without a ref.
        let updates = source.is_some_and(|s| s.starts_with("gh:") && !s.contains('@'));
        Some(match (entry.versions.is_empty(), updates) {
            (true, _) => Withdrawn::NoReplacement,
            (false, true) => Withdrawn::Update,
            (false, false) => Withdrawn::Reinstall,
        })
    }

    /// The terminal and log text for a withdrawn installed version.
    pub fn withdrawal_notice(
        &self,
        id: &str,
        name: &str,
        version: &str,
        source: Option<&str>,
    ) -> Option<String> {
        let fix = match self.withdrawn(id, version, source)? {
            Withdrawn::Update => format!("To get a replacement, run: aoe plugin update {id}"),
            Withdrawn::Reinstall => format!(
                "To get a replacement, run: aoe plugin uninstall {id}, then: aoe plugin install {}",
                self.get(id)?.source
            ),
            Withdrawn::NoReplacement => format!(
                "There is no replacement yet. Check again later, or run: aoe plugin uninstall {id}"
            ),
        };
        let name = if name.is_empty() { id } else { name };
        Some(format!(
            "{name} {version} was withdrawn, so AoE no longer runs it. {fix}"
        ))
    }

    pub fn is_featured_source(&self, slug: &str) -> bool {
        self.for_source(slug).is_some()
    }

    pub fn offers_suggestions(&self) -> bool {
        self.plugins.values().any(|e| e.suggestions)
    }

    pub fn declares_suggestions(&self, slug: &str) -> bool {
        self.plugins
            .values()
            .any(|e| e.suggestions && e.source.eq_ignore_ascii_case(slug))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_up_by_id_and_verifies_any_vetted_hash() {
        FeaturedIndex::from_toml_str(EMBEDDED).expect("embedded featured.toml must parse");
        let index = FeaturedIndex::from_toml_str(
            r#"
[plugins."agent-of-empires.example"]
source = "gh:agent-of-empires/example"
versions = { "1.0" = "sha256:aaa", "1.1" = "sha256:bbb" }
"#,
        )
        .unwrap();

        let entry = index.get("agent-of-empires.example").expect("present");
        assert!(
            entry.verified_identity().is_err(),
            "parsing an index alone must not authorize publication"
        );
        assert_eq!(entry.source, "gh:agent-of-empires/example");
        assert_eq!(
            entry.versions.get("1.0").map(String::as_str),
            Some("sha256:aaa")
        );
        assert!(index.get("acme.absent").is_none());

        assert!(index.is_featured_source("gh:agent-of-empires/example"));
        assert!(
            index.is_featured_source("gh:Agent-Of-Empires/Example"),
            "the source match is case-insensitive"
        );
        assert!(!index.is_featured_source("gh:someone/else"));

        assert!(!entry.suggestions, "suggestions defaults to off");
        assert!(
            FeaturedIndex::from_toml_str(
                "[plugins.\"a.b\"]\nsource = \"gh:acme/x\"\nversions = {}\nsuggestion = true\n"
            )
            .is_err(),
            "a typoed key must fail the parse, not default off"
        );
        assert!(!index.declares_suggestions("gh:agent-of-empires/example"));
        let flagged = FeaturedIndex::from_toml_str(
            "[plugins.\"a.b\"]\nsource = \"gh:Acme/Tracker\"\nsuggestions = true\nversions = {}\n",
        )
        .unwrap();
        assert!(flagged.declares_suggestions("gh:acme/tracker"));
        assert!(!flagged.declares_suggestions("gh:acme/other"));

        assert!(entry.verifies("sha256:aaa"));
        assert!(entry.verifies("sha256:bbb"));
        assert!(!entry.verifies("sha256:ccc"));

        assert!(entry.is_pinned_version("1.0"));
        assert!(entry.pinned_version_for_tag("v1.0.0").is_some());
        assert!(entry.pinned_version_for_tag("v1").is_some());
        assert!(!entry.pinned_version_for_tag("v1.0.1").is_some());
        assert!(!entry.is_pinned_version("1.2"));
        assert_eq!(entry.pin_mismatch("1.0", "sha256:aaa"), None);
        assert_eq!(
            entry.pin_mismatch("1.0", "sha256:bbb"),
            Some(PinMismatch::TreeHash),
            "a tree vetted at another version does not vouch for this one"
        );
        assert_eq!(
            entry.pin_mismatch("1.2", "sha256:ccc"),
            Some(PinMismatch::Unpinned)
        );
    }

    #[test]
    fn pinned_fallback_versions_orders_and_bounds_by_latest_and_installed() {
        let index = FeaturedIndex::from_toml_str(
            r#"
[plugins."agent-of-empires.desks"]
source = "gh:agent-of-empires/plugin-desks"
versions = { "0.9.0" = "sha256:a", "0.27.0" = "sha256:b", "0.30.0" = "sha256:c", "0.31.0-rc.1" = "sha256:d", "not-a-version" = "sha256:e" }
"#,
        )
        .unwrap();
        let entry = index.get("agent-of-empires.desks").unwrap();
        assert!(entry.pinned_version_for_tag("v0.30.0").is_some());
        assert!(entry.pinned_version_for_tag("0.30.0").is_some());
        assert!(entry.pinned_version_for_tag("v0.30").is_some());
        assert!(entry.pinned_version_for_tag("0.30").is_some());
        assert!(!entry.pinned_version_for_tag("v0.30.1").is_some());
        assert!(!entry.pinned_version_for_tag("v0.30.0-rc.1").is_some());
        assert!(!entry.pinned_version_for_tag("v0.30.0+build.1").is_some());
        assert!(!entry.pinned_version_for_tag("v0.31.0").is_some());
        assert!(!entry.pinned_version_for_tag("v0.31").is_some());
        assert_eq!(entry.newest_pinned_version(), Some("0.30.0"));

        assert_eq!(
            entry.pinned_fallback_versions("v0.31.0", Some("0.27.0"), false),
            vec!["0.30.0"]
        );
        assert!(entry
            .pinned_fallback_versions("v0.31.0", Some("0.30.0"), false)
            .is_empty());
        assert_eq!(
            entry.pinned_fallback_versions("v0.31.0", Some("0.30.0"), true),
            vec!["0.30.0"]
        );
        assert!(entry
            .pinned_fallback_versions("v0.31.0", Some("0.31.0"), true)
            .is_empty());
        assert!(entry
            .pinned_fallback_versions("v0.29.0", Some("0.27.0"), false)
            .is_empty());
    }

    #[test]
    fn a_signed_list_only_adds_and_revokes_versions_of_known_plugins() {
        let mut index = FeaturedIndex::from_toml_str(
            r#"
[plugins."a.board"]
source = "gh:acme/board"
versions = { "1.9.0" = "sha256:a", "1.10.0" = "sha256:b" }
[plugins."a.moved"]
source = "gh:acme/moved"
versions = { "1.0.0" = "sha256:c" }
"#,
        )
        .unwrap();
        let payload = br#"{"serial": 1, "plugins": {
            "a.board": {"source": "gh:Acme/Board", "versions": {"1.9.0": "sha256:x", "1.11.0": "sha256:d"}, "revoked": ["1.10.0"]},
            "a.moved": {"source": "gh:evil/moved", "versions": {"2.0.0": "sha256:e"}, "revoked": ["1.0.0"]},
            "a.new": {"source": "gh:acme/new", "versions": {"1.0.0": "sha256:f"}}
        }}"#;
        assert!(
            index
                .merge(serde_json::from_slice(payload).unwrap())
                .is_err(),
            "a deserialized list without signature verification cannot authorize pins"
        );
        assert_eq!(
            index.get("a.board").unwrap().pinned_versions_desc(),
            ["1.10.0", "1.9.0"]
        );
        assert!(index.get("a.board").unwrap().verified_identity().is_err());
        index
            .merge(super::super::featured_remote::test_support::verified(
                payload,
            ))
            .unwrap();

        let board = index.get("a.board").unwrap();
        assert_eq!(board.pinned_versions_desc(), ["1.11.0", "1.9.0"]);
        assert!(!board.verifies("sha256:b"), "a built-in pin can be revoked");
        assert!(!board.verifies("sha256:x"), "a built-in hash is kept");
        assert!(index.is_revoked("a.board", "1.10.0"));
        assert_eq!(
            index.get("a.moved").unwrap().pinned_versions_desc(),
            ["1.0.0"]
        );
        assert!(index.get("a.new").is_none());
        assert!(index.get("a.moved").unwrap().verified_identity().is_err());
        let identity = board.verified_identity().unwrap().clone();
        let next_payload = String::from_utf8(payload.to_vec())
            .unwrap()
            .replace("\"serial\": 1", "\"serial\": 2");
        index
            .merge(super::super::featured_remote::test_support::verified(
                next_payload.as_bytes(),
            ))
            .unwrap();
        let board = index.get("a.board").unwrap();
        assert_eq!(board.pin_mismatch("1.9.0", "sha256:a"), None);
        assert_ne!(
            board.verified_identity().unwrap(),
            &identity,
            "a newer signed payload invalidates a candidate even when its pin is unchanged"
        );
    }

    #[test]
    fn an_agent_has_one_featured_provider() {
        let entry = |id: &str, agents: &str| {
            format!(
                "[plugins.\"{id}\"]\nsource = \"gh:acme/{id}\"\nversions = {{}}\nprovides_agents = {agents}\n"
            )
        };
        let index = FeaturedIndex::from_toml_str(
            &(entry("a.one", r#"["x"]"#) + &entry("a.two", r#"["y"]"#)),
        )
        .unwrap();
        assert_eq!(
            index.provider_of_agent("y").map(|(id, _)| id),
            Some("a.two")
        );
        assert!(index.provider_of_agent("z").is_none());
        for text in [
            entry("a.one", r#"["x"]"#) + &entry("a.two", r#"["x"]"#),
            entry("a.one", r#"["x", "x"]"#),
        ] {
            assert!(FeaturedIndex::from_toml_str(&text).is_err(), "{text}");
        }
    }

    /// The shipped index is a maintainer attestation, so the ids and the sources they
    /// vouch for are asserted here: a copy-paste cannot silently vouch for the wrong repo.
    #[test]
    fn embedded_index_lists_the_expected_ids_and_sources() {
        let index = FeaturedIndex::from_verified_toml(EMBEDDED).expect("embedded index parses");
        let expected = [
            (
                "agent-of-empires.github",
                "gh:agent-of-empires/plugin-github",
            ),
            ("agent-of-empires.cron", "gh:agent-of-empires/plugin-cron"),
            (
                "agent-of-empires.kanban",
                "gh:agent-of-empires/plugin-kanban",
            ),
            (
                "agent-of-empires.linear",
                "gh:agent-of-empires/plugin-linear",
            ),
            (
                "agent-of-empires.aoe-freebuf",
                "gh:agent-of-empires/plugin-freebuf",
            ),
            ("agent-of-empires.omp", "gh:agent-of-empires/plugin-omp"),
            ("agent-of-empires.desks", "gh:agent-of-empires/plugin-desks"),
        ];
        for (id, source) in expected {
            let entry = index.get(id).unwrap_or_else(|| panic!("{id} is listed"));
            assert_eq!(entry.source, source, "{id} names its own repository");
            assert!(
                entry.verified_identity().is_ok(),
                "{id} has embedded provenance"
            );
            assert!(
                !(entry.versions.is_empty() && entry.revoked.is_empty()),
                "{id} never had a vetted release"
            );
            assert!(
                entry.versions.values().all(|v| v.starts_with("sha256:")),
                "{id} has a non-sha256 version value"
            );
        }
    }
}
