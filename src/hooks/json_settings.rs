//! Claude-style `settings.json` hooks (`hooks.<event>[].hooks[].command`),
//! Cursor's flat `hooks.json` (`hooks.<event>[].command`) and plugin-declared
//! named groups (`aoe.<event>[]`).

use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Map, Value};

use crate::agents::ResolvedHookEvent;

use super::command::{hook_command_session_id, json_command_is_aoe, status_command_for_event};
use super::config_io::{
    log_installed, log_removed, log_unchanged, parse_json_or_empty, with_config_lock,
    with_config_lock_policy, write_json, SymlinkPolicy,
};
use super::HookInstallTarget;

/// Commands for one event: the identity extractor first (it must see stdin
/// first), then the status writer, which checks the pane's agent when `owner_checked`.
fn event_commands(
    event: &ResolvedHookEvent,
    target: HookInstallTarget,
    owner_checked: bool,
) -> Vec<String> {
    let identity = event
        .identity_field
        .map(|field| hook_command_session_id(target, field, event.publisher.as_deref()));
    let status = event.status.map(|status| {
        status_command_for_event(
            status,
            &event.waiting_tools,
            target,
            event.publisher.as_deref().filter(|_| owner_checked),
        )
    });
    identity.into_iter().chain(status).collect()
}

/// One matcher group per event, appended under the event name so events that
/// share a name with different matchers coexist.
fn build_aoe_hooks(
    events: &[ResolvedHookEvent],
    target: HookInstallTarget,
    owner_checked: bool,
) -> Map<String, Value> {
    let mut hooks = Map::new();
    for event in events {
        let commands = event_commands(event, target, owner_checked);
        if commands.is_empty() {
            continue;
        }
        let mut group = Map::new();
        if let Some(m) = &event.matcher {
            group.insert("matcher".to_string(), Value::String(m.clone()));
        }
        let entries = commands
            .into_iter()
            .map(|cmd| serde_json::json!({ "type": "command", "command": cmd }))
            .collect();
        group.insert("hooks".to_string(), Value::Array(entries));
        if let Value::Array(groups) = hooks
            .entry(event.name.clone())
            .or_insert_with(|| Value::Array(Vec::new()))
        {
            groups.push(Value::Object(group));
        }
    }
    hooks
}

/// Drops matcher groups whose every hook is AoE's. A mixed user+AoE group is
/// kept intact (locked by v015's `mixed_user_aoe_matcher_group_documents_double_firing`).
fn remove_aoe_entries(groups: &mut Vec<Value>) {
    groups.retain(|group| {
        let Some(hooks) = group.get("hooks").and_then(Value::as_array) else {
            return true;
        };
        !hooks.iter().all(json_command_is_aoe)
    });
}

/// Removes events whose array is empty. `Map::remove` swaps entries, which
/// keeps the key order earlier releases wrote.
fn remove_empty_events(hooks: &mut Map<String, Value>) {
    let empty: Vec<String> = hooks
        .iter()
        .filter(|(_, groups)| groups.as_array().is_some_and(Vec::is_empty))
        .map(|(name, _)| name.clone())
        .collect();
    for name in empty {
        hooks.remove(&name);
    }
}

/// Merge AoE hooks into an agent's `settings.json`, replacing earlier AoE
/// entries and keeping user hooks. Unchanged content is not rewritten.
pub fn install_hooks(
    settings_path: &Path,
    events: impl AsRef<[ResolvedHookEvent]>,
    target: HookInstallTarget,
) -> Result<()> {
    install_hooks_with(settings_path, events, target, false, true)
}

/// As [`install_hooks`], with status writers that do not check which agent the pane runs.
pub(super) fn install_hooks_without_owner_check(
    settings_path: &Path,
    events: &[ResolvedHookEvent],
    target: HookInstallTarget,
) -> Result<()> {
    install_hooks_with(settings_path, events, target, false, false)
}

/// As [`install_hooks`], for a plugin-declared file: content that is not a JSON
/// object is an error and the file is left as it was, where a built-in agent's
/// torn file reads as empty.
pub fn install_declared_hooks(
    settings_path: &Path,
    events: impl AsRef<[ResolvedHookEvent]>,
    target: HookInstallTarget,
) -> Result<()> {
    install_hooks_with(settings_path, events, target, true, true)
}

fn install_hooks_with(
    settings_path: &Path,
    events: impl AsRef<[ResolvedHookEvent]>,
    target: HookInstallTarget,
    strict: bool,
    owner_checked: bool,
) -> Result<()> {
    install_hooks_with_policy(
        settings_path,
        events,
        target,
        strict,
        owner_checked,
        SymlinkPolicy::for_target(target),
    )
}

fn install_hooks_with_policy(
    settings_path: &Path,
    events: impl AsRef<[ResolvedHookEvent]>,
    target: HookInstallTarget,
    strict: bool,
    owner_checked: bool,
    policy: SymlinkPolicy,
) -> Result<()> {
    if events.as_ref().is_empty() && !settings_path.exists() {
        return Ok(());
    }
    // Locked on the file the write lands in, as the trust writers do, so two
    // writers reaching one JSON file through different names still exclude each other.
    with_config_lock_policy(
        &policy.lock_path(settings_path)?,
        "json.lock",
        policy,
        || {
            let content = policy.read(settings_path)?;
            let mut settings = if strict {
                match content {
                    None => serde_json::json!({}),
                    Some(content) => serde_json::from_str(&content).with_context(|| {
                        format!("{} is not valid JSON", settings_path.display())
                    })?,
                }
            } else {
                parse_json_or_empty(content, settings_path)
            };
            let before = settings.clone();

            let root = settings
                .as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("Settings file root is not a JSON object"))?;
            if strict && root.get("hooks").is_some_and(|hooks| !hooks.is_object()) {
                anyhow::bail!(
                    "hooks key in {} is not a JSON object",
                    settings_path.display()
                );
            }
            if !root.get("hooks").is_some_and(Value::is_object) {
                root.insert("hooks".to_string(), serde_json::json!({}));
            }
            let settings_hooks = root
                .get_mut("hooks")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| anyhow::anyhow!("hooks key is not a JSON object"))?;

            for groups in settings_hooks.values_mut().filter_map(Value::as_array_mut) {
                remove_aoe_entries(groups);
            }
            remove_empty_events(settings_hooks);
            for (event_name, aoe_groups) in build_aoe_hooks(events.as_ref(), target, owner_checked)
            {
                match settings_hooks.get_mut(&event_name) {
                    Some(Value::Array(existing)) => {
                        existing.extend(aoe_groups.as_array().into_iter().flatten().cloned())
                    }
                    Some(_) => anyhow::bail!(
                        "hooks.{event_name} in {} is not a JSON array",
                        settings_path.display()
                    ),
                    None => {
                        settings_hooks.insert(event_name, aoe_groups);
                    }
                }
            }

            if settings == before {
                log_unchanged(settings_path);
                return Ok(());
            }
            policy.write(
                settings_path,
                serde_json::to_string_pretty(&settings)?.as_bytes(),
            )?;
            log_installed(settings_path);
            Ok(())
        },
    )
}

/// Remove AoE hooks from `settings.json`, dropping emptied events and an
/// emptied `hooks` key. Returns whether the file changed.
pub fn uninstall_hooks(settings_path: &Path) -> Result<bool> {
    if !settings_path.exists() {
        return Ok(false);
    }
    with_config_lock(
        &SymlinkPolicy::Follow.lock_path(settings_path)?,
        "json.lock",
        || {
            let content = std::fs::read_to_string(settings_path)?;
            let mut settings: Value = serde_json::from_str(&content).unwrap_or_else(|e| {
            tracing::warn!(target: "hooks.uninstall", "Failed to parse {}: {}", settings_path.display(), e);
            serde_json::json!({})
        });
            let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
                return Ok(false);
            };

            let mut modified = false;
            for groups in hooks.values_mut().filter_map(Value::as_array_mut) {
                let before = groups.len();
                remove_aoe_entries(groups);
                modified |= groups.len() != before;
            }
            if !modified {
                return Ok(false);
            }
            remove_empty_events(hooks);
            if hooks.is_empty() {
                if let Some(obj) = settings.as_object_mut() {
                    obj.remove("hooks");
                }
            }

            crate::session::atomic_write(
                settings_path,
                serde_json::to_string_pretty(&settings)?.as_bytes(),
            )?;
            log_removed(settings_path);
            Ok(true)
        },
    )
}

/// AoE's own group in a named-groups hooks file.
const AOE_HOOK_GROUP: &str = "aoe";

/// One event's entries in a named group: `{ matcher, hooks }` for an event with a matcher, else
/// the commands themselves. Each command prints `{}` first, so the agent reads valid JSON
/// however the command exits.
fn named_group_entries(event: &ResolvedHookEvent, target: HookInstallTarget) -> Vec<Value> {
    let commands: Vec<Value> = event_commands(event, target, true)
        .into_iter()
        .map(|cmd| serde_json::json!({ "type": "command", "command": format!("printf '{{}}'; {cmd}") }))
        .collect();
    match &event.matcher {
        Some(matcher) if !commands.is_empty() => {
            vec![serde_json::json!({ "matcher": matcher, "hooks": commands })]
        }
        _ => commands,
    }
}

/// A command of AoE's, or a matcher entry holding one.
fn named_group_entry_has_aoe(entry: &Value) -> bool {
    json_command_is_aoe(entry)
        || entry
            .get("hooks")
            .and_then(Value::as_array)
            .is_some_and(|hooks| hooks.iter().any(json_command_is_aoe))
}

/// Drops AoE's commands, also from inside a user's matcher entry, then the entries and event
/// lists that leaves empty; returns whether any were removed.
fn remove_named_group_aoe_entries(group: &mut Map<String, Value>) -> bool {
    let mut removed = false;
    group.retain(|_, entries| {
        let Some(entries) = entries.as_array_mut() else {
            return true;
        };
        let mut changed = false;
        entries.retain_mut(|entry| {
            if json_command_is_aoe(entry) {
                changed = true;
                return false;
            }
            let Some(hooks) = entry.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let before = hooks.len();
            hooks.retain(|hook| !json_command_is_aoe(hook));
            if hooks.len() == before {
                return true;
            }
            changed = true;
            !hooks.is_empty()
        });
        removed |= changed;
        !(changed && entries.is_empty())
    });
    removed
}

/// A group left with nothing but its `enabled` switch.
fn named_group_is_spent(group: &Map<String, Value>) -> bool {
    group.keys().all(|key| key == "enabled")
}

pub(super) fn named_group_has_aoe_entry(content: &str) -> bool {
    serde_json::from_str::<Value>(content)
        .ok()
        .and_then(|value| value.get(AOE_HOOK_GROUP)?.as_object().cloned())
        .is_some_and(|group| {
            group
                .values()
                .filter_map(Value::as_array)
                .flatten()
                .any(named_group_entry_has_aoe)
        })
}

/// Installs AoE's hooks as the top-level `aoe` group of a plugin-declared named-groups file. It
/// replaces AoE's earlier entries and keeps the user's own, `enabled`, and every other group.
/// Content that is not a JSON object, or an `aoe` that is not one, is an error and the file is
/// left as it was.
pub fn install_named_group_hooks(
    path: &Path,
    events: impl AsRef<[ResolvedHookEvent]>,
    target: HookInstallTarget,
) -> Result<()> {
    install_named_group_hooks_with_policy(path, events, target, SymlinkPolicy::for_target(target))
}

fn install_named_group_hooks_with_policy(
    path: &Path,
    events: impl AsRef<[ResolvedHookEvent]>,
    target: HookInstallTarget,
    policy: SymlinkPolicy,
) -> Result<()> {
    let events = events.as_ref();
    if events.is_empty() && !path.exists() {
        return Ok(());
    }
    with_config_lock_policy(&policy.lock_path(path)?, "json.lock", policy, || {
        let mut settings = match policy.read(path)? {
            None => serde_json::json!({}),
            Some(content) => serde_json::from_str(&content)
                .with_context(|| format!("{} is not valid JSON", path.display()))?,
        };
        let before = settings.clone();
        let root = settings
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("{} is not a JSON object", path.display()))?;
        let group = root
            .entry(AOE_HOOK_GROUP)
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{AOE_HOOK_GROUP} in {} is not a JSON object",
                    path.display()
                )
            })?;
        remove_named_group_aoe_entries(group);
        for event in events {
            let entries = named_group_entries(event, target);
            if entries.is_empty() {
                continue;
            }
            match group
                .entry(event.name.clone())
                .or_insert_with(|| Value::Array(Vec::new()))
            {
                Value::Array(existing) => existing.extend(entries),
                _ => anyhow::bail!(
                    "{AOE_HOOK_GROUP}.{} in {} is not a JSON array",
                    event.name,
                    path.display()
                ),
            }
        }
        // The user's `enabled` stays until uninstall, even with no events to write.
        if group.is_empty() {
            root.remove(AOE_HOOK_GROUP);
        }
        if settings == before {
            log_unchanged(path);
            return Ok(());
        }
        policy.write(path, serde_json::to_string_pretty(&settings)?.as_bytes())?;
        log_installed(path);
        Ok(())
    })
}

/// Installs host hooks without creating a missing parent, so an unavailable
/// recorded store is not mistaken for a newly configured empty store.
pub(crate) fn install_json_hooks_existing_parent(
    hook_cfg: &crate::agents::AgentHookConfig<'_>,
    settings_path: &Path,
    events: &[ResolvedHookEvent],
) -> Result<()> {
    let target = HookInstallTarget::Host;
    let policy = SymlinkPolicy::FollowExisting;
    if hook_cfg.format == crate::agents::HookFormat::JsonNamedGroups {
        install_named_group_hooks_with_policy(settings_path, events, target, policy)
    } else {
        install_hooks_with_policy(settings_path, events, target, hook_cfg.strict, true, policy)
    }
}

/// Removes AoE's entries from the `aoe` group, and the group once nothing but `enabled` is
/// left. Returns whether the file changed.
pub fn uninstall_named_group_hooks(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    with_config_lock(&SymlinkPolicy::Follow.lock_path(path)?, "json.lock", || {
        let mut settings: Value = serde_json::from_str(&std::fs::read_to_string(path)?)
            .with_context(|| format!("{} is not valid JSON", path.display()))?;
        let Some(root) = settings.as_object_mut() else {
            return Ok(false);
        };
        let Some(group) = root.get_mut(AOE_HOOK_GROUP).and_then(Value::as_object_mut) else {
            return Ok(false);
        };
        if !remove_named_group_aoe_entries(group) {
            return Ok(false);
        }
        if named_group_is_spent(group) {
            root.remove(AOE_HOOK_GROUP);
        }
        crate::session::atomic_write(path, serde_json::to_string_pretty(&settings)?.as_bytes())?;
        log_removed(path);
        Ok(true)
    })
}

/// Drops AoE entries from flat `hooks.<event>[].command` arrays; returns whether any were removed.
pub(super) fn remove_flat_aoe_entries(hooks: &mut Map<String, Value>) -> bool {
    let mut removed = false;
    for entries in hooks.values_mut().filter_map(Value::as_array_mut) {
        let before = entries.len();
        entries.retain(|entry| !json_command_is_aoe(entry));
        removed |= entries.len() != before;
    }
    removed
}

pub(super) fn drop_empty_events(hooks: &mut Map<String, Value>) {
    hooks.retain(|_, entries| !entries.as_array().is_some_and(Vec::is_empty));
}

fn read_cursor_hooks(config_path: &Path) -> Result<Value> {
    serde_json::from_str(&std::fs::read_to_string(config_path)?)
        .with_context(|| format!("parsing Cursor hooks at {}", config_path.display()))
}

/// Install Cursor's version-1 flat hooks.json schema while preserving user hooks.
pub fn install_cursor_hooks_with_events(
    config_path: &Path,
    target: HookInstallTarget,
    events: &[ResolvedHookEvent],
) -> Result<()> {
    if events.is_empty() && !config_path.exists() {
        return Ok(());
    }
    let policy = SymlinkPolicy::for_target(target);
    with_config_lock_policy(config_path, "json.lock", policy, || {
        let mut config = match policy.read(config_path)? {
            Some(raw) => serde_json::from_str(&raw)
                .with_context(|| format!("parsing Cursor hooks at {}", config_path.display()))?,
            None => serde_json::json!({}),
        };
        let before = config.clone();
        let root = config
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("Cursor hooks root is not a JSON object"))?;
        root.insert("version".to_string(), Value::from(1));
        let hooks = root
            .entry("hooks")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("Cursor hooks key is not a JSON object"))?;
        remove_flat_aoe_entries(hooks);
        drop_empty_events(hooks);

        for event in events {
            let entries = hooks
                .entry(event.name.clone())
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .ok_or_else(|| anyhow::anyhow!("Cursor hook event is not an array"))?;
            entries.extend(
                event_commands(event, target, true)
                    .into_iter()
                    .map(|command| serde_json::json!({ "command": command })),
            );
        }

        if config == before {
            return Ok(());
        }
        policy.write(
            config_path,
            serde_json::to_string_pretty(&config)?.as_bytes(),
        )
    })
}

/// Remove only AoE commands from Cursor's flat hooks.json schema.
pub fn uninstall_cursor_hooks(config_path: &Path) -> Result<bool> {
    if !config_path.exists() {
        return Ok(false);
    }
    with_config_lock(config_path, "json.lock", || {
        let mut config = read_cursor_hooks(config_path)?;
        let before = config.clone();
        if let Some(hooks) = config.get_mut("hooks").and_then(Value::as_object_mut) {
            remove_flat_aoe_entries(hooks);
            drop_empty_events(hooks);
        }
        if config == before {
            return Ok(false);
        }
        write_json(config_path, &config)?;
        Ok(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::{HookIdentityField, HookStatus};
    use crate::hooks::command::{hook_command, is_aoe_hook_command};
    use crate::hooks::test_support::{
        agent_events, assert_not_rewritten, named_group_events, read_json,
    };
    use tempfile::TempDir;

    fn commands(group: &Value) -> Vec<&str> {
        group["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["command"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn claude_events_map_to_hook_groups() {
        let hooks = Value::Object(build_aoe_hooks(
            &agent_events("claude", &[]),
            HookInstallTarget::Sandbox,
            true,
        ));
        for (event, fragments) in [
            ("SessionStart", &["session_id"][..]),
            ("UserPromptSubmit", &["session_id", "printf running"]),
            (
                "PreToolUse",
                &[r#"S=running; case "$IN" in *\"tool_name\":\"AskUserQuestion\"*) S=waiting"#][..],
            ),
            ("Stop", &["printf idle"]),
            // A turn killed by an API error fires StopFailure, not Stop.
            ("StopFailure", &["printf idle"]),
            ("ElicitationResult", &["printf running"]),
        ] {
            let groups = hooks[event].as_array().unwrap();
            assert_eq!(groups.len(), 1, "{event}");
            let cmds = commands(&groups[0]);
            assert_eq!(cmds.len(), fragments.len(), "{event}");
            for (cmd, fragment) in cmds.iter().zip(fragments) {
                assert!(cmd.contains(fragment), "{event}: {cmd}");
            }
        }

        let post = hooks["PostToolUse"].as_array().unwrap();
        assert_eq!(post.len(), 1);
        assert_eq!(post[0]["matcher"], "AskUserQuestion");
        assert!(commands(&post[0])[0].contains("printf running"));

        let notification = hooks["Notification"].as_array().unwrap();
        assert_eq!(notification.len(), 2);
        let group = |needle: &str| {
            notification
                .iter()
                .find(|g| g["matcher"].as_str().unwrap().contains(needle))
                .unwrap()
        };
        let waiting = group("permission_prompt");
        let matcher = waiting["matcher"].as_str().unwrap();
        for m in ["elicitation_dialog", "agent_needs_input"] {
            assert!(matcher.contains(m), "{matcher}");
        }
        assert!(!matcher.contains("idle_prompt"));
        assert!(commands(waiting)[0].contains("printf waiting"));
        let idle = group("idle_prompt");
        assert!(idle["matcher"]
            .as_str()
            .unwrap()
            .contains("agent_completed"));
        assert!(commands(idle)[0].contains("printf idle"));

        for groups in hooks.as_object().unwrap().values() {
            for group in groups.as_array().unwrap() {
                for hook in group["hooks"].as_array().unwrap() {
                    assert!(hook.get("async").is_none(), "hooks must be synchronous");
                }
            }
        }
    }

    #[test]
    fn install_hooks_merges_with_user_settings_and_uninstalls_cleanly() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.json");
        let user_group = serde_json::json!({
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": "echo user-hook"}]
        });
        let legacy = serde_json::json!({"hooks": [{"type": "command", "command":
            "sh -c '[ -n \"$AOE_INSTANCE_ID\" ] || exit 0; mkdir -p /tmp/aoe-hooks/$AOE_INSTANCE_ID && printf running > /tmp/aoe-hooks/$AOE_INSTANCE_ID/status'"}]});
        let existing = serde_json::json!({
            "apiKey": "test-key",
            "statusLine": {"type": "command", "command": "my-status"},
            "hooks": {"PreToolUse": [user_group, legacy]}
        });
        std::fs::write(&path, existing.to_string()).unwrap();

        install_hooks(&path, agent_events("claude", &[]), HookInstallTarget::Host).unwrap();

        let content = read_json(&path);
        assert_eq!(content["apiKey"], "test-key");
        assert_eq!(content["statusLine"]["command"], "my-status");
        for event in [
            "SessionStart",
            "UserPromptSubmit",
            "Stop",
            "Notification",
            "ElicitationResult",
        ] {
            assert!(content["hooks"][event].is_array(), "{event}");
        }
        let pre_tool = content["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool.len(), 2, "legacy AoE group replaced: {pre_tool:?}");
        assert_eq!(pre_tool[0]["matcher"], "Bash");
        assert!(is_aoe_hook_command(commands(&pre_tool[1])[0]));

        assert!(uninstall_hooks(&path).unwrap());
        let content = read_json(&path);
        let pre_tool = content["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre_tool.len(), 1);
        assert_eq!(pre_tool[0]["matcher"], "Bash");
        assert!(content["hooks"].get("Stop").is_none());
        assert!(!uninstall_hooks(&path).unwrap(), "no AoE hooks left");

        let fresh = tmp.path().join("fresh/settings.json");
        assert!(!uninstall_hooks(&fresh).unwrap());
        install_hooks(&fresh, agent_events("claude", &[]), HookInstallTarget::Host).unwrap();
        assert!(uninstall_hooks(&fresh).unwrap());
        assert!(read_json(&fresh).get("hooks").is_none());
    }

    #[test]
    fn install_hooks_follows_status_overrides_and_drops_stale_events() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.json");

        let events = agent_events("claude", &[("PreToolUse", HookStatus::Waiting)]);
        install_hooks(&path, &events, HookInstallTarget::Host).unwrap();
        let cmd = read_json(&path)["hooks"]["PreToolUse"][0]["hooks"][0]["command"].clone();
        assert!(cmd.as_str().unwrap().contains("printf waiting"), "{cmd}");

        let custom = agent_events("claude", &[("PreCompact", HookStatus::Idle)]);
        install_hooks(&path, &custom, HookInstallTarget::Host).unwrap();
        assert!(read_json(&path)["hooks"]["PreCompact"].is_array());
        install_hooks(&path, agent_events("claude", &[]), HookInstallTarget::Host).unwrap();
        assert!(read_json(&path)["hooks"].get("PreCompact").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn install_hooks_preserves_symlinked_settings() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir_all(tmp.path().join(".claude")).unwrap();
        std::fs::create_dir_all(tmp.path().join("dotfiles")).unwrap();
        let target = tmp.path().join("dotfiles/claude-settings.json");
        std::fs::write(&target, "{\"apiKey\":\"keep-me\"}\n").unwrap();
        let link = tmp.path().join(".claude/settings.json");
        std::os::unix::fs::symlink("../dotfiles/claude-settings.json", &link).unwrap();
        let is_link = || {
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        };

        install_hooks(&link, agent_events("claude", &[]), HookInstallTarget::Host).unwrap();
        assert!(is_link());
        assert_eq!(read_json(&target)["apiKey"], "keep-me");
        assert!(read_json(&target)["hooks"]["SessionStart"].is_array());

        uninstall_hooks(&link).unwrap();
        assert!(is_link());
        assert_eq!(read_json(&target)["apiKey"], "keep-me");
        assert!(read_json(&target).get("hooks").is_none());
    }

    #[test]
    fn concurrent_installs_converge_on_sequential_bytes() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.json");
        let events = agent_events("claude", &[]);
        install_hooks(&path, &events, HookInstallTarget::Host).unwrap();
        let canonical = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();

        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    barrier.wait();
                    for _ in 0..100 {
                        install_hooks(&path, &events, HookInstallTarget::Host).unwrap();
                    }
                });
            }
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), canonical);
    }

    #[test]
    fn cursor_hooks_use_flat_schema_and_preserve_user_entries() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("hooks.json");
        std::fs::write(
            &path,
            r#"{"version":1,"hooks":{"beforeSubmitPrompt":[{"command":"user-hook"}]}}"#,
        )
        .unwrap();
        let events = [ResolvedHookEvent {
            name: "beforeSubmitPrompt".to_string(),
            matcher: None,
            status: Some(HookStatus::Running),
            identity_field: Some(HookIdentityField::ConversationIdOrSessionId),
            waiting_tools: Vec::new(),
            publisher: Some("agent".into()),
        }];

        install_cursor_hooks_with_events(&path, HookInstallTarget::Host, &events).unwrap();
        let value = read_json(&path);
        assert_eq!(value["version"], 1);
        let entries = value["hooks"]["beforeSubmitPrompt"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["command"], "user-hook");
        assert!(entries[1].get("hooks").is_none());
        assert!(entries[1]["command"]
            .as_str()
            .unwrap()
            .contains("__extract-session-id"));

        assert!(uninstall_cursor_hooks(&path).unwrap());
        assert_eq!(
            read_json(&path)["hooks"]["beforeSubmitPrompt"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn declared_install_fails_closed_where_the_built_in_one_resets() {
        let tmp = TempDir::new().unwrap();
        let events = agent_events("claude", &[]);
        for (content, label) in [
            ("{not json", "malformed"),
            ("export PATH=/bin\n", "shell script"),
            ("[]", "array root"),
            (r#"{"hooks":[]}"#, "hooks not an object"),
        ] {
            let path = tmp.path().join(format!("{}.json", label.replace(' ', "-")));
            std::fs::write(&path, content).unwrap();
            assert!(
                install_declared_hooks(&path, &events, HookInstallTarget::Host).is_err(),
                "{label}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content, "{label}");
        }
        for content in [
            "{not json",
            "[]",
            r#"{"aoe":[]}"#,
            r#"{"aoe":{"PreInvocation":"x"}}"#,
        ] {
            let path = tmp.path().join("named.json");
            std::fs::write(&path, content).unwrap();
            let install =
                install_named_group_hooks(&path, named_group_events(), HookInstallTarget::Host);
            assert!(install.is_err(), "{content}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }
        // The built-in installer keeps treating a torn file as empty.
        let torn = tmp.path().join("torn.json");
        std::fs::write(&torn, "{not json").unwrap();
        install_hooks(&torn, &events, HookInstallTarget::Host).unwrap();
        assert!(read_json(&torn)["hooks"].is_object());
    }

    #[test]
    fn named_group_install_keeps_the_users_groups_and_switch() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("hooks.json");
        let mut original = serde_json::json!({
            "lint": { "PostToolUse": [{ "matcher": "run_command", "hooks": [{ "command": "./lint.sh" }] }] },
            "aoe": {
                "enabled": false,
                "Stop": [{ "command": "./mine.sh" }],
                "PostToolUse": [
                    { "matcher": "mine", "hooks": [] },
                    { "matcher": "edit", "hooks": [{ "command": "./audit.sh" }] },
                ],
            },
        });
        // A user's matcher entry that also holds a command of AoE's.
        let mut mixed = original.clone();
        mixed["aoe"]["PostToolUse"][1]["hooks"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({ "command": hook_command("idle", HookInstallTarget::Host) }));
        std::fs::write(&path, mixed.to_string()).unwrap();

        install_named_group_hooks(&path, named_group_events(), HookInstallTarget::Host).unwrap();
        let installed = read_json(&path);
        let group = &installed["aoe"];
        assert_eq!(installed["lint"], original["lint"]);
        assert_eq!(group["enabled"], false);
        assert_eq!(group["Stop"], original["aoe"]["Stop"]);
        assert_eq!(group["PostToolUse"][1], original["aoe"]["PostToolUse"][1]);
        // A turn event holds its commands directly, a tool event a matcher entry.
        assert!(is_aoe_hook_command(
            group["PreInvocation"][0]["command"].as_str().unwrap()
        ));
        assert_eq!(group["PreToolUse"][0]["matcher"], "*");
        let tool_command = group["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert!(tool_command.starts_with("printf '{}'; "), "{tool_command}");

        let bytes = std::fs::read_to_string(&path).unwrap();
        install_named_group_hooks(&path, named_group_events(), HookInstallTarget::Host).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);

        assert!(uninstall_named_group_hooks(&path).unwrap());
        assert_eq!(read_json(&path), original);
        std::fs::write(&path, mixed.to_string()).unwrap();
        assert!(uninstall_named_group_hooks(&path).unwrap());
        assert_eq!(read_json(&path), original);
        original["aoe"] = serde_json::json!({ "enabled": false });
        std::fs::write(&path, original.to_string()).unwrap();
        let no_events: &[ResolvedHookEvent] = &[];
        install_named_group_hooks(&path, no_events, HookInstallTarget::Host).unwrap();
        assert_eq!(
            read_json(&path),
            original,
            "an empty install keeps the switch"
        );
        install_named_group_hooks(&path, named_group_events(), HookInstallTarget::Host).unwrap();
        assert!(uninstall_named_group_hooks(&path).unwrap());
        assert!(
            read_json(&path).get("aoe").is_none(),
            "a group left with only enabled goes"
        );
    }

    #[test]
    fn install_refuses_a_non_array_event_it_would_write() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.json");
        let events = agent_events("claude", &[]);

        for (mode, strict) in [("built-in", false), ("declared", true)] {
            let install =
                || install_hooks_with(&path, &events, HookInstallTarget::Host, strict, true);
            for value in [r#""text""#, r#"{"matcher":"Bash"}"#, "7", "true", "null"] {
                std::fs::write(&path, format!(r#"{{"hooks":{{"PreToolUse":{value}}}}}"#)).unwrap();
                assert_not_rewritten(&path, || {
                    let Err(error) = install() else {
                        panic!("{mode} install accepted PreToolUse = {value}");
                    };
                    let error = error.to_string();
                    assert!(error.contains(path.to_str().unwrap()), "{error}");
                    assert!(error.contains("PreToolUse"), "{error}");
                });
            }

            std::fs::write(&path, r#"{"hooks":{"enabled":true}}"#).unwrap();
            install().unwrap();
            let hooks = &read_json(&path)["hooks"];
            assert_eq!(hooks["enabled"], true, "{mode}");
            assert!(hooks["PreToolUse"].is_array(), "{mode}");
        }

        let mut settings = read_json(&path);
        settings["hooks"]["PreToolUse"] = Value::from("text");
        std::fs::write(&path, settings.to_string()).unwrap();
        install_hooks(&path, [], HookInstallTarget::Host).unwrap();
        assert_eq!(
            read_json(&path)["hooks"],
            serde_json::json!({"enabled": true, "PreToolUse": "text"})
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_locks_the_file_a_symlink_resolves_to() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("dotfiles/settings.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "{}").unwrap();
        let link = tmp.path().join("settings.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        install_hooks(&link, agent_events("claude", &[]), HookInstallTarget::Host).unwrap();

        assert!(read_json(&target)["hooks"].is_object());
        assert!(target.with_extension("json.lock").exists());
        assert!(!link.with_extension("json.lock").exists());
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_locks_the_same_file_as_install() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("dotfiles/settings.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "{}").unwrap();
        let link = tmp.path().join("settings.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        install_hooks(&link, agent_events("claude", &[]), HookInstallTarget::Host).unwrap();
        let lock = target.with_extension("json.lock");
        std::fs::remove_file(&lock).unwrap();

        assert!(uninstall_hooks(&link).unwrap());

        assert!(lock.exists(), "uninstall locks what install locks");
        assert!(!link.with_extension("json.lock").exists());
    }
}
