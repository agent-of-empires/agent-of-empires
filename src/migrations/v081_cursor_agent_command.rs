//! Migration v081: a Cursor command saved as `agent`, the binary Cursor ran as before it became
//! `cursor-agent`, returns to the default.
//!
//! Before the rename that command was Cursor's own launch, so it carried prompt attestation and
//! managed recovery; after it, a wrapper that gets neither. Every Cursor install aoe detects
//! provides `cursor-agent`, and an `agent` that is not Cursor's never ran Cursor. A session row's
//! `command` and a config's `[session.agent_command_override]` entry are cleared only when they
//! are `agent` exactly.

use super::config_file;
use super::sessions_file::{self, SessionList};
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::Path;
use tracing::info;

const TOOL: &str = "cursor";
const RETIRED: &str = "agent";

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app_dir: &Path) -> Result<()> {
    for path in sessions_file::session_files(app_dir)? {
        let SessionList::Rows(content, rows) = sessions_file::read_rows(&path, "v081") else {
            continue;
        };
        if !rows.iter().any(|row| {
            row.get("tool").and_then(Value::as_str) == Some(TOOL)
                && row.get("command").and_then(Value::as_str) == Some(RETIRED)
        }) {
            continue;
        }
        crate::session::backup_before_migration(&path)
            .with_context(|| format!("Failed to back up {}", path.display()))?;
        let cleared = sessions_file::heal_rows(&path, &content, |row| {
            if row.get("tool").and_then(Value::as_str) != Some(TOOL)
                || row.get("command").and_then(Value::as_str) != Some(RETIRED)
            {
                return false;
            }
            row.insert("command".into(), Value::String(String::new()));
            true
        })?;
        info!(target: "migrations.v081", path = %path.display(), cleared, "cleared Cursor commands saved as agent");
    }
    for path in config_file::all_configs(app_dir)? {
        clear_override(&path)?;
    }
    Ok(())
}

fn clear_override(path: &Path) -> Result<()> {
    config_file::rewrite(path, |doc| {
        let Some(overrides) = doc
            .get_mut("session")
            .and_then(toml::Value::as_table_mut)
            .and_then(|session| session.get_mut("agent_command_override"))
            .and_then(toml::Value::as_table_mut)
        else {
            return false;
        };
        if overrides.get(TOOL).and_then(toml::Value::as_str) != Some(RETIRED) {
            return false;
        }
        overrides.remove(TOOL);
        info!(target: "migrations.v081", path = %path.display(), "cleared the Cursor command override agent");
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;
    use serde_json::json;

    #[test]
    fn clears_only_a_cursor_command_of_exactly_agent() {
        let app = tempfile::tempdir().unwrap();
        let sessions = app.path().join("sessions.json");
        std::fs::write(
            &sessions,
            json!([
                {"id": "a", "tool": "cursor", "command": "agent"},
                {"id": "b", "tool": "cursor", "command": "agent --model x"},
                {"id": "c", "tool": "grok", "command": "agent"},
                {"id": "d", "tool": "cursor", "command": ""},
            ])
            .to_string(),
        )
        .unwrap();

        run_in(app.path()).unwrap();
        let read = || -> Value {
            serde_json::from_str(&std::fs::read_to_string(&sessions).unwrap()).unwrap()
        };
        assert_eq!(
            read(),
            json!([
                {"id": "a", "tool": "cursor", "command": ""},
                {"id": "b", "tool": "cursor", "command": "agent --model x"},
                {"id": "c", "tool": "grok", "command": "agent"},
                {"id": "d", "tool": "cursor", "command": ""},
            ])
        );
        let before = std::fs::read(&sessions).unwrap();
        run_in(app.path()).unwrap();
        assert_eq!(std::fs::read(&sessions).unwrap(), before);
    }

    #[test]
    fn clears_only_a_cursor_override_of_exactly_agent() {
        assert_rewrites(
            "config.toml",
            clear_override,
            &[
                (
                    Some("[session.agent_command_override]\ncursor = \"agent\"\nclaude = \"claude-dev\"\n"),
                    Some("[session.agent_command_override]\nclaude = \"claude-dev\"\n"),
                ),
                (
                    Some("[session.agent_command_override]\ncursor = \"agent --x\"\n"),
                    Some("[session.agent_command_override]\ncursor = \"agent --x\"\n"),
                ),
                (Some("[session]\n"), Some("[session]\n")),
                (None, None),
            ],
        );
    }
}
