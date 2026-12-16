//! Bounded daemon notifications over Unix datagram sockets.

/// The socket a systemd `Type=notify` unit waits on for this process's readiness.
fn socket() -> Option<std::ffi::OsString> {
    std::env::var_os("NOTIFY_SOCKET").filter(|path| !path.is_empty())
}

/// Whether systemd expects readiness from this process, which must stay its main PID.
pub(crate) fn requested() -> bool {
    socket().is_some()
}

pub(crate) async fn send(message: impl AsRef<[u8]> + Send + 'static) -> std::io::Result<()> {
    let Some(destination) = socket() else {
        return Ok(());
    };
    tokio::task::spawn_blocking(move || {
        let socket = std::os::unix::net::UnixDatagram::unbound()?;
        #[cfg(target_os = "linux")]
        crate::process::platform::connect_systemd_socket(&socket, &destination)?;
        #[cfg(not(target_os = "linux"))]
        socket.connect(&destination)?;
        socket.set_write_timeout(Some(std::time::Duration::from_secs(1)))?;
        socket.send(message.as_ref()).map(|_| ())
    })
    .await
    .map_err(std::io::Error::other)?
}
