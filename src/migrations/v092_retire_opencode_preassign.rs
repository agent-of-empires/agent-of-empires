//! Migration v092: remove `session.opencode_preassign_session_id`. OpenCode now
//! captures its conversation id from the plugin's extension sidecar. A value that
//! turned the old preassignment on gets a one-time notice.

use super::config_file;
use super::setting_notices::{is_registered, register};
use crate::session::acquire_storage_flock;
use crate::session::config::{
    profile_config::PROFILE_CONFIG_LOCK_FILENAME, SettingNotice, CONFIG_LOCK_FILENAME,
};
use anyhow::Result;
use std::path::Path;
use tracing::info;

const KEY: &str = "opencode_preassign_session_id";

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

pub(crate) fn run_in(app_dir: &Path) -> Result<()> {
    let _lock = acquire_storage_flock(app_dir, CONFIG_LOCK_FILENAME)?;
    let state = app_dir.join("state.toml");
    for path in config_file::all_configs(app_dir)? {
        if !path.exists() {
            continue;
        }
        let profile = path.parent().filter(|dir| *dir != app_dir);
        let _lock = profile
            .map(|dir| acquire_storage_flock(dir, PROFILE_CONFIG_LOCK_FILENAME))
            .transpose()?;
        if std::fs::read(&path).is_ok_and(|bytes| std::str::from_utf8(&bytes).is_err()) {
            continue;
        }
        let mut registered = Ok(());
        let mut notice_missing = false;
        config_file::rewrite(&path, |doc| {
            let Some(session) = doc.get_mut("session").and_then(|s| s.as_table_mut()) else {
                return false;
            };
            if session.get(KEY).and_then(toml::Value::as_bool) == Some(true) {
                registered = register(
                    &state,
                    SettingNotice {
                        key: SettingNotice::OPENCODE_PREASSIGN.into(),
                        from: "true".into(),
                        to: "plugin".into(),
                        version: "1.31.0".into(),
                    },
                );
                if registered.is_err() {
                    return false;
                }
                if !is_registered(&state, SettingNotice::OPENCODE_PREASSIGN) {
                    notice_missing = true;
                    return false;
                }
            }
            let removed = session.remove(KEY).is_some();
            if removed {
                info!(target: "migrations.v092", path = %path.display(), "removed OpenCode preassignment setting");
            }
            removed
        })?;
        registered?;
        anyhow::ensure!(
            !notice_missing,
            "could not record the OpenCode preassign notice in {}; {} was left in {}",
            state.display(),
            KEY,
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_the_key_and_notices_only_when_it_was_on() {
        let app = tempfile::tempdir().unwrap();
        let profile = app.path().join("profiles/work");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(
            app.path().join("config.toml"),
            "[session]\nopencode_preassign_session_id = true\nyolo_mode_default = true\n",
        )
        .unwrap();
        std::fs::write(
            profile.join("config.toml"),
            "[session]\nopencode_preassign_session_id = false\n",
        )
        .unwrap();
        run_in(app.path()).unwrap();
        run_in(app.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(app.path().join("config.toml")).unwrap(),
            "[session]\nyolo_mode_default = true\n"
        );
        assert_eq!(
            std::fs::read_to_string(profile.join("config.toml")).unwrap(),
            "[session]\n"
        );
        let state: toml::Table = std::fs::read_to_string(app.path().join("state.toml"))
            .unwrap()
            .parse()
            .unwrap();
        let notices = state
            .get("setting_notices")
            .and_then(toml::Value::as_array)
            .unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(
            notices[0].get("key").and_then(toml::Value::as_str),
            Some(SettingNotice::OPENCODE_PREASSIGN)
        );
    }

    #[test]
    fn leaves_the_enabled_setting_when_the_notice_cannot_be_recorded() {
        let app = tempfile::tempdir().unwrap();
        let config = app.path().join("config.toml");
        let state = app.path().join("state.toml");
        let enabled = "[session]\nopencode_preassign_session_id = true\n";
        std::fs::write(&config, enabled).unwrap();
        std::fs::write(&state, "not = [toml").unwrap();
        let error = run_in(app.path()).unwrap_err().to_string();
        assert!(error.contains("could not record the OpenCode preassign notice"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), enabled);
        assert_eq!(std::fs::read_to_string(&state).unwrap(), "not = [toml");
    }
}
