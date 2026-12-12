//! Migration v079: `[session] agent_status_hooks` becomes `agent_hooks`, the Agent hook term
//! `CONTEXT.md` uses; "Status hook" names the user's own status-change commands.
//!
//! An existing `agent_hooks` wins, so a re-run never overwrites a value set after the rename.

use super::config_file;
use anyhow::Result;
use std::path::Path;
use tracing::info;

pub fn run() -> Result<()> {
    for path in config_file::all_configs(&crate::session::get_app_dir()?)? {
        rename_agent_hooks(&path)?;
    }
    Ok(())
}

fn rename_agent_hooks(path: &Path) -> Result<()> {
    config_file::rewrite_strict(path, "v079", |doc| {
        let Some(session) = doc.get_mut("session").and_then(toml::Value::as_table_mut) else {
            return false;
        };
        let Some(value) = session.remove("agent_status_hooks") else {
            return false;
        };
        session.entry("agent_hooks").or_insert(value);
        info!(target: "migrations.v079", path = %path.display(), "renamed session.agent_status_hooks to agent_hooks");
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;

    #[test]
    fn renames_the_setting_in_the_session_section() {
        let renamed = "[session]\nagent_hooks = false\n";
        assert_rewrites(
            "config.toml",
            rename_agent_hooks,
            &[
                (
                    Some("[session]\nagent_status_hooks = false\n"),
                    Some(renamed),
                ),
                (
                    Some("[session]\nagent_hooks = true\nagent_status_hooks = false\n"),
                    Some("[session]\nagent_hooks = true\n"),
                ),
                (Some(renamed), Some(renamed)),
                (
                    Some("agent_status_hooks = false\n\n[status_hooks]\nenabled = true\n"),
                    Some("agent_status_hooks = false\n\n[status_hooks]\nenabled = true\n"),
                ),
                (None, None),
            ],
        );
    }

    #[test]
    fn an_unparsable_config_fails_the_migration_instead_of_dropping_the_setting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let broken = "[session]\nagent_status_hooks = false\nbroken = [\n";
        std::fs::write(&path, broken).unwrap();
        assert!(rename_agent_hooks(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
    }
}
