use crate::session::config::SettingNotice;
use anyhow::Result;
use std::path::Path;

pub(crate) fn register(_state_path: &Path, _notice: SettingNotice) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;
    use crate::session::config::AppStateConfig;

    fn notice(key: &str, from: &str, to: &str, version: &str) -> SettingNotice {
        SettingNotice {
            key: key.into(),
            from: from.into(),
            to: to.into(),
            version: version.into(),
        }
    }

    fn attach_mode() -> SettingNotice {
        notice("session.default_attach_mode", "tmux", "live_send", "1.28.0")
    }

    const ATTACH_MODE_TOML: &str = "[[setting_notices]]\nkey = \"session.default_attach_mode\"\nfrom = \"tmux\"\nto = \"live_send\"\nversion = \"1.28.0\"\n";

    #[test]
    fn a_key_keeps_one_notice_that_tracks_the_latest_change() {
        assert_rewrites(
            "state.toml",
            |path| register(path, attach_mode()),
            &[
                (
                    Some("has_seen_welcome = true\n"),
                    Some(&format!("has_seen_welcome = true\n\n{ATTACH_MODE_TOML}")),
                ),
                (Some(ATTACH_MODE_TOML), Some(ATTACH_MODE_TOML)),
                (
                    Some("[[setting_notices]]\nkey = \"session.default_attach_mode\"\nfrom = \"classic\"\nto = \"old\"\nversion = \"1.27.0\"\n"),
                    Some("[[setting_notices]]\nkey = \"session.default_attach_mode\"\nfrom = \"classic\"\nto = \"live_send\"\nversion = \"1.28.0\"\n"),
                ),
                (
                    Some("[[setting_notices]]\nkey = \"theme.name\"\nfrom = \"a\"\nto = \"b\"\nversion = \"1.27.0\"\n"),
                    Some(&format!("[[setting_notices]]\nkey = \"theme.name\"\nfrom = \"a\"\nto = \"b\"\nversion = \"1.27.0\"\n\n{ATTACH_MODE_TOML}")),
                ),
            ],
        );
    }

    #[test]
    fn a_missing_or_blank_state_file_is_created_and_one_that_is_not_toml_is_kept() {
        assert_rewrites(
            "state.toml",
            |path| register(path, attach_mode()),
            &[
                (None, Some(ATTACH_MODE_TOML)),
                (Some(""), Some(ATTACH_MODE_TOML)),
                (Some("  \n\n"), Some(ATTACH_MODE_TOML)),
                (Some("not = [toml"), Some("not = [toml")),
            ],
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_registered_notice_loads_through_app_state() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = crate::session::test_support::isolate_app_dir_at(temp.path());
        let path = crate::session::config::state_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "has_seen_welcome = true\n").unwrap();

        register(&path, attach_mode()).unwrap();

        let state = AppStateConfig::load().unwrap();
        assert!(state.has_seen_welcome);
        assert_eq!(state.setting_notices, [attach_mode()]);
    }
}
