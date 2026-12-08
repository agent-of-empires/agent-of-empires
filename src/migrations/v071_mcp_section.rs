//! Migration v071: `[web] mcp_enabled` becomes `[mcp] enabled`, next to the other MCP settings.
//!
//! An existing `[mcp] enabled` wins, so a re-run never overwrites a value set after the move.

use super::config_file;
use anyhow::{bail, Result};
use std::path::Path;
use tracing::info;

pub fn run() -> Result<()> {
    for path in config_file::all_configs(&crate::session::get_app_dir()?)? {
        move_mcp_enabled(&path)?;
    }
    Ok(())
}

fn move_mcp_enabled(path: &Path) -> Result<()> {
    let mut blocked = false;
    config_file::rewrite_strict(path, "v071", |doc| {
        let has_legacy = doc
            .get("web")
            .and_then(toml::Value::as_table)
            .is_some_and(|web| web.contains_key("mcp_enabled"));
        if !has_legacy {
            return false;
        }
        if doc.get("mcp").is_some_and(|mcp| !mcp.is_table()) {
            blocked = true;
            return false;
        }
        let Some(value) = doc
            .get_mut("web")
            .and_then(toml::Value::as_table_mut)
            .and_then(|web| web.remove("mcp_enabled"))
        else {
            return false;
        };
        if doc
            .get("web")
            .and_then(toml::Value::as_table)
            .is_some_and(toml::Table::is_empty)
        {
            doc.remove("web");
        }
        let mcp = doc
            .entry("mcp")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
        if let Some(mcp) = mcp.as_table_mut() {
            mcp.entry("enabled").or_insert(value);
        }
        info!(target: "migrations.v071", path = %path.display(), "moved web.mcp_enabled to mcp.enabled");
        true
    })?;
    if blocked {
        bail!(
            "v071: {} has an `mcp` entry that is not a table, so `web.mcp_enabled` cannot move into it; repair it and retry",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;

    #[test]
    fn moves_the_setting_into_the_mcp_section() {
        let moved = "[mcp]\nenabled = true\n";
        assert_rewrites(
            "config.toml",
            move_mcp_enabled,
            &[
                (Some("[web]\nmcp_enabled = true\n"), Some(moved)),
                (
                    Some("[web]\nmcp_enabled = true\nnotify_on_idle = true\n"),
                    Some("[mcp]\nenabled = true\n\n[web]\nnotify_on_idle = true\n"),
                ),
                (
                    Some("[mcp]\nenabled = false\n\n[web]\nmcp_enabled = true\n"),
                    Some("[mcp]\nenabled = false\n"),
                ),
                (Some(moved), Some(moved)),
                (
                    Some("[web]\nnotify_on_idle = true\n"),
                    Some("[web]\nnotify_on_idle = true\n"),
                ),
                (None, None),
            ],
        );
    }

    #[test]
    fn a_non_table_mcp_entry_fails_the_migration_and_keeps_the_legacy_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let clash = "mcp = true\n\n[web]\nmcp_enabled = true\n";
        std::fs::write(&path, clash).unwrap();
        assert!(move_mcp_enabled(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), clash);
    }

    #[test]
    fn an_unparsable_config_fails_the_migration_instead_of_dropping_the_setting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let broken = "[web]\nmcp_enabled = true\nbroken = [\n";
        std::fs::write(&path, broken).unwrap();
        assert!(move_mcp_enabled(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
    }
}
