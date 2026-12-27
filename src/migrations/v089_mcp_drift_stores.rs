//! Migration v089: key MCP drift snapshots by native config file, not only by
//! agent. The old state does not say which file it came from, so it moves to the
//! home default.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use tracing::{info, warn};

use crate::session::mcp::mcp_model::{native_config_path, store_key};
use crate::session::mcp::project_mcp::ProjectMcpServer;
use crate::session::LockedDataFile;

/// Agent or store to server name to definition.
type ByName = BTreeMap<String, BTreeMap<String, ProjectMcpServer>>;
/// Agent to native config file to server name to definition.
type ByStore = BTreeMap<String, ByName>;

pub fn run() -> Result<()> {
    let home = dirs::home_dir().context("could not resolve home dir for v089")?;
    run_in(&crate::session::get_app_dir()?, &home)
}

fn run_in(app_dir: &Path, home: &Path) -> Result<()> {
    let path = app_dir.join("mcp_state.json");
    // An I/O error aborts boot with no version recorded, so the next start retries.
    let unreadable = || {
        format!(
            "AoE could not read its saved MCP server state at {}. Nothing was changed. \
             Make sure it is a file you can read and write, then start AoE again.",
            path.display()
        )
    };
    // A symlink whose target is away is unreadable, not absent.
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        link => link
            .and_then(|_| std::fs::metadata(&path))
            .with_context(unreadable)?,
    };
    let lock = LockedDataFile::open(&path).with_context(unreadable)?;
    // Content that can never parse would block every start, so leave it as it is.
    // `None` means the file disappeared after the check above, so retry too.
    let content = lock
        .read()
        .and_then(|content| content.context("the file disappeared"));
    let parsed = match content {
        Ok(content) => {
            serde_json::from_str::<Map<String, Value>>(&content).map_err(anyhow::Error::from)
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::InvalidData) =>
        {
            Err(error)
        }
        Err(error) => return Err(error).with_context(unreadable),
    };
    let mut state = match parsed {
        Ok(state) => state,
        Err(error) => {
            warn!(target: "migrations.v089", %error, path = %path.display(), "MCP drift state not migrated");
            return Ok(());
        }
    };
    let Some(old) = state.remove("native_snapshots") else {
        return Ok(());
    };
    let stores = state.remove("store_snapshots").unwrap_or_else(|| json!({}));
    // All or nothing: one unexpected level or definition leaves the whole file as it is.
    let parsed = serde_json::from_value::<ByName>(old)
        .and_then(|old| Ok((old, serde_json::from_value::<ByStore>(stores)?)));
    let (old, mut stores) = match parsed {
        Ok(parsed) => parsed,
        Err(error) => {
            warn!(target: "migrations.v089", %error, path = %path.display(), "unexpected MCP drift state shape; not migrated");
            return Ok(());
        }
    };
    for (agent, snapshot) in old {
        // An agent with no native file never had a server recorded.
        let Some(file) = native_config_path(&agent, home, None) else {
            continue;
        };
        stores
            .entry(agent)
            .or_default()
            .entry(store_key(&file))
            .or_insert(snapshot);
    }
    state.insert("store_snapshots".into(), json!(stores));
    crate::session::backup_before_migration(&path)?;
    lock.replace_and_sync(serde_json::to_string_pretty(&state)?.as_bytes())?;
    info!(target: "migrations.v089", "keyed MCP drift snapshots by native config file");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A definition as the drift store writes it.
    fn stdio(name: &str) -> Value {
        json!({"name": name, "transport": {"Stdio": {"command": "c", "args": [], "env": {}}}})
    }

    #[test]
    fn an_unexpected_nested_shape_is_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp_state.json");
        for state in [
            json!({"native_snapshots": {"claude": {"fs": stdio("fs")}}, "store_snapshots": {"claude": 1}}),
            json!({"native_snapshots": {"claude": {"fs": {}}}}),
        ] {
            let state = state.to_string();
            std::fs::write(&path, &state).unwrap();

            run_in(dir.path(), Path::new("/aoe-v089-test/u")).unwrap();

            assert_eq!(std::fs::read_to_string(&path).unwrap(), state);
        }
    }

    #[test]
    fn an_unreadable_state_file_fails_so_the_next_start_retries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("mcp_state.json")).unwrap();

        assert!(run_in(dir.path(), Path::new("/aoe-v089-test/u")).is_err());
    }

    #[test]
    fn moves_snapshots_to_the_home_stores_and_a_second_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // Must not exist: the store key resolves symlinks, and macOS links /home.
        let home = Path::new("/aoe-v089-test/u");
        let path = dir.path().join("mcp_state.json");
        let old = json!({"native_snapshots": {
            "claude": {"fs": stdio("fs")},
            "codex": {"db": stdio("db")},
        }});
        std::fs::write(&path, old.to_string()).unwrap();

        run_in(dir.path(), home).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        run_in(dir.path(), home).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        assert_eq!(
            serde_json::from_str::<Value>(&first).unwrap(),
            json!({"store_snapshots": {
                "claude": {"/aoe-v089-test/u/.claude.json": {"fs": stdio("fs")}},
                "codex": {"/aoe-v089-test/u/.codex/config.toml": {"db": stdio("db")}},
            }})
        );
    }
}
