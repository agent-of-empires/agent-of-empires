use std::fs::File;
use std::io;
use std::time::{Duration, Instant};

pub(crate) fn private_terminal() -> (File, File) {
    use std::os::fd::{AsRawFd, FromRawFd};
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: both initialized descriptors are exclusively owned below.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    // SAFETY: openpty returned two distinct owned descriptors.
    let master = unsafe { File::from_raw_fd(master) };
    // SAFETY: ownership of this second descriptor has not been transferred.
    let slave = unsafe { File::from_raw_fd(slave) };
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr initializes settings on success.
    assert_eq!(
        unsafe { libc::tcgetattr(slave.as_raw_fd(), settings.as_mut_ptr()) },
        0
    );
    // SAFETY: tcgetattr above succeeded.
    let mut settings = unsafe { settings.assume_init() };
    // SAFETY: these settings and the isolated PTY belong only to this test.
    unsafe { libc::cfmakeraw(&mut settings) };
    // SAFETY: no other thread changes this test's terminal settings.
    assert_eq!(
        unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &settings) },
        0
    );
    for file in [&master, &slave] {
        // SAFETY: both descriptors are valid and private to this test.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0);
        // SAFETY: this does not alter any process stdout description.
        assert_eq!(
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) },
            0
        );
        // SAFETY: neither private PTY endpoint may survive an unrelated child exec.
        assert_eq!(
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    (master, slave)
}

pub(crate) fn drain_terminal(master: &mut File, bytes: &mut Vec<u8>) {
    use std::io::Read;
    let mut scratch = [0; 4096];
    loop {
        match master.read(&mut scratch) {
            Ok(0) => panic!("private terminal closed"),
            Ok(count) => bytes.extend_from_slice(&scratch[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => panic!("drain private terminal: {error}"),
        }
    }
}

pub(crate) fn read_terminal_until(master: &mut File, bytes: &mut Vec<u8>, needle: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !bytes.windows(needle.len()).any(|window| window == needle) {
        assert!(
            Instant::now() < deadline,
            "expected terminal bytes did not arrive"
        );
        drain_terminal(master, bytes);
        std::thread::yield_now();
    }
}
