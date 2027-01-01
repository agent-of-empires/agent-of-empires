//! Freeze the failed-resume history decision before terminal handoff replay.

use anyhow::{Context, Result};
use serde::{de, Deserialize, Deserializer};
use serde_json::{map::Entry, Map, Value};
use std::fmt;
use std::io::Read;
use std::path::Path;

use crate::session::{ResumeIntent, TerminalHandoffIntent, TerminalHandoffOutcome};

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app: &Path) -> Result<()> {
    for path in super::sessions_file::session_files(app)? {
        migrate_sessions(&path)?;
    }
    migrate_purge_snapshots(app)
}

fn migrate_sessions(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let directory = path.parent().context("sessions file has no parent")?;
    let _lock =
        crate::session::acquire_storage_flock(directory, crate::session::STORAGE_LOCK_FILENAME)?;
    let file = crate::session::ResolvedDataFile::open(path)?;
    let Some((mut snapshot, _)) = file.open_read_snapshot()? else {
        return Ok(());
    };
    let mut raw = Vec::new();
    snapshot.read_to_end(&mut raw)?;
    let Some(mut rows) = read_sessions(&raw, path, "v094")? else {
        return Ok(());
    };
    let mut changed = 0;
    let mut handoffs = false;
    for (index, row) in rows.iter_mut().enumerate() {
        if let Some(recorded) = record_preservation(row).with_context(|| {
            format!(
                "invalid terminal handoff at session row {index} in {}",
                path.display()
            )
        })? {
            changed += recorded as usize;
            handoffs = true;
        }
    }
    if changed > 0 {
        crate::session::backup_before_migration(path)?;
        file.replace_preserving_permissions(&serde_json::to_vec_pretty(&rows)?)?;
        tracing::info!(target: "migrations.v094", path = %path.display(), changed, "Recorded terminal handoff native history decisions");
    }
    if handoffs {
        // Retry the directory sync even if a prior attempt already wrote the values.
        file.sync_parent()?;
    }
    Ok(())
}

fn migrate_purge_snapshots(app: &Path) -> Result<()> {
    let path = app.join(crate::session::purge_owners::FILE_NAME);
    if !path.try_exists()? {
        return Ok(());
    }
    let root = crate::session::AnchoredDir::open(app)?;
    let file = root.bind_file(crate::session::purge_owners::FILE_NAME.as_ref())?;
    let (lock, lock_path) = file.open_sidecar()?;
    let _guard = crate::session::acquire_open_storage_flock(lock, &lock_path)?;
    let Some(raw) = file
        .read()
        .with_context(|| format!("could not read purge journal {}", path.display()))?
    else {
        return Ok(());
    };
    let UniqueJson(mut journal) = read_component(raw.as_bytes(), &path)?;
    anyhow::ensure!(
        journal.get("version").and_then(Value::as_u64) == Some(3),
        "unsupported pending purge journal version"
    );
    let owners = journal
        .get_mut("owners")
        .and_then(Value::as_array_mut)
        .context("invalid pending purge journal owners")?;
    let mut changed = 0;
    let mut handoffs = false;
    for (index, owner) in owners.iter_mut().enumerate() {
        let Some(row) = owner
            .get_mut("request")
            .and_then(|request| request.get_mut("instance"))
        else {
            continue;
        };
        if let Some(recorded) = record_preservation(row)
            .with_context(|| format!("invalid terminal handoff in purge journal owner {index}"))?
        {
            changed += recorded as usize;
            handoffs = true;
        }
    }
    if changed > 0 {
        crate::session::backup_before_migration(&path)?;
        file.replace(&serde_json::to_vec(&journal)?)?;
        tracing::info!(target: "migrations.v094", path = %path.display(), changed, "Recorded terminal handoff native history decisions in purge snapshots");
    }
    if handoffs {
        file.sync_parent()?;
    }
    Ok(())
}

/// Defer unreadable session lists, but never let a rewrite normalize ambiguous keys.
pub(super) fn read_sessions(
    bytes: &[u8],
    path: &Path,
    migration: &str,
) -> Result<Option<Vec<Value>>> {
    match serde_json::from_slice::<UniqueJson>(bytes) {
        Ok(UniqueJson(Value::Array(rows))) => Ok(Some(rows)),
        Ok(_) => {
            tracing::warn!(target: "migrations", migration, path = %path.display(), "Preserved invalid session component; repair it and run aoe migrate");
            Ok(None)
        }
        Err(error) => {
            // Runtime's recovery reader decodes Vec<Value> and accepts duplicate keys.
            // Check the whole document: a duplicate before a syntax error is still unreadable.
            if serde_json::from_slice::<Vec<Value>>(bytes).is_ok() {
                return Err(error).with_context(|| {
                    format!(
                        "could not migrate session list in {}; repair it and run aoe migrate",
                        path.display()
                    )
                });
            }
            tracing::warn!(target: "migrations", migration, path = %path.display(), %error, "Preserved unreadable session component; repair it and run aoe migrate");
            Ok(None)
        }
    }
}

/// Retain the v093 repair policy for unreadable journals, but reject a duplicate in any
/// otherwise readable component before the v093 rewrite can erase evidence needed by v094.
pub(super) fn read_journal(raw: &str, path: &Path) -> Result<Option<Value>> {
    match read_component::<UniqueJson>(raw.as_bytes(), path) {
        Ok(UniqueJson(journal)) => Ok(Some(journal)),
        Err(error) if serde_json::from_str::<Value>(raw).is_ok() => Err(error),
        Err(error) => {
            tracing::warn!(target: "migrations.v093", path = %path.display(), %error, "Preserved purge journal that does not parse; repair it and run aoe migrate");
            Ok(None)
        }
    }
}

/// The two builds that wrote 94 cannot be distinguished by the marker alone. A preview-only
/// capture gate is not proof of a handoff's history decision. The decision must already be
/// present and valid wherever a handoff exists; never derive it here from today's row.
pub(super) fn require_recorded_history(row: &Value) -> Result<()> {
    anyhow::ensure!(row.is_object(), "session row is not an object");
    let Some(handoff) = row.get("terminal_handoff").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    anyhow::ensure!(
        handoff
            .get("preserve_native_history")
            .is_some_and(Value::is_boolean),
        "terminal handoff has no explicit boolean preserve_native_history decision"
    );
    validated_intent(handoff)?;
    Ok(())
}

fn validated_intent(handoff: &Value) -> Result<TerminalHandoffIntent> {
    let intent = TerminalHandoffIntent::deserialize(handoff)
        .context("existing terminal handoff authority is malformed")?;
    intent.validate_relationships()?;
    Ok(intent)
}

fn read_component<T: serde::de::DeserializeOwned>(bytes: &[u8], path: &Path) -> Result<T> {
    // Skipping a component could let runtime persist an unmigrated handoff with the new default.
    serde_json::from_slice(bytes).with_context(|| {
        format!(
            "could not migrate terminal handoff history in {}; repair it and run aoe migrate",
            path.display()
        )
    })
}

// A whole-component rewrite must not turn duplicate fields into unambiguous authority.
struct UniqueJson(Value);

impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueJsonVisitor;

        impl<'de> de::Visitor<'de> for UniqueJsonVisitor {
            type Value = UniqueJson;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON without duplicate object keys")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<UniqueJson, A::Error> {
                let mut object = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    match object.entry(key) {
                        Entry::Vacant(entry) => {
                            let UniqueJson(value) = map.next_value()?;
                            entry.insert(value);
                        }
                        Entry::Occupied(entry) => {
                            return Err(de::Error::custom(format_args!(
                                "duplicate object key {:?}",
                                entry.key()
                            )));
                        }
                    }
                }
                Ok(UniqueJson(Value::Object(object)))
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<UniqueJson, A::Error> {
                let mut values = Vec::new();
                while let Some(UniqueJson(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(UniqueJson(Value::Array(values)))
            }

            fn visit_unit<E: de::Error>(self) -> Result<UniqueJson, E> {
                Ok(UniqueJson(Value::Null))
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<UniqueJson, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<UniqueJson, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<UniqueJson, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<UniqueJson, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<UniqueJson, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<UniqueJson, E> {
                Ok(UniqueJson(value.into()))
            }
        }

        deserializer.deserialize_any(UniqueJsonVisitor)
    }
}

/// None means no handoff; Some reports whether the existing handoff changed.
fn record_preservation(row: &mut Value) -> Result<Option<bool>> {
    let Some(handoff) = row.get("terminal_handoff").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let intent = validated_intent(handoff)?;
    if handoff.get("preserve_native_history").is_some() {
        return Ok(Some(false));
    }
    let preserve = intent.outcome == TerminalHandoffOutcome::Fresh
        && LegacyTargets::deserialize(&*row)?.matches_failed_target();
    row["terminal_handoff"]["preserve_native_history"] = Value::Bool(preserve);
    Ok(Some(true))
}

#[derive(Deserialize)]
struct LegacyTargets<'a> {
    #[serde(borrow)]
    acp_session_id: Option<&'a str>,
    #[serde(borrow)]
    agent_session_id: Option<&'a str>,
    #[serde(borrow)]
    resume_probe_failed_sid: Option<&'a str>,
    #[serde(default)]
    resume_intent: ResumeIntent,
}

impl LegacyTargets<'_> {
    fn matches_failed_target(&self) -> bool {
        let target = match &self.resume_intent {
            ResumeIntent::Cleared => None,
            ResumeIntent::Use(sid) => Some(sid.as_str()),
            ResumeIntent::Fork { from } => Some(from.as_str()),
            ResumeIntent::Default => self.agent_session_id,
        };
        self.resume_probe_failed_sid
            .is_some_and(|failed| self.acp_session_id == Some(failed) || target == Some(failed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Instance;
    use serde_json::json;
    use std::fs;

    fn old_row() -> Result<Value> {
        let row = Instance::new("pending", "/tmp/repo");
        let mut handoff = crate::session::test_support::launch_owed_handoff(&row);
        handoff.stage = crate::session::TerminalHandoffStage::RetirementPending;
        let mut value = serde_json::to_value(row)?;
        let mut handoff = serde_json::to_value(handoff)?;
        handoff
            .as_object_mut()
            .unwrap()
            .remove("preserve_native_history");
        handoff["unknown_capture"] = json!({"keep": 17});
        value["terminal_handoff"] = handoff;
        value["resume_probe_failed_sid"] = json!("failed");
        Ok(value)
    }

    #[test]
    fn legacy_pending_handoffs_freeze_the_failed_target_decision() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("sessions.json");
        let mut acp = old_row()?;
        acp["acp_session_id"] = json!("failed");
        let mut default = old_row()?;
        default["agent_session_id"] = json!("failed");
        let mut selected = old_row()?;
        selected["resume_intent"] = serde_json::to_value(ResumeIntent::Use("failed".into()))?;
        let mut fork = old_row()?;
        fork["resume_intent"] = serde_json::to_value(ResumeIntent::Fork {
            from: "failed".into(),
        })?;
        let mut cleared = default.clone();
        cleared["resume_intent"] = serde_json::to_value(ResumeIntent::Cleared)?;
        let mut unrelated = default.clone();
        unrelated["resume_intent"] = serde_json::to_value(ResumeIntent::Use("other".into()))?;
        let mut continuing = acp.clone();
        continuing["terminal_handoff"]["outcome"] = json!("continue");
        let mut already_recorded = old_row()?;
        already_recorded["terminal_handoff"]["preserve_native_history"] = json!(true);
        let mut recorded_false = acp.clone();
        recorded_false["terminal_handoff"]["preserve_native_history"] = json!(false);
        let mut cases = [
            (acp, true),
            (default, true),
            (selected, true),
            (fork, true),
            (cleared, false),
            (unrelated, false),
            (continuing, false),
            (already_recorded, true),
            (recorded_false, false),
        ];
        let mut rows = vec![serde_json::to_value(Instance::new("plain", "/tmp/repo"))?];
        rows.extend(cases.iter().map(|(row, _)| row.clone()));
        fs::write(&path, serde_json::to_vec(&rows)?)?;

        run_in(root.path())?;

        let committed = fs::read(&path)?;
        let migrated: Vec<Value> = serde_json::from_slice(&committed)?;
        assert_eq!(migrated[0], rows[0]);
        for (index, (expected, preserve)) in cases.iter_mut().enumerate() {
            expected["terminal_handoff"]["preserve_native_history"] = json!(preserve);
            assert_eq!(&migrated[index + 1], &*expected);
        }
        run_in(root.path())?;
        assert_eq!(fs::read(&path)?, committed);
        assert_eq!(crate::session::migration_backups(&path)?.len(), 1);
        Ok(())
    }

    #[test]
    fn frozen_purge_snapshot_gets_the_same_decision() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(crate::session::purge_owners::FILE_NAME);
        let mut row = old_row()?;
        row["acp_session_id"] = json!("failed");
        let mut journal = json!({"version": 3, "owners": [{"request": {"instance": row}}]});
        fs::write(&path, serde_json::to_vec(&journal)?)?;

        run_in(root.path())?;

        let handoff = &mut journal["owners"][0]["request"]["instance"]["terminal_handoff"];
        handoff["preserve_native_history"] = json!(true);
        assert_eq!(serde_json::from_slice::<Value>(&fs::read(&path)?)?, journal);
        Ok(())
    }

    #[test]
    fn duplicate_session_scopes_preserve_entire_profile() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("sessions.json");
        let handoff = serde_json::to_string(&old_row()?)?;
        let mut plain = serde_json::to_value(Instance::new("plain", "/tmp/repo"))?;
        plain["terminal_scopes"] = json!([]);
        let plain = serde_json::to_string(&plain)?;
        let bytes = format!(r#"[{handoff},{{"terminal_scopes":null,{}]"#, &plain[1..]);
        fs::write(&path, &bytes)?;

        assert!(run_in(root.path()).is_err());
        assert_eq!(fs::read(&path)?, bytes.as_bytes());
        assert!(crate::session::migration_backups(&path)?.is_empty());
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn duplicate_unknown_key_blocks_migration_until_healthy_handoff_can_be_preserved() -> Result<()>
    {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let storage = crate::session::Storage::new_unwatched("pending")?;
        let path = storage.sessions_path();
        super::super::set_version(93)?;
        let mut healthy = old_row()?;
        healthy["acp_session_id"] = json!("failed");
        let handoff = serde_json::to_string(&healthy)?;
        let plain = serde_json::to_string(&Instance::new("plain", "/tmp/repo"))?;
        let bytes = format!(r#"[{handoff},{{"extra":1,"extra":2,{}]"#, &plain[1..]);
        fs::write(path, &bytes)?;

        let error = crate::migrations::run_migrations().unwrap_err();
        assert!(format!("{error:#}").contains("duplicate object key \"extra\""));
        assert_eq!(super::super::get_current_version(), 93);
        assert_eq!(fs::read(path)?, bytes.as_bytes());
        assert!(crate::session::migration_backups(path)?.is_empty());

        fs::write(path, format!(r#"[{handoff},{{"extra":2,{}]"#, &plain[1..]))?;
        crate::migrations::run_migrations()?;

        let migrated: Vec<Value> = serde_json::from_slice(&fs::read(path)?)?;
        assert_eq!(
            migrated[0]["terminal_handoff"]["preserve_native_history"],
            json!(true)
        );
        assert_eq!(migrated[1]["extra"], json!(2));
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn repaired_profile_requires_explicit_handoff_recovery_before_replay() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let app = crate::session::get_app_dir()?;
        let storage = crate::session::Storage::new_unwatched("repaired")?;
        let path = storage.sessions_path();
        let unreadable = br#"[{"extra":1,"extra":2},"#;
        fs::write(path, unreadable)?;
        super::super::set_version(93)?;

        crate::migrations::run_migrations()?;

        assert_eq!(
            super::super::get_current_version(),
            super::super::CURRENT_VERSION
        );
        assert_eq!(fs::read(path)?, unreadable);
        assert!(crate::session::migration_backups(path)?.is_empty());
        let mut row = old_row()?;
        row["acp_session_id"] = json!("failed");
        let repaired = serde_json::to_vec(&[row])?;
        fs::write(path, &repaired)?;

        let error = storage.load().unwrap_err();
        assert!(format!("{error:#}").contains("terminal handoff needs migration"));
        assert!(storage.load_instances_readonly().is_err());
        assert!(storage.load_instances_complete().is_err());
        assert!(storage
            .update(|_, _| -> Result<()> { panic!("unmigrated handoff exposed to update") })
            .is_err());
        assert_eq!(fs::read(path)?, repaired);

        crate::session::purge_owners::initialize(&app)?;
        crate::migrations::run_migrations_announced(None)?;

        let loaded = storage.load_instances_complete()?;
        let handoff = loaded[0].terminal_handoff.as_deref().expect("kept handoff");
        assert!(handoff.preserve_native_history);
        Ok(())
    }

    #[test]
    fn escaped_duplicate_runner_preserves_entire_purge_journal() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(crate::session::purge_owners::FILE_NAME);
        let row = serde_json::to_string(&old_row()?)?;
        let bytes = format!(
            r#"{{"version":3,"owners":[{{"runner":null,"r\u0075nner":{{}},"request":{{"instance":{row}}}}}]}}"#
        );
        fs::write(&path, &bytes)?;

        assert!(run_in(root.path()).is_err());
        assert_eq!(fs::read(&path)?, bytes.as_bytes());
        assert!(crate::session::migration_backups(&path)?.is_empty());
        Ok(())
    }

    #[test]
    fn malformed_explicit_decision_does_not_rewrite_other_rows() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("sessions.json");
        let mut malformed = old_row()?;
        malformed["terminal_handoff"]["preserve_native_history"] = Value::Null;
        let bytes = serde_json::to_vec(&[old_row()?, malformed])?;
        fs::write(&path, &bytes)?;

        assert!(run_in(root.path()).is_err());
        assert_eq!(fs::read(&path)?, bytes);
        assert!(crate::session::migration_backups(&path)?.is_empty());
        Ok(())
    }
}
