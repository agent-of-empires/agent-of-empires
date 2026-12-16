//! Migration v081: a Cursor command saved as `agent`, the binary Cursor ran as before it became
//! `cursor-agent`, moves to the new name.
//!
//! Before the rename that command was Cursor's own launch, so it carried prompt attestation and
//! managed recovery; after it, a wrapper that gets neither. Every Cursor install aoe detects
//! provides `cursor-agent`, and an `agent` that is not Cursor's never ran Cursor. This covers a session
//! row's `command` and a config's `[session.agent_command_override]` entry. A command that runs `agent`
//! with arguments keeps them and runs `cursor-agent`, as a restart refuses one it can't tell is Cursor's.
//! The bare name returns a row to the default; a config entry names `cursor-agent` instead, as removing it
//! would hand Cursor to the global override or `custom_agents` entry it hides.

use super::config_file;
use super::sessions_file::{self, SessionList};
use super::setting_notices::register;
use crate::session::config::SettingNotice;
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::Path;
use tracing::info;

const TOOL: &str = "cursor";
const RETIRED: &str = "agent";
const BINARY: &str = "cursor-agent";

/// What a saved command that runs `agent`, in any quoting, becomes: the default (empty) for the bare name,
/// else the same command on Cursor's binary, after any literal `NAME=value` before it. None for any other
/// command.
fn renamed(command: &str) -> Option<String> {
    let mut at = 0;
    loop {
        let rest = command[at..].trim_start();
        let start = command.len() - rest.len();
        let word = literal_word(rest)?;
        let end = start + word.len();
        if shell_words::split(word).is_ok_and(|words| words == [RETIRED]) {
            return Some(if command.trim() == word {
                String::new()
            } else {
                format!("{}{BINARY}{}", &command[..start], &command[end..])
            });
        }
        let (name, _) = word.split_once('=')?;
        let assigns = !name.starts_with(|c: char| c.is_ascii_digit())
            && !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !assigns {
            return None;
        }
        at = end;
    }
}

/// The first shell word of `text`, with its quotes and escapes. None when there is none, a quote or
/// escape stays open, or the shell would act on a character in it.
fn literal_word(text: &str) -> Option<&str> {
    let mut quote = None;
    let mut escaped = false;
    let mut end = text.len();
    for (at, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, ch) {
            (Some(open), _) if ch == open => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => escaped = true,
            (_, '$' | '`') => return None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(ch),
            (None, _) if ch.is_ascii_whitespace() => {
                end = at;
                break;
            }
            (None, _) if "|&;<>()#*?[]{}~!".contains(ch) => return None,
            (None, _) => {}
        }
    }
    (quote.is_none() && !escaped && end > 0).then_some(&text[..end])
}

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app_dir: &Path) -> Result<()> {
    for path in sessions_file::session_files(app_dir)? {
        let SessionList::Rows(content, rows) = sessions_file::read_rows(&path, "v081") else {
            continue;
        };
        if !rows
            .iter()
            .any(|row| row_command(row.get("tool"), row.get("command")).is_some())
        {
            continue;
        }
        crate::session::backup_before_migration(&path)
            .with_context(|| format!("Failed to back up {}", path.display()))?;
        let changed = sessions_file::heal_rows(&path, &content, |row| {
            let Some(command) = row_command(row.get("tool"), row.get("command")) else {
                return false;
            };
            row.insert("command".into(), Value::String(command));
            true
        })?;
        info!(target: "migrations.v081", path = %path.display(), changed, "moved Cursor commands saved as agent to cursor-agent");
    }
    for path in config_file::all_configs(app_dir)? {
        move_override(&path, &app_dir.join("state.toml"))?;
    }
    Ok(())
}

fn row_command(tool: Option<&Value>, command: Option<&Value>) -> Option<String> {
    tool.and_then(Value::as_str).filter(|tool| *tool == TOOL)?;
    renamed(command.and_then(Value::as_str)?)
}

fn move_override(path: &Path, state: &Path) -> Result<()> {
    let mut registered = Ok(());
    config_file::rewrite(path, |doc| {
        let Some(overrides) = doc
            .get_mut("session")
            .and_then(toml::Value::as_table_mut)
            .and_then(|session| session.get_mut("agent_command_override"))
            .and_then(toml::Value::as_table_mut)
        else {
            return false;
        };
        let Some(mut command) = overrides
            .get(TOOL)
            .and_then(toml::Value::as_str)
            .and_then(renamed)
        else {
            return false;
        };
        if command.is_empty() {
            command = BINARY.into();
        }
        // Only the binary: the rest of the command can hold a secret.
        let notice = SettingNotice {
            key: "session.agent_command_override".into(),
            from: RETIRED.into(),
            to: BINARY.into(),
            version: "1.29.0".into(),
        };
        registered = register(state, notice).inspect(|()| {
            overrides.insert(TOOL.into(), toml::Value::String(command));
            info!(target: "migrations.v081", path = %path.display(), "moved the Cursor command override from agent");
        });
        registered.is_ok()
    })?;
    registered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;
    use serde_json::json;

    #[test]
    fn renames_only_a_saved_command_that_runs_agent() {
        for (command, want) in [
            ("agent", Some("")),
            (" agent ", Some("")),
            ("\"agent\"", Some("")),
            ("agent --model x", Some("cursor-agent --model x")),
            ("'agent' --model x", Some("cursor-agent --model x")),
            (
                "\"agent\" --model 'a b'",
                Some("cursor-agent --model 'a b'"),
            ),
            ("\\agent --force", Some("cursor-agent --force")),
            (
                "KEY='a b' \"agent\" --model x",
                Some("KEY='a b' cursor-agent --model x"),
            ),
            ("'agent --model x'", None),
            ("\"\\agent\" --model x", None),
            ("'agent", None),
            ("'KEY=a' agent", None),
            ("env agent --model x", None),
            ("~/.local/bin/agent --model x", None),
            (
                "  agent  --model 'a b'",
                Some("  cursor-agent  --model 'a b'"),
            ),
            (
                "CURSOR_CONFIG_DIR=/tmp/c agent --force",
                Some("CURSOR_CONFIG_DIR=/tmp/c cursor-agent --force"),
            ),
            ("", None),
            ("cursor-agent --model x", None),
            ("agent-wrapper --model x", None),
            ("/opt/agent --model x", None),
            ("my-wrapper agent", None),
            (
                "KEY='a b' agent --model x",
                Some("KEY='a b' cursor-agent --model x"),
            ),
            (
                "A=\"it's one\" B=x'y z' agent",
                Some("A=\"it's one\" B=x'y z' cursor-agent"),
            ),
            ("KEY='a agent' my-wrapper", None),
            ("KEY='a agent", None),
            ("KEY=\"$HOME\" agent", None),
            (
                "TOKEN=a\\ b agent --model x",
                Some("TOKEN=a\\ b cursor-agent --model x"),
            ),
            (
                "A=\"a\\\"b c\" B='$x\\' C=\\$é agent",
                Some("A=\"a\\\"b c\" B='$x\\' C=\\$é cursor-agent"),
            ),
            ("KEY=a\\ agent", None),
            ("KEY=a\\", None),
            ("KEY=~/x agent", None),
            ("KEY=a;b agent", None),
            ("KEY=`id` agent", None),
            ("helper-mode=x agent --model x", None),
            ("1KEY=x agent", None),
            ("=x agent", None),
        ] {
            assert_eq!(renamed(command).as_deref(), want, "{command:?}");
        }
    }

    #[test]
    fn moves_only_a_cursor_rows_command_off_agent() {
        let app = tempfile::tempdir().unwrap();
        let sessions = app.path().join("sessions.json");
        std::fs::write(
            &sessions,
            json!([
                {"id": "a", "tool": "cursor", "command": "agent"},
                {"id": "b", "tool": "cursor", "command": "agent --model x"},
                {"id": "c", "tool": "grok", "command": "agent"},
                {"id": "d", "tool": "cursor", "command": ""},
            ])
            .to_string(),
        )
        .unwrap();

        run_in(app.path()).unwrap();
        let read = || -> Value {
            serde_json::from_str(&std::fs::read_to_string(&sessions).unwrap()).unwrap()
        };
        assert_eq!(
            read(),
            json!([
                {"id": "a", "tool": "cursor", "command": ""},
                {"id": "b", "tool": "cursor", "command": "cursor-agent --model x"},
                {"id": "c", "tool": "grok", "command": "agent"},
                {"id": "d", "tool": "cursor", "command": ""},
            ])
        );
        let before = std::fs::read(&sessions).unwrap();
        run_in(app.path()).unwrap();
        assert_eq!(std::fs::read(&sessions).unwrap(), before);
    }

    #[test]
    fn moves_only_a_cursor_override_off_agent() {
        assert_rewrites(
            "config.toml",
            |config| move_override(config, &config.with_file_name("state.toml")),
            &[
                (
                    Some("[session.agent_command_override]\ncursor = \"agent\"\nclaude = \"claude-dev\"\n"),
                    Some("[session.agent_command_override]\ncursor = \"cursor-agent\"\nclaude = \"claude-dev\"\n"),
                ),
                (
                    Some("[session.agent_command_override]\ncursor = \"agent --x\"\n"),
                    Some("[session.agent_command_override]\ncursor = \"cursor-agent --x\"\n"),
                ),
                (Some("[session]\n"), Some("[session]\n")),
                (None, None),
            ],
        );
    }

    /// A profile that chose Cursor's own binary must not fall through to the command it overrode.
    #[test]
    fn a_profile_override_still_hides_the_global_command() {
        let app = tempfile::tempdir().unwrap();
        let global = app.path().join("config.toml");
        let profile = app.path().join("profiles/work/config.toml");
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(
            &global,
            "[session.agent_command_override]\ncursor = \"company-cursor\"\n",
        )
        .unwrap();
        std::fs::write(
            &profile,
            "[session.agent_command_override]\ncursor = \"agent\"\n",
        )
        .unwrap();

        run_in(app.path()).unwrap();
        let read = |path: &Path| -> Value {
            let doc: toml::Table = std::fs::read_to_string(path).unwrap().parse().unwrap();
            serde_json::to_value(doc).unwrap()
        };
        let mut merged: crate::session::Config = serde_json::from_value(read(&global)).unwrap();
        assert_eq!(merged.session.resolve_tool_command(TOOL), "company-cursor");
        merged =
            crate::session::config::profile_config::merge_configs_generic(&merged, &read(&profile));
        assert_eq!(merged.session.resolve_tool_command(TOOL), BINARY);
    }

    #[test]
    fn leaves_one_notice_only_when_an_override_moves() {
        const MOVED: &str = "[session.agent_command_override]\ncursor = \"TOKEN=x agent --y\"\n";
        const KEPT: &str = "[session.agent_command_override]\ncursor = \"company-cursor\"\n";
        const NOTICE: &str = "[[setting_notices]]\nkey = \"session.agent_command_override\"\nfrom = \"agent\"\nto = \"cursor-agent\"\nversion = \"1.29.0\"\n";
        for (global, profile, want) in [
            (MOVED, KEPT, Some(NOTICE)),
            (KEPT, MOVED, Some(NOTICE)),
            (MOVED, MOVED, Some(NOTICE)),
            (KEPT, KEPT, None),
        ] {
            let app = tempfile::tempdir().unwrap();
            let work = app.path().join("profiles/work");
            std::fs::create_dir_all(&work).unwrap();
            std::fs::write(app.path().join("config.toml"), global).unwrap();
            std::fs::write(work.join("config.toml"), profile).unwrap();
            let row = json!([{"id": "a", "tool": "cursor", "command": "agent"}]);
            std::fs::write(work.join("sessions.json"), row.to_string()).unwrap();
            for _ in 0..2 {
                run_in(app.path()).unwrap();
                let got = std::fs::read_to_string(app.path().join("state.toml")).ok();
                assert_eq!(
                    got.map(|s| s.parse::<toml::Table>().unwrap()),
                    want.map(|s| s.parse::<toml::Table>().unwrap()),
                    "{global:?} {profile:?}"
                );
            }
        }
    }

    #[test]
    fn a_notice_that_cannot_be_registered_leaves_the_override() {
        const CONFIG: &str = "[session.agent_command_override]\ncursor = \"agent\"\n";
        let app = tempfile::tempdir().unwrap();
        let config = app.path().join("config.toml");
        std::fs::write(&config, CONFIG).unwrap();
        std::fs::create_dir(app.path().join("state.toml")).unwrap();

        assert!(run_in(app.path()).is_err());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), CONFIG);
    }
}
