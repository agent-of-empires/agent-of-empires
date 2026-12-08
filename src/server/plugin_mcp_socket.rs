//! Unix socket serving only the plugin MCP endpoints and the MCP OAuth proxy, bind-mounted
//! into sandboxes.
//!
//! A sandbox reaches it through the `node` forwarder in the same directory, so no network route,
//! bind address or allowed host is involved. The directory is mounted, not the socket, so a
//! socket recreated by a daemon restart shows up in running containers.

/// Where every sandbox container mounts the socket directory, read-only.
pub const CONTAINER_DIR: &str = "/aoe/plugin-mcp";
pub const SOCKET_FILE: &str = "mcp.sock";
pub const FORWARDER_FILE: &str = "forward.mjs";
pub const OAUTH_ROUTE_ARG: &str = "--oauth";
/// The only `Host` the socket router accepts; the forwarder sends it.
#[cfg(target_os = "linux")]
pub const SOCKET_HOST: &str = "aoe-plugin-mcp.invalid";
pub const TOKEN_ENV: &str = "AOE_PLUGIN_MCP_TOKEN";
pub const SESSION_ENV: &str = "AOE_PLUGIN_MCP_SESSION";
pub const HEADERS_ENV: &str = "AOE_PLUGIN_MCP_HEADERS";

pub fn container_socket() -> String {
    format!("{CONTAINER_DIR}/{SOCKET_FILE}")
}

pub fn container_forwarder() -> String {
    format!("{CONTAINER_DIR}/{FORWARDER_FILE}")
}

#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Write;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::fs::{
        DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
    };
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use axum::extract::{Request, State};
    use axum::http::{header, StatusCode};
    use axum::middleware::Next;
    use axum::response::{IntoResponse, Response};
    use tokio::net::UnixListener;

    use super::{CONTAINER_DIR, FORWARDER_FILE, SOCKET_FILE, SOCKET_HOST};
    use crate::containers::{InspectedContainer, VolumeMount};
    use crate::server::daemon_endpoint::SandboxSocket;
    use crate::server::state::AppState;

    pub(crate) const FORWARDER: &str = include_str!("../../assets/plugin-mcp/forward.mjs");
    const DIR_NAME: &str = "plugin-mcp";

    fn host_dir() -> anyhow::Result<PathBuf> {
        Ok(crate::session::get_app_dir()?.join(DIR_NAME))
    }

    /// Opens `dir`, created private to this user if missing, only when it is a real directory
    /// owned by this user that nobody else can write, under the ancestors the daemon socket
    /// directory accepts; later operations go through the handle, so a swapped path cannot
    /// redirect them. Returns the handle with the checked real path: only that path may reach
    /// a container runtime, which would resolve a symlink again at mount time. Never removed:
    /// running containers mount it.
    fn open_dir(dir: &Path) -> std::io::Result<(OwnedFd, PathBuf)> {
        let dir = &real_path(dir)?;
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let refused = |path: &Path, mode: u32, cause: &str, remedy: &str| {
            std::io::Error::other(format!(
                "{} is {cause} (mode {:04o}).\nResolve this by: {remedy}",
                path.display(),
                mode & 0o7777
            ))
        };
        let owner = nix::unistd::geteuid().as_raw();
        for ancestor in dir.ancestors().skip(1) {
            let meta = std::fs::symlink_metadata(ancestor)?;
            if !meta.is_dir()
                || !crate::daemon::host_transport::trusted_ancestor(meta.uid(), meta.mode(), owner)
            {
                return Err(refused(
                    ancestor,
                    meta.mode(),
                    "not a directory only this user or root can write",
                    &format!("chmod go-w {}", ancestor.display()),
                ));
            }
        }
        // O_NOFOLLOW: the path itself must be the directory, not a link to one.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)
            .map_err(|e| {
                std::io::Error::other(format!("{} is not a real directory: {e}", dir.display()))
            })?;
        let meta = file.metadata()?;
        if meta.uid() != owner {
            return Err(refused(
                dir,
                meta.mode(),
                "owned by another user",
                "run as the directory's owner",
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(refused(
                dir,
                meta.mode(),
                "writable by its group or by others",
                &format!("chmod go-w {}", dir.display()),
            ));
        }
        let fd = OwnedFd::from(file);
        let here = anchored(&fd, ".")?;
        if std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))? != *dir {
            return Err(std::io::Error::other(format!(
                "{} changed while it was being checked",
                dir.display()
            )));
        }
        std::fs::set_permissions(here, std::fs::Permissions::from_mode(0o700))?;
        Ok((fd, dir.clone()))
    }

    /// `dir` with every symlink in its parents resolved; the last component stays as named,
    /// so it can never be a link. Symlinks in the user's own configured path
    /// (`/home -> /var/home`, a linked XDG dir) are no attack surface once the real path is
    /// checked and opened through a handle.
    fn real_path(dir: &Path) -> std::io::Result<PathBuf> {
        let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
            return Err(std::io::Error::other(format!(
                "{} has no parent directory",
                dir.display()
            )));
        };
        Ok(std::fs::canonicalize(parent)?.join(name))
    }

    fn anchored(dir: &OwnedFd, child: &str) -> std::io::Result<PathBuf> {
        let base = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        if !base.exists() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        Ok(base.join(child))
    }

    /// Replaces the forwarder through a unique temporary file, so concurrent writers never
    /// trip over each other. Only a daemon that bound the socket writes it.
    fn write_forwarder(dir: &OwnedFd) -> std::io::Result<()> {
        let script = anchored(dir, FORWARDER_FILE)?;
        if std::fs::read(&script).ok().as_deref() == Some(FORWARDER.as_bytes()) {
            return Ok(());
        }
        let mut tmp = tempfile::Builder::new()
            .prefix(".forward.")
            .tempfile_in(anchored(dir, ".")?)?;
        tmp.write_all(FORWARDER.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(&script).map_err(|e| e.error)?;
        Ok(())
    }

    /// The read-only mount every sandbox gets, so a session can use plugin MCP servers no
    /// matter when the daemon starts serving them. Only ensures the directory: any aoe
    /// process builds container configs, and the forwarder belongs to the bound daemon.
    pub(crate) fn sandbox_volume() -> Option<VolumeMount> {
        let prepared = host_dir().and_then(|dir| Ok(open_dir(&dir)?.1));
        match prepared {
            Ok(dir) => Some(VolumeMount {
                host_path: dir.to_string_lossy().into_owned(),
                container_path: CONTAINER_DIR.to_string(),
                read_only: true,
            }),
            Err(error) => {
                tracing::warn!(target: "plugin.mcp", error = %format_args!("{error:#}"),
                    "plugin MCP socket directory unavailable; sandboxes get no plugin MCP mount");
                None
            }
        }
    }

    /// How the session's container reaches the socket. Blocking: asks the container runtime.
    pub(crate) fn sandbox_socket(session_id: &str) -> SandboxSocket {
        let container = crate::containers::DockerContainer::from_session_id(session_id);
        let dir = match host_dir().and_then(|dir| Ok(real_path(&dir)?)) {
            Ok(dir) => dir,
            Err(error) => {
                tracing::warn!(target: "plugin.mcp", session = %session_id, error = %format_args!("{error:#}"),
                    "cannot check the sandbox's plugin MCP socket: app dir unavailable");
                return SandboxSocket::Unchecked;
            }
        };
        // A container missing at launch is a race, not proof it lacks the mount.
        let inspected = match container.inspect() {
            Ok(Some(inspected)) => inspected,
            Ok(None) => {
                tracing::warn!(target: "plugin.mcp", session = %session_id, container = %container.name,
                    "cannot check the sandbox's plugin MCP socket: container not found");
                return SandboxSocket::Unchecked;
            }
            Err(error) => {
                tracing::warn!(target: "plugin.mcp", session = %session_id, container = %container.name, %error,
                    "cannot check the sandbox's plugin MCP socket: inspect failed");
                return SandboxSocket::Unchecked;
            }
        };
        socket_reach(
            &inspected,
            &dir,
            || shares_kernel(&container),
            || {
                probe(
                    &container,
                    &format!("test -x {CONTAINER_DIR} && test -w {CONTAINER_DIR}/{SOCKET_FILE}"),
                )
            },
            || probe(&container, "command -v node"),
        )
    }

    /// The container must mount this daemon's directory, run on the host kernel (a
    /// VM-backed runtime such as Docker Desktop, a Podman machine or Apple Container cannot
    /// connect a host socket) and run as a user who can open the daemon user's private
    /// directory and socket, in an image that has the `node` the forwarder runs on.
    /// `same_kernel`, `user_access` and `has_node` are `None` when that cannot be checked.
    pub(crate) fn socket_reach(
        inspected: &InspectedContainer,
        dir: &Path,
        same_kernel: impl FnOnce() -> Option<bool>,
        user_access: impl FnOnce() -> Option<bool>,
        has_node: impl FnOnce() -> Option<bool>,
    ) -> SandboxSocket {
        let ours = |host: &str| {
            Path::new(host) == dir
                || std::fs::canonicalize(host)
                    .ok()
                    .zip(std::fs::canonicalize(dir).ok())
                    .is_some_and(|(host, dir)| host == dir)
        };
        let mounted = inspected
            .bind_mounts
            .iter()
            .any(|m| m.container_path == CONTAINER_DIR && ours(&m.host_path));
        if !mounted {
            return SandboxSocket::Unmounted;
        }
        if inspected.runtime_handler.is_some() {
            return SandboxSocket::OtherKernel;
        }
        match same_kernel() {
            Some(true) => {}
            Some(false) => return SandboxSocket::OtherKernel,
            None => return SandboxSocket::Unchecked,
        }
        match user_access() {
            Some(true) => {}
            Some(false) => return SandboxSocket::NoAccess,
            None => return SandboxSocket::Unchecked,
        }
        match has_node() {
            Some(true) => SandboxSocket::Reachable,
            Some(false) => SandboxSocket::NoNode,
            None => SandboxSocket::Unchecked,
        }
    }

    /// Runs `script` in the container as its default user: `Some(true)` on exit 0,
    /// `Some(false)` on exit 1, `None` when that cannot be checked (no `sh`, a stopped
    /// container, a timeout).
    fn probe(container: &crate::containers::DockerContainer, script: &str) -> Option<bool> {
        let cmd = ["sh".to_string(), "-c".to_string(), script.to_string()];
        let argv = container.build_exec_argv("", &cmd);
        let (program, args) = argv.split_first()?;
        let mut command = std::process::Command::new(program);
        command
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let out = crate::process::run_with_timeout(&mut command, std::time::Duration::from_secs(5))
            .ok()
            .flatten()?;
        match out.status.code() {
            Some(0) => Some(true),
            Some(1) => Some(false),
            _ => None,
        }
    }

    /// Docker and Podman report no VM in inspect, but a container on another kernel sees
    /// another boot id. `None` when either boot id cannot be read (no `cat`, a stopped
    /// container, a timeout).
    fn shares_kernel(container: &crate::containers::DockerContainer) -> Option<bool> {
        let host = crate::process::boot_id()?;
        let cmd = [
            "cat".to_string(),
            "/proc/sys/kernel/random/boot_id".to_string(),
        ];
        let argv = container.build_exec_argv("", &cmd);
        let (program, args) = argv.split_first()?;
        let mut command = std::process::Command::new(program);
        command
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let out = crate::process::run_with_timeout(&mut command, std::time::Duration::from_secs(5))
            .ok()
            .flatten()
            .filter(|out| out.status.success())?;
        let seen = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!seen.is_empty()).then(|| seen == host.trim())
    }

    pub struct PluginSocket {
        listener: UnixListener,
        dir: OwnedFd,
        inode: (u64, u64),
    }

    /// Binds the socket in the app dir.
    pub(crate) fn bind() -> anyhow::Result<Option<PluginSocket>> {
        bind_in(&host_dir()?)
    }

    /// Binds `dir/mcp.sock` with mode 0600, replacing a stale socket, then writes the
    /// forwarder. `None`, touching nothing, when another process still answers on it.
    pub(crate) fn bind_in(dir: &Path) -> anyhow::Result<Option<PluginSocket>> {
        let (dir, _) = open_dir(dir)?;
        let path = anchored(&dir, SOCKET_FILE)?;
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_socket()
                && std::os::unix::net::UnixStream::connect(&path).is_ok()
            {
                return Ok(None);
            }
            std::fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        let ready = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .and_then(|()| std::fs::symlink_metadata(&path))
            .and_then(|meta| write_forwarder(&dir).map(|()| meta));
        match ready {
            Ok(meta) => Ok(Some(PluginSocket {
                listener,
                dir,
                inode: (meta.dev(), meta.ino()),
            })),
            Err(error) => {
                let _ = std::fs::remove_file(&path);
                Err(error.into())
            }
        }
    }

    /// Serves until the daemon shuts down, then removes the socket if it is still this one.
    pub(crate) async fn serve(state: Arc<AppState>, socket: PluginSocket) {
        let PluginSocket {
            listener,
            dir,
            inode,
        } = socket;
        let shutdown = state.shutdown.clone();
        if let Err(error) = axum::serve(listener, router(state).into_make_service())
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
        {
            tracing::warn!(target: "plugin.mcp", %error, "plugin MCP socket stopped");
        }
        if let Ok(path) = anchored(&dir, SOCKET_FILE) {
            if std::fs::symlink_metadata(&path).is_ok_and(|m| (m.dev(), m.ino()) == inode) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    /// Only `/mcp/plugins/{plugin}/{server}` and `/mcp/oauth/{key_id}`, and only for a live
    /// derived credential of that route kind: no daemon token, no login session, no loopback
    /// trust.
    pub(crate) fn router(state: Arc<AppState>) -> axum::Router {
        axum::Router::new()
            .route(
                "/mcp/plugins/{plugin}/{server}",
                axum::routing::any(crate::server::mcp_plugins::plugin_endpoint),
            )
            .route(
                "/mcp/oauth/{key_id}",
                axum::routing::any(crate::server::mcp_oauth_proxy::proxy_endpoint),
            )
            .fallback(|| async { StatusCode::NOT_FOUND })
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                socket_auth,
            ))
            .with_state(state)
    }

    async fn socket_auth(
        State(state): State<Arc<AppState>>,
        mut request: Request,
        next: Next,
    ) -> Response {
        // CityHall denies these endpoints on every listener, as its TCP gate does.
        if state.cityhall_mode {
            return crate::server::api::cityhall_response();
        }
        let host = request
            .headers()
            .get(header::HOST)
            .and_then(|h| h.to_str().ok());
        if host != Some(SOCKET_HOST) {
            return crate::server::access::access_denied();
        }
        match crate::server::auth::attach_socket_caller(&state, &mut request).await {
            Ok(()) => next.run(request).await,
            Err(StatusCode::UNAUTHORIZED) => (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({
                    "error": "unauthorized",
                    "message": "Invalid or missing MCP socket credential"
                })),
            )
                .into_response(),
            Err(status) => status.into_response(),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::server::session_credential::McpSessionSecret;
        use crate::server::test_helpers::vecs;
        use crate::server::test_support;
        use crate::session::Instance;
        use serde_json::Value;
        use tower::ServiceExt;

        const TOKEN: &str = "socket-test-token";

        #[test]
        fn the_forwarder_refuses_header_injection_and_keeps_serving() {
            use std::io::{BufRead, BufReader, Read, Write};
            use std::os::unix::net::UnixListener;

            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join(FORWARDER_FILE);
            std::fs::write(&script, FORWARDER).unwrap();
            let socket = dir.path().join("s.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap();
                    }
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let id = serde_json::from_slice::<Value>(&body).unwrap()["id"].clone();
                let reply = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}});
                let reply = reply.to_string();
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
                head
            });

            let mut child = match std::process::Command::new("node")
                .arg(&script)
                .args([socket.to_str().unwrap(), "plugin", "server"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
            {
                Ok(child) => child,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(e) => panic!("spawn node: {e}"),
            };
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let mut ask = |message: Value| -> Value {
                writeln!(stdin, "{message}").unwrap();
                let mut line = String::new();
                stdout.read_line(&mut line).unwrap();
                serde_json::from_str(&line)
                    .unwrap_or_else(|_| panic!("the forwarder died or printed {line:?}"))
            };
            let meta = "io.modelcontextprotocol/protocolVersion";
            for (id, params) in [
                (
                    1,
                    serde_json::json!({"_meta": {meta: "2026-07-28\r\nx-evil: 1"}}),
                ),
                (2, serde_json::json!({"_meta": {meta: "2026-07-28"}})),
            ] {
                let reply = ask(serde_json::json!(
                    {"jsonrpc": "2.0", "id": id, "method": "ping", "params": params}
                ));
                assert_eq!(reply["id"], id);
                assert_eq!(reply.get("error").is_some(), id == 1, "{reply}");
            }
            drop(stdin);
            let head = server.join().unwrap();
            child.wait().unwrap();
            assert!(!head.contains("x-evil"), "{head}");
        }

        type Conn = std::os::unix::net::UnixStream;
        type Handler = Box<dyn FnOnce(&mut Conn, &Value) + Send>;

        fn read_request(reader: &mut impl std::io::BufRead) -> (String, Value) {
            let mut head = String::new();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                head.push_str(&line);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; length];
            std::io::Read::read_exact(reader, &mut body).unwrap();
            (head, serde_json::from_slice(&body).unwrap())
        }

        fn fake_endpoint(
            socket: &Path,
            handlers: Vec<Handler>,
        ) -> std::thread::JoinHandle<Vec<(String, Value)>> {
            let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
            std::thread::spawn(move || {
                let mut seen = Vec::new();
                let mut running = Vec::new();
                for handler in handlers {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                    let (head, body) = read_request(&mut reader);
                    seen.push((head, body.clone()));
                    running.push(std::thread::spawn(move || handler(&mut stream, &body)));
                }
                for handler in running {
                    handler.join().unwrap();
                }
                seen
            })
        }

        fn reply(status: &str, extra: &str, kind: &str, body: &str) -> Handler {
            let response = format!(
                "HTTP/1.1 {status}\r\n{extra}content-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            Box::new(move |stream: &mut Conn, _: &Value| {
                let _ = std::io::Write::write_all(stream, response.as_bytes());
            })
        }

        fn answer(extra: &str, result: Value) -> Handler {
            let extra = extra.to_string();
            Box::new(move |stream: &mut Conn, request: &Value| {
                let body =
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                        .to_string();
                reply("200 OK", &extra, "application/json", &body)(stream, request);
            })
        }

        struct Forwarder {
            child: std::process::Child,
            stdin: Option<std::process::ChildStdin>,
            lines: std::sync::mpsc::Receiver<String>,
        }

        impl Forwarder {
            fn spawn(dir: &Path, socket: &Path, key: &str) -> Option<Self> {
                Self::spawn_with(dir, socket, key, FORWARDER, &[])
            }

            fn spawn_with(
                dir: &Path,
                socket: &Path,
                key: &str,
                forwarder: &str,
                env: &[(&str, &str)],
            ) -> Option<Self> {
                use std::io::BufRead;

                let script = dir.join(FORWARDER_FILE);
                std::fs::write(&script, forwarder).unwrap();
                let mut child = match std::process::Command::new("node")
                    .arg(&script)
                    .args([socket.to_str().unwrap(), super::super::OAUTH_ROUTE_ARG, key])
                    .env(super::super::TOKEN_ENV, "derived")
                    .env(super::super::SESSION_ENV, "sess-1")
                    .envs(env.iter().copied())
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                {
                    Ok(child) => child,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                    Err(e) => panic!("spawn node: {e}"),
                };
                let stdout = child.stdout.take().unwrap();
                let (tx, lines) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    for line in std::io::BufReader::new(stdout).lines() {
                        let Ok(line) = line else { break };
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                });
                Some(Self {
                    stdin: child.stdin.take(),
                    child,
                    lines,
                })
            }

            fn send(&mut self, message: Value) {
                use std::io::Write;
                writeln!(self.stdin.as_mut().unwrap(), "{message}").unwrap();
            }

            fn next(&self) -> Value {
                let line = self
                    .lines
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("the forwarder answers in time");
                serde_json::from_str(&line).unwrap()
            }

            fn ask(&mut self, message: Value) -> Value {
                self.send(message);
                self.next()
            }

            fn close(mut self) {
                drop(self.stdin.take());
                self.child.wait().unwrap();
            }
        }

        #[test]
        fn the_forwarder_keeps_the_mcp_session_and_labels_refusals() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("s.sock");
            let version = serde_json::json!({"protocolVersion": "2025-06-18"});
            let long_id = "x".repeat(300);
            let server = fake_endpoint(
                &socket,
                vec![
                    answer("mcp-session-id: upstream-1\r\n", version.clone()),
                    answer("mcp-session-id: stale-2\r\n", serde_json::json!({})),
                    answer("", serde_json::json!({})),
                    answer(&format!("mcp-session-id: {long_id}\r\n"), version.clone()),
                    reply("404 Not Found", "", "text/plain", "Session not found"),
                    answer("mcp-session-id: again-3\r\n", version),
                    reply("404 Not Found", "", "text/plain", "Session not found"),
                    reply(
                        "403 Forbidden",
                        "aoe-mcp-proxy-refusal: 1\r\n",
                        "text/plain; charset=utf-8",
                        "Run `aoe mcp login docs`\u{202e}\u{85}, then restart this session.",
                    ),
                    reply(
                        "500 Internal Server Error",
                        "",
                        "text/plain",
                        "upstream broke\u{200f}",
                    ),
                    reply("404 Not Found", "", "text/plain", "Session not found"),
                    answer(
                        "mcp-session-id: again-4\r\n",
                        serde_json::json!({"protocolVersion": "2025-06-18"}),
                    ),
                    answer("", serde_json::json!({})),
                ],
            );
            let key = "a".repeat(64);
            let Some(mut forwarder) = Forwarder::spawn(dir.path(), &socket, &key) else {
                return;
            };
            let init = serde_json::json!(
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}
            );
            let ping = |id: u32| serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "ping"});
            assert_eq!(
                forwarder.ask(init.clone())["result"]["protocolVersion"],
                "2025-06-18"
            );
            assert!(forwarder.ask(ping(2)).get("error").is_none());
            assert!(forwarder.ask(ping(3)).get("error").is_none());
            assert!(forwarder.ask(init).get("error").is_none());
            let message = |reply: Value| reply["error"]["message"].as_str().unwrap().to_string();
            assert_eq!(
                message(forwarder.ask(ping(4))),
                "The MCP session expired and could not be re-established."
            );
            assert_eq!(
                message(forwarder.ask(ping(5))),
                "Run `aoe mcp login docs` , then restart this session."
            );
            assert_eq!(
                message(forwarder.ask(ping(6))),
                "The MCP server answered HTTP 500."
            );
            assert!(forwarder.ask(ping(7)).get("error").is_none());
            forwarder.close();
            let seen = server.join().unwrap();

            let path = format!("POST /mcp/oauth/{key} HTTP/1.1\r\n");
            let sessions: Vec<Option<String>> = seen
                .iter()
                .map(|(head, _)| {
                    assert!(head.starts_with(&path), "{head}");
                    let lower = head.to_ascii_lowercase();
                    assert!(
                        lower.contains("authorization: bearer derived\r\n"),
                        "{head}"
                    );
                    assert!(lower.contains("x-aoe-session: sess-1\r\n"), "{head}");
                    lower
                        .lines()
                        .find_map(|line| line.strip_prefix("mcp-session-id: "))
                        .map(str::to_owned)
                })
                .collect();
            let want = [
                None,
                Some("upstream-1"),
                Some("upstream-1"),
                None,
                Some(long_id.as_str()),
                None,
                Some("again-3"),
                Some("again-3"),
                Some("again-3"),
                Some("again-3"),
                None,
                Some("again-4"),
            ];
            assert_eq!(
                sessions,
                want.map(|s| s.map(str::to_owned)),
                "never on initialize, kept after a second 404 so the next 404 recovers again"
            );
        }

        #[test]
        fn the_forwarder_reopens_an_expired_session_once_and_retries_the_call() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("s.sock");
            let version = serde_json::json!({"protocolVersion": "2025-06-18"});
            let accepted = || reply("202 Accepted", "", "application/json", "");
            let server = fake_endpoint(
                &socket,
                vec![
                    answer("mcp-session-id: s1\r\n", version.clone()),
                    accepted(),
                    reply("404 Not Found", "", "text/plain", "Session not found"),
                    answer("mcp-session-id: s2\r\n", version),
                    accepted(),
                    answer("", serde_json::json!({"retried": true})),
                    answer("", serde_json::json!({})),
                ],
            );
            let key = "a".repeat(64);
            let Some(mut forwarder) = Forwarder::spawn(dir.path(), &socket, &key) else {
                return;
            };
            let ping = |id: u32| serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "ping"});
            forwarder.send(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            );
            assert_eq!(forwarder.next()["id"], 1);
            forwarder
                .send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
            let retried = forwarder.ask(ping(2));
            assert_eq!(retried["id"], 2, "{retried}");
            assert_eq!(retried["result"]["retried"], true, "{retried}");
            assert!(forwarder.ask(ping(3)).get("error").is_none());
            forwarder.close();
            let seen = server.join().unwrap();

            let session = |head: &str| {
                head.to_ascii_lowercase()
                    .lines()
                    .find_map(|line| line.strip_prefix("mcp-session-id: "))
                    .map(str::to_owned)
            };
            let sessions: Vec<_> = seen.iter().map(|(head, _)| session(head)).collect();
            let want = [
                None,
                Some("s1"),
                Some("s1"),
                None,
                Some("s2"),
                Some("s2"),
                Some("s2"),
            ];
            assert_eq!(sessions, want.map(|s| s.map(str::to_owned)));
            let replayed = &seen[3].1;
            assert_eq!(replayed["method"], "initialize");
            let id = replayed["id"].as_str().expect("a synthetic string id");
            assert!(id.starts_with("aoe-reinit-"), "{id}");
            assert_eq!(seen[4].1["method"], "notifications/initialized");
            assert_eq!(seen[5].1, ping(2));
        }

        #[test]
        fn the_forwarder_reports_an_unrecoverable_expired_session_and_keeps_serving() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("s.sock");
            let version = serde_json::json!({"protocolVersion": "2025-06-18"});
            let server = fake_endpoint(
                &socket,
                vec![
                    answer("mcp-session-id: s1\r\n", version),
                    reply("404 Not Found", "", "text/plain", "Session not found"),
                    reply("500 Internal Server Error", "", "text/plain", "down"),
                    answer("", serde_json::json!({})),
                ],
            );
            let key = "a".repeat(64);
            let Some(mut forwarder) = Forwarder::spawn(dir.path(), &socket, &key) else {
                return;
            };
            let ping = |id: u32| serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "ping"});
            forwarder.send(
                serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
            );
            assert_eq!(forwarder.next()["id"], 1);
            let failed = forwarder.ask(ping(2));
            assert_eq!(
                failed["error"]["message"],
                "The MCP session expired and could not be re-established."
            );
            assert!(forwarder.ask(ping(3)).get("error").is_none());
            forwarder.close();
            server.join().unwrap();
        }

        #[test]
        fn the_forwarder_sends_the_servers_own_x_headers_only() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("s.sock");
            let server = fake_endpoint(&socket, vec![answer("", serde_json::json!({}))]);
            let headers = serde_json::json!({
                "X-Tenant": "acme",
                "X-AoE-Session": "forged",
                "X-Forwarded-For": "198.51.100.7",
                "Cookie": "c=1",
                "X-Evil": "a\r\nx-injected: 1",
            })
            .to_string();
            let Some(mut forwarder) = Forwarder::spawn_with(
                dir.path(),
                &socket,
                &"c".repeat(64),
                FORWARDER,
                &[(super::super::HEADERS_ENV, &headers)],
            ) else {
                return;
            };
            let reply =
                forwarder.ask(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}));
            assert!(reply.get("error").is_none(), "{reply}");
            forwarder.close();
            let seen = server.join().unwrap();
            let head = seen[0].0.to_ascii_lowercase();
            assert!(head.contains("x-tenant: acme\r\n"), "{head}");
            assert!(head.contains("x-aoe-session: sess-1\r\n"), "{head}");
            for refused in [
                "forged",
                "x-forwarded-for",
                "cookie",
                "x-evil",
                "x-injected",
            ] {
                assert!(!head.contains(refused), "{refused}: {head}");
            }
        }

        #[test]
        fn the_forwarder_waits_for_a_silent_reply_once_its_headers_arrived() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("s.sock");
            let silent: Handler = Box::new(|stream: &mut Conn, request: &Value| {
                use std::io::Write;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
                )
                .unwrap();
                stream.flush().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(800));
                let reply =
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": {}});
                write!(stream, "event: message\ndata: {reply}\n\n").unwrap();
            });
            let mute: Handler = Box::new(|_: &mut Conn, _: &Value| {
                std::thread::sleep(std::time::Duration::from_millis(800));
            });
            let server = fake_endpoint(&socket, vec![silent, mute]);
            let short = FORWARDER.replace("const TIMEOUT_MS = 610_000;", "const TIMEOUT_MS = 200;");
            assert_ne!(short, FORWARDER, "the timeout constant moved");
            let Some(mut forwarder) =
                Forwarder::spawn_with(dir.path(), &socket, &"d".repeat(64), &short, &[])
            else {
                return;
            };
            let call =
                |id: u32| serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/list"});
            let streamed = forwarder.ask(call(1));
            assert!(streamed.get("error").is_none(), "{streamed}");
            let unanswered = forwarder.ask(call(2));
            let message = unanswered["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains("timed out"), "{unanswered}");
            forwarder.close();
            server.join().unwrap();
        }

        #[test]
        fn the_forwarder_times_out_a_stalled_json_reply() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("s.sock");
            let stalled: Handler = Box::new(|stream: &mut Conn, _: &Value| {
                use std::io::Write;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 100\r\nconnection: close\r\n\r\n{{\"jsonrpc\":"
                )
                .unwrap();
                stream.flush().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(1500));
            });
            let server = fake_endpoint(&socket, vec![stalled]);
            let short = FORWARDER.replace("const TIMEOUT_MS = 610_000;", "const TIMEOUT_MS = 200;");
            assert_ne!(short, FORWARDER, "the timeout constant moved");
            let Some(mut forwarder) =
                Forwarder::spawn_with(dir.path(), &socket, &"d".repeat(64), &short, &[])
            else {
                return;
            };
            let started = std::time::Instant::now();
            let reply = forwarder
                .ask(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
            assert!(reply.get("error").is_some(), "{reply}");
            assert!(started.elapsed() < std::time::Duration::from_millis(1200));
            forwarder.close();
            server.join().unwrap();
        }

        #[test]
        fn the_forwarder_gives_up_on_an_event_stream_that_goes_silent() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("s.sock");
            let silent: Handler = Box::new(|stream: &mut Conn, _: &Value| {
                use std::io::Write;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n: keepalive\n\n"
                )
                .unwrap();
                stream.flush().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(1500));
            });
            let server = fake_endpoint(&socket, vec![silent]);
            let short = FORWARDER
                .replace("const TIMEOUT_MS = 610_000;", "const TIMEOUT_MS = 200;")
                .replace(
                    "const STREAM_IDLE_MS = 1_800_000;",
                    "const STREAM_IDLE_MS = 300;",
                );
            assert!(
                short.contains("STREAM_IDLE_MS = 300;"),
                "the idle constant moved"
            );
            let Some(mut forwarder) =
                Forwarder::spawn_with(dir.path(), &socket, &"d".repeat(64), &short, &[])
            else {
                return;
            };
            let started = std::time::Instant::now();
            let reply = forwarder
                .ask(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
            assert!(reply.get("error").is_some(), "{reply}");
            assert!(started.elapsed() < std::time::Duration::from_millis(1200));
            forwarder.close();
            server.join().unwrap();
        }

        #[test]
        fn the_forwarder_frees_its_slot_when_the_reply_arrives_on_a_stream_left_open() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("s.sock");
            let (closed_tx, closed_rx) = std::sync::mpsc::channel::<bool>();
            let lingering: Handler = Box::new(move |stream: &mut Conn, request: &Value| {
                use std::io::{Read, Write};
                let reply =
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": {}});
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\nevent: message\ndata: {reply}\n\n"
                )
                .unwrap();
                stream.flush().unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_millis(4000)))
                    .unwrap();
                let mut byte = [0u8; 1];
                let closed = matches!(stream.read(&mut byte), Ok(0));
                closed_tx.send(closed).unwrap();
            });
            let server = fake_endpoint(&socket, vec![lingering]);
            let Some(mut forwarder) = Forwarder::spawn(dir.path(), &socket, &"d".repeat(64)) else {
                return;
            };
            let reply = forwarder
                .ask(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
            assert!(reply.get("error").is_none(), "{reply}");
            assert!(
                closed_rx.recv().unwrap(),
                "the completed stream stays open after its reply"
            );
            let started = std::time::Instant::now();
            forwarder.close();
            assert!(started.elapsed() < std::time::Duration::from_millis(1500));
            server.join().unwrap();
        }

        #[test]
        fn the_forwarder_streams_events_and_answers_server_requests_mid_stream() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("s.sock");
            let (answered_tx, answered_rx) = std::sync::mpsc::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
            let stream: Handler = Box::new(move |stream: &mut Conn, request: &Value| {
                use std::io::Write;
                let event = |value: Value| format!("event: message\ndata: {value}\n\n");
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n{}",
                    event(serde_json::json!(
                        {"jsonrpc": "2.0", "id": "srv-1", "method": "roots/list"}
                    ))
                )
                .unwrap();
                stream.flush().unwrap();
                answered_rx.recv().unwrap();
                write!(
                    stream,
                    "{}",
                    event(serde_json::json!(
                        {"jsonrpc": "2.0", "id": request["id"], "result": {"tools": []}}
                    ))
                )
                .unwrap();
                stream.flush().unwrap();
                let _ = release_rx.recv();
            });
            let accepted: Handler = Box::new(move |stream: &mut Conn, request: &Value| {
                reply("202 Accepted", "", "application/json", "")(stream, request);
                answered_tx.send(()).unwrap();
            });
            let oversized = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{{\"pad\":\"{}\"}}}}",
                "x".repeat(5 * 1024 * 1024)
            );
            let server = fake_endpoint(
                &socket,
                vec![
                    stream,
                    accepted,
                    reply("200 OK", "", "application/json", &oversized),
                ],
            );
            let Some(mut forwarder) = Forwarder::spawn(dir.path(), &socket, &"b".repeat(64)) else {
                let _ = release_tx.send(());
                return;
            };

            forwarder.send(serde_json::json!(
                {"jsonrpc": "2.0", "id": 1, "method": "tools/list"}
            ));
            let asked = forwarder.next();
            assert_eq!(asked["method"], "roots/list", "{asked}");
            let response =
                serde_json::json!({"jsonrpc": "2.0", "id": "srv-1", "result": {"roots": []}});
            forwarder.send(response.clone());
            let answer = forwarder.next();
            assert_eq!(answer["id"], 1, "{answer}");
            assert_eq!(answer["result"]["tools"], serde_json::json!([]));
            release_tx.send(()).unwrap();

            let refused = forwarder.ask(serde_json::json!(
                {"jsonrpc": "2.0", "id": 3, "method": "tools/list"}
            ));
            let message = refused["error"]["message"].as_str().unwrap_or_default();
            assert!(message.contains("4 MiB"), "{refused}");
            forwarder.close();
            let seen = server.join().unwrap();
            assert_eq!(
                seen[1].1, response,
                "the agent's answer goes upstream at once"
            );
        }

        /// `/mcp` stays off: the socket serves plugins regardless of `mcp.enabled`.
        fn state(prior: Vec<Instance>, cityhall: bool) -> (Arc<AppState>, Arc<McpSessionSecret>) {
            state_with(prior, cityhall, true)
        }

        fn state_with(
            prior: Vec<Instance>,
            cityhall: bool,
            plugin_endpoints: bool,
        ) -> (Arc<AppState>, Arc<McpSessionSecret>) {
            let dir = tempfile::tempdir().unwrap();
            let secret =
                Arc::new(McpSessionSecret::load_or_generate(&dir.path().join("secret")).unwrap());
            let state = test_support::build_test_app_state_with_policy_configured(
                prior,
                vecs(&["localhost"]),
                Vec::new(),
                Some(TOKEN.to_string()),
                |state| {
                    state.mcp_config.enabled = false;
                    state.mcp_session_secret = plugin_endpoints.then(|| secret.clone());
                    state.mcp_oauth_proxy_secret = Some(secret.clone());
                    state.cityhall_mode = cityhall;
                },
            );
            (state, secret)
        }

        const FIRST_EVENT: &str =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n";
        const SECOND_EVENT: &str =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"done\"}\n\n";

        struct Upstream {
            id: crate::session::mcp::mcp_auth::McpAuthKeyId,
            release: Arc<tokio::sync::Semaphore>,
            authorizations: Arc<std::sync::Mutex<Vec<Option<String>>>>,
        }

        async fn logged_in_upstream() -> Upstream {
            use axum::response::IntoResponse;

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/mcp", listener.local_addr().unwrap());
            let release = Arc::new(tokio::sync::Semaphore::new(0));
            let authorizations = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (gate, seen) = (release.clone(), authorizations.clone());
            let answer = move |headers: axum::http::HeaderMap| {
                let gate = gate.clone();
                seen.lock().unwrap().push(
                    headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned),
                );
                async move {
                    let events = futures_util::stream::unfold(0u8, move |step| {
                        let gate = gate.clone();
                        async move {
                            let event = match step {
                                0 => FIRST_EVENT,
                                1 => {
                                    gate.acquire().await.ok()?.forget();
                                    SECOND_EVENT
                                }
                                _ => return None,
                            };
                            Some((Ok::<_, std::convert::Infallible>(event), step + 1))
                        }
                    });
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        axum::body::Body::from_stream(events),
                    )
                        .into_response()
                }
            };
            let app = axum::Router::new().route("/mcp", axum::routing::any(answer));
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let key = crate::session::mcp::mcp_auth::McpAuthKey::new(
                &crate::session::mcp::mcp_model::McpProvenance::Global,
                None,
                "docs",
                &url,
            )
            .unwrap();
            let id = key.id();
            crate::acp::mcp_oauth_inject::test_support::log_in(
                &crate::session::get_app_dir().unwrap(),
                key,
            );
            Upstream {
                id,
                release,
                authorizations,
            }
        }

        fn oauth_path(id: &crate::session::mcp::mcp_auth::McpAuthKeyId) -> String {
            format!("/mcp/oauth/{}", id.as_str())
        }

        fn isolated_env(temp: &tempfile::TempDir) -> crate::session::test_support::EnvGuard {
            crate::session::test_support::EnvGuard::set(&[
                ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
                ("HOME", temp.path().to_path_buf()),
                ("USERPROFILE", temp.path().to_path_buf()),
            ])
        }

        async fn call(
            app: &axum::Router,
            uri: &str,
            host: Option<&str>,
            bearer: Option<&str>,
            session: Option<&str>,
        ) -> (StatusCode, Value) {
            let mut req = axum::http::Request::builder().method("POST").uri(uri);
            if let Some(host) = host {
                req = req.header(header::HOST, host);
            }
            if let Some(bearer) = bearer {
                req = req.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
            }
            if let Some(session) = session {
                req = req.header("x-aoe-session", session);
            }
            let resp = app
                .clone()
                .oneshot(req.body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
        }

        /// Gating runs against the live registry, so the env and registry are isolated.
        #[tokio::test]
        #[serial_test::serial]
        async fn socket_router_serves_only_live_derived_credentials_on_plugin_paths() {
            let temp = tempfile::tempdir().unwrap();
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            let _env = crate::session::test_support::EnvGuard::set(&[
                ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
                ("HOME", temp.path().to_path_buf()),
                ("USERPROFILE", temp.path().to_path_buf()),
            ]);
            let worker = r#"["sleep", "600"]"#;
            crate::plugin::install_test_plugin(
                "acme.serve",
                26,
                &["runtime.worker", "mcp.serve"],
                worker,
            );
            crate::plugin::install_test_plugin("acme.plain", 20, &["runtime.worker"], worker);
            crate::plugin::reload_registry();

            let live = Instance::new("live", "/repo");
            let id = live.id.clone();
            let other = Instance::new("other", "/repo");
            let other_id = other.id.clone();
            let mut trashed = Instance::new("trashed", "/repo");
            trashed.trash();
            let trashed_id = trashed.id.clone();
            let (state, secret) = state(vec![live.clone(), other, trashed], false);
            let app = router(state);
            let derived =
                |p: &str, s: &str, id: &str| secret.plugin_server_credential_for(p, s, id);
            let endpoint = "/mcp/plugins/acme.serve/srv";
            let host = Some(SOCKET_HOST);
            let ok = Some(derived("acme.serve", "srv", &id));

            // (case, uri, host, bearer, session, status)
            type Case<'a> = (
                &'a str,
                &'a str,
                Option<&'a str>,
                Option<String>,
                Option<&'a str>,
                StatusCode,
            );
            let cases: Vec<Case> = vec![
                // Gating passed; this test state runs no plugin host.
                (
                    "derived credential",
                    endpoint,
                    host,
                    ok.clone(),
                    Some(&id),
                    StatusCode::SERVICE_UNAVAILABLE,
                ),
                (
                    "plugin without mcp.serve",
                    "/mcp/plugins/acme.plain/srv",
                    host,
                    Some(derived("acme.plain", "srv", &id)),
                    Some(&id),
                    StatusCode::NOT_FOUND,
                ),
                (
                    "other host",
                    endpoint,
                    Some("localhost"),
                    ok.clone(),
                    Some(&id),
                    StatusCode::FORBIDDEN,
                ),
                (
                    "no host",
                    endpoint,
                    None,
                    ok.clone(),
                    Some(&id),
                    StatusCode::FORBIDDEN,
                ),
                (
                    "no credential",
                    endpoint,
                    host,
                    None,
                    None,
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "daemon token",
                    endpoint,
                    host,
                    Some(TOKEN.into()),
                    None,
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "plain session credential",
                    endpoint,
                    host,
                    Some(secret.credential_for(&id)),
                    Some(&id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "derived without session header",
                    endpoint,
                    host,
                    ok.clone(),
                    None,
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "other server",
                    "/mcp/plugins/acme.serve/other",
                    host,
                    ok.clone(),
                    Some(&id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "other plugin",
                    "/mcp/plugins/acme.plain/srv",
                    host,
                    ok.clone(),
                    Some(&id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "other session header",
                    endpoint,
                    host,
                    ok.clone(),
                    Some(&other_id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "trashed session",
                    endpoint,
                    host,
                    Some(derived("acme.serve", "srv", &trashed_id)),
                    Some(&trashed_id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "third path segment",
                    "/mcp/plugins/acme.serve/srv/x",
                    host,
                    ok.clone(),
                    Some(&id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "mcp root",
                    "/mcp",
                    host,
                    Some(secret.credential_for(&id)),
                    Some(&id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "rest api",
                    "/api/sessions",
                    host,
                    Some(TOKEN.into()),
                    None,
                    StatusCode::UNAUTHORIZED,
                ),
            ];
            for (case, uri, host, bearer, session, want) in cases {
                let (status, body) = call(&app, uri, host, bearer.as_deref(), session).await;
                assert_eq!(status, want, "{case}: {body}");
            }

            // CityHall denies plugin endpoints everywhere, a valid credential included.
            let (state, secret) = self::state(vec![live], true);
            let cred = secret.plugin_server_credential_for("acme.serve", "srv", &id);
            let (status, body) = call(&router(state), endpoint, host, Some(&cred), Some(&id)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "cityhall: {body}");
            assert_eq!(body["error"], "cityhall_mode");
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn socket_serves_the_oauth_route_with_its_credential_only() {
            let temp = tempfile::tempdir().unwrap();
            let _env = isolated_env(&temp);
            let upstream = logged_in_upstream().await;
            upstream.release.add_permits(64);
            let other_key = crate::session::mcp::mcp_auth::McpAuthKey::new(
                &crate::session::mcp::mcp_model::McpProvenance::Global,
                None,
                "wiki",
                "https://wiki.example.com/mcp",
            )
            .unwrap()
            .id();

            let live = Instance::new("live", "/repo");
            let id = live.id.clone();
            let other = Instance::new("other", "/repo");
            let other_id = other.id.clone();
            let mut trashed = Instance::new("trashed", "/repo");
            trashed.trash();
            let trashed_id = trashed.id.clone();
            let (state, secret) = state(vec![live.clone(), other, trashed], false);
            let app = router(state);
            let path = oauth_path(&upstream.id);
            let host = Some(SOCKET_HOST);
            let ok = Some(secret.oauth_proxy_credential_for(&id, &upstream.id));

            type Case<'a> = (
                &'a str,
                String,
                Option<&'a str>,
                Option<String>,
                Option<&'a str>,
                StatusCode,
            );
            let cases: Vec<Case> = vec![
                (
                    "derived credential",
                    path.clone(),
                    host,
                    ok.clone(),
                    Some(&id),
                    StatusCode::OK,
                ),
                (
                    "other host",
                    path.clone(),
                    Some("localhost"),
                    ok.clone(),
                    Some(&id),
                    StatusCode::FORBIDDEN,
                ),
                (
                    "no credential",
                    path.clone(),
                    host,
                    None,
                    None,
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "daemon token",
                    path.clone(),
                    host,
                    Some(TOKEN.into()),
                    None,
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "plain session credential",
                    path.clone(),
                    host,
                    Some(secret.credential_for(&id)),
                    Some(&id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "derived without session header",
                    path.clone(),
                    host,
                    ok.clone(),
                    None,
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "other session header",
                    path.clone(),
                    host,
                    ok.clone(),
                    Some(&other_id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "other key",
                    oauth_path(&other_key),
                    host,
                    ok.clone(),
                    Some(&id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "trashed session",
                    path.clone(),
                    host,
                    Some(secret.oauth_proxy_credential_for(&trashed_id, &upstream.id)),
                    Some(&trashed_id),
                    StatusCode::UNAUTHORIZED,
                ),
                (
                    "trailing segment",
                    format!("{path}/x"),
                    host,
                    ok.clone(),
                    Some(&id),
                    StatusCode::UNAUTHORIZED,
                ),
            ];
            for (case, uri, host, bearer, session, want) in cases {
                let (status, body) = call(&app, &uri, host, bearer.as_deref(), session).await;
                assert_eq!(status, want, "{case}: {body}");
            }
            assert_eq!(
                *upstream.authorizations.lock().unwrap(),
                [Some(format!(
                    "Bearer {}",
                    crate::acp::mcp_oauth_inject::test_support::ACCESS_TOKEN
                ))],
                "only the derived credential reaches the upstream, with the stored token"
            );

            let (state, secret) = self::state(vec![live], true);
            let cred = secret.oauth_proxy_credential_for(&id, &upstream.id);
            let (status, body) = call(&router(state), &path, host, Some(&cred), Some(&id)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "cityhall: {body}");
            assert_eq!(body["error"], "cityhall_mode");
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn plugin_credential_cannot_open_the_oauth_route_on_the_socket() {
            let temp = tempfile::tempdir().unwrap();
            let _env = isolated_env(&temp);
            let _reload = crate::plugin::ReloadRegistryOnDrop;
            crate::plugin::install_test_plugin(
                "acme.serve",
                26,
                &["runtime.worker", "mcp.serve"],
                r#"["sleep", "600"]"#,
            );
            crate::plugin::reload_registry();
            let upstream = logged_in_upstream().await;
            upstream.release.add_permits(64);
            let live = Instance::new("live", "/repo");
            let id = live.id.clone();
            let (state, secret) = state(vec![live], false);
            let app = router(state);
            let key = upstream.id.as_str();
            let plugin = |p: &str, s: &str| secret.plugin_server_credential_for(p, s, &id);
            let oauth = secret.oauth_proxy_credential_for(&id, &upstream.id);
            let host = Some(SOCKET_HOST);

            for (case, uri, bearer) in [
                (
                    "plugin credential on the oauth route",
                    oauth_path(&upstream.id),
                    plugin("acme.serve", "docs"),
                ),
                (
                    "plugin credential named after the key",
                    oauth_path(&upstream.id),
                    plugin("oauth", key),
                ),
                (
                    "oauth credential on a plugin route",
                    "/mcp/plugins/acme.serve/docs".to_string(),
                    oauth.clone(),
                ),
                (
                    "oauth credential on a plugin route named after the key",
                    format!("/mcp/plugins/acme.serve/{key}"),
                    oauth.clone(),
                ),
            ] {
                let (status, body) = call(&app, &uri, host, Some(&bearer), Some(&id)).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{case}: {body}");
            }
            assert!(upstream.authorizations.lock().unwrap().is_empty());
            let (status, _) = call(
                &app,
                "/mcp/plugins/acme.serve/docs",
                host,
                Some(&plugin("acme.serve", "docs")),
                Some(&id),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "the plugin credential still opens its own route"
            );
            let (status, body) = call(
                &app,
                &oauth_path(&upstream.id),
                host,
                Some(&oauth),
                Some(&id),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::OK,
                "the oauth credential still opens its own route: {body}"
            );
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn default_socket_serves_the_oauth_route_but_no_plugin_route() {
            let temp = tempfile::tempdir().unwrap();
            let _env = isolated_env(&temp);
            let upstream = logged_in_upstream().await;
            upstream.release.add_permits(64);
            let live = Instance::new("live", "/repo");
            let id = live.id.clone();
            let (state, secret) = state_with(vec![live], false, false);
            let app = router(state);
            let host = Some(SOCKET_HOST);

            let oauth = secret.oauth_proxy_credential_for(&id, &upstream.id);
            let (status, body) = call(
                &app,
                &oauth_path(&upstream.id),
                host,
                Some(&oauth),
                Some(&id),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let plugin = secret.plugin_server_credential_for("acme.serve", "docs", &id);
            for bearer in [Some(plugin.as_str()), None] {
                let (status, body) = call(
                    &app,
                    "/mcp/plugins/acme.serve/docs",
                    host,
                    bearer,
                    Some(&id),
                )
                .await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{bearer:?}: {body}");
            }
        }

        #[tokio::test]
        #[serial_test::serial]
        async fn socket_streams_sse_from_the_upstream() {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let temp = tempfile::tempdir().unwrap();
            let _env = isolated_env(&temp);
            let upstream = logged_in_upstream().await;
            let live = Instance::new("live", "/repo");
            let id = live.id.clone();
            let (state, secret) = state_with(vec![live], false, false);
            let dir = temp.path().join("socket");
            let socket = bind_in(&dir).unwrap().expect("a fresh directory binds");
            let served = tokio::spawn(serve(state.clone(), socket));

            let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
            let request = format!(
                "POST {} HTTP/1.1\r\nhost: {SOCKET_HOST}\r\nauthorization: Bearer {}\r\nx-aoe-session: {id}\r\ncontent-type: application/json\r\naccept: application/json, text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                oauth_path(&upstream.id),
                secret.oauth_proxy_credential_for(&id, &upstream.id),
                body.len()
            );
            let mut stream = tokio::net::UnixStream::connect(dir.join(SOCKET_FILE))
                .await
                .unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut seen = Vec::new();
            let first = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let mut chunk = [0u8; 4096];
                while !String::from_utf8_lossy(&seen).contains(FIRST_EVENT) {
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert_ne!(n, 0, "closed early: {}", String::from_utf8_lossy(&seen));
                    seen.extend_from_slice(&chunk[..n]);
                }
            })
            .await;
            let text = String::from_utf8_lossy(&seen).into_owned();
            assert!(first.is_ok(), "the first event is streamed: {text}");
            assert!(text.starts_with("HTTP/1.1 200"), "{text}");
            assert!(!text.contains(SECOND_EVENT), "{text}");

            upstream.release.add_permits(1);
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                stream.read_to_end(&mut seen),
            )
            .await
            .expect("the stream ends after the second event")
            .unwrap();
            let text = String::from_utf8_lossy(&seen);
            assert!(text.contains(SECOND_EVENT), "{text}");

            state.shutdown.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(10), served)
                .await
                .expect("serve stops on shutdown")
                .unwrap();
        }

        #[tokio::test]
        async fn bind_is_private_replaces_a_stale_socket_and_spares_a_live_one() {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join("plugin-mcp");
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

            let first = bind_in(&dir).unwrap().expect("a fresh directory binds");
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join(SOCKET_FILE)), 0o600);
            assert_eq!(
                std::fs::read_to_string(dir.join(FORWARDER_FILE)).unwrap(),
                FORWARDER
            );
            assert!(
                bind_in(&dir).unwrap().is_none(),
                "a socket that still answers is left alone"
            );

            // Dropping the listener leaves the file behind, like a crashed daemon.
            drop(first);
            assert!(dir.join(SOCKET_FILE).exists());
            std::fs::write(dir.join(FORWARDER_FILE), "stale").unwrap();
            let second = bind_in(&dir).unwrap().expect("a stale socket is replaced");
            assert_eq!(
                std::fs::read_to_string(dir.join(FORWARDER_FILE)).unwrap(),
                FORWARDER,
                "the forwarder is rewritten"
            );

            let (state, _) = state(Vec::new(), false);
            let task = tokio::spawn(serve(state.clone(), second));
            state.shutdown.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(10), task)
                .await
                .expect("serve stops on shutdown")
                .unwrap();
            assert!(
                !dir.join(SOCKET_FILE).exists(),
                "shutdown removes the socket"
            );
            assert!(
                dir.join(FORWARDER_FILE).exists(),
                "the mounted directory stays"
            );
        }

        #[test]
        fn reach_needs_this_daemons_mount_on_the_same_kernel() {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join("plugin-mcp");
            std::fs::create_dir(&dir).unwrap();
            let other = temp.path().join("other-app/plugin-mcp");
            let inspected =
                |host: &Path, container: &str, handler: Option<&str>| InspectedContainer {
                    id: "c".into(),
                    running: true,
                    bind_mounts: vec![VolumeMount {
                        host_path: host.to_string_lossy().into_owned(),
                        container_path: container.into(),
                        read_only: true,
                    }],
                    ordinary_mounts: Vec::new(),
                    opaque_mounts: Vec::new(),
                    runtime_handler: handler.map(str::to_owned),
                };
            // (case, container, same kernel: None = could not check, want)
            let cases = [
                (
                    "this daemon's mount",
                    inspected(&dir, CONTAINER_DIR, None),
                    Some(true),
                    SandboxSocket::Reachable,
                ),
                (
                    "no mount",
                    inspected(&dir, "/elsewhere", None),
                    Some(true),
                    SandboxSocket::Unmounted,
                ),
                (
                    "another app dir",
                    inspected(&other, CONTAINER_DIR, None),
                    Some(true),
                    SandboxSocket::Unmounted,
                ),
                (
                    "another boot id",
                    inspected(&dir, CONTAINER_DIR, None),
                    Some(false),
                    SandboxSocket::OtherKernel,
                ),
                (
                    "VM runtime handler",
                    inspected(&dir, CONTAINER_DIR, Some("vm")),
                    None,
                    SandboxSocket::OtherKernel,
                ),
                (
                    "boot id unreadable",
                    inspected(&dir, CONTAINER_DIR, None),
                    None,
                    SandboxSocket::Unchecked,
                ),
            ];
            for (case, container, same_kernel, want) in cases {
                assert_eq!(
                    socket_reach(
                        &container,
                        &dir,
                        || same_kernel,
                        || Some(true),
                        || Some(true)
                    ),
                    want,
                    "{case}"
                );
            }
            // The container's user is checked last, and only for a mounted, same-kernel
            // container: a user that cannot open the private directory gets no socket route.
            let mounted = inspected(&dir, CONTAINER_DIR, None);
            let reach =
                |kernel, user, node| socket_reach(&mounted, &dir, || kernel, || user, || node);
            assert_eq!(
                reach(Some(true), Some(false), Some(true)),
                SandboxSocket::NoAccess,
                "user cannot open the socket"
            );
            assert_eq!(
                reach(Some(true), None, Some(true)),
                SandboxSocket::Unchecked,
                "user access unreadable"
            );
            assert_eq!(
                reach(Some(false), Some(false), Some(false)),
                SandboxSocket::OtherKernel,
                "the kernel is judged first"
            );
            assert_eq!(
                reach(Some(true), Some(true), Some(false)),
                SandboxSocket::NoNode,
                "the image has no node"
            );
            assert_eq!(
                reach(Some(true), Some(true), None),
                SandboxSocket::Unchecked,
                "node presence unreadable"
            );
            assert_eq!(
                reach(Some(true), Some(false), Some(false)),
                SandboxSocket::NoAccess,
                "access is judged before node"
            );
            assert_eq!(
                reach(Some(true), Some(true), Some(true)),
                SandboxSocket::Reachable
            );
            let unmounted = inspected(&dir, "/elsewhere", None);
            assert_eq!(
                socket_reach(
                    &unmounted,
                    &dir,
                    || panic!("no probe without the mount"),
                    || panic!("no probe without the mount"),
                    || panic!("no probe without the mount")
                ),
                SandboxSocket::Unmounted
            );
        }

        /// Concurrent writers never trip over each other's temporary file.
        #[test]
        fn concurrent_forwarder_writes_all_succeed() {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join("plugin-mcp");
            for _ in 0..50 {
                if dir.exists() {
                    std::fs::write(dir.join(FORWARDER_FILE), "stale").unwrap();
                }
                let results: Vec<_> = std::thread::scope(|s| {
                    let handles: Vec<_> = (0..8)
                        .map(|_| {
                            s.spawn(|| open_dir(&dir).and_then(|(fd, _)| write_forwarder(&fd)))
                        })
                        .collect();
                    handles.into_iter().map(|h| h.join().unwrap()).collect()
                });
                for result in results {
                    result.expect("every concurrent write succeeds");
                }
                assert_eq!(
                    std::fs::read_to_string(dir.join(FORWARDER_FILE)).unwrap(),
                    FORWARDER
                );
            }
        }

        /// A directory others can write is not trusted, and the log says how to fix it.
        #[test]
        fn open_dir_refuses_a_directory_others_can_write() {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join("plugin-mcp");
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
            let error = open_dir(&dir).unwrap_err().to_string();
            assert!(error.contains("chmod go-w"), "{error}");
            assert!(!dir.join(FORWARDER_FILE).exists());
        }

        /// Only a daemon that bound the socket writes the forwarder: building a sandbox config
        /// in any process leaves another daemon's forwarder alone, and the mount path is the
        /// same before any daemon ran.
        #[test]
        #[serial_test::serial]
        fn sandbox_volume_never_writes_the_forwarder() {
            let temp = tempfile::tempdir().unwrap();
            let _env = crate::session::test_support::EnvGuard::set(&[
                ("XDG_CONFIG_HOME", temp.path().to_path_buf()),
                ("HOME", temp.path().to_path_buf()),
            ]);
            let dir = real_path(&host_dir().unwrap()).unwrap();
            let expected = VolumeMount {
                host_path: dir.to_string_lossy().into_owned(),
                container_path: CONTAINER_DIR.to_string(),
                read_only: true,
            };

            assert_eq!(
                sandbox_volume(),
                Some(expected.clone()),
                "before any daemon"
            );
            assert!(dir.is_dir());
            assert!(!dir.join(FORWARDER_FILE).exists());

            std::fs::write(dir.join(FORWARDER_FILE), "theirs").unwrap();
            assert_eq!(sandbox_volume(), Some(expected));
            assert_eq!(
                std::fs::read_to_string(dir.join(FORWARDER_FILE)).unwrap(),
                "theirs"
            );
        }

        /// Another daemon's live socket is left alone, and so is its forwarder.
        #[tokio::test]
        async fn a_live_socket_keeps_its_forwarder() {
            let temp = tempfile::tempdir().unwrap();
            let dir = temp.path().join("plugin-mcp");
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            let _live = UnixListener::bind(dir.join(SOCKET_FILE)).unwrap();
            std::fs::write(dir.join(FORWARDER_FILE), "theirs").unwrap();
            assert!(bind_in(&dir).unwrap().is_none());
            assert_eq!(
                std::fs::read_to_string(dir.join(FORWARDER_FILE)).unwrap(),
                "theirs"
            );
        }

        #[test]
        fn open_dir_refuses_a_non_directory() {
            let temp = tempfile::tempdir().unwrap();
            let file = temp.path().join("plugin-mcp");
            std::fs::write(&file, "x").unwrap();
            assert!(open_dir(&file).is_err());
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(temp.path(), &link).unwrap();
            assert!(open_dir(&link).is_err());
        }

        /// A link in the configured path is resolved first, so it does not hide a bad real
        /// ancestor and does not cost a good one its mount.
        #[test]
        fn open_dir_follows_a_linked_ancestor_and_checks_the_real_path() {
            let temp = tempfile::tempdir().unwrap();
            let real = temp.path().join("real");
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&real)
                .unwrap();
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();

            let dir = link.join("plugin-mcp");
            let (_, checked) =
                open_dir(&dir).expect("a linked ancestor with a private real path is accepted");
            assert_eq!(
                checked,
                std::fs::canonicalize(&real).unwrap().join("plugin-mcp")
            );
            assert!(real.join("plugin-mcp").is_dir());

            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o770)).unwrap();
            let error = open_dir(&dir).unwrap_err().to_string();
            let real = std::fs::canonicalize(&real).unwrap();
            assert!(error.contains(&real.display().to_string()), "{error}");
            assert!(error.contains("chmod go-w"), "{error}");
        }

        /// A container runtime resolves links again at mount time, so the mount source is the
        /// checked real path, never the path as configured.
        #[test]
        #[serial_test::serial]
        fn sandbox_volume_mounts_the_real_path_behind_a_linked_app_dir() {
            let temp = tempfile::tempdir().unwrap();
            let real = std::fs::canonicalize(temp.path()).unwrap().join("real");
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&real)
                .unwrap();
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let _env = crate::session::test_support::EnvGuard::set(&[
                ("XDG_CONFIG_HOME", link.clone()),
                ("HOME", link.clone()),
            ]);
            let configured = host_dir().unwrap();
            assert!(configured.starts_with(&link), "{configured:?}");

            let volume = sandbox_volume().expect("a linked app dir still gets the mount");
            let mounted = PathBuf::from(&volume.host_path);
            assert!(mounted.starts_with(&real), "{mounted:?}");
            assert_ne!(mounted, configured);
            assert_eq!(mounted, std::fs::canonicalize(&configured).unwrap());
            assert!(std::fs::symlink_metadata(&mounted).unwrap().is_dir());
        }

        #[test]
        fn open_dir_refuses_a_directory_another_user_owns() {
            if nix::unistd::geteuid().is_root() {
                return;
            }
            let error = open_dir(Path::new("/usr/bin")).unwrap_err().to_string();
            assert!(error.contains("owned by another user"), "{error}");
        }
    }
}
