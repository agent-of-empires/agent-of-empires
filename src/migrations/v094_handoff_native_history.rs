//! Freeze the failed-resume history decision before terminal handoff replay.

use anyhow::{Context, Result};
use serde::{de, Deserialize, Deserializer};
use serde_json::{map::Entry, Map, Value};
use std::fmt;
use std::io::Read;
use std::path::Path;

use super::sessions_file::{raw_fields, MigratedSessions, PinnedSessions};
use crate::session::{ResumeIntent, TerminalHandoffIntent, TerminalHandoffOutcome};

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app: &Path) -> Result<()> {
    visit_components(app, Mode::RecordLegacy).map(|_| ())
}

/// The OMP preview and the handoff migration both published schema 94. Only an explicit
/// decision proves what recovery may do. Check every component before v095 writes anything.
pub(super) fn preflight(app: &Path) -> Result<MigratedSessions<'_>> {
    visit_components(app, Mode::RequireRecorded)
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    RecordLegacy,
    RequireRecorded,
}

fn visit_components(app: &Path, mode: Mode) -> Result<MigratedSessions<'_>> {
    let sessions = MigratedSessions::run(app, |path| {
        PinnedSessions::migrate(path, |pinned| migrate_sessions(path, pinned, mode))
    })?;
    migrate_purge_snapshots(app, mode)?;
    sessions.verify_current()?;
    Ok(sessions)
}

fn migrate_sessions(path: &Path, pinned: &PinnedSessions, mode: Mode) -> Result<()> {
    let file = &pinned.file;
    let Some((mut snapshot, _)) = file.open_read_snapshot()? else {
        return Ok(());
    };
    let mut raw = Vec::new();
    snapshot.read_to_end(&mut raw)?;
    if mode == Mode::RequireRecorded {
        return check_recorded_rows(&raw, path);
    }
    let Some(mut rows) = read_sessions(&raw, path, "v094")? else {
        return Ok(());
    };
    let mut changed = 0;
    let mut handoffs = false;
    for (index, row) in rows.iter_mut().enumerate() {
        if let Some(recorded) = record_preservation(row, mode).with_context(|| {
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
        pinned.backup(path, &raw)?;
        file.replace_preserving_permissions(&serde_json::to_vec_pretty(&rows)?)?;
        tracing::info!(target: "migrations.v094", path = %path.display(), changed, "Recorded terminal handoff native history decisions");
    }
    if handoffs && mode == Mode::RecordLegacy {
        // Retry the directory sync even if a prior attempt already wrote the values.
        file.sync_parent()?;
    }
    Ok(())
}

// This pass never rewrites the list. A duplicate in a different row cannot change a decision.
pub(super) fn check_recorded_rows(bytes: &[u8], path: &Path) -> Result<()> {
    let Ok(rows) = serde_json::from_slice::<Vec<&serde_json::value::RawValue>>(bytes) else {
        return check_ambiguous_rows(bytes, path);
    };
    for (index, raw) in rows.into_iter().enumerate() {
        let handoffs = raw_fields(raw, "terminal_handoff")?;
        if handoffs.is_empty() || matches!(handoffs.as_slice(), [one] if one.get() == "null") {
            continue;
        }
        let mut value = session_projection(raw.get()).with_context(|| {
            format!(
                "ambiguous terminal handoff in {} row {index}",
                path.display()
            )
        })?;
        record_preservation(&mut value, Mode::RequireRecorded).with_context(|| {
            format!("invalid terminal handoff in {} row {index}", path.display())
        })?;
    }
    Ok(())
}

pub(super) const SESSION_DISPLAY_FIELDS: [&str; 3] = ["title", "last_auto_title", "group_path"];

// Validation only. Storage can recover repeated display fields, but a rewrite through Value
// would silently settle conflicting keys. Keep nested data and every other field strict.
fn session_projection(raw: &str) -> serde_json::Result<Value> {
    struct SessionFields;
    impl<'de> de::Visitor<'de> for SessionFields {
        type Value = Value;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a session object")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
            let mut fields = Map::new();
            while let Some(key) = map.next_key::<String>()? {
                let UniqueJson(value) = map.next_value()?;
                if let Some(previous) = fields.get(&key) {
                    if SESSION_DISPLAY_FIELDS.contains(&key.as_str()) && previous == &value {
                        continue;
                    }
                    return Err(de::Error::custom(format_args!(
                        "duplicate object key {key:?}"
                    )));
                }
                fields.insert(key, value);
            }
            Ok(Value::Object(fields))
        }
    }
    serde_json::Deserializer::from_str(raw).deserialize_map(SessionFields)
}

fn migrate_purge_snapshots(app: &Path, mode: Mode) -> Result<()> {
    let path = app.join(crate::session::purge_owners::FILE_NAME);
    if !path.try_exists()? {
        return Ok(());
    }
    let root = crate::session::AnchoredDir::open(app)?;
    let file = root.bind_file(crate::session::purge_owners::FILE_NAME.as_ref())?;
    let (lock, lock_path) = file.open_sidecar()?;
    let _guard = crate::session::acquire_open_storage_flock(lock, &lock_path)?;
    let Some((mut snapshot, _)) = file.open_read_snapshot()? else {
        return Ok(());
    };
    let mut raw = Vec::new();
    snapshot.read_to_end(&mut raw)?;
    if mode == Mode::RequireRecorded && !has_frozen_handoff(&raw)? {
        return Ok(());
    }
    let UniqueJson(mut journal) = read_component(&raw, &path)?;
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
        if let Some(recorded) = record_preservation(row, mode)
            .with_context(|| format!("invalid terminal handoff in purge journal owner {index}"))?
        {
            changed += recorded as usize;
            handoffs = true;
        }
    }
    if changed > 0 {
        crate::session::backup_pinned_before_migration(
            &root,
            crate::session::purge_owners::FILE_NAME.as_ref(),
            &raw,
        )?;
        file.replace(&serde_json::to_vec(&journal)?)?;
        tracing::info!(target: "migrations.v094", path = %path.display(), changed, "Recorded terminal handoff native history decisions in purge snapshots");
    }
    if handoffs && mode == Mode::RecordLegacy {
        file.sync_parent()?;
    }
    Ok(())
}

// A projection, not Value: duplicate path components must not hide a handoff.
#[derive(Deserialize)]
struct HandoffProbe {
    terminal_handoff: Option<de::IgnoredAny>,
}

// A damaged sibling must neither block startup by itself nor hide a handoff in another owner.
fn has_frozen_handoff(bytes: &[u8]) -> serde_json::Result<bool> {
    use serde_json::value::RawValue;
    let Ok(document) = serde_json::from_slice::<&RawValue>(bytes) else {
        return Ok(false);
    };
    for list in raw_fields(document, "owners")? {
        if !list.get().starts_with('[') {
            continue;
        }
        for owner in serde_json::from_str::<Vec<&RawValue>>(list.get())? {
            for request in raw_fields(owner, "request")? {
                for instance in raw_fields(request, "instance")? {
                    if raw_fields(instance, "terminal_handoff")?
                        .iter()
                        .any(|value| value.get() != "null")
                    {
                        return Ok(true);
                    }
                }
            }
        }
    }
    Ok(false)
}

pub(super) fn check_ambiguous_rows(bytes: &[u8], path: &Path) -> Result<()> {
    read_sessions(bytes, path, "handoff")?;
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
            // Row-wise writers preserve duplicate keys verbatim. Without a handoff there is
            // no history decision to record, so healthy neighbors can still migrate.
            if serde_json::from_slice::<Vec<HandoffProbe>>(bytes)
                .is_ok_and(|rows| rows.iter().all(|row| row.terminal_handoff.is_none()))
            {
                return Ok(None);
            }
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
fn record_preservation(row: &mut Value, mode: Mode) -> Result<Option<bool>> {
    let Some(handoff) = row.get("terminal_handoff").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let mut fields = handoff
        .as_object()
        .context("expected a terminal handoff")?
        .clone();
    super::v095_retire_omp_capture_state::strip_handoff(&mut fields);
    let intent: TerminalHandoffIntent = serde_json::from_value(Value::Object(fields))
        .context("existing terminal handoff authority is malformed")?;
    intent.validate_relationships()?;
    if handoff.get("preserve_native_history").is_some() {
        return Ok(Some(false));
    }
    anyhow::ensure!(mode == Mode::RecordLegacy,
        "The terminal handoff has no saved history decision. Restore a backup from before the preview and retry the upgrade.");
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
    #[serial_test::serial]
    fn ambiguous_preview_refuses_before_any_profile_or_purge_rewrite() -> Result<()> {
        for frozen in [false, true] {
            let home = tempfile::tempdir()?;
            let _home = crate::session::test_support::isolate_app_dir_at(home.path());
            let app = crate::session::get_app_dir()?;
            let store = crate::session::Storage::new_unwatched("first")?;
            let first = store.sessions_path();
            let last = app.join("sessions.json");
            let purge = app.join(crate::session::purge_owners::FILE_NAME);
            let old = old_row()?;
            let mut good = old.clone();
            good["terminal_handoff"]["preserve_native_history"] = json!(false);
            good["omp_capture_generation"] = json!("stale");
            let frozen_row = if frozen { &old } else { &good };
            let journal = json!({"version":3, "owners":[{"request":{"instance":frozen_row}}]});
            let files = [
                (first, json!([good]).to_string()),
                (
                    last.as_path(),
                    json!([if frozen { &good } else { &old }]).to_string(),
                ),
                (purge.as_path(), journal.to_string()),
            ];
            for (file, raw) in &files {
                fs::write(file, raw)?;
            }
            super::super::set_version(94)?;
            for announced in [false, true] {
                let error = if announced {
                    crate::migrations::run_migrations_announced(None)
                } else {
                    crate::migrations::run_migrations()
                }
                .unwrap_err();
                assert!(format!("{error:#}").contains("no saved history decision"));
                assert_eq!(super::super::get_current_version(), 94);
                for (file, raw) in &files {
                    assert_eq!(fs::read(file)?, raw.as_bytes());
                    assert!(crate::session::migration_backups(file)?.is_empty());
                }
            }
        }
        Ok(())
    }

    #[test]
    #[serial_test::serial]
    fn mixed_rows_refuse_ambiguous_history_before_cleanup() -> Result<()> {
        let home = tempfile::tempdir()?;
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let store = crate::session::Storage::new_unwatched("default")?;
        let mut row = old_row()?;
        let missing = row.to_string();
        row["terminal_handoff"]["preserve_native_history"] = json!(false);
        let good = row.to_string();
        let decision = r#""preserve_native_history":false"#;
        let neighbor = serde_json::to_string(&Instance::new("plain", "/tmp/repo"))?.replacen(
            '{',
            r#"{"title":"plain","omp_capture_generation":"stale","#,
            1,
        );
        for bad in [
            missing,
            good.replace(decision, r#""preserve_native_history":null"#),
            good.replace(
                decision,
                r#""preserve_native_history":true,"preserve_native_hist\u006fry":false"#,
            ),
            good.replacen('{', r#"{"terminal_hand\u006fff":null,"#, 1),
            good.replacen('{', r#"{"id":"other","#, 1),
        ] {
            // Allowing equal display fields in this very row cannot excuse ambiguous authority.
            let bad = bad.replacen('{', r#"{"tit\u006ce":"pending","#, 1);
            let original = format!("[{neighbor},{bad}]");
            fs::write(store.sessions_path(), &original)?;
            super::super::set_version(94)?;
            assert!(crate::migrations::run_migrations().is_err());
            assert_eq!(super::super::get_current_version(), 94);
            assert_eq!(fs::read_to_string(store.sessions_path())?, original);
            assert!(crate::session::migration_backups(store.sessions_path())?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn ambiguous_preview_rejects_malformed_and_repeated_history_evidence() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut row = old_row()?;
        row["terminal_handoff"]["preserve_native_history"] = json!(false);
        let text = row.to_string();
        for decision in [
            r#""preserve_native_history":null"#,
            r#""preserve_native_history":true,"preserve_native_history":false"#,
        ] {
            let bad = text.replace(r#""preserve_native_history":false"#, decision);
            let sessions = root.path().join("sessions.json");
            fs::write(&sessions, format!("[{bad}]"))?;
            assert!(preflight(root.path()).is_err());
            fs::remove_file(sessions)?;
            let journal = root.path().join(crate::session::purge_owners::FILE_NAME);
            fs::write(
                &journal,
                format!(r#"{{"version":3,"owners":[{{"request":{{"instance":{bad}}}}}]}}"#),
            )?;
            assert!(preflight(root.path()).is_err());
            fs::remove_file(journal)?;
        }
        Ok(())
    }

    #[test]
    fn a_bad_owner_cannot_hide_a_frozen_handoff_during_preflight() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join(crate::session::purge_owners::FILE_NAME);
        let old = old_row()?;
        for bytes in [
            format!(r#"{{"\uDEAD":1,"version":3,"owners":[{{"request":{{"instance":{old}}}}}]}}"#),
            format!(r#"{{"version":3,"owners":[null,{{"request":{{"instance":{old}}}}}]}}"#),
            format!(
                r#"{{"version":3,"owners":[{{"request":{{"instance":{old}}}}}],"own\u0065rs":null}}"#
            ),
        ] {
            fs::write(&path, &bytes)?;
            assert!(preflight(root.path()).is_err());
            assert_eq!(fs::read_to_string(&path)?, bytes);
        }
        Ok(())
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
