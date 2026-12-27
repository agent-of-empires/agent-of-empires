//! Kimi Code's `config.toml`: a flat `[[hooks]]` array of `{ event, command }`
//! in a file that also holds provider, model and OAuth settings (Kimi also
//! accepts an inline `hooks = [{...}]`).

use std::path::Path;

use anyhow::Result;

use crate::agents::ResolvedHookEvent;

use super::command::hook_command;
use super::toml_hooks::{install_toml_hooks, uninstall_toml_hooks};
use super::HookInstallTarget;

pub fn install_kimi_hooks_with_events(
    config_path: &Path,
    target: HookInstallTarget,
    events: &[ResolvedHookEvent],
) -> Result<()> {
    let entries = events
        .iter()
        .filter_map(|event| {
            let status = event.status?;
            let mut entry = toml_edit::Table::new();
            entry.insert("event", toml_edit::value(event.name.as_str()));
            entry.insert(
                "command",
                toml_edit::value(hook_command(status.as_str(), target)),
            );
            Some(entry)
        })
        .collect();
    install_toml_hooks(config_path, target, entries)
}

/// Remove AoE hooks from Kimi's `config.toml`, dropping an emptied `hooks`.
pub fn uninstall_kimi_hooks(config_path: &Path) -> Result<bool> {
    uninstall_toml_hooks(config_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::command::is_aoe_hook_command;
    use crate::hooks::test_support::agent_events;
    use tempfile::TempDir;

    fn install(path: &Path) -> Result<()> {
        install_kimi_hooks_with_events(path, HookInstallTarget::Host, &agent_events("kimi", &[]))
    }

    fn parsed(path: &Path) -> toml::Value {
        toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn kimi_hooks_preserve_surrounding_document() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        let original = "\
# ~/.kimi-code/config.toml
default_model = \"kimi-k2\"

[providers.kimi]
type = \"kimi\"
oauth = { storage = \"keyring\", key = \"user@example.com\" }

[models.\"kimi-k2\"]
provider = \"kimi\"
max_context_size = 200000
";
        std::fs::write(&path, original).unwrap();

        install(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with(original), "{written}");
        let hooks = parsed(&path)["hooks"].as_array().unwrap().clone();
        assert_eq!(hooks.len(), crate::agents::KIMI_SIDECAR_EVENTS.len());
        assert!(hooks
            .iter()
            .all(|h| is_aoe_hook_command(h["command"].as_str().unwrap())));

        assert!(uninstall_kimi_hooks(&path).unwrap());
        assert!(parsed(&path).get("hooks").is_none());
        assert_eq!(parsed(&path)["default_model"].as_str(), Some("kimi-k2"));
        assert!(!uninstall_kimi_hooks(&path).unwrap());
    }

    #[test]
    fn kimi_hooks_migrate_inline_array() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("config.toml");
        std::fs::write(
            &path,
            "hooks = [{ event = \"SessionStart\", command = \"echo hi\" }]\n",
        )
        .unwrap();

        install(&path).unwrap();
        let hooks = parsed(&path)["hooks"].as_array().unwrap().clone();
        assert_eq!(hooks.len(), crate::agents::KIMI_SIDECAR_EVENTS.len() + 1);
        assert_eq!(hooks[0]["command"].as_str(), Some("echo hi"));
        assert_eq!(hooks[0]["event"].as_str(), Some("SessionStart"));

        assert!(uninstall_kimi_hooks(&path).unwrap());
        let hooks = parsed(&path)["hooks"].as_array().unwrap().clone();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0]["command"].as_str(), Some("echo hi"));

        let original =
            "hooks = [{ event = \"SessionStart\", command = \"echo hi\" }, \"custom\"]\n";
        std::fs::write(&path, original).unwrap();
        assert!(install(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }
}
