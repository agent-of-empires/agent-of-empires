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
    master: PathBuf,
    remote: PathBuf,
    remote_clipboard: PathBuf,
    clipboard: Option<(
        super::ssh_clipboard::Bridge,
        super::ssh_clipboard::ClipboardGate,
    )>,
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

    async fn open(host: &str, remote: Option<&Path>, full: bool) -> Result<Self> {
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
        let master = directory.path().join("control.sock");
        let remote_clipboard = remote.with_file_name(format!(
            "c-{}.sock",
            &uuid::Uuid::new_v4().simple().to_string()[..16]
        ));
        let local_clipboard = directory.path().join("clipboard.sock");
        let clipboard = if full {
            Some(super::ssh_clipboard::bind(&local_clipboard)?)
        } else {
            None
        };
        anyhow::ensure!(
            socket.as_os_str().len() < 104,
            "temporary directory is too long for an SSH Unix socket; use a shorter TMPDIR"
        );
        let mut command = Command::new("ssh");
        // Full mode owns a private master; it never borrows the user's persistent master.
        if full {
            anyhow::ensure!(
                remote_clipboard.as_os_str().len() < 104,
                "remote daemon directory is too long for the clipboard socket"
            );
            command
                .args(["-M", "-S"])
                .arg(&master)
                .args(["-o", "ControlPersist=no", "-R"])
                .arg(forward_spec(&remote_clipboard, &local_clipboard)?);
        } else {
            command.args(["-S", "none"]);
        }
        let mut child = command
            .args([
                "-N",
                "-T",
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
            if socket.exists() && (!full || master.exists()) {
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
            master,
            remote,
            remote_clipboard,
            clipboard,
        })
    }
}

fn host_command(binary: Option<&Path>, clipboard: &Path, socket: &Path) -> Result<String> {
    let quote = |path: &Path| -> Result<String> {
        let raw = path.to_str().context("host path must be UTF-8")?;
        anyhow::ensure!(
            !raw.is_empty() && !raw.chars().any(char::is_control),
            "invalid host binary path"
        );
        Ok(crate::session::environment::shell_escape(raw))
    };
    let choose = match binary {
        Some(binary) => format!("p={};", quote(binary)?),
        None => "if [ -x \"$HOME/.local/lib/aoe-remote/aoe\" ]; then p=\"$HOME/.local/lib/aoe-remote/aoe\"; else p=$(command -v aoe) || exit 127; fi;".into(),
    };
    Ok(format!("c={}; trap 'rm -f -- \"$c\"' EXIT HUP INT TERM; {choose} v=$(\"$p\" __ssh-ui-version) || {{ printf '%s\\n' 'Install the matching AoE remote UI helper on this host or use --remote-picker' >&2; exit 1; }}; if [ \"$v\" != aoe-ssh-ui-v1 ]; then printf '%s\\n' 'Install the matching AoE remote UI helper on this host or use --remote-picker' >&2; exit 1; fi; \"$p\" __ssh-ui \"$c\" {}", quote(clipboard)?, quote(socket)?))
}

pub(super) async fn run(
    host: &str,
    socket: Option<&Path>,
    binary: Option<&Path>,
    picker: bool,
) -> Result<()> {
    use std::io::IsTerminal;
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "aoe --remote needs an interactive terminal"
    );
    let mut tunnel = Tunnel::open(host, socket, !picker).await?;
    if picker {
        let endpoint = tunnel.endpoint.clone();
        return tunnel
            .supervise(super::remote_home::run_standalone(endpoint))
            .await;
    }
    let (bridge, gate) = tunnel.clipboard.take().expect("full mode clipboard");
    let mut command = Command::new("ssh");
    command
        .args(["-tt", "-S"])
        .arg(&tunnel.master)
        .args([
            "-o",
            "ControlMaster=no",
            "-o",
            "BatchMode=yes",
            "-o",
            "ProxyCommand=false",
            "--",
            host,
        ])
        .arg(host_command(
            binary,
            &tunnel.remote_clipboard,
            &tunnel.remote,
        )?);
    tunnel
        .supervise(async move {
            tokio::select! {
                result = super::ssh_pty::run(command, gate) => result,
                result = bridge.run() => { result?; anyhow::bail!("local clipboard bridge closed") }
            }
        })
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
        let tunnel = Tunnel::open("fixture-host", None, false).await.unwrap();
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

    #[test]
    fn host_command_quotes_paths_and_requires_a_matching_helper_protocol() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("aoe ' helper");
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&binary, "#!/bin/sh\nif [ \"$1\" = __ssh-ui-version ]; then echo aoe-ssh-ui-v1; else printf '%s\\n' \"$@\"; fi\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let clipboard = directory.path().join("clipboard ' socket");
        let socket = directory.path().join("daemon socket");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(host_command(Some(&binary), &clipboard, &socket).unwrap())
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("__ssh-ui\n{}\n{}\n", clipboard.display(), socket.display())
        );
        assert!(host_command(Some(Path::new("/tmp/x\ncommand")), &clipboard, &socket).is_err());
    }
}
