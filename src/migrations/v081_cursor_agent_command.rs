//! Migration v081: a Cursor command saved as `agent`, the binary Cursor ran as before it became
//! `cursor-agent`, moves to the new name.
//!
//! Before the rename that command was Cursor's own launch, so it carried prompt attestation and
//! managed recovery; after it, a wrapper that gets neither. This covers a session row's `command` and a
//! config's `[session.agent_command_override]` and `[session.custom_agents]` entries. A command that runs
//! `agent` with arguments keeps them and runs `cursor-agent`, as a restart refuses one it can't tell is
//! Cursor's. The bare name returns a `cursor` row to the default; anywhere else it becomes `cursor-agent`,
//! as removing a config entry would hand Cursor to the command it hides.
//!
//! Under the `cursor` key the command is Cursor's by name: every Cursor install aoe detects provides
//! `cursor-agent`, and an `agent` that is not Cursor's never ran Cursor. Under any other key `agent` can be
//! Grok's, so it moves only where it is the same file as `cursor-agent`, as Cursor's installer links them,
//! and stays as it is when that can't be told.
//!
//! A file that does not parse is left untouched and listed in `PENDING_FILE`. `aoe migrate` moves the
//! commands in those files once they read again, and touches no other file, so a command chosen after the
//! upgrade stays. A file it does not find stays listed, as its profile can be on a disk that is not mounted.

use super::config_file;
use super::sessions_file::{self, SessionList};
use super::setting_notices::register;
use crate::session::config::SettingNotice;
use anyhow::{Context, Result};
use serde_json::{Map, Value};
use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;
use tracing::{info, warn};

const TOOL: &str = "cursor";
const RETIRED: &str = "agent";
const BINARY: &str = "cursor-agent";
/// The files, relative to the app directory, that still owe the move, one per line.
const PENDING_FILE: &str = ".v081_cursor_command_pending";
/// Published images, whose `agent` Cursor's installer put there.
const IMAGES: [&str; 4] = [
    "ghcr.io/agent-of-empires/aoe-sandbox",
    "ghcr.io/agent-of-empires/aoe-dev-sandbox",
    "ghcr.io/njbrake/aoe-sandbox",
    "ghcr.io/njbrake/aoe-dev-sandbox",
];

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

/// What `tool`'s saved command becomes, where `is_cursors` tells whether the `agent` it finds is Cursor's.
/// A command that sets its own `PATH` finds another one.
fn moved(tool: &str, command: &str, is_cursors: impl FnOnce() -> bool) -> Option<String> {
    let command_moved = renamed(command)?;
    if tool == TOOL {
        return Some(command_moved);
    }
    let sets_path = shell_words::split(command)
        .ok()?
        .iter()
        .take_while(|word| *word != RETIRED)
        .any(|word| word.starts_with("PATH="));
    (!sets_path && is_cursors()).then(|| or_binary(command_moved))
}

fn or_binary(command: String) -> String {
    if command.is_empty() {
        BINARY.into()
    } else {
        command
    }
}

/// Whether the host's `agent` is Cursor's. A Daemon's own `PATH` can be shorter than the login shell's, and
/// either can launch a session, so every one of them that has an `agent` must agree.
fn host_agent_is_cursors() -> bool {
    links_both_names(
        &[std::env::var_os("PATH"), login_shell_path()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
    )
}

fn links_both_names(paths: &[OsString]) -> bool {
    let file = |name, path| {
        which::which_in(name, Some(path), "/")
            .ok()?
            .canonicalize()
            .ok()
    };
    let mut found = paths
        .iter()
        .filter_map(|path| Some((file(RETIRED, path)?, path)))
        .peekable();
    found.peek().is_some() && found.all(|(agent, path)| file(BINARY, path) == Some(agent))
}

fn login_shell_path() -> Option<OsString> {
    const MARKER: &str = "AOE_LOGIN_PATH=";
    let mut command = std::process::Command::new(crate::session::user_shell());
    command
        .args(["-lc", &format!("printf '\\n{MARKER}%s\\n' \"$PATH\"")])
        .stdin(std::process::Stdio::null());
    let timeout = std::time::Duration::from_secs(15);
    let output = crate::process::run_with_timeout_process_group(&mut command, timeout).ok()??;
    String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix(MARKER))
        .map(OsString::from)
}

pub fn run() -> Result<()> {
    run_in(
        &crate::session::get_app_dir()?,
        Pass::Upgrade,
        &host_agent_is_cursors,
    )
}

/// Move the commands in files the upgrade skipped, once they read again.
pub(super) fn recover() -> Result<()> {
    run_in(
        &crate::session::get_app_dir()?,
        Pass::Recovery,
        &host_agent_is_cursors,
    )
}

#[derive(Clone, Copy)]
enum Pass {
    Upgrade,
    Recovery,
}

fn run_in(app_dir: &Path, pass: Pass, host_agent_is_cursors: &dyn Fn() -> bool) -> Result<()> {
    let pending_path = app_dir.join(PENDING_FILE);
    let pending = match std::fs::read_to_string(&pending_path) {
        Ok(pending) => Some(pending),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read {}", pending_path.display()))
        }
    };
    let every_file = matches!(pass, Pass::Upgrade);
    if !every_file && pending.is_none() {
        return Ok(());
    }
    let mut owed: BTreeSet<String> = pending
        .iter()
        .flat_map(|pending| pending.lines())
        .map(str::to_owned)
        .collect();
    let relative = |path: &Path| {
        path.strip_prefix(app_dir)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    };
    // Asking can start a login shell, so only a command that needs the answer asks, and once.
    let answer = OnceCell::new();
    let on_host = || *answer.get_or_init(host_agent_is_cursors);
    for path in sessions_file::session_files(app_dir)? {
        let name = relative(&path);
        if !every_file && !owed.contains(&name) {
            continue;
        }
        let (content, rows) = match sessions_file::read_rows(&path, "v081") {
            SessionList::Rows(content, rows) => (content, rows),
            SessionList::Missing => continue,
            SessionList::Unreadable => {
                owed.insert(name);
                continue;
            }
        };
        owed.remove(&name);
        if !rows
            .iter()
            .filter_map(Value::as_object)
            .any(|row| row_command(row, &on_host).is_some())
        {
            continue;
        }
        crate::session::backup_before_migration(&path)
            .with_context(|| format!("Failed to back up {}", path.display()))?;
        let changed = sessions_file::heal_rows(&path, &content, |row| {
            let Some(command) = row_command(row, &on_host) else {
                return false;
            };
            row.insert("command".into(), Value::String(command));
            true
        })?;
        info!(target: "migrations.v081", path = %path.display(), changed, "moved Cursor commands saved as agent to cursor-agent");
    }
    for path in config_file::all_configs(app_dir)? {
        let name = relative(&path);
        if !path.exists() || (!every_file && !owed.contains(&name)) {
            continue;
        }
        if move_config(&path, &app_dir.join("state.toml"), &on_host)? {
            owed.remove(&name);
        } else {
            warn!(target: "migrations.v081", path = %path.display(), "Preserved a config that does not parse; repair it and run aoe migrate");
            owed.insert(name);
        }
    }
    if !owed.is_empty() {
        write_owed(&pending_path, owed)?;
    } else if pending.is_some() {
        std::fs::remove_file(&pending_path)?;
    }
    Ok(())
}

fn write_owed(pending_path: &Path, owed: BTreeSet<String>) -> Result<()> {
    let lines = owed.into_iter().collect::<Vec<_>>().join("\n");
    crate::session::atomic_write(pending_path, lines.as_bytes())
}

/// Keep what a renamed profile's files owe under its new name.
pub(super) fn profile_renamed(app_dir: &Path, old: &str, new: &str) -> Result<()> {
    let pending_path = app_dir.join(PENDING_FILE);
    let pending = match std::fs::read_to_string(&pending_path) {
        Ok(pending) => pending,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let old = format!("profiles/{old}/");
    let owed = pending
        .lines()
        .map(|line| match line.strip_prefix(&old) {
            Some(file) => format!("profiles/{new}/{file}"),
            None => line.to_owned(),
        })
        .collect();
    write_owed(&pending_path, owed)
}

fn row_command(row: &Map<String, Value>, on_host: &dyn Fn() -> bool) -> Option<String> {
    let text = |key| row.get(key).and_then(Value::as_str);
    let sandbox = row
        .get("sandbox_info")
        .filter(|sandbox| sandbox.get("enabled").and_then(Value::as_bool) == Some(true));
    moved(text("tool")?, text("command")?, || match sandbox {
        Some(sandbox) => sandbox
            .get("image")
            .and_then(Value::as_str)
            .is_some_and(is_published_image),
        None => on_host(),
    })
}

fn is_published_image(image: &str) -> bool {
    IMAGES.iter().any(|name| {
        image
            .strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', '@']))
    })
}

/// Move the commands in one config, or answer false when it does not parse.
fn move_config(path: &Path, state: &Path, on_host: &dyn Fn() -> bool) -> Result<bool> {
    let mut parsed = false;
    let mut registered = Ok(());
    config_file::rewrite(path, |doc| {
        parsed = true;
        let Some(session) = doc.get_mut("session").and_then(toml::Value::as_table_mut) else {
            return false;
        };
        let mut changed = false;
        for field in ["agent_command_override", "custom_agents"] {
            let Some(commands) = session.get_mut(field).and_then(toml::Value::as_table_mut) else {
                continue;
            };
            let mut field_changed = false;
            for (tool, command) in commands.iter_mut() {
                let Some(next) = command
                    .as_str()
                    .and_then(|command| moved(tool, command, on_host))
                else {
                    continue;
                };
                *command = toml::Value::String(or_binary(next));
                field_changed = true;
            }
            if !field_changed {
                continue;
            }
            // Only the binary: the rest of the command can hold a secret.
            let notice = SettingNotice {
                key: format!("session.{field}"),
                from: RETIRED.into(),
                to: BINARY.into(),
                version: "1.29.0".into(),
            };
            registered = register(state, notice);
            if registered.is_err() {
                return false;
            }
            info!(target: "migrations.v081", path = %path.display(), field, "moved Cursor commands from agent");
            changed = true;
        }
        changed
    })?;
    registered.map(|()| parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;
    use serde_json::json;

    fn upgrade(app_dir: &Path, host_agent_is_cursors: bool) -> Result<()> {
        run_in(app_dir, Pass::Upgrade, &|| host_agent_is_cursors)
    }

    fn read_toml(path: &Path) -> toml::Table {
        std::fs::read_to_string(path).unwrap().parse().unwrap()
    }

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

        upgrade(app.path(), false).unwrap();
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
        upgrade(app.path(), false).unwrap();
        assert_eq!(std::fs::read(&sessions).unwrap(), before);
    }

    #[test]
    fn moves_only_a_cursor_override_off_agent() {
        assert_rewrites(
            "config.toml",
            |config| move_config(config, &config.with_file_name("state.toml"), &|| false).map(drop),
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

        upgrade(app.path(), false).unwrap();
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
                upgrade(app.path(), false).unwrap();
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

        assert!(upgrade(app.path(), false).is_err());
        assert_eq!(std::fs::read_to_string(&config).unwrap(), CONFIG);
    }

    /// As in the other notice migrations, a broken `state.toml` costs the notice, not the move.
    #[test]
    fn a_state_file_that_is_not_toml_keeps_its_bytes_and_the_override_moves() {
        const STATE: &str = "not toml [";
        let app = tempfile::tempdir().unwrap();
        let path = |name: &str| app.path().join(name);
        std::fs::write(
            path("config.toml"),
            "[session.agent_command_override]\ncursor = \"agent\"\n",
        )
        .unwrap();
        std::fs::write(path("state.toml"), STATE).unwrap();

        upgrade(app.path(), false).unwrap();
        assert_eq!(
            read_toml(&path("config.toml"))["session"]["agent_command_override"]["cursor"].as_str(),
            Some(BINARY)
        );
        assert_eq!(std::fs::read_to_string(path("state.toml")).unwrap(), STATE);
        assert!(!path(PENDING_FILE).exists());
    }

    #[test]
    fn a_custom_agent_moves_only_where_agent_is_cursors() {
        const OWN_PATH: &str = "PATH=/opt/grok agent";
        for (ours, want) in [(true, "cursor-agent"), (false, "agent")] {
            let app = tempfile::tempdir().unwrap();
            let work = app.path().join("profiles/work");
            std::fs::create_dir_all(&work).unwrap();
            let global = app.path().join("config.toml");
            std::fs::write(
                &global,
                format!(
                    "[session.custom_agents]\ncursor = \"agent --model x\"\ncursor-work = \"agent\"\n\
                     own-path = \"{OWN_PATH}\"\nother = \"my-agent\"\n"
                ),
            )
            .unwrap();
            let profile = work.join("config.toml");
            std::fs::write(
                &profile,
                "[session.custom_agents]\ncursor = \"agent\"\n\
                 [session.agent_command_override]\ncursor-work = \"K=1 agent --force\"\n",
            )
            .unwrap();
            let sandbox = |image: &str, enabled: bool| json!({"enabled": enabled, "image": image});
            let published = "ghcr.io/agent-of-empires/aoe-sandbox";
            let rows = [
                ("agent", json!(null), want),
                ("agent --force", json!(null), &format!("{want} --force")),
                (OWN_PATH, json!(null), OWN_PATH),
                ("agent", sandbox(published, false), want),
                // A host's files say nothing about the container's.
                ("agent", sandbox(published, true), BINARY),
                (
                    "agent",
                    sandbox(&format!("{published}:1.28.0"), true),
                    BINARY,
                ),
                (
                    "agent",
                    sandbox(&format!("{published}-mine"), true),
                    RETIRED,
                ),
                ("agent", sandbox("grok:latest", true), RETIRED),
            ];
            let row = |command: &str, sandbox: &Value| json!({"tool": "cursor-work", "command": command, "sandbox_info": sandbox});
            let sessions = work.join("sessions.json");
            let before: Vec<Value> = rows.iter().map(|(old, sb, _)| row(old, sb)).collect();
            std::fs::write(&sessions, json!(before).to_string()).unwrap();

            upgrade(app.path(), ours).unwrap();

            let after: Vec<Value> = rows.iter().map(|(_, sb, new)| row(new, sb)).collect();
            let got: Value =
                serde_json::from_str(&std::fs::read_to_string(&sessions).unwrap()).unwrap();
            assert_eq!(got, json!(after), "{ours}");
            let agents = &read_toml(&global)["session"]["custom_agents"];
            assert_eq!(agents["cursor"].as_str(), Some("cursor-agent --model x"));
            assert_eq!(agents["cursor-work"].as_str(), Some(want));
            assert_eq!(agents["own-path"].as_str(), Some(OWN_PATH));
            assert_eq!(agents["other"].as_str(), Some("my-agent"));
            let session = &read_toml(&profile)["session"];
            assert_eq!(session["custom_agents"]["cursor"].as_str(), Some(BINARY));
            assert_eq!(
                session["agent_command_override"]["cursor-work"].as_str(),
                Some(format!("K=1 {want} --force").as_str())
            );
            let notices = read_toml(&app.path().join("state.toml"));
            let keys: Vec<_> = notices["setting_notices"]
                .as_array()
                .unwrap()
                .iter()
                .map(|notice| notice["key"].as_str().unwrap())
                .collect();
            let override_moved = ours.then_some("session.agent_command_override");
            assert_eq!(
                std::collections::BTreeSet::from_iter(keys),
                override_moved
                    .into_iter()
                    .chain(["session.custom_agents"])
                    .collect()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn every_path_with_an_agent_must_link_it_to_cursor() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let script = |path: &Path, text: &str| {
            std::fs::write(path, text).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        for program in ["cursor", "grok"] {
            script(&root.path().join(program), "#!/bin/sh\n");
        }
        for (dir, links) in [
            ("installed", &[(RETIRED, "cursor"), (BINARY, "cursor")][..]),
            ("taken", &[(RETIRED, "grok"), (BINARY, "cursor")]),
            ("grok-only", &[(RETIRED, "grok")]),
            ("cursor-only", &[(BINARY, "cursor")]),
            ("neither", &[]),
        ] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
            for (name, program) in links {
                symlink(root.path().join(program), root.path().join(dir).join(name)).unwrap();
            }
        }
        // Each row: the process's PATH, the login shell's (none when the shell fails), the answer.
        for (process, login, want) in [
            ("installed", Some("installed"), true),
            ("neither", Some("installed"), true),
            ("installed", Some("neither"), true),
            ("installed", None, true),
            ("neither", None, false),
            ("installed", Some("taken"), false),
            ("taken", Some("installed"), false),
            ("grok-only", Some("grok-only"), false),
            ("cursor-only", Some("cursor-only"), false),
        ] {
            let shell = root.path().join("shell");
            script(
                &shell,
                &login.map_or("#!/bin/sh\nexit 1\n".into(), |dir| {
                    format!(
                        "#!/bin/sh\necho noise\nPATH='{}' exec /bin/sh -c \"$2\"\n",
                        root.path().join(dir).display()
                    )
                }),
            );
            let _env = crate::session::test_support::EnvGuard::set(&[
                ("PATH", root.path().join(process)),
                ("SHELL", shell),
            ]);
            assert_eq!(host_agent_is_cursors(), want, "{process} {login:?}");
        }
    }

    #[test]
    fn recovery_moves_only_what_a_skipped_file_owes() {
        const CHOSEN: &str = r#"[{"tool":"cursor","command":"agent"}]"#;
        const CONFIG: &str = "[session.custom_agents]\ncursor = \"agent\"\n";
        let app = tempfile::tempdir().unwrap();
        let path = |name: &str| app.path().join(name);
        for profile in ["broken", "healthy"] {
            std::fs::create_dir_all(path("profiles").join(profile)).unwrap();
        }
        let (owed, healthy) = (
            "profiles/broken/sessions.json",
            "profiles/healthy/sessions.json",
        );
        std::fs::write(path(owed), "[{").unwrap();
        std::fs::write(path("profiles/broken/config.toml"), "[session").unwrap();
        std::fs::write(path(healthy), "[]").unwrap();
        let recover = || run_in(app.path(), Pass::Recovery, &|| false).unwrap();
        let read = |name: &str| std::fs::read_to_string(path(name)).unwrap();

        upgrade(app.path(), false).unwrap();
        // Chosen after the upgrade, in files it read.
        std::fs::write(path(healthy), CHOSEN).unwrap();
        std::fs::write(path("config.toml"), CONFIG).unwrap();

        recover();
        assert_eq!(read(owed), "[{", "still unreadable");
        std::fs::write(path(owed), CHOSEN).unwrap();
        recover();
        let rows: Value = serde_json::from_str(&read(owed)).unwrap();
        assert_eq!(rows, json!([{"tool": "cursor", "command": ""}]));
        assert_eq!(read("profiles/broken/config.toml"), "[session");

        std::fs::write(path(owed), CHOSEN).unwrap();
        std::fs::write(path("profiles/broken/config.toml"), CONFIG).unwrap();
        recover();
        assert_eq!(read(owed), CHOSEN, "a repaired list is no longer owed");
        let config = read_toml(&path("profiles/broken/config.toml"));
        assert_eq!(
            config["session"]["custom_agents"]["cursor"].as_str(),
            Some(BINARY)
        );
        assert!(!path(PENDING_FILE).exists());

        recover();
        assert_eq!(read(healthy), CHOSEN);
        assert_eq!(read("config.toml"), CONFIG);
    }

    #[cfg(unix)]
    #[test]
    fn an_owed_file_out_of_reach_stays_owed() {
        let app = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        let (mounted, unmounted) = (disk.path().join("work"), disk.path().join("away"));
        std::fs::create_dir_all(&mounted).unwrap();
        std::fs::create_dir_all(app.path().join("profiles")).unwrap();
        std::os::unix::fs::symlink(&mounted, app.path().join("profiles/work")).unwrap();
        std::fs::write(mounted.join("sessions.json"), "[{").unwrap();
        std::fs::write(mounted.join("config.toml"), "[session").unwrap();
        let recover = || run_in(app.path(), Pass::Recovery, &|| false).unwrap();

        upgrade(app.path(), false).unwrap();
        std::fs::rename(&mounted, &unmounted).unwrap();
        recover();
        std::fs::rename(&unmounted, &mounted).unwrap();
        // The profile is back, but one of its files is not.
        std::fs::remove_file(mounted.join("sessions.json")).unwrap();
        std::fs::write(
            mounted.join("config.toml"),
            "[session.custom_agents]\ncursor = \"agent\"\n",
        )
        .unwrap();
        recover();
        assert_eq!(
            read_toml(&mounted.join("config.toml"))["session"]["custom_agents"]["cursor"].as_str(),
            Some(BINARY)
        );

        let row = json!([{"tool": "cursor", "command": "agent"}]);
        std::fs::write(mounted.join("sessions.json"), row.to_string()).unwrap();
        recover();
        let rows: Value =
            serde_json::from_slice(&std::fs::read(mounted.join("sessions.json")).unwrap()).unwrap();
        assert_eq!(rows[0]["command"], "");
        assert!(!app.path().join(PENDING_FILE).exists());
    }
}
