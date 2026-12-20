//! Migration v086: repoint a persisted `acp.default_agent = "aoe-agent"` to
//! the Pi default after the bundled `aoe-agent` adapter was retired.

use super::config_file;
use anyhow::Result;
use std::path::Path;
use tracing::info;

pub fn run() -> Result<()> {
    let app_dir = crate::session::get_app_dir()?;
    run_in(&app_dir.join("config.toml"))
}

pub(crate) fn run_in(path: &Path) -> Result<()> {
    config_file::rewrite(path, |doc| {
        let Some(acp) = doc.get_mut("acp").and_then(|s| s.as_table_mut()) else {
            return false;
        };
        if acp.get("default_agent").and_then(|v| v.as_str()) != Some("aoe-agent") {
            return false;
        }
        acp.insert(
            "default_agent".into(),
            crate::acp::quickstart::DEFAULT_AGENT.into(),
        );
        info!(
            "v086: repointed acp.default_agent from the retired aoe-agent to {} in {}",
            crate::acp::quickstart::DEFAULT_AGENT,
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
    fn rewrites_only_the_retired_default() {
        let unchanged = |toml: &'static str| (Some(toml), Some(toml));
        assert_rewrites(
            "config.toml",
            run_in,
            &[
                (
                    Some("[acp]\ndefault_agent = \"aoe-agent\"\nmax_concurrent_workers = 5\n"),
                    Some("[acp]\ndefault_agent = \"pi\"\nmax_concurrent_workers = 5\n"),
                ),
                unchanged("[acp]\ndefault_agent = \"codex\"\n"),
                unchanged("[acp]\ndefault_agent = \"pi\"\n"),
                unchanged("[acp]\nreplay_events = 0\n"),
                unchanged("this is not = = toml"),
                (None, None),
            ],
        );
    }
}
