//! Shared CLI output helpers.

use std::io::Write;

use anyhow::Result;
use serde::Serialize;

pub(super) fn diagnostic(message: std::fmt::Arguments<'_>) {
    // Diagnostics are best effort; a closed stderr cannot report its own error.
    _ = writeln!(std::io::stderr().lock(), "{message}");
}

pub fn print_json<T: Serialize>(value: &T) -> Result<()> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    out.write_all(b"\n")?;
    Ok(())
}
