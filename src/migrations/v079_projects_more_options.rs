//! Migration v079: move the Projects add form's fold from `projects_more_options_open` to
//! `projects_more_options` in `state.toml`, so a saved open fold stays open.

use anyhow::Result;
use std::path::Path;
use tracing::{info, warn};

const OLD: &str = "projects_more_options_open";
const NEW: &str = "projects_more_options";

pub fn run() -> Result<()> {
    run_in(&crate::session::config::state_path()?)
}

/// Edits `state.toml` as plain TOML so an unrelated invalid value cannot block the
/// upgrade; a file that is not TOML keeps its bytes. A value already under the new key wins.
fn run_in(path: &Path) -> Result<()> {
    let outcome = crate::session::LockedDataFile::open(path)?.update(
        |content| match content.parse::<toml::Table>() {
            Ok(table) => Ok(Some(table)),
            Err(error) => {
                warn!(target: "migrations.v079", path = %path.display(), %error, "Preserved unparseable state.toml; its Projects fold key stays as it is");
                Ok(None)
            }
        },
        |state: &Option<toml::Table>| match state {
            Some(table) => Ok(toml::to_string_pretty(table)?),
            None => Ok(String::new()),
        },
        |state| -> std::result::Result<bool, std::convert::Infallible> {
            let Some(table) = state.as_mut() else {
                return Ok(false);
            };
            let Some(old) = table.remove(OLD) else {
                return Ok(false);
            };
            if let (false, Some(open)) = (table.contains_key(NEW), old.as_bool()) {
                table.insert(NEW.to_string(), toml::Value::Boolean(open));
            }
            Ok(true)
        },
    )?;
    if let Ok((true, _)) = outcome {
        info!(target: "migrations.v079", path = %path.display(), "moved the Projects add form's fold to projects_more_options");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;

    #[test]
    fn moves_the_old_fold_key_and_keeps_a_newer_one() {
        assert_rewrites(
            "state.toml",
            run_in,
            &[
                (
                    Some("has_seen_welcome = true\nprojects_more_options_open = true\n"),
                    Some("has_seen_welcome = true\nprojects_more_options = true\n"),
                ),
                (
                    Some("projects_more_options_open = false\n"),
                    Some("projects_more_options = false\n"),
                ),
                (
                    Some("projects_more_options = false\nprojects_more_options_open = true\n"),
                    Some("projects_more_options = false\n"),
                ),
                (Some("projects_more_options_open = \"yes\"\n"), Some("")),
                (
                    Some("projects_more_options = true\n"),
                    Some("projects_more_options = true\n"),
                ),
                (Some("not = [toml"), Some("not = [toml")),
                (None, None),
            ],
        );
    }
}
