#[cfg(feature = "use-dev-tty")]
pub(crate) mod tty;

#[cfg(not(feature = "use-dev-tty"))]
pub(crate) mod mio;

#[cfg(feature = "use-dev-tty")]
pub(crate) use self::tty::UnixInternalEventSource;

#[cfg(not(feature = "use-dev-tty"))]
pub(crate) use self::mio::UnixInternalEventSource;

#[cfg(all(test, target_os = "linux"))]
fn owned_test_fd(
    fd: std::os::fd::OwnedFd,
) -> crate::terminal::sys::file_descriptor::FileDesc<'static> {
    use crate::terminal::sys::file_descriptor::FileDesc;

    #[cfg(feature = "libc")]
    {
        use std::os::fd::IntoRawFd;
        FileDesc::new(fd.into_raw_fd(), true)
    }
    #[cfg(not(feature = "libc"))]
    FileDesc::Owned(fd)
}

#[cfg(target_os = "linux")]
mod hangup {
    use std::io;

    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    use rustix::fs::{fstat, major, minor, FileType};
    use rustix::io::Errno;

    use crate::terminal::sys::file_descriptor::FileDesc;

    #[derive(PartialEq, Eq)]
    enum PtyEnd {
        Master,
        Slave,
    }

    fn pty_end(fd: &FileDesc<'_>) -> Option<PtyEnd> {
        let stat = fstat(fd).ok()?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::CharacterDevice {
            return None;
        }
        // Linux assigns fixed device numbers to legacy PTYs, ptmx, pts and /dev/tty.
        match (major(stat.st_rdev), minor(stat.st_rdev)) {
            (2 | 128..=135, _) | (5, 2) => Some(PtyEnd::Master),
            (3 | 136..=143, _) | (5, 0) => Some(PtyEnd::Slave),
            _ => None,
        }
    }

    pub(super) fn input_error(fd: &FileDesc<'_>, error: io::Error, hung_up: bool) -> io::Error {
        if error.raw_os_error() != Some(Errno::IO.raw_os_error())
            || pty_end(fd) != Some(PtyEnd::Slave)
        {
            return error;
        }
        // The peer can close after a readable event but before the read returns EIO.
        let hung_up = hung_up || {
            let mut fds = [PollFd::new(fd, PollFlags::empty())];
            poll(&mut fds, Some(&Timespec::default())).is_ok()
                && fds[0].revents().contains(PollFlags::HUP)
        };
        if hung_up {
            io::ErrorKind::UnexpectedEof.into()
        } else {
            error
        }
    }

    #[cfg(feature = "use-dev-tty")]
    pub(super) fn closed_input(fd: &FileDesc<'_>) -> io::Error {
        if pty_end(fd) == Some(PtyEnd::Master) {
            // The slave can be opened again without replacing the master.
            Errno::IO.into()
        } else {
            io::ErrorKind::UnexpectedEof.into()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::owned_test_fd;
        use super::*;
        use crate::event::{source::EventSource, Event, InternalEvent, KeyCode};
        use rustix::fd::OwnedFd;
        use rustix::pty::{ioctl_tiocgptpeer, openpt, unlockpt, OpenptFlags};
        use std::{io::Write, time::Duration};

        fn pty() -> io::Result<(OwnedFd, OwnedFd)> {
            let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
            unlockpt(&master)?;
            let slave = ioctl_tiocgptpeer(
                &master,
                OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC,
            )?;
            Ok((master, slave))
        }

        #[test]
        fn only_a_hung_up_slave_turns_eio_into_eof() -> io::Result<()> {
            let (master, slave) = pty()?;
            let slave = owned_test_fd(slave);
            let eio = || io::Error::from(Errno::IO);
            assert_eq!(
                input_error(&slave, eio(), false).raw_os_error(),
                eio().raw_os_error()
            );
            drop(master);
            for reported_hangup in [false, true] {
                assert_eq!(
                    input_error(&slave, eio(), reported_hangup).kind(),
                    io::ErrorKind::UnexpectedEof
                );
            }
            assert_eq!(
                input_error(&slave, Errno::ACCESS.into(), true).kind(),
                io::ErrorKind::PermissionDenied
            );
            let (master, slave) = pty()?;
            let master = owned_test_fd(master);
            drop(slave);
            assert_eq!(
                input_error(&master, eio(), true).raw_os_error(),
                eio().raw_os_error()
            );
            Ok(())
        }

        #[test]
        fn pty_master_still_reads_after_slave_reopens() -> io::Result<()> {
            let (master, slave) = pty()?;
            let reopened_from = master.try_clone()?;
            let mut source =
                super::super::UnixInternalEventSource::from_file_descriptor(owned_test_fd(master))?;
            drop(slave);
            let deadline = Some(Duration::from_secs(1));
            assert_eq!(
                source.try_read(deadline).unwrap_err().raw_os_error(),
                Some(Errno::IO.raw_os_error())
            );
            let slave = ioctl_tiocgptpeer(
                &reopened_from,
                OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC,
            )?;
            std::fs::File::from(slave).write_all(b"x")?;
            assert_eq!(
                source.try_read(deadline)?,
                Some(InternalEvent::Event(Event::Key(KeyCode::Char('x').into())))
            );
            Ok(())
        }
    }
}
