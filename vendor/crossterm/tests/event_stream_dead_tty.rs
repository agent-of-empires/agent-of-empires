#![cfg(all(unix, feature = "event-stream"))]

use std::{
    fs::File,
    io::{self, Write},
    mem::MaybeUninit,
    os::fd::{AsRawFd, FromRawFd},
    task::Poll,
    time::Duration,
};

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyModifiers};
use futures::{poll, StreamExt};

#[tokio::test(flavor = "current_thread")]
async fn event_stream_reports_dead_stdin_and_terminates() -> io::Result<()> {
    let (mut master, mut slave) = (-1, -1);
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "openpty: {}", io::Error::last_os_error());
    let mut controller = unsafe { File::from_raw_fd(master) };
    let slave = unsafe { File::from_raw_fd(slave) };
    let fd = slave.as_raw_fd();
    let mut termios = MaybeUninit::uninit();
    assert_eq!(unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) }, 0);
    let mut termios = unsafe { termios.assume_init() };
    termios.c_lflag |= libc::ICANON;
    termios.c_cc[libc::VEOF] = 4;
    assert_eq!(unsafe { libc::tcsetattr(fd, libc::TCSANOW, &termios) }, 0);
    // This integration test owns its process and does not change the runner's stdin.
    assert_eq!(unsafe { libc::dup2(fd, libc::STDIN_FILENO) }, 0);
    drop(slave);

    let mut stream = EventStream::new();
    controller.write_all(b"\x04q\n")?;
    for code in [KeyCode::Char('q'), KeyCode::Enter] {
        let event = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("canonical input never reached the stream")
            .expect("Ctrl-D must not end a live stream")?;
        assert_eq!(event, Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }
    let mut next = stream.next();
    assert!(matches!(poll!(&mut next), Poll::Pending));
    drop(controller);

    let error = tokio::time::timeout(Duration::from_secs(2), next)
        .await
        .expect("EventStream did not report the closed stdin")
        .expect("EventStream terminated without reporting EOF")
        .expect_err("EventStream unexpectedly yielded an event");
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), stream.next())
            .await
            .expect("EventStream did not terminate after reporting EOF")
            .is_none()
    );
    Ok(())
}
