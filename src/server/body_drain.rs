//! Takes in the rest of a request body that was dropped unread, then discards it.
//!
//! A refusal sent before its request body arrives, such as `elevation_required` from the auth
//! middleware or `ElevatedMutationGuard`, would otherwise close the connection. The body that
//! lands after the close resets it, and the reset can discard the answer before the browser
//! reads it.

use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::extract::Request;
use axum::http::header;
use axum::middleware::Next;
use axum::response::Response;
use futures_util::StreamExt;
use http_body::{Frame, SizeHint};

/// The router's own body limit: anything it would accept is drained.
const MAX_BYTES: usize = 1024 * 1024;
const MAX_WAIT: Duration = Duration::from_secs(5);

pub(super) async fn drain_unread_body(request: Request, next: Next) -> Response {
    // A client waiting for `100 Continue` sends no body after a refusal, and polling the body
    // would invite it.
    if request.headers().contains_key(header::EXPECT) {
        return next.run(request).await;
    }
    next.run(request.map(|body| Body::new(DrainOnDrop(Some(body)))))
        .await
}

struct DrainOnDrop(Option<Body>);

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
        let Some(body) = self.0.take().filter(|body| !body.is_end_stream()) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            let mut rest = body.into_data_stream();
            let _ = tokio::time::timeout(MAX_WAIT, async move {
                let mut taken = 0;
                while let Some(Ok(chunk)) = rest.next().await {
                    taken += chunk.len();
                    if taken > MAX_BYTES {
                        break;
                    }
                }
            })
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use base64::Engine;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpStream;

    use crate::server::test_support;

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
    async fn an_early_refusal_keeps_the_connection_when_the_body_comes_late() {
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
        let app = test_support::build_router_for_test(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
        });
        let binding = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(binding);

        // One refusal from `ElevatedMutationGuard`, one from the auth middleware.
        for (method, path, body) in [
            ("PUT", "/api/speech", r#"{"provider":"own"}"#),
            ("POST", "/api/profiles", r#"{"name":"late"}"#),
        ] {
            let head = format!(
                "{method} {path} HTTP/1.1\r\nhost: localhost\r\norigin: http://localhost:8080\r\n\
                 {}: {epoch}\r\ncontent-type: application/json\r\ncookie: aoe_session={session}\r\n\
                 x-aoe-device-binding: {binding}\r\ncontent-length: {}\r\n\r\n",
                crate::daemon::RUNTIME_EPOCH_HEADER,
                body.len(),
            );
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
    }
}
