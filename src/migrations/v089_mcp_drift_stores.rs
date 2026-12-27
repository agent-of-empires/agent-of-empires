//! Migration v089: key MCP drift snapshots by native config file, not only by
//! agent. The old state does not say which file it came from, so it moves to the
//! home default.

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use tracing::{info, warn};

use crate::session::mcp::mcp_model::native_config_path;
use crate::session::LockedDataFile;

pub fn run() -> Result<()> {
    let home = dirs::home_dir().context("could not resolve home dir for v089")?;
    run_in(&crate::session::get_app_dir()?, &home)
}

fn run_in(app_dir: &Path, home: &Path) -> Result<()> {
    let path = app_dir.join("mcp_state.json");
    if !path.exists() {
        return Ok(());
    }
    // Drift state is not worth blocking startup: skip a bad file, but keep a
    // copy, since the next runtime write drops the old key.
    let loaded = LockedDataFile::open(&path).and_then(|lock| {
        let content = lock.read()?.unwrap_or_default();
        let state: Map<String, Value> = serde_json::from_str(&content)?;
        Ok((lock, state))
    });
    let (lock, mut state) = match loaded {
        Ok(loaded) => loaded,
        Err(error) => {
            warn!(target: "migrations.v089", %error, path = %path.display(), "MCP drift state not migrated");
            back_up_skipped(&path);
            return Ok(());
        }
    };
    let Some(old) = state.remove("native_snapshots") else {
        return Ok(());
    };
    let stores = state.entry("store_snapshots").or_insert_with(|| json!({}));
    let (Value::Object(old), Some(stores)) = (old, stores.as_object_mut()) else {
        warn!(target: "migrations.v089", path = %path.display(), "unexpected MCP drift state shape; not migrated");
        back_up_skipped(&path);
        return Ok(());
    };
    for (agent, snapshot) in old {
        // An agent with no native file never had a server recorded.
        let Some(file) = native_config_path(&agent, home, None) else {
            continue;
        };
        if let Some(by_file) = stores
            .entry(agent)
            .or_insert_with(|| json!({}))
            .as_object_mut()
        {
            by_file
                .entry(file.to_string_lossy().into_owned())
                .or_insert(snapshot);
        }
    }
    crate::session::backup_before_migration(&path)?;
    lock.replace_and_sync(serde_json::to_string_pretty(&state)?.as_bytes())?;
    info!(target: "migrations.v089", "keyed MCP drift snapshots by native config file");
    Ok(())
}

fn back_up_skipped(path: &Path) {
    if let Err(error) = crate::session::backup_before_migration(path) {
        warn!(target: "migrations.v089", %error, path = %path.display(), "no backup of the unmigrated MCP drift state");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_snapshots_to_the_home_stores_and_a_second_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // Must not exist: the store key resolves symlinks, and macOS links /home.
        let home = Path::new("/aoe-v089-test/u");
        let path = dir.path().join("mcp_state.json");
        std::fs::write(
            &path,
            r#"{"native_snapshots":{"claude":{"fs":{"command":"c"}},"codex":{"db":{"command":"d"}}}}"#,
        )
        .unwrap();

        run_in(dir.path(), home).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        run_in(dir.path(), home).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        assert_eq!(
            serde_json::from_str::<Value>(&first).unwrap(),
            json!({"store_snapshots": {
                "claude": {"/aoe-v089-test/u/.claude.json": {"fs": {"command": "c"}}},
                "codex": {"/aoe-v089-test/u/.codex/config.toml": {"db": {"command": "d"}}},
            }})
        );
    }
}
