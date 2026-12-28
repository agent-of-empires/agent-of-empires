//! The curated / featured plugin index.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

pub(super) const EMBEDDED: &str = include_str!("../../plugins/featured.toml");

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeaturedEntry {
    pub source: String,
    pub versions: BTreeMap<String, String>,
    /// The plugin's manifest declares `[suggestions]`; the Marketplace marks it
    /// without fetching the manifest.
    #[serde(default)]
    pub suggestions: bool,
    /// Agent ids the plugin provides, so a missing plugin can be named for them.
    #[serde(default)]
    pub provides_agents: Vec<String>,
}

/// Why a fetched candidate is not a release this build vouches for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinMismatch {
    /// The candidate's version has no vetted tree in this build's index.
    Unpinned,
    /// The version is vetted, but the fetched tree is a different one.
    TreeHash,
}

impl FeaturedEntry {
    pub fn verifies(&self, tree_hash: &str) -> bool {
        self.versions.values().any(|v| v == tree_hash)
    }

    pub fn is_pinned_version(&self, version: &str) -> bool {
        self.versions.contains_key(version)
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
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FeaturedIndex {
    #[serde(default)]
    plugins: BTreeMap<String, FeaturedEntry>,
}

impl FeaturedIndex {
    pub fn load() -> Result<Self> {
        #[cfg(debug_assertions)]
        if let Ok(path) = std::env::var("AOE_FEATURED_INDEX_PATH") {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("reading AOE_FEATURED_INDEX_PATH {path}"))?;
            return Self::from_toml_str(&text);
        }
        Self::from_toml_str(EMBEDDED)
    }

    pub fn from_toml_str(text: &str) -> Result<Self> {
        let index: Self = toml::from_str(text).context("parsing featured plugin index")?;
        index.validate_agent_providers()?;
        Ok(index)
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

    pub fn is_featured_source(&self, slug: &str) -> bool {
        self.plugins
            .values()
            .any(|e| e.source.eq_ignore_ascii_case(slug))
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
        let index = FeaturedIndex::from_toml_str(EMBEDDED).expect("embedded index parses");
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
            assert!(!entry.versions.is_empty(), "{id} has no vetted release");
            assert!(
                entry.versions.values().all(|v| v.starts_with("sha256:")),
                "{id} has a non-sha256 version value"
            );
        }
    }
}
