//! Byte-preserving SSH terminal relay with local clipboard gesture handling.

use anyhow::{Context, Result};
use std::fs::File;
use std::io::{Read, Write};
use tokio::io::{unix::AsyncFd, AsyncWriteExt};
use tokio::process::Command;

use super::ssh_clipboard::ClipboardGate;
use super::ssh_input::{Decoder, Input};

async fn read(file: &AsyncFd<File>, bytes: &mut [u8]) -> std::io::Result<usize> {
    loop {
        let mut ready = file.readable().await?;
        match ready.try_io(|file| {
            let mut inner = file.get_ref();
            inner.read(bytes)
        }) {
            Ok(result) => return result,
            Err(_) => continue,
        }
    }
}

async fn write(file: &AsyncFd<File>, mut bytes: &[u8]) -> std::io::Result<()> {
    while !bytes.is_empty() {
        let mut ready = file.writable().await?;
        match ready.try_io(|file| {
            let mut inner = file.get_ref();
            inner.write(bytes)
        }) {
            Ok(Ok(0)) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(Ok(count)) => bytes = &bytes[count..],
            Ok(Err(error)) => return Err(error),
            Err(_) => continue,
        }
    }
    Ok(())
}

pub(super) async fn run(mut command: Command, clipboard: ClipboardGate) -> Result<()> {
    let (cols, rows) = crossterm::terminal::size()?;
    let (master, slave) = crate::process::terminal_pty(cols, rows)?;
    command
        .stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave);
    let mut child = command
        .kill_on_drop(true)
        .spawn()
        .context("start SSH interface")?;
    // SAFETY: each AsyncFd owns its File; neither descriptor is replaced or closed early.
    let input = unsafe { AsyncFd::register(crate::process::terminal_input()?)? };
    let master = unsafe { AsyncFd::register(master)? };
    let _terminal = super::TerminalGuard::enter(true, false)?;
    let mut resize = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut output = tokio::io::stdout();
    let mut from_host = [0; 16384];
    let mut from_keyboard = [0; 4096];
    let mut decoder = Decoder::default();
    let mut escape_deadline = tokio::time::Instant::now();
    let outcome = loop {
        tokio::select! {
            status = child.wait() => {
                let status = status?;
                // Reaping establishes that no more SSH output can arrive; drain queued bytes.
                loop {
                    let mut file = master.get_ref();
                    match file.read(&mut from_host) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => output.write_all(&from_host[..count]).await?,
                    }
                }
                output.flush().await?;
                break if status.success() { Ok(()) } else { Err(anyhow::anyhow!("SSH interface closed ({status}); input was not replayed")) };
            }
            result = read(&master, &mut from_host) => {
                match result {
                    Ok(0) => break Err(anyhow::anyhow!("SSH terminal closed; input was not replayed")),
                    Ok(count) => { output.write_all(&from_host[..count]).await?; output.flush().await?; }
                    Err(error) if error.raw_os_error() == Some(libc::EIO) => {
                        let status = child.wait().await?;
                        break if status.success() { Ok(()) } else { Err(anyhow::anyhow!("SSH interface closed ({status}); input was not replayed")) };
                    }
                    Err(error) => break Err(error.into()),
                }
            }
            result = read(&input, &mut from_keyboard) => {
                let count = result?;
                if count == 0 { break Ok(()); }
                for action in decoder.push(&from_keyboard[..count]) {
                    match action {
                        Input::Bytes(bytes) => write(&master, &bytes).await?,
                        Input::Image(original) => {
                            if let Err(error) = clipboard.authorize_paste() {
                                tracing::debug!(%error, "clipboard gesture not authorized; preserving terminal input");
                            }
                            write(&master, &original).await?;
                        }
                    }
                }
                escape_deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(25);
            }
            _ = tokio::time::sleep_until(escape_deadline), if decoder.has_pending() => {
                write(&master, &decoder.flush()).await?;
            }
            _ = resize.recv() => {
                let (cols, rows) = crossterm::terminal::size()?;
                crate::process::resize_terminal_pty(master.get_ref(), cols, rows)?;
                if let Some(pid) = child.id() {
                    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), nix::sys::signal::Signal::SIGWINCH);
                }
            }
            _ = terminate.recv() => break Err(anyhow::anyhow!("SSH interface interrupted; input was not replayed")),
        }
    };
    let _ = child.kill().await;
    let _ = child.wait().await;
    outcome
}
