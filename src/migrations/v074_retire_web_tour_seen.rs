//! Migration v074: drop `has_seen_web_tour` from `state.toml` now the web tour
//! is gone. Loading already ignores it, so this only stops a dead key lingering.

use anyhow::Result;
use std::path::Path;
use tracing::{info, warn};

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
                warn!(target: "migrations.v074", path = %path.display(), %error, "Preserved unparseable state.toml; its web tour flag is ignored");
                Ok(None)
            }
        },
        |state: &Option<toml::Table>| match state {
            Some(table) => Ok(toml::to_string_pretty(table)?),
            None => Ok(String::new()),
        },
        |state| -> std::result::Result<bool, std::convert::Infallible> {
            Ok(state
                .as_mut()
                .is_some_and(|table| table.remove("has_seen_web_tour").is_some()))
        },
    )?;
    if let Ok((true, _)) = outcome {
        info!(target: "migrations.v074", path = %path.display(), "dropped has_seen_web_tour");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;

    #[test]
    fn drops_only_the_web_tour_flag() {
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
                (Some(kept), Some(kept)),
                (Some("not = [toml"), Some("not = [toml")),
                (None, None),
            ],
        );
    }
}
