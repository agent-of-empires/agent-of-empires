//! Drop the launch metadata core saved for its deleted OMP breadcrumb reader. plugin-omp
//! captures the session id. A saved `Omp` capture no longer decodes, so migrations that read
//! typed rows before this one decode a stripped copy.

use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::path::Path;

type Object = Map<String, Value>;

pub fn run() -> Result<()> {
    use super::v045_runner_scope_ownership::{migrate_journal, JournalOutcome};
    let app = crate::session::get_app_dir()?;
    for path in super::sessions_file::session_files(&app)? {
        migrate_file(&path)?;
    }
    let root = crate::session::AnchoredDir::open(&app)?;
    let _identity = crate::session::acquire_session_identity_lock()?;
    let path = app.join(crate::session::purge_owners::FILE_NAME);
    match migrate_journal(&root, &app)? {
        JournalOutcome::Unchanged => {}
        JournalOutcome::Rewritten => {
            tracing::info!(target: "migrations.v092", path = %path.display(), "Removed saved OMP capture state from pending purges");
        }
        // It fences deletes until repaired, which is no reason to keep AoE from starting.
        JournalOutcome::Undecodable(error) => {
            tracing::warn!(target: "migrations.v092", path = %path.display(), error = %format!("{error:#}"), "Preserved an unreadable pending purge journal; deletes stay refused until it is repaired and aoe migrate has run");
        }
    }
    Ok(())
}

/// A pending purge can hold the only copy of its session's row.
pub(crate) fn strip_purge_journal(journal: &mut Value) -> bool {
    let Some(owners) = journal.get_mut("owners").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for owner in owners {
        if let Some(row) = owner
            .pointer_mut("/request/instance")
            .and_then(Value::as_object_mut)
        {
            changed |= strip_row(row);
        }
    }
    changed
}

fn migrate_file(path: &Path) -> Result<()> {
    // Follows links, so a dangling link is skipped like v045.
    if !path.try_exists()? {
        return Ok(());
    }
    let directory = path.parent().context("sessions file has no parent")?;
    let _lock =
        crate::session::acquire_storage_flock(directory, crate::session::STORAGE_LOCK_FILENAME)?;
    // Not `read_rows`: it skips a file that cannot be read now, whose rows would then never be
    // cleaned.
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    if bytes.trim_ascii().is_empty() {
        return Ok(());
    }
    let mut rows: Vec<Value> = match serde_json::from_slice(&bytes) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(target: "migrations.v092", path = %path.display(), %error, "Preserved an invalid session list; repair it and run aoe migrate");
            return Ok(());
        }
    };
    let mut stripped = 0;
    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
        stripped += usize::from(strip_row(row));
    }
    // A profile directory may be a link, which `ResolvedDataFile` refuses to open.
    let file = crate::session::ResolvedDataFile::open(
        &directory
            .canonicalize()?
            .join(path.file_name().context("sessions file has no name")?),
    )?;
    if stripped > 0 {
        crate::session::backup_before_migration(path)?;
        file.replace_preserving_permissions(&serde_json::to_vec_pretty(&rows)?)?;
        tracing::info!(target: "migrations.v092", path = %path.display(), stripped, "Removed saved OMP capture state");
    }
    // Also on a rerun: an earlier attempt may have rewritten the file and failed to sync it.
    file.sync_parent()
}

/// Decode a row that may predate this migration.
pub(super) fn decode_row(row: &Value) -> serde_json::Result<crate::session::Instance> {
    let mut row = row.clone();
    if let Some(fields) = row.as_object_mut() {
        strip_row(fields);
    }
    serde_json::from_value(row)
}

fn strip_row(row: &mut Object) -> bool {
    let mut changed = row.remove("omp_capture_generation").is_some();
    changed |= strip_execution(row, "active_execution");
    if let Some(handoff) = object(row, "terminal_handoff") {
        changed |= strip_handoff(handoff);
    }
    if let Some(checkpoint) = object(row, "native_birth_checkpoint") {
        changed |= strip_launch(checkpoint);
    }
    changed
}

pub(super) fn strip_handoff(handoff: &mut Object) -> bool {
    let mut changed = strip_conversation(handoff, "source_conversation");
    changed |= strip_conversation(handoff, "terminal");
    if let Some(launch) = object(handoff, "launch") {
        changed |= strip_launch(launch);
    }
    changed
}

fn strip_launch(launch: &mut Object) -> bool {
    let mut changed = launch.remove("omp_capture_metadata").is_some();
    changed |= strip_conversation(launch, "prior");
    changed |= strip_conversation(launch, "launched");
    changed
}

fn strip_conversation(parent: &mut Object, key: &str) -> bool {
    object(parent, key).is_some_and(|conversation| strip_execution(conversation, "active"))
}

fn strip_execution(parent: &mut Object, key: &str) -> bool {
    let Some(capture) = object(parent, key)
        .and_then(|execution| execution.get_mut("capture"))
        // An object with another entry too is malformed, and stays for its readers to refuse.
        .filter(|capture| {
            capture
                .as_object()
                .is_some_and(|entries| entries.len() == 1 && entries.contains_key("Omp"))
        })
    else {
        return false;
    };
    *capture = Value::Null;
    true
}

fn object<'a>(parent: &'a mut Object, key: &str) -> Option<&'a mut Object> {
    parent.get_mut(key).and_then(Value::as_object_mut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Instance;
    use serde_json::json;

    fn metadata() -> Value {
        json!({
            "layout": {"sessions": "/s", "managed_sessions": "/s", "terminal_sessions": "/t", "kind": "managed"},
            "launched_at_ms": 1, "launch_id": "l", "launch_marker": "m",
            "routing_fingerprint": "f", "container_runtime": null,
        })
    }

    fn execution(capture: Value) -> Value {
        json!({
            "launch_id": "l",
            "binding": {
                "agent": "omp", "stores": ["/s"], "configuration": [], "cwd": "/tmp",
                "cwd_filesystem": "host", "filesystem": "host", "exported_default_store": null,
            },
            "capture": capture, "container": null, "container_cwd": null,
        })
    }

    #[test]
    fn strips_every_saved_location_once_and_nothing_else() -> Result<()> {
        let row = |capture: Value| {
            let state = json!({"session_id": "sid", "active": execution(capture.clone())});
            json!({
                "id": "a",
                "active_execution": execution(capture),
                "terminal_handoff": {
                    "source_conversation": state, "terminal": state,
                    "launch": {"generation": 1, "prior": state, "launched": state},
                },
                "native_birth_checkpoint": {"generation": 1, "prior": state, "launched": state},
                // A name match outside the known places is not ours to touch.
                "opaque": {"omp_capture_metadata": 1, "capture": {"Omp": 2}},
            })
        };
        let mut old = row(json!({"Omp": metadata()}));
        old["omp_capture_generation"] = json!("g");
        old["terminal_handoff"]["launch"]["omp_capture_metadata"] = metadata();
        old["native_birth_checkpoint"]["omp_capture_metadata"] = metadata();
        let other = row(json!({"Hooks": "/hooks"}));
        let mixed = row(json!({"Omp": null, "Hooks": "/hooks"}));

        // Through a linked profile directory, as an account switcher makes.
        let root = tempfile::tempdir()?;
        std::fs::create_dir(root.path().join("default"))?;
        std::os::unix::fs::symlink("default", root.path().join("alias"))?;
        let path = root.path().join("alias/sessions.json");
        std::fs::write(&path, serde_json::to_vec(&json!([old, other, mixed]))?)?;
        for _ in 0..2 {
            migrate_file(&path)?;
            let migrated: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
            assert_eq!(migrated, json!([row(Value::Null), other, mixed]));
            assert_eq!(crate::session::migration_backups(&path)?.len(), 1);
        }
        Ok(())
    }

    fn purge_journal(row: &Instance, version: u32, capture: Value) -> String {
        let mut row = serde_json::to_value(row).unwrap();
        row["active_execution"] = execution(capture);
        json!({"version": version, "owners": [{
            "token": uuid::Uuid::nil(), "session_id": row["id"], "profile": "default",
            "generation": 0, "protection": {"paths": [], "branches": []},
            "runner": {"state": "unresolved", "error": "e"}, "additional_protection": null,
            "request": {
                "session_id": row["id"], "instance": row, "delete_worktree": false,
                "delete_branch": false, "delete_sandbox": false, "force_delete": false,
                "detach_hooks": true, "keep_scratch": true,
            },
        }]})
        .to_string()
    }

    #[test]
    fn an_old_purge_journal_decodes_clean_for_migration_and_restore() -> Result<()> {
        use crate::session::purge_owners::{upcast_journal, JournalInput};
        let row = Instance::new("omp", "/tmp/repo");
        let clean = purge_journal(&row, 3, Value::Null);
        for version in [2, 3] {
            let old = purge_journal(&row, version, json!({"Omp": metadata()}));
            for input in [JournalInput::Migration, JournalInput::CompleteBackup] {
                assert_eq!(upcast_journal(&old, input)?.as_ref(), clean.as_bytes());
            }
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn startup_cleans_a_pending_purge_and_keeps_a_damaged_journal() -> Result<()> {
        let row = Instance::new("omp", "/tmp/repo");
        let old = purge_journal(&row, 3, json!({"Omp": metadata()})).into_bytes();
        let clean = purge_journal(&row, 3, Value::Null).into_bytes();
        let mixed = purge_journal(&row, 3, json!({"Omp": null, "Hooks": "/hooks"})).into_bytes();
        let damaged = [mixed, Vec::new(), b"\xff".to_vec()].map(|bytes| (bytes.clone(), bytes));
        for (before, after) in [(old, clean)].into_iter().chain(damaged) {
            let home = tempfile::tempdir()?;
            let _home = crate::session::test_support::isolate_app_dir_at(home.path());
            let app = crate::session::get_app_dir()?;
            let journal = app.join(crate::session::purge_owners::FILE_NAME);
            std::fs::write(&journal, &before)?;
            std::fs::write(app.join(".schema_version"), "91")?;
            crate::migrations::run_migrations()?;
            assert!(!crate::migrations::has_pending_migrations());
            assert_eq!(std::fs::read(&journal)?, after);
            let backups = crate::session::migration_backups(&journal)?;
            assert_eq!(backups.len(), usize::from(before != after));
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn aoe_migrate_reports_a_damaged_journal_and_cleans_a_repaired_one() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        crate::tmux::tool_retirement::initialize(&app)?;
        let current = crate::migrations::current_schema_version().to_string();
        std::fs::write(app.join(".schema_version"), current)?;
        let journal = app.join(crate::session::purge_owners::FILE_NAME);
        std::fs::write(&journal, "{")?;
        assert!(crate::migrations::run_migrations_announced(None).is_err());
        assert_eq!(std::fs::read(&journal)?, b"{");

        let row = Instance::new("omp", "/tmp/repo");
        std::fs::write(&journal, purge_journal(&row, 3, json!({"Omp": metadata()})))?;
        // Scope recovery comes after the cleanup and may still refuse the unresolved runner.
        let _ = crate::migrations::run_migrations_announced(None);
        let clean = purge_journal(&row, 3, Value::Null);
        assert_eq!(std::fs::read_to_string(&journal)?, clean);
        Ok(())
    }

    #[test]
    fn a_session_list_that_cannot_be_read_is_retried_but_a_damaged_one_is_kept() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("sessions.json");
        std::fs::create_dir(&path)?;
        assert!(migrate_file(&path).is_err());
        std::fs::remove_dir(&path)?;
        for damaged in [b"{".as_slice(), b"\xff"] {
            std::fs::write(&path, damaged)?;
            migrate_file(&path)?;
            assert_eq!(std::fs::read(&path)?, damaged);
        }
        Ok(())
    }

    /// v045 skips a file with a row it cannot decode; v048 and v060 fail on such a handoff.
    /// Handoffs did not exist before v048's release.
    #[test]
    #[serial_test::serial]
    fn an_older_install_upgrades_with_a_saved_omp_launch() -> Result<()> {
        for (version, with_handoff) in [("44", false), ("47", true)] {
            let home = tempfile::tempdir()?;
            let _home = crate::session::test_support::isolate_app_dir_at(home.path());
            let app = crate::session::get_app_dir()?;
            crate::session::purge_owners::initialize(&app)?;
            let storage = crate::session::Storage::new_unwatched("default")?;
            let mut instance = Instance::new("omp", "/tmp/repo");
            instance.agent_session_id = Some("sid".into());
            let saved = execution(json!({"Omp": metadata()}));
            let mut row = serde_json::to_value(&instance)?;
            row["active_execution"] = saved.clone();
            row.as_object_mut().unwrap().remove("terminal_scopes");
            if with_handoff {
                let mut intent = crate::session::test_support::launch_owed_handoff(&instance);
                intent.terminal = Some(instance.conversation_state());
                let mut handoff = serde_json::to_value(&intent)?;
                handoff["terminal"]["active"] = saved;
                handoff.as_object_mut().unwrap().remove("outcome");
                row["terminal_handoff"] = handoff;
            }
            std::fs::write(storage.sessions_path(), serde_json::to_vec(&json!([row]))?)?;
            std::fs::write(app.join(".schema_version"), version)?;

            crate::migrations::run_migrations()?;

            let raw: Value = serde_json::from_slice(&std::fs::read(storage.sessions_path())?)?;
            if with_handoff {
                assert_eq!(raw[0]["terminal_handoff"]["outcome"], "continue", "v060");
            } else {
                assert_eq!(raw[0].get("terminal_scopes"), Some(&Value::Null), "v045");
            }
            let loaded = storage.load()?;
            let active = loaded[0].active_execution.as_ref().expect("kept execution");
            assert_eq!(active.launch_id, "l");
            assert!(active.capture.is_none());
            assert_eq!(loaded[0].agent_session_id.as_deref(), Some("sid"));
        }
        Ok(())
    }
}
