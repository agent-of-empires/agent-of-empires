//! UNIX related logic for terminal manipulation.

#[cfg(feature = "events")]
use crate::event::KeyboardEnhancementFlags;
use crate::terminal::{
    sys::file_descriptor::{tty_fd, FileDesc},
    WindowSize,
};
#[cfg(feature = "libc")]
use libc::{
    cfmakeraw, ioctl, tcgetattr, tcsetattr, termios as Termios, winsize, STDOUT_FILENO, TCSANOW,
    TIOCGWINSZ,
};
use parking_lot::Mutex;
#[cfg(not(feature = "libc"))]
use rustix::{
    fd::AsFd,
    termios::{Termios, Winsize},
};

use std::{fs::File, io, process};
#[cfg(feature = "libc")]
use std::{
    mem,
    os::unix::io::{IntoRawFd, RawFd},
};

// Some(Termios) -> we're in the raw mode and this is the previous mode
// None -> we're not in the raw mode
static TERMINAL_MODE_PRIOR_RAW_MODE: Mutex<Option<Termios>> = parking_lot::const_mutex(None);

pub(crate) fn is_raw_mode_enabled() -> bool {
    TERMINAL_MODE_PRIOR_RAW_MODE.lock().is_some()
}

#[cfg(feature = "libc")]
impl From<winsize> for WindowSize {
    fn from(size: winsize) -> WindowSize {
        WindowSize {
            columns: size.ws_col,
            rows: size.ws_row,
            width: size.ws_xpixel,
            height: size.ws_ypixel,
        }
    }
}
#[cfg(not(feature = "libc"))]
impl From<Winsize> for WindowSize {
    fn from(size: Winsize) -> WindowSize {
        WindowSize {
            columns: size.ws_col,
            rows: size.ws_row,
            width: size.ws_xpixel,
            height: size.ws_ypixel,
        }
    }
}

#[allow(clippy::useless_conversion)]
#[cfg(feature = "libc")]
pub(crate) fn window_size() -> io::Result<WindowSize> {
    // http://rosettacode.org/wiki/Terminal_control/Dimensions#Library:_BSD_libc
    let mut size = winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };

    let file = File::open("/dev/tty").map(|file| FileDesc::new(file.into_raw_fd(), true));
    let fd = if let Ok(file) = &file {
        file.raw_fd()
    } else {
        // Fallback to libc::STDOUT_FILENO if /dev/tty is missing
        STDOUT_FILENO
    };

    if wrap_with_result(unsafe { ioctl(fd, TIOCGWINSZ.into(), &mut size) }).is_ok() {
        return Ok(size.into());
    }

    Err(std::io::Error::last_os_error().into())
}

#[cfg(not(feature = "libc"))]
pub(crate) fn window_size() -> io::Result<WindowSize> {
    let file = File::open("/dev/tty").map(|file| FileDesc::Owned(file.into()));
    let fd = if let Ok(file) = &file {
        file.as_fd()
    } else {
        // Fallback to libc::STDOUT_FILENO if /dev/tty is missing
        rustix::stdio::stdout()
    };
    let size = rustix::termios::tcgetwinsize(fd)?;
    Ok(size.into())
}

#[allow(clippy::useless_conversion)]
pub(crate) fn size() -> io::Result<(u16, u16)> {
    if let Ok(window_size) = window_size() {
        return Ok((window_size.columns, window_size.rows));
    }

    tput_size().ok_or_else(|| std::io::Error::last_os_error().into())
}

#[cfg(feature = "libc")]
pub(crate) fn enable_raw_mode() -> io::Result<()> {
    let mut original_mode = TERMINAL_MODE_PRIOR_RAW_MODE.lock();
    if original_mode.is_some() {
        return Ok(());
    }

    let tty = tty_fd()?;
    let fd = tty.raw_fd();
    let mut ios = get_terminal_attr(fd)?;
    let original_mode_ios = ios;
    raw_terminal_attr(&mut ios);
    set_terminal_attr(fd, &ios)?;
    // Keep it last - set the original mode only if we were able to switch to the raw mode
    *original_mode = Some(original_mode_ios);
    Ok(())
}

#[cfg(not(feature = "libc"))]
pub(crate) fn enable_raw_mode() -> io::Result<()> {
    let mut original_mode = TERMINAL_MODE_PRIOR_RAW_MODE.lock();
    if original_mode.is_some() {
        return Ok(());
    }

    let tty = tty_fd()?;
    let mut ios = get_terminal_attr(&tty)?;
    let original_mode_ios = ios.clone();
    ios.make_raw();
    set_terminal_attr(&tty, &ios)?;
    // Keep it last - set the original mode only if we were able to switch to the raw mode
    *original_mode = Some(original_mode_ios);
    Ok(())
}

/// Reset the raw mode.
///
/// More precisely, reset the whole termios mode to what it was before the first call
/// to [enable_raw_mode]. If you don't mess with termios outside of crossterm, it's
/// effectively disabling the raw mode and doing nothing else.
#[cfg(feature = "libc")]
pub(crate) fn disable_raw_mode() -> io::Result<()> {
    let mut original_mode = TERMINAL_MODE_PRIOR_RAW_MODE.lock();
    if let Some(original_mode_ios) = original_mode.as_ref() {
        let tty = tty_fd()?;
        set_terminal_attr(tty.raw_fd(), original_mode_ios)?;
        // Keep it last - remove the original mode only if we were able to switch back
        *original_mode = None;
    }
    Ok(())
}

#[cfg(not(feature = "libc"))]
pub(crate) fn disable_raw_mode() -> io::Result<()> {
    let mut original_mode = TERMINAL_MODE_PRIOR_RAW_MODE.lock();
    if let Some(original_mode_ios) = original_mode.as_ref() {
        let tty = tty_fd()?;
        set_terminal_attr(&tty, original_mode_ios)?;
        // Keep it last - remove the original mode only if we were able to switch back
        *original_mode = None;
    }
    Ok(())
}

#[cfg(not(feature = "libc"))]
fn get_terminal_attr(fd: impl AsFd) -> io::Result<Termios> {
    let result = rustix::termios::tcgetattr(fd)?;
    Ok(result)
}

#[cfg(not(feature = "libc"))]
fn set_terminal_attr(fd: impl AsFd, termios: &Termios) -> io::Result<()> {
    rustix::termios::tcsetattr(fd, rustix::termios::OptionalActions::Now, termios)?;
    Ok(())
}

/// Queries the terminal's support for progressive keyboard enhancement.
///
/// On unix systems, this function will block and possibly time out while
/// [`crossterm::event::read`](crate::event::read) or [`crossterm::event::poll`](crate::event::poll) are being called.
#[cfg(feature = "events")]
pub fn supports_keyboard_enhancement() -> io::Result<bool> {
    query_keyboard_enhancement_flags().map(|flags| flags.is_some())
}

/// Queries the terminal's currently active keyboard enhancement flags.
///
/// On unix systems, this function will block and possibly time out while
/// [`crossterm::event::read`](crate::event::read) or [`crossterm::event::poll`](crate::event::poll) are being called.
#[cfg(feature = "events")]
pub fn query_keyboard_enhancement_flags() -> io::Result<Option<KeyboardEnhancementFlags>> {
    if is_raw_mode_enabled() {
        query_keyboard_enhancement_flags_raw()
    } else {
        query_keyboard_enhancement_flags_nonraw()
    }
}

#[cfg(feature = "events")]
fn query_keyboard_enhancement_flags_nonraw() -> io::Result<Option<KeyboardEnhancementFlags>> {
    enable_raw_mode()?;
    let flags = query_keyboard_enhancement_flags_raw();
    let restored = disable_raw_mode();
    flags.and_then(|flags| restored.map(|()| flags))
}

#[cfg(feature = "events")]
fn query_keyboard_enhancement_flags_raw() -> io::Result<Option<KeyboardEnhancementFlags>> {
    use crate::event::{
        filter::KeyboardEnhancementFlagsFilter,
        poll_internal, read_internal, InternalEvent,
    };
    use std::io::Write;
    use std::time::Duration;

    // This is the recommended method for testing support for the keyboard enhancement protocol.
    // We send a query for the flags supported by the terminal and then the primary device attributes
    // query. If we receive the primary device attributes response but not the keyboard enhancement
    // flags, none of the flags are supported.
    //
    // See <https://sw.kovidgoyal.net/kitty/keyboard-protocol/#detection-of-support-for-this-protocol>

    // ESC [ ? u        Query progressive keyboard enhancement flags (kitty protocol).
    // ESC [ c          Query primary device attributes.
    const QUERY: &[u8] = b"\x1B[?u\x1B[c";

    let result = File::open("/dev/tty").and_then(|mut file| {
        file.write_all(QUERY)?;
        file.flush()
    });
    if result.is_err() {
        let mut stdout = io::stdout();
        stdout.write_all(QUERY)?;
        stdout.flush()?;
    }

    match poll_internal(
        Some(Duration::from_millis(2000)),
        &KeyboardEnhancementFlagsFilter,
    )? {
        true => match read_internal(&KeyboardEnhancementFlagsFilter) {
            Ok(InternalEvent::KeyboardEnhancementFlags(current_flags)) => {
                // Flush DA1 if the terminal sent it. Do not block forever when it did not.
                flush_primary_device_attributes(Duration::from_millis(2000));
                Ok(Some(current_flags))
            }
            _ => Ok(None),
        },
        false => Err(io::Error::new(
            io::ErrorKind::Other,
            "The keyboard enhancement status could not be read within a normal duration",
        )),
    }
}

/// Drain a Primary Device Attributes reply if it is already queued or arrives soon.
///
/// `read_internal` waits indefinitely, so a terminal that answers `CSI ? u` but never
/// answers `CSI c` would hang here. Bound the wait to the same timeout as the flags probe.
#[cfg(feature = "events")]
fn flush_primary_device_attributes(timeout: std::time::Duration) {
    use crate::event::{filter::PrimaryDeviceAttributesFilter, poll_internal, read_internal};

    if let Ok(true) = poll_internal(Some(timeout), &PrimaryDeviceAttributesFilter) {
        let _ = read_internal(&PrimaryDeviceAttributesFilter);
    }
}

/// execute tput with the given argument and parse
/// the output as a u16.
///
/// The arg should be "cols" or "lines"
fn tput_value(arg: &str) -> Option<u16> {
    let output = process::Command::new("tput").arg(arg).output().ok()?;
    let value = output
        .stdout
        .into_iter()
        .filter_map(|b| char::from(b).to_digit(10))
        .fold(0, |v, n| v * 10 + n as u16);

    if value > 0 {
        Some(value)
    } else {
        None
    }
}

/// Returns the size of the screen as determined by tput.
///
/// This alternate way of computing the size is useful
/// when in a subshell.
fn tput_size() -> Option<(u16, u16)> {
    match (tput_value("cols"), tput_value("lines")) {
        (Some(w), Some(h)) => Some((w, h)),
        _ => None,
    }
}

#[cfg(feature = "libc")]
// Transform the given mode into an raw mode (non-canonical) mode.
fn raw_terminal_attr(termios: &mut Termios) {
    unsafe { cfmakeraw(termios) }
}

#[cfg(feature = "libc")]
fn get_terminal_attr(fd: RawFd) -> io::Result<Termios> {
    unsafe {
        let mut termios = mem::zeroed();
        wrap_with_result(tcgetattr(fd, &mut termios))?;
        Ok(termios)
    }
}

#[cfg(feature = "libc")]
fn set_terminal_attr(fd: RawFd, termios: &Termios) -> io::Result<()> {
    wrap_with_result(unsafe { tcsetattr(fd, TCSANOW, termios) })
}

#[cfg(feature = "libc")]
fn wrap_with_result(result: i32) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(all(test, feature = "events"))]
mod tests {
    use super::*;
    use std::{os::unix::process::CommandExt, process::Stdio, time::Duration};

    #[test]
    fn terminal_query_poll_error_returns_without_a_terminal() {
        let mut child = process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "--ignored", "--nocapture"])
            .arg("terminal::sys::unix::tests::check_query_without_terminal")
            .stdin(Stdio::null());
        unsafe {
            child.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = child.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            stdout.contains("keyboard enhancement query checked"),
            "{stdout}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminal_query_poll_error_preserves_eof_after_raw_mode_cleanup() {
        use rustix::pty::{ioctl_tiocgptpeer, openpt, unlockpt, OpenptFlags};
        use std::io::Read;

        let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
        let master = openpt(flags).unwrap();
        unlockpt(&master).unwrap();
        let slave = ioctl_tiocgptpeer(&master, flags).unwrap();
        let mut child = process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "--ignored", "--nocapture"])
            .arg("terminal::sys::unix::tests::check_query_hangup")
            .stdin(Stdio::from(slave))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: setsid does not access the parent terminal.
        unsafe {
            child.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = child.spawn().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut seen = Vec::new();
        while !seen.ends_with(b"\x1B[?u\x1B[c") {
            let mut byte = [0];
            stdout.read_exact(&mut byte).unwrap();
            seen.push(byte[0]);
        }
        drop(master);
        stdout.read_to_end(&mut seen).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&seen),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "runs only in the detached child"]
    fn check_query_hangup() {
        assert!(!crate::event::poll(Duration::ZERO).unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(supports_keyboard_enhancement()).unwrap());
        let error = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("keyboard enhancement query did not return")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    #[ignore = "runs only in the detached child"]
    fn check_query_without_terminal() {
        assert!(tty_fd().is_err());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(query_keyboard_enhancement_flags_raw()).unwrap());
        let error = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("keyboard enhancement query did not return")
            .unwrap_err();
        assert_eq!(error.to_string(), "Failed to initialize input reader");
        println!("keyboard enhancement query checked");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn keyboard_enhancement_query_returns_without_da1_or_on_hangup() {
        use std::io::{Read, Write};

        for hangup in [false, true] {
            let (pty, terminal) = terminal_with_size();
            let test_name = "terminal::sys::unix::tests::check_query_without_da1";
            let mut child = child_test(test_name);
            child
                .arg("--nocapture")
                .env("CROSSTERM_TEST_PROBE_HANGUP", if hangup { "1" } else { "0" })
                .stdin(Stdio::from(terminal))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            detach_controlling_terminal(&mut child);
            let mut child = child.spawn().unwrap();

            let mut stdout = child.stdout.take().unwrap();
            let mut output = Vec::new();
            while !output.ends_with(b"\x1B[?u\x1B[c") {
                let mut byte = [0];
                stdout.read_exact(&mut byte).unwrap();
                output.push(byte[0]);
            }
            let mut pty = Some(File::from(pty));
            if hangup {
                drop(pty.take());
            } else {
                pty.as_mut().unwrap().write_all(b"\x1B[?0u").unwrap();
            }
            stdout.read_to_end(&mut output).unwrap();
            let result = child.wait_with_output().unwrap();
            let diagnostics = String::from_utf8_lossy(&output);
            assert!(
                result.status.success(),
                "{diagnostics}\n{}",
                String::from_utf8_lossy(&result.stderr)
            );
            assert!(
                diagnostics.contains("keyboard enhancement query checked"),
                "{diagnostics}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "launched by keyboard_enhancement_query_returns_without_da1_or_on_hangup"]
    fn check_query_without_da1() {
        assert_no_controlling_terminal();
        let hangup = std::env::var("CROSSTERM_TEST_PROBE_HANGUP").as_deref() == Ok("1");
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            assert!(!crate::event::poll(Duration::ZERO).unwrap());
            sender.send(crate::terminal::supports_keyboard_enhancement())
        });
        let result = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the query must finish without waiting for DA1");
        if hangup {
            assert_eq!(
                result.unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        } else {
            assert!(result.unwrap());
        }
        println!("keyboard enhancement query checked");
    }

    fn child_test(test_name: &str) -> process::Command {
        let mut child = process::Command::new(std::env::current_exe().unwrap());
        child.args(["--ignored", "--exact", test_name]);
        child
    }

    fn assert_no_controlling_terminal() {
        let tty = File::open("/dev/tty");
        assert!(tty.is_err(), "setsid must detach the controlling terminal");
    }

    fn detach_controlling_terminal(child: &mut process::Command) {
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            child.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[cfg(target_os = "linux")]
    fn terminal_with_size() -> (rustix::fd::OwnedFd, File) {
        use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
        use rustix::termios::{tcsetwinsize, Winsize};
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;

        let pty = openpt(OpenptFlags::RDWR | OpenptFlags::CLOEXEC).unwrap();
        grantpt(&pty).unwrap();
        unlockpt(&pty).unwrap();
        let name = ptsname(&pty, Vec::new()).unwrap();
        let path = Path::new(OsStr::from_bytes(name.to_bytes()));
        let terminal = File::options().read(true).write(true).open(path).unwrap();
        let size = Winsize {
            ws_col: 81,
            ws_row: 23,
            ws_xpixel: 810,
            ws_ypixel: 460,
        };
        tcsetwinsize(&terminal, size).unwrap();
        (pty, terminal)
    }
}
