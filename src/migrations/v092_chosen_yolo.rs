//! Migration v092: `yolo_mode` now records only a chosen Yolo. Pi and Prime Agent never
//! prompt, and earlier releases saved that as `true`, which followed a Session to another
//! agent. A row cannot say which it was, so every row that shows such an origin is cleared,
//! a chosen one included. A list it cannot read is listed in `PENDING_FILE`, and `aoe migrate`
//! clears it once it is repaired.

use super::owed::{self, Pass};
use super::sessions_file::{self, SessionList};
use anyhow::Result;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::Path;
use tracing::{info, warn};

const ALWAYS_YOLO: [&str; 2] = ["pi", "prime-agent"];
/// The session lists, relative to the app directory, that still owe the change, one per line.
pub(super) const PENDING_FILE: &str = ".v092_chosen_yolo_pending";

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?, Pass::Upgrade)
}

/// Clear the lists the upgrade skipped, once they read again.
pub(super) fn recover() -> Result<()> {
    run_in(&crate::session::get_app_dir()?, Pass::Recovery)
}

fn run_in(app_dir: &Path, pass: Pass) -> Result<()> {
    let pending_path = app_dir.join(PENDING_FILE);
    let pending = owed::read(&pending_path)?;
    let every_file = matches!(pass, Pass::Upgrade);
    if !every_file && pending.is_none() {
        return Ok(());
    }
    let recorded = pending.is_some();
    let mut owed = pending.unwrap_or_default();
    for path in sessions_file::session_files(app_dir)? {
        let name = owed::name(app_dir, &path);
        if !every_file && !owed.contains(&name) {
            continue;
        }
        let (content, rows) = match sessions_file::read_rows(&path, "v092") {
            SessionList::Rows(content, rows) => (content, rows),
            SessionList::Missing => continue,
            SessionList::Unreadable => {
                owed.insert(name);
                continue;
            }
        };
        // A damaged list keeps its bytes for repair.
        if rows.iter().any(|row| !row.is_object()) {
            warn!(target: "migrations.v092", path = %path.display(), "Preserved a session list with a damaged row; repair it and run aoe migrate");
            owed.insert(name);
            continue;
        }
        owed.remove(&name);
        let adapters = own_adapters([
            app_dir.join("config.toml"),
            path.with_file_name("config.toml"),
        ]);
        sessions_file::heal_rows(&path, &content, |row| {
            if row.get("yolo_mode") != Some(&Value::Bool(true)) || !may_be_implied(row, &adapters) {
                return false;
            }
            row.insert("yolo_mode".into(), Value::Bool(false));
            let session = row.get("id").and_then(Value::as_str).unwrap_or_default();
            info!(target: "migrations.v092", path = %path.display(), session, "turned Yolo mode off");
            true
        })?;
    }
    if recorded || !owed.is_empty() {
        owed::write(&pending_path, owed)?;
    }
    Ok(())
}

/// The `session.agent_acp_cmd` entries of the global config and the profile's, the latter
/// winning. A config that does not read adds none, which clears more rather than less.
fn own_adapters(configs: [std::path::PathBuf; 2]) -> HashMap<String, String> {
    configs
        .iter()
        .filter_map(|path| {
            std::fs::read_to_string(path)
                .ok()?
                .parse::<toml::Table>()
                .ok()
        })
        .filter_map(|config| {
            let commands = config.get("session")?.get("agent_acp_cmd")?;
            Some(commands.as_table()?.clone())
        })
        .flatten()
        .filter_map(|(name, command)| Some((name, command.as_str()?.to_string())))
        .collect()
}

fn may_be_implied(row: &Map<String, Value>, adapters: &HashMap<String, String>) -> bool {
    let text = |key| row.get(key).and_then(Value::as_str).unwrap_or_default();
    let tool = text("tool");
    if ALWAYS_YOLO.contains(&tool) || ALWAYS_YOLO.contains(&text("agent_name")) {
        return true;
    }
    // A custom agent ran its base's CLI, unless Structured view runs its own adapter.
    let own_adapter = text("view") == "structured"
        && adapters
            .get(tool)
            .is_some_and(|command| crate::acp::AgentSpec::from_acp_cmd(tool, command).is_ok());
    crate::agents::get_agent(tool).is_none()
        && ALWAYS_YOLO.contains(&text("detect_as"))
        && !own_adapter
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recovery_clears_only_the_lists_the_upgrade_skipped() {
        const CHOSEN: &str = r#"[{"tool":"pi","yolo_mode":true}]"#;
        let app = tempfile::tempdir().unwrap();
        let list = |profile: &str| app.path().join(format!("profiles/{profile}/sessions.json"));
        for (profile, rows) in [("damaged", "[1]"), ("healthy", "[]")] {
            std::fs::create_dir_all(list(profile).parent().unwrap()).unwrap();
            std::fs::write(list(profile), rows).unwrap();
        }
        run_in(app.path(), Pass::Upgrade).unwrap();
        // Repaired, and chosen after the upgrade in a list it read.
        for profile in ["damaged", "healthy"] {
            std::fs::write(list(profile), CHOSEN).unwrap();
        }

        run_in(app.path(), Pass::Recovery).unwrap();
        let repaired = std::fs::read_to_string(list("damaged")).unwrap();
        let repaired: Value = serde_json::from_str(&repaired).unwrap();
        assert_eq!(repaired[0]["yolo_mode"], json!(false));
        assert_eq!(std::fs::read_to_string(list("healthy")).unwrap(), CHOSEN);
        assert!(!app.path().join(PENDING_FILE).exists());
    }

    #[test]
    fn clears_only_rows_with_an_always_yolo_origin_and_is_idempotent() {
        let app = tempfile::tempdir().unwrap();
        let work = app.path().join("profiles/work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(
            work.join("config.toml"),
            "[session.agent_acp_cmd]\nown-pi = \"own-pi-acp\"\n",
        )
        .unwrap();
        // (row, its Yolo mode afterwards)
        let cases = [
            (json!({"tool": "pi"}), false),
            (
                json!({"tool": "pi", "agent_name": "omp", "view": "structured"}),
                false,
            ),
            (
                json!({"tool": "claude", "agent_name": "prime-agent"}),
                false,
            ),
            (json!({"tool": "my-pi", "detect_as": "pi"}), false),
            (json!({"tool": "own-pi", "detect_as": "pi"}), false),
            (
                json!({"tool": "own-pi", "detect_as": "pi", "view": "structured"}),
                true,
            ),
            (json!({"tool": "claude"}), true),
            (json!({"tool": "omp", "view": "structured"}), true),
        ];
        let rows: Vec<Value> = cases
            .iter()
            .map(|(row, _)| {
                let mut row = row.clone();
                row["yolo_mode"] = json!(true);
                row
            })
            .collect();
        let sessions = work.join("sessions.json");
        std::fs::write(&sessions, Value::from(rows).to_string()).unwrap();

        for run in 1..=2 {
            run_in(app.path(), Pass::Upgrade).unwrap();
            let after: Vec<Value> =
                serde_json::from_str(&std::fs::read_to_string(&sessions).unwrap()).unwrap();
            for ((row, yolo), healed) in cases.iter().zip(&after) {
                assert_eq!(healed["yolo_mode"], json!(yolo), "run {run}: {row}");
            }
        }
    }
}
