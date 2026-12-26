//! Mistral Vibe's `hooks.toml`: a flat `[[hooks]]` array of `{ name, type, match, command }`.
//! Vibe requires `name` to be unique within the file, and runs the hooks of one `type` in
//! declaration order, so an event's identity command runs before its status writer.

use std::path::Path;

use anyhow::Result;

use crate::agents::ResolvedHookEvent;

use super::command::{hook_command, hook_command_session_id};
use super::toml_hooks::{install_toml_hooks, uninstall_toml_hooks};
use super::HookInstallTarget;

fn entry(event: &ResolvedHookEvent, role: &str, command: String) -> toml_edit::Table {
    let mut entry = toml_edit::Table::new();
    entry.insert(
        "name",
        toml_edit::value(format!("aoe-hooks-{}-{role}", event.name)),
    );
    entry.insert("type", toml_edit::value(event.name.as_str()));
    if let Some(matcher) = &event.matcher {
        entry.insert("match", toml_edit::value(matcher.as_str()));
    }
    entry.insert("command", toml_edit::value(command));
    entry
}

pub fn install_vibe_hooks_with_events(
    config_path: &Path,
    target: HookInstallTarget,
    events: &[ResolvedHookEvent],
) -> Result<()> {
    let mut entries = Vec::new();
    for event in events {
        if let Some(field) = event.identity_field {
            let command = hook_command_session_id(target, field, event.publisher.as_deref());
            entries.push(entry(event, "session-id", command));
        }
        if let Some(status) = event.status {
            entries.push(entry(
                event,
                "status",
                hook_command(status.as_str(), target),
            ));
        }
    }
    install_toml_hooks(config_path, target, entries)
}

/// Remove AoE hooks from Vibe's `hooks.toml`, dropping an emptied `hooks`.
pub fn uninstall_vibe_hooks(config_path: &Path) -> Result<bool> {
    uninstall_toml_hooks(config_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::command::is_aoe_hook_command;
    use crate::hooks::test_support::agent_events;
    use tempfile::TempDir;

    fn hooks(path: &Path) -> Vec<toml::Value> {
        let parsed: toml::Value = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        parsed
            .get("hooks")
            .and_then(toml::Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    fn field<'a>(hook: &'a toml::Value, key: &str) -> Option<&'a str> {
        hook.get(key).and_then(toml::Value::as_str)
    }

    #[test]
    fn vibe_hooks_keep_user_hooks_and_follow_the_root_agent() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("hooks.toml");
        let original = "\
# user hooks
[[hooks]]
name = \"lint\"
type = \"post_agent\"
command = \"eslint --quiet .\"
";
        std::fs::write(&path, original).unwrap();
        let events = agent_events("vibe", &[]);

        install_vibe_hooks_with_events(&path, HookInstallTarget::Host, &events).unwrap();
        install_vibe_hooks_with_events(&path, HookInstallTarget::Host, &events).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with(original), "{written}");

        let installed = hooks(&path);
        let aoe: Vec<_> = installed
            .iter()
            .filter(|hook| field(hook, "command").is_some_and(is_aoe_hook_command))
            .collect();
        let rows: Vec<_> = aoe
            .iter()
            .map(|hook| {
                (
                    field(hook, "type").unwrap(),
                    field(hook, "match"),
                    field(hook, "command")
                        .unwrap()
                        .contains("__extract-session-id"),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("session_start", None, true),
                ("session_start", None, false),
                ("pre_agent", Some("main"), false),
                ("pre_tool", None, false),
                ("post_tool", None, false),
                (
                    "notification",
                    Some("re:approval_requested|question_asked"),
                    false
                ),
                ("post_agent", Some("main"), false),
            ]
        );
        let mut names: Vec<_> = installed
            .iter()
            .map(|h| field(h, "name").unwrap())
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), installed.len(), "Vibe needs unique hook names");

        assert!(uninstall_vibe_hooks(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!uninstall_vibe_hooks(&path).unwrap());
    }

    #[test]
    fn vibe_hooks_without_status_keep_only_the_identity_publisher() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("hooks.toml");
        let mut events = agent_events("vibe", &[]);
        events.retain(|event| event.identity_field.is_some());
        for event in &mut events {
            event.status = None;
        }

        install_vibe_hooks_with_events(&path, HookInstallTarget::Sandbox, &events).unwrap();
        let installed = hooks(&path);
        assert_eq!(installed.len(), 1);
        assert_eq!(field(&installed[0], "type"), Some("session_start"));
        assert_eq!(
            field(&installed[0], "name"),
            Some("aoe-hooks-session_start-session-id")
        );
    }
}
