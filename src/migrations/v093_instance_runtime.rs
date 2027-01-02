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
    if rows.iter().any(|row| matches!(row, Row::Ambiguous(_))) {
        // Startup retries this rename after v095 has already validated each handoff.
        if super::get_current_version() >= 95 {
            super::v094_handoff_native_history::check_recorded_rows(&bytes, path)?;
        } else {
            super::v094_handoff_native_history::check_ambiguous_rows(&bytes, path)?;
        }
    }
    let mut changed = 0;
    for row in &mut rows {
        match row {
            Row::Parsed(Value::Object(row)) => {
                if let Some(value) = row.remove("view") {
                    row.insert("runtime".into(), value);
                    changed += 1;
                }
            }
            Row::Ambiguous(raw) => {
                if let Ok(Some(renamed)) = rename_unambiguous_raw_view(raw.get()) {
                    *raw = renamed;
                    changed += 1;
                }
            }
            _ => {}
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

// Duplicate unrelated fields must not strand the runtime under its retired name.
// Read raw keys and values so even escaped keys are counted without collapsing
// duplicates, and replace only the single key token, leaving repair evidence intact.
fn rename_unambiguous_raw_view(
    raw: &str,
) -> serde_json::Result<Option<Box<serde_json::value::RawValue>>> {
    use serde::de::{MapAccess, Visitor};
    use serde::Deserializer;
    use serde_json::value::RawValue;

    struct ViewKey;
    impl<'de> Visitor<'de> for ViewKey {
        type Value = Option<&'de RawValue>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("a session object")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut view = None;
            let mut views = 0;
            let mut runtimes = 0;
            while let Some(key) = map.next_key::<&RawValue>()? {
                match serde_json::from_str::<String>(key.get())
                    .map_err(serde::de::Error::custom)?
                    .as_str()
                {
                    "view" => {
                        views += 1;
                        view = Some(key);
                    }
                    "runtime" => runtimes += 1,
                    _ => {}
                }
                map.next_value::<&RawValue>()?;
            }
            Ok(if views == 1 && runtimes == 0 {
                view
            } else {
                None
            })
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let Some(key) = deserializer.deserialize_map(ViewKey)? else {
        return Ok(None);
    };
    let start = key.get().as_ptr() as usize - raw.as_ptr() as usize;
    let mut renamed = String::with_capacity(raw.len() + 3);
    renamed.push_str(&raw[..start]);
    renamed.push_str("\"runtime\"");
    renamed.push_str(&raw[start + key.get().len()..]);
    RawValue::from_string(renamed).map(Some)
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
    #[serial_test::serial]
    fn unrelated_duplicate_preserves_structured_runtime_through_storage_save() -> Result<()> {
        let _home = crate::session::test_support::isolate_app_dir();
        let storage = crate::session::Storage::new_unwatched("default")?;
        let instance = crate::session::Instance::new("structured", "/tmp");
        let mut row = serde_json::to_value(instance)?;
        row.as_object_mut().unwrap().remove("runtime");
        row["view"] = Value::String("structured".into());
        let row = serde_json::to_string(&row)?;
        let original = format!("[{{\"unknown\":1,\"unknown\":2,{}]", &row[1..]);
        let path = storage.sessions_path();
        fs::write(path, &original)?;

        fs::write(crate::session::get_app_dir()?.join(".schema_version"), "92")?;
        crate::migrations::run_migrations()?;

        storage.update(|instances, _| {
            assert_eq!(instances[0].runtime, crate::session::View::Structured);
            instances[0].title = "saved".into();
            Ok(())
        })?;
        let saved: Value = serde_json::from_slice(&fs::read(path)?)?;
        assert_eq!(saved[0]["title"], "saved");
        assert_eq!(saved[0]["runtime"], "structured");
        assert!(saved[0].get("view").is_none());
        Ok(())
    }

    #[test]
    fn ambiguous_rows_only_rename_the_unique_view_key() -> Result<()> {
        use serde_json::value::RawValue;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sessions.json");
        let rows = [
            r#"{ "v\u0069ew" : "structured", "other":1, "oth\u0065r":2 }"#,
            r#"{"view":"structured","v\u0069ew":"terminal","other":1,"other":2}"#,
            r#"{"view":"structured","runt\u0069me":"terminal","other":1,"other":2}"#,
            r#"{"view":"structured","nested":{"a":1,"\u0061":2}}"#,
        ];
        let original = format!("[{}]", rows.join(","));
        fs::write(&path, &original)?;

        PinnedSessions::migrate(&path, |pinned| {
            rename_instance_view_to_runtime(&path, pinned)
        })?;

        let after = fs::read(&path)?;
        let migrated: Vec<&RawValue> = serde_json::from_slice(&after)?;
        assert_eq!(
            migrated[0].get(),
            rows[0].replacen(r#""v\u0069ew""#, r#""runtime""#, 1)
        );
        assert_eq!(migrated[1].get(), rows[1]);
        assert_eq!(migrated[2].get(), rows[2]);
        assert_eq!(
            migrated[3].get(),
            rows[3].replacen("\"view\"", "\"runtime\"", 1)
        );
        let backups = crate::session::migration_backups(&path)?;
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0].1)?, original.as_bytes());
        PinnedSessions::migrate(&path, |pinned| {
            rename_instance_view_to_runtime(&path, pinned)
        })?;
        assert_eq!(fs::read(&path)?, after);
        Ok(())
    }

    #[test]
    fn a_view_rename_cannot_erase_duplicate_keys_before_v094() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("sessions.json");
        let row = serde_json::to_string(&crate::session::Instance::new("legacy", "/tmp/repo"))?;
        let bytes = format!(
            r#"[{{"view":"structured","terminal_handoff":{{}},"extra":1,"extra":2,{}]"#,
            &row[1..]
        );
        fs::write(&path, &bytes)?;

        let error = PinnedSessions::migrate(&path, |pinned| {
            rename_instance_view_to_runtime(&path, pinned)
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("duplicate object key \"extra\""));
        assert_eq!(fs::read(&path)?, bytes.as_bytes());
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
