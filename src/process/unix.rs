use std::process::{Child, Command};
pub(super) fn validate_recovery_file(file: &std::fs::File) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file()
            && metadata.uid() == nix::unistd::geteuid().as_raw()
            && metadata.nlink() == 1
            && metadata.mode() & 0o022 == 0,
        "Recovery evidence must be an owned, non-shared regular file"
    );
    Ok(())
}

pub(super) fn close_frozen_payload() -> std::io::Result<()> {
    nix::unistd::close(4).map_err(std::io::Error::from)
}

pub(super) fn inherit_file_at_fd(
    command: &mut Command,
    file: std::fs::File,
    target: std::os::fd::RawFd,
) {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;

    // SAFETY: lseek, dup2 and fcntl are async-signal-safe, the only pre_exec requirement.
    unsafe {
        command.pre_exec(move || {
            let source = file.as_raw_fd();
            // macOS `/dev/fd/N` shares this offset instead of reopening the file.
            let result = if libc::lseek(source, 0, libc::SEEK_SET) < 0 {
                -1
            } else if source == target {
                libc::fcntl(target, libc::F_SETFD, 0)
            } else {
                libc::dup2(source, target)
            };
            if result < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// A pipe for a child's output. Only the read end is non-blocking: the child gets the other one.
pub(super) fn output_pipe() -> std::io::Result<(std::io::PipeReader, std::io::PipeWriter)> {
    use nix::fcntl::{fcntl, FcntlArg, OFlag};
    let (reader, writer) = std::io::pipe()?;
    fcntl(&reader, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
    Ok((reader, writer))
}

/// Waits until one of `readers` has output, or for `timeout`.
pub(super) fn wait_readable(readers: [&std::io::PipeReader; 2], timeout: std::time::Duration) {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use std::os::fd::AsFd as _;
    let mut fds = readers.map(|reader| PollFd::new(reader.as_fd(), PollFlags::POLLIN));
    // Rounded up, so a wait under a millisecond doesn't spin.
    let millis = timeout.as_millis().saturating_add(1);
    if poll(
        &mut fds,
        PollTimeout::try_from(millis).unwrap_or(PollTimeout::MAX),
    )
    .is_err()
    {
        std::thread::sleep(timeout);
    }
}

pub(super) fn close_descriptors_on_exec(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;

    /// A new descriptor takes the lowest free number, so this covers those opened before the fork.
    const MARGIN: i32 = 1024;
    let highest = std::fs::read_dir("/dev/fd")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .max()
        .unwrap_or(libc::STDERR_FILENO);
    let end = highest.saturating_add(MARGIN);
    // SAFETY: the closure only calls `fcntl`, which is async-signal-safe.
    unsafe {
        command.pre_exec(move || mark_close_on_exec(end));
    }
}

/// Marks the descriptors from 3 to below `end`, between fork and exec. It closes none, because std
/// reports a failed exec through one of them.
pub(super) fn mark_close_on_exec(end: i32) -> std::io::Result<()> {
    for fd in libc::STDERR_FILENO + 1..end {
        // SAFETY: fcntl accepts arbitrary descriptor numbers and is async-signal-safe.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EBADF) {
                continue;
            }
            return Err(error);
        }
        if flags & libc::FD_CLOEXEC == 0
            && unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(super) fn exec_command(command: &mut Command) -> std::io::Error {
    use std::os::unix::process::CommandExt;
    command.exec()
}

pub(super) fn restore_environment_value(
    value: super::FrozenEnvironmentValue<String, Vec<u8>>,
) -> std::io::Result<std::ffi::OsString> {
    use std::os::unix::ffi::OsStringExt;
    Ok(match value {
        super::FrozenEnvironmentValue::Text(value) => value.into(),
        super::FrozenEnvironmentValue::Bytes(value) => std::ffi::OsString::from_vec(value),
    })
}

pub(super) fn configure_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt as _;

    cmd.process_group(0);
}

pub(super) fn terminate_process_group(child: &Child) {
    signal_process_group(child, nix::sys::signal::Signal::SIGTERM);
}

pub(super) fn kill_process_group(child: &Child) {
    signal_process_group(child, nix::sys::signal::Signal::SIGKILL);
}

pub(super) fn try_wait_status_hook(
    child: &mut Child,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    if !child_exited_unreaped(child.id())? {
        return Ok(None);
    }
    // Keep the original process group reserved until the cleanup signal.
    kill_process_group(child);
    child.wait().map(Some)
}

pub(super) fn child_exited_unreaped(pid: u32) -> std::io::Result<bool> {
    use nix::libc;
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    if unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) } < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error);
    }
    let observed = unsafe { info.si_pid() };
    if observed == 0 {
        return Ok(false);
    }
    if observed != pid as libc::pid_t
        || !matches!(
            info.si_code,
            libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
        )
    {
        return Err(std::io::Error::other(
            "unexpected owned-child wait observation",
        ));
    }
    Ok(true)
}

fn signal_process_group(child: &Child, signal: nix::sys::signal::Signal) {
    let Ok(pid) = i32::try_from(child.id()) else {
        return;
    };
    let _ = nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pid), signal);
}

pub(crate) fn detach_daemon_stdin() -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let null = std::fs::File::open("/dev/null")?;
    // Replace the inherited transaction descriptor without leaving fd0 vacant.
    if unsafe { nix::libc::dup2(null.as_raw_fd(), nix::libc::STDIN_FILENO) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn stdin_readable_within(timeout: std::time::Duration) -> std::io::Result<bool> {
    let mut event = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        // An interrupted poll waits only for what is left, never the full timeout again.
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let millis = libc::c_int::try_from(left.as_millis()).unwrap_or(libc::c_int::MAX);
        // SAFETY: one valid pollfd for the duration of the call.
        match unsafe { libc::poll(&mut event, 1, millis) } {
            -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            -1 => return Err(std::io::Error::last_os_error()),
            ready => return Ok(ready > 0),
        }
    }
}

/// One `read` from stdin, bypassing std's buffer: empty at end of input. After
/// `stdin_readable_within` reports input it returns without waiting for a full line.
pub(super) fn read_stdin_chunk() -> std::io::Result<Vec<u8>> {
    let mut buf = [0u8; 256];
    loop {
        // SAFETY: `buf` is valid for `buf.len()` bytes for the duration of the call.
        match unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) } {
            -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            -1 => return Err(std::io::Error::last_os_error()),
            read => return Ok(buf[..read as usize].to_vec()),
        }
    }
}

pub(super) fn stdin_terminal_is_foreground() -> bool {
    // SAFETY: tcgetpgrp only reads the terminal's process group; -1 on error never matches.
    let foreground = unsafe { libc::tcgetpgrp(0) };
    foreground == nix::unistd::getpgrp().as_raw()
}
