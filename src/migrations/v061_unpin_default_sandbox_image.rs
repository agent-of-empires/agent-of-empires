//! Migration v061: unpin a stored `[sandbox] default_image` that is exactly the
//! old built-in default, so it resolves to the image tagged with the running
//! AoE version. Earlier builds wrote that default on every save, and a local
//! `:latest` is never re-pulled. Any other value is a user choice and stays.
//!
//! The global config drops the key. A profile gets `""` instead, which also
//! means automatic: removing it would make the profile inherit a custom global
//! image it had overridden.

use super::config_file;
use anyhow::Result;
use std::path::Path;
use tracing::info;

const OLD_DEFAULT_IMAGE: &str = "ghcr.io/agent-of-empires/aoe-sandbox:latest";

pub fn run() -> Result<()> {
    run_in(&crate::session::get_app_dir()?)
}

fn run_in(app_dir: &Path) -> Result<()> {
    migrate_config_file(&app_dir.join("config.toml"), Scope::Global)?;
    for path in config_file::profile_configs(app_dir)? {
        migrate_config_file(&path, Scope::Profile)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Scope {
    Global,
    Profile,
}

fn migrate_config_file(path: &Path, scope: Scope) -> Result<()> {
    config_file::rewrite(path, |doc| {
        let Some(sandbox) = doc.get_mut("sandbox").and_then(toml::Value::as_table_mut) else {
            return false;
        };
        if sandbox.get("default_image").and_then(toml::Value::as_str) != Some(OLD_DEFAULT_IMAGE) {
            return false;
        }
        match scope {
            Scope::Global => {
                sandbox.remove("default_image");
            }
            Scope::Profile => {
                sandbox.insert("default_image".into(), String::new().into());
            }
        }
        info!(
            target: "migrations.v061",
            "unpinned sandbox default_image {OLD_DEFAULT_IMAGE} in {}",
            path.display()
        );
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::test_cases::assert_rewrites;

    #[test]
    fn unpins_only_the_old_default_image() {
        let unchanged = |toml: &'static str| (Some(toml), Some(toml));
        let kept = [
            unchanged(
                "[sandbox]\ndefault_image = \"ghcr.io/agent-of-empires/aoe-sandbox:1.18.0\"\n",
            ),
            unchanged(
                "[sandbox]\ndefault_image = \"ghcr.io/agent-of-empires/aoe-dev-sandbox:latest\"\n",
            ),
            unchanged("[sandbox]\ndefault_image = \"ghcr.io/njbrake/aoe-sandbox:latest\"\n"),
            unchanged("[sandbox]\ndefault_image = \"docker.io/example/aoe-sandbox:latest\"\n"),
            unchanged("[sandbox]\ndefault_image = \"my-sandbox:latest\"\n"),
            unchanged("[sandbox]\ndefault_image = \"\"\n"),
            unchanged("[sandbox]\nenabled_by_default = true\n"),
            unchanged("[session]\ndefault_tool = \"claude\"\n"),
            (None, None),
        ];
        for (scope, unpinned) in [
            (Scope::Global, "[sandbox]\nmount_ssh = true\n"),
            (
                Scope::Profile,
                "[sandbox]\ndefault_image = \"\"\nmount_ssh = true\n",
            ),
        ] {
            let mut cases = vec![(
                Some("[sandbox]\ndefault_image = \"ghcr.io/agent-of-empires/aoe-sandbox:latest\"\nmount_ssh = true\n"),
                Some(unpinned),
            )];
            cases.extend(kept);
            assert_rewrites(
                "config.toml",
                |path| migrate_config_file(path, scope),
                &cases,
            );
        }
    }
}
