//! Migration v072: every existing session is marked as having had its default instructions
//! decision, so only sessions created afterward can receive `session.default_instructions`.
//! Without it a session whose early prompts were pruned would look new.

use super::sessions_file::{self, SessionList};
use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use tracing::info;

const FLAG: &str = "default_instructions_sent";

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app_dir: &Path) -> Result<()> {
    for path in sessions_file::session_files(app_dir)? {
        let SessionList::Rows { content, rows, .. } = sessions_file::read_rows(&path, "v072")
        else {
            continue;
        };
        // A damaged list keeps its bytes for repair.
        if rows.iter().any(|row| !row.is_object()) {
            continue;
        }
        let marked = sessions_file::heal_rows(&path, &content, |row| {
            if row.get(FLAG) == Some(&Value::Bool(true)) {
                return false;
            }
            row.insert(FLAG.into(), Value::Bool(true));
            true
        })?;
        info!(target: "migrations.v072", path = %path.display(), marked, "marked default instructions as sent");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn marks_every_row_in_every_profile_and_is_idempotent() {
        let app = tempfile::tempdir().unwrap();
        let top = app.path().join("sessions.json");
        let work = app.path().join("profiles/work/sessions.json");
        std::fs::create_dir_all(work.parent().unwrap()).unwrap();
        std::fs::write(
            &top,
            r#"[{"id":"a"},{"id":"b","default_instructions_sent":true}]"#,
        )
        .unwrap();
        std::fs::write(&work, r#"[{"id":"c","default_instructions_sent":false}]"#).unwrap();

        run_in(app.path()).unwrap();
        let read = |p: &Path| -> Value {
            serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
        };
        assert_eq!(
            read(&top),
            json!([
                {"id": "a", "default_instructions_sent": true},
                {"id": "b", "default_instructions_sent": true}
            ])
        );
        assert_eq!(
            read(&work),
            json!([{"id": "c", "default_instructions_sent": true}])
        );

        let before = std::fs::read(&top).unwrap();
        run_in(app.path()).unwrap();
        assert_eq!(std::fs::read(&top).unwrap(), before);
    }
}
