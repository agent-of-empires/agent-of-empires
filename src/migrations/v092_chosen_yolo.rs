//! Migration v092: `yolo_mode` now records only a chosen Yolo. Pi and Prime Agent never
//! prompt, and earlier releases saved that as `true`, which followed a Session to another
//! agent. A row cannot say which it was, so every row that shows such an origin is cleared,
//! a chosen one included.

use super::sessions_file::{self, SessionList};
use anyhow::Result;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::Path;
use tracing::info;

const ALWAYS_YOLO: [&str; 2] = ["pi", "prime-agent"];

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app_dir: &Path) -> Result<()> {
    for path in sessions_file::session_files(app_dir)? {
        let SessionList::Rows(content, rows) = sessions_file::read_rows(&path, "v092") else {
            continue;
        };
        // A damaged list keeps its bytes for repair.
        if rows.iter().any(|row| !row.is_object()) {
            continue;
        }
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
            run_in(app.path()).unwrap();
            let after: Vec<Value> =
                serde_json::from_str(&std::fs::read_to_string(&sessions).unwrap()).unwrap();
            for ((row, yolo), healed) in cases.iter().zip(&after) {
                assert_eq!(healed["yolo_mode"], json!(yolo), "run {run}: {row}");
            }
        }
    }
}
