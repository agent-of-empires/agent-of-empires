//! Migration v073: move a persisted `session.default_attach_mode = "tmux"` to the new
//! `live_send` default, so `Enter` opens live mode and `Tab` attaches tmux.
//!
//! `update_config` re-serializes every key, so nearly every install carries the old
//! default explicitly and could not be told apart from a deliberate choice. Profile
//! configs are sparse, so a `tmux` there is a real choice and stays.

use super::config_file;
use anyhow::Result;
use std::path::Path;
use tracing::info;

pub fn run() -> Result<()> {
    let app_dir = crate::session::get_app_dir()?;
    run_in(&app_dir.join("config.toml"))
}

pub(crate) fn run_in(path: &Path) -> Result<()> {
    config_file::rewrite(path, |doc| {
        let Some(session) = doc.get_mut("session").and_then(|s| s.as_table_mut()) else {
            return false;
        };
        if session.get("default_attach_mode").and_then(|v| v.as_str()) != Some("tmux") {
            return false;
        }
        session.insert("default_attach_mode".into(), "live_send".into());
        info!(
            "v073: moved session.default_attach_mode to live_send in {}",
            path.display()
        );
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;

    #[test]
    fn rewrites_only_a_saved_tmux_default() {
        let unchanged = |toml: &'static str| (Some(toml), Some(toml));
        assert_rewrites(
            "config.toml",
            run_in,
            &[
                (
                    Some("[session]\ndefault_attach_mode = \"tmux\"\nyolo_mode_default = false\n"),
                    Some("[session]\ndefault_attach_mode = \"live_send\"\nyolo_mode_default = false\n"),
                ),
                unchanged("[session]\ndefault_attach_mode = \"live_send\"\n"),
                unchanged("[session]\nyolo_mode_default = true\n"),
                unchanged("[theme]\nname = \"empire\"\n"),
                unchanged("this is not = = toml"),
                (None, None),
            ],
        );
    }
}
