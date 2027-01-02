//! OpenCode session id preassignment and forking through a short-lived
//! `opencode serve`.

use std::future::Future;
use std::io::{BufRead, BufReader};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use uuid::Uuid;

use crate::agents::AgentGeneration;

/// Bounds the wait for the serve address and then the readiness probe, each on
/// its own (boot measured at ~1.8s).
const OPENCODE_SERVE_DEADLINE: Duration = Duration::from_secs(6);

const OPENCODE_SERVE_TERMINATION_GRACE: Duration = Duration::from_millis(150);

struct ServeGuard {
    child: Option<std::process::Child>,
    grace: Duration,
}

impl ServeGuard {
    fn finish(mut self) -> Result<()> {
        if let Some(mut child) = self.child.take() {
            crate::process::terminate_and_reap_process_group(&mut child, self.grace)
                .context("failed to stop the ephemeral OpenCode server")?;
        }
        Ok(())
    }
}

impl Drop for ServeGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            _ = crate::process::terminate_and_reap_process_group(&mut child, self.grace);
        }
    }
}

/// An authenticated client for the ephemeral server. OpenCode 2.x refuses every
/// unauthenticated request, so the password this pins is what makes the
/// readiness probe and the call that follows it possible at all.
struct ServeClient {
    client: reqwest::Client,
    base: String,
}

impl ServeClient {
    fn new(base: String, password: &str) -> Result<Self> {
        use base64::Engine;
        let token =
            base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            reqwest::header::HeaderValue::from_str(&format!("Basic {token}"))
                .context("the pinned OpenCode server password is not a valid header value")?,
        );
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .default_headers(headers)
            .build()
            .context("failed to build the OpenCode serve HTTP client")?;
        Ok(Self { client, base })
    }

    async fn await_ready(&self) -> Result<()> {
        let deadline = Instant::now() + OPENCODE_SERVE_DEADLINE;
        loop {
            if let Ok(resp) = self
                .client
                .get(format!("{}/api/session", self.base))
                .send()
                .await
            {
                if resp.status().is_success() {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                anyhow::bail!("opencode serve did not become ready within the deadline");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Creates the session the launch will own. Only the current generation
    /// exposes this route; the caller has already refused the other one.
    async fn create_session(&self, id: &str, project_path: &str) -> Result<()> {
        let body = serde_json::json!({
            "id": id,
            "location": { "directory": project_path },
        });
        let resp = self
            .client
            .post(format!("{}/api/session", self.base))
            .json(&body)
            .send()
            .await
            .context("opencode preassign POST /api/session failed")?;
        if !resp.status().is_success() {
            anyhow::bail!("opencode preassign POST returned {}", resp.status());
        }
        let created: serde_json::Value = resp
            .json()
            .await
            .context("opencode preassign response was not JSON")?;
        let created_id = created
            .get("data")
            .and_then(|d| d.get("id"))
            .and_then(|v| v.as_str());
        if created_id != Some(id) {
            anyhow::bail!("opencode assigned {created_id:?}, expected {id}");
        }
        Ok(())
    }

    /// Asks the store for a child of `parent_id`. The id it returns replaces the
    /// one AoE pre-pinned, because only the store knows which conversation the
    /// child continues. Only the current generation reaches here; the older one
    /// forks through its own root flag.
    async fn fork_session(&self, parent_id: &str) -> Result<String> {
        let resp = self
            .client
            .post(format!("{}/api/session/{parent_id}/fork", self.base))
            .json(&serde_json::json!({}))
            .send()
            .await
            .with_context(|| format!("opencode fork of {parent_id} failed"))?;
        let status = resp.status();
        anyhow::ensure!(
            status.is_success(),
            "opencode fork of {parent_id} returned {status}"
        );
        let body: serde_json::Value = resp
            .json()
            .await
            .context("opencode fork response was not JSON")?;
        body.pointer("/data/id")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .with_context(|| format!("opencode fork of {parent_id} carried no child id: {body}"))
    }
}

fn announced_port(line: &[u8]) -> Option<u16> {
    std::str::from_utf8(line)
        .ok()?
        .trim()
        .strip_prefix("server listening on http://127.0.0.1:")?
        .parse()
        .ok()
        .filter(|port| *port != 0)
}

/// Uses the launch environment and stops the isolated server group before returning.
fn with_serve<T: Send + 'static>(
    project_path: &str,
    mut cmd: std::process::Command,
    grace: Duration,
    call: impl FnOnce(ServeClient) -> Pin<Box<dyn Future<Output = Result<T>> + Send>> + Send,
) -> Result<T> {
    // Pinning the password keeps the server's own random one off AoE's stderr,
    // which stays discarded, and an inherited value cannot make the probe 401.
    let password = Uuid::new_v4().simple().to_string();

    cmd.args(["serve", "--hostname", "127.0.0.1", "--port", "0"])
        .env("OPENCODE_PASSWORD", &password)
        .current_dir(project_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = crate::process::spawn_process_group(&mut cmd)
        .context("failed to spawn `opencode serve`")?;
    let stdout = child.stdout.take();
    let guard = ServeGuard {
        child: Some(child),
        grace,
    };
    let stdout = stdout.context("`opencode serve` has no stdout pipe")?;
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).split(b'\n').map_while(Result::ok) {
            if let Some(port) = announced_port(&line) {
                _ = sender.send(port);
            }
        }
    });

    // The caller may already be inside a Tokio runtime, so the blocking runtime
    // runs on its own OS thread.
    let run = move || -> Result<T> {
        let port = receiver
            .recv_timeout(OPENCODE_SERVE_DEADLINE)
            .map_err(|error| match error {
                RecvTimeoutError::Disconnected => {
                    anyhow::anyhow!("opencode serve exited before announcing its address")
                }
                RecvTimeoutError::Timeout => anyhow::anyhow!(
                    "opencode serve did not announce its address within the deadline"
                ),
            })?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed to build the opencode serve runtime")?;
        let client = ServeClient::new(format!("http://127.0.0.1:{port}"), &password)?;
        rt.block_on(async {
            client.await_ready().await?;
            call(client).await
        })
    };
    let result = std::thread::scope(|scope| {
        scope
            .spawn(run)
            .join()
            .map_err(|_| anyhow::anyhow!("opencode serve worker thread panicked"))?
    });
    guard.finish()?;
    result
}

/// Creates the OpenCode session up front under the launch's own `environment`
/// so both processes select the same store. Any failure leaves it unowned.
pub(crate) fn preassign_opencode_session_id(
    project_path: &str,
    command: std::process::Command,
    generation: AgentGeneration,
) -> Option<String> {
    // 1.16.0 has no create route under `/api`, but 1.18.29 does. An unreadable
    // help establishes nothing about either. Answering before the server is
    // spawned is the point: the alternative is booting one and waiting out its
    // readiness to learn there was nothing to send.
    match generation {
        AgentGeneration::Legacy => {
            tracing::warn!(target: "session.capture",
                "opencode 1.x may or may not have a session-create route under /api, so its session id cannot be preassigned");
            return None;
        }
        AgentGeneration::Unknown => {
            tracing::warn!(target: "session.capture",
                "opencode --help did not answer, so its generation cannot be established; \
                 its session id is not preassigned");
            return None;
        }
        AgentGeneration::Current => {}
    }
    let id = format!("ses_{}", Uuid::new_v4().simple());
    let owned_path = project_path.to_owned();
    let served_path = owned_path.clone();
    with_serve(&owned_path, command, OPENCODE_SERVE_TERMINATION_GRACE, move |client| {
        let id = id.clone();
        Box::pin(async move { client.create_session(&id, &served_path).await.map(|()| id) })
    })
    .map_err(|e| {
        tracing::warn!(target: "session.capture", error = %e, "opencode session preassignment failed");
    })
    .ok()
    .and_then(super::validated_session_id)
}

/// Forks `parent_id` in the store the launch selects and returns the child the
/// store minted. An error leaves the fork refused rather than started unforked.
pub(crate) fn fork_opencode_session_id(
    project_path: &str,
    command: std::process::Command,
    parent_id: &str,
) -> Result<String> {
    let parent_id = super::validated_session_id(parent_id.to_owned())
        .context("refusing to fork an invalid OpenCode session id")?;
    let project_path = project_path.to_owned();
    with_serve(
        &project_path,
        command,
        OPENCODE_SERVE_TERMINATION_GRACE,
        move |client| {
            let parent_id = parent_id.clone();
            Box::pin(async move { client.fork_session(&parent_id).await })
        },
    )
    .and_then(|id| {
        super::validated_session_id(id)
            .context("OpenCode fork returned an invalid child session id")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Reads one request from a listener that answers with `response`, and
    /// returns the request line plus whatever `Authorization` header arrived.
    fn serve_once(response: &'static str) -> (std::thread::JoinHandle<String>, u16) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Err(error) => panic!("local HTTP fixture did not receive a request: {error}"),
                }
            };
            // Accepted sockets inherit nonblocking mode on macOS.
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            // Read the complete headers and announced body before replying.
            loop {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..header_end]).to_lowercase();
                    let announced = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + announced {
                        break;
                    }
                }
            }
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
            String::from_utf8_lossy(&request).to_string()
        });
        (handle, port)
    }

    fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request
            .lines()
            .find(|line| {
                line.to_ascii_lowercase()
                    .starts_with(&format!("{name}:").to_ascii_lowercase())
            })
            .map(|line| {
                line.split_once(':')
                    .map(|(_, value)| value.trim())
                    .unwrap_or_default()
            })
    }

    /// Drives one client call against the stub on its own runtime, so the tests
    /// never inherit the caller's.
    fn block_on<T>(
        call: impl FnOnce(ServeClient) -> Pin<Box<dyn Future<Output = Result<T>> + Send>>,
        port: u16,
    ) -> Result<T> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = ServeClient::new(format!("http://127.0.0.1:{port}"), "pw")?;
        rt.block_on(call(client))
    }

    fn encoded_credentials() -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode("opencode:pw")
    }

    /// OpenCode 2.x refuses every unauthenticated request, so the password AoE
    /// pins is what makes the readiness probe possible at all.
    #[test]
    fn the_serve_client_authenticates_with_the_pinned_password() {
        let (handle, port) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"data\":{}}",
        );
        block_on(
            |client| Box::pin(async move { client.await_ready().await }),
            port,
        )
        .unwrap();
        let request = handle.join().unwrap();
        let expected = format!("Basic {}", encoded_credentials());
        assert_eq!(header(&request, "authorization"), Some(expected.as_str()));
    }

    #[test]
    fn the_loopback_client_bypasses_ambient_proxies() {
        const CHILD_ENV: &str = "AOE_LOOPBACK_PROXY_TEST_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            the_serve_client_authenticates_with_the_pinned_password();
            println!("loopback-child-completed");
            return;
        }
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let url = format!("http://{}", proxy.local_addr().unwrap());
        let module = module_path!().split_once("::").unwrap().1;
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                &format!("{module}::the_loopback_client_bypasses_ambient_proxies"),
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy");
        for name in ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            command.env(name, &url);
        }
        let output =
            crate::process::run_with_timeout_process_group(&mut command, Duration::from_secs(20))
                .unwrap()
                .expect("proxy-isolation child timed out");
        let credentials = encoded_credentials();
        loop {
            let mut stream = match proxy.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("proxy accept failed: {error}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(500)))
                .expect("bound the proxy request read");
            let mut request = Vec::new();
            // The timeout can leave a partial request; check the bytes already read.
            _ = stream.read_to_end(&mut request);
            assert!(
                !String::from_utf8_lossy(&request).contains(&credentials),
                "loopback credentials were routed through a proxy"
            );
        }
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("loopback-child-completed"));
    }
    /// The store mints the child, so the request names the parent in its path
    /// and the id that comes back is the one AoE must adopt.
    #[test]
    fn the_fork_request_names_the_parent_and_returns_the_stored_child() {
        let (handle, port) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 51\r\n\r\n{\"data\":{\"id\":\"ses_child000000000000000000000000\"}}",
        );
        let child = block_on(
            |client| {
                let parent = "ses_parent00000000000000000000000".to_string();
                Box::pin(async move { client.fork_session(&parent).await })
            },
            port,
        );
        assert_eq!(child.unwrap(), "ses_child000000000000000000000000");
        let request = handle.join().unwrap();
        assert!(
            request.starts_with("POST /api/session/ses_parent00000000000000000000000/fork "),
            "{request}"
        );
        assert!(header(&request, "authorization").is_some(), "{request}");
    }

    #[cfg(unix)]
    #[test]
    fn serve_fails_when_the_server_exits_without_a_usable_address() {
        let directory = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new("sh");
        command.args([
            "-c",
            r#"echo "server listening on http://example.com:1"; echo "server listening on http://127.0.0.1:0"; exit 1"#,
        ]);
        let result = with_serve(
            directory.path().to_str().unwrap(),
            command,
            OPENCODE_SERVE_TERMINATION_GRACE,
            |_| -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
                panic!("no request may be sent")
            },
        );
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains("exited before"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn serve_cleanup_waits_for_a_cooperative_descendant_on_every_return_path() {
        let Ok(python) = which::which("python3") else {
            crate::test_require::skip_or_fail("python3 not available");
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("opencode");
        std::fs::write(
            &script,
            r#"import os, signal, socket, sys
os.dup2(os.open(os.environ['SHUTDOWN_STDERR'], os.O_WRONLY | os.O_CREAT | os.O_APPEND), 2)
port = sys.argv[sys.argv.index('--port') + 1]
if port != '0': sys.exit(f'expected --port 0, got {port}')
if os.fork():
    os.wait()
    sys.exit(0)
control = socket.create_connection(('127.0.0.1', int(os.environ['SHUTDOWN_CONTROL_PORT'])), timeout=30)
def stopped(signum, frame):
    open(os.environ['SHUTDOWN_SIGNALLED'], 'w').close()
    control.sendall(b'T')
    if control.recv(1) != b'R': sys.exit(2)
    with open(os.environ['SHUTDOWN_COMPLETE'], 'w') as marker: marker.write('finished')
    sys.exit(0)
signal.signal(signal.SIGTERM, stopped)
server = socket.socket()
server.bind(('127.0.0.1', 0))
server.listen()
server.settimeout(15)
print('warming up')
print(f'server listening on http://127.0.0.1:{server.getsockname()[1]}', flush=True)
print('x' * 200000, flush=True)
while True:
    connection, _ = server.accept()
    with connection:
        connection.recv(8192)
        connection.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{"data":{}}')
"#,
        )
        .unwrap();
        // Longer than every wait below, so only an early return can pass.
        let grace = Duration::from_secs(30);
        let stderr = directory.path().join("stderr");
        for outcome in ["success", "error", "panic"] {
            let finished = directory.path().join(outcome);
            let signalled = directory.path().join(format!("{outcome}-signalled"));
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let mut command = std::process::Command::new(&python);
            command
                .arg(&script)
                .env("SHUTDOWN_COMPLETE", &finished)
                .env("SHUTDOWN_SIGNALLED", &signalled)
                .env("SHUTDOWN_STDERR", &stderr)
                .env(
                    "SHUTDOWN_CONTROL_PORT",
                    listener.local_addr().unwrap().port().to_string(),
                );
            let (sender, receiver) = std::sync::mpsc::channel();
            let project_path = directory.path().to_str().unwrap();
            let result = std::thread::scope(|scope| {
                let worker = scope.spawn(move || {
                    let result = with_serve(project_path, command, grace, move |_| {
                        Box::pin(async move {
                            match outcome {
                                "success" => Ok("completed"),
                                "error" => anyhow::bail!("call failed"),
                                _ => panic!("worker failed"),
                            }
                        })
                    });
                    _ = sender.send(result);
                });
                // Each wait below ends on its event; the deadline only bounds a real failure.
                let deadline = Instant::now() + Duration::from_secs(60);
                let diagnostics = || {
                    format!(
                        "handler entered: {}; stderr: {:?}",
                        signalled.exists(),
                        std::fs::read_to_string(&stderr).unwrap_or_default()
                    )
                };
                let mut control = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if let Ok(early) = receiver.try_recv() {
                                panic!(
                                    "{outcome}: helper returned before the descendant connected: {early:?}; {}",
                                    diagnostics()
                                );
                            }
                            assert!(
                                Instant::now() < deadline,
                                "{outcome}: descendant never connected; {}",
                                diagnostics()
                            );
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => panic!("{outcome}: accept failed: {error}"),
                    }
                };
                control.set_nonblocking(false).unwrap();
                // SIGTERM is sent only after readiness and the call finish, so this waits for
                // the helper's cleanup to begin.
                control
                    .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
                    .unwrap();
                control
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut entered = [0];
                if let Err(error) = control.read_exact(&mut entered) {
                    panic!(
                        "{outcome}: no SIGTERM acknowledgement ({error}); {}",
                        diagnostics()
                    );
                }
                assert_eq!(entered, *b"T");
                assert!(!finished.exists());
                assert!(
                    matches!(
                        receiver.recv_timeout(Duration::from_millis(100)),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ),
                    "helper returned while descendant shutdown was blocked"
                );
                control.write_all(b"R").unwrap();
                let result = receiver
                    // Below the grace, so only an early return passes.
                    .recv_timeout(Duration::from_secs(10))
                    .expect("helper must return once the group settles, not after the grace");
                worker.join().unwrap();
                result
            });
            assert_eq!(
                result.is_ok(),
                outcome == "success",
                "{outcome}: {result:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&finished).unwrap(),
                "finished",
                "{outcome}: descendant shutdown must finish before the helper returns"
            );
        }
    }
}
