//! Takes in the rest of a request body that was dropped unread, then discards it.
//!
//! A refusal sent before its request body arrives, such as `elevation_required` from the auth
//! middleware or `ElevatedMutationGuard`, would otherwise close the connection. The body that
//! lands after the close resets it, and the reset can discard the answer before the browser
//! reads it. Only a body with a declared length up to the largest a route accepts is drained,
//! and only so many at once; any other closes its connection as before. Shutdown stops a drain,
//! since its connection holds the Daemon's graceful shutdown open.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::{Request, State};
use axum::http::header;
use axum::middleware::Next;
use axum::response::Response;
use futures_util::StreamExt;
use http_body::{Frame, SizeHint};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// The largest body a route accepts: file saves and plugin provider calls take 32 MiB.
const MAX_BYTES: u64 = 32 * 1024 * 1024;
/// Long enough for such an upload over a slow link to arrive.
const MAX_WAIT: Duration = Duration::from_secs(30);
/// Drains running at once, so refused callers cannot pile up background work.
static DRAINS: Semaphore = Semaphore::const_new(32);

pub(super) async fn drain_unread_body(
    State(shutdown): State<CancellationToken>,
    request: Request,
    next: Next,
) -> Response {
    // A client waiting for `100 Continue` sends no body after a refusal, and polling the body
    // would invite it.
    if request.headers().contains_key(header::EXPECT) {
        return next.run(request).await;
    }
    next.run(request.map(|body| Body::new(DrainOnDrop(Some(body), shutdown))))
        .await
}

struct DrainOnDrop(Option<Body>, CancellationToken);

impl HttpBody for DrainOnDrop {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let Some(body) = self.0.as_mut() else {
            return Poll::Ready(None);
        };
        let frame = Pin::new(body).poll_frame(cx);
        if matches!(frame, Poll::Ready(None)) {
            self.0 = None;
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.0.as_ref().is_none_or(HttpBody::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        self.0
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), HttpBody::size_hint)
    }
}

impl Drop for DrainOnDrop {
    fn drop(&mut self) {
        let Some(body) = self.0.take().filter(worth_draining) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Ok(permit) = DRAINS.try_acquire() else {
            return;
        };
        let shutdown = self.1.clone();
        runtime.spawn(async move {
            let _permit = permit;
            let rest = body.into_data_stream().for_each(|_| async {});
            let _ = tokio::time::timeout(MAX_WAIT, shutdown.run_until_cancelled(rest)).await;
        });
    }
}

/// Unread, with a declared length of at most [`MAX_BYTES`]: hyper stops the body there.
fn worth_draining(body: &Body) -> bool {
    !body.is_end_stream() && body.size_hint().upper().is_some_and(|n| n <= MAX_BYTES)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base64::Engine;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;

    use axum::body::{Body, Bytes};

    use super::{worth_draining, MAX_BYTES};
    use crate::server::test_support;

    #[test]
    fn a_body_is_drained_only_with_a_declared_length_within_the_cap() {
        let chunk = || futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from("{}"))]);
        let too_big = vec![0; usize::try_from(MAX_BYTES).unwrap() + 1];
        for (name, body, want) in [
            ("a short JSON body", Body::from("{}"), true),
            (
                "a prompt upload",
                Body::from(vec![0; 28 * 1024 * 1024]),
                true,
            ),
            ("no body", Body::empty(), false),
            ("over the cap", Body::from(too_big), false),
            ("no declared length", Body::from_stream(chunk()), false),
        ] {
            assert_eq!(worth_draining(&body), want, "{name}");
        }
    }

    /// Reads one response and returns its status line and body.
    async fn response(reader: &mut BufReader<TcpStream>) -> std::io::Result<(String, String)> {
        let mut status = String::new();
        if reader.read_line(&mut status).await? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await?;
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        Ok((
            status.trim_end().to_string(),
            String::from_utf8_lossy(&body).into_owned(),
        ))
    }

    #[tokio::test]
    async fn an_early_refusal_keeps_its_connection_until_the_body_comes_or_shutdown() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::session::test_support::isolate_app_dir_at(home.path());
        let login_manager =
            std::sync::Arc::new(crate::server::login::LoginManager::new(Some("test")));
        let binding = [0x42; 32];
        let session = login_manager
            .create_session(&binding, "127.0.0.1", "late-body")
            .await;
        let state = test_support::build_test_app_state_with_policy_configured(
            Vec::new(),
            vec!["localhost".into()],
            vec!["http://localhost:8080".into()],
            None,
            |state| state.login_manager = login_manager.clone(),
        );
        let epoch = state
            .runtime
            .publish(&state)
            .await
            .unwrap()
            .value
            .cursor
            .epoch
            .clone();
        let shutdown = state.shutdown.clone();
        let app = test_support::build_router_for_test(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = shutdown.clone().cancelled_owned();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(stop)
            .await
        });
        let binding = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(binding);

        let head = |method: &str, path: &str, body: &str| {
            format!(
                "{method} {path} HTTP/1.1\r\nhost: localhost\r\norigin: http://localhost:8080\r\n\
                 {}: {epoch}\r\ncontent-type: application/json\r\ncookie: aoe_session={session}\r\n\
                 x-aoe-device-binding: {binding}\r\ncontent-length: {}\r\n\r\n",
                crate::daemon::RUNTIME_EPOCH_HEADER,
                body.len(),
            )
        };

        // One refusal from `ElevatedMutationGuard`, one from the auth middleware.
        for (method, path, body) in [
            ("PUT", "/api/speech", r#"{"provider":"own"}"#),
            ("POST", "/api/profiles", r#"{"name":"late"}"#),
        ] {
            let head = head(method, path, body);
            let mut reader = BufReader::new(TcpStream::connect(address).await.unwrap());
            let exchange = async {
                reader.get_mut().write_all(head.as_bytes()).await?;
                // The refusal is sent before any of the body arrives.
                let first = response(&mut reader).await?;
                reader.get_mut().write_all(body.as_bytes()).await?;
                reader
                    .get_mut()
                    .write_all(format!("{head}{body}").as_bytes())
                    .await?;
                let second = response(&mut reader).await?;
                std::io::Result::Ok((first, second))
            };
            let outcome = tokio::time::timeout(Duration::from_secs(20), exchange)
                .await
                .unwrap_or_else(|_| panic!("{method} {path} did not answer"));
            let (first, second) = outcome.unwrap_or_else(|error| {
                panic!("{method} {path}: the connection closed after the refusal: {error}")
            });
            for (status, text) in [first, second] {
                assert!(
                    status.ends_with("403 Forbidden"),
                    "{method} {path}: {status} {text}"
                );
                assert!(
                    text.contains("elevation_required"),
                    "{method} {path}: {text}"
                );
            }
        }

        // A refused body that never comes: the drain holds its connection until shutdown.
        let mut reader = BufReader::new(TcpStream::connect(address).await.unwrap());
        let held = head("PUT", "/api/speech", r#"{"provider":"own"}"#);
        reader.get_mut().write_all(held.as_bytes()).await.unwrap();
        let (status, text) = tokio::time::timeout(Duration::from_secs(20), response(&mut reader))
            .await
            .expect("the held request did not answer")
            .unwrap();
        assert!(status.ends_with("403 Forbidden"), "{status} {text}");
        shutdown.cancel();
        // Well inside `MAX_WAIT`, which would hold the shutdown open without the token.
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("shutdown waited on the drain")
            .unwrap()
            .unwrap();
    }
}
