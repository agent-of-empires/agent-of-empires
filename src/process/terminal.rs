//! Startup-only terminal input. No runtime or background thread may own signals here.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use super::platform;

const SIGNALS: [libc::c_int; 7] = [
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGQUIT,
    libc::SIGTSTP,
    libc::SIGTTIN,
    libc::SIGTTOU,
];

// The handler retains no pointers or terminal state. Its lifetime is bounded by SignalScope.
static SIGNAL_OWNER: AtomicBool = AtomicBool::new(false);
// Separate slots, so a stop cannot displace a termination.
static CAUGHT_TERMINATION: AtomicI32 = AtomicI32::new(0);
static CAUGHT_STOP: AtomicI32 = AtomicI32::new(0);

extern "C" fn record_signal(signal: libc::c_int) {
    let slot = match signal {
        libc::SIGTSTP | libc::SIGTTIN | libc::SIGTTOU => &CAUGHT_STOP,
        _ => &CAUGHT_TERMINATION,
    };
    slot.store(signal, Ordering::Relaxed);
}

/// The signal to propagate, or 0. Termination outranks a job-control stop.
fn caught_signal() -> libc::c_int {
    match CAUGHT_TERMINATION.load(Ordering::Relaxed) {
        0 => CAUGHT_STOP.load(Ordering::Relaxed),
        signal => signal,
    }
}

fn clear_caught_signals() {
    CAUGHT_TERMINATION.store(0, Ordering::Relaxed);
    CAUGHT_STOP.store(0, Ordering::Relaxed);
}

pub(super) struct EditingControls {
    pub(super) eof: Option<u8>,
    pub(super) erase: Option<u8>,
    pub(super) kill: Option<u8>,
}

pub(super) fn read_terminal_passphrase(
    prompt: &str,
    accept: impl FnOnce(&str) -> bool,
) -> io::Result<String> {
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NONBLOCK)
        .open("/dev/tty")?;
    let fd = tty.as_raw_fd();
    // SAFETY: these calls only query the terminal and this process's group.
    let foreground = unsafe { libc::tcgetpgrp(fd) };
    if foreground < 0 {
        return Err(io::Error::last_os_error());
    }
    if foreground != unsafe { libc::getpgrp() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "passphrase input requires the terminal's foreground process group",
        ));
    }
    if fd as usize >= libc::FD_SETSIZE {
        return Err(io::Error::other(
            "terminal descriptor exceeds pselect capacity",
        ));
    }

    let mut signals = SignalScope::new()?;
    let mut terminal = HiddenTerminal::new(tty)?;
    // Judge the line before restoring, so that a refused one discards queued input.
    let result = terminal.read(prompt, &signals).and_then(|value| {
        if accept(&value) {
            Ok(value)
        } else {
            Err(io::ErrorKind::InvalidInput.into())
        }
    });
    #[cfg(debug_assertions)]
    terminal.boundary.before_restore()?;
    let caught = caught_signal();
    let restored = terminal.restore(result.is_err() || caught != 0);
    // Retry failed restoration before unmasking; otherwise retain the flush handle.
    let terminal = if restored.is_err() {
        drop(terminal);
        None
    } else {
        Some(terminal)
    };
    let signals_restored = signals.finish(terminal);
    restored?;
    if signals_restored? {
        return Err(io::ErrorKind::Interrupted.into());
    }
    result
}

struct HiddenTerminal {
    tty: File,
    original: platform::PassphraseTerminalState,
    active: bool,
    #[cfg(debug_assertions)]
    boundary: CompletionBoundary,
}

impl HiddenTerminal {
    fn new(tty: File) -> io::Result<Self> {
        let original = platform::PassphraseTerminalState::read(tty.as_raw_fd())?;
        let terminal = Self {
            tty,
            original,
            active: true,
            #[cfg(debug_assertions)]
            boundary: CompletionBoundary::new()?,
        };
        terminal.original.hide(terminal.tty.as_raw_fd())?;
        Ok(terminal)
    }

    fn read(&mut self, prompt: &str, signals: &SignalScope) -> io::Result<String> {
        // File is unbuffered; flush explicitly marks the prompt's readiness boundary.
        // Echo and canonical input have already been disabled at this point.
        self.tty.write_all(prompt.as_bytes())?;
        self.tty.flush()?;
        let result = self.read_line(signals);
        let newline = self.tty.write_all(b"\n");
        result.and_then(|value| newline.map(|()| value))
    }

    fn read_line(&mut self, signals: &SignalScope) -> io::Result<String> {
        let controls = self.original.controls();
        let mut bytes = Vec::new();
        loop {
            signals.wait_readable(self.tty.as_raw_fd())?;
            #[cfg(debug_assertions)]
            self.boundary.after_readable()?;
            // Reading one byte leaves anything after the line terminator in the terminal.
            let mut byte = [0];
            match self.tty.read(&mut byte) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            }
            let byte = byte[0];
            if matches!(byte, b'\n' | b'\r') || controls.eof == Some(byte) {
                if controls.eof == Some(byte) && bytes.is_empty() {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                return String::from_utf8(bytes).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "passphrase is not valid UTF-8")
                });
            }
            if controls.erase == Some(byte) {
                // Erase one UTF-8 scalar, not just its last continuation byte.
                while let Some(last) = bytes.pop() {
                    if last & 0xc0 != 0x80 {
                        break;
                    }
                }
            } else if controls.kill == Some(byte) {
                bytes.clear();
            } else {
                bytes.push(byte);
            }
        }
    }

    fn restore(&mut self, discard_input: bool) -> io::Result<()> {
        self.active = true;
        self.original.restore(self.tty.as_raw_fd(), discard_input)?;
        self.active = false;
        Ok(())
    }
}

impl Drop for HiddenTerminal {
    fn drop(&mut self) {
        if self.active {
            let _ = self.restore(true);
        }
    }
}

struct SignalScope {
    original_mask: Option<libc::sigset_t>,
    original_actions: Vec<(libc::c_int, libc::sigaction)>,
    owned: bool,
}

impl SignalScope {
    fn new() -> io::Result<Self> {
        SIGNAL_OWNER
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .map_err(|_| io::Error::other("terminal passphrase input is already active"))?;
        clear_caught_signals();
        let mut scope = Self {
            original_mask: None,
            original_actions: Vec::with_capacity(SIGNALS.len()),
            owned: true,
        };
        // SAFETY: all signal sets and actions below are initialized before use. The CLI
        // calls this before starting threads, so blocking the calling thread owns delivery.
        unsafe {
            let mut blocked: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut blocked);
            for signal in SIGNALS {
                libc::sigaddset(&mut blocked, signal);
            }
            let mut original_mask = std::mem::zeroed();
            let error = libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut original_mask);
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
            scope.original_mask = Some(original_mask);
            for signal in SIGNALS {
                let mut original: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, std::ptr::null(), &mut original) < 0 {
                    return Err(io::Error::last_os_error());
                }
                if original.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                if original.sa_sigaction != libc::SIG_DFL {
                    return Err(io::Error::other(
                        "terminal passphrase input must precede runtime signal handlers",
                    ));
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = record_signal as *const () as libc::sighandler_t;
                action.sa_mask = blocked;
                // No SA_RESTART: pselect must return to the restoration path.
                if libc::sigaction(signal, &action, std::ptr::null_mut()) < 0 {
                    return Err(io::Error::last_os_error());
                }
                scope.original_actions.push((signal, original));
            }
        }
        Ok(scope)
    }

    fn wait_readable(&self, fd: RawFd) -> io::Result<()> {
        loop {
            if caught_signal() != 0 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // SAFETY: fd was checked against FD_SETSIZE. pselect atomically restores
            // the inherited mask only while waiting, closing the signal/read race.
            let ready = unsafe {
                let mut readers: libc::fd_set = std::mem::zeroed();
                libc::FD_ZERO(&mut readers);
                libc::FD_SET(fd, &mut readers);
                libc::pselect(
                    fd + 1,
                    &mut readers,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    self.original_mask.as_ref().expect("active signal scope"),
                )
            };
            if caught_signal() != 0 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if ready > 0 {
                return Ok(());
            }
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }

    fn finish(&mut self, mut terminal: Option<HiddenTerminal>) -> io::Result<bool> {
        if !self.owned {
            return Ok(false);
        }
        // SAFETY: terminal settings have been restored. Unmask with our handlers
        // still installed so pending signals invalidate input before acceptance.
        unsafe {
            if let Some(mask) = self.original_mask.as_ref() {
                let error = libc::pthread_sigmask(libc::SIG_SETMASK, mask, std::ptr::null_mut());
                if error != 0 {
                    return Err(io::Error::from_raw_os_error(error));
                }
                self.original_mask = None;
            }
            while let Some((signal, action)) = self.original_actions.last() {
                if libc::sigaction(*signal, action, std::ptr::null_mut()) < 0 {
                    return Err(io::Error::last_os_error());
                }
                self.original_actions.pop();
            }
        }
        // Restoring each disposition ends that signal's acceptance boundary. Take
        // the snapshot afterwards, including handlers run during restoration.
        let caught = caught_signal();
        let discarded = if caught != 0 {
            terminal.as_mut().map(|tty| tty.restore(true)).transpose()
        } else {
            Ok(None)
        };
        // Retry failed terminal restoration through Drop before propagating a signal.
        drop(terminal);
        if caught != 0 {
            // SAFETY: the inherited disposition and mask are now in force.
            let error = unsafe { libc::raise(caught) };
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error));
            }
        }
        self.owned = false;
        clear_caught_signals();
        SIGNAL_OWNER.store(false, Ordering::Release);
        discarded?;
        Ok(caught != 0)
    }
}

impl Drop for SignalScope {
    fn drop(&mut self) {
        let _ = self.finish(None);
    }
}

#[cfg(debug_assertions)]
struct CompletionBoundary {
    gate: Option<(std::os::unix::net::UnixStream, usize)>,
}

#[cfg(debug_assertions)]
impl CompletionBoundary {
    fn new() -> io::Result<Self> {
        let gate = if let Some(path) = std::env::var_os("AOE_TEST_PASSPHRASE_BOUNDARY") {
            let byte = std::env::var("AOE_TEST_PASSPHRASE_BOUNDARY_BYTE")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .ok_or_else(|| io::Error::other("invalid passphrase boundary byte"))?;
            let stream = std::os::unix::net::UnixStream::connect(path)?;
            stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
            stream.set_write_timeout(Some(std::time::Duration::from_secs(10)))?;
            Some((stream, byte))
        } else {
            None
        };
        Ok(Self { gate })
    }

    /// Byte N pauses after the Nth readable wait; byte 0 pauses before restoration.
    fn after_readable(&mut self) -> io::Result<()> {
        match self.gate.as_mut() {
            Some((_, remaining)) if *remaining > 0 => {
                *remaining -= 1;
                if *remaining > 0 {
                    return Ok(());
                }
                self.pause()
            }
            _ => Ok(()),
        }
    }

    fn before_restore(&mut self) -> io::Result<()> {
        match self.gate {
            Some((_, 0)) => self.pause(),
            _ => Ok(()),
        }
    }

    fn pause(&mut self) -> io::Result<()> {
        if let Some((mut stream, _)) = self.gate.take() {
            stream.write_all(b"R")?;
            stream.read_exact(&mut [0])?;
        }
        Ok(())
    }
}
