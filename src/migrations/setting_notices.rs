use crate::session::config::SettingNotice;
use anyhow::Result;
use std::path::Path;
use tracing::{info, warn};

const KEY: &str = "setting_notices";

enum StateDoc {
    Table(toml::Table),
    NotToml,
}

impl Default for StateDoc {
    fn default() -> Self {
        Self::Table(toml::Table::new())
    }
}

/// Edits `state.toml` as plain TOML so an unrelated invalid value cannot block the
/// upgrade; a file that is not TOML keeps its bytes. A notice for a key already
/// registered keeps its `from` and takes the new `to` and `version`.
pub(crate) fn register(state_path: &Path, notice: SettingNotice) -> Result<()> {
    let outcome = crate::session::LockedDataFile::open(state_path)?.update(
        |content| match content.parse::<toml::Table>() {
            Ok(table) => Ok(StateDoc::Table(table)),
            Err(error) => {
                warn!(target: "migrations.setting_notices", path = %state_path.display(), %error, "Preserved unparseable state.toml; its setting notices stay as they are");
                Ok(StateDoc::NotToml)
            }
        },
        |doc: &StateDoc| match doc {
            StateDoc::Table(table) => Ok(toml::to_string_pretty(table)?),
            StateDoc::NotToml => Ok(String::new()),
        },
        |doc| -> std::result::Result<bool, std::convert::Infallible> {
            Ok(match doc {
                StateDoc::Table(table) => upsert(table, &notice),
                StateDoc::NotToml => false,
            })
        },
    )?;
    if let Ok((true, _)) = outcome {
        info!(target: "migrations.setting_notices", path = %state_path.display(), key = %notice.key, "registered a setting notice");
    }
    Ok(())
}

/// Whether a notice for `key` still waits. An unreadable state file has none.
pub(crate) fn is_registered(state_path: &Path, key: &str) -> bool {
    std::fs::read_to_string(state_path)
        .ok()
        .and_then(|content| content.parse::<toml::Table>().ok())
        .and_then(|table| {
            let entries = table.get(KEY)?.as_array()?;
            Some(
                entries
                    .iter()
                    .any(|entry| entry.get("key").and_then(|found| found.as_str()) == Some(key)),
            )
        })
        .unwrap_or(false)
}

fn upsert(table: &mut toml::Table, notice: &SettingNotice) -> bool {
    let entries = table
        .entry(KEY)
        .or_insert_with(|| toml::Value::Array(Vec::new()));
    let Some(entries) = entries.as_array_mut() else {
        return false;
    };
    let existing = entries
        .iter_mut()
        .filter_map(|entry| entry.as_table_mut())
        .find(|entry| entry.get("key").and_then(|key| key.as_str()) == Some(&notice.key));
    match existing {
        Some(entry) => {
            let unchanged = entry.get("to").and_then(|to| to.as_str()) == Some(&notice.to)
                && entry.get("version").and_then(|v| v.as_str()) == Some(&notice.version);
            entry.insert("to".into(), notice.to.clone().into());
            entry.insert("version".into(), notice.version.clone().into());
            !unchanged
        }
        None => {
            entries.push(toml::Value::Table(toml::Table::from_iter([
                ("key".to_string(), notice.key.clone().into()),
                ("from".to_string(), notice.from.clone().into()),
                ("to".to_string(), notice.to.clone().into()),
                ("version".to_string(), notice.version.clone().into()),
            ])));
            true
        }
    }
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
