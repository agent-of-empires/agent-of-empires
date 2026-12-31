//! The boot spinner: one status row redrawn in place while startup migrations
//! run, plus the notices they emit, kept above it.

use std::io::{self, Write};

use crate::migrations::progress::{fit_width, ConsoleProgress};

const FRAMES: &[char] = &['◐', '◓', '◑', '◒'];

/// Owns at most one rendered row. Nothing reaches the terminal until a
/// migration has something to show, so a schema-current start writes no
/// bytes at all, and the row is erased only when this spinner drew it.
#[derive(Default)]
pub(super) struct BootSpinner {
    drawn: bool,
}

impl BootSpinner {
    /// Print the notices queued since the last call, then redraw the status
    /// row for `frame` if a migration is running.
    pub(super) fn draw(
        &mut self,
        out: &mut impl Write,
        console: &mut ConsoleProgress,
        frame: usize,
        width: usize,
    ) -> io::Result<()> {
        let lines = console.take_lines();
        let status = console.status_line();
        if !self.drawn && lines.is_empty() && status.is_none() {
            return Ok(());
        }
        self.erase(out)?;
        for line in lines {
            writeln!(out, "  {line}")?;
        }
        if let Some(status) = status {
            // One row only: the erase cannot reach a wrapped line.
            let line = format!("  {} {status}", FRAMES[frame % FRAMES.len()]);
            write!(out, "{}", fit_width(&line, width))?;
            self.drawn = true;
        }
        out.flush()
    }

    /// Erase the status row, if any, and print the remaining notices.
    pub(super) fn finish(
        &mut self,
        out: &mut impl Write,
        console: &mut ConsoleProgress,
    ) -> io::Result<()> {
        let lines = console.take_lines();
        if !self.drawn && lines.is_empty() {
            return Ok(());
        }
        self.erase(out)?;
        for line in lines {
            writeln!(out, "  {line}")?;
        }
        out.flush()
    }

    fn erase(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.drawn {
            write!(out, "\r\x1b[2K")?;
            self.drawn = false;
        }
        Ok(())
    }
}
