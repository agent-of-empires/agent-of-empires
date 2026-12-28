//! Migration v084: remove the four settings that chose how a Session opens. Whoever had a
//! value that did something else gets a one-time notice. A v074 notice still waiting points
//! at one of them, so it becomes this one.

use super::config_file;
use super::setting_notices::{is_registered, register};
use crate::session::acquire_storage_flock;
use crate::session::config::{
    profile_config::PROFILE_CONFIG_LOCK_FILENAME, SettingNotice, CONFIG_LOCK_FILENAME,
};
use anyhow::Result;
use std::path::Path;
use tracing::info;

const KEYS: [&str; 4] = [
    "default_attach_mode",
    "new_session_mode",
    "click_action",
    "live_send_on_view_switch",
];

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

pub(crate) fn run_in(app_dir: &Path) -> Result<()> {
    let _lock = acquire_storage_flock(app_dir, CONFIG_LOCK_FILENAME)?;
    let state = app_dir.join("state.toml");
    if is_registered(&state, SettingNotice::SESSION_OPENING) {
        register(&state, notice("default_attach_mode = \"tmux\"".into()))?;
    }
    for path in config_file::all_configs(app_dir)? {
        if !path.exists() {
            continue;
        }
        let profile = path.parent().filter(|dir| *dir != app_dir);
        let _lock = profile
            .map(|dir| acquire_storage_flock(dir, PROFILE_CONFIG_LOCK_FILENAME))
            .transpose()?;
        // `rewrite` fails on a file that is not UTF-8, and these keys are not worth that.
        if std::fs::read(&path).is_ok_and(|bytes| std::str::from_utf8(&bytes).is_err()) {
            continue;
        }
        let mut registered = Ok(());
        config_file::rewrite(&path, |doc| {
            let Some(session) = doc.get_mut("session").and_then(|s| s.as_table_mut()) else {
                return false;
            };
            let changed = KEYS.iter().find_map(|key| {
                let value = session.get(*key)?;
                (!matches_fixed_behavior(key, value)).then(|| format!("{key} = {value}"))
            });
            if let Some(from) = changed {
                registered = register(&state, notice(from));
                if registered.is_err() {
                    return false;
                }
            }
            let before = session.len();
            session.retain(|key, _| !KEYS.contains(&key));
            let removed = session.len() < before;
            if removed {
                info!(target: "migrations.v084", path = %path.display(), "removed the settings for how a Session opens");
            }
            removed
        })?;
        registered?;
    }
    Ok(())
}

fn matches_fixed_behavior(key: &str, value: &toml::Value) -> bool {
    match key {
        "live_send_on_view_switch" => value.as_bool() == Some(false),
        "new_session_mode" => matches!(value.as_str(), Some("match_default" | "live_send")),
        _ => value.as_str() == Some("live_send"),
    }
}

fn notice(from: String) -> SettingNotice {
    SettingNotice {
        key: SettingNotice::SESSION_OPENING.into(),
        from,
        to: "fixed".into(),
        version: "1.31.0".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs twice, since a migration can be repeated, and returns the files and the notice.
    fn migrate(global: &str, work: &str, state: &str) -> (String, String, Option<String>) {
        let app = tempfile::tempdir().unwrap();
        let profile = app.path().join("profiles/work");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(app.path().join("config.toml"), global).unwrap();
        std::fs::write(profile.join("config.toml"), work).unwrap();
        std::fs::write(app.path().join("state.toml"), state).unwrap();
        run_in(app.path()).unwrap();
        run_in(app.path()).unwrap();
        let read = |path: &str| std::fs::read_to_string(app.path().join(path)).unwrap();
        let state: toml::Table = read("state.toml").parse().unwrap();
        let notices = state.get("setting_notices").and_then(|n| n.as_array());
        assert!(notices.is_none_or(|n| n.len() == 1), "{notices:?}");
        let notice = notices.map(|n| {
            assert_eq!(n[0]["to"].as_str(), Some("fixed"));
            n[0]["from"].as_str().unwrap().to_string()
        });
        (
            read("config.toml"),
            read("profiles/work/config.toml"),
            notice,
        )
    }

    #[test]
    fn removes_the_keys_everywhere_and_notices_only_another_value() {
        const FIXED: &str = "[session]\nclick_action = \"live_send\"\ndefault_attach_mode = \"live_send\"\nlive_send_on_view_switch = false\nnew_session_mode = \"match_default\"\nyolo_mode_default = true\n";
        const V074: &str = "[[setting_notices]]\nkey = \"session.default_attach_mode\"\nfrom = \"tmux\"\nto = \"live_send\"\nversion = \"1.28.0\"\n";
        let cases = [
            (FIXED, "", "", None),
            (FIXED, "", V074, Some("tmux")),
            (
                "[session]\nclick_action = \"select_only\"\nyolo_mode_default = true\n",
                "",
                "",
                Some("click_action = \"select_only\""),
            ),
            (
                FIXED,
                "[session]\nnew_session_mode = \"tmux\"\n",
                "",
                Some("new_session_mode = \"tmux\""),
            ),
            (
                FIXED,
                "[session]\nlive_send_on_view_switch = true\n",
                "",
                Some("live_send_on_view_switch = true"),
            ),
        ];
        for (global, work, state, from) in cases {
            let (new_global, new_work, notice) = migrate(global, work, state);
            assert_eq!(new_global, "[session]\nyolo_mode_default = true\n");
            for key in KEYS {
                assert!(!new_work.contains(key), "{new_work}");
            }
            assert_eq!(notice.as_deref(), from, "{global}{work}{state}");
        }
    }

    #[test]
    fn a_profile_without_a_config_cannot_stop_the_upgrade() {
        let app = tempfile::tempdir().unwrap();
        // A folder in the lock's place makes taking it fail.
        let lock = app.path().join("profiles/unused/.config.toml.lock");
        std::fs::create_dir_all(lock).unwrap();
        run_in(app.path()).unwrap();
    }

    #[test]
    fn keeps_a_settings_save_already_under_way() {
        for (dir, lock) in [
            ("", CONFIG_LOCK_FILENAME),
            ("profiles/work", PROFILE_CONFIG_LOCK_FILENAME),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let app = temp.path();
            let dir = app.join(dir);
            let config = dir.join("config.toml");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(&config, "[session]\nclick_action = \"live_send\"\n").unwrap();
            let save = acquire_storage_flock(&dir, lock).unwrap();
            let (contended, waiting) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let migration = scope.spawn(move || {
                    let _observer = crate::session::observe_lock_contention_for_test(contended);
                    run_in(app).unwrap();
                });
                let waits_for = waiting.recv_timeout(std::time::Duration::from_secs(10));
                assert_eq!(waits_for, Ok(dir.join(lock)));
                std::fs::write(
                    &config,
                    "[session]\nclick_action = \"live_send\"\nyolo_mode_default = true\n",
                )
                .unwrap();
                drop(save);
                migration.join().unwrap();
            });
            let saved = std::fs::read_to_string(&config).unwrap();
            assert_eq!(saved, "[session]\nyolo_mode_default = true\n", "{lock}");
        }
    }

    #[test]
    fn a_notice_that_cannot_be_registered_leaves_the_config() {
        const CONFIG: &str = "[session]\nclick_action = \"select_only\"\n";
        let app = tempfile::tempdir().unwrap();
        std::fs::write(app.path().join("config.toml"), CONFIG).unwrap();
        std::fs::create_dir(app.path().join("state.toml")).unwrap();

        assert!(run_in(app.path()).is_err());
        let kept = std::fs::read_to_string(app.path().join("config.toml")).unwrap();
        assert_eq!(kept, CONFIG);
    }
}
