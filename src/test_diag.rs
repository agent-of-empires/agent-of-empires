//! Failure diagnostics for tests that touch processes, ports or timing.
//!
//! A flake leaves only its failing run as evidence. Hold an [`on_panic`] guard in such
//! a test and a failure prints the machine state next to the assertion.

use std::process::Command;
use std::time::Duration;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_LINES: usize = 40;

/// Prints [`report`] when dropped during a panic.
pub(crate) struct Diag<F: Fn() -> String> {
    label: &'static str,
    extra: F,
}

/// `extra` renders the test's own state (rows, files, argv logs) at failure time.
pub(crate) fn on_panic<F: Fn() -> String>(label: &'static str, extra: F) -> Diag<F> {
    Diag { label, extra }
}

impl<F: Fn() -> String> Drop for Diag<F> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // A panic here would abort and hide the test's own failure.
            let extra = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.extra)()))
                .unwrap_or_else(|_| "the state closure panicked".into());
            eprintln!("{}", report(self.label, &extra));
        }
    }
}

fn report(label: &str, extra: &str) -> String {
    format!(
        "--- diagnostics for {label} ---\nload: {}\nbusiest processes (pid ppid stat etime %cpu comm):\n{}\nTCP listeners:\n{}\n{extra}\n--- end diagnostics ---",
        run("uptime", &[]).trim(),
        busiest(&run("ps", &["-Ao", "pid,ppid,stat,etime,pcpu,comm"])),
        truncate(&run("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN"])),
    )
}

/// Looked up here, not on `PATH`: tests that isolate `PATH` would otherwise hide the tools.
const TOOL_DIRS: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];

fn run(program: &str, args: &[&str]) -> String {
    let Some(path) = TOOL_DIRS
        .iter()
        .map(|dir| std::path::Path::new(dir).join(program))
        .find(|path| path.exists())
    else {
        return format!("{program} unavailable: not in {TOOL_DIRS:?}");
    };
    match crate::process::run_with_timeout(Command::new(path).args(args), COMMAND_TIMEOUT) {
        // A tool can exit non-zero with useful output (lsof exits 1 when nothing matches).
        Ok(Some(out)) if out.status.success() || !out.stdout.is_empty() => {
            String::from_utf8_lossy(&out.stdout).into_owned()
        }
        Ok(Some(out)) => format!(
            "{program} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Ok(None) => format!("{program} timed out"),
        Err(e) => format!("{program} unavailable: {e}"),
    }
}

/// The `ps` rows with the highest %cpu (fifth column), busiest first.
fn busiest(ps: &str) -> String {
    let mut rows: Vec<&str> = ps.lines().collect();
    if rows
        .first()
        .is_some_and(|row| row.trim_start().starts_with("PID"))
    {
        rows.remove(0);
    }
    let cpu = |row: &&str| {
        row.split_whitespace()
            .nth(4)
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(0.0)
    };
    rows.sort_by(|a, b| cpu(b).total_cmp(&cpu(a)));
    rows.truncate(15);
    rows.join("\n")
}

fn truncate(text: &str) -> String {
    text.lines().take(MAX_LINES).collect::<Vec<_>>().join("\n")
}
