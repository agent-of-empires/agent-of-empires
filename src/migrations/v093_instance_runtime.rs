//! Migration v093: rename `view` to `runtime` on session instances in `sessions.json`
//! and in the instance snapshots inside `pending-purge-owners.json`.
//! Older rows persisted `"view"` (or omitted it for terminal/default); this migration
//! renames the JSON key to `"runtime"` while preserving the value (`"structured"` or absent/default).

use super::sessions_file::{parse_rows, MigratedSessions, PinnedSessions, Row};
use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use tracing::{info, warn};

pub fn run() -> Result<()> {
    let app = crate::session::get_app_dir()?;
    let sessions = MigratedSessions::run(&app, |path| {
        PinnedSessions::migrate(path, |pinned| rename_instance_view_to_runtime(path, pinned))
    })?;
    rename_purge_journal_view_to_runtime(&app)?;
    sessions.verify_current()
}

fn rename_instance_view_to_runtime(path: &Path, pinned: &PinnedSessions) -> Result<()> {
    let Some((mut file, _)) = pinned.file.open_read_snapshot()? else {
        return Ok(());
    };
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    let Ok(mut rows) = parse_rows(&bytes) else {
        warn!(target: "migrations.v093", path = %path.display(), "Preserved unreadable session component; repair it and run aoe migrate");
        return Ok(());
    };
    let mut changed = 0;
    for row in rows
        .iter_mut()
        .filter_map(Row::value_mut)
        .filter_map(Value::as_object_mut)
    {
        if let Some(value) = row.remove("view") {
            row.insert("runtime".into(), value);
            changed += 1;
        }
    }
    if changed > 0 {
        pinned.backup(path, &bytes)?;
        pinned
            .file
            .replace_preserving_permissions(&serde_json::to_vec_pretty(&rows)?)?;
        pinned.file.sync_parent()?;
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
    let mut document = match crate::session::serde_helpers::parse_unique(raw.as_bytes()) {
        Ok(document) => document,
        Err(error) => {
            warn!(target: "migrations.v093", path = %path.display(), %error, "Preserved purge journal that does not parse; repair it and run aoe migrate");
            return Ok(());
        }
    };
    let changed = rename_journal_owner_views(&mut document);
    if changed > 0 {
        crate::session::backup_pinned_before_migration(
            &root,
            crate::session::purge_owners::FILE_NAME.as_ref(),
            raw.as_bytes(),
        )?;
        file.replace(&serde_json::to_vec(&document)?)?;
        file.sync_parent()?;
        info!(target: "migrations.v093", changed, path = %path.display(), "renamed instance view to runtime in purge journal");
    }
    Ok(())
}

pub(crate) fn rename_journal_owner_views(document: &mut Value) -> usize {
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
    use std::fs;

    #[test]
    fn renames_view_to_runtime_on_rows() {
        let kept = r#"[{"id":"b","runtime":"structured"}]"#;
        assert_rewrites(
            "sessions.json",
            |path| {
                PinnedSessions::migrate(path, |pinned| {
                    rename_instance_view_to_runtime(path, pinned)
                })?;
                Ok(())
            },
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
