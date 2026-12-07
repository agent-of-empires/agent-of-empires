//! Migration v076: drop the keys the web tour and setup wizard left in `state.toml`.
//! Loading already ignores them, so this only stops dead keys lingering.

use anyhow::Result;
use std::path::Path;
use tracing::{info, warn};

const RETIRED: [&str; 4] = [
    "has_seen_web_tour",
    "setup_skipped_steps",
    "setup_confirmed_steps",
    "setup_banner_dismissed",
];

pub fn run() -> Result<()> {
    run_in(&crate::session::config::state_path()?)
}

/// Edits `state.toml` as plain TOML so an unrelated invalid value cannot block the
/// upgrade; a file that is not TOML keeps its bytes.
fn run_in(path: &Path) -> Result<()> {
    let outcome = crate::session::LockedDataFile::open(path)?.update(
        |content| match content.parse::<toml::Table>() {
            Ok(table) => Ok(Some(table)),
            Err(error) => {
                warn!(target: "migrations.v076", path = %path.display(), %error, "Preserved unparseable state.toml; its retired keys are ignored");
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
            let before = table.len();
            table.retain(|key, _| !RETIRED.contains(&key));
            Ok(table.len() != before)
        },
    )?;
    if let Ok((true, _)) = outcome {
        info!(target: "migrations.v076", path = %path.display(), "dropped retired first-run keys");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;

    #[test]
    fn drops_only_the_retired_keys() {
        let kept = "has_seen_welcome = true\n\n[web_ui_state]\nkept = \"1\"\n";
        assert_rewrites(
            "state.toml",
            run_in,
            &[
                (
                    Some("has_seen_welcome = true\nhas_seen_web_tour = true\n\n[web_ui_state]\nkept = \"1\"\n"),
                    Some(kept),
                ),
                (Some("has_seen_web_tour = false\n"), Some("")),
                (
                    Some("setup_finished = true\nsetup_deferred = false\nsetup_banner_dismissed = true\nsetup_skipped_steps = [\"agents\"]\nsetup_confirmed_steps = [\"access\"]\n"),
                    Some("setup_finished = true\nsetup_deferred = false\n"),
                ),
                (Some(kept), Some(kept)),
                (Some("not = [toml"), Some("not = [toml")),
                (None, None),
            ],
        );
    }
}
