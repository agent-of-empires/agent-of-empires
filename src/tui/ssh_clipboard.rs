//! SSH clipboard RPC gated by local gestures and the host's ordered key handler.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixListener;

const MAX_TEXT: usize = 1024 * 1024;
const MAX_IMAGE: usize = 5 * 1024 * 1024;
const MAX_FRAME: usize = 7 * 1024 * 1024;
const MAX_TARGET: usize = 4096;
const TTL: Duration = Duration::from_secs(30);
const RPC_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_BACKOFF: Duration = Duration::from_secs(1);

static HOST: OnceLock<Mutex<Host>> = OnceLock::new();

struct Host {
    path: PathBuf,
    target: Option<String>,
    synced: bool,
    acknowledged_at: Option<Instant>,
    retry_after: Option<Instant>,
}

impl Host {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            target: None,
            synced: false,
            acknowledged_at: None,
            retry_after: None,
        }
    }

    fn sync_target_with(
        &mut self,
        target: Option<&str>,
        clock: impl Fn() -> Instant,
        send: impl FnOnce(&Request) -> Result<Response>,
    ) -> Result<()> {
        let now = clock();
        validate_target(target)?;
        if self.synced
            && self.target.as_deref() == target
            && self
                .acknowledged_at
                .is_some_and(|at| now.saturating_duration_since(at) < TTL)
        {
            return Ok(());
        }
        ensure!(
            self.retry_after.is_none_or(|after| now >= after),
            "SSH clipboard context retry pending"
        );
        self.synced = false;
        self.acknowledged_at = None;
        if let Err(error) = send(&Request::Context(target.map(str::to_owned))).and_then(expect_ack)
        {
            self.retry_after = Some(clock() + RETRY_BACKOFF);
            return Err(error);
        }
        self.target = target.map(str::to_owned);
        self.synced = true;
        self.acknowledged_at = Some(now);
        self.retry_after = None;
        Ok(())
    }

    fn sync_target(&mut self, target: Option<&str>) -> Result<()> {
        let path = self.path.clone();
        self.sync_target_with(target, Instant::now, |request| rpc(&path, request))
    }

    fn reset_with(
        &mut self,
        clock: impl Fn() -> Instant,
        send: impl FnOnce(&Request) -> Result<Response>,
    ) -> Result<()> {
        let now = clock();
        self.target = None;
        self.synced = false;
        self.acknowledged_at = None;
        if let Err(error) = send(&Request::Reset).and_then(expect_ack) {
            self.retry_after = Some(clock() + RETRY_BACKOFF);
            return Err(error);
        }
        self.synced = true;
        self.acknowledged_at = Some(now);
        self.retry_after = None;
        Ok(())
    }
}

pub(in crate::tui) fn configure(path: PathBuf) -> Result<()> {
    HOST.set(Mutex::new(Host::new(path)))
        .map_err(|_| anyhow!("SSH clipboard already configured"))
}

pub(in crate::tui) fn enabled() -> bool {
    HOST.get().is_some()
}

fn host() -> Result<std::sync::MutexGuard<'static, Host>> {
    HOST.get()
        .context("SSH clipboard not configured")?
        .lock()
        .map_err(|_| anyhow!("SSH clipboard lock poisoned"))
}

pub(in crate::tui) fn set_target(target: Option<&str>) -> Result<()> {
    host()?.sync_target(target)
}

pub(in crate::tui) fn reset() -> Result<()> {
    let mut host = host()?;
    let path = host.path.clone();
    host.reset_with(Instant::now, |request| rpc(&path, request))
}

pub(in crate::tui) fn copy(text: &str) -> Result<()> {
    validate_text(text)?;
    expect_ack(rpc(&host()?.path, &Request::Copy(text.to_owned()))?)
}

pub(in crate::tui) fn take_image(target: Option<&str>) -> Result<Option<Vec<u8>>> {
    validate_target(target)?;
    let mut host = host()?;
    // Only the ordered host key handler knows the target after preceding input.
    if target.is_some() {
        host.sync_target(target)?;
    }
    match rpc(
        &host.path,
        &Request::Image {
            target: target.map(str::to_owned),
        },
    )? {
        Response::Image(None) => Ok(None),
        Response::Image(Some(encoded)) => {
            ensure!(
                target.is_some(),
                "unexpected clipboard image without target"
            );
            ensure!(
                encoded.len() <= MAX_IMAGE.div_ceil(3) * 4,
                "clipboard image too large"
            );
            let bytes = STANDARD.decode(encoded)?;
            ensure!(bytes.len() <= MAX_IMAGE, "clipboard image too large");
            Ok(Some(bytes))
        }
        Response::Error(error) => bail!("{error}"),
        _ => bail!("unexpected SSH clipboard response"),
    }
}

fn validate_text(text: &str) -> Result<()> {
    ensure!(text.len() <= MAX_TEXT, "clipboard text too large");
    Ok(())
}

fn validate_target(target: Option<&str>) -> Result<()> {
    ensure!(
        target.is_none_or(|id| !id.is_empty() && id.len() <= MAX_TARGET),
        "invalid clipboard target"
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
enum Request {
    Copy(String),
    Context(Option<String>),
    Image { target: Option<String> },
    Reset,
}

#[derive(Serialize, Deserialize)]
enum Response {
    Ack,
    Image(Option<String>),
    Error(String),
}

fn expect_ack(response: Response) -> Result<()> {
    match response {
        Response::Ack => Ok(()),
        Response::Error(error) => bail!("{error}"),
        _ => bail!("unexpected SSH clipboard response"),
    }
}

fn frame_len(len: u32) -> Result<usize> {
    let len = len as usize;
    ensure!(
        len > 0 && len <= MAX_FRAME,
        "invalid SSH clipboard frame size"
    );
    Ok(len)
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_FRAME,
        "SSH clipboard frame too large"
    );
    Ok(bytes)
}

fn rpc(path: &Path, request: &Request) -> Result<Response> {
    let bytes = encode(request)?;
    let mut stream = UnixStream::connect(path).context("connect SSH clipboard")?;
    stream.set_read_timeout(Some(RPC_TIMEOUT))?;
    stream.set_write_timeout(Some(RPC_TIMEOUT))?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let mut bytes = vec![0; frame_len(u32::from_be_bytes(header))?];
    stream.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn read_async<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let len = frame_len(stream.read_u32().await?)?;
    let mut bytes = vec![0; len];
    stream.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn write_async(stream: &mut (impl AsyncWrite + Unpin), response: &Response) -> Result<()> {
    let bytes = encode(response)?;
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await?;
    Ok(())
}

#[derive(Default)]
struct State {
    target: Option<String>,
    context_at: Option<Instant>,
    generation: u64,
    permits: VecDeque<Instant>,
}

impl State {
    fn context(&mut self, target: Option<String>, now: Instant) {
        if self.target != target {
            self.generation = self.generation.wrapping_add(1);
            self.target = target;
        }
        self.context_at = Some(now);
    }

    fn reset(&mut self) {
        self.target = None;
        self.context_at = None;
        self.generation = self.generation.wrapping_add(1);
        self.permits.clear();
    }

    fn authorize(&mut self, now: Instant) -> Result<()> {
        self.prune(now);
        ensure!(self.permits.len() < 4, "SSH clipboard gesture queue full");
        self.permits.push_back(now);
        Ok(())
    }

    fn prune(&mut self, now: Instant) {
        self.permits
            .retain(|at| now.saturating_duration_since(*at) < TTL);
    }

    fn context_matches(&self, target: &str, now: Instant) -> bool {
        self.target.as_deref() == Some(target)
            && self
                .context_at
                .is_some_and(|at| now.saturating_duration_since(at) < TTL)
    }

    fn consume(&mut self, target: Option<&str>, now: Instant) -> Result<Option<u64>> {
        self.prune(now);
        self.permits
            .pop_front()
            .context("no local clipboard gesture permit")?;
        // Grants precede ordered host input, so Context never clears them. Reset does.
        let Some(target) = target else {
            return Ok(None);
        };
        ensure!(
            self.context_matches(target, now),
            "clipboard context changed or expired"
        );
        Ok(Some(self.generation))
    }
}

type ImageReader = Arc<dyn Fn() -> Result<Option<Vec<u8>>> + Send + Sync>;

#[derive(Clone)]
pub(in crate::tui) struct ClipboardGate {
    state: Arc<Mutex<State>>,
    reader: ImageReader,
}

impl ClipboardGate {
    fn with_reader(reader: ImageReader) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            reader,
        }
    }

    pub(in crate::tui) fn authorize_paste(&self) -> Result<()> {
        // The relay grants permission without reading the clipboard or changing raw input.
        self.state
            .lock()
            .map_err(|_| anyhow!("clipboard state poisoned"))?
            .authorize(Instant::now())
    }

    async fn image(&self, target: Option<String>) -> Result<Response> {
        validate_target(target.as_deref())?;
        let generation = self
            .state
            .lock()
            .map_err(|_| anyhow!("clipboard state poisoned"))?
            .consume(target.as_deref(), Instant::now())?;
        let Some(generation) = generation else {
            return Ok(Response::Image(None));
        };
        let target = target.context("clipboard target missing")?;
        // A permit is consumed before the blocking read, including failures and None.
        let reader = self.reader.clone();
        let image = tokio::task::spawn_blocking(move || reader()).await??;
        {
            let state = self
                .state
                .lock()
                .map_err(|_| anyhow!("clipboard state poisoned"))?;
            ensure!(
                state.generation == generation && state.context_matches(&target, Instant::now()),
                "clipboard target changed during capture"
            );
        }
        ensure!(
            image.as_ref().is_none_or(|bytes| bytes.len() <= MAX_IMAGE),
            "clipboard image too large"
        );
        Ok(Response::Image(image.map(|bytes| STANDARD.encode(bytes))))
    }

    async fn dispatch(&self, request: Request) -> Response {
        let result: Result<Response> = async {
            match request {
                Request::Copy(text) => {
                    validate_text(&text)?;
                    tokio::task::spawn_blocking(move || super::clipboard::copy_local(&text))
                        .await??;
                    Ok(Response::Ack)
                }
                Request::Context(target) => {
                    validate_target(target.as_deref())?;
                    self.state
                        .lock()
                        .map_err(|_| anyhow!("clipboard state poisoned"))?
                        .context(target, Instant::now());
                    Ok(Response::Ack)
                }
                Request::Reset => {
                    self.state
                        .lock()
                        .map_err(|_| anyhow!("clipboard state poisoned"))?
                        .reset();
                    Ok(Response::Ack)
                }
                Request::Image { target } => self.image(target).await,
            }
        }
        .await;
        result
            .unwrap_or_else(|error| Response::Error(error.to_string().chars().take(1024).collect()))
    }
}

pub(in crate::tui) struct Bridge {
    listener: UnixListener,
    gate: ClipboardGate,
}

pub(in crate::tui) fn bind(path: &Path) -> Result<(Bridge, ClipboardGate)> {
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let gate = ClipboardGate::with_reader(Arc::new(crate::process::read_clipboard_png));
    Ok((
        Bridge {
            listener,
            gate: gate.clone(),
        },
        gate,
    ))
}

impl Bridge {
    pub(in crate::tui) async fn run(self) -> Result<()> {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                result = connections.join_next(), if !connections.is_empty() => { let _ = result; }
                accepted = self.listener.accept(), if connections.len() < 8 => {
                    let (mut stream, _) = accepted?;
                    if !matches!(crate::process::unix_peer_uid(&stream), Ok(uid) if uid == unsafe { libc::geteuid() }) {
                        continue;
                    }
                    let gate = self.gate.clone();
                    connections.spawn(async move {
                        let _ = tokio::time::timeout(RPC_TIMEOUT, async {
                            let request = read_async::<Request>(&mut stream).await?;
                            let response = gate.dispatch(request).await;
                            write_async(&mut stream, &response).await
                        }).await;
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counting_gate(result: Option<Vec<u8>>) -> (ClipboardGate, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let seen = reads.clone();
        let gate = ClipboardGate::with_reader(Arc::new(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            Ok(result.clone())
        }));
        (gate, reads)
    }

    #[tokio::test]
    async fn grant_before_enter_context_reads_once_at_host_request() {
        let (gate, reads) = counting_gate(Some(vec![1, 2, 3]));
        gate.authorize_paste().unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        assert!(matches!(
            gate.dispatch(Request::Context(Some("a".into()))).await,
            Response::Ack
        ));
        let request = || Request::Image {
            target: Some("a".into()),
        };
        assert!(
            matches!(gate.dispatch(request()).await, Response::Image(Some(bytes)) if STANDARD.decode(&bytes).unwrap() == [1, 2, 3])
        );
        assert!(matches!(gate.dispatch(request()).await, Response::Error(_)));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn quit_before_paste_discards_permit_without_reading() {
        let (gate, reads) = counting_gate(None);
        gate.dispatch(Request::Context(Some("a".into()))).await;
        gate.authorize_paste().unwrap();
        gate.dispatch(Request::Context(None)).await;
        assert!(matches!(
            gate.dispatch(Request::Image { target: None }).await,
            Response::Image(None)
        ));
        gate.dispatch(Request::Context(Some("a".into()))).await;
        assert!(matches!(
            gate.dispatch(Request::Image {
                target: Some("a".into())
            })
            .await,
            Response::Error(_)
        ));
        assert_eq!(reads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn missing_permits_wrong_context_and_reset_never_read() {
        let (gate, reads) = counting_gate(None);
        gate.dispatch(Request::Context(Some("a".into()))).await;
        assert!(matches!(
            gate.dispatch(Request::Image {
                target: Some("a".into())
            })
            .await,
            Response::Error(_)
        ));
        gate.authorize_paste().unwrap();
        assert!(matches!(
            gate.dispatch(Request::Image {
                target: Some("b".into())
            })
            .await,
            Response::Error(_)
        ));
        assert!(matches!(
            gate.dispatch(Request::Image {
                target: Some("a".into())
            })
            .await,
            Response::Error(_)
        ));
        gate.authorize_paste().unwrap();
        assert!(matches!(gate.dispatch(Request::Reset).await, Response::Ack));
        {
            let state = gate.state.lock().unwrap();
            assert!(state.permits.is_empty());
            assert!(state.target.is_none());
        }
        gate.dispatch(Request::Context(Some("a".into()))).await;
        assert!(matches!(
            gate.dispatch(Request::Image {
                target: Some("a".into())
            })
            .await,
            Response::Error(_)
        ));
        assert_eq!(reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn permits_are_bounded_expire_and_survive_context_changes() {
        let now = Instant::now();
        let mut state = State::default();
        for _ in 0..4 {
            state.authorize(now).unwrap();
        }
        assert!(state.authorize(now).is_err());
        state.context(Some("a".into()), now);
        assert_eq!(state.permits.len(), 4);
        for _ in 0..4 {
            assert!(state.consume(Some("a"), now).is_ok());
        }
        assert!(state.consume(Some("a"), now).is_err());
        state.authorize(now).unwrap();
        assert!(state.consume(Some("a"), now + TTL).is_err());
        state.authorize(now + TTL).unwrap();
        assert!(state.consume(Some("a"), now + TTL).is_err());
        assert!(state.permits.is_empty());
    }

    #[test]
    fn failed_host_sync_is_not_acknowledged_and_retries_after_backoff() {
        let mut host = Host::new(PathBuf::new());
        let now = Instant::now();
        assert!(host
            .sync_target_with(Some("a"), || now, |_| Ok(Response::Ack))
            .is_ok());
        assert_eq!(host.target.as_deref(), Some("a"));
        assert!(host
            .sync_target_with(Some("b"), || now, |_| bail!("offline"))
            .is_err());
        assert!(!host.synced);
        assert_eq!(host.target.as_deref(), Some("a"));
        assert!(host
            .sync_target_with(
                Some("a"),
                || now,
                |_| panic!("must back off even for old target")
            )
            .is_err());
        assert!(host
            .sync_target_with(Some("b"), || now + RETRY_BACKOFF, |_| Ok(Response::Ack))
            .is_ok());
        assert!(host.synced);
        assert_eq!(host.target.as_deref(), Some("b"));
        assert!(host
            .sync_target_with(
                Some("b"),
                || now + RETRY_BACKOFF,
                |_| panic!("must deduplicate acknowledged target")
            )
            .is_ok());
        assert!(host
            .sync_target_with(
                Some("b"),
                || now + RETRY_BACKOFF + TTL,
                |_| Ok(Response::Ack)
            )
            .is_ok());
        assert!(host.reset_with(|| now, |_| bail!("offline")).is_err());
        assert!(!host.synced);
        assert!(host.target.is_none());
        assert!(host.reset_with(|| now, |_| Ok(Response::Ack)).is_ok());
        assert!(host.synced);

        let clock = std::cell::Cell::new(now);
        let mut host = Host::new(PathBuf::new());
        assert!(host
            .sync_target_with(
                Some("a"),
                || clock.get(),
                |_| {
                    clock.set(now + RPC_TIMEOUT);
                    bail!("slow failure")
                }
            )
            .is_err());
        assert!(host
            .sync_target_with(
                Some("a"),
                || clock.get(),
                |_| panic!("backoff starts after failure")
            )
            .is_err());
        clock.set(clock.get() + RETRY_BACKOFF);
        assert!(host
            .sync_target_with(Some("a"), || clock.get(), |_| Ok(Response::Ack))
            .is_ok());
    }

    #[tokio::test]
    async fn capture_rejects_context_change_and_reset() {
        for reset in [false, true] {
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let started_tx = Mutex::new(Some(started_tx));
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let gate = ClipboardGate::with_reader(Arc::new(move || {
                started_tx.lock().unwrap().take().unwrap().send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(RPC_TIMEOUT)
                    .unwrap();
                Ok(Some(vec![1]))
            }));
            gate.authorize_paste().unwrap();
            gate.dispatch(Request::Context(Some("a".into()))).await;
            let reading_gate = gate.clone();
            let reading = tokio::spawn(async move {
                reading_gate
                    .dispatch(Request::Image {
                        target: Some("a".into()),
                    })
                    .await
            });
            tokio::time::timeout(RPC_TIMEOUT, started_rx)
                .await
                .unwrap()
                .unwrap();
            if reset {
                gate.dispatch(Request::Reset).await;
            } else {
                gate.dispatch(Request::Context(Some("b".into()))).await;
            }
            gate.dispatch(Request::Context(Some("a".into()))).await;
            release_tx.send(()).unwrap();
            assert!(matches!(reading.await.unwrap(), Response::Error(_)));
        }
    }

    #[tokio::test]
    async fn image_bounds_none_and_failures_consume_the_permit() {
        for result in [
            Ok(None),
            Ok(Some(vec![1; MAX_IMAGE])),
            Ok(Some(vec![1; MAX_IMAGE + 1])),
            Err(anyhow!("reader failed")),
        ] {
            let oversized = result
                .as_ref()
                .is_ok_and(|image| image.as_ref().is_some_and(|bytes| bytes.len() > MAX_IMAGE));
            let failed = result.is_err() || oversized;
            let result = Mutex::new(Some(result));
            let gate = ClipboardGate::with_reader(Arc::new(move || {
                result.lock().unwrap().take().unwrap()
            }));
            gate.dispatch(Request::Context(Some("a".into()))).await;
            gate.authorize_paste().unwrap();
            let response = gate
                .dispatch(Request::Image {
                    target: Some("a".into()),
                })
                .await;
            assert_eq!(matches!(&response, Response::Error(_)), failed);
            assert!(encode(&response).is_ok());
            assert!(matches!(
                gate.dispatch(Request::Image {
                    target: Some("a".into())
                })
                .await,
                Response::Error(_)
            ));
        }
    }

    #[tokio::test]
    async fn malformed_frames_and_text_limits_are_rejected() {
        assert!(validate_text(&"x".repeat(MAX_TEXT)).is_ok());
        assert!(validate_text(&"x".repeat(MAX_TEXT + 1)).is_err());
        assert!(validate_target(Some("")).is_err());
        assert!(validate_target(Some(&"x".repeat(MAX_TARGET + 1))).is_err());
        assert!(encode(&Request::Copy("\0".repeat(MAX_TEXT))).is_ok());
        for frame in [
            vec![0, 0, 0, 0],
            ((MAX_FRAME + 1) as u32).to_be_bytes().to_vec(),
            vec![0, 0, 0, 1, b'{'],
        ] {
            let (mut sender, mut receiver) = tokio::io::duplex(32);
            sender.write_all(&frame).await.unwrap();
            assert!(read_async::<Request>(&mut receiver).await.is_err());
        }
    }

    #[tokio::test]
    async fn socket_rpc_requires_a_local_permit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clipboard.sock");
        let (mut bridge, _) = bind(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let (gate, reads) = counting_gate(Some(vec![1, 2, 3]));
        bridge.gate = gate.clone();
        let server = tokio::spawn(bridge.run());
        let remote_path = path.clone();
        tokio::task::spawn_blocking(move || {
            assert!(matches!(
                rpc(&remote_path, &Request::Context(Some("a".into()))).unwrap(),
                Response::Ack
            ));
            assert!(matches!(
                rpc(
                    &remote_path,
                    &Request::Image {
                        target: Some("a".into())
                    }
                )
                .unwrap(),
                Response::Error(_)
            ));
        })
        .await
        .unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        gate.authorize_paste().unwrap();
        tokio::task::spawn_blocking(move || {
            let request = Request::Image { target: Some("a".into()) };
            assert!(matches!(rpc(&path, &request).unwrap(), Response::Image(Some(bytes)) if STANDARD.decode(&bytes).unwrap() == [1, 2, 3]));
            assert!(matches!(rpc(&path, &request).unwrap(), Response::Error(_)));
        }).await.unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}
