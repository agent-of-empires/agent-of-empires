//! A private SSH Unix-socket forward. No TCP listener or remote daemon startup.
use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::{Child, Command};

use crate::daemon::{transport::UnixTransport, DaemonClientError, DaemonEndpoint};

const DISCOVER_SOCKET: &str = "p=\"${XDG_CONFIG_HOME:-$HOME/.config}/agent-of-empires/daemon/api.sock\"; test -S \"$p\" && printf '%s\\n' \"$p\"";

fn socket_path(raw: &str) -> Result<PathBuf> {
    let path = PathBuf::from(raw.trim_end_matches('\n'));
    anyhow::ensure!(
        path.is_absolute()
            && path
                .to_str()
                .is_some_and(|p| !p.contains(|c: char| c.is_control() || c == ':')),
        "invalid remote socket path; provide an absolute path without colons or control characters"
    );
    Ok(path)
}

fn forward_spec(local: &Path, remote: &Path) -> Result<String> {
    let local = local.to_str().context("local socket path must be UTF-8")?;
    let remote = remote
        .to_str()
        .context("remote socket path must be UTF-8")?;
    socket_path(local)?;
    socket_path(remote)?;
    Ok(format!("{local}:{remote}"))
}

fn verify_ssh_peer(
    stream: &tokio::net::UnixStream,
    _: Option<u32>,
) -> Result<(), DaemonClientError> {
    let uid = crate::process::unix_peer_uid(stream).map_err(|_| DaemonClientError::PeerIdentity)?;
    if uid != nix::unistd::Uid::effective().as_raw() {
        return Err(DaemonClientError::PeerIdentity);
    }
    Ok(())
}

struct Tunnel {
    child: Child,
    endpoint: DaemonEndpoint,
    _directory: tempfile::TempDir,
}

impl Tunnel {
    async fn supervise(self, client: impl std::future::Future<Output = Result<()>>) -> Result<()> {
        let mut tunnel = self;
        let result = tokio::select! {
            result = client => result,
            status = tunnel.child.wait() => {
                let status = status?;
                Err(anyhow::anyhow!("SSH connection closed ({status}); unsent input was not replayed"))
            }
        };
        let _ = tunnel.child.kill().await;
        let _ = tunnel.child.wait().await;
        result
    }

    async fn open(host: &str, remote: Option<&Path>) -> Result<Self> {
        let remote = match remote {
            Some(path) => socket_path(path.to_str().context("remote path must be UTF-8")?)?,
            None => {
                let output = tokio::time::timeout(
                    Duration::from_secs(60),
                    Command::new("ssh")
                        .args(["-T", "--", host, DISCOVER_SOCKET])
                        .stdin(Stdio::null())
                        .stderr(Stdio::inherit())
                        .kill_on_drop(true)
                        .output(),
                )
                .await
                .context("SSH socket discovery timed out")??;
                anyhow::ensure!(
                    output.status.success(),
                    "SSH socket discovery failed; start AoE on the host or specify --remote-socket"
                );
                anyhow::ensure!(
                    output.stdout.len() <= 4096,
                    "unexpected SSH socket discovery response"
                );
                socket_path(
                    std::str::from_utf8(&output.stdout)
                        .context("remote socket path is not UTF-8")?,
                )?
            }
        };
        let directory = tempfile::Builder::new().prefix("aoe-ssh-").tempdir()?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
        let socket = directory.path().join("api.sock");
        anyhow::ensure!(
            socket.as_os_str().len() < 104,
            "temporary directory is too long for an SSH Unix socket; use a shorter TMPDIR"
        );
        // A shared master would outlive this child and retain its forwarding.
        let mut child = Command::new("ssh")
            .args([
                "-N",
                "-T",
                "-S",
                "none",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-L",
            ])
            .arg(forward_spec(&socket, &remote)?)
            .args(["--", host])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("could not start SSH")?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!(
                    "SSH forward exited ({status}); no local or remote daemon was started"
                );
            }
            if socket.exists() {
                break;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "SSH forward did not become ready"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let endpoint =
            DaemonEndpoint::local_unix(UnixTransport::new(socket, verify_ssh_peer), None);
        Ok(Self {
            child,
            endpoint,
            _directory: directory,
        })
    }
}

pub(super) async fn run(host: &str, socket: Option<&Path>) -> Result<()> {
    use std::io::IsTerminal;
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "aoe --remote needs an interactive terminal"
    );
    let tunnel = Tunnel::open(host, socket).await?;
    let endpoint = tunnel.endpoint.clone();
    tunnel
        .supervise(super::remote_home::run_standalone(endpoint))
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_fixture_child() {
        let Some(spec) = std::env::var_os("AOE_SSH_FIXTURE_FORWARD") else {
            return;
        };
        let spec = spec.to_str().unwrap();
        let (local, _) = spec.split_once(':').unwrap();
        let listener = std::os::unix::net::UnixListener::bind(local).unwrap();
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        stream.write_all(&byte).unwrap();
        // Remain owned by the supervisor until its explicit shutdown.
        let mut eof = [0];
        let _ = stream.read(&mut eof);
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn tunnel_owns_its_private_forward_and_reaps_ssh_on_exit() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let fixture = tempfile::tempdir().unwrap();
        let ssh = fixture.path().join("ssh");
        std::fs::write(&ssh, "#!/bin/sh\nprivate=no\nwhile [ $# -gt 0 ]; do\n if [ \"$1\" = -S ]; then\n  shift\n  [ \"$1\" = none ] || exit 1\n  private=yes\n fi\n if [ \"$1\" = -L ]; then\n  [ \"$private\" = yes ] || exit 1\n  shift\n  export AOE_SSH_FIXTURE_FORWARD=\"$1\"\n  exec \"$AOE_SSH_FIXTURE_BIN\" --exact tui::ssh_remote::tests::ssh_fixture_child --nocapture\n fi\n shift\ndone\nprintf '%s\\n' /fixture/daemon/api.sock\n").unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let binary = std::env::current_exe().unwrap();
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("PATH", fixture.path().to_str().unwrap()),
            ("AOE_SSH_FIXTURE_BIN", binary.to_str().unwrap()),
        ]);
        let tunnel = Tunnel::open("fixture-host", None).await.unwrap();
        let pid = nix::unistd::Pid::from_raw(tunnel.child.id().unwrap() as i32);
        let path = tunnel.endpoint.unix_path().unwrap().to_owned();
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let mut stream = tunnel
            .endpoint
            .unix_transport()
            .unwrap()
            .connect(None)
            .await
            .unwrap();
        stream.write_all(b"x").await.unwrap();
        let mut byte = [0];
        stream.read_exact(&mut byte).await.unwrap();
        assert_eq!(byte, *b"x");
        tunnel.supervise(async { Ok(()) }).await.unwrap();
        assert_eq!(
            nix::sys::wait::waitpid(pid, Some(nix::sys::wait::WaitPidFlag::WNOHANG)).unwrap_err(),
            nix::errno::Errno::ECHILD
        );
        assert!(!path.exists());
    }

    #[test]
    fn socket_discovery_rejects_banners_relative_paths_and_forward_injection() {
        assert_eq!(
            socket_path("/home/user/.config/agent-of-empires/daemon/api.sock\n").unwrap(),
            PathBuf::from("/home/user/.config/agent-of-empires/daemon/api.sock")
        );
        for raw in [
            "relative",
            "welcome\n/tmp/api.sock",
            "/tmp/a:1234",
            "/tmp/\x1b/socket",
            "",
        ] {
            assert!(socket_path(raw).is_err(), "{raw:?}");
        }
        assert_eq!(
            forward_spec(
                Path::new("/tmp/private/api.sock"),
                Path::new("/home/a b/api.sock")
            )
            .unwrap(),
            "/tmp/private/api.sock:/home/a b/api.sock"
        );
    }
}
