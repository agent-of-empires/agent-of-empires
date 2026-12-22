//! Migration v087: a plugin grant also records the files the manifest tells the host to run
//! (#7593). Each grant that covers its installed manifest gets the digests of today's files.

use super::config_file;
use crate::plugin::run_files;
use crate::session::acquire_storage_flock;
use crate::session::config::CONFIG_LOCK_FILENAME;
use anyhow::{Context, Result};
use aoe_plugin_api::PluginManifest;
use std::path::Path;
use tracing::{info, warn};

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

pub(crate) fn run_in(app_dir: &Path) -> Result<()> {
    let _lock = acquire_storage_flock(app_dir, CONFIG_LOCK_FILENAME)?;
    let path = app_dir.join("config.toml");
    // `rewrite` fails on a file that is not UTF-8, which is not worth blocking boot over.
    if std::fs::read(&path).is_ok_and(|bytes| std::str::from_utf8(&bytes).is_err()) {
        return Ok(());
    }
    // Recovery after a crash compares this plugin's entry with its journal, and a mismatch blocks
    // every plugin. Left as it is, only this one needs a new approval.
    let unsettled = std::fs::read(app_dir.join(".plugin-publication-active"))
        .ok()
        .and_then(|journal| serde_json::from_slice::<serde_json::Value>(&journal).ok());
    let unsettled = unsettled
        .as_ref()
        .and_then(|journal| journal["id"].as_str());
    config_file::rewrite(&path, |doc| {
        let Some(plugins) = doc.get_mut("plugins").and_then(|p| p.as_table_mut()) else {
            return false;
        };
        let mut rewrote = false;
        for (id, plugin) in plugins.iter_mut() {
            let Some(grant) = plugin.get_mut("grant").and_then(|g| g.as_table_mut()) else {
                continue;
            };
            if grant.contains_key("run_files") || unsettled == Some(id.as_str()) {
                continue;
            }
            let approved = grant.get("manifest_hash").and_then(|hash| hash.as_str());
            match approved_files(&app_dir.join("plugins").join(id), approved) {
                Ok(files) if files.is_empty() => {}
                Ok(files) => {
                    info!(target: "migrations.v087", plugin = %id, files = files.len(), "recorded the files the plugin runs");
                    let files = files
                        .into_iter()
                        .map(|(path, digest)| (path, digest.into()));
                    grant.insert("run_files".into(), toml::Table::from_iter(files).into());
                    rewrote = true;
                }
                // The plugin then needs a new approval.
                Err(error) => {
                    warn!(target: "migrations.v087", plugin = %id, "cannot record the files the plugin runs: {error:#}");
                }
            }
        }
        rewrote
    })
}

/// Empty when `approved` is not the installed manifest: that grant is already void.
fn approved_files(dir: &Path, approved: Option<&str>) -> Result<run_files::RunFiles> {
    let bytes = std::fs::read(dir.join("aoe-plugin.toml")).context("reading the manifest")?;
    if approved != Some(PluginManifest::hash_bytes(&bytes).as_str()) {
        return Ok(Default::default());
    }
    let manifest = PluginManifest::from_toml_str(std::str::from_utf8(&bytes)?)?;
    run_files::read(dir, &manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "id = \"acme.tool\"\nname = \"Tool\"\nversion = \"1.0.0\"\n\
        api_version = 28\ncapabilities = [\"runtime.worker\"]\n\n\
        [runtime]\nkind = \"command\"\ncommand = [\"bin/worker\"]\n";

    #[test]
    fn a_covering_grant_records_todays_files_once_and_a_void_one_stays_void() {
        let app = tempfile::tempdir().unwrap();
        let config = app.path().join("config.toml");
        let mut text = String::new();
        for (id, hash) in [
            ("acme.tool", PluginManifest::hash_bytes(MANIFEST.as_bytes())),
            ("acme.void", "sha256:older".to_string()),
            (
                "acme.unsettled",
                PluginManifest::hash_bytes(MANIFEST.as_bytes()),
            ),
        ] {
            let dir = app.path().join("plugins").join(id);
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            std::fs::write(dir.join("aoe-plugin.toml"), MANIFEST).unwrap();
            std::fs::write(dir.join("bin/worker"), "today").unwrap();
            text += &format!(
                "[plugins.\"{id}\"]\nenabled = true\n\n[plugins.\"{id}\".grant]\n\
                 manifest_hash = \"{hash}\"\ngranted_at = \"2026-01-02T03:04:05Z\"\n\n"
            );
        }
        std::fs::write(&config, text).unwrap();
        let journal = app.path().join(".plugin-publication-active");
        std::fs::write(journal, "{\"id\":\"acme.unsettled\"}\n").unwrap();
        let recorded = |id: &str| {
            let doc: toml::Table = std::fs::read_to_string(&config).unwrap().parse().unwrap();
            let files = doc["plugins"][id]["grant"].get("run_files")?;
            Some(files["bin/worker"].as_str().unwrap().to_string())
        };

        run_in(app.path()).unwrap();
        let today = PluginManifest::hash_bytes(b"today");
        assert_eq!(recorded("acme.tool"), Some(today.clone()));
        assert_eq!(recorded("acme.void"), None);
        assert_eq!(recorded("acme.unsettled"), None);

        std::fs::write(app.path().join("plugins/acme.tool/bin/worker"), "later").unwrap();
        run_in(app.path()).unwrap();
        assert_eq!(recorded("acme.tool"), Some(today));
    }
}
