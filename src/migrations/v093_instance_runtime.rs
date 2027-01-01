//! Migration v093: rename `view` to `runtime` on session instances in `sessions.json`
//! and in the instance snapshots inside `pending-purge-owners.json`.
//! Older rows persisted `"view"` (or omitted it for terminal/default); this migration
//! renames the JSON key to `"runtime"` while preserving the value (`"structured"` or absent/default).

use super::sessions_file;
use anyhow::Result;
use serde_json::Value;
use std::fs;
use std::path::Path;
use tracing::{info, warn};

pub fn run() -> Result<()> {
    let app = crate::session::get_app_dir()?;
    for path in sessions_file::session_files(&app)? {
        rename_instance_view_to_runtime(&path)?;
    }
    rename_purge_journal_view_to_runtime(&app)
}

fn rename_instance_view_to_runtime(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let _flock = crate::session::acquire_storage_flock(
        path.parent().expect("session file has a parent"),
        crate::session::STORAGE_LOCK_FILENAME,
    )?;
    let content = fs::read(path)?;
    let Some(mut rows) = super::v094_handoff_native_history::read_sessions(&content, path, "v093")?
    else {
        return Ok(());
    };
    let mut changed = 0;
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        if let Some(value) = row.remove("view") {
            row.insert("runtime".to_string(), value);
            changed += 1;
        }
    }
    if changed > 0 {
        crate::session::backup_before_migration(path)?;
        crate::session::atomic_write(path, &serde_json::to_vec_pretty(&rows)?)?;
        info!(target: "migrations.v093", changed, path = %path.display(), "renamed instance view to runtime");
    }
    Ok(())
}

fn rename_purge_journal_view_to_runtime(app: &Path) -> Result<()> {
    let path = app.join(crate::session::purge_owners::FILE_NAME);
    if !path.try_exists()? {
        return Ok(());
    }
    let root = crate::session::AnchoredDir::open(app)?;
    let file = root.bind_file(crate::session::purge_owners::FILE_NAME.as_ref())?;
    let (lock, lock_path) = file.open_sidecar()?;
    let _guard = crate::session::acquire_open_storage_flock(lock, &lock_path)?;
    let raw = match file.read() {
        Ok(Some(raw)) => raw,
        Ok(None) => return Ok(()),
        Err(error) => {
            warn!(target: "migrations.v093", path = %path.display(), %error, "Preserved unreadable purge journal; repair it and run aoe migrate");
            return Ok(());
        }
    };
    let mut document = match super::v094_handoff_native_history::read_unique_component(
        raw.as_bytes(),
        &path,
    ) {
        Ok(document) => document,
        // A rename must not erase duplicate keys from an otherwise readable journal.
        Err(error) if serde_json::from_str::<Value>(&raw).is_ok() => return Err(error),
        Err(error) => {
            warn!(target: "migrations.v093", path = %path.display(), %error, "Preserved purge journal that does not parse; repair it and run aoe migrate");
            return Ok(());
        }
    };
    let changed = rename_journal_owner_views(&mut document);
    if changed > 0 {
        crate::session::backup_before_migration(&path)?;
        file.replace(&serde_json::to_vec(&document)?)?;
        file.sync_parent()?;
        info!(target: "migrations.v093", changed, path = %path.display(), "renamed instance view to runtime in purge journal");
    }
    Ok(())
}

fn rename_journal_owner_views(document: &mut Value) -> usize {
    let Some(owners) = document.get_mut("owners").and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut changed = 0;
    for owner in owners {
        let Some(instance) = owner
            .get_mut("request")
            .and_then(|request| request.get_mut("instance"))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if let Some(value) = instance.remove("view") {
            instance.insert("runtime".to_string(), value);
            changed += 1;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;

    #[test]
    fn renames_view_to_runtime_on_rows() {
        let kept = r#"[{"id":"b","runtime":"structured"}]"#;
        assert_rewrites(
            "sessions.json",
            rename_instance_view_to_runtime,
            &[
                (
                    Some(
                        r#"[{"id":"a","view":"structured","launch_executable":"/bin/claude"},{"id":"b","runtime":"structured"}]"#,
                    ),
                    Some(
                        r#"[{"id":"a","runtime":"structured","launch_executable":"/bin/claude"},{"id":"b","runtime":"structured"}]"#,
                    ),
                ),
                (Some(kept), Some(kept)),
                (Some("not json"), Some("not json")),
                (None, None),
            ],
        );
    }

    #[test]
    fn a_view_rename_cannot_erase_duplicate_keys_before_v094() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("sessions.json");
        let row = serde_json::to_string(&crate::session::Instance::new("legacy", "/tmp/repo"))?;
        let bytes = format!(
            r#"[{{"view":"structured","extra":1,"extra":2,{}]"#,
            &row[1..]
        );
        fs::write(&path, &bytes)?;

        let error = rename_instance_view_to_runtime(&path).unwrap_err();
        assert!(format!("{error:#}").contains("duplicate object key \"extra\""));
        assert_eq!(fs::read(&path)?, bytes.as_bytes());
        assert!(crate::session::migration_backups(&path)?.is_empty());
        Ok(())
    }

    #[test]
    fn a_purge_snapshot_rename_cannot_erase_duplicate_keys_before_v094() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(crate::session::purge_owners::FILE_NAME);
        let bytes = br#"{"version":3,"owners":[{"runner":null,"r\u0075nner":{},"request":{"instance":{"view":"structured"}}}]}"#;
        fs::write(&path, bytes)?;

        let error = rename_purge_journal_view_to_runtime(dir.path()).unwrap_err();
        assert!(format!("{error:#}").contains("duplicate object key \"runner\""));
        assert_eq!(fs::read(&path)?, bytes);
        assert!(crate::session::migration_backups(&path)?.is_empty());
        Ok(())
    }

    #[test]
    fn renames_view_in_purge_journal_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(crate::session::purge_owners::FILE_NAME);
        fs::write(
            &path,
            r#"{"version":3,"owners":[{"token":"t","session_id":"s","profile":"default","generation":7,"request":{"session_id":"s","instance":{"id":"s","view":"structured"}}}]}"#,
        )?;

        rename_purge_journal_view_to_runtime(dir.path())?;

        let journal: Value = serde_json::from_slice(&fs::read(&path)?)?;
        let owner = &journal["owners"][0];
        let instance = &owner["request"]["instance"];
        assert_eq!(instance["runtime"], "structured");
        assert!(instance.get("view").is_none());
        assert_eq!(owner["token"], "t");
        assert_eq!(owner["generation"], 7);
        let after = fs::read(&path)?;
        rename_purge_journal_view_to_runtime(dir.path())?;
        assert_eq!(fs::read(&path)?, after);
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn repaired_session_file_is_renamed_on_the_next_startup() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let sessions = app.join("profiles/default/sessions.json");
        fs::create_dir_all(sessions.parent().unwrap())?;

        let damaged = b"[\xff]";
        fs::write(&sessions, damaged)?;
        run()?;
        assert_eq!(fs::read(&sessions)?, damaged);

        fs::write(
            &sessions,
            r#"[{"id":"0123456789abcdef","view":"structured"}]"#,
        )?;
        crate::migrations::set_version(crate::migrations::CURRENT_VERSION)?;
        let transaction = crate::daemon::lifecycle::Transaction::acquire_blocking_for(
            std::time::Duration::from_secs(1),
        )?;
        let serve = crate::daemon::serve_lock::try_lock_serve()?.unwrap();
        crate::migrations::run_migrations_under_exclusion(None, false, &transaction, &serve)?;

        let rows: Value = serde_json::from_slice(&fs::read(&sessions)?)?;
        assert_eq!(rows[0]["runtime"], "structured");
        assert!(rows[0].get("view").is_none());
        Ok(())
    }
}
