//! Whether the process named in `serve.pid` is a live Daemon.

use super::serve_launch::{instance_is_live, launch_file, read_serve_launch, ServeLaunch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonProcessIdentity {
    Verified,
    Foreign,
    Indeterminate,
}

/// NUL-separated when the source is `/proc/<pid>/cmdline`, otherwise `ps` output,
/// which joins argv with spaces.
fn split_argv(command: &[u8]) -> Vec<&[u8]> {
    let nul_delimited = command.contains(&0);
    command
        .split(|byte| {
            if nul_delimited {
                *byte == 0
            } else {
                byte.is_ascii_whitespace()
            }
        })
        .filter(|arg| !arg.is_empty())
        .collect()
}

/// Index of the first non-global argument at or after `index`.
fn skip_top_level_globals(args: &[&[u8]], mut index: usize) -> Option<usize> {
    // The top-level globals declared on `Cli` in `src/cli/definition.rs`, so a
    // value like `--profile work` is not mistaken for the subcommand.
    // `parser_knows_every_top_level_global` fails if that list changes.
    while let Some(arg) = args.get(index) {
        match *arg {
            b"-p" | b"--profile" | b"--daemon-url" => {
                index += 2;
                if index > args.len() {
                    return None;
                }
            }
            b"--no-autostart" => index += 1,
            arg if arg.starts_with(b"--profile=")
                || arg.starts_with(b"--no-autostart=")
                || arg.starts_with(b"--daemon-url=")
                || (arg.starts_with(b"-p") && arg.len() > 2) =>
            {
                index += 1;
            }
            _ => return Some(index),
        }
    }
    None
}

/// Index of the `serve` or `daemon start` subcommand once top-level globals are skipped.
fn serve_subcommand_index(args: &[&[u8]]) -> Option<usize> {
    let index = skip_top_level_globals(args, 1)?;
    match *args.get(index)? {
        b"serve" => Some(index),
        b"daemon" => {
            let verb = skip_top_level_globals(args, index + 1)?;
            (args.get(verb) == Some(&&b"start"[..])).then_some(verb)
        }
        _ => None,
    }
}

pub fn command_is_aoe_serve(command: &[u8]) -> bool {
    let args = split_argv(command);
    let Some(executable) = args.first() else {
        return false;
    };
    let basename = executable
        .rsplit(|byte| *byte == b'/')
        .next()
        .unwrap_or(executable);
    matches!(basename, b"aoe" | b"agent-of-empires") && serve_subcommand_index(&args).is_some()
}

/// Whether `args` is `<any executable> [globals] serve --daemon-child`, the argv
/// `daemon_child_args` always emits.
pub fn renamed_daemon_child_argv(args: &[&[u8]]) -> bool {
    serve_subcommand_index(args).is_some_and(|index| {
        args.get(index) == Some(&&b"serve"[..])
            && args.get(index + 1) == Some(&&b"--daemon-child"[..])
    })
}

/// A renamed release binary (`aoe-darwin-arm64`) has no trustworthy name, so it
/// is the daemon only when `serve.launch` records this PID with an instance id
/// the live process carries. Absent or mismatched metadata is not evidence.
pub fn renamed_daemon_evidence(
    launch: Option<&ServeLaunch>,
    pid: u32,
    instance_is_live: bool,
) -> bool {
    launch
        .is_some_and(|launch| launch.pid == pid && launch.instance_id.is_some() && instance_is_live)
}

/// `None` when `args` is not a daemon child. Otherwise `Verified` with launch
/// evidence, else `Indeterminate`, so a stale PID is never signalled and its
/// launch state is never deleted.
fn classify_renamed_daemon(pid: u32, args: &[&[u8]]) -> Option<DaemonProcessIdentity> {
    renamed_daemon_child_argv(args).then(|| {
        let launch = read_serve_launch().ok();
        let live = launch.as_ref().is_some_and(|l| instance_is_live(l, pid));
        if renamed_daemon_evidence(launch.as_ref(), pid, live) {
            DaemonProcessIdentity::Verified
        } else {
            DaemonProcessIdentity::Indeterminate
        }
    })
}

/// Cross-platform check that `pid` belongs to an `aoe serve` process.
/// PIDs get recycled, so a successful signal probe alone cannot authorize
/// process control.
pub fn inspect_daemon_process(pid: i32) -> DaemonProcessIdentity {
    // Linux fast path: read /proc directly, no subprocess.
    let proc_path = format!("/proc/{}/cmdline", pid);
    if std::path::Path::new(&proc_path).exists() {
        return match std::fs::read(&proc_path) {
            Ok(cmdline) if command_is_aoe_serve(&cmdline) => DaemonProcessIdentity::Verified,
            Ok(cmdline) => classify_renamed_daemon(pid as u32, &split_argv(&cmdline))
                .unwrap_or(DaemonProcessIdentity::Foreign),
            Err(_) => DaemonProcessIdentity::Indeterminate,
        };
    }

    // macOS / other: shell out to `ps`. `-o command=` prints the full
    // command (path + args) with no header, and `-ww` stops it being clipped
    // at the terminal width before `serve` shows up.
    match crate::process::run_with_timeout_process_group(
        std::process::Command::new("ps")
            .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
            .stdin(std::process::Stdio::null()),
        std::time::Duration::from_secs(3),
    ) {
        Ok(Some(out)) if !out.status.success() || out.stdout.trim_ascii().is_empty() => {
            DaemonProcessIdentity::Indeterminate
        }
        Ok(Some(out)) if command_is_aoe_serve(&out.stdout) => DaemonProcessIdentity::Verified,
        // `ps` flattens argv; macOS has the structured argv for the renamed check.
        Ok(Some(out)) => match crate::process::process_argv(pid as u32) {
            Some(argv) => {
                let args: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
                classify_renamed_daemon(pid as u32, &args)
                    .or_else(|| {
                        command_mentions_aoe_executable(&out.stdout)
                            .then_some(DaemonProcessIdentity::Indeterminate)
                    })
                    .unwrap_or(DaemonProcessIdentity::Foreign)
            }
            None if ps_line_may_be_aoe(&out.stdout) => DaemonProcessIdentity::Indeterminate,
            None => DaemonProcessIdentity::Foreign,
        },
        Ok(None) | Err(_) => DaemonProcessIdentity::Indeterminate,
    }
}

/// With no structured argv to check, a `ps` line that carries the daemon-child
/// tail or names an aoe executable is unverifiable, not foreign: `Foreign`
/// would clear the launch state of a daemon that is still running.
pub(crate) fn ps_line_may_be_aoe(command: &[u8]) -> bool {
    const TAIL: &[u8] = b" serve --daemon-child";
    command_mentions_aoe_executable(command)
        || command
            .windows(TAIL.len() + 1)
            .any(|window| window.starts_with(TAIL) && window[TAIL.len()].is_ascii_whitespace())
        || command.ends_with(TAIL)
}

/// Loose companion to `command_is_aoe_serve`, for the `ps` path only. `ps`
/// joins argv with spaces, so an executable path or option value that itself
/// contains a space cannot be split back into argv and the strict parse fails
/// on a genuine daemon. When the raw output still names an aoe executable,
/// report `Indeterminate` rather than `Foreign`: the two costs are not
/// symmetric, since `Foreign` deletes `serve.launch` and `serve.passphrase`
/// and so throws away the only way to restart a daemon that is still running.
/// A trailing space is required so a mention in an unrelated argument
/// (`vim src/aoe.rs`) still classifies as foreign.
pub fn command_mentions_aoe_executable(command: &[u8]) -> bool {
    command.windows(4).any(|window| window == b"aoe ")
        || command
            .windows(17)
            .any(|window| window == b"agent-of-empires ")
}

/// Published atomically with the PID, independent of a later startup report.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct ServePid {
    pub pid: u32,
    pub birth: crate::process::ProcessBirthIdentity,
    pub namespace: String,
}

impl ServePid {
    pub fn here(pid: u32, birth: crate::process::ProcessBirthIdentity) -> anyhow::Result<Self> {
        Ok(Self {
            pid,
            birth,
            namespace: super::serve_files::namespace_scope(&crate::session::get_app_dir()?)?,
        })
    }

    pub fn belongs_here(&self) -> anyhow::Result<bool> {
        Ok(self.namespace == super::serve_files::namespace_scope(&crate::session::get_app_dir()?)?)
    }
}

pub fn parse_positive_pid(raw: &str) -> Option<i32> {
    raw.trim()
        .parse()
        .ok()
        .or_else(|| {
            serde_json::from_str::<ServePid>(raw)
                .ok()
                .and_then(|record| record.pid.try_into().ok())
        })
        .filter(|pid| *pid > 0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonProbeDisposition {
    VerifyIdentity,
    Stale,
    Indeterminate,
}

pub fn classify_daemon_probe(
    result: std::result::Result<(), nix::errno::Errno>,
) -> DaemonProbeDisposition {
    match result {
        Ok(()) => DaemonProbeDisposition::VerifyIdentity,
        Err(nix::errno::Errno::ESRCH) => DaemonProbeDisposition::Stale,
        Err(_) => DaemonProbeDisposition::Indeterminate,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonStatus {
    Absent,
    Verified(u32),
    Unverified,
}

impl DaemonStatus {
    /// True when no other daemon is live: either absent, or a stale `serve.pid`
    /// matching `self_pid` after PID reuse (e.g. PID 1 in a restarted container)
    /// while the caller already holds startup locks.
    pub fn is_absent_or_self(self, self_pid: u32) -> bool {
        matches!(self, Self::Absent) || matches!(self, Self::Verified(pid) if pid == self_pid)
    }
}

pub fn daemon_status() -> DaemonStatus {
    daemon_status_with(
        |pid| {
            classify_daemon_probe(nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                None,
            ))
        },
        inspect_daemon_process,
    )
}

/// Whether the recorded incarnation is certainly gone. An unreadable birth proves nothing: macOS
/// hides another user's, and the probe and inspection still tell that process apart.
fn recorded_process_gone(
    recorded: &crate::process::ProcessBirthIdentity,
    boot_id: Option<&str>,
    live: anyhow::Result<Option<crate::process::ProcessBirthIdentity>>,
) -> bool {
    boot_id.is_some_and(|boot_id| boot_id != recorded.boot_id)
        || live.is_ok_and(|live| live.as_ref() != Some(recorded))
}

pub fn daemon_status_with(
    probe: impl FnOnce(i32) -> DaemonProbeDisposition,
    inspect: impl FnOnce(i32) -> DaemonProcessIdentity,
) -> DaemonStatus {
    let pid_str = match launch_file("serve.pid").and_then(|file| file.read()) {
        Ok(Some(pid)) => pid,
        Ok(None) => return DaemonStatus::Absent,
        Err(_) => return DaemonStatus::Unverified,
    };
    let Some(pid) = parse_positive_pid(&pid_str) else {
        return DaemonStatus::Unverified;
    };
    if let Ok(record) = serde_json::from_str::<ServePid>(&pid_str) {
        match record.belongs_here() {
            Ok(false) => return DaemonStatus::Absent,
            Err(_) => return DaemonStatus::Unverified,
            Ok(true) => {}
        }
        if recorded_process_gone(
            &record.birth,
            crate::process::boot_id().as_deref(),
            crate::process::process_birth_identity(record.pid),
        ) {
            return DaemonStatus::Absent;
        }
    }

    match probe(pid) {
        DaemonProbeDisposition::VerifyIdentity => match inspect(pid) {
            DaemonProcessIdentity::Verified => DaemonStatus::Verified(pid as u32),
            DaemonProcessIdentity::Foreign => DaemonStatus::Absent,
            DaemonProcessIdentity::Indeterminate => DaemonStatus::Unverified,
        },
        DaemonProbeDisposition::Stale => DaemonStatus::Absent,
        // A pid we cannot signal (EPERM) is often a root process that reused it.
        // Only a positively foreign command clears it; anything else fails closed.
        DaemonProbeDisposition::Indeterminate => match inspect(pid) {
            DaemonProcessIdentity::Foreign => DaemonStatus::Absent,
            DaemonProcessIdentity::Verified | DaemonProcessIdentity::Indeterminate => {
                DaemonStatus::Unverified
            }
        },
    }
}

/// Verifying the daemon's identity spawns `ps`, so keep calls off the render path.
pub fn daemon_pid() -> Option<u32> {
    match daemon_status() {
        DaemonStatus::Verified(pid) => Some(pid),
        DaemonStatus::Absent | DaemonStatus::Unverified => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::ProcessBirthIdentity;

    /// macOS refuses the birth of another user's process, which can hold a stale recorded PID.
    #[test]
    fn an_unreadable_birth_is_left_to_the_probe_unless_the_machine_restarted() {
        let birth = |start: &str| ProcessBirthIdentity {
            boot_id: "boot".into(),
            start_id: start.into(),
        };
        let recorded = birth("1");
        let unreadable = || Err(anyhow::anyhow!("no audit token"));
        for (boot, live, gone) in [
            (Some("boot"), unreadable(), false),
            (None, unreadable(), false),
            (Some("later boot"), unreadable(), true),
            (Some("boot"), Ok(None), true),
            (Some("boot"), Ok(Some(birth("2"))), true),
            (Some("boot"), Ok(Some(birth("1"))), false),
        ] {
            assert_eq!(recorded_process_gone(&recorded, boot, live), gone);
        }
    }
}
