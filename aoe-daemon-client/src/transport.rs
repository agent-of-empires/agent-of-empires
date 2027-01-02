//! Native HTTP transport. Unix identity is checked on the connected stream.

#[cfg(unix)]
use std::path::Path;

use std::future::Future;

use super::DaemonClientError;

const PATH_SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'/')
    .add(b'?')
    .add(b'#')
    .add(b'%')
    .add(b'"')
    .add(b'<')
    .add(b'>')
    .add(b'\\')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

pub fn path_segment(value: &str) -> Result<percent_encoding::PercentEncode<'_>, DaemonClientError> {
    // URL parsers normalize even percent-encoded dot segments.
    if matches!(value, "" | "." | "..") {
        return Err(DaemonClientError::InvalidPathSegment);
    }
    Ok(percent_encoding::utf8_percent_encode(value, PATH_SEGMENT))
}

/// Authorize the connected Unix peer before HTTP sends any bytes.
/// If a PID is supplied, authorization must also match that process.
#[cfg(unix)]
pub type VerifyPeer = fn(&tokio::net::UnixStream, Option<u32>) -> Result<(), DaemonClientError>;

#[cfg(unix)]
#[derive(Clone)]
pub struct UnixTransport {
    path: std::path::PathBuf,
    verify_peer: VerifyPeer,
}

#[cfg(unix)]
impl UnixTransport {
    pub fn new(path: impl Into<std::path::PathBuf>, verify_peer: VerifyPeer) -> Self {
        Self {
            path: path.into(),
            verify_peer,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Connect and authorize the peer before handing the stream to a protocol.
    pub async fn connect(
        &self,
        expected_pid: Option<u32>,
    ) -> Result<tokio::net::UnixStream, DaemonClientError> {
        connect_unix(&self.path, self.verify_peer, expected_pid).await
    }

    pub async fn execute(
        &self,
        request: reqwest::Request,
        expected_pid: Option<u32>,
    ) -> Result<reqwest::Response, DaemonClientError> {
        if super::preparation::matches(&request, "") {
            return super::preparation::execute(
                request,
                "",
                super::deadlines::SANDBOX_PREPARATION_WINDOW,
                |request, preparing| {
                    execute_unix_inner(
                        &self.path,
                        self.verify_peer,
                        expected_pid,
                        request,
                        preparing,
                    )
                },
            )
            .await;
        }
        execute_unix(&self.path, self.verify_peer, expected_pid, request).await
    }
}

/// Report the cause before the variant name is all that reaches a caller.
#[cfg(unix)]
fn unix_transport_error(stage: &'static str, error: impl std::error::Error) -> DaemonClientError {
    let source = error.source().map(ToString::to_string);
    tracing::debug!(
        target: "daemon.client",
        stage,
        %error,
        ?source,
        "daemon Unix transport failed"
    );
    DaemonClientError::UnixTransport
}

/// Report the deadline the body stream stopped at, then keep the timeout signal.
#[cfg(unix)]
fn body_timeout(deadline: tokio::time::Instant) -> std::io::Error {
    tracing::debug!(
        target: "daemon.client",
        ?deadline,
        "daemon Unix body deadline passed"
    );
    std::io::Error::from(std::io::ErrorKind::TimedOut)
}

#[cfg(unix)]
pub async fn connect_unix(
    path: &Path,
    verify_peer: VerifyPeer,
    expected_pid: Option<u32>,
) -> Result<tokio::net::UnixStream, DaemonClientError> {
    let stream = tokio::net::UnixStream::connect(path)
        .await
        .map_err(|error| unix_transport_error("connect", error))?;
    verify_peer(&stream, expected_pid)?;
    Ok(stream)
}

/// Execute against the configured daemon mount, not an arbitrary `api` segment
/// in the public request URL. The sessions URL retains both origin and prefix.
pub async fn execute(
    http: &reqwest::Client,
    request: reqwest::Request,
    sessions_url: &reqwest::Url,
) -> Result<reqwest::Response, DaemonClientError> {
    execute_with_preparation_window(
        http,
        request,
        sessions_url,
        super::deadlines::SANDBOX_PREPARATION_WINDOW,
    )
    .await
}

pub(super) async fn execute_with_preparation_window(
    http: &reqwest::Client,
    request: reqwest::Request,
    sessions_url: &reqwest::Url,
    window: std::time::Duration,
) -> Result<reqwest::Response, DaemonClientError> {
    if let Some(base_path) = preparation_base_path(&request, sessions_url) {
        return super::preparation::execute(request, base_path, window, |request, preparing| {
            execute_http(http, request, preparing)
        })
        .await;
    }
    execute_http(http, request, false).await
}

fn preparation_base_path<'a>(
    request: &reqwest::Request,
    sessions_url: &'a reqwest::Url,
) -> Option<&'a str> {
    let url = request.url();
    if request.method() != reqwest::Method::POST
        || url.scheme() != sessions_url.scheme()
        || url.host_str() != sessions_url.host_str()
        || url.port_or_known_default() != sessions_url.port_or_known_default()
    {
        return None;
    }
    sessions_url
        .path()
        .strip_suffix("/api/sessions")
        .filter(|base_path| super::preparation::matches(request, base_path))
}

async fn execute_http(
    http: &reqwest::Client,
    mut request: reqwest::Request,
    preparing: bool,
) -> Result<reqwest::Response, DaemonClientError> {
    if !preparing && request.timeout().is_none() {
        // Reqwest carries this same total budget into raw response body readers.
        // Preparation must remain uncapped until its response headers arrive.
        *request.timeout_mut() = Some(super::DEFAULT_TIMEOUT);
    }
    let deadline = (!preparing).then(|| request_deadline(&request));
    let mut response = optional_deadline(deadline, http.execute(request))
        .await?
        .map_err(request_error)?;
    let deadline = deadline.unwrap_or_else(|| tokio::time::Instant::now() + super::DEFAULT_TIMEOUT);
    response
        .extensions_mut()
        .insert(OperationDeadline(deadline));
    if preparing {
        // Unlike reqwest ordinary responses and the wrapped Unix body stream,
        // this body has no transport-owned timer after its renewable header wait.
        response.extensions_mut().insert(TextBodyDeadline(deadline));
    }
    Ok(response)
}

async fn optional_deadline<T>(
    deadline: Option<tokio::time::Instant>,
    future: impl Future<Output = T>,
) -> Result<T, DaemonClientError> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, future)
            .await
            .map_err(|_| DaemonClientError::Timeout),
        None => Ok(future.await),
    }
}

fn request_deadline(request: &reqwest::Request) -> tokio::time::Instant {
    tokio::time::Instant::now() + request.timeout().copied().unwrap_or(super::DEFAULT_TIMEOUT)
}

#[cfg(unix)]
async fn execute_unix(
    path: &Path,
    verify_peer: VerifyPeer,
    expected_pid: Option<u32>,
    request: reqwest::Request,
) -> Result<reqwest::Response, DaemonClientError> {
    execute_unix_inner(path, verify_peer, expected_pid, request, false).await
}

#[cfg(unix)]
async fn execute_unix_inner(
    path: &Path,
    verify_peer: VerifyPeer,
    expected_pid: Option<u32>,
    request: reqwest::Request,
    preparing: bool,
) -> Result<reqwest::Response, DaemonClientError> {
    use hyper::body::Body;
    use hyper::header::{HeaderValue, HOST};
    use std::future::poll_fn;
    use std::pin::Pin;
    use std::task::{ready, Poll};

    let deadline = (!preparing).then(|| request_deadline(&request));
    optional_deadline(deadline, async {
        let stream = connect_unix(path, verify_peer, expected_pid).await?;
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream))
                .await
                .map_err(|error| unix_transport_error("handshake", error))?;
        // The driver must outlive the response headers; request and body errors reach their callers.
        drop(tokio::spawn(connection));
        let mut request: hyper::Request<reqwest::Body> =
            request.try_into().map_err(request_error)?;
        if !request.headers().contains_key(HOST) {
            request
                .headers_mut()
                .insert(HOST, HeaderValue::from_static("localhost"));
        }
        let response = sender
            .send_request(request)
            .await
            .map_err(|error| unix_transport_error("send", error))?;
        let deadline =
            deadline.unwrap_or_else(|| tokio::time::Instant::now() + super::DEFAULT_TIMEOUT);
        let response = response.map(|body| {
            let chunks = futures_util::stream::try_unfold(body, move |mut body| async move {
                if tokio::time::Instant::now() >= deadline {
                    return Err(body_timeout(deadline));
                }
                let next_data = poll_fn(|cx| loop {
                    match ready!(Pin::new(&mut body).poll_frame(cx)) {
                        Some(Ok(frame)) => {
                            if let Ok(data) = frame.into_data() {
                                return Poll::Ready(Ok(Some(data)));
                            }
                        }
                        Some(Err(error)) => return Poll::Ready(Err(error)),
                        None => return Poll::Ready(Ok(None)),
                    }
                });
                let data = tokio::time::timeout_at(deadline, next_data)
                    .await
                    .map_err(|_| body_timeout(deadline))?
                    .map_err(std::io::Error::other)?;
                Ok(data.map(|data| (data, body)))
            });
            reqwest::Body::wrap_stream(chunks)
        });
        let mut response = reqwest::Response::from(response);
        response
            .extensions_mut()
            .insert(OperationDeadline(deadline));
        Ok(response)
    })
    .await?
}

#[derive(Clone, Copy)]
pub(super) struct OperationDeadline(pub(super) tokio::time::Instant);

#[derive(Clone, Copy)]
struct TextBodyDeadline(tokio::time::Instant);

/// The text consumer needs an outer timer only when the transport has none.
/// Ordinary reqwest and Unix body streams already enforce their own deadline.
#[doc(hidden)]
pub fn text_body_deadline(response: &reqwest::Response) -> Option<tokio::time::Instant> {
    response
        .extensions()
        .get::<TextBodyDeadline>()
        .map(|deadline| deadline.0)
}

pub fn response_deadline(response: &reqwest::Response) -> tokio::time::Instant {
    response
        .extensions()
        .get::<OperationDeadline>()
        .map_or_else(
            || tokio::time::Instant::now() + super::DEFAULT_TIMEOUT,
            |deadline| deadline.0,
        )
}

pub fn request_error(mut error: reqwest::Error) -> DaemonClientError {
    // The query can hold what the user typed in a search.
    if let Some(url) = error.url_mut() {
        url.set_query(None);
    }
    tracing::debug!(
        target: "daemon.client",
        ?error,
        is_timeout = error.is_timeout(),
        is_connect = error.is_connect(),
        is_request = error.is_request(),
        is_body = error.is_body(),
        is_decode = error.is_decode(),
        "daemon request failed"
    );
    if error.is_timeout() {
        DaemonClientError::Timeout
    } else {
        DaemonClientError::Transport
    }
}
