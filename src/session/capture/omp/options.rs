//! Shell-syntax screening of OMP `extra_args`.

use crate::session::capture::inspect_shell_syntax;
use anyhow::{Context, Result};

/// The `--resume`-style flags: OMP reopens a conversation, or falls back to a picker when the
/// value is omitted.
pub const OMP_RESUME_STYLE_FLAGS: [&str; 4] = ["--resume", "-r", "--session", "--restore"];

/// Rejects `--api-key`, which would persist in the pane's start command and argv.
pub fn reject_omp_secret_args(extra_args: &str) -> Result<()> {
    // Expansions first: `--api-key$EMPTY` only becomes `--api-key` in the launch shell.
    inspect_shell_syntax(extra_args)?;
    let argv = shell_words::split(extra_args).context("Invalid OMP extra_args quoting")?;
    anyhow::ensure!(
        !argv
            .iter()
            .any(|arg| arg == "--api-key" || arg.starts_with("--api-key=")),
        "OMP --api-key is not allowed in extra_args; configure the provider API key through the environment"
    );
    Ok(())
}
