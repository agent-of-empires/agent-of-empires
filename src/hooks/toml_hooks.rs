//! Agent configs holding a flat top-level `[[hooks]]` array of tables (Kimi Code, Vibe). The
//! file may hold other settings, so edits go through `toml_edit` to keep the rest of the
//! document byte-stable, and only AoE's entries are ever replaced or removed.

use std::path::Path;

use anyhow::{Context, Result};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table};

use super::command::is_aoe_hook_command;
use super::config_io::{
    log_installed, log_removed, log_unchanged, with_config_lock, with_config_lock_policy,
    SymlinkPolicy,
};
use super::HookInstallTarget;

fn remove_aoe_hooks(hooks: &mut ArrayOfTables) {
    hooks.retain(|entry| {
        !entry
            .get("command")
            .and_then(Item::as_str)
            .is_some_and(is_aoe_hook_command)
    });
}

/// Replaces AoE's entries of the `hooks` array in `config_path` with `entries`, keeping every
/// other entry and setting. Each entry must carry a `command` AoE recognizes as its own, or a
/// later install cannot replace it.
pub(super) fn install_toml_hooks(
    config_path: &Path,
    target: HookInstallTarget,
    entries: Vec<Table>,
) -> Result<()> {
    if entries.is_empty() && !config_path.exists() {
        return Ok(());
    }
    let policy = SymlinkPolicy::for_target(target);
    with_config_lock_policy(config_path, "toml.lock", policy, || {
        let mut config = match policy.read(config_path)? {
            Some(content) => content
                .parse::<DocumentMut>()
                .with_context(|| format!("Failed to parse {}", config_path.display()))?,
            None => DocumentMut::new(),
        };
        let before = config.to_string();

        let hooks = ensure_hooks_array(&mut config)?;
        remove_aoe_hooks(hooks);
        for entry in entries {
            hooks.push(entry);
        }

        if config.to_string() == before {
            log_unchanged(config_path);
            return Ok(());
        }
        policy.write(config_path, config.to_string().as_bytes())?;
        log_installed(config_path);
        Ok(())
    })
}

/// The top-level `hooks` as an array of tables, creating it or converting an inline
/// `hooks = [{...}]`. Any other shape is refused before the document is touched.
fn ensure_hooks_array(config: &mut DocumentMut) -> Result<&mut ArrayOfTables> {
    let item = config
        .as_table_mut()
        .entry("hooks")
        .or_insert_with(|| Item::ArrayOfTables(ArrayOfTables::new()));
    if let Some(array) = item.as_array() {
        let mut migrated = ArrayOfTables::new();
        for value in array.iter() {
            let inline = value.as_inline_table().ok_or_else(|| {
                anyhow::anyhow!(
                    "hooks inline array has a non-table entry; leaving config untouched"
                )
            })?;
            let mut table = Table::new();
            for (key, val) in inline.iter() {
                table.insert(key, toml_edit::value(val.clone()));
            }
            migrated.push(table);
        }
        *item = Item::ArrayOfTables(migrated);
    }
    item.as_array_of_tables_mut()
        .ok_or_else(|| anyhow::anyhow!("hooks key is not an array of tables"))
}

/// Removes AoE's entries from the `hooks` array in `config_path`, dropping an emptied `hooks`.
/// Returns whether anything was removed.
pub(super) fn uninstall_toml_hooks(config_path: &Path) -> Result<bool> {
    if !config_path.exists() {
        return Ok(false);
    }
    with_config_lock(config_path, "toml.lock", || {
        let content = std::fs::read_to_string(config_path)?;
        let mut config = content.parse::<DocumentMut>().unwrap_or_else(|e| {
            tracing::warn!(target: "hooks.uninstall", "Failed to parse {}: {}", config_path.display(), e);
            DocumentMut::new()
        });
        let Some(hooks) = config
            .as_table_mut()
            .get_mut("hooks")
            .and_then(Item::as_array_of_tables_mut)
        else {
            return Ok(false);
        };
        let before = hooks.len();
        remove_aoe_hooks(hooks);
        if hooks.len() == before {
            return Ok(false);
        }
        if hooks.is_empty() {
            config.as_table_mut().remove("hooks");
        }
        crate::session::atomic_write(config_path, config.to_string().as_bytes())?;
        log_removed(config_path);
        Ok(true)
    })
}
