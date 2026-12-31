//! Migration v092: a stored turn records who it is delivered as in `owner`, replacing the
//! `origin_plugin` and `origin_session` senders the daemon used to infer that from.

use anyhow::Result;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;
use tracing::info;

use super::sessions_file;

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app_dir: &Path) -> Result<()> {
    for path in sessions_file::session_files(app_dir)? {
        record_owners(&path)?;
    }
    Ok(())
}

fn record_owners(path: &Path) -> Result<()> {
    let Some(dir) = path.parent().filter(|_| path.exists()) else {
        return Ok(());
    };
    let _flock = crate::session::acquire_storage_flock(dir, crate::session::STORAGE_LOCK_FILENAME)?;
    // `heal_rows` skips an unparsable document; so is a file that is not UTF-8.
    let Ok(content) = fs::read_to_string(path) else {
        return Ok(());
    };
    if !would_change(&content) {
        return Ok(());
    }
    crate::session::backup_before_migration(path)?;
    let healed = sessions_file::heal_rows(path, &content, record_row)?;
    if healed > 0 {
        info!(target: "migrations.v092", path = %path.display(), healed, "recorded who stored turns belong to");
    }
    Ok(())
}

/// Whether the file parses and holds a turn to rewrite, so a backup is taken only then.
fn would_change(content: &str) -> bool {
    serde_json::from_str::<Vec<Value>>(content).is_ok_and(|mut rows| {
        rows.iter_mut()
            .filter_map(Value::as_object_mut)
            .any(record_row)
    })
}

fn record_row(row: &mut Map<String, Value>) -> bool {
    let creator = row.get("created_by_plugin").and_then(Value::as_str);
    // Earlier releases delivered any pending turn of a plugin-created session as that plugin.
    let creator = creator.map(|id| json!({"kind": "plugin", "plugin_id": id}));
    let mut changed = false;
    if let Some(turn) = row
        .get_mut("pending_initial_turn")
        .and_then(Value::as_object_mut)
    {
        changed |= record_turn(turn, creator);
    }
    // A queued row was the user's unless it named a sender.
    for queued in row
        .get_mut("queued_prompts")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut)
    {
        changed |= record_turn(queued, None);
    }
    changed
}

fn record_turn(turn: &mut Map<String, Value>, creator: Option<Value>) -> bool {
    if turn.contains_key("owner") {
        return false;
    }
    let message = turn.remove("origin_plugin");
    let session = turn.remove("origin_session");
    let sender = |value: &Option<Value>| value.as_ref().and_then(Value::as_str).map(str::to_owned);
    let owner = sender(&message)
        .map(|id| json!({"kind": "plugin_message", "plugin_id": id}))
        .or(creator)
        .or_else(|| sender(&session).map(|id| json!({"kind": "session", "session_id": id})));
    let changed = owner.is_some() || message.is_some() || session.is_some();
    if let Some(owner) = owner {
        turn.insert("owner".into(), owner);
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;

    #[test]
    fn stored_turns_keep_who_they_were_delivered_as() {
        assert_rewrites(
            "sessions.json",
            record_owners,
            &[
                (
                    Some(
                        r#"[
                {"id":"a","created_by_plugin":"cron","pending_initial_turn":{"text":"go"},
                 "queued_prompts":[{"id":"q","origin":"plugin"},{"id":"m","origin_plugin":"bot"}]},
                {"id":"b","pending_initial_turn":{"text":"hi","origin_session":"peer"},
                 "queued_prompts":[{"id":"s","origin_session":"peer"}]}
            ]"#,
                    ),
                    Some(
                        r#"[
                {"id":"a","created_by_plugin":"cron",
                 "pending_initial_turn":{"text":"go","owner":{"kind":"plugin","plugin_id":"cron"}},
                 "queued_prompts":[{"id":"q","origin":"plugin"},
                   {"id":"m","owner":{"kind":"plugin_message","plugin_id":"bot"}}]},
                {"id":"b",
                 "pending_initial_turn":{"text":"hi","owner":{"kind":"session","session_id":"peer"}},
                 "queued_prompts":[{"id":"s","owner":{"kind":"session","session_id":"peer"}}]}
            ]"#,
                    ),
                ),
                (Some("not json"), Some("not json")),
                (None, None),
            ],
        );
    }
}
