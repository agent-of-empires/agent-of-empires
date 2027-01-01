//! `plugins.lock`: the exact resolved identity of every externally installed

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const LOCK_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lockfile {
    pub lock_version: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub plugins: BTreeMap<String, LockedPlugin>,
}

impl Default for Lockfile {
    fn default() -> Self {
        Self {
            lock_version: LOCK_VERSION,
            plugins: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedPlugin {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_commit: Option<String>,
    pub version: String,
    pub manifest_hash: String,
    #[serde(default)]
    pub tree_hash: String,
    pub trust: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_sha256: Option<String>,
}

impl LockedPlugin {
    /// Identifies the installed files: a reinstall can change them without changing the version.
    pub fn revision(&self) -> &str {
        match &self.resolved_commit {
            Some(commit) => commit,
            None if self.tree_hash.is_empty() => &self.version,
            None => &self.tree_hash,
        }
    }
}

impl Lockfile {
    fn path() -> Result<PathBuf> {
        Ok(crate::session::get_app_dir()?.join("plugins.lock"))
    }

    /// Every install, update and uninstall writes the file last, so this changes after each.
    pub(super) fn modified() -> Option<std::time::SystemTime> {
        std::fs::metadata(Self::path().ok()?)
            .and_then(|meta| meta.modified())
            .ok()
    }

    pub fn load() -> Result<Self> {
        let path = Self::path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let lockfile: Lockfile =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if lockfile.lock_version > LOCK_VERSION {
            anyhow::bail!(
                "{} is lock_version {} but this aoe understands {}; upgrade aoe",
                path.display(),
                lockfile.lock_version,
                LOCK_VERSION
            );
        }
        Ok(lockfile)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path()?;
        let text = toml::to_string_pretty(self).context("serializing plugins.lock")?;
        crate::session::atomic_write(&path, text.as_bytes())
            .with_context(|| format!("writing {}", path.display()))
    }

    pub fn get(&self, id: &str) -> Option<&LockedPlugin> {
        self.plugins.get(id)
    }

    pub fn upsert(&mut self, id: &str, locked: LockedPlugin) {
        self.lock_version = LOCK_VERSION;
        self.plugins.insert(id.to_string(), locked);
    }

    pub fn remove(&mut self, id: &str) -> bool {
        self.plugins.remove(id).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLUGIN: &str = r#"
[plugins."acme.demo"]
source = "github:acme/demo"
version = "1.2.3"
manifest_hash = "sha256:abc"
trust = "community"
"#;

    fn load_text(text: &str) -> Result<Lockfile> {
        let _guard = crate::session::test_support::isolate_app_dir();
        std::fs::write(Lockfile::path()?, text)?;
        Lockfile::load()
    }

    #[test]
    #[serial_test::serial]
    fn lock_versions_parse_and_future_versions_ask_for_an_upgrade() {
        let v1 = load_text(&format!("lock_version = 1\n{PLUGIN}")).unwrap();
        assert_eq!(v1.lock_version, 1);
        assert_eq!(v1.get("acme.demo").unwrap().tree_hash, "");

        let v2 = load_text(&format!("lock_version = 2\n{PLUGIN}")).unwrap();
        assert_eq!(v2.get("acme.demo").unwrap().tree_hash, "");

        let with_tree = format!("lock_version = 2\n{PLUGIN}tree_hash = \"sha256:def\"\n");
        let v2 = load_text(&with_tree).unwrap();
        assert_eq!(v2.get("acme.demo").unwrap().tree_hash, "sha256:def");
        assert_eq!(v2.get("acme.demo").unwrap().revision(), "sha256:def");
        assert_eq!(v1.get("acme.demo").unwrap().revision(), "1.2.3");

        let commit = load_text(&format!("{with_tree}resolved_commit = \"abc123\"\n")).unwrap();
        assert_eq!(commit.get("acme.demo").unwrap().revision(), "abc123");

        let err = load_text(&format!("lock_version = 3\n{PLUGIN}")).unwrap_err();
        assert!(err.to_string().contains("upgrade aoe"), "got: {err}");
    }
}
