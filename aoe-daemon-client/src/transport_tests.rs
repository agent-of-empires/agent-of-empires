use super::*;
use crate::tests::{unix_client, verify_test_peer};
use crate::transport::*;

#[tokio::test]
async fn unix_requests_preserve_host_and_stream_body_data() {
    use hyper::body::Body;
    use std::future::poll_fn;
    use std::pin::Pin;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let http = reqwest::Client::new();
    for (host, expected_host, truncated) in [
        (None, "localhost", false),
        (Some("custom.invalid"), "custom.invalid", false),
        (None, "localhost", true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("api.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (release, released) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut stream).lines();
            let mut host = None;
            loop {
                let line = lines.next_line().await.unwrap().unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some((_, value)) = line
                    .split_once(':')
                    .filter(|(name, _)| name.eq_ignore_ascii_case("host"))
                {
                    assert!(host.replace(value.trim().to_owned()).is_none());
                }
            }
            assert_eq!(host.as_deref(), Some(expected_host));
            let start: &[u8] = if truncated {
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\na"
            } else {
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\
                  Trailer: X-Checksum\r\nConnection: close\r\n\r\n1\r\na\r\n"
            };
            stream.write_all(start).await.unwrap();
            released.await.unwrap();
            if !truncated {
                stream
                    .write_all(b"1\r\nb\r\n0\r\nX-Checksum: ok\r\n\r\n")
                    .await
                    .unwrap();
            }
        });

        let mut request = http
            .get("http://request.invalid/operation")
            .timeout(Duration::from_secs(5));
        if let Some(host) = host {
            request = request.header(hyper::header::HOST, host);
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut response = execute_unix_test(&path, request.build().unwrap())
                .await
                .unwrap();
            assert_eq!(response.chunk().await.unwrap().unwrap().as_ref(), b"a");
            release.send(()).unwrap();
            let mut body = hyper::Response::<reqwest::Body>::from(response).into_body();
            if !truncated {
                let frame = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(frame.into_data().unwrap().as_ref(), b"b");
            }
            let tail = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await;
            if truncated {
                assert!(
                    matches!(&tail, Some(Err(error)) if !error.is_timeout()),
                    "{tail:?}"
                );
            } else {
                assert!(tail.is_none(), "{tail:?}");
            }
            server.await.unwrap();
        })
        .await
        .expect("Unix HTTP fixture did not complete");
    }
}

#[tokio::test(start_paused = true)]
async fn unix_body_keeps_the_header_operation_deadline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("api.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let (arrived, mut observed) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let mut used = 0;
        while !request[..used].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let count = stream.read(&mut request[used..]).await.unwrap();
            assert!(count > 0, "request must contain complete HTTP headers");
            used += count;
        }
        arrived.send(()).unwrap();
        released.await.unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n")
            .await
            .unwrap();
        let mut eof = [0];
        assert_eq!(stream.read(&mut eof).await.unwrap(), 0);
    });
    let http = reqwest::Client::new();
    let request = http
        .get("http://localhost/operation")
        .timeout(Duration::from_millis(100))
        .build()
        .unwrap();
    let start = tokio::time::Instant::now();
    let expected_deadline = start + Duration::from_millis(100);
    let client = tokio::spawn(async move { execute_unix_test(&path, request).await });
    // Keep the runtime runnable while real socket I/O establishes request arrival.
    loop {
        match observed.try_recv() {
            Ok(()) => break,
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                tokio::task::yield_now().await;
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                panic!("server closed before receiving the request");
            }
        }
    }
    assert_eq!(tokio::time::Instant::now(), start);
    tokio::time::advance(Duration::from_millis(60)).await;
    assert!(!client.is_finished());
    release.send(()).unwrap();
    // Paused time must not auto-advance while the OS makes headers readable.
    while !client.is_finished() {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        tokio::time::Instant::now(),
        start + Duration::from_millis(60)
    );
    let mut response = client.await.unwrap().unwrap();
    assert_eq!(response_deadline(&response), expected_deadline);
    {
        let body = tokio::time::timeout(Duration::from_secs(1), response.chunk());
        tokio::pin!(body);
        assert!(futures_util::poll!(&mut body).is_pending());
        tokio::time::advance(Duration::from_millis(39)).await;
        assert!(futures_util::poll!(&mut body).is_pending());
        tokio::time::advance(Duration::from_millis(11)).await;
        let result = body.await;
        assert!(
            matches!(&result, Ok(Err(error)) if error.is_timeout()),
            "body={result:?}"
        );
        assert_eq!(
            tokio::time::Instant::now(),
            start + Duration::from_millis(110)
        );
    }
    drop(response);
    server.await.unwrap();
}

#[tokio::test]
async fn local_start_refusals_keep_the_specific_safe_message() {
    let client = unix_client("/unused.sock").unwrap();
    let epoch = HeaderValue::from_static("test-epoch");
    for (code, message) in [
        (
            ApiErrorCode::StartFailed,
            "working directory '/local/project' does not exist",
        ),
        (
            ApiErrorCode::BeforeStartHookFailed,
            "the before_start hook timed out",
        ),
        (
            ApiErrorCode::SandboxLoginRequired,
            "run aoe sandbox login --tool claude for this session",
        ),
        (
            ApiErrorCode::SandboxLoginUnsupported,
            "use host_seed or Docker/Podman",
        ),
        (
            ApiErrorCode::LaunchSettingsRefused,
            "The session was not started. Fix that file, then start the session.",
        ),
    ] {
        let mut response = hyper::Response::builder()
            .status(code.status())
            .header(ERROR_CODE_HEADER, code.as_str());
        if code == ApiErrorCode::StartFailed {
            response = response
                .header(RUNTIME_EPOCH_HEADER, &epoch)
                .header(RUNTIME_REVISION_HEADER, "3");
        }
        let response = response
            .extension(OperationDeadline(
                tokio::time::Instant::now() + DEFAULT_TIMEOUT,
            ))
            .body(reqwest::Body::from(
                serde_json::json!({ "message": message }).to_string(),
            ))
            .unwrap();
        let error = client
            .check_response(response.into(), false, Some(&epoch), ErrorDetails::Default)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), message);
        match error {
            DaemonClientError::Committed {
                code: ApiErrorCode::StartFailed,
                cursor,
                ..
            } if code == ApiErrorCode::StartFailed => {
                assert_eq!(cursor.epoch, "test-epoch");
                assert_eq!(cursor.revision, 3);
            }
            DaemonClientError::Status {
                code: Some(actual), ..
            } if code != ApiErrorCode::StartFailed => assert_eq!(actual, code),
            other => panic!("unexpected receipt for {code:?}: {other:?}"),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn start_failed_keeps_its_cursor_even_when_the_diagnostic_cannot_be_read() {
    let client = unix_client("/unused.sock").unwrap();
    let epoch = HeaderValue::from_static("test-epoch");
    let response = hyper::Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(ERROR_CODE_HEADER, "start_failed")
        .header(RUNTIME_EPOCH_HEADER, &epoch)
        .header(RUNTIME_REVISION_HEADER, "3")
        .extension(OperationDeadline(
            tokio::time::Instant::now() + Duration::from_secs(2),
        ))
        .body(reqwest::Body::wrap_stream(futures_util::stream::pending::<
            Result<hyper::body::Bytes, std::io::Error>,
        >()))
        .unwrap();
    let error = client
        .check_response(response.into(), false, Some(&epoch), ErrorDetails::Default)
        .await
        .unwrap_err();
    assert!(matches!(error, DaemonClientError::Committed {
        code: ApiErrorCode::StartFailed, cursor, message: None,
    } if cursor.revision == 3));
}

#[tokio::test]
async fn malformed_unix_json_uses_the_redacted_decode_error() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("api.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let mut used = 0;
        while !request[..used].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let count = stream.read(&mut request[used..]).await.unwrap();
            assert!(count > 0, "request must contain complete HTTP headers");
            used += count;
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{")
            .await
            .unwrap();
    });
    let client = unix_client(&path).unwrap();
    let result = client
        .request_json::<serde_json::Value>(client.http.get("http://localhost/operation"))
        .await;
    assert!(matches!(
        result,
        Err(DaemonClientError::AuthenticatedDecode)
    ));
    server.await.unwrap();
}

async fn execute_unix_test(
    path: &std::path::Path,
    request: reqwest::Request,
) -> Result<reqwest::Response, DaemonClientError> {
    UnixTransport::new(path, verify_test_peer)
        .execute(request, None)
        .await
}

#[tokio::test]
async fn rejected_unix_peer_gets_no_http_bytes_and_never_uses_tcp() {
    use tokio::io::AsyncReadExt;

    fn reject(stream: &tokio::net::UnixStream, pid: Option<u32>) -> Result<(), DaemonClientError> {
        assert_eq!(pid, Some(42));
        assert!(stream.peer_cred().is_ok());
        Err(DaemonClientError::PeerIdentity)
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("api.sock");
    let unix = tokio::net::UnixListener::bind(&path).unwrap();
    let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = DaemonClient::new_unix(UnixTransport::new(path, reject)).unwrap();
    client.sessions_url = sessions_url(&format!("http://{}", tcp.local_addr().unwrap())).unwrap();
    let seen = tokio::spawn(async move {
        let (mut peer, _) = unix.accept().await.unwrap();
        assert_eq!(peer.read(&mut [0u8]).await.unwrap(), 0);
    });
    assert!(matches!(
        client.runtime_info_for_peer(42).await,
        Err(DaemonClientError::PeerIdentity)
    ));
    tokio::time::timeout(Duration::from_secs(5), seen)
        .await
        .unwrap()
        .unwrap();
    let tcp_accept = tcp.accept();
    tokio::pin!(tcp_accept);
    assert!(futures_util::poll!(&mut tcp_accept).is_pending());
}
