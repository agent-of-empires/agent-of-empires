//! Migration v074: move a persisted `session.default_attach_mode = "tmux"` to the new
//! `live_send` default, so `Enter` opens live mode and `Tab` attaches tmux.
//!
//! `update_config` re-serializes every key, so nearly every install carries the old
//! default explicitly and could not be told apart from a deliberate choice. Profile
//! configs are sparse, so a `tmux` there is a real choice and stays.

use super::config_file;
use super::setting_notices::register;
use crate::session::config::SettingNotice;
use anyhow::Result;
use std::path::Path;
use tracing::info;

pub fn run() -> Result<()> {
    let app_dir = crate::session::get_app_dir()?;
    run_in(&app_dir.join("config.toml"), &app_dir.join("state.toml"))
}

pub(crate) fn run_in(path: &Path, state: &Path) -> Result<()> {
    let mut registered = Ok(());
    config_file::rewrite(path, |doc| {
        let Some(session) = doc.get_mut("session").and_then(|s| s.as_table_mut()) else {
            return false;
        };
        if session.get("default_attach_mode").and_then(|v| v.as_str()) != Some("tmux") {
            return false;
        }
        let notice = SettingNotice {
            key: "session.default_attach_mode".into(),
            from: "tmux".into(),
            to: "live_send".into(),
            version: "1.28.0".into(),
        };
        registered = register(state, notice);
        if registered.is_ok() {
            session.insert("default_attach_mode".into(), "live_send".into());
            info!(target: "migrations.v074", path = %path.display(), "moved session.default_attach_mode to live_send");
        }
        registered.is_ok()
    })?;
    registered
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
            |config| run_in(config, &config.with_file_name("state.toml")),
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

    #[test]
    fn registers_a_notice_only_when_it_rewrites_tmux() {
        const NOTICE: &str = "[[setting_notices]]\nkey = \"session.default_attach_mode\"\nfrom = \"tmux\"\nto = \"live_send\"\nversion = \"1.28.0\"\n";
        let cases = [
            ("[session]\ndefault_attach_mode = \"tmux\"\n", Some(NOTICE)),
            ("[session]\ndefault_attach_mode = \"live_send\"\n", None),
            ("[session]\nyolo_mode_default = true\n", None),
            ("this is not = = toml", None),
        ];
        for (config_toml, notice) in cases {
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("config.toml");
            let state = dir.path().join("state.toml");
            std::fs::write(&config, config_toml).unwrap();
            for _ in 0..2 {
                run_in(&config, &state).unwrap();
                let got = std::fs::read_to_string(&state).ok();
                assert_eq!(
                    got.map(|s| s.parse::<toml::Table>().unwrap()),
                    notice.map(|s| s.parse::<toml::Table>().unwrap()),
                    "{config_toml:?}"
                );
            }
        }
    }

    const TMUX_CONFIG: &str = "[session]\ndefault_attach_mode = \"tmux\"\n";

    #[test]
    fn a_failed_notice_write_leaves_the_config_on_tmux() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let state = dir.path().join("state.toml");
        std::fs::write(&config, TMUX_CONFIG).unwrap();
        std::fs::create_dir(&state).unwrap();

        assert!(run_in(&config, &state).is_err());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), TMUX_CONFIG);
    }

    #[test]
    fn a_state_file_that_is_not_toml_keeps_its_bytes_while_the_config_moves_on() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let state = dir.path().join("state.toml");
        std::fs::write(&config, TMUX_CONFIG).unwrap();
        std::fs::write(&state, "not = [toml").unwrap();

        run_in(&config, &state).unwrap();

        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "[session]\ndefault_attach_mode = \"live_send\"\n"
        );
        assert_eq!(std::fs::read(&state).unwrap(), b"not = [toml");
    }
}
