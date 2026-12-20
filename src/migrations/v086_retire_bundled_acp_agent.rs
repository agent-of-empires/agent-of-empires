//! Migration v086: repoint persisted `acp.default_agent` and
//! `session.default_tool` values of `"aoe-agent"` to the Pi default after the
//! bundled `aoe-agent` adapter was retired. Profile configs are included, since
//! a profile value overrides the global one.

use super::config_file;
use super::setting_notices::register;
use crate::session::acquire_storage_flock;
use crate::session::config::{
    profile_config::PROFILE_CONFIG_LOCK_FILENAME, SettingNotice, CONFIG_LOCK_FILENAME,
};
use anyhow::Result;
use std::path::Path;
use tracing::info;

const RETIRED: &str = "aoe-agent";
const REPLACEMENT: &str = "pi";
const VERSION: &str = "1.31.0";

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
        // `rewrite` fails on a file that is not UTF-8, and a repoint is not
        // worth blocking boot over.
        if std::fs::read(&path).is_ok_and(|bytes| std::str::from_utf8(&bytes).is_err()) {
            continue;
        }
        let profile = path.parent().filter(|dir| *dir != app_dir);
        let _lock = profile
            .map(|dir| acquire_storage_flock(dir, PROFILE_CONFIG_LOCK_FILENAME))
            .transpose()?;
        let mut registered = Ok(());
        config_file::rewrite(&path, |doc| {
            let custom = |section: &str, field: &str| {
                doc.get(section)
                    .and_then(|s| s.get(field))
                    .and_then(|t| t.get(RETIRED))
                    .and_then(|v| v.as_str())
                    .is_some_and(|command| !command.trim().is_empty())
            };
            let preserved = [
                ("acp", "default_agent", custom("session", "agent_acp_cmd")),
                (
                    "session",
                    "default_tool",
                    custom("session", "custom_agents"),
                ),
            ];
            let mut rewrote = false;
            for (section, key, keep) in preserved {
                if keep {
                    continue;
                }
                let Some(table) = doc.get_mut(section).and_then(|s| s.as_table_mut()) else {
                    continue;
                };
                let Some(value) = table.get(key).and_then(|v| v.as_str()) else {
                    continue;
                };
                if value.trim() != RETIRED {
                    continue;
                }
                let notice = SettingNotice {
                    key: format!("{section}.{key}"),
                    from: RETIRED.into(),
                    to: REPLACEMENT.into(),
                    version: VERSION.into(),
                };
                registered = register(&state, notice);
                if registered.is_err() {
                    return false;
                }
                table.insert(key.into(), REPLACEMENT.into());
                info!(
                    target: "migrations.v086",
                    path = %path.display(),
                    field = %format!("{section}.{key}"),
                    "repointed the retired aoe-agent to {REPLACEMENT}"
                );
                rewrote = true;
            }
            rewrote
        })?;
        registered?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_global_and_profile_values_and_registers_notices() {
        let app = tempfile::tempdir().unwrap();
        let profile = app.path().join("profiles/work");
        std::fs::create_dir_all(&profile).unwrap();
        let global = app.path().join("config.toml");
        let work = profile.join("config.toml");
        std::fs::write(
            &global,
            "[acp]\ndefault_agent = \" aoe-agent \"\nmax_concurrent_workers = 5\n\
             [session]\ndefault_tool = \"aoe-agent\"\n",
        )
        .unwrap();
        std::fs::write(&work, "[acp]\ndefault_agent = \"aoe-agent\"\n").unwrap();

        for _ in 0..2 {
            run_in(app.path()).unwrap();
            let global_doc: toml::Table =
                std::fs::read_to_string(&global).unwrap().parse().unwrap();
            assert_eq!(global_doc["acp"]["default_agent"].as_str(), Some("pi"));
            assert_eq!(
                global_doc["acp"]["max_concurrent_workers"].as_integer(),
                Some(5)
            );
            assert_eq!(global_doc["session"]["default_tool"].as_str(), Some("pi"));
            let work_doc: toml::Table = std::fs::read_to_string(&work).unwrap().parse().unwrap();
            assert_eq!(work_doc["acp"]["default_agent"].as_str(), Some("pi"));
            let state: toml::Table = std::fs::read_to_string(app.path().join("state.toml"))
                .unwrap()
                .parse()
                .unwrap();
            let notices = state["setting_notices"].as_array().unwrap();
            assert_eq!(notices.len(), 2);
        }
    }

    #[test]
    fn leaves_other_values_and_invalid_configs_alone() {
        let app = tempfile::tempdir().unwrap();
        let global = app.path().join("config.toml");
        let original = "[acp]\ndefault_agent = \"codex\"\n[session]\ndefault_tool = \"claude\"\n";
        std::fs::write(&global, original).unwrap();
        run_in(app.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&global).unwrap(), original);
        assert!(!app.path().join("state.toml").exists());

        std::fs::write(&global, "this is not = = toml").unwrap();
        run_in(app.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&global).unwrap(),
            "this is not = = toml"
        );
    }

    #[test]
    fn keeps_a_configured_custom_agent_named_aoe_agent() {
        let app = tempfile::tempdir().unwrap();
        let global = app.path().join("config.toml");
        std::fs::write(
            &global,
            "[acp]\ndefault_agent = \"aoe-agent\"\n[session]\n\
             default_tool = \"aoe-agent\"\n\
             [session.custom_agents]\naoe-agent = \"true\"\n\
             [session.agent_acp_cmd]\naoe-agent = \"my-acp --stdio\"\n",
        )
        .unwrap();
        run_in(app.path()).unwrap();
        let doc: toml::Table = std::fs::read_to_string(&global).unwrap().parse().unwrap();
        assert_eq!(doc["acp"]["default_agent"].as_str(), Some("aoe-agent"));
        assert_eq!(doc["session"]["default_tool"].as_str(), Some("aoe-agent"));
    }
}
