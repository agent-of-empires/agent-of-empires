//! Migration v093: rename `view` to `runtime` on session instances in `sessions.json`.
//! Older rows persisted `"view"` (or omitted it for terminal/default); this migration
//! renames the JSON key to `"runtime"` while preserving the value (`"structured"` or absent/default).

use super::sessions_file;
use anyhow::Result;
use std::fs;
use std::path::Path;
use tracing::{info, warn};

pub fn run() -> Result<()> {
    for path in sessions_file::session_files(&crate::session::get_app_dir()?)? {
        rename_instance_view_to_runtime(&path)?;
    }
    Ok(())
}

fn rename_instance_view_to_runtime(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let _flock = crate::session::acquire_storage_flock(
        path.parent().expect("session file has a parent"),
        crate::session::STORAGE_LOCK_FILENAME,
    )?;
    let Ok(content) = String::from_utf8(fs::read(path)?) else {
        warn!(target: "migrations.v093", path = %path.display(), "Preserved unreadable session component; its view key is ignored once repaired");
        return Ok(());
    };
    let changed = sessions_file::heal_rows(path, &content, |row| {
        if let Some(val) = row.remove("view") {
            row.insert("runtime".to_string(), val);
            true
        } else {
            false
        }
    })?;
    if changed > 0 {
        info!(target: "migrations.v093", changed, path = %path.display(), "renamed instance view to runtime");
    }
    Ok(())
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
}
