//! Retire Prime's JavaScript publication without inventing native ownership.

use super::sessions_file::{parse_rows, warn_ambiguous, Row};
use anyhow::Result;
use serde_json::Value;
use std::{fs, path::Path};

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app_dir: &Path) -> Result<()> {
    for path in super::sessions_file::session_files(app_dir)? {
        if !path.try_exists()? {
            continue;
        }
        let directory = path.parent().expect("session files have a parent");
        let _lock = crate::session::acquire_storage_flock(
            directory,
            crate::session::STORAGE_LOCK_FILENAME,
        )?;
        let mut rows = match parse_rows(&fs::read(&path)?) {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(target: "migrations.v038", path = %path.display(), %error, "skipping unreadable sessions");
                continue;
            }
        };
        warn_ambiguous(&path, "v038", &rows);
        let mut changed = false;
        for row in rows.iter_mut().filter_map(Row::value_mut) {
            let Some(prime) = row
                .get_mut("active_execution")
                .and_then(|active| active.get_mut("capture"))
                .and_then(|capture| capture.get_mut("Prime"))
                .and_then(Value::as_object_mut)
            else {
                continue;
            };
            if prime.remove("sidecar").is_some() {
                prime.entry("runtime").or_insert(Value::Null);
                changed = true;
            }
        }
        if changed {
            crate::session::backup_before_migration(&path)?;
            crate::session::atomic_write(&path, serde_json::to_vec_pretty(&rows)?.as_slice())?;
            tracing::info!(target: "migrations.v038", path = %path.display(), "retired Prime JavaScript publication");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_fields_survive_retiring_a_neighboring_sidecar() -> Result<()> {
        let app = tempfile::tempdir()?;
        let path = app.path().join("sessions.json");
        let repeated = r#"{"active_execution":{"capture":{"Prime":{"sidecar":1, "sidecar":2}}}}"#;
        let healthy = r#"{"active_execution":{"capture":{"Prime":{"sidecar":{}}}}}"#;
        let original = format!("[{repeated},{healthy}]");
        fs::write(&path, &original)?;
        run_in(app.path())?;
        let first = fs::read(&path)?;
        let rows: Vec<&serde_json::value::RawValue> = serde_json::from_slice(&first)?;
        assert_eq!(rows[0].get(), repeated);
        let neighbor: Value = serde_json::from_str(rows[1].get())?;
        assert_eq!(
            neighbor["active_execution"]["capture"]["Prime"],
            serde_json::json!({"runtime": null})
        );
        run_in(app.path())?;
        assert_eq!(fs::read(&path)?, first);
        let backups = crate::session::migration_backups(&path)?;
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read_to_string(&backups[0].1)?, original);
        Ok(())
    }

    #[test]
    fn upgrade_retains_conversation_and_other_publishers_without_fabricating_a_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("profiles/default");
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("sessions.json");
        fs::write(&path, r#"[{"agent_session_id":"retained-root","active_execution":{"capture":{"Prime":{"plan":{"store":"/store","session_dir":"sessions","container_session_dir":"/root/.prime/agent/sessions","container_cwd":"/workspace"},"sidecar":{"SandboxDir":"/store"}}}}},{"active_execution":{"capture":{"Hooks":"/hooks"}}}]"#).unwrap();
        run_in(temp.path()).unwrap();
        run_in(temp.path()).unwrap();
        let rows: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(rows[0]["agent_session_id"], "retained-root");
        let mut active = rows[0]["active_execution"].clone();
        active["launch_id"] = serde_json::json!("legacy-launch");
        active["binding"] = serde_json::json!({"agent":"prime-agent","stores":["/store"],"configuration":[],"cwd":"/workspace","cwd_filesystem":"host","filesystem":"host"});
        active["container"] = Value::Null;
        let restored: crate::session::ActiveExecution = serde_json::from_value(active).unwrap();
        assert_eq!(restored.binding.agent, "prime-agent");
        assert_eq!(
            serde_json::to_value(restored.capture).unwrap()["Prime"]["runtime"],
            Value::Null
        );
        assert_eq!(rows[1]["active_execution"]["capture"]["Hooks"], "/hooks");
        let backups = crate::session::migration_backups(&path).unwrap();
        let old: Value = serde_json::from_slice(&fs::read(&backups[0].1).unwrap()).unwrap();
        assert_eq!(
            old[0]["active_execution"]["capture"]["Prime"]["sidecar"]["SandboxDir"],
            "/store"
        );
    }
}
