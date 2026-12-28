//! Migration v091: key MCP drift snapshots by native config file, not only by
//! agent. The old state does not say which file it came from, so it moves to the
//! home default.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use tracing::{info, warn};

use crate::session::mcp::mcp_model::{native_config_path, try_store_key};
use crate::session::mcp::project_mcp::ProjectMcpServer;
use crate::session::LockedDataFile;

/// Agent or store to server name to definition.
type ByName = BTreeMap<String, BTreeMap<String, ProjectMcpServer>>;
/// Agent to native config file to server name to definition.
type ByStore = BTreeMap<String, ByName>;

pub fn run() -> Result<()> {
    let home = dirs::home_dir().context("could not resolve home dir for v091")?;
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
            warn!(target: "migrations.v091", %error, path = %path.display(), "MCP drift state not migrated");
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
            warn!(target: "migrations.v091", %error, path = %path.display(), "unexpected MCP drift state shape; not migrated");
            return Ok(());
        }
    };
    for (agent, snapshot) in old {
        // An agent with no native file never had a server recorded.
        let Some(file) = native_config_path(&agent, home, None) else {
            continue;
        };
        // An empty snapshot records nothing, so it needs no key.
        if snapshot.is_empty() {
            continue;
        }
        // A guessed key would lose pending items once the path works again, so
        // fail before anything is written.
        let key = try_store_key(&file).with_context(|| {
            format!(
                "AoE cannot use {} as a config file. Nothing was changed. Make sure it is \
                 not a folder and that any link there works, then start AoE again.",
                file.display()
            )
        })?;
        stores
            .entry(agent)
            .or_default()
            .entry(key)
            .or_insert(snapshot);
    }
    state.insert("store_snapshots".into(), json!(stores));
    crate::session::backup_before_migration(&path)?;
    lock.replace_and_sync(serde_json::to_string_pretty(&state)?.as_bytes())?;
    info!(target: "migrations.v091", "keyed MCP drift snapshots by native config file");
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

            run_in(dir.path(), Path::new("/aoe-v091-test/u")).unwrap();

            assert_eq!(std::fs::read_to_string(&path).unwrap(), state);
        }
    }

    #[test]
    fn an_unreadable_state_file_fails_so_the_next_start_retries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("mcp_state.json")).unwrap();

        assert!(run_in(dir.path(), Path::new("/aoe-v091-test/u")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn only_an_unusable_config_path_blocks() {
        let dir = tempfile::tempdir().unwrap();
        // macOS links /var, which would change the expected keys.
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("file"), "").unwrap();
        let state = json!({"native_snapshots": {"claude": {"fs": stdio("fs")}}}).to_string();
        let path = root.join("mcp_state.json");
        // (home, `.claude.json` link target, migrated file or `None` if it blocks)
        for (i, (home, link, key)) in [
            ("a", Some("../file/../x"), None),
            ("b", Some("../missing/../x"), None),
            ("c", Some(".claude.json"), None),
            ("file", None, None),
            ("e", Some("../file/"), None),
            ("f", Some("../file/."), None),
            ("d", Some("../away/x"), Some("away/x")),
            ("g", Some("../away/x/"), None),
            ("h", Some("."), None),
            ("missing", None, Some("missing/.claude.json")),
        ]
        .into_iter()
        .enumerate()
        {
            let home = root.join(home);
            if let Some(link) = link {
                std::fs::create_dir(&home).unwrap();
                std::os::unix::fs::symlink(link, home.join(".claude.json")).unwrap();
            }
            std::fs::write(&path, &state).unwrap();

            let result = run_in(&root, &home);

            let after = std::fs::read_to_string(&path).unwrap();
            match key {
                None => assert!(result.is_err() && after == state, "case {i}"),
                Some(key) => {
                    result.unwrap();
                    let after: Value = serde_json::from_str(&after).unwrap();
                    let key = root.join(key);
                    let stores = &after["store_snapshots"]["claude"];
                    assert!(stores.get(key.to_str().unwrap()).is_some(), "case {i}");
                }
            }
        }
    }

    #[test]
    fn moves_snapshots_to_the_home_stores_and_a_second_run_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // Must not exist: the store key resolves symlinks, and macOS links /home.
        let home = Path::new("/aoe-v091-test/u");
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
                "claude": {"/aoe-v091-test/u/.claude.json": {"fs": stdio("fs")}},
                "codex": {"/aoe-v091-test/u/.codex/config.toml": {"db": stdio("db")}},
            }})
        );
    }
}
