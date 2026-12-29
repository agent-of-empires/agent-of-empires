//! Validate and render a daemon snapshot after a two-frame WebSocket exchange.
//! Production reads acquire a local Daemon only after its socket is proven absent.

mod endpoint;
#[cfg(test)]
pub(crate) mod pack;
#[cfg(test)]
mod pack_tests;
mod render;
pub(crate) mod validation;

use crate::acp::client::passphrase_session::PassphraseSessionCache;
use std::time::Duration;
use tokio::time::Instant;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::{CapacityError, Error as WsError, ProtocolError};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, WebSocketConfig};
use tokio_tungstenite::tungstenite::Utf8Bytes;

use aoe_daemon_client::runtime_read::{
    parse_hello, parse_snapshot, validate_cross_message, FrameParseError, CONNECTION_BUDGET,
    MESSAGE_LIMIT,
};

pub(crate) use self::endpoint::env_url_is_unset;
/// Re-exported so an out-of-process harness can aim a read at a chosen
/// endpoint; production callers use [`read_request_source`].
pub use self::endpoint::ReadRequestSource;
use self::endpoint::SelectedEndpoint;
use self::validation::{validate_hello, validate_snapshot};
use super::group::GroupListArgs;
use super::list::ListArgs;
use super::project::ProjectListArgs;
use super::session::ShowArgs;
use super::status::StatusArgs;
use super::{Cli, Commands};

const CLOSE_BUDGET: Duration = Duration::from_millis(200);

#[derive(Clone, Copy)]
pub enum ScopedCommand<'a> {
    List(&'a ListArgs),
    Status(&'a StatusArgs),
    Show(&'a ShowArgs),
    ListTrash,
    GroupList(&'a GroupListArgs),
    Profile,
    ProjectList(&'a ProjectListArgs),
}

pub fn classify(command: Option<&Commands>) -> Option<ScopedCommand<'_>> {
    match command? {
        Commands::List(args) => Some(ScopedCommand::List(args)),
        Commands::Status(args) => Some(ScopedCommand::Status(args)),
        Commands::Session {
            command: super::session::SessionCommands::Show(args),
        } => Some(ScopedCommand::Show(args)),
        Commands::Session {
            command: super::session::SessionCommands::ListTrash,
        } => Some(ScopedCommand::ListTrash),
        Commands::Group {
            command: super::group::GroupCommands::List(args),
        } => Some(ScopedCommand::GroupList(args)),
        Commands::Profile {
            command: Some(super::profile::ProfileCommands::List) | None,
        } => Some(ScopedCommand::Profile),
        Commands::Project {
            command: super::project::ProjectCommands::List(args),
        } => Some(ScopedCommand::ProjectList(args)),
        _ => None,
    }
}

/// Stable failure codes emitted by scoped runtime reads.
pub(crate) const EMITTABLE_CODES: &[&str] = &[
    // `parser_error` is clap's, raised before any read begins.
    "parser_error",
    "anchored_alias_unavailable",
    "cityhall_mode",
    "close_timeout",
    "connection_closed",
    "default_missing",
    "establishment_timeout",
    "freshness_unavailable",
    "frame_limit",
    "health_degraded",
    "invalid_endpoint",
    "invalid_token",
    "marker_identity",
    "marker_invalid",
    "marker_missing",
    "peer_identity",
    "profile_missing",
    "protocol_mismatch",
    "publisher_absent",
    "renderer_internal",
    "schema_invalid",
    "session_ambiguous",
    "session_missing",
    "socket_identity",
    "server_error",
    "unauthorized",
    "unavailable",
];

/// The code a caller-chosen-exit refusal carries: the renderer refused on the
/// user's own state, not on the wire.
pub const RENDERER_INTERNAL: &str = "renderer_internal";

/// Format a runtime refusal code for CLI stderr.
pub fn read_sentence(code: &str) -> String {
    if code == "protocol_mismatch" {
        return "daemon read: protocol_mismatch\nClient and daemon protocol versions differ. Restart the target daemon on its host with `aoe serve --restart` (or its service manager); update that host's aoe installation if needed.\n".into();
    }
    if code == "cityhall_mode" {
        return "daemon read: cityhall_mode\nCityHall mode refuses runtime CLI reads from this caller. This is a mode restriction, not an authentication failure. Check the deployment mode with its administrator; retrying authentication will not enable these reads.\n".into();
    }
    if matches!(code, "peer_identity" | "marker_identity") {
        return format!("daemon read: {code}\nThe Daemon identity could not be verified. Check the expected Daemon, app/build namespace and CLI/Daemon versions. For local connections, inspect socket and publication ownership through the Daemon's manager. Do not remove publication artifacts or start another Daemon while ownership is uncertain.\n");
    }
    if matches!(
        code,
        "publisher_absent" | "establishment_timeout" | "marker_missing" | "unavailable"
    ) {
        return format!("daemon read: {code}\nReconnect to the selected daemon and retry. Check --daemon-url or AOE_DAEMON_URL; local storage is never used as a fallback.\n");
    }
    format!("daemon read: {code}\n")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscoveryBoundary {
    Refused,
    LocalAbsent,
}

#[derive(Debug)]
pub(crate) struct ReadFailure {
    code: &'static str,
    exit: i32,
    /// Exact user-facing diagnosis when a stable wire code cannot name the cause.
    exact: Option<String>,
    attempt_close: bool,
    boundary: DiscoveryBoundary,
}

impl ReadFailure {
    pub(crate) fn pre(code: &'static str) -> Self {
        Self::refusal(code, 2, false)
    }

    pub(crate) fn post(code: &'static str) -> Self {
        Self::refusal(code, 4, true)
    }

    pub(crate) fn local_absence() -> Self {
        let mut failure = Self::pre("marker_missing");
        failure.boundary = DiscoveryBoundary::LocalAbsent;
        failure
    }

    pub(crate) fn post_no_close(code: &'static str) -> Self {
        Self::refusal(code, 4, false)
    }

    /// Pre-admission diagnosis; it does not authorize a connection.
    pub(crate) fn pre_exact(code: &'static str, message: impl Into<String>) -> Self {
        let mut failure = Self::refusal(code, 2, false);
        failure.exact = Some(message.into());
        failure
    }
    fn refusal(code: &'static str, exit: i32, attempt_close: bool) -> Self {
        debug_assert!(
            EMITTABLE_CODES.contains(&code),
            "{code} is not in the emittable code set"
        );
        Self {
            code,
            exit,
            exact: None,
            attempt_close,
            boundary: DiscoveryBoundary::Refused,
        }
    }

    /// Preserve the renderer's chosen exit status and exact message.
    pub(crate) fn exit(exit: i32, message: impl Into<String>) -> Self {
        Self::exit_with(exit, message.into())
    }

    /// User-state refusal with its stable code and local CLI exit/message.
    pub(crate) fn refuse(code: &'static str, exit: i32, message: impl Into<String>) -> Self {
        let mut failure = Self::refusal(code, exit, true);
        failure.exact = Some(message.into());
        failure
    }

    fn exit_with(exit: i32, message: String) -> Self {
        Self::refuse(RENDERER_INTERNAL, exit, message)
    }

    #[cfg(test)]
    pub(crate) fn code(&self) -> &str {
        self.code
    }
}

#[derive(Debug)]
pub struct ReadOutcome {
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub exit: i32,
}

impl From<ReadFailure> for ReadOutcome {
    fn from(error: ReadFailure) -> Self {
        let message = match error.exact {
            Some(exact) => exact,
            None => read_sentence(error.code),
        };
        Self {
            stdout: None,
            stderr: Some(message),
            exit: error.exit,
        }
    }
}

pub fn read_request_source(cli: &Cli) -> ReadRequestSource {
    endpoint::read_request_source(cli)
}

/// Read an already published endpoint without acquiring or starting a Daemon.
pub async fn attempt(command: ScopedCommand<'_>, source: &ReadRequestSource) -> ReadOutcome {
    let mut peer = None;
    let session = PassphraseSessionCache::default();
    let result = execute_inner(command, source, &mut peer, &session).await;
    finish(result, source, peer, session).await
}

/// Acquire a local Daemon only after definitive absence, then read it once.
pub async fn run(command: ScopedCommand<'_>, source: &ReadRequestSource) -> ReadOutcome {
    let mut peer = None;
    let session = PassphraseSessionCache::default();
    let result = execute_inner(command, source, &mut peer, &session).await;
    let result = match result {
        Err(error)
            if error.boundary == DiscoveryBoundary::LocalAbsent
                && source.explicit_url.is_none()
                && !source.env_url_is_set() =>
        {
            acquire_local_read(command, source).await
        }
        result => result,
    };
    finish(result, source, peer, session).await
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn acquire_local_read(
    command: ScopedCommand<'_>,
    source: &ReadRequestSource,
) -> Result<render::Projection, ReadFailure> {
    crate::cli::daemon_start::require_local_read_daemon()
        .await
        .map_err(|error| {
            ReadFailure::pre_exact(
                "unavailable",
                format!("daemon read: unavailable\n{error}\n"),
            )
        })?;
    // A local read is over a Unix socket: no peer address, no passphrase login.
    execute_inner(
        command,
        source,
        &mut None,
        &PassphraseSessionCache::default(),
    )
    .await
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn acquire_local_read(
    _command: ScopedCommand<'_>,
    _source: &ReadRequestSource,
) -> Result<render::Projection, ReadFailure> {
    Err(ReadFailure::pre_exact(
        "unavailable",
        "daemon read: unavailable\nThis client has no local Daemon backend. Set --daemon-url <url> or AOE_DAEMON_URL to an existing daemon and configure its authentication.\n",
    ))
}

/// Long enough for a healthy update check (about 0.3 to 0.6 s) to finish and refresh
/// its cache; a hung endpoint costs this instead of the client's 5 s timeouts.
const UPDATE_NOTICE_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

async fn bounded_notice(
    budget: std::time::Duration,
    notice: impl std::future::Future<Output = Option<String>>,
) -> Option<String> {
    tokio::time::timeout(budget, notice).await.ok().flatten()
}

/// The plugin notice of the Daemon this command read, not of this machine's files.
/// A URL target reuses the read's normalized endpoint, login session and, like it,
/// no proxy. `peer` is the address the read connected to.
async fn plugin_notice(
    source: &ReadRequestSource,
    peer: Option<std::net::SocketAddr>,
    session: PassphraseSessionCache,
) -> Option<String> {
    use crate::acp::client::HttpClient;

    let (client, how) = match endpoint::select_endpoint(source).ok()? {
        SelectedEndpoint::Local => (
            HttpClient::new(crate::acp::client::locate_daemon().await.ok()?),
            "run: aoe plugin outdated",
        ),
        SelectedEndpoint::Http { request } => {
            // A passphrase session lives at the login base. Without one, keep the
            // name, which the Daemon's host check may require.
            let base = if std::env::var_os("AOE_DAEMON_PASSPHRASE").is_some() {
                endpoint::login_base(request.uri(), peer?)?
            } else {
                endpoint::http_base(request.uri())?
            };
            let endpoint = crate::daemon::DaemonEndpoint::new(
                base,
                endpoint::bearer(&request),
                crate::daemon::Source::Env,
            );
            // `aoe plugin outdated` checks this machine, so it is not named here.
            (
                HttpClient::direct(endpoint, session),
                "review in that Daemon's dashboard",
            )
        }
    };
    let pending = client.ok()?.pending_plugin_updates().await.ok()?;
    crate::plugin::update_check::notice(&pending, how)
}

async fn finish(
    result: Result<render::Projection, ReadFailure>,
    source: &ReadRequestSource,
    peer: Option<std::net::SocketAddr>,
    session: PassphraseSessionCache,
) -> ReadOutcome {
    match result {
        Ok(projection) => {
            let notice = if projection.session_table {
                let (core, plugins) = tokio::join!(
                    bounded_notice(UPDATE_NOTICE_BUDGET, crate::update::update_notice()),
                    bounded_notice(UPDATE_NOTICE_BUDGET, plugin_notice(source, peer, session)),
                );
                (core.is_some() || plugins.is_some())
                    .then(|| core.into_iter().chain(plugins).collect::<String>())
            } else {
                None
            };
            let stderr = match (projection.stderr, notice) {
                (Some(mut diagnostics), Some(notice)) => {
                    diagnostics.push_str(&notice);
                    Some(diagnostics)
                }
                (diagnostics, None) => diagnostics,
                (None, notice) => notice,
            };
            ReadOutcome {
                stdout: Some(projection.stdout),
                stderr,
                exit: projection.exit,
            }
        }
        Err(mut error) => {
            if error.exact.is_none()
                && source.explicit_url.is_none()
                && !source.env_url_is_set()
                && matches!(
                    error.code,
                    "publisher_absent" | "establishment_timeout" | "marker_missing" | "unavailable"
                )
            {
                error.exact = Some(format!(
                    "daemon read: {}\nThe local Daemon's runtime read is unavailable. \
                     Check its mode, CLI/Daemon versions and publication diagnostics. \
                     When appropriate, restart the local \
                     Daemon through its service manager or `aoe serve --restart`, then retry. \
                     Local storage is never used as a fallback.\n",
                    error.code
                ));
            }
            error.into()
        }
    }
}

async fn execute_inner(
    command: ScopedCommand<'_>,
    source: &ReadRequestSource,
    peer: &mut Option<std::net::SocketAddr>,
    session: &PassphraseSessionCache,
) -> Result<render::Projection, ReadFailure> {
    let endpoint = endpoint::select_endpoint(source)?;
    let establishment_deadline = Instant::now() + CONNECTION_BUDGET;
    match endpoint {
        SelectedEndpoint::Local => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let _ = establishment_deadline;
                let path = crate::daemon::host_transport::local_socket_path()
                    .map_err(|_| ReadFailure::pre("unavailable"))?;
                execute_local_api(command, source, &path).await
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                let _ = establishment_deadline;
                Err(ReadFailure::local_absence())
            }
        }
        SelectedEndpoint::Http { request } => {
            let local_home = loopback_home(&request);
            // Preserve the environment target's shorter establishment budget.
            let connect_deadline = if source.explicit_url.is_none() {
                establishment_deadline.min(Instant::now() + Duration::from_secs(1))
            } else {
                establishment_deadline
            };
            let stream = tokio::time::timeout_at(connect_deadline, connect_http(request.uri()))
                .await
                .map_err(|_| ReadFailure::pre("establishment_timeout"))?
                .map_err(|_| ReadFailure::post("publisher_absent"))?;
            *peer = stream.peer_addr().ok();
            let stream =
                upgrade_http(*request, stream, source, establishment_deadline, session).await?;
            exchange_stream(
                stream,
                establishment_deadline,
                ExpectedPeer::Remote,
                local_home.as_deref(),
                command,
                source,
            )
            .await
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn execute_local_api(
    command: ScopedCommand<'_>,
    source: &ReadRequestSource,
    path: &std::path::Path,
) -> Result<render::Projection, ReadFailure> {
    let deadline = Instant::now() + CONNECTION_BUDGET;
    let stream = tokio::time::timeout_at(deadline, async {
        let stream = crate::daemon::host_transport::connect_unix(path)
            .await
            .map_err(|error| match error {
                crate::daemon::DaemonClientError::PeerIdentity => ReadFailure::pre("peer_identity"),
                _ => ReadFailure::local_absence(),
            })?;
        let request = "ws://localhost/api/runtime/read/ws"
            .into_client_request()
            .map_err(|_| ReadFailure::pre("invalid_endpoint"))?;
        tokio_tungstenite::client_async_with_config(request, stream, Some(websocket_config()))
            .await
            .map(|(stream, _)| stream)
            .map_err(map_upgrade_error)
    })
    .await
    .map_err(|_| ReadFailure::pre("establishment_timeout"))??;
    let home = dirs::home_dir();
    exchange_stream(
        stream,
        deadline,
        ExpectedPeer::ApiUnix,
        home.as_deref(),
        command,
        source,
    )
    .await
}

async fn connect_http(
    uri: &tokio_tungstenite::tungstenite::http::Uri,
) -> Result<tokio::net::TcpStream, std::io::Error> {
    let (host, port) = host_port(uri)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid endpoint"))?;
    if host.eq_ignore_ascii_case("localhost") {
        let addresses = [
            std::net::SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), port),
            std::net::SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), port),
        ];
        tokio::net::TcpStream::connect(addresses.as_slice()).await
    } else {
        tokio::net::TcpStream::connect((host, port)).await
    }
}

async fn upgrade_http(
    mut request: tokio_tungstenite::tungstenite::handshake::client::Request,
    mut stream: tokio::net::TcpStream,
    source: &ReadRequestSource,
    deadline: Instant,
    session: &PassphraseSessionCache,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    ReadFailure,
> {
    use crate::acp::client::discovery::resolved_passphrase;
    use crate::acp::client::passphrase_session;
    use crate::daemon::{DaemonEndpoint, Source};

    let peer = stream
        .peer_addr()
        .map_err(|_| ReadFailure::post("unavailable"))?;
    let had_bearer = request.headers().contains_key("Authorization");
    let auth = if std::env::var_os("AOE_DAEMON_PASSPHRASE").is_some() {
        let base = endpoint::login_base(request.uri(), peer)
            .ok_or_else(|| ReadFailure::pre("invalid_endpoint"))?;
        let bearer = endpoint::bearer(&request);
        let endpoint = DaemonEndpoint::new(base, bearer, Source::Env);
        resolved_passphrase(&endpoint)
            .is_some()
            .then(|| (endpoint, session.clone()))
    } else {
        None
    };
    // A bearer goes first. A 401 on it falls back to one passphrase login, which then
    // replaces the bearer, the same order the HTTP client uses.
    let mut login_now = !had_bearer;
    let mut refreshed = false;
    loop {
        let mut had_cached_session = false;
        if let Some((endpoint, cache)) = &auth {
            let session = match cache.get(endpoint) {
                Some(session) => {
                    had_cached_session = true;
                    Some(session)
                }
                None if login_now => Some(
                    tokio::time::timeout_at(deadline, passphrase_session::login(endpoint, cache))
                        .await
                        .map_err(|_| ReadFailure::post("unavailable"))?
                        .map_err(map_login_error)?,
                ),
                None => None,
            };
            if let Some(session) = session {
                request.headers_mut().remove("Authorization");
                request.headers_mut().insert(
                    "Cookie",
                    session
                        .cookie
                        .parse()
                        .map_err(|_| ReadFailure::post("unauthorized"))?,
                );
                request.headers_mut().insert(
                    "X-Aoe-Device-Binding",
                    session
                        .binding_secret
                        .parse()
                        .map_err(|_| ReadFailure::post("unauthorized"))?,
                );
            }
        }
        let result = tokio::time::timeout_at(
            deadline,
            tokio_tungstenite::client_async_tls_with_config(
                request,
                stream,
                Some(websocket_config()),
                None,
            ),
        )
        .await
        .map_err(|_| ReadFailure::post("unavailable"))?;
        match result {
            Ok((stream, _)) => return Ok(stream),
            Err(WsError::Http(response))
                if response.status().as_u16() == 401
                    && auth.is_some()
                    && ((had_cached_session && !refreshed) || !login_now) =>
            {
                let (endpoint, cache) = auth.as_ref().expect("passphrase auth");
                if had_cached_session {
                    cache.invalidate(endpoint);
                    refreshed = true;
                }
                login_now = true;
                request = match endpoint::select_endpoint(source)? {
                    SelectedEndpoint::Http { request } => *request,
                    SelectedEndpoint::Local => unreachable!("captured HTTP source"),
                };
                stream = tokio::time::timeout_at(deadline, tokio::net::TcpStream::connect(peer))
                    .await
                    .map_err(|_| ReadFailure::post("unavailable"))?
                    .map_err(|_| ReadFailure::post("unavailable"))?;
            }
            Err(error) => return Err(map_upgrade_error(error)),
        }
    }
}

fn map_login_error(error: crate::acp::client::HttpError) -> ReadFailure {
    use crate::acp::client::HttpError;
    match error {
        HttpError::Unauthorized => map_http_status(401),
        HttpError::Server { status, .. } => map_http_status(status.as_u16()),
        _ => ReadFailure::post("unavailable"),
    }
}

fn map_http_status(status: u16) -> ReadFailure {
    if matches!(status, 401 | 403) {
        ReadFailure::post("unauthorized")
    } else {
        ReadFailure::post("server_error")
    }
}

/// Connect target with IPv6 brackets removed and the scheme's default port.
fn host_port(uri: &tokio_tungstenite::tungstenite::http::Uri) -> Result<(&str, u16), ReadFailure> {
    let host = uri
        .host()
        .map(endpoint::unbracketed)
        .filter(|host| !host.is_empty())
        .ok_or_else(|| ReadFailure::pre("invalid_endpoint"))?;
    let port = uri.port_u16().unwrap_or(match uri.scheme_str() {
        Some("wss") | Some("https") => 443,
        _ => 80,
    });
    Ok((host, port))
}

/// Collapse this host’s paths only for literals and the localhost name pinned by connect_http.
fn loopback_home(
    request: &tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Option<std::path::PathBuf> {
    crate::daemon::is_loopback_host(request.uri().host()?)
        .then(dirs::home_dir)
        .flatten()
}

fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MESSAGE_LIMIT))
        .max_frame_size(Some(MESSAGE_LIMIT))
}

#[derive(Debug)]
enum ExpectedPeer {
    Remote,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ApiUnix,
}

async fn exchange_stream<S>(
    stream: tokio_tungstenite::WebSocketStream<S>,
    deadline: Instant,
    expected: ExpectedPeer,
    local_home: Option<&std::path::Path>,
    command: ScopedCommand<'_>,
    source: &ReadRequestSource,
) -> Result<render::Projection, ReadFailure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match tokio::time::timeout_at(
        deadline,
        exchange_inner(stream, deadline, expected, local_home, command, source),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(ReadFailure::post("connection_closed")),
    }
}

async fn exchange_inner<S>(
    mut stream: tokio_tungstenite::WebSocketStream<S>,
    deadline: Instant,
    expected: ExpectedPeer,
    local_home: Option<&std::path::Path>,
    command: ScopedCommand<'_>,
    source: &ReadRequestSource,
) -> Result<render::Projection, ReadFailure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let server_closes = matches!(&expected, ExpectedPeer::ApiUnix);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let server_closes = false;
    let hello_text = match read_application(&mut stream).await {
        Ok(text) => text,
        Err(error) => return Err(error),
    };
    let hello = match parse_hello(hello_text.as_bytes()) {
        Ok(hello) => hello,
        Err(FrameParseError::ProtocolVersion) => {
            return Err(ReadFailure::post_no_close("protocol_mismatch"))
        }
        Err(FrameParseError::Schema) => return Err(ReadFailure::post_no_close("schema_invalid")),
    };
    if let Err(code) = validate_hello(&hello) {
        return Err(ReadFailure::post_no_close(code));
    }
    let snapshot_text = match read_application(&mut stream).await {
        Ok(text) => text,
        Err(error) => return Err(error),
    };
    let snapshot = match parse_snapshot(snapshot_text.as_bytes()) {
        Ok(snapshot) => snapshot,
        Err(_) => {
            return finish_with_close(
                &mut stream,
                deadline,
                Err(ReadFailure::post("schema_invalid")),
                server_closes,
            )
            .await
        }
    };
    if let Err(code) = validate_snapshot(&snapshot) {
        return finish_with_close(
            &mut stream,
            deadline,
            Err(ReadFailure::post(code)),
            server_closes,
        )
        .await;
    }
    if let Err(code) = validate_cross_message(&hello, &snapshot, None) {
        return finish_with_close(
            &mut stream,
            deadline,
            Err(ReadFailure::post(code)),
            server_closes,
        )
        .await;
    }
    let projection = render::evaluate(&command, &snapshot, source, local_home);
    finish_with_close(&mut stream, deadline, projection, server_closes).await
}

async fn read_application<S>(
    stream: &mut tokio_tungstenite::WebSocketStream<S>,
) -> Result<Utf8Bytes, ReadFailure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(text))) => return Ok(text),
            Some(Ok(Message::Pong(_))) => {}
            Some(Ok(Message::Ping(_))) => {
                // tungstenite queues exactly one identical Pong and flushes it on the next I/O.
            }
            Some(Ok(Message::Close(_))) => {
                return Err(ReadFailure::post("connection_closed"));
            }
            Some(Ok(Message::Binary(_))) => {
                return Err(ReadFailure::post("schema_invalid"));
            }
            Some(Ok(Message::Frame(_))) => {
                return Err(ReadFailure::post("schema_invalid"));
            }
            Some(Err(WsError::Capacity(
                CapacityError::MessageTooLong { .. } | CapacityError::TooManyHeaders,
            ))) => return Err(ReadFailure::post("frame_limit")),
            Some(Err(WsError::Protocol(ProtocolError::ControlFrameTooBig))) => {
                return Err(ReadFailure::post("frame_limit"))
            }
            Some(Err(
                WsError::ConnectionClosed
                | WsError::AlreadyClosed
                | WsError::Io(_)
                | WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake),
            )) => return Err(peer_gone()),
            Some(Err(WsError::Protocol(_)))
            | Some(Err(WsError::Utf8(_)))
            | Some(Err(WsError::AttackAttempt)) => return Err(ReadFailure::post("schema_invalid")),
            Some(Err(_)) => return Err(ReadFailure::post("unavailable")),
            None => return Err(peer_gone()),
        }
    }
}

/// A peer that is already gone: the connection is closed, so there is nobody
/// left to send a close frame to and the refusal stands on its own.
fn peer_gone() -> ReadFailure {
    let mut failure = ReadFailure::post("connection_closed");
    failure.attempt_close = false;
    failure
}

/// Close failure replaces success, never the refusal that already caused the close.
async fn finish_with_close<S>(
    stream: &mut tokio_tungstenite::WebSocketStream<S>,
    deadline: Instant,
    result: Result<render::Projection, ReadFailure>,
    server_closes: bool,
) -> Result<render::Projection, ReadFailure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if result.as_ref().is_err_and(|error| !error.attempt_close) {
        return result;
    }
    let closed = if server_closes {
        close_from_server(stream, deadline).await
    } else {
        close_local(stream, deadline).await
    };
    match (result, closed) {
        (Err(error), _) => Err(error),
        (Ok(projection), Ok(())) => Ok(projection),
        (Ok(_), Err(close)) => Err(close),
    }
}

async fn close_from_server<S>(
    stream: &mut tokio_tungstenite::WebSocketStream<S>,
    deadline: Instant,
) -> Result<(), ReadFailure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let budget = CLOSE_BUDGET.min(deadline.saturating_duration_since(Instant::now()));
    tokio::time::timeout(budget, async {
        loop {
            match stream.next().await {
                Some(Ok(Message::Close(_))) => return Ok(()),
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return Err(ReadFailure::post("close_timeout")),
            }
        }
    })
    .await
    .map_err(|_| ReadFailure::post("close_timeout"))?
}

async fn close_local<S>(
    stream: &mut tokio_tungstenite::WebSocketStream<S>,
    deadline: Instant,
) -> Result<(), ReadFailure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let now = Instant::now();
    if now >= deadline {
        return Err(ReadFailure::post("connection_closed"));
    }
    let budget = CLOSE_BUDGET.min(deadline.saturating_duration_since(now));
    let frame = CloseFrame {
        code: CloseCode::Normal,
        reason: "".into(),
    };
    match tokio::time::timeout(budget, stream.send(Message::Close(Some(frame)))).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(WsError::ConnectionClosed | WsError::AlreadyClosed)) => Ok(()),
        Ok(Err(_)) | Err(_) => Err(ReadFailure::post("close_timeout")),
    }
}

fn map_upgrade_error(error: WsError) -> ReadFailure {
    use crate::daemon::ApiErrorCode;

    match error {
        WsError::Http(response) if response.status().as_u16() == 404 => {
            let mut failure = ReadFailure::post("server_error");
            failure.exact = Some(
                "daemon read: server_error\nThe runtime-read route was not found. Check the selected URL and proxy routing. If the daemon predates this CLI, update it and restart it on its host with `aoe serve --restart` (or its service manager).\n".into(),
            );
            failure
        }
        WsError::Http(response)
            if ApiErrorCode::from_headers(response.status(), response.headers(), false)
                == Some(ApiErrorCode::CityhallMode) =>
        {
            ReadFailure::post("cityhall_mode")
        }
        WsError::Http(response) => map_http_status(response.status().as_u16()),
        _ => ReadFailure::post("unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::ffi::OsString;

    #[tokio::test]
    #[serial_test::serial]
    async fn invalid_environment_and_explicit_config_both_refuse() {
        let cli = Cli::parse_from(["aoe", "list"]);
        for (url, token, phrase) in [
            ("not a URL", None, ""),
            ("http://192.0.2.1:9", Some("secret"), ""),
            ("http://192.0.2.1:9", None, "phrase"),
            ("https://example.invalid", Some("bad token"), ""),
        ] {
            let _env =
                crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", phrase)]);
            for explicit in [false, true] {
                let source = ReadRequestSource {
                    explicit_url: explicit.then(|| url.into()),
                    env_url: (!explicit).then(|| OsString::from(url)),
                    token: token.map(OsString::from),
                    explicit_profile: None,
                    env_profile: None,
                };
                let outcome = attempt(classify(cli.command.as_ref()).unwrap(), &source).await;
                assert_eq!(outcome.exit, 2);
                assert_eq!(outcome.stdout, None);
            }
        }
    }

    /// A close failure cannot replace the refusal that prompted it.
    #[tokio::test]
    async fn a_failed_close_never_replaces_the_failure_that_caused_it() {
        for server_closes in [false, true] {
            let mut stream = broken_stream().await;
            let deadline = Instant::now() + CONNECTION_BUDGET;
            for code in ["schema_invalid", "profile_missing", "freshness_unavailable"] {
                let error = finish_with_close(
                    &mut stream,
                    deadline,
                    Err(ReadFailure::post(code)),
                    server_closes,
                )
                .await
                .expect_err("the read failed");
                assert_eq!(error.code(), code, "{code} must survive a broken close");
            }
        }
    }

    /// A client-side stream whose peer is gone: every write fails, which is
    /// what a close to a stalled or reset peer looks like from here.
    async fn broken_stream() -> tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream> {
        let (stream, peer) = tokio::io::duplex(1024);
        drop(peer);
        tokio_tungstenite::WebSocketStream::from_raw_socket(
            stream,
            tokio_tungstenite::tungstenite::protocol::Role::Client,
            None,
        )
        .await
    }
    #[tokio::test]
    #[serial_test::serial]
    async fn localhost_passphrase_reads_reuse_a_session_and_relogin_after_revocation() {
        use crate::server::test_support;
        use crate::session::test_support::EnvGuard;
        use std::sync::Arc;
        let mut _env = test_support::RuntimeEnvGuard::read_lock();
        let dir = tempfile::tempdir().unwrap();
        _env.bind(dir.path());
        let phrase = "runtime read passphrase evidence";
        let _phrase = EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", phrase)]);
        crate::session::create_profile("main").unwrap();
        let mut row = crate::session::Instance::new("passphrase read evidence", "/repo");
        row.id = "passphrase-read".into();
        row.source_profile = "main".into();
        row.tool = "claude".into();
        test_support::seed_instances_on_disk_for_test("main", vec![row.clone()]);
        let state = test_support::build_test_app_state_with_policy_configured(
            vec![row],
            vec!["localhost".into(), "127.0.0.1".into()],
            Vec::new(),
            None,
            |state| {
                state.login_manager =
                    Arc::new(crate::server::login::LoginManager::new(Some(phrase)));
                state.behind_tunnel = true;
                state.auth_mode = "passphrase";
            },
        );
        test_support::accept_runtime_read_cache_for_test(&state).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app =
            axum::Router::new().nest("/base", test_support::build_router_for_test(state.clone()));
        let shutdown = state.shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .unwrap();
        });
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let recording = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", recording.local_addr().unwrap());
        let proxy_requests = Arc::new(AtomicUsize::new(0));
        let stopped = tokio_util::sync::CancellationToken::new();
        let proxy = tokio::spawn({
            let requests = proxy_requests.clone();
            let stopped = stopped.clone();
            async move {
                loop {
                    let (mut socket, _) = tokio::select! {
                        _ = stopped.cancelled() => break,
                        accepted = recording.accept() => accepted.unwrap(),
                    };
                    let mut request = Vec::new();
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        let mut buffer = [0; 1024];
                        let count = socket.read(&mut buffer).await.unwrap();
                        assert_ne!(count, 0);
                        request.extend_from_slice(&buffer[..count]);
                    }
                    requests.fetch_add(1, Ordering::SeqCst);
                    let response: &[u8] = if request.starts_with(b"GET ") {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                    } else {
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                    };
                    socket.write_all(response).await.unwrap();
                }
            }
        });
        let _proxy_exclusions =
            EnvGuard::unset(&["NO_PROXY", "no_proxy", "HTTPS_PROXY", "https_proxy"]);
        let _proxy_env = EnvGuard::set(&[
            ("HTTP_PROXY", proxy_url.as_str()),
            ("http_proxy", proxy_url.as_str()),
            ("ALL_PROXY", proxy_url.as_str()),
            ("all_proxy", proxy_url.as_str()),
        ]);
        reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
            .get(format!("http://127.0.0.1:{port}/api/health"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(
            proxy_requests.load(Ordering::SeqCst),
            1,
            "positive control: the live proxy receives ordinary loopback HTTP"
        );
        let cli = Cli::parse_from(["aoe", "session", "show", "passphrase-read", "--json"]);
        let source = ReadRequestSource {
            explicit_url: None,
            env_url: Some(format!("http://localhost:{port}/base/").into()),
            token: None,
            explicit_profile: Some("main".into()),
            env_profile: None,
        };
        let mut previous_session = None;
        for (index, revoke) in [false, false, true].into_iter().enumerate() {
            if revoke {
                assert_eq!(state.login_manager.logout_all().await.len(), 1);
            }
            let outcome = attempt(classify(cli.command.as_ref()).unwrap(), &source).await;
            assert_eq!(outcome.exit, 0, "read {index}: {:?}", outcome.stderr);
            let value: serde_json::Value = serde_json::from_str(&outcome.stdout.unwrap()).unwrap();
            assert_eq!(value["id"], "passphrase-read");
            assert_eq!(value["title"], "passphrase read evidence");
            let sessions = state.login_manager.device_snapshot(None).await;
            assert_eq!(
                sessions.len(),
                1,
                "repeated CLI reads must not create extra device sessions"
            );
            if let Some(previous) = previous_session {
                if revoke {
                    assert_ne!(sessions[0].session_id, previous);
                } else {
                    assert_eq!(sessions[0].session_id, previous);
                }
            }
            previous_session = Some(sessions[0].session_id.clone());
        }
        assert_eq!(
            proxy_requests.load(Ordering::SeqCst),
            1,
            "login and cached401 relogin must never reach the environment proxy"
        );
        stopped.cancel();
        tokio::time::timeout(Duration::from_secs(5), proxy)
            .await
            .unwrap()
            .unwrap();
        state.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    /// A bearer alone is refused on a token-plus-passphrase daemon, so the read falls back to
    /// one passphrase login (which carries the bearer) instead of failing.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_bearer_refused_for_a_second_factor_falls_back_to_a_passphrase_login() {
        use crate::server::test_support;
        use crate::session::test_support::EnvGuard;
        let mut _env = test_support::RuntimeEnvGuard::read_lock();
        let dir = tempfile::tempdir().unwrap();
        _env.bind(dir.path());
        let phrase = "runtime read second factor";
        let token = "a".repeat(64);
        let _phrase = EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", phrase)]);
        crate::session::create_profile("main").unwrap();
        let mut row = crate::session::Instance::new("second factor evidence", "/repo");
        row.id = "second-factor-read".into();
        row.source_profile = "main".into();
        row.tool = "claude".into();
        test_support::seed_instances_on_disk_for_test("main", vec![row.clone()]);
        let state = test_support::build_test_app_state_with_policy_configured(
            vec![row],
            vec!["localhost".into(), "127.0.0.1".into()],
            Vec::new(),
            Some(token.clone()),
            |state| {
                state.login_manager =
                    std::sync::Arc::new(crate::server::login::LoginManager::new(Some(phrase)));
            },
        );
        test_support::accept_runtime_read_cache_for_test(&state).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app =
            axum::Router::new().nest("/base", test_support::build_router_for_test(state.clone()));
        let shutdown = state.shutdown.clone();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .unwrap();
        });
        let cli = Cli::parse_from(["aoe", "session", "show", "second-factor-read", "--json"]);
        let source = ReadRequestSource {
            explicit_url: None,
            env_url: Some(format!("http://127.0.0.1:{port}/base/").into()),
            token: Some(OsString::from(token)),
            explicit_profile: Some("main".into()),
            env_profile: None,
        };
        let outcome = attempt(classify(cli.command.as_ref()).unwrap(), &source).await;
        assert_eq!(outcome.exit, 0, "{:?}", outcome.stderr);
        let value: serde_json::Value = serde_json::from_str(&outcome.stdout.unwrap()).unwrap();
        assert_eq!(value["id"], "second-factor-read");
        assert_eq!(
            state.login_manager.device_snapshot(None).await.len(),
            1,
            "exactly one passphrase login"
        );
        state.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[cfg(test)]
mod plugin_notice_tests {
    use super::*;

    fn url_source(url: String) -> ReadRequestSource {
        ReadRequestSource {
            explicit_url: Some(url),
            env_url: None,
            token: None,
            explicit_profile: None,
            env_profile: None,
        }
    }

    async fn serve(app: axum::Router) -> (ReadRequestSource, Option<std::net::SocketAddr>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url_source(format!("http://{address}")), Some(address))
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_plugin_notice_reuses_a_read_session_that_could_not_be_saved() {
        let _home = crate::session::test_support::isolate_app_dir();
        let _env =
            crate::session::test_support::EnvGuard::set(&[("AOE_DAEMON_PASSPHRASE", "phrase")]);
        // A file where the session cache directory goes refuses every write, root included.
        let cache = crate::session::get_app_dir()
            .unwrap()
            .join("remote-passphrase-sessions");
        std::fs::write(&cache, "").unwrap();
        // Keeps the core update notice off the network.
        std::fs::write(
            crate::session::get_app_dir().unwrap().join("config.toml"),
            "[updates]\nupdate_check_mode = \"off\"\n",
        )
        .unwrap();
        crate::session::create_profile("main").unwrap();
        // `list` prints notices only under a session table.
        let mut row = crate::session::Instance::new("one", "/tmp/one");
        row.source_profile = "main".into();
        crate::server::test_support::seed_instances_on_disk_for_test("main", vec![row.clone()]);
        let state = crate::server::test_support::build_test_app_state_with_policy_configured(
            vec![row],
            vec!["localhost".into(), "127.0.0.1".into()],
            Vec::new(),
            None,
            |state| {
                state.login_manager =
                    std::sync::Arc::new(crate::server::login::LoginManager::new(Some("phrase")));
                state.behind_tunnel = true;
                state.auth_mode = "passphrase";
            },
        );
        crate::server::test_support::accept_runtime_read_cache_for_test(&state).await;
        // Canned pending update, behind the router's own authentication.
        let app = crate::server::test_support::build_router_for_test(state.clone()).layer(
            axum::middleware::from_fn(
                |request: axum::extract::Request, next: axum::middleware::Next| async move {
                    let cached = request.uri().path() == "/api/plugins/updates/cached";
                    let response = next.run(request).await;
                    if !cached || !response.status().is_success() {
                        return response;
                    }
                    axum::response::IntoResponse::into_response(axum::Json(serde_json::json!({
                        "pending": [{"id": "acme.kit", "source": "gh:acme/kit", "version": "2.0.0"}]
                    })))
                },
            ),
        );
        let (source, _) = serve(app).await;

        let cli = <crate::cli::Cli as clap::Parser>::parse_from(["aoe", "list"]);
        let outcome = attempt(
            crate::cli::runtime_read::classify(cli.command.as_ref()).unwrap(),
            &source,
        )
        .await;

        assert!(cache.is_file());
        let stderr = outcome.stderr.unwrap_or_default();
        assert!(stderr.contains("Plugin updates: acme.kit"), "{stderr:?}");
        assert_eq!(state.login_manager.device_snapshot(None).await.len(), 1);
    }

    #[test]
    fn rest_calls_use_the_scheme_the_read_normalized() {
        let request = "wss://example.com:9000/aoe/api/runtime/read/ws"
            .into_client_request()
            .unwrap();
        assert_eq!(
            endpoint::http_base(request.uri()).as_deref(),
            Some("https://example.com:9000/aoe")
        );
        let source = ReadRequestSource {
            explicit_url: Some("HTTPS://example.com".into()),
            env_url: None,
            token: None,
            explicit_profile: None,
            env_profile: None,
        };
        let Ok(SelectedEndpoint::Http { request }) = endpoint::select_endpoint(&source) else {
            panic!("a URL selects HTTP");
        };
        assert_eq!(
            endpoint::http_base(request.uri()).as_deref(),
            Some("https://example.com")
        );
    }

    #[test]
    fn a_passphrase_login_goes_to_the_loopback_address_behind_any_name() {
        let request = "ws://myhost:8080/api/runtime/read/ws"
            .into_client_request()
            .unwrap();
        let peer = "127.0.1.1:8080".parse().unwrap();
        assert_eq!(
            endpoint::login_base(request.uri(), peer).as_deref(),
            Some("http://127.0.1.1:8080")
        );
    }

    /// The read never uses an environment proxy, so neither does its notice.
    #[tokio::test]
    #[serial_test::serial]
    async fn the_plugin_notice_skips_an_environment_proxy() {
        let _home = crate::session::test_support::isolate_app_dir();
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        proxy.set_nonblocking(true).unwrap();
        let address = format!("http://{}", proxy.local_addr().unwrap());
        let _env = crate::session::test_support::EnvGuard::set(&[
            ("HTTP_PROXY", address.as_str()),
            ("http_proxy", address.as_str()),
            ("NO_PROXY", ""),
            ("no_proxy", ""),
        ]);
        let source = ReadRequestSource {
            explicit_url: Some("http://daemon.invalid".into()),
            env_url: None,
            token: None,
            explicit_profile: None,
            env_profile: None,
        };

        let budget = std::time::Duration::from_secs(1);
        let peer = Some("192.0.2.1:80".parse().unwrap());
        assert_eq!(
            bounded_notice(budget, plugin_notice(&source, peer, Default::default())).await,
            None
        );
        assert_eq!(
            proxy.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "the notice went through the proxy"
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn the_plugin_notice_comes_from_the_selected_daemon() {
        let _home = crate::session::test_support::isolate_app_dir();
        let cached = axum::routing::get(|| async {
            axum::Json(serde_json::json!({
                "pending": [{"id": "acme.kit", "source": "gh:acme/kit", "version": "2.0.0"}]
            }))
        });
        let (remote, peer) =
            serve(axum::Router::new().route("/api/plugins/updates/cached", cached)).await;
        assert_eq!(
            plugin_notice(&remote, peer, Default::default())
                .await
                .as_deref(),
            Some("\n💡 Plugin updates: acme.kit (review in that Daemon's dashboard)\n")
        );

        let state = crate::server::test_support::build_test_app_state_cityhall(Vec::new());
        let (cityhall, peer) =
            serve(crate::server::test_support::build_router_for_test(state)).await;
        assert_eq!(
            plugin_notice(&cityhall, peer, Default::default()).await,
            None
        );
    }
}
